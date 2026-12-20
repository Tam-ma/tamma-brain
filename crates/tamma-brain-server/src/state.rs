//! Shared application state.

use std::{ops::Deref, path::PathBuf, sync::Arc, time::Duration};

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    auth::{
        Authenticator, BootstrapPolicy, DeviceRegistry, DpopVerifier, ReplayStore, SeatVerifier,
    },
    cells::CellDirectory,
    engine::Engine,
    limits::{AnomalyConfig, AnomalyDetector, RateConfig, RateLimiter},
    pack::{CompiledPack, PlaybookRegistry},
    store::{AuditBackend, AuditEvent, IdempotencyStore, WriteBehindAuditor},
    token::TokenCodec,
    watermark::Watermarker,
};

use crate::{
    backend::{ElsaCellBackend, ElsaCellSettings, PackEngineBackend, WorkflowBackend},
    github::{GitHubApp, GitHubSettings},
    metrics::Metrics,
};

/// Which workflow backend serves decisions.
pub enum BackendChoice {
    /// In-process pack engine (default).
    Pack(Box<ServedPacks>),
    /// Signed forwarding to pool-isolated .NET Elsa cells. They have their
    /// own flows, so the gateway has no packs.
    ElsaCells(Box<ElsaCellSettings>),
}

/// The packs the pack engine starts with.
pub struct ServedPacks {
    pub active: CompiledPack,
    /// Older packs kept in `draining` state for in-flight runs and v1 clients
    /// (e.g. `reference@1.0.0` while `reference@1.1.0` is active).
    pub draining: Vec<CompiledPack>,
}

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
    /// Trusted Ed25519 keys for pack manifests.
    pub pack_keys: Vec<VerifyingKey>,
    pub pack_dir: Option<PathBuf>,
    pub clock: Clock,
    pub backend: BackendChoice,
    /// Desktop + SaaS cell pools (empty with the pack backend).
    pub cells: Arc<CellDirectory>,
    /// External dependency probes added to `/readyz` (empty in single-replica
    /// in-memory mode).
    pub readiness: Vec<ReadinessCheck>,
    /// The Tamma Desktop GitHub App (secrets + shared store).
    pub github: GitHubSettings,
}

pub struct Inner {
    pub engine: Arc<Engine>,
    pub backend: Arc<dyn WorkflowBackend>,
    pub cells: Arc<CellDirectory>,
    pub auth: Authenticator,
    pub limiter: RateLimiter,
    /// Second bucket that only test seats draw from.
    pub test_seat_limiter: RateLimiter,
    pub anomaly: AnomalyDetector,
    pub idem: Arc<dyn IdempotencyStore>,
    pub audit: WriteBehindAuditor,
    pub metrics: Metrics,
    pub admin_token_sha256: Option<[u8; 32]>,
    pub pack_keys: Vec<VerifyingKey>,
    pub pack_dir: Option<PathBuf>,
    pub readiness: Vec<ReadinessCheck>,
    pub github: GitHubApp,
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
        let now = (s.clock)();
        let (packs, cells) = match s.backend {
            BackendChoice::Pack(p) => (Some(*p), None),
            BackendChoice::ElsaCells(c) => (None, Some(*c)),
        };
        let registry = Arc::new(match packs {
            Some(p) => PlaybookRegistry::with_draining(p.active, p.draining, now),
            None => PlaybookRegistry::empty(),
        });
        let (audit, handle) =
            WriteBehindAuditor::spawn(s.audit_backend, 65_536, 512, Duration::from_millis(250));
        let engine = Arc::new(Engine::new(registry, s.tokens, s.watermark));
        let backend: Arc<dyn WorkflowBackend> = match cells {
            None => Arc::new(PackEngineBackend::new(engine.clone())),
            Some(settings) => Arc::new(ElsaCellBackend::new(
                engine.clone(),
                s.cells.clone(),
                settings,
            )),
        };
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
            anomaly: AnomalyDetector::new(s.anomaly),
            idem: s.idempotency,
            audit,
            metrics: Metrics::new(),
            admin_token_sha256: s.admin_token_sha256,
            pack_keys: s.pack_keys,
            pack_dir: s.pack_dir,
            readiness: s.readiness,
            github: GitHubApp::new(s.github),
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
                st.backend.purge_expired(now);
                st.limiter.purge_idle(now);
                st.test_seat_limiter.purge_idle(now);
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
