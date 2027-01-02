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
use tokio::sync::{watch, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, SemaphorePermit};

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

/// Default maximum seconds to hold a request when its pool (or pinned cell) is
/// intentionally closed.
pub const DEFAULT_CLOSED_POOL_WAIT_SECS: u64 = 45;
/// Maximum allowed `TAMMA_BRAIN_CLOSED_POOL_WAIT_SECS` (higher values are
/// clamped to 45 s so wait + 10 s execution stays under Desktop's 60 s timeout).
pub const MAX_CLOSED_POOL_WAIT_SECS: u64 = 45;
/// Default cap on requests held concurrently per pool waiting for a closed pool.
pub const DEFAULT_CLOSED_POOL_MAX_WAITERS: usize = 256;
/// Default cap on requests one seat may hold concurrently waiting for a closed
/// pool, so a single seat cannot exhaust its pool's waiting places.
pub const DEFAULT_CLOSED_POOL_MAX_WAITERS_PER_SEAT: usize = 8;
/// Normal execution timeout for seat routes (kept unchanged when no wait occurs).
pub const ROUTE_EXEC_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard upper bound for routes that wait on a closed pool (`10 s + 45 s = 55 s`,
/// below Desktop's 60 s HTTP request timeout).
pub const MAX_WAIT_ROUTE_TIMEOUT: Duration = Duration::from_secs(55);

/// Request-scoped timeout handle installed by the route timeout middleware.
/// Normal traffic keeps the 10 s [`ROUTE_EXEC_TIMEOUT`]; while a request
/// actually waits on a closed pool, the deadline is extended and then tightened
/// back to `started + 10 s + time_actually_waited` (capped at 55 s).
#[derive(Clone)]
pub struct WaitDeadline {
    started: tokio::time::Instant,
    hard_cap: tokio::time::Instant,
    tx: Arc<watch::Sender<tokio::time::Instant>>,
}

impl WaitDeadline {
    pub fn new(
        started: tokio::time::Instant,
        max_wait: Duration,
    ) -> (Self, watch::Receiver<tokio::time::Instant>) {
        let clamped_wait = max_wait.min(Duration::from_secs(MAX_CLOSED_POOL_WAIT_SECS));
        let max_total = (ROUTE_EXEC_TIMEOUT + clamped_wait).min(MAX_WAIT_ROUTE_TIMEOUT);
        let hard_cap = started + max_total;
        let initial = (started + ROUTE_EXEC_TIMEOUT).min(hard_cap);
        let (tx, rx) = watch::channel(initial);
        (
            Self {
                started,
                hard_cap,
                tx: Arc::new(tx),
            },
            rx,
        )
    }

    pub(crate) fn begin_wait(&self, max_wait: Duration) {
        let extended = (self.started + ROUTE_EXEC_TIMEOUT + max_wait).min(self.hard_cap);
        let _ = self.tx.send_replace(extended);
    }

    pub(crate) fn finish_wait(&self, waited: Duration) {
        let tightened = (self.started + ROUTE_EXEC_TIMEOUT + waited).min(self.hard_cap);
        let _ = self.tx.send_replace(tightened);
    }

    pub(crate) fn current_deadline(&self) -> tokio::time::Instant {
        *self.tx.borrow()
    }
}

struct ExtendGuard<'a> {
    deadline: &'a WaitDeadline,
    wait_started: tokio::time::Instant,
}

impl Drop for ExtendGuard<'_> {
    fn drop(&mut self) {
        self.deadline.finish_wait(self.wait_started.elapsed());
    }
}

/// Settings for holding requests while a cell pool is intentionally closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedPoolWaitConfig {
    /// Maximum time to hold a request (`Duration::ZERO` disables waiting).
    pub max_wait: Duration,
    /// Maximum concurrent held requests per pool; requests above this limit get
    /// `503` immediately without affecting the other pool.
    pub max_waiters: usize,
    /// Maximum concurrent held requests for a single seat.
    pub max_waiters_per_seat: usize,
}

impl Default for ClosedPoolWaitConfig {
    fn default() -> Self {
        Self {
            max_wait: Duration::from_secs(DEFAULT_CLOSED_POOL_WAIT_SECS),
            max_waiters: DEFAULT_CLOSED_POOL_MAX_WAITERS,
            max_waiters_per_seat: DEFAULT_CLOSED_POOL_MAX_WAITERS_PER_SEAT,
        }
    }
}

