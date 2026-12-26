//! Shared application state.

use std::{ops::Deref, sync::Arc, time::Duration};

use tamma_brain_core::{
    auth::{
        Authenticator, BootstrapPolicy, DeviceRegistry, DpopVerifier, ReplayStore, SeatVerifier,
    },
    cells::CellDirectory,
    engine::Engine,
    limits::{AnomalyConfig, AnomalyDetector, RateConfig, RateLimiter},
    pack::PlaybookRegistry,
    store::{AuditBackend, AuditEvent, IdempotencyStore, WriteBehindAuditor},
    token::TokenCodec,
    watermark::Watermarker,
};

use crate::{
    backend::{ElsaCellBackend, ElsaCellSettings},
    client_version::PlainVersion,
    github::{GitHubApp, GitHubSettings},
    metrics::Metrics,
};

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// A named readiness probe for an external dependency (e.g. `redis`). It may
/// block on network I/O, so `/readyz` runs it on the blocking pool. The name
/// is reported as `<name>_ok` in the `/readyz` body.
#[derive(Clone)]
pub struct ReadinessCheck {
    pub name: &'static str,
    pub probe: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ReadinessCheck {
    pub fn new(name: &'static str, probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            name,
            probe: Arc::new(probe),
        }
    }
}

/// Everything needed to build an [`AppState`].
pub struct BrainSettings {
    pub tokens: TokenCodec,
    pub watermark: Watermarker,
    pub seats: SeatVerifier,
    pub devices: Arc<dyn DeviceRegistry>,
    /// How a seat's first device may enrol (`RequireCnf` in production).
    pub device_bootstrap: BootstrapPolicy,
    pub rate: RateConfig,
    /// The stricter extra budget of an owner-made test seat
    /// ([`RateConfig::TEST_SEAT`] by default).
    pub test_seat_rate: RateConfig,
    pub anomaly: AnomalyConfig,
    pub dpop_max_skew_ms: u64,
    /// Single-use DPoP proof store. Must be shared across replicas in a
    /// multi-replica deployment (the in-memory default is per process).
    pub replay_store: Arc<dyn ReplayStore>,
    /// Idempotency + per-run high-water store. Must be shared across replicas
    /// in a multi-replica deployment to keep stale-token rejection global.
    pub idempotency: Arc<dyn IdempotencyStore>,
    pub audit_backend: Arc<dyn AuditBackend>,
    /// SHA-256 of the admin bearer; `None` disables the admin API.
    pub admin_token_sha256: Option<[u8; 32]>,
    pub clock: Clock,
    /// How to reach the Elsa cells. They have the flows; the gateway has none.
    pub cell_settings: ElsaCellSettings,
    /// Desktop + SaaS cell pools.
    pub cells: Arc<CellDirectory>,
    /// External dependency probes added to `/readyz` (empty in single-replica
    /// in-memory mode).
    pub readiness: Vec<ReadinessCheck>,
    /// The Tamma Desktop GitHub App (secrets + shared store).
    pub github: GitHubSettings,
    /// Lowest supported Tamma Desktop version (`None` = off).
    pub min_desktop_version: Option<PlainVersion>,
}

pub struct Inner {
    pub engine: Arc<Engine>,
    pub backend: ElsaCellBackend,
    pub cells: Arc<CellDirectory>,
    pub auth: Authenticator,
    pub limiter: RateLimiter,
    /// Second bucket that only test seats draw from.
    pub test_seat_limiter: RateLimiter,
    /// `POST /v1/workflows/continue`, per seat ([`RateConfig::CONTINUE`]).
    pub continue_limiter: RateLimiter,
    pub anomaly: AnomalyDetector,
    pub idem: Arc<dyn IdempotencyStore>,
    pub audit: WriteBehindAuditor,
    pub metrics: Metrics,
    pub admin_token_sha256: Option<[u8; 32]>,
    pub readiness: Vec<ReadinessCheck>,
    pub github: GitHubApp,
    pub min_desktop_version: Option<PlainVersion>,
    clock: Clock,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Inner {
    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn audit(&self, ev: AuditEvent) {
        self.audit.record(ev);
    }
}

impl AppState {
    /// Build the state and spawn the audit flusher (requires a Tokio runtime).
    pub fn new(s: BrainSettings) -> (Self, tokio::task::JoinHandle<()>) {
        let (audit, handle) =
            WriteBehindAuditor::spawn(s.audit_backend, 65_536, 512, Duration::from_millis(250));
        // The engine's keys seal run tokens and watermark briefs. It has no flows.
        let registry = Arc::new(PlaybookRegistry::empty());
        let engine = Arc::new(Engine::new(registry, s.tokens, s.watermark));
        let backend = ElsaCellBackend::new(
            engine.clone(),
            s.cells.clone(),
            s.cell_settings,
            s.idempotency.clone(),
        );
        let inner = Inner {
            engine,
            backend,
            cells: s.cells,
            auth: Authenticator {
                seats: s.seats,
                devices: s.devices,
                dpop: DpopVerifier::with_store(s.dpop_max_skew_ms, s.replay_store),
                bootstrap: s.device_bootstrap,
            },
            limiter: RateLimiter::new(s.rate),
            test_seat_limiter: RateLimiter::new(s.test_seat_rate),
            continue_limiter: RateLimiter::new(RateConfig::CONTINUE),
            anomaly: AnomalyDetector::new(s.anomaly),
            idem: s.idempotency,
            audit,
            metrics: Metrics::new(),
            admin_token_sha256: s.admin_token_sha256,
            readiness: s.readiness,
            github: GitHubApp::new(s.github),
            min_desktop_version: s.min_desktop_version,
            clock: s.clock,
        };
        (Self(Arc::new(inner)), handle)
    }

