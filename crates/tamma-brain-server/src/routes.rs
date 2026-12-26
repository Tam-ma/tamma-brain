//! Route table and seat-facing handlers.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{DefaultBodyLimit, Extension, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use tamma_brain_core::engine::Advanced;
use tamma_brain_core::{
    auth::seat_key,
    cells::PoolNeed,
    limits::Signal,
    store::{bookmark_tag, PositionWrite, RunPosition},
    store::{AuditEvent, AuditKind, IdemKey, IdemOutcome, Op, StartClaim, StartRecord},
    util::is_valid_id,
    util::sha256,
    CoreError,
};
use tamma_brain_protocol::{
    limits::MAX_BODY_BYTES, ActiveRunsRequest, CancelOpenRunOutcome, CancelOpenRunRequest,
    CancelRunRequest, ContinueRunOutcome, ContinueRunRequest, Decision, EraseSeatRequest,
    EraseSeatResponse, ErrorCode, EvaluateRequest, NextStepRequest, OpenRunsRequest,
    OrcDecideRequest, RegisterDeviceRequest, RespondRequest, RevokeDeviceRequest,
    RevokeDeviceResponse, RunEventsRequest, StartRunRequest, CLIENT_CAPABILITIES_HEADER,
    DPOP_AUTHORIZER_HEADER, DPOP_HEADER, GATEWAY_CAPABILITIES, GATEWAY_CAPABILITIES_HEADER,
    IDEMPOTENT_REPLAY_HEADER, PROTOCOL_VERSION, PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION_V2,
    PROTOCOL_VERSION_V3, WORKFLOW_CATALOG_PATH,
};
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    sensitive_headers::SetSensitiveRequestHeadersLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

use tamma_brain_protocol::github as gh;

use crate::{
    admin,
    backend::{derive_start_run_id, is_definite_start_refusal, StartOutcome},
    client_version,
    error::ApiError,
    extract::{Admin, Authed, RevokeCaller, SeatGate, WaitAuthed, WireJson},
    github, metrics,
    state::{AppState, WaitDeadline, ROUTE_EXEC_TIMEOUT},
};

/// Timeout of `POST /v1/seats/erase`: room for the Redis work plus the cells'
/// [`EraseRetry::deadline`](crate::backend::EraseRetry). It answers `503`, so
/// a caller (and the edge router) treats a timeout as "not erased, retry".
pub const ERASE_ROUTE_TIMEOUT: Duration = Duration::from_secs(20);

pub fn build_router(state: AppState) -> Router {
    let pool_wait_api = Router::new()
        .route("/v1/workflows/start", post(start_run))
        .route("/v1/workflows/next-step", post(next_step))
        .route("/v1/workflows/respond", post(respond))
        .route("/v1/workflows/active", post(active_runs))
        .route("/v1/workflows/open", post(open_runs))
        .route("/v1/workflows/open/cancel", post(cancel_open_run))
        .route("/v1/workflows/continue", post(continue_run))
        .route("/v1/workflows/cancel", post(cancel_run))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            wait_aware_timeout,
        ));
    let seat_api = Router::new()
        .route("/v1/devices/register", post(register_device))
        .route("/v1/devices/revoke", post(revoke_device))
        .route(WORKFLOW_CATALOG_PATH, get(workflow_catalog))
        .route("/v1/workflows/events", post(run_events))
        .route("/v1/workflows/evaluate", post(evaluate))
        .route("/v1/orc/decide", post(orc_decide))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));
    // Account deletion waits for every Elsa cell (with `seat_busy` retries),
    // so it has its own, longer timeout, answering 503.
    let erase_api = Router::new()
        .route("/v1/seats/erase", post(erase_seat))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            ERASE_ROUTE_TIMEOUT,
        ));
    let admin_api = Router::new()
        .route("/v1/admin/analytics", get(admin::analytics))
        .route("/v1/admin/packs", get(admin::list_packs))
        .route("/v1/admin/cells", get(admin::list_cells))
        .route("/v1/admin/cells/register", post(admin::register_cell))
        .route("/v1/admin/cells/drain", post(admin::drain_cell))
        .route("/v1/admin/cells/offline", post(admin::offline_cell))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES));
    let ops = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/version", get(version))
        .route("/v1/metrics", get(metrics_text));
    // GitHub App endpoints call GitHub (several round trips at install time)
    // or take large webhook bodies, so they get a longer timeout; the event
    // long-poll holds for up to `MAX_WAIT_S`.
    let github_api = Router::new()
        .route(
            gh::PATH_WEBHOOK,
            post(github::routes::webhook)
                .layer(DefaultBodyLimit::max(github::routes::MAX_WEBHOOK_BYTES)),
        )
        .route(gh::PATH_INSTALL, get(github::routes::install))
        .route(gh::PATH_CALLBACK, get(github::routes::callback))
        .route(
            gh::PATH_INSTALLATIONS,
            get(github::routes::installations)
                .post(github::routes::confirm)
                .delete(github::routes::disconnect)
                .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route(
            gh::PATH_BINDINGS,
            post(github::routes::bind)
                .delete(github::routes::unbind)
                .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ));
    let long_poll = Router::new()
        .route(gh::PATH_EVENTS, get(github::routes::events))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(gh::MAX_WAIT_S + 10),
        ));

    let sensitive: Arc<[HeaderName]> = Arc::from(vec![
        header::AUTHORIZATION,
        HeaderName::from_static(DPOP_HEADER),
        HeaderName::from_static(DPOP_AUTHORIZER_HEADER),
    ]);
    let takes = HeaderValue::from_str(&GATEWAY_CAPABILITIES.join(","))
        .expect("the gateway's capabilities are plain ASCII names");
    Router::new()
        .merge(seat_api)
        .merge(admin_api)
        .merge(ops)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            ROUTE_EXEC_TIMEOUT,
        ))
        .merge(pool_wait_api)
        .merge(github_api)
        .merge(long_poll)
        .merge(erase_api)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            client_version::enforce,
        ))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(state.clone(), metrics::track))
        .layer(
            ServiceBuilder::new()
                .layer(SetSensitiveRequestHeadersLayer::from_shared(sensitive))
                .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
                .layer(PropagateRequestIdLayer::x_request_id())
                .layer(TraceLayer::new_for_http().make_span_with(|req: &Request| {
                    let rid = req
                        .headers()
                        .get("x-request-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    // Path only (no query, no headers, no body).
                    tracing::info_span!("http", method = %req.method(), path = %req.uri().path(), request_id = %rid)
                }))
                .layer(CompressionLayer::new().gzip(true).zstd(true)),
        )
        // The outermost layer: add nothing outside it. A layer there could
        // answer under /v1/workflows/ without the header, which is contract
        // on every answer (tests/gateway_capabilities.rs).
        .layer(middleware::from_fn_with_state(takes, list_capabilities))
        .with_state(state)
}

/// Keeps the 10 s execution timeout for normal traffic and adds only the time
/// actually spent waiting for a closed pool, capped below Desktop's 60 s
/// timeout ([`crate::state::MAX_WAIT_ROUTE_TIMEOUT`]).
async fn wait_aware_timeout(
    State(st): State<AppState>,
    mut req: Request,
    next: middleware::Next,
) -> Response {
    let (deadline, rx) =
        WaitDeadline::new(tokio::time::Instant::now(), st.closed_pool_wait.max_wait());
    req.extensions_mut().insert(deadline);
    drive_wait_timeout(next.run(req), rx).await
}

async fn drive_wait_timeout<F>(
    fut: F,
    mut rx: tokio::sync::watch::Receiver<tokio::time::Instant>,
) -> Response
where
    F: std::future::Future<Output = Response>,
{
    tokio::pin!(fut);
    let sleep = tokio::time::sleep_until(*rx.borrow_and_update());
    tokio::pin!(sleep);
    let mut watch_open = true;
    loop {
        tokio::select! {
            biased;
            resp = &mut fut => return resp,
            changed = rx.changed(), if watch_open => {
                match changed {
                    Ok(()) => sleep.as_mut().reset(*rx.borrow_and_update()),
                    Err(_) => watch_open = false,
                }
            }
            () = &mut sleep => {
                let latest = *rx.borrow_and_update();
                if tokio::time::Instant::now() < latest {
                    sleep.as_mut().reset(latest);
                    continue;
                }
                return StatusCode::REQUEST_TIMEOUT.into_response();
            }
        }
    }
}

/// Run-token expiry check paired with [`check_after_wait`].
enum WaitTokenCheck<'a> {
    None,
    Step(&'a tamma_brain_core::token::RunClaims),
    Resume(&'a tamma_brain_core::token::RunClaims),
}

/// Re-check authorization (bearer expiry + device still active, without
/// consuming a second rate-limit token or DPoP proof) and, when supplied,
/// run-token expiry after an actual closed-pool wait.
///
/// For [`WaitTokenCheck::Step`], returns `Ok(Some(ended))` when the token
/// expired during the wait and the run already has a recorded ending.
fn check_after_wait(
    st: &AppState,
    auth: &WaitAuthed,
    token: WaitTokenCheck<'_>,
    now: u64,
) -> Result<Option<Response>, ApiError> {
    if auth.bearer_exp_ms <= now {
        st.metrics.auth_failure();
        return Err(CoreError::Unauthorized("bearer expired").into());
    }
    if st
        .auth
        .devices
        .get(&auth.ctx.tenant_id, &auth.ctx.seat_id, &auth.ctx.device_id)
        .is_none()
    {
        st.metrics.auth_failure();
        return Err(CoreError::Unauthorized("unknown device").into());
    }
    match token {
        WaitTokenCheck::None => {}
        WaitTokenCheck::Step(claims) => {
            if let Err(e) = tamma_brain_core::engine::Engine::check_step_expiry(claims, now) {
                if let Some(ended) = recorded_ending(st, claims)? {
                    return Ok(Some(ended));
                }
                return Err(e.into());
            }
        }
        WaitTokenCheck::Resume(claims) => {
            tamma_brain_core::engine::Engine::check_resume_expiry(
                claims,
                now,
                st.backend.run_ttl_ms(),
            )?;
        }
    }
    Ok(None)
}

async fn wait_pool(
    st: &AppState,
    pool: tamma_brain_protocol::CellPool,
    need: PoolNeed<'_>,
    seat_key: &str,
    deadline: Option<&WaitDeadline>,
) -> Result<bool, ApiError> {
    match st.wait_for_pool(pool, need, seat_key, deadline).await {
        Ok(waited) => Ok(waited),
        Err(e) => {
            cell_failure(st, &e);
            Err(e.into())
        }
    }
}

/// Headroom kept before `wait_aware_timeout` would fire `408` so a duplicate
/// queued behind an in-flight request exits with retryable `503` instead of
/// becoming a `408`.
const INFLIGHT_LOCK_MARGIN: Duration = Duration::from_secs(1);

fn inflight_retry_shortly() -> ApiError {
    let mut e = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        "an identical request is already in flight; try again shortly",
    );
    e.body.retry_after_ms = Some(STORE_RETRY_MS);
    e
}