/// Bounded, event-driven waiter for intentionally closed cell pools.
/// Each pool has its own waiting budget and each seat is bounded individually.
pub struct ClosedPoolWait {
    max_wait: Duration,
    max_waiters_per_pool: usize,
    max_waiters_per_seat: usize,
    desktop_waiters: Semaphore,
    saas_waiters: Semaphore,
    per_seat: Mutex<HashMap<String, usize>>,
}

struct WaiterGuard<'a> {
    _pool_permit: SemaphorePermit<'a>,
    seat_key: String,
    per_seat: &'a Mutex<HashMap<String, usize>>,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.per_seat.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = map.get_mut(&self.seat_key) {
            if *count <= 1 {
                map.remove(&self.seat_key);
            } else {
                *count -= 1;
            }
        }
    }
}

impl ClosedPoolWait {
    pub fn new(cfg: ClosedPoolWaitConfig) -> Self {
        Self {
            max_wait: cfg
                .max_wait
                .min(Duration::from_secs(MAX_CLOSED_POOL_WAIT_SECS)),
            max_waiters_per_pool: cfg.max_waiters,
            max_waiters_per_seat: cfg.max_waiters_per_seat,
            desktop_waiters: Semaphore::new(cfg.max_waiters),
            saas_waiters: Semaphore::new(cfg.max_waiters),
            per_seat: Mutex::new(HashMap::new()),
        }
    }

    pub fn max_wait(&self) -> Duration {
        self.max_wait
    }

    fn pool_semaphore(&self, pool: CellPool) -> &Semaphore {
        match pool {
            CellPool::Desktop => &self.desktop_waiters,
            CellPool::Saas => &self.saas_waiters,
        }
    }

    fn try_acquire_waiter(&self, pool: CellPool, seat_key: &str) -> Option<WaiterGuard<'_>> {
        if self.max_waiters_per_seat == 0 {
            return None;
        }
        {
            let mut map = self.per_seat.lock().unwrap_or_else(|p| p.into_inner());
            let count = map.get(seat_key).copied().unwrap_or(0);
            if count >= self.max_waiters_per_seat {
                return None;
            }
            map.insert(seat_key.to_owned(), count + 1);
        }
        match self.pool_semaphore(pool).try_acquire() {
            Ok(permit) => Some(WaiterGuard {
                _pool_permit: permit,
                seat_key: seat_key.to_owned(),
                per_seat: &self.per_seat,
            }),
            Err(_) => {
                let mut map = self.per_seat.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(count) = map.get_mut(seat_key) {
                    if *count <= 1 {
                        map.remove(seat_key);
                    } else {
                        *count -= 1;
                    }
                }
                None
            }
        }
    }

    /// Number of requests currently parked waiting for `pool`.
    pub fn active_waiters_in(&self, pool: CellPool) -> usize {
        self.max_waiters_per_pool
            .saturating_sub(self.pool_semaphore(pool).available_permits())
    }

    /// Total number of requests currently parked waiting across both pools.
    pub fn active_waiters(&self) -> usize {
        self.active_waiters_in(CellPool::Desktop) + self.active_waiters_in(CellPool::Saas)
    }
}

/// Per-idempotency-key serialization within one gateway process so two
/// identical requests (e.g. a retry that arrived while the first was waiting
/// for a closed pool) do not execute concurrently against the cell: the first
/// stores its answer in the idempotency cache and the second replays it from
/// there.
///
/// Entries hold only [`Weak`] pointers and drop automatically on cancellation,
/// so nothing is ever left "in progress" when a client disconnects or fails.
#[derive(Default)]
pub struct InFlightLocks {
    map: Mutex<HashMap<IdemKey, Weak<tokio::sync::Mutex<()>>>>,
}

/// Returned by [`InFlightLocks::lock_within`] when another request holds the
/// per-key lock past the caller's remaining budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlightBusy;

