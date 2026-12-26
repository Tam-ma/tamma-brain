//! `tamma-brain-server` binary.

use std::{net::SocketAddr, process::ExitCode, time::Duration};

use tamma_brain_server::{build_router, config::ServerConfig, AppState};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    // `tamma-brain-server healthcheck`: container HEALTHCHECK probe for
    // images without a shell or curl (distroless).
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck();
    }
    // `tamma-brain-server erase-seats --since-ms <backup ms>`: replay the
    // seat-erasure log into the restored Redis (docs/BACKUPS.md).
    if std::env::args().nth(1).as_deref() == Some("erase-seats") {
        return erase_seats();
    }
    // `tamma-brain-server clear-run-keys [--delete]`: count (or with `--delete`,
    // remove) all gateway run entries in Redis while preserving devices, pins,
    // GitHub state and erasure markers.
    if std::env::args().nth(1).as_deref() == Some("clear-run-keys") {
        return clear_run_keys();
    }
    // `tamma-brain-server github-links [--remove | --remove-gone]`: check the GitHub
    // installation links now (docs/GITHUB-APP.md, "Clean-up").
    if std::env::args().nth(1).as_deref() == Some("github-links") {
        return github_links().await;
    }
    tracing_subscriber::fmt()
        .json()
        .with_current_span(true)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = match ServerConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "invalid configuration");
            return ExitCode::FAILURE;
        }
    };
    let addr = cfg.addr;
    let cell_sync_every = cfg.cell_sync_every;
    if !cfg.shared_stores {
        tracing::warn!(
            "DPoP replay, idempotency, device, tenant-pin and cell-registry stores are \
             in-process; run a single replica or set TAMMA_BRAIN_REDIS_URL"
        );
    }
    let (state, audit_task) = AppState::new(cfg.settings);
    let maintenance = state.spawn_maintenance(Duration::from_secs(30));
    let github_cleanup = state.spawn_github_cleanup();
    let cell_sync = cell_sync_every.and_then(|every| state.spawn_cell_sync(every));
    let app = build_router(state.clone());

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "failed to bind");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%addr, "tamma-brain listening (HTTP/1.1 + h2c)");
    let shutdown_state = state.clone();
    let served = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_state.begin_shutdown();
    })
    .await;
    maintenance.abort();
    github_cleanup.abort();
    if let Some(t) = cell_sync {
        t.abort();
    }
    state.audit.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), audit_task).await;
    match served {
        Ok(()) => {
            tracing::info!("shutdown complete");
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(error = %e, "server error");
            ExitCode::FAILURE
        }
    }
}

/// Check every GitHub installation link in the Redis named by
/// `TAMMA_BRAIN_REDIS_URL`; with `--remove`, remove those nobody used for 30
/// days and those GitHub no longer knows. Prints one JSON line of counts and
/// ages, never ids.
async fn github_links() -> ExitCode {
    use tamma_brain_server::github::{
        cleanup::{check_links, Mode},
        GitHubSettings,
    };
    let fail = |msg: &str| {
        eprintln!("github-links: {msg}");
        ExitCode::FAILURE
    };
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mode = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Mode::Report,
        ["--remove"] => Mode::Remove,
        ["--remove-gone"] => Mode::RemoveGone,
        _ => return fail("usage: tamma-brain-server github-links [--remove | --remove-gone]"),
    };
    // Why a link could not be checked, on stderr: stdout is the counts.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new("warn"))
        .with_writer(std::io::stderr)
        .init();
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        Err(_) => return fail("system clock before 1970"),
    };
    let stores = match tamma_brain_server::config::redis_from_env() {
        Ok(Some(s)) => s,
        Ok(None) => return fail("TAMMA_BRAIN_REDIS_URL is not set"),
        Err(e) => return fail(&format!("redis: {e}")),
    };
    let settings = match GitHubSettings::from_env(stores.github.clone()) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    match check_links(&settings, now, mode).await {
        Ok(r) => {
            println!(
                "{}",
                serde_json::to_string(&r).unwrap_or_else(|_| "{}".into())
            );
            if r.unchecked > 0 {
                return fail("GitHub could not be asked about some links; run it again");
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e.to_string()),
    }
}