async fn acquire_inflight(
    st: &AppState,
    auth: &WaitAuthed,
    key: IdemKey,
    deadline: Option<&WaitDeadline>,
) -> Result<(crate::state::InFlightGuard, bool), ApiError> {
    let lock_deadline = deadline
        .map(WaitDeadline::current_deadline)
        .unwrap_or_else(|| tokio::time::Instant::now() + ROUTE_EXEC_TIMEOUT);
    let wait_budget = lock_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(INFLIGHT_LOCK_MARGIN);
    match st.inflight.lock_within(key, wait_budget).await {
        Ok(locked) => Ok(locked),
        Err(_) => {
            let now = st.now();
            check_after_wait(st, auth, WaitTokenCheck::None, now)?;
            Err(inflight_retry_shortly())
        }
    }
}

/// Adds [`GATEWAY_CAPABILITIES_HEADER`] to every answer under
/// `/v1/workflows/`, whichever layer made it.
async fn list_capabilities(
    State(takes): State<HeaderValue>,
    req: Request,
    next: middleware::Next,
) -> Response {
    let listed = req.uri().path().starts_with("/v1/workflows/");
    let mut resp = next.run(req).await;
    if listed {
        resp.headers_mut()
            .insert(GATEWAY_CAPABILITIES_HEADER, takes);
    }
    resp
}

async fn not_found() -> ApiError {
    CoreError::NotFound("route".into()).into()
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(st): State<AppState>) -> Response {
    let backend_ready = st
        .cells
        .list_cells()
        .iter()
        .any(|c| c.status == tamma_brain_protocol::admin::CellStatus::Active);
    let mut body = serde_json::Map::new();
    let mut ready = st.audit.is_healthy() && backend_ready;
    for check in &st.readiness {
        let probe = check.probe.clone();
        // Probes may block on network I/O (e.g. a Redis PING).
        let ok = tokio::task::spawn_blocking(move || probe())
            .await
            .unwrap_or(false);
        ready &= ok;
        body.insert(format!("{}_ok", check.name), serde_json::Value::Bool(ok));
    }
    let (status, label) = if ready {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    };
    body.insert("status".into(), label.into());
    (status, Json(serde_json::Value::Object(body))).into_response()
}

/// Public build identity, so a client can record which backend served a run.
///
/// Only allow-listed fields: the gateway's crate version, the commit it was
/// built from, the backend kind, and the gateway and Elsa cell image digests
/// the deploy recorded after pulling.
/// Values come from the build and the deploy, never from requests. No
/// hostnames, addresses or per-seat data.
async fn version() -> Response {
    let info_dir = std::env::var_os("TAMMA_BRAIN_BUILD_INFO_DIR").map(std::path::PathBuf::from);
    let (brain_image, elsa_image) = match info_dir {
        Some(dir) => tokio::task::spawn_blocking(move || {
            (
                build_file(&dir, "brain_image"),
                build_file(&dir, "elsa_image"),
            )
        })
        .await
        .unwrap_or((None, None)),
        None => (None, None),
    };
    let body = serde_json::json!({
        "service": "tamma-brain-server",
        "version": env!("CARGO_PKG_VERSION"),
        "commit": commit_value(std::env::var("TAMMA_BRAIN_GIT_SHA").ok()),
        "backend": "elsa_cells",
        "brain_image": brain_image,
        "elsa_image": elsa_image,
    });
    (
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response()
}

/// Upper bound on a build-info file; an image ref with digest is ~120 bytes.
const MAX_BUILD_FILE_BYTES: u64 = 512;

/// Reads one deploy-recorded image digest (`dir/name`), or `None` if missing,
/// not a regular file, oversized, or not `<repo>@sha256:<64 hex>`.
fn build_file(dir: &std::path::Path, name: &str) -> Option<String> {
    use std::io::Read;
    let path = dir.join(name);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = String::new();
    file.take(MAX_BUILD_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_BUILD_FILE_BYTES {
        return None;
    }
    image_digest(&raw)
}

/// `<repo>@sha256:<64 lowercase hex>`, with a repo of image-name characters
/// that contains a `/`. Anything else (a URL, a credential) is never echoed.
fn image_digest(raw: &str) -> Option<String> {
    let v = raw.trim();
    let (repo, hex) = v.split_once("@sha256:")?;
    let repo_ok = !repo.is_empty()
        && repo.len() <= 160
        && repo.contains('/')
        && !repo.contains("://")
        && repo
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/:".contains(&b));
    let hex_ok = hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (repo_ok && hex_ok).then(|| v.to_owned())
}

/// A git commit: 7–40 hex characters, else `None`.
fn commit_value(raw: Option<String>) -> Option<String> {
    let v = raw?.trim().to_ascii_lowercase();
    let ok = (7..=40).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then_some(v)
}

async fn metrics_text(State(st): State<AppState>) -> Response {
    use std::sync::atomic::Ordering::Relaxed;
    let s = st.audit.stats();
    let body = st
        .metrics
        .render(s.written.load(Relaxed), s.dropped.load(Relaxed));
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

fn json_bytes(body: Arc<[u8]>, replay: bool) -> Response {
    let mut resp = (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body.to_vec(),
    )
        .into_response();
    if replay {
        resp.headers_mut()
            .insert(IDEMPOTENT_REPLAY_HEADER, HeaderValue::from_static("true"));
    }
    resp
}

fn encode<T: serde::Serialize>(v: &T) -> Result<Arc<[u8]>, ApiError> {
    serde_json::to_vec(v)
        .map(Arc::from)
        .map_err(|e| CoreError::Internal(e.to_string()).into())
}

fn event(kind: AuditKind, tenant: &str, seat: &str, now: u64, detail: &'static str) -> AuditEvent {
    AuditEvent {
        at_ms: now,
        kind,
        tenant_id: tenant.into(),
        seat_id: seat.into(),
        run_id: None,
        step_seq: None,
        stage_id: None,
        watermark_id: None,
        detail,
        test_seat: false,
    }
}

/// Record an anomaly signal; converts a resulting block into a 429.
fn signal(st: &AppState, seat: &str, s: Signal, now: u64) -> Result<(), ApiError> {
    st.anomaly.record(seat, s, now).map_err(|ms| {
        st.metrics.anomaly_blocked();
        ApiError::rate_limited(ms)
    })
}

/// Whether a refused receipt or answer counts as [`Signal::OutOfOrder`]: a
/// stale step or a conflict, but not a run the cell cannot read or is too old
/// for ([`CoreError::RunUnreadable`], [`CoreError::NeedsNewerCell`]). That is
/// the cell's trouble, and never a reason to block the seat.
fn is_out_of_order(e: &CoreError) -> bool {
    matches!(e, CoreError::StaleStep | CoreError::Conflict(_))
}

async fn register_device(
    State(st): State<AppState>,
    gate: SeatGate,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    WireJson(body): WireJson<RegisterDeviceRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    let proof = headers.get(DPOP_HEADER).and_then(|v| v.to_str().ok());
    let authorizer = headers
        .get(DPOP_AUTHORIZER_HEADER)
        .and_then(|v| v.to_str().ok());
    let resp = st
        .auth
        .register_device(
            &gate.claims,
            &gate.bearer,
            proof,
            authorizer,
            method.as_str(),
            uri.path(),
            &body,
            now,
        )
        .inspect_err(|_| st.metrics.auth_failure())?;
    st.audit(AuditEvent {
        test_seat: gate.claims.test_seat,
        ..event(
            AuditKind::DeviceRegistered,
            &gate.claims.tid,
            &gate.claims.sub,
            now,
            "device_registered",
        )
    });
    Ok((StatusCode::CREATED, Json(resp)).into_response())
}

fn cell_failure(st: &AppState, e: &CoreError) {
    if matches!(
        e,
        CoreError::CellUnavailable { .. }
            | CoreError::SubflowUnavailable { .. }
            | CoreError::CellUpstream(_)
    ) {
        st.metrics.cell_failure();
    }
}

/// Revoke a lost/compromised device. Seat callers may only revoke devices of
/// their own seat; the admin bearer may revoke any seat's device.
async fn revoke_device(
    State(st): State<AppState>,
    caller: RevokeCaller,
    WireJson(body): WireJson<RevokeDeviceRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    if !is_valid_id(&body.device_id) {
        return Err(CoreError::BadRequest("invalid device_id".into()).into());
    }
    // An admin revocation does not see the seat token, so it cannot say
    // whether the seat is a test seat; a seat revoking its own device can.
    let (tenant, seat, test_seat) = match caller {
        RevokeCaller::Admin => match (body.tenant_id, body.seat_id) {
            (Some(t), Some(s)) if is_valid_id(&t) && is_valid_id(&s) => (t, s, false),
            _ => {
                return Err(CoreError::BadRequest(
                    "admin revocation requires tenant_id and seat_id".into(),
                )
                .into())
            }
        },
        RevokeCaller::Seat(ctx) => {
            let foreign = body
                .tenant_id
                .as_deref()
                .is_some_and(|t| t != ctx.tenant_id)
                || body.seat_id.as_deref().is_some_and(|s| s != ctx.seat_id);
            if foreign {
                st.metrics.auth_failure();
                return Err(CoreError::Forbidden("cannot revoke a device of another seat").into());
            }
            (ctx.tenant_id, ctx.seat_id, ctx.test_seat)
        }
    };
    let revoked = st.auth.devices.revoke(&tenant, &seat, &body.device_id);
    if revoked {
        st.metrics.device_revoked();
        st.audit(AuditEvent {
            test_seat,
            ..event(
                AuditKind::DeviceRevoked,
                &tenant,
                &seat,
                now,
                "device_revoked",
            )
        });
    }
    Ok(Json(RevokeDeviceResponse { revoked }).into_response())
}

/// Erase a seat for account deletion (admin bearer only).
///
/// Removes every device of the seat (tombstoned for
/// [`SEAT_ERASE_GRACE_MS`](tamma_brain_core::auth::SEAT_ERASE_GRACE_MS), then
/// deleted), its GitHub App state, its runs in every Elsa cell of both pools
/// (`POST /internal/brain/v1/seats/erase`, signed with each pool's key,
/// `seat_busy` retried with bounded backoff), its tenant's cell pins in
/// Redis, and this replica's rate-limit, anomaly and watermark-ledger entries.
///
/// Fails closed: if any cell does not confirm, the answer is `503` and the
/// seat is not reported erased, so the caller retries. Idempotent: an erased
/// or unknown seat answers `{"erased":true}`. The `seat_erased` audit event
/// carries no tenant or seat id.
async fn erase_seat(
    State(st): State<AppState>,
    _admin: Admin,
    WireJson(body): WireJson<EraseSeatRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    if !is_valid_id(&body.tenant_id) || !is_valid_id(&body.seat_id) {
        return Err(CoreError::BadRequest("invalid tenant_id or seat_id".into()).into());
    }
    let (tenant, seat) = (body.tenant_id, body.seat_id);
    // Devices first: from here no new run can start for the seat.
    let devices = {
        let st = st.clone();
        let (t, s) = (tenant.clone(), seat.clone());
        // The Redis registry blocks on network I/O.
        tokio::task::spawn_blocking(move || st.auth.devices.erase_seat(&t, &s, now))
            .await
            .map_err(|_| CoreError::Internal("seat erasure aborted".into()))??
    };
    // GitHub App state of the seat: event queue, repo bindings, and any
    // installation link it made.
    {
        let st = st.clone();
        let seat_ref = tamma_brain_core::github::SeatRef::new(&tenant, &seat)?;
        tokio::task::spawn_blocking(move || st.github.store().erase_seat(&seat_ref))
            .await
            .map_err(|_| CoreError::Internal("seat erasure aborted".into()))??;
    }
    // Run data in the Elsa cells. Any cell that does not confirm fails the
    // whole erase (503): the caller keeps the job and retries.
    let cells = match st.backend.erase_seat(&tenant, &seat, now).await {
        Ok(done) => done,
        Err(e) => {
            st.metrics.seat_erase_failed();
            tracing::warn!("seat erase incomplete: a workflow cell did not confirm");
            return Err(e.into());
        }
    };
    // The tenant's cell pins (Redis with a shared store). Pins are placement
    // only: other seats' runs keep their cell, and the next new run is
    // placed again.
    let pins = {
        let st = st.clone();
        let t = tenant.clone();
        tokio::task::spawn_blocking(move || st.cells.forget_tenant(&t))
            .await
            .map_err(|_| CoreError::Internal("seat erasure aborted".into()))??
    };
    let key = seat_key(&tenant, &seat);
    st.limiter.forget(&key);
    st.test_seat_limiter.forget(&key);
    st.anomaly.forget(&key);
    st.engine.watermarker().forget_seat(&tenant, &seat);
    st.metrics.seat_erased();
    tracing::info!(
        devices,
        cells = cells.cells,
        cell_instances = cells.deleted,
        pins,
        "seat erased"
    );
    // No personal data: the event records that an erase happened, not whose.
    st.audit(event(AuditKind::SeatErased, "", "", now, "seat_erased"));
    Ok(Json(EraseSeatResponse {
        erased: true,
        logged: None,
    })
    .into_response())
}

/// `x-tamma-protocol-version` and `x-tamma-client-capabilities` into
/// `req`, as a start reads them (the catalog reads them the same way).
fn negotiate(headers: &HeaderMap, req: &mut StartRunRequest) -> Result<(), ApiError> {
    if let Some(hdr) = headers
        .get(PROTOCOL_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        if hdr != PROTOCOL_VERSION && hdr != PROTOCOL_VERSION_V2 && hdr != PROTOCOL_VERSION_V3 {
            return Err(
                CoreError::BadRequest("unsupported x-tamma-protocol-version".into()).into(),
            );
        }
        match req.protocol_version.as_deref() {
            None => req.protocol_version = Some(hdr.to_string()),
            Some(body_v) if body_v == hdr => {}
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version in body disagrees with x-tamma-protocol-version header"
                        .into(),
                )
                .into());
            }
        }
    }
    if let Some(v) = req.protocol_version.as_deref() {
        if v != PROTOCOL_VERSION && v != PROTOCOL_VERSION_V2 && v != PROTOCOL_VERSION_V3 {
            return Err(CoreError::BadRequest(
                "protocol_version must be 'v1', 'v2', or 'v3'".into(),
            )
            .into());
        }
    }
    merge_capability_headers(headers, req)
}