impl InFlightLocks {
    /// Acquire the per-key lock within `max_wait`, returning `(guard, contended)`
    /// where `contended` is `true` if this caller actually waited behind another
    /// request holding the lock.
    ///
    /// Callers always check the idempotency store under this guard so a peer
    /// that finished and freed the lock beforehand still replays. When
    /// `contended` is `true` (or `Err(InFlightBusy)` is returned), callers must
    /// re-check authorization and must not forward a cache miss to the cell.
    pub async fn lock_within(
        &self,
        key: IdemKey,
        max_wait: Duration,
    ) -> Result<(InFlightGuard, bool), InFlightBusy> {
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
        match mutex.clone().try_lock_owned() {
            Ok(guard) => Ok((InFlightGuard { _guard: guard }, false)),
            Err(_) => {
                if max_wait.is_zero() {
                    return Err(InFlightBusy);
                }
                match tokio::time::timeout(max_wait, mutex.lock_owned()).await {
                    Ok(guard) => Ok((InFlightGuard { _guard: guard }, true)),
                    Err(_) => Err(InFlightBusy),
                }
            }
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

/// Messages of [`crate::blocks`] that one gateway works on at once, over all
/// seats. `tests/blocks_memory.rs` measures what so many of the biggest take.
pub const RUN_PLACES: usize = RUN_PLACES_PAID + RUN_PLACES_UNPAID;
/// Those for seats with the subscription. Neither kind takes one of the other.
pub const RUN_PLACES_PAID: usize = 30;
/// Those for all other seats.
pub const RUN_PLACES_UNPAID: usize = 10;
/// How many one seat can have, so that no seat takes every place.
pub const RUN_PLACES_PER_SEAT: usize = 8;
/// The same without the subscription.
pub const RUN_PLACES_PER_UNPAID_SEAT: usize = 4;
/// How long a message waits for a place. It is part of the route's timeout.
pub const RUN_PLACE_WAIT: Duration = Duration::from_secs(2);

/// The places for messages of [`crate::blocks`]. Who waits gets one in the
/// order of coming.
pub struct RunPlaces {
    paid: Arc<Semaphore>,
    unpaid: Arc<Semaphore>,
    /// Only seats with a message at work or waiting are kept alive.
    per_seat: Mutex<HashMap<String, Weak<Semaphore>>>,
}

/// One place. Dropping it gives it back, so an error, a timeout or an app
/// that goes away does too.
pub struct RunPlace {
    _all: OwnedSemaphorePermit,
    _seat: OwnedSemaphorePermit,
}

impl Default for RunPlaces {
    fn default() -> Self {
        Self {
            paid: Arc::new(Semaphore::new(RUN_PLACES_PAID)),
            unpaid: Arc::new(Semaphore::new(RUN_PLACES_UNPAID)),
            per_seat: Mutex::default(),
        }
    }
}

impl RunPlaces {
    fn of_seat(&self, seat_key: &str) -> Arc<Semaphore> {
        let mut map = self.per_seat.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(there) = map.get(seat_key).and_then(Weak::upgrade) {
            return there;
        }
        let fresh = Arc::new(Semaphore::new(RUN_PLACES_PER_SEAT));
        map.insert(seat_key.to_owned(), Arc::downgrade(&fresh));
        if map.len() > 256 {
            map.retain(|_, w| w.strong_count() > 0);
        }
        fresh
    }

    /// `None`: none was free within [`RUN_PLACE_WAIT`]. The seat's own place
    /// comes first: what waits for that one takes none from the others.
    ///
    /// `paid`: whether the seat has the subscription. A message without it
    /// takes two of the seat's own places, so the seat has at most
    /// [`RUN_PLACES_PER_SEAT`] of both kinds together, also while its
    /// subscription begins or ends.
    pub async fn take(&self, seat_key: &str, paid: bool) -> Option<RunPlace> {
        const UNPAID_TAKES: u32 = (RUN_PLACES_PER_SEAT / RUN_PLACES_PER_UNPAID_SEAT) as u32;
        let own = self.of_seat(seat_key);
        let (of_kind, takes) = match paid {
            true => (&self.paid, 1),
            false => (&self.unpaid, UNPAID_TAKES),
        };
        let both = async {
            let seat = own.acquire_many_owned(takes).await.ok()?;
            let all = of_kind.clone().acquire_owned().await.ok()?;
            Some(RunPlace {
                _all: all,
                _seat: seat,
            })
        };
        tokio::time::timeout(RUN_PLACE_WAIT, both).await.ok()?
    }

    /// How many are taken now.
    pub fn taken(&self) -> usize {
        let free = self.paid.available_permits() + self.unpaid.available_permits();
        RUN_PLACES.saturating_sub(free)
    }

    pub fn prune(&self) {
        let mut map = self.per_seat.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, w| w.strong_count() > 0);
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
    /// Lowest Tamma Desktop version allowed to start new runs (`None` = off).
    pub min_desktop_version_start: Option<PlainVersion>,
    /// First Tamma Desktop version that can pause a run for an update (`None` = off).
    pub desktop_pause_version: Option<PlainVersion>,
    /// New runs of `blocks.v1` may start ([`crate::blocks`]); off in
    /// production.
    pub blocks_v1: bool,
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
    pub min_desktop_version: Option<PlainVersion>,
    pub min_desktop_version_start: Option<PlainVersion>,
    pub desktop_pause_version: Option<PlainVersion>,
    /// New runs of `blocks.v1` may start ([`crate::blocks`]); off in
    /// production.
    pub blocks_v1: bool,
    pub closed_pool_wait: ClosedPoolWait,
    pub inflight: InFlightLocks,
    pub run_places: RunPlaces,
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
            min_desktop_version: s.min_desktop_version,
            min_desktop_version_start: s.min_desktop_version_start,
            desktop_pause_version: s.desktop_pause_version,
            blocks_v1: s.blocks_v1,
            closed_pool_wait: ClosedPoolWait::new(s.closed_pool_wait),
            inflight: InFlightLocks::default(),
            run_places: RunPlaces::default(),
            shutdown: watch::channel(false).0,
            clock: s.clock,
        };
        (Self(Arc::new(inner)), handle)
    }

    /// Signal graceful shutdown: immediately ends every closed-pool wait with
    /// `503 CELL.UNAVAILABLE` and prevents requests arriving afterwards from
    /// waiting.
    pub fn begin_shutdown(&self) {
        let _ = self.shutdown.send_replace(true);
    }

    /// If `pool` is intentionally closed for `need` (all registered cells are
    /// offline, or draining/offline for [`PoolNeed::Active`]), hold until a
    /// usable cell for `need` returns, the wait budget expires, or shutdown
    /// begins. A pinned request waits for its own pinned cell within the same
    /// maximum wait.
    ///
    /// Returns `Ok(true)` if the request actually waited and a usable cell
    /// returned, `Ok(false)` if no wait was needed (disabled, pool open, or
    /// unconfigured), and `Err(CellUnavailable)` on timeout, per-seat or
    /// per-pool waiter cap exceeded, or shutdown.
    pub async fn wait_for_pool(
        &self,
        pool: CellPool,
        need: PoolNeed<'_>,
        seat_key: &str,
        deadline: Option<&WaitDeadline>,
    ) -> Result<bool, CoreError> {
        let max_wait = self.closed_pool_wait.max_wait();
        if max_wait.is_zero() || !self.cells.is_pool_closed(pool, need) {
            return Ok(false);
        }
        let mut shutdown = self.shutdown.subscribe();
        if *shutdown.borrow_and_update() {
            return Err(self.cells.unavailable());
        }
        let Some(_permit) = self.closed_pool_wait.try_acquire_waiter(pool, seat_key) else {
            return Err(self.cells.unavailable());
        };
        let mut changed = self.cells.subscribe_pool(pool);
        // Re-check after subscribing so an update between the fast-path check
        // and `subscribe_pool` is never missed.
        let _ = *changed.borrow_and_update();
        if self.cells.has_usable_cell(pool, need) {
            return Ok(false);
        }
        let _extend = deadline.map(|d| {
            d.begin_wait(max_wait);
            ExtendGuard {
                deadline: d,
                wait_started: tokio::time::Instant::now(),
            }
        });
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
                    if self.cells.has_usable_cell(pool, need) {
                        return Ok(true);
                    }
                }
                () = &mut sleep => {
                    if self.cells.has_usable_cell(pool, need) {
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
                st.run_places.prune();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_deadline_adds_only_actual_wait_and_stays_under_60s() {
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let (d, mut rx) = WaitDeadline::new(started, Duration::from_secs(45));
        assert_eq!(*rx.borrow_and_update(), started + Duration::from_secs(10));

        // During a wait, deadline extends to cover the budget.
        d.begin_wait(Duration::from_secs(45));
        assert_eq!(*rx.borrow_and_update(), started + Duration::from_secs(55));

        // After actually waiting 20 s, deadline tightens to started + 10 s + 20 s = 30 s.
        d.finish_wait(Duration::from_secs(20));
        assert_eq!(*rx.borrow_and_update(), started + Duration::from_secs(30));

        // Higher configured waits clamp to 45 s (total capped at 55 s < 60 s).
        let (d_max, mut rx_max) = WaitDeadline::new(started, Duration::from_secs(90));
        d_max.begin_wait(Duration::from_secs(90));
        let cap = *rx_max.borrow_and_update();
        assert_eq!(cap, started + MAX_WAIT_ROUTE_TIMEOUT);
        assert_eq!(cap - started, Duration::from_secs(55));
        assert!(cap - started < Duration::from_secs(60));
        tokio::time::resume();
    }
}