/// Replay the seat-erasure log (stdin, `wrangler kv key list` JSON) into the
/// Redis named by `TAMMA_BRAIN_REDIS_URL`. Prints one JSON line of counts;
/// exits non-zero unless every selected seat was erased.
fn erase_seats() -> ExitCode {
    use std::io::Read;
    use tamma_brain_server::replay;

    let fail = |msg: &str| {
        eprintln!("erase-seats: {msg}");
        ExitCode::FAILURE
    };
    let args: Vec<String> = std::env::args().skip(2).collect();
    let since = match args.as_slice() {
        [flag, ms] if flag == "--since-ms" => match ms.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return fail("--since-ms must be a Unix time in milliseconds"),
        },
        _ => {
            return fail(
                "usage: tamma-brain-server erase-seats --since-ms <backup time, Unix ms> \
                 < erasure-log.json",
            )
        }
    };
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        Err(_) => return fail("system clock before 1970"),
    };
    if let Err(e) = replay::check_coverage(since, now) {
        return fail(&e);
    }
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        return fail(&format!("cannot read stdin: {e}"));
    }
    let sel = match replay::select(&input, since) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    // Only the Redis registry: an in-memory one would erase nothing durable.
    let stores = match tamma_brain_server::config::redis_from_env() {
        Ok(Some(s)) => s,
        Ok(None) => return fail("TAMMA_BRAIN_REDIS_URL is not set"),
        Err(e) => return fail(&format!("redis: {e}")),
    };
    let report = replay::replay(
        stores.devices.as_ref(),
        Some(stores.github.as_ref()),
        Some(stores.pins.as_ref()),
        Some(stores.idempotency.as_ref()),
        &sel,
        now,
    );
    println!(
        "{}",
        serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
    );
    if report.failed > 0 {
        return fail("some seats were not erased; run the replay again");
    }
    ExitCode::SUCCESS
}

/// Offline command: count (default) or delete (`--delete`) every gateway run
/// entry in the Redis named by `TAMMA_BRAIN_REDIS_URL`. Prints one JSON line of
/// counts per kind; never touches devices, pins, GitHub state, cell registry,
/// DPoP or erasure markers. Refuses `--delete` if another Redis client (such as
/// a running gateway) is connected, and exits non-zero if any run key remains.
fn clear_run_keys() -> ExitCode {
    let fail = |msg: &str| {
        eprintln!("clear-run-keys: {msg}");
        ExitCode::FAILURE
    };
    let args: Vec<String> = std::env::args().skip(2).collect();
    let delete = match args.as_slice() {
        [] => false,
        [flag] if flag == "--delete" => true,
        _ => return fail("usage: tamma-brain-server clear-run-keys [--delete]"),
    };
    let stores = match tamma_brain_server::config::redis_from_env() {
        Ok(Some(s)) => s,
        Ok(None) => return fail("TAMMA_BRAIN_REDIS_URL is not set"),
        Err(e) => return fail(&format!("redis: {e}")),
    };
    if delete {
        match stores.idempotency.no_other_connected_clients() {
            Ok(true) => {}
            Ok(false) => {
                return fail(
                    "another Redis client is connected (stop the gateway before running --delete)",
                );
            }
            Err(_) => return fail("redis error while checking connected clients"),
        }
    }
    let report = match stores.idempotency.clear_run_keys(delete) {
        Ok(r) => r,
        Err(_) => return fail("redis error while scanning or deleting run keys"),
    };
    println!(
        "{}",
        serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
    );
    if delete {
        let verify = match stores.idempotency.clear_run_keys(false) {
            Ok(r) => r,
            Err(_) => return fail("redis error while verifying remaining run keys"),
        };
        if verify.total() > 0 {
            return fail("run keys remain after deletion; ensure the gateway is stopped and retry");
        }
    }
    ExitCode::SUCCESS
}

/// `GET /healthz` on the loopback port of `TAMMA_BRAIN_ADDR`; exit 0 iff the
/// server answers `200` within two seconds. Uses only `std` so it runs before
/// any configuration is loaded and never touches secrets.
fn healthcheck() -> ExitCode {
    use std::io::{Read, Write};
    let port = std::env::var("TAMMA_BRAIN_ADDR")
        .ok()
        .and_then(|a| a.trim().parse::<SocketAddr>().ok())
        .map_or(8080, |a| a.port());
    let target = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(2);
    let probe = || -> std::io::Result<bool> {
        let mut s = std::net::TcpStream::connect_timeout(&target, timeout)?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head)?;
        Ok(head.starts_with(b"HTTP/1.1 200") || head.starts_with(b"HTTP/1.0 200"))
    };
    match probe() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutdown signal received; draining connections");
}