/// Every `x-tamma-client-capabilities` header into `req.capabilities`
/// ([`tamma_brain_protocol::merge_header_capabilities_all`]: known tokens
/// only, in a fixed order, within the bounds).
fn merge_capability_headers(
    headers: &HeaderMap,
    req: &mut StartRunRequest,
) -> Result<(), ApiError> {
    let mut cap_hdrs = Vec::new();
    for v in headers.get_all(CLIENT_CAPABILITIES_HEADER) {
        if cap_hdrs.len() >= tamma_brain_protocol::limits::MAX_CAPABILITIES {
            return Err(CoreError::BadRequest("too many capability headers".into()).into());
        }
        let s = v
            .to_str()
            .map_err(|_| CoreError::BadRequest("invalid x-tamma-client-capabilities".into()))?;
        cap_hdrs.push(s);
    }
    tamma_brain_protocol::merge_header_capabilities_all(req, cap_hdrs)
        .map_err(|m| CoreError::BadRequest(m.into()))?;
    Ok(())
}

/// The capabilities the client declares on this request, from its
/// `x-tamma-client-capabilities` headers alone (next-step and respond have
/// no `capabilities` field), read as a start reads them.
fn declared_capabilities(headers: &HeaderMap) -> Result<Vec<String>, ApiError> {
    let mut probe = StartRunRequest {
        workflow_id: String::new(),
        issue: tamma_brain_protocol::IssueContext {
            assumptions: None,
            title: String::new(),
            summary: String::new(),
            labels: Vec::new(),
            language: None,
        },
        client_request_id: None,
        protocol_version: None,
        run_context: None,
        capabilities: None,
        inputs: None,
        measured_failure: None,
    };
    merge_capability_headers(headers, &mut probe)?;
    Ok(probe.capabilities.unwrap_or_default())
}

/// A next-step or respond answer, for the client on this request: held
/// back with [`CoreError::StepNeedsClientUpdate`] (`422
/// PROTOCOL.UPDATE_REQUIRED`, `step_needs_client_update: …`) when
/// a step in it needs a capability the client did not declare
/// ([`tamma_brain_protocol::STEP_CAPABILITY_RULES`]): the step itself, or a
/// child's first step in a spawn. The cell checks capabilities only at
/// start, and another client of the seat may carry the run on.
///
/// Called on the answer as stored, after it is stored, and on every
/// replay of it: the run's position and the answer are kept, so the same
/// request from a client that declares the capability gets the same bytes.
///
/// Bytes that do not read back as a [`NextStepResponse`] are never sent
/// unchecked: `500`, as for any answer the gateway cannot read back.
///
/// `workflow_id`: the run's.
/// Idempotency fingerprint for a `next-step` or `respond` request.
///
/// Runs that opted into `approval_changes` include a domain tag so a rolled-back
/// gateway (`61250298`, which computes `sha256(&[body])` without the tag and has
/// no `approval_changes` replay check) gets `IdemOutcome::Conflict` (409) instead
/// of replaying a cached `request_changes` / `rework` answer to an older client,
/// without re-running the step or advancing the sequence. Non-opted-in runs keep
/// the exact `61250298` fingerprint.
fn request_fingerprint(encoded: &[u8], opted_in: bool) -> [u8; 32] {
    if opted_in {
        sha256(&[b"approval_changes\0", encoded])
    } else {
        sha256(&[encoded])
    }
}

fn deliver(
    body: Arc<[u8]>,
    replay: bool,
    workflow_id: &str,
    declared: &[String],
    opted_in: bool,
) -> Result<Response, ApiError> {
    let resp = serde_json::from_slice::<tamma_brain_protocol::NextStepResponse>(&body)
        .map_err(|e| CoreError::Internal(format!("stored answer does not read back: {e}")))?;
    let terminal = matches!(
        resp.decision,
        Decision::Complete(_) | Decision::Escalate(_) | Decision::Halt(_)
    );
    if opted_in
        && !terminal
        && !tamma_brain_protocol::client_declares(
            Some(declared),
            tamma_brain_protocol::CAPABILITY_APPROVAL_CHANGES,
        )
    {
        return Err(CoreError::StepNeedsClientUpdate(Some(
            tamma_brain_protocol::CAPABILITY_APPROVAL_CHANGES,
        ))
        .into());
    }
    refuse_lacking(&resp, workflow_id, declared)?;
    Ok(json_bytes(body, replay))
}

/// [`deliver`]'s check: refuses an answer that needs a capability the client
/// did not declare on this request.
pub(crate) fn refuse_lacking(
    resp: &tamma_brain_protocol::NextStepResponse,
    workflow_id: &str,
    declared: &[String],
) -> Result<(), CoreError> {
    let lacks = |d: &tamma_brain_protocol::StepDirective| {
        tamma_brain_protocol::step_lacks(&d.extras, &d.exact_calls, Some(declared))
    };
    let lacking = match &resp.decision {
        Decision::Execute(d) => lacks(d),
        // Engine 22: the flow a disputed refusal starts.
        Decision::SpawnSubWorkflows(s) => {
            tamma_brain_protocol::refusal_flow_lacks(workflow_id, &s.stage_id, Some(declared))
                .map(tamma_brain_protocol::StepLack::Capability)
                .or_else(|| s.children.iter().find_map(|c| lacks(&c.directive)))
        }
        // Engine 22: a `refusal_disputed` wait, or one with a measured
        // failure, only to a client that declares `refusal_dispute`.
        Decision::AwaitHuman(w) => w
            .lacks(workflow_id, Some(declared))
            .map(tamma_brain_protocol::StepLack::Capability),
        _ => None,
    };
    if let Some(lack) = lacking {
        return Err(CoreError::StepNeedsClientUpdate(match lack {
            tamma_brain_protocol::StepLack::Capability(c) => Some(c),
            tamma_brain_protocol::StepLack::UnknownParam { .. }
            | tamma_brain_protocol::StepLack::UnknownCall { .. } => None,
        }));
    }
    Ok(())
}

/// `GET /v1/workflows/catalog`: the workflows a start from this client could
/// pin, from the cell a start would go to. Authenticated, limited and
/// negotiated as a start, from the headers alone. Strong `ETag`;
/// `If-None-Match` gives `304`.
async fn workflow_catalog(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let now = st.now();
    let mut probe = StartRunRequest {
        workflow_id: String::new(),
        issue: tamma_brain_protocol::IssueContext {
            assumptions: None,
            title: String::new(),
            summary: String::new(),
            labels: Vec::new(),
            language: None,
        },
        client_request_id: None,
        protocol_version: None,
        run_context: None,
        capabilities: None,
        inputs: None,
        measured_failure: None,
    };
    negotiate(&headers, &mut probe)?;
    tamma_brain_core::engine::require_current_client(&probe)?;
    let resp = st
        .backend
        .catalog(&ctx, &probe, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    let body = encode(&resp)?;
    let etag = format!("\"{}\"", hex::encode(sha256(&[&body])));
    let fresh = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| tamma_brain_protocol::etag_matches(v, &etag));
    let mut out = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        json_bytes(body, false)
    };
    let h = out.headers_mut();
    h.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).map_err(|e| CoreError::Internal(e.to_string()))?,
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    Ok(out)
}

