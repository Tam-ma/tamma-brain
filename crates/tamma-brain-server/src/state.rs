//! Shared application state.

use std::{
    collections::HashMap,
    ops::Deref,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use tamma_brain_core::{
    auth::{
        Authenticator, BootstrapPolicy, DeviceRegistry, DpopVerifier, ReplayStore, SeatVerifier,
    },
    cells::{CellDirectory, PoolNeed},
    engine::Engine,
    limits::{AnomalyConfig, AnomalyDetector, RateConfig, RateLimiter},
    pack::PlaybookRegistry,
    store::{AuditBackend, AuditEvent, IdemKey, IdempotencyStore, WriteBehindAuditor},
    token::TokenCodec,
    watermark::Watermarker,
    CoreError,
};
use tamma_brain_protocol::CellPool;
use tokio::sync::{watch, OwnedMutexGuard, Semaphore};

use crate::{
    backend::{ElsaCellBackend, ElsaCellSettings},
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

/// Default maximum seconds to hold a request when its pool is intentionally
/// closed (all cells offline, or draining/offline for `start`).
pub const DEFAULT_CLOSED_POOL_WAIT_SECS: u64 = 45;
/// Maximum allowed `TAMMA_BRAIN_CLOSED_POOL_WAIT_SECS` (below Desktop's 60 s
/// request timeout).
pub const MAX_CLOSED_POOL_WAIT_SECS: u64 = 50;
/// Default cap on requests held concurrently waiting for a closed pool.
pub const DEFAULT_CLOSED_POOL_MAX_WAITERS: usize = 256;

/// Settings for holding requests while a cell pool is intentionally closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedPoolWaitConfig {
    /// Maximum time to hold a request (`Duration::ZERO` disables waiting).
    pub max_wait: Duration,
    /// Maximum concurrent held requests; requests above this limit get `503`
    /// immediately.
    pub max_waiters: usize,
}

impl Default for ClosedPoolWaitConfig {
    fn default() -> Self {
        Self {
            max_wait: Duration::from_secs(DEFAULT_CLOSED_POOL_WAIT_SECS),
            max_waiters: DEFAULT_CLOSED_POOL_MAX_WAITERS,
        }
    }
}

/// Bounded, event-driven waiter for intentionally closed cell pools.
pub struct ClosedPoolWait {
    max_wait: Duration,
    max_waiters: usize,
    waiters: Semaphore,
}

impl ClosedPoolWait {
    pub fn new(cfg: ClosedPoolWaitConfig) -> Self {
        Self {
            max_wait: cfg
                .max_wait
                .min(Duration::from_secs(MAX_CLOSED_POOL_WAIT_SECS)),
            max_waiters: cfg.max_waiters,
            waiters: Semaphore::new(cfg.max_waiters),
        }
    }

    pub fn max_wait(&self) -> Duration {
        self.max_wait
    }

    /// Number of requests currently parked waiting for a closed pool.
    pub fn active_waiters(&self) -> usize {
        self.max_waiters
            .saturating_sub(self.waiters.available_permits())
    }
}

/// Per-idempotency-key serialization so two identical requests (e.g. a retry
/// that arrived while the first was waiting for a closed pool) do not execute
/// concurrently against the cell: the first stores its answer in the
/// idempotency cache and the second replays it from there.
///
/// Entries hold only [`Weak`] pointers and drop automatically on cancellation,
/// so nothing is ever left "in progress" when a client disconnects or fails.
#[derive(Default)]
pub struct InFlightLocks {
    map: Mutex<HashMap<IdemKey, Weak<tokio::sync::Mutex<()>>>>,
}

impl InFlightLocks {
    pub async fn lock(&self, key: IdemKey) -> InFlightGuard {
        let mutex = {
            let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key, Arc::downgrade(&fresh));
                if map.len() > 256 {
                    map.retain(|_, w| w.strong_count() > 0);
                }
                fresh
            }
        };
        InFlightGuard {
            _guard: mutex.lock_owned().await,
        }
    }

    pub fn prune(&self) {
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, w| w.strong_count() > 0);
    }
}

pub struct InFlightGuard {
    _guard: OwnedMutexGuard<()>,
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
    /// Hold requests when their pool is intentionally closed (cell move).
    pub closed_pool_wait: ClosedPoolWaitConfig,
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
    pub closed_pool_wait: ClosedPoolWait,
    pub inflight: InFlightLocks,
    shutdown: watch::Sender<bool>,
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
            closed_pool_wait: ClosedPoolWait::new(s.closed_pool_wait),
            inflight: InFlightLocks::default(),
            shutdown: watch::channel(false).0,
            clock: s.clock,
        };
        (Self(Arc::new(inner)), handle)
    }

    /// Signal graceful shutdown: immediately ends every closed-pool wait with
    /// `503 CELL.UNAVAILABLE`.
    pub fn begin_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// If `pool` is intentionally closed for `need` (all registered cells are
    /// offline, or draining/offline for [`PoolNeed::Active`]), hold until a
    /// usable cell returns, the wait budget expires, or shutdown begins.
    ///
    /// Returns `Ok(true)` if the request waited and the pool reopened,
    /// `Ok(false)` if no wait was needed (including when disabled, open, or
    /// unconfigured), and `Err(CellUnavailable)` on timeout, waiter cap
    /// exceeded, or shutdown.
    pub async fn wait_for_pool(&self, pool: CellPool, need: PoolNeed) -> Result<bool, CoreError> {
        let max_wait = self.closed_pool_wait.max_wait();
        if max_wait.is_zero() || !self.cells.is_pool_closed(pool, need) {
            return Ok(false);
        }
        let mut shutdown = self.shutdown.subscribe();
        if *shutdown.borrow_and_update() {
            return Err(self.cells.unavailable());
        }
        let Ok(_permit) = self.closed_pool_wait.waiters.try_acquire() else {
            return Err(self.cells.unavailable());
        };
        let mut changed = self.cells.subscribe_pool(pool);
        // Re-check after subscribing so an update between the fast-path check
        // and `subscribe_pool` is never missed.
        let _ = *changed.borrow_and_update();
        if !self.cells.is_pool_closed(pool, need) {
            return Ok(false);
        }
        let sleep = tokio::time::sleep(max_wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow_and_update() {
                        return Err(self.cells.unavailable());
                    }
                }
                res = changed.changed() => {
                    if res.is_err() {
                        return Err(self.cells.unavailable());
                    }
                    let _ = *changed.borrow_and_update();
                    if !self.cells.is_pool_closed(pool, need) {
                        return Ok(true);
                    }
                }
                () = &mut sleep => {
                    if !self.cells.is_pool_closed(pool, need) {
                        return Ok(true);
                    }
                    return Err(self.cells.unavailable());
                }
            }
        }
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
                st.inflight.prune();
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