    /// Periodic housekeeping: TTL purges for every in-memory structure.
    pub fn spawn_maintenance(&self, every: Duration) -> tokio::task::JoinHandle<()> {
        let st = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let now = st.now();
                st.idem.purge_expired(now);
                st.auth.dpop.replay_store().purge(now);
                st.auth.devices.purge_erased(now);
                st.limiter.purge_idle(now);
                st.test_seat_limiter.purge_idle(now);
                st.continue_limiter.purge_idle(now);
                st.anomaly.purge_idle(now);
                st.github.store().purge_expired(now);
                st.github.waiters.purge();
                st.engine
                    .watermarker()
                    .purge_before(now.saturating_sub(7 * 24 * 3_600_000));
            }
        })
    }
}

impl AppState {
    /// Every hour, delete GitHub App data past its time; once a day (first
    /// after a few minutes) check the installation links
    /// ([`crate::github::cleanup`]). Safe on several replicas at once.
    pub fn spawn_github_cleanup(&self) -> tokio::task::JoinHandle<()> {
        use crate::github::cleanup;
        const HOUR: Duration = Duration::from_secs(3_600);
        let st = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(300)).await;
            let mut tick = tokio::time::interval(HOUR);
            for hour in 0..=u64::MAX {
                tick.tick().await;
                let now = st.now();
                let store = st.github.settings.store.clone();
                match tokio::task::spawn_blocking(move || store.sweep(now)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(error = %e, "github sweep failed"),
                    Err(_) => tracing::warn!("github sweep aborted"),
                }
                if hour % 24 != 0 {
                    continue;
                }
                let mode = st.github.settings.cleanup;
                match cleanup::check_links(&st.github.settings, now, mode).await {
                    Ok(r) => tracing::info!(
                        ?mode,
                        links = r.links,
                        idle = r.idle,
                        gone = r.gone,
                        moved = r.moved,
                        repos_gone = r.repos_gone,
                        suspended = r.suspended,
                        too_many = r.too_many,
                        unchecked = r.unchecked,
                        removed = r.removed,
                        "github links checked"
                    ),
                    Err(e) => tracing::warn!(error = %e, "github link check failed"),
                }
            }
        })
    }

    /// Poll the shared cell registry so drains, offlines and registrations
    /// made on other replicas take effect here within one interval. An idle
    /// tick is a single Redis `GET`. Without a registry this returns `None`.
    pub fn spawn_cell_sync(&self, every: Duration) -> Option<tokio::task::JoinHandle<()>> {
        if !self.cells.has_registry() {
            return None;
        }
        let cells = self.cells.clone();
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let cells = cells.clone();
                match tokio::task::spawn_blocking(move || cells.sync_from_registry()).await {
                    Ok(Ok(true)) => tracing::info!("cell registry changed; snapshots reloaded"),
                    Ok(Ok(false)) => {}
                    // Keep serving the last known snapshot; already logged by
                    // the store without sensitive detail.
                    Ok(Err(e)) => tracing::warn!(error = %e, "cell registry sync failed"),
                    Err(_) => tracing::warn!("cell registry sync task aborted"),
                }
            }
        }))
    }
}

/// Wall-clock [`Clock`].
pub fn system_clock() -> Clock {
    Arc::new(tamma_brain_core::now_ms)
}