/// Hashes a `StartRunRequest` as sent, stripping negotiated fields
/// (`capabilities` and `protocol_version`) so an updated Desktop retrying the
/// same start with newer capabilities/protocol matches the original start.
fn start_request_hash(req: &StartRunRequest) -> Result<[u8; 32], ApiError> {
    let mut canonical = req.clone();
    canonical.capabilities = None;
    canonical.protocol_version = None;
    Ok(sha256(&[&encode(&canonical)?]))
}

/// Looks up the short-lived `Op::Start` cache (key unchanged from before
/// stable-start-id so pre-deploy entries still replay). Validates pool,
/// tenant, seat, ended status, device ownership, and sealed capabilities on
/// the stored response's run token before replaying.
fn lookup_short_start(
    st: &AppState,
    ctx: &tamma_brain_core::auth::AuthContext,
    key: &IdemKey,
    start_fp: &[u8; 32],
    legacy_fp: &[u8; 32],
    declared: &[String],
    now: u64,
) -> Result<Option<Response>, ApiError> {
    let outcome = match st.idem.lookup(key, start_fp, now) {
        IdemOutcome::Conflict if legacy_fp != start_fp => st.idem.lookup(key, legacy_fp, now),
        other => other,
    };
    match outcome {
        IdemOutcome::Hit(body) => {
            let stored: tamma_brain_protocol::StartRunResponse =
                serde_json::from_slice(&body).map_err(|_| store_unavailable())?;
            let claims = st
                .engine
                .tokens()
                .open_unchecked_expiry(&stored.run_token)?;
            if claims.pool != ctx.pool
                || claims.tenant_id != ctx.tenant_id
                || claims.seat_id != ctx.seat_id
            {
                return Ok(None);
            }
            let scope = *claims.run_id.as_bytes();
            let rec_ended = st
                .idem
                .start_record(&scope)
                .map_err(|_| store_unavailable())?
                .is_some_and(|r| r.ended);
            if rec_ended
                || st
                    .idem
                    .terminal(&scope)
                    .map_err(|_| store_unavailable())?
                    .is_some()
            {
                return Err(CoreError::InstanceFinished.into());
            }
            if claims.device_id != ctx.device_id {
                return Err(CoreError::RunOwnedByOtherDevice {
                    run_id: stored.run_id,
                }
                .into());
            }
            tamma_brain_core::engine::require_sealed_capabilities(&claims, declared)?;
            st.metrics.idempotent_replay();
            Ok(Some(json_bytes(body, true)))
        }
        IdemOutcome::Unavailable => Err(store_unavailable().into()),
        IdemOutcome::Conflict => Err(CoreError::StartRequestMismatch.into()),
        IdemOutcome::Miss => Ok(None),
    }
}

/// Handles a repeated `START` once a persistent `StartRecord` is known to exist.
/// Enforces the exact check order:
/// 1. Request hash -> `409 start_request_mismatch` (no `run_id`)
/// 2. Ended / terminal -> `409 instance_finished` (whichever device asks)
/// 3. Head exists (Point 5):
///    - Other device -> `409 run_owned_by_other_device` (with `run_id`)
///    - Same device -> read via `PATH_CONTINUE` on pinned cell (never `PATH_START`)
/// 4. Record without head (Point 6):
///    - Wait for pinned cell + inflight lock, re-check head/ended, then call
///      `PATH_START` with the same `run_id` sealed for `rec.device_id`, note head,
///      and return `409 run_owned_by_other_device` (with `run_id`) if another
///      device asked or `200 OK` if same device.
#[allow(clippy::too_many_arguments)]
async fn handle_existing_start(
    st: &AppState,
    auth: &WaitAuthed,
    deadline: Option<&Extension<WaitDeadline>>,
    req: &StartRunRequest,
    declared: &[String],
    run_id: uuid::Uuid,
    scope: [u8; 16],
    short_key: IdemKey,
    start_fp: [u8; 32],
    legacy_fp: [u8; 32],
    rec: StartRecord,
    mut now: u64,
    hold_inflight: bool,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let seat = ctx.seat_key();
    // 1. Request hash first (never leaks run_id on mismatch).
    if rec.request_hash != start_fp {
        return Err(CoreError::StartRequestMismatch.into());
    }
    // 2. Ended second (whichever device asks).
    if rec.ended
        || st
            .idem
            .terminal(&scope)
            .map_err(|_| store_unavailable())?
            .is_some()
    {
        return Err(CoreError::InstanceFinished.into());
    }
    // 3. Head exists (Point 5): never call cell PATH_START again.
    if let Some(head) = st.idem.head(&scope).map_err(|_| store_unavailable())? {
        if rec.device_id != ctx.device_id {
            return Err(CoreError::RunOwnedByOtherDevice {
                run_id: run_id.to_string(),
            }
            .into());
        }
        let waited = wait_pool(
            st,
            ctx.pool,
            PoolNeed::Pinned(&rec.cell_id),
            &seat,
            deadline.map(|Extension(d)| d),
        )
        .await?;
        if waited {
            now = st.now();
            check_after_wait(st, auth, WaitTokenCheck::None, now)?;
        }
        let resp = st
            .backend
            .replay_start_from_head(ctx, run_id, &head, declared, now)
            .await
            .inspect_err(|e| cell_failure(st, e))?;
        let body = encode(&resp)?;
        let _ = st.idem.store(short_key, start_fp, body.clone(), now);
        return Ok(json_bytes(body, false));
    }

    // 4. Record exists, no head yet (Point 6): wait for pinned cell and
    //    serialize on this gateway via inflight lock.
    let waited = wait_pool(
        st,
        ctx.pool,
        PoolNeed::Pinned(&rec.cell_id),
        &seat,
        deadline.map(|Extension(d)| d),
    )
    .await?;
    let (_inflight, contended) = if hold_inflight {
        let (g, c) = acquire_inflight(st, auth, short_key, deadline.map(|Extension(d)| d)).await?;
        (Some(g), c)
    } else {
        (None, false)
    };
    if waited || contended {
        now = st.now();
        check_after_wait(st, auth, WaitTokenCheck::None, now)?;
    }
    if let Some(resp) =
        lookup_short_start(st, ctx, &short_key, &start_fp, &legacy_fp, declared, now)?
    {
        return Ok(resp);
    }
    let fresh_rec = st
        .idem
        .start_record(&scope)
        .map_err(|_| store_unavailable())?;
    if fresh_rec.as_ref().is_some_and(|r| r.ended)
        || st
            .idem
            .terminal(&scope)
            .map_err(|_| store_unavailable())?
            .is_some()
    {
        return Err(CoreError::InstanceFinished.into());
    }
    if let Some(head) = st.idem.head(&scope).map_err(|_| store_unavailable())? {
        if rec.device_id != ctx.device_id {
            return Err(CoreError::RunOwnedByOtherDevice {
                run_id: run_id.to_string(),
            }
            .into());
        }
        let resp = st
            .backend
            .replay_start_from_head(ctx, run_id, &head, declared, now)
            .await
            .inspect_err(|e| cell_failure(st, e))?;
        let body = encode(&resp)?;
        let _ = st.idem.store(short_key, start_fp, body.clone(), now);
        return Ok(json_bytes(body, false));
    }
    if contended {
        return Err(inflight_retry_shortly());
    }

    // Call cell PATH_START with the same run_id on the pinned cell, sealed for
    // the device in the record so `continue` works immediately if another device asked.
    let outcome = match st
        .backend
        .start_with_id(
            ctx,
            req,
            run_id,
            Some(&rec.cell_id),
            Some(&rec.device_id),
            true,
            now,
        )
        .await
    {
        Ok(o) => o,
        Err(e) => {
            if is_definite_start_refusal(&e) {
                let _ = st.idem.start_release(&scope, &rec);
            }
            cell_failure(st, &e);
            return Err(e.into());
        }
    };
    match outcome {
        StartOutcome::Ended => {
            let _ = st.idem.start_mark_ended(&scope);
            Err(CoreError::InstanceFinished.into())
        }
        StartOutcome::AlreadyAdvanced => {
            if rec.device_id != ctx.device_id {
                Err(CoreError::RunOwnedByOtherDevice {
                    run_id: run_id.to_string(),
                }
                .into())
            } else {
                Err(CoreError::RunAlreadyAdvanced {
                    run_id: run_id.to_string(),
                }
                .into())
            }
        }
        StartOutcome::Started(resp) => {
            st.backend.note_heads(&resp.run_token, &[])?;
            if rec.device_id != ctx.device_id {
                return Err(CoreError::RunOwnedByOtherDevice {
                    run_id: run_id.to_string(),
                }
                .into());
            }
            let claims = st.engine.tokens().open_unchecked_expiry(&resp.run_token)?;
            tamma_brain_core::engine::require_sealed_capabilities(&claims, declared)?;
            let body = encode(&resp)?;
            let _ = st.idem.store(short_key, start_fp, body.clone(), now);
            Ok(json_bytes(body, false))
        }
    }
}

async fn start_run(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(mut req): WireJson<StartRunRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let mut now = st.now();
    let seat = ctx.seat_key();
    let start_fp = start_request_hash(&req)?;
    negotiate(&headers, &mut req)?;
    let declared = declared_capabilities(&headers)?;
    // Before any replay, limit or count.
    tamma_brain_core::engine::require_current_client(&req)?;

    let Some(cid) = req.client_request_id.clone() else {
        // No client_request_id: random run_id, unchanged from before.
        st.backend.validate_start_request(&req)?;
        let waited = wait_pool(
            &st,
            ctx.pool,
            PoolNeed::Active,
            &seat,
            deadline.as_ref().map(|Extension(d)| d),
        )
        .await?;
        if waited {
            now = st.now();
            check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
        }
        signal(&st, &seat, Signal::RunStarted, now)?;
        let resp = st
            .backend
            .start(ctx, &req, now)
            .await
            .inspect_err(|e| cell_failure(&st, e))?;
        st.backend.note_heads(&resp.run_token, &[])?;
        let body = encode(&resp)?;
        st.metrics.run_started(ctx.test_seat);
        st.audit(AuditEvent {
            test_seat: ctx.test_seat,
            run_id: Some(resp.run_id.clone()),
            step_seq: Some(resp.directive.step_seq),
            stage_id: Some(resp.directive.stage_id.clone()),
            watermark_id: Some(resp.directive.watermark_id.clone()),
            ..event(
                AuditKind::RunStarted,
                &ctx.tenant_id,
                &ctx.seat_id,
                now,
                "run_started",
            )
        });
        return Ok(json_bytes(body, false));
    };

    if cid.is_empty() || cid.len() > 128 {
        return Err(CoreError::BadRequest("invalid client_request_id".into()).into());
    }
    let scope_full = sha256(&[
        ctx.tenant_id.as_bytes(),
        b"\0",
        ctx.seat_id.as_bytes(),
        b"\0",
        cid.as_bytes(),
    ]);
    let mut short_scope = [0u8; 16];
    short_scope.copy_from_slice(&scope_full[..16]);
    let short_key = IdemKey {
        scope: short_scope,
        step_seq: 0,
        op: Op::Start,
    };
    let legacy_fp = sha256(&[&encode(&req)?]);
    let run_id = derive_start_run_id(ctx.pool, &ctx.tenant_id, &ctx.seat_id, &cid);
    let scope = *run_id.as_bytes();

    // 1. Short-lived Op::Start lookup (key unchanged for pre-deploy replay).
    if let Some(resp) =
        lookup_short_start(&st, ctx, &short_key, &start_fp, &legacy_fp, &declared, now)?
    {
        return Ok(resp);
    }

    // 2. Permanent StartRecord / terminal lookup (before pool wait).
    if let Some(rec) = st
        .idem
        .start_record(&scope)
        .map_err(|_| store_unavailable())?
    {
        return handle_existing_start(
            &st,
            &auth,
            deadline.as_ref(),
            &req,
            &declared,
            run_id,
            scope,
            short_key,
            start_fp,
            legacy_fp,
            rec,
            now,
            true,
        )
        .await;
    }
    if st
        .idem
        .terminal(&scope)
        .map_err(|_| store_unavailable())?
        .is_some()
    {
        return Err(CoreError::InstanceFinished.into());
    }

    // 3. New start (Point 7): validate before pool wait or claiming any record.
    st.backend.validate_start_request(&req)?;
    let waited = wait_pool(
        &st,
        ctx.pool,
        PoolNeed::Active,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let (_inflight, contended) = acquire_inflight(
        &st,
        &auth,
        short_key,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    if waited || contended {
        now = st.now();
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    if let Some(resp) =
        lookup_short_start(&st, ctx, &short_key, &start_fp, &legacy_fp, &declared, now)?
    {
        return Ok(resp);
    }
    if let Some(rec) = st
        .idem
        .start_record(&scope)
        .map_err(|_| store_unavailable())?
    {
        return handle_existing_start(
            &st,
            &auth,
            deadline.as_ref(),
            &req,
            &declared,
            run_id,
            scope,
            short_key,
            start_fp,
            legacy_fp,
            rec,
            now,
            false,
        )
        .await;
    }
    if contended {
        return Err(inflight_retry_shortly());
    }

    let cell = st.backend.assign_cell_for_start(ctx)?;
    let rec = StartRecord {
        device_id: ctx.device_id.clone(),
        request_hash: start_fp,
        cell_id: cell.cell_id.clone(),
        ended: false,
    };
    match st
        .idem
        .start_claim(&scope, &rec)
        .map_err(|_| store_unavailable())?
    {
        StartClaim::Existing(existing_rec) => {
            return handle_existing_start(
                &st,
                &auth,
                deadline.as_ref(),
                &req,
                &declared,
                run_id,
                scope,
                short_key,
                start_fp,
                legacy_fp,
                existing_rec,
                now,
                false,
            )
            .await;
        }
        StartClaim::Claimed => {}
    }

    // Dummy-run harvesting detection: release the claimed start record if refused.
    if let Err(e) = signal(&st, &seat, Signal::RunStarted, now) {
        let _ = st.idem.start_release(&scope, &rec);
        return Err(e);
    }
    let outcome = match st
        .backend
        .start_with_id(ctx, &req, run_id, Some(&cell.cell_id), None, false, now)
        .await
    {
        Ok(o) => o,
        Err(e) => {
            if is_definite_start_refusal(&e) {
                let _ = st.idem.start_release(&scope, &rec);
            }
            cell_failure(&st, &e);
            return Err(e.into());
        }
    };
    let resp = match outcome {
        StartOutcome::Started(resp) => *resp,
        StartOutcome::Ended => {
            let _ = st.idem.start_mark_ended(&scope);
            return Err(CoreError::InstanceFinished.into());
        }
        StartOutcome::AlreadyAdvanced => {
            return Err(CoreError::RunAlreadyAdvanced {
                run_id: run_id.to_string(),
            }
            .into());
        }
    };
    st.backend.note_heads(&resp.run_token, &[])?;
    let body = encode(&resp)?;
    match st.idem.store(short_key, start_fp, body.clone(), now) {
        IdemOutcome::Miss => {}
        IdemOutcome::Hit(existing) => return Ok(json_bytes(existing, true)),
        IdemOutcome::Unavailable => return Err(store_unavailable().into()),
        IdemOutcome::Conflict => return Err(CoreError::StartRequestMismatch.into()),
    }
    st.metrics.run_started(ctx.test_seat);
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(resp.run_id.clone()),
        step_seq: Some(resp.directive.step_seq),
        stage_id: Some(resp.directive.stage_id.clone()),
        watermark_id: Some(resp.directive.watermark_id.clone()),
        ..event(
            AuditKind::RunStarted,
            &ctx.tenant_id,
            &ctx.seat_id,
            now,
            "run_started",
        )
    });
    Ok(json_bytes(body, false))
}

/// What a cell run's answered step does to its position.
enum ChildWrite {
    /// Not a cell run: it keeps no position.
    Keep,
    /// Where the run now stands, and the bookmark the cell left it at.
    Set(RunPosition),
    /// The run has ended, and its terminal record is already claimed (the
    /// cell's own ending).
    Clear,
    /// The run ends with this answer: the answer is claimed as its
    /// terminal record with the step, once.
    End,
}

impl ChildWrite {
    fn as_write(&self) -> PositionWrite<'_> {
        match self {
            ChildWrite::Keep => PositionWrite::Keep,
            ChildWrite::Set(p) => PositionWrite::Set(p),
            ChildWrite::Clear => PositionWrite::Clear,
            ChildWrite::End => PositionWrite::End,
        }
    }
}

/// Whether `advanced` re-emits the step a token at `step_seq` was already
/// at: a live token with the same step sequence (only a cell's pure
/// re-emission leaves it so; every step taken moves it on).
fn reemitted(st: &AppState, advanced: &Advanced, step_seq: u32) -> bool {
    st.engine
        .tokens()
        .open_unchecked_expiry(&advanced.response.run_token)
        .is_ok_and(|c| c.step_seq == step_seq && !c.is_terminal())
}

/// Whether step `step_seq` of the run `scope` has been answered (its
/// high-water mark, or its kept position, is at or past it).
fn answered(st: &AppState, scope: &[u8; 16], step_seq: u32, now: u64) -> Result<bool, ApiError> {
    Ok(st
        .idem
        .high_water(scope, now)
        .map_err(|_| ApiError::from(store_unavailable()))?
        .is_some_and(|h| h >= step_seq))
}

/// The answer to a resume after the run moved on without it: nothing it
/// could return is on the run's chain, so it returns nothing, and the
/// client asks again with its newest token (or the parent's re-ask).
fn moved_on() -> CoreError {
    CoreError::Conflict("the run moved on; ask again with its newest token")
}

/// `evaluate` and `orc/decide` are about an open step. A step token of a full
/// run does not expire, so a run that has ended is refused here; whether the
/// step is still the open one, the cell tells by its bookmark.
fn require_not_ended(
    st: &AppState,
    claims: &tamma_brain_core::token::RunClaims,
) -> Result<(), ApiError> {
    if claims.cell.is_some() && (claims.is_terminal() || recorded_ending(st, claims)?.is_some()) {
        return Err(CoreError::StaleStep.into());
    }
    Ok(())
}

/// A cell run's terminal record (its one ending, as the answer that
/// carried it), once one was claimed. Never for another run: only cell
/// runs have one.
fn recorded_ending(
    st: &AppState,
    claims: &tamma_brain_core::token::RunClaims,
) -> Result<Option<Response>, ApiError> {
    if claims.cell.is_none() {
        return Ok(None);
    }
    Ok(st
        .idem
        .terminal(claims.run_id.as_bytes())
        .map_err(|_| ApiError::from(store_unavailable()))?
        .map(|record| json_bytes(record, false)))
}

/// The 503 for a store that cannot answer: nothing is known to be
/// recorded, and a retry is safe.
fn store_unavailable() -> CoreError {
    CoreError::StoreUnavailable {
        retry_after_ms: STORE_RETRY_MS,
    }
}

const STORE_RETRY_MS: u64 = 1_000;

/// Where a cell run stands after `advanced` answered its step `answered`,
/// written with its high-water mark: so a re-ask of a child's parent can
/// mint its token there again while the cell still reports the same
/// bookmark, and so the cell's own ending of any run is sealed from there.
fn child_position(st: &AppState, is_cell: bool, advanced: &Advanced, answered: u32) -> ChildWrite {
    if !is_cell {
        return ChildWrite::Keep;
    }
    if advanced.stored.is_some() {
        return ChildWrite::Clear;
    }
    let Ok(c) = st
        .engine
        .tokens()
        .open_unchecked_expiry(&advanced.response.run_token)
    else {
        // Never the case for a token this gateway just sealed. Whatever
        // is kept no longer matches the cell's bookmark, so a re-ask
        // answers 503, never a wrong token.
        return ChildWrite::Keep;
    };
    match &c.cell {
        Some(cur) if !c.is_terminal() => ChildWrite::Set(RunPosition {
            answered,
            step_seq: c.step_seq,
            prev_receipt_hash: c.prev_receipt_hash,
            total_steps: c.total_steps,
            run_started_ms: c.run_started_ms,
            bookmark: bookmark_tag(&cur.bookmark_token),
        }),
        _ if c.is_terminal() => ChildWrite::End,
        _ => ChildWrite::Clear,
    }
}

/// A run that ended with this answer has nothing to go on with.
fn over(st: &AppState, scope: &[u8; 16], written: &ChildWrite) {
    if matches!(written, ChildWrite::Clear | ChildWrite::End) {
        let _ = st.idem.head_drop(scope);
    }
}

/// [`crate::backend::ElsaCellBackend::note_heads`] of an answer; a run that
/// ended with it is over.
fn note_heads(
    st: &AppState,
    resp: &tamma_brain_protocol::NextStepResponse,
) -> Result<bool, ApiError> {
    let children = match &resp.decision {
        Decision::SpawnSubWorkflows(s) => s.children.as_slice(),
        _ => &[],
    };
    Ok(st.backend.note_heads(&resp.run_token, children)?)
}

async fn next_step(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(req): WireJson<NextStepRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let mut now = st.now();
    let declared = declared_capabilities(&headers)?;
    let seat = seat_key(&ctx.tenant_id, &ctx.seat_id);
    // The seal and the seat binding are checked before anything is read;
    // the token's expiry only after the cache. The cache is keyed on the
    // run, the step and the receipt's fingerprint (a next-step request has
    // no request id): the same receipt for the same step, sent again within
    // the replay window, is the same operation, and its answer is served
    // even when the token has since expired (the answer was lost).
    let claims = match st.engine.open_bound_unchecked_expiry(ctx, &req.run_token) {
        Ok(c) => c,
        Err(e) => {
            if matches!(
                e,
                CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
            ) {
                signal(&st, &seat, Signal::InvalidToken, now)?;
            }
            return Err(e.into());
        }
    };
    tamma_brain_core::engine::require_current_run(&claims)?;
    st.backend.require_not_replaced(&claims)?;
    tamma_brain_core::engine::require_sealed_capabilities(&claims, &declared)?;
    let workflow_id = claims.workflow_id.clone();
    let opted_in = claims.has_approval_changes();
    let key = IdemKey {
        scope: *claims.run_id.as_bytes(),
        step_seq: req.step_seq,
        op: Op::NextStep,
    };
    let fp = request_fingerprint(&encode(&req)?, opted_in);
    let cached = st.idem.lookup(&key, &fp, now);
    if let IdemOutcome::Hit(body) = cached {
        st.metrics.idempotent_replay();
        return deliver(body, true, &workflow_id, &declared, opted_in);
    }
    if let Err(e) = tamma_brain_core::engine::Engine::check_step_expiry(&claims, now) {
        // A receipt for a run that has ended gets its ending, whatever
        // the token's age.
        if let Some(ended) = recorded_ending(&st, &claims)? {
            return Ok(ended);
        }
        return Err(e.into());
    }
    match cached {
        IdemOutcome::Hit(_) | IdemOutcome::Miss => {}
        IdemOutcome::Unavailable => return Err(store_unavailable().into()),
        IdemOutcome::Conflict => {
            signal(&st, &seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::Conflict(tamma_brain_core::error::DIFFERENT_RECEIPT).into());
        }
    }
    if !claims.is_terminal() {
        if let Some(ended) = recorded_ending(&st, &claims)? {
            return Ok(ended);
        }
    }
    if st
        .idem
        .high_water(&key.scope, now)
        .map_err(|_| ApiError::from(store_unavailable()))?
        .is_some_and(|h| h >= req.step_seq)
    {
        // The step was answered. If that, or a later step, ended the run,
        // this receipt gets the ending; a run still alive moved on.
        if let Some(ended) = recorded_ending(&st, &claims)? {
            return Ok(ended);
        }
        signal(&st, &seat, Signal::OutOfOrder, now)?;
        return Err(CoreError::StaleStep.into());
    }
    let need = claims
        .cell_id
        .as_deref()
        .map_or(PoolNeed::Reachable, PoolNeed::Pinned);
    let waited = wait_pool(
        &st,
        claims.pool,
        need,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let (_inflight, contended) =
        acquire_inflight(&st, &auth, key, deadline.as_ref().map(|Extension(d)| d)).await?;
    if waited || contended {
        now = st.now();
        st.backend.require_not_replaced(&claims)?;
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    // Always re-check the idempotency store under the lock so a peer that
    // finished and freed the lock before we acquired it still replays.
    match st.idem.lookup(&key, &fp, now) {
        IdemOutcome::Hit(body) => {
            st.metrics.idempotent_replay();
            return deliver(body, true, &workflow_id, &declared, opted_in);
        }
        IdemOutcome::Unavailable => return Err(store_unavailable().into()),
        IdemOutcome::Conflict => {
            signal(&st, &seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::Conflict(tamma_brain_core::error::DIFFERENT_RECEIPT).into());
        }
        IdemOutcome::Miss => {}
    }
    if waited || contended {
        if let Some(ended) = check_after_wait(&st, &auth, WaitTokenCheck::Step(&claims), now)? {
            return Ok(ended);
        }
        if !claims.is_terminal() {
            if let Some(ended) = recorded_ending(&st, &claims)? {
                return Ok(ended);
            }
        }
        if st
            .idem
            .high_water(&key.scope, now)
            .map_err(|_| ApiError::from(store_unavailable()))?
            .is_some_and(|h| h >= req.step_seq)
        {
            if let Some(ended) = recorded_ending(&st, &claims)? {
                return Ok(ended);
            }
            signal(&st, &seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::StaleStep.into());
        }
    }
    if contended {
        return Err(inflight_retry_shortly());
    }
    let run_id = claims.run_id.to_string();
    let is_cell = claims.cell.is_some();
    let advanced = match st.backend.advance(ctx, claims, &req, &declared, now).await {
        Ok(a) => a,
        Err(e) => {
            cell_failure(&st, &e);
            if is_out_of_order(&e) {
                signal(&st, &seat, Signal::OutOfOrder, now)?;
            }
            return Err(e.into());
        }
    };
    let body = match &advanced.stored {
        Some(record) => record.clone(),
        None => encode(&advanced.response)?,
    };
    let scope = key.scope;
    let own = !is_cell || advanced.stored.is_some() || note_heads(&st, &advanced.response)?;
    let position = child_position(&st, is_cell, &advanced, req.step_seq);
    let written = st
        .idem
        .store_at(key, fp, body.clone(), position.as_write(), now);
    if !own {
        // The run went on elsewhere while the cell had this receipt.
        return Err(CoreError::TokenReplaced.into());
    }
    match written {
        IdemOutcome::Miss => over(&st, &scope, &position),
        IdemOutcome::Hit(existing) => {
            return deliver(existing, true, &workflow_id, &declared, opted_in)
        }
        IdemOutcome::Unavailable => return Err(store_unavailable().into()),
        IdemOutcome::Conflict => {
            return Err(CoreError::Conflict(tamma_brain_core::error::DIFFERENT_RECEIPT).into())
        }
    }
    let (kind, detail) = match &advanced.response.decision {
        Decision::Execute(_) => (AuditKind::StepAdvanced, "execute"),
        Decision::SpawnSubWorkflows(s) => {
            st.metrics
                .children_spawned(s.children.len() as u64, ctx.test_seat);
            (AuditKind::ChildrenSpawned, "spawn_sub_workflows")
        }
        Decision::Complete(_) => (AuditKind::RunCompleted, "complete"),
        Decision::Escalate(_) => (AuditKind::RunEscalated, "escalate"),
        Decision::Halt(_) => (AuditKind::RunHalted, "halt"),
        Decision::AwaitHuman(_) => (AuditKind::RunAwaitingHuman, "await_human"),
    };
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(run_id),
        step_seq: Some(req.step_seq),
        stage_id: advanced.next_stage_id.clone(),
        watermark_id: advanced.watermark_ids.first().cloned(),
        ..event(kind, &ctx.tenant_id, &ctx.seat_id, now, detail)
    });
    deliver(body, false, &workflow_id, &declared, opted_in)
}

async fn respond(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(req): WireJson<RespondRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let mut now = st.now();
    let declared = declared_capabilities(&headers)?;
    let seat = seat_key(&ctx.tenant_id, &ctx.seat_id);
    if let Some(cid) = &req.client_request_id {
        if cid.is_empty() || cid.len() > 128 {
            return Err(CoreError::BadRequest("invalid client_request_id".into()).into());
        }
    }
    let claims_res = st.engine.open_bound_unchecked_expiry(ctx, &req.run_token);
    let claims = match claims_res {
        Ok(c) => c,
        Err(e) => {
            if matches!(
                e,
                CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
            ) {
                signal(&st, &seat, Signal::InvalidToken, now)?;
            }
            return Err(e.into());
        }
    };
    tamma_brain_core::engine::require_current_run(&claims)?;
    st.backend.require_not_replaced(&claims)?;
    // Answers and resumes alike: nothing is looked up, stored or asked of
    // the cell for a request without a capability the run keeps.
    tamma_brain_core::engine::require_sealed_capabilities(&claims, &declared)?;
    let workflow_id = claims.workflow_id.clone();
    let opted_in = claims.has_approval_changes();
    let fp = request_fingerprint(&encode(&req)?, opted_in);
    let mut cid_conflict = false;
    // A resume (only `resume_state`) does not move the run on, and a
    // `step_waits_for_person` with it can be repeated. So it is never cached
    // under its request id, and every resume is answered fresh from the cell
    // and the kept positions.
    let cid_idem = match req
        .client_request_id
        .as_ref()
        .filter(|_| req.resume_state.is_none())
    {
        Some(cid) => {
            // Scope respond idempotency per run as well as per seat so two runs on the same
            // seat whose waits share a local wait_id (e.g. `wait-approve-1`) never collide.
            let scope_full = sha256(&[
                ctx.tenant_id.as_bytes(),
                b"\0",
                ctx.seat_id.as_bytes(),
                b"\0respond\0",
                claims.run_id.as_bytes(),
                b"\0",
                cid.as_bytes(),
            ]);
            let mut scope = [0u8; 16];
            scope.copy_from_slice(&scope_full[..16]);
            let key = IdemKey {
                scope,
                step_seq: 0,
                op: Op::Respond,
            };
            match st.idem.lookup(&key, &fp, now) {
                IdemOutcome::Hit(body) => {
                    // The answer as it was, child tokens included: the
                    // client keeps any newer tokens it has since.
                    st.metrics.idempotent_replay();
                    return deliver(body, true, &workflow_id, &declared, opted_in);
                }
                IdemOutcome::Unavailable => return Err(store_unavailable().into()),
                IdemOutcome::Conflict => {
                    cid_conflict = true;
                    None
                }
                IdemOutcome::Miss => Some(key),
            }
        }
        None => None,
    };
    let step_seq = claims.step_seq;
    let key = IdemKey {
        scope: *claims.run_id.as_bytes(),
        step_seq,
        op: Op::Respond,
    };
    let mut wait_conflict = false;
    match st.idem.lookup(&key, &fp, now) {
        IdemOutcome::Hit(body) => {
            st.metrics.idempotent_replay();
            return deliver(body, true, &workflow_id, &declared, opted_in);
        }
        IdemOutcome::Unavailable => return Err(store_unavailable().into()),
        IdemOutcome::Conflict => {
            wait_conflict = true;
        }
        IdemOutcome::Miss => {}
    }
    // Anything that was not a cached replay must still pass the token expiry check.
    tamma_brain_core::engine::Engine::check_resume_expiry(&claims, now, st.backend.run_ttl_ms())?;
    if cid_conflict {
        return Err(
            CoreError::Conflict("client_request_id reused with a different request").into(),
        );
    }
    if wait_conflict {
        // The answer that took the wait ended the run, and a client that
        // lost its reply asks again with the wait's token: a resume gets
        // the run's ending, as below.
        if req.resume_state.is_some() {
            if let Some(ended) = recorded_ending(&st, &claims)? {
                return Ok(ended);
            }
        }
        signal(&st, &seat, Signal::OutOfOrder, now)?;
        return Err(CoreError::Conflict(
            "a different response was already submitted for this wait",
        )
        .into());
    }
    if st
        .idem
        .high_water(&key.scope, now)
        .map_err(|_| ApiError::from(store_unavailable()))?
        .is_some_and(|h| h >= step_seq)
    {
        // A resume of a run that has ended gets its ending; one of a run
        // still alive past this step moved on.
        if req.resume_state.is_some() {
            if let Some(ended) = recorded_ending(&st, &claims)? {
                return Ok(ended);
            }
        }
        signal(&st, &seat, Signal::OutOfOrder, now)?;
        return Err(CoreError::StaleStep.into());
    }
    let need = claims
        .cell_id
        .as_deref()
        .map_or(PoolNeed::Reachable, PoolNeed::Pinned);
    let waited = wait_pool(
        &st,
        claims.pool,
        need,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    // Serialize concurrent answers (not read-only resumes) for this wait
    // within one gateway and always re-check the idempotency store under the
    // lock so a peer that finished and freed the lock beforehand still replays.
    // A contended duplicate re-checks auth and returns retryable 503 on cache
    // miss rather than calling the cell a second time.
    let (_inflight, contended) = if req.resume_state.is_none() {
        let (g, c) =
            acquire_inflight(&st, &auth, key, deadline.as_ref().map(|Extension(d)| d)).await?;
        (Some(g), c)
    } else {
        (None, false)
    };
    if waited || contended {
        now = st.now();
        st.backend.require_not_replaced(&claims)?;
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    if req.resume_state.is_none() || waited {
        if let Some(cid_key) = cid_idem {
            match st.idem.lookup(&cid_key, &fp, now) {
                IdemOutcome::Hit(body) => {
                    st.metrics.idempotent_replay();
                    return deliver(body, true, &workflow_id, &declared, opted_in);
                }
                IdemOutcome::Unavailable => return Err(store_unavailable().into()),
                IdemOutcome::Conflict => {
                    cid_conflict = true;
                }
                IdemOutcome::Miss => {}
            }
        }
        match st.idem.lookup(&key, &fp, now) {
            IdemOutcome::Hit(body) => {
                st.metrics.idempotent_replay();
                return deliver(body, true, &workflow_id, &declared, opted_in);
            }
            IdemOutcome::Unavailable => return Err(store_unavailable().into()),
            IdemOutcome::Conflict => {
                wait_conflict = true;
            }
            IdemOutcome::Miss => {}
        }
        if waited || contended {
            check_after_wait(&st, &auth, WaitTokenCheck::Resume(&claims), now)?;
        }
        if cid_conflict {
            return Err(
                CoreError::Conflict("client_request_id reused with a different request").into(),
            );
        }
        if wait_conflict {
            if req.resume_state.is_some() {
                if let Some(ended) = recorded_ending(&st, &claims)? {
                    return Ok(ended);
                }
            }
            signal(&st, &seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::Conflict(
                "a different response was already submitted for this wait",
            )
            .into());
        }
        if (waited || contended)
            && st
                .idem
                .high_water(&key.scope, now)
                .map_err(|_| ApiError::from(store_unavailable()))?
                .is_some_and(|h| h >= step_seq)
        {
            if req.resume_state.is_some() {
                if let Some(ended) = recorded_ending(&st, &claims)? {
                    return Ok(ended);
                }
            }
            signal(&st, &seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::StaleStep.into());
        }
    }
    if contended {
        return Err(inflight_retry_shortly());
    }
    let run_id = claims.run_id.to_string();
    let is_cell = claims.cell.is_some();
    let advanced = match st.backend.respond(ctx, claims, &req, &declared, now).await {
        Ok(a) => a,
        Err(e) => {
            cell_failure(&st, &e);
            if is_out_of_order(&e) {
                signal(&st, &seat, Signal::OutOfOrder, now)?;
            }
            return Err(e.into());
        }
    };
    let body = match &advanced.stored {
        Some(record) => record.clone(),
        None => encode(&advanced.response)?,
    };
    // The cell answered a resume with the step it was at, under the same
    // bookmark: nothing moved, so nothing is claimed. The step stays open
    // for the receipt that answers it, and the run's position stays where
    // it is (`ElsaCellBackend::respond` keeps the step sequence). A
    // receipt may have answered that step while the resume was out; then
    // the token it would return is used, and the client re-asks.
    if is_cell && reemitted(&st, &advanced, step_seq) {
        if answered(&st, &key.scope, step_seq, now)? {
            return Err(moved_on().into());
        }
    } else {
        // The run's terminal record (the cell's own ending, claimed once)
        // is the answer to every late answer, whatever it chose: nothing
        // is written under the step, where two of them would conflict.
        if advanced.stored.is_none() {
            let scope = key.scope;
            let own = !is_cell || note_heads(&st, &advanced.response)?;
            let position = child_position(&st, is_cell, &advanced, step_seq);
            let written = st
                .idem
                .store_at(key, fp, body.clone(), position.as_write(), now);
            if !own {
                return Err(CoreError::TokenReplaced.into());
            }
            match written {
                IdemOutcome::Miss => over(&st, &scope, &position),
                IdemOutcome::Hit(existing) => {
                    return deliver(existing, true, &workflow_id, &declared, opted_in)
                }
                IdemOutcome::Unavailable => return Err(store_unavailable().into()),
                IdemOutcome::Conflict => {
                    return Err(CoreError::Conflict(
                        "a different response was already submitted for this wait",
                    )
                    .into())
                }
            }
        }
        // A handover from the Orchestrator to the person keeps the same
        // wait_id (while advancing step_seq and the cell bookmark). Released
        // Desktops derive `client_request_id` from `(wait_id, choice)`, so
        // writing `cid_key` here would reject the person picking the same
        // choice with 409. The `(run_id, step_seq, Op::Respond)` entry stored
        // above still replays the Orchestrator's exact request (even after
        // the person later writes `cid_key`, since `key` returns on Hit
        // before `cid_conflict`) and conflicts on any different body for that
        // step.
        let same_wait_handover = matches!(
            &advanced.response.decision,
            Decision::AwaitHuman(w)
                if req.wait_id.as_deref() == Some(w.wait_id.as_str())
                    && w.options.iter().all(|o| !o.orchestrator)
        );
        // Two requests with one request id can both miss the cache: the
        // one whose write loses answers with what was stored.
        if let Some(cid_key) = cid_idem.filter(|_| !same_wait_handover) {
            match st.idem.store(cid_key, fp, body.clone(), now) {
                IdemOutcome::Miss => {}
                IdemOutcome::Hit(stored) => {
                    st.metrics.idempotent_replay();
                    return deliver(stored, true, &workflow_id, &declared, opted_in);
                }
                IdemOutcome::Conflict => {
                    return Err(CoreError::Conflict(
                        "client_request_id reused with a different request",
                    )
                    .into())
                }
                IdemOutcome::Unavailable => return Err(store_unavailable().into()),
            }
        }
    }
    let (kind, detail) = match &advanced.response.decision {
        Decision::Execute(_) => (AuditKind::RunResumed, "respond_execute"),
        Decision::SpawnSubWorkflows(s) => {
            st.metrics
                .children_spawned(s.children.len() as u64, ctx.test_seat);
            (AuditKind::ChildrenSpawned, "respond_spawn")
        }
        Decision::Complete(_) => (AuditKind::RunCompleted, "respond_complete"),
        Decision::Escalate(_) => (AuditKind::RunEscalated, "respond_escalate"),
        Decision::Halt(_) => (AuditKind::RunHalted, "respond_halt"),
        Decision::AwaitHuman(_) => (AuditKind::RunAwaitingHuman, "respond_await_human"),
    };
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(run_id),
        step_seq: Some(step_seq),
        stage_id: advanced.next_stage_id.clone(),
        watermark_id: advanced.watermark_ids.first().cloned(),
        ..event(kind, &ctx.tenant_id, &ctx.seat_id, now, detail)
    });
    deliver(body, false, &workflow_id, &declared, opted_in)
}

async fn run_events(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    WireJson(req): WireJson<RunEventsRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    let claims = open_for_read_unchecked_expiry(&st, &ctx, &req.run_token, now)?;
    st.backend.require_not_replaced(&claims)?;
    let resp = st
        .backend
        .events(&ctx, &claims, &req, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(claims.run_id.to_string()),
        ..event(
            AuditKind::EventsQueried,
            &ctx.tenant_id,
            &ctx.seat_id,
            now,
            "run_events",
        )
    });
    Ok(Json(resp).into_response())
}

async fn evaluate(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    WireJson(req): WireJson<EvaluateRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    let claims = open_for_read(&st, &ctx, &req.run_token, now)?;
    st.backend.require_not_replaced(&claims)?;
    require_not_ended(&st, &claims)?;
    let resp = st
        .backend
        .evaluate(&ctx, &claims, &req, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(claims.run_id.to_string()),
        ..event(
            AuditKind::Evaluated,
            &ctx.tenant_id,
            &ctx.seat_id,
            now,
            "evaluate",
        )
    });
    Ok(Json(resp).into_response())
}

async fn active_runs(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(req): WireJson<ActiveRunsRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let declared = declared_capabilities(&headers)?;
    let seat = ctx.seat_key();
    let waited = wait_pool(
        &st,
        ctx.pool,
        PoolNeed::Reachable,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let now = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    let resp = st
        .backend
        .active(ctx, &req, &declared, now, &st.metrics)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    Ok(Json(resp).into_response())
}

async fn open_runs(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(req): WireJson<OpenRunsRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let declared = declared_capabilities(&headers)?;
    if let Some(after) = &req.after {
        if uuid::Uuid::parse_str(&after.run_id).is_err()
            || i64::try_from(after.waiting_since_ms).is_err()
        {
            return Err(CoreError::BadRequest("invalid after".into()).into());
        }
    }
    let seat = ctx.seat_key();
    let waited = wait_pool(
        &st,
        ctx.pool,
        PoolNeed::Reachable,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let now = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    let resp = st
        .backend
        .open_runs(ctx, req.after, &declared, now, &st.metrics)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    Ok(Json(resp).into_response())
}

/// A cancel by the signed-in seat, without the run's token: the computer
/// that has it may be gone.
async fn cancel_open_run(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    WireJson(req): WireJson<CancelOpenRunRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let run_id = uuid::Uuid::parse_str(&req.run_id)
        .map_err(|_| CoreError::BadRequest("invalid run_id".into()))?;
    let seat = ctx.seat_key();
    let waited = wait_pool(
        &st,
        ctx.pool,
        PoolNeed::Reachable,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let now = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    let resp = st
        .backend
        .cancel_open_run(ctx, run_id, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    if resp.outcome == CancelOpenRunOutcome::Cancelled {
        st.audit(AuditEvent {
            test_seat: ctx.test_seat,
            run_id: Some(resp.run_id.clone()),
            ..event(
                AuditKind::RunHalted,
                &ctx.tenant_id,
                &ctx.seat_id,
                now,
                "cancel_open",
            )
        });
    }
    Ok(Json(resp).into_response())
}

/// The seat goes on with a run after its computer lost the last answer.
async fn continue_run(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    headers: HeaderMap,
    WireJson(req): WireJson<ContinueRunRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let declared = declared_capabilities(&headers)?;
    let run_id = uuid::Uuid::parse_str(&req.run_id)
        .map_err(|_| CoreError::BadRequest("invalid run_id".into()))?;
    let seat = ctx.seat_key();
    let pinned = st.backend.continue_pinned_cell(ctx, run_id);
    let need = pinned
        .as_deref()
        .map_or(PoolNeed::Reachable, PoolNeed::Pinned);
    let waited = wait_pool(
        &st,
        ctx.pool,
        need,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    let now = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now)?;
    }
    if let Err(ms) = st.continue_limiter.check(&seat, now) {
        st.metrics.rate_limited();
        return Err(ApiError::rate_limited(ms));
    }
    let resp = st
        .backend
        .continue_run(ctx, run_id, &declared, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    if resp.outcome == ContinueRunOutcome::Continued {
        st.audit(AuditEvent {
            test_seat: ctx.test_seat,
            run_id: Some(resp.run_id.clone()),
            ..event(
                AuditKind::RunContinued,
                &ctx.tenant_id,
                &ctx.seat_id,
                now,
                "continue",
            )
        });
    }
    Ok(Json(resp).into_response())
}

async fn cancel_run(
    State(st): State<AppState>,
    auth: WaitAuthed,
    deadline: Option<Extension<WaitDeadline>>,
    WireJson(req): WireJson<CancelRunRequest>,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    let mut now = st.now();
    let seat = ctx.seat_key();
    // A suspended run's token may be past its step expiry; it stays
    // cancellable for the run's whole time limit.
    let claims =
        match st
            .engine
            .open_bound_for_resume(ctx, &req.run_token, now, st.backend.run_ttl_ms())
        {
            Ok(c) => c,
            Err(e) => {
                if matches!(
                    e,
                    CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
                ) {
                    signal(&st, &seat, Signal::InvalidToken, now)?;
                }
                return Err(e.into());
            }
        };
    st.backend.require_not_replaced(&claims)?;
    let need = claims
        .cell_id
        .as_deref()
        .map_or(PoolNeed::Reachable, PoolNeed::Pinned);
    let waited = wait_pool(
        &st,
        claims.pool,
        need,
        &seat,
        deadline.as_ref().map(|Extension(d)| d),
    )
    .await?;
    if waited {
        now = st.now();
        st.backend.require_not_replaced(&claims)?;
        check_after_wait(&st, &auth, WaitTokenCheck::Resume(&claims), now)?;
    }
    let run_id = claims.run_id.to_string();
    let step_seq = claims.step_seq;
    let advanced = st
        .backend
        .cancel(ctx, claims, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    // The run's position went with its terminal record (or stays until a
    // receipt's ending lands). Its children keep theirs: a child the cell
    // cancelled with it is sealed from its own position when it is asked.
    let body = match &advanced.stored {
        Some(record) => record.clone(),
        None => encode(&advanced.response)?,
    };
    // The cell may report a run that had already ended another way; audit
    // the outcome it reports, not a halt.
    let kind = match &advanced.response.decision {
        Decision::Complete(_) => AuditKind::RunCompleted,
        Decision::Escalate(_) => AuditKind::RunEscalated,
        _ => AuditKind::RunHalted,
    };
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(run_id),
        step_seq: Some(step_seq),
        ..event(kind, &ctx.tenant_id, &ctx.seat_id, now, "cancel")
    });
    Ok(json_bytes(body, false))
}

async fn orc_decide(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    WireJson(req): WireJson<OrcDecideRequest>,
) -> Result<Response, ApiError> {
    let now = st.now();
    let claims = open_for_read(&st, &ctx, &req.run_token, now)?;
    st.backend.require_not_replaced(&claims)?;
    require_not_ended(&st, &claims)?;
    let resp = st
        .backend
        .orc_decide(&ctx, &claims, &req, now)
        .await
        .inspect_err(|e| cell_failure(&st, e))?;
    st.audit(AuditEvent {
        test_seat: ctx.test_seat,
        run_id: Some(claims.run_id.to_string()),
        ..event(
            AuditKind::OrcDecided,
            &ctx.tenant_id,
            &ctx.seat_id,
            now,
            "orc_decide",
        )
    });
    Ok(Json(resp).into_response())
}

fn open_for_read(
    st: &AppState,
    ctx: &tamma_brain_core::auth::AuthContext,
    sealed: &str,
    now: u64,
) -> Result<tamma_brain_core::token::RunClaims, ApiError> {
    st.engine.open_bound(ctx, sealed, now).map_err(|e| {
        if matches!(
            e,
            CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
        ) {
            if let Err(blocked) = signal(st, &ctx.seat_key(), Signal::InvalidToken, now) {
                return blocked;
            }
        }
        e.into()
    })
}

fn open_for_read_unchecked_expiry(
    st: &AppState,
    ctx: &tamma_brain_core::auth::AuthContext,
    sealed: &str,
    now: u64,
) -> Result<tamma_brain_core::token::RunClaims, ApiError> {
    st.engine
        .open_bound_for_resume(ctx, sealed, now, st.backend.run_ttl_ms())
        .map_err(|e| {
            if matches!(
                e,
                CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
            ) {
                if let Err(blocked) = signal(st, &ctx.seat_key(), Signal::InvalidToken, now) {
                    return blocked;
                }
            }
            e.into()
        })
}

#[cfg(test)]
mod version_tests {
    use super::{build_file, commit_value, image_digest, MAX_BUILD_FILE_BYTES};

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn build_files_are_read_safely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let digest = format!("ghcr.io/tam-ma/tamma-brain@sha256:{HEX}");
        std::fs::write(dir.path().join("brain_image"), format!("{digest}\n")).expect("fixture");
        assert_eq!(build_file(dir.path(), "brain_image"), Some(digest));
        // Missing, empty, oversized and malformed files report nothing.
        assert_eq!(build_file(dir.path(), "elsa_image"), None);
        std::fs::write(dir.path().join("empty"), "\n").expect("fixture");
        assert_eq!(build_file(dir.path(), "empty"), None);
        let padded = format!(
            "ghcr.io/tam-ma/tamma-brain@sha256:{HEX}{}",
            " ".repeat(usize::try_from(MAX_BUILD_FILE_BYTES).expect("small"))
        );
        std::fs::write(dir.path().join("big"), padded).expect("fixture");
        assert_eq!(build_file(dir.path(), "big"), None);
        std::fs::write(dir.path().join("url"), "redis://:pw@redis:6379/").expect("fixture");
        assert_eq!(build_file(dir.path(), "url"), None);
        std::fs::create_dir(dir.path().join("dir")).expect("fixture");
        assert_eq!(build_file(dir.path(), "dir"), None);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("brain_image"), dir.path().join("link"))
                .expect("fixture");
            assert_eq!(build_file(dir.path(), "link"), None);
        }
    }

    #[test]
    fn only_digests_and_commits_are_echoed() {
        let ok = format!("ghcr.io/tam-ma/tamma-elsa@sha256:{HEX}");
        assert_eq!(image_digest(&format!(" {ok}\n")), Some(ok));
        for bad in [
            "ghcr.io/tam-ma/tamma-elsa:main",
            "tamma-elsa@sha256:0123",
            "redis://:secret@host",
            &format!("http://user:pass/x@sha256:{HEX}"),
            "1:c2VjcmV0LWtleS1ieXRlcw",
            &format!("noslash@sha256:{HEX}"),
            &format!("ghcr.io/a b@sha256:{HEX}"),
            &format!("ghcr.io/tam-ma/x@sha256:{}", HEX.to_uppercase()),
        ] {
            assert_eq!(image_digest(bad), None, "{bad}");
        }
        assert_eq!(
            commit_value(Some(" 2C02468ABC ".into())).as_deref(),
            Some("2c02468abc")
        );
        assert_eq!(commit_value(None), None);
        assert_eq!(commit_value(Some("abc12".into())), None);
        assert_eq!(commit_value(Some(HEX.into())), None);
        assert_eq!(commit_value(Some("1:c2VjcmV0".into())), None);
        assert_eq!(commit_value(Some("ghijklm".into())), None);
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::drive_wait_timeout;
    use crate::state::WaitDeadline;
    use axum::{http::StatusCode, response::IntoResponse};
    use std::time::Duration;

    #[tokio::test]
    async fn wait_timeout_pauses_during_wait_and_cuts_slow_execution_at_10s() {
        tokio::time::pause();

        // 1. A 30 s wait followed by 5 s of execution must succeed (not 408).
        let started = tokio::time::Instant::now();
        let (deadline, rx) = WaitDeadline::new(started, Duration::from_secs(45));
        let resp = drive_wait_timeout(
            async move {
                // Brief pre-wait work so the initial 10 s timer is already
                // armed before `begin_wait` extends it.
                tokio::time::sleep(Duration::from_secs(1)).await;
                deadline.begin_wait(Duration::from_secs(45));
                tokio::time::sleep(Duration::from_secs(30)).await;
                deadline.finish_wait(Duration::from_secs(30));
                tokio::time::sleep(Duration::from_secs(5)).await;
                StatusCode::OK.into_response()
            },
            rx,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(started.elapsed() >= Duration::from_secs(36));
        assert!(started.elapsed() < Duration::from_secs(37));

        // 2. Execution over 10 s without a wait ends in 408 at 10 s.
        let started = tokio::time::Instant::now();
        let (deadline, rx) = WaitDeadline::new(started, Duration::from_secs(45));
        let resp = drive_wait_timeout(
            async move {
                tokio::time::sleep(Duration::from_secs(15)).await;
                drop(deadline);
                StatusCode::OK.into_response()
            },
            rx,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(started.elapsed() >= Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(11));

        // 3. After a 30 s wait, slow execution still times out at 40 s
        //    (30 s wait + 10 s execution), not at the 55 s hard cap.
        let started = tokio::time::Instant::now();
        let (deadline, rx) = WaitDeadline::new(started, Duration::from_secs(45));
        let resp = drive_wait_timeout(
            async move {
                deadline.begin_wait(Duration::from_secs(45));
                tokio::time::sleep(Duration::from_secs(30)).await;
                deadline.finish_wait(Duration::from_secs(30));
                tokio::time::sleep(Duration::from_secs(15)).await;
                StatusCode::OK.into_response()
            },
            rx,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(started.elapsed() >= Duration::from_secs(40));
        assert!(started.elapsed() < Duration::from_secs(41));

        tokio::time::resume();
    }
}
