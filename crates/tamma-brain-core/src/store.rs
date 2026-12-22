//! Idempotency and write-behind audit telemetry.
//!
//! * [`IdempotencyStore`] — duplicate `(run_id, step_seq)` requests return the
//!   cached response bytes; a *different* request for an already-answered step
//!   is a conflict. A per-run high-water mark rejects stale tokens. The trait
//!   is synchronous because it sits on the hot path; a shared backend (Redis,
//!   Postgres) should front itself with a local cache.
//! * [`WriteBehindAuditor`] — requests enqueue events with a non-blocking
//!   `try_send`; a background task batches them into a pluggable
//!   [`AuditBackend`]. A slow audit database can never stall a step request;
//!   overflow is counted and dropped.

use std::{
    future::Future,
    pin::Pin,
    sync::{atomic::AtomicU64, Arc, Mutex},
};
#[cfg(feature = "runtime")]
use std::{sync::atomic::Ordering, time::Duration};

use dashmap::DashMap;
use serde::Serialize;
#[cfg(feature = "runtime")]
use tokio::sync::{mpsc, Notify};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Start,
    NextStep,
    Respond,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdemKey {
    pub scope: [u8; 16],
    pub step_seq: u32,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdemOutcome {
    /// Nothing cached (lookup) / our response was stored (store).
    Miss,
    /// Same request already answered: replay these bytes.
    Hit(Arc<[u8]>),
    /// A different request already claimed this key.
    Conflict,
}

/// Where a run stands once a step of it was answered: what a token minted
/// for it again must carry for the step and high-water checks to pass. Kept
/// with the run's high-water mark, for as long, and written in the same
/// store as the answer, so the two never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPosition {
    /// The step sequence of the answer this follows (its high-water mark).
    pub answered: u32,
    /// The run's next step sequence.
    pub step_seq: u32,
    /// The head of its receipt chain.
    pub prev_receipt_hash: [u8; 32],
    pub total_steps: u32,
    pub run_started_ms: u64,
}

impl RunPosition {
    const VERSION: u8 = 1;
    const LEN: usize = 1 + 4 + 4 + 32 + 4 + 8;

    /// Fixed-size bytes: a version, then the fields, little-endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(Self::LEN);
        v.push(Self::VERSION);
        v.extend_from_slice(&self.answered.to_le_bytes());
        v.extend_from_slice(&self.step_seq.to_le_bytes());
        v.extend_from_slice(&self.prev_receipt_hash);
        v.extend_from_slice(&self.total_steps.to_le_bytes());
        v.extend_from_slice(&self.run_started_ms.to_le_bytes());
        v
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != Self::LEN || b[0] != Self::VERSION {
            return None;
        }
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"));
        Some(Self {
            answered: u32_at(1),
            step_seq: u32_at(5),
            prev_receipt_hash: b[9..41].try_into().ok()?,
            total_steps: u32_at(41),
            run_started_ms: u64::from_le_bytes(b[45..53].try_into().ok()?),
        })
    }
}

/// A run's high-water mark and the position kept with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunMark {
    pub high_water: Option<u32>,
    pub position: Option<RunPosition>,
}

/// The store could not answer (Redis down or slow): retry later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreUnavailable;

pub trait IdempotencyStore: Send + Sync {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome;
    /// Insert-if-absent. Returns `Miss` when inserted.
    fn store(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        now_ms: u64,
    ) -> IdemOutcome {
        self.store_at(key, fingerprint, body, None, now_ms)
    }
    /// [`IdempotencyStore::store`], and when it wins a step, keeps
    /// `position` with the run's high-water mark in the same write.
    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: Option<&RunPosition>,
        now_ms: u64,
    ) -> IdemOutcome;
    /// Highest step sequence answered for a run scope.
    fn high_water(&self, scope: &[u8; 16]) -> Option<u32>;
    /// The run's high-water mark and position, or `Err` when the store
    /// cannot say (never guessed).
    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable>;
    fn purge_expired(&self, now_ms: u64) -> usize;
}

struct Cached {
    fingerprint: [u8; 32],
    body: Arc<[u8]>,
    stored_at_ms: u64,
}

pub struct InMemoryIdempotencyStore {
    entries: DashMap<IdemKey, Cached>,
    hwm: DashMap<[u8; 16], (u32, u64)>,
    /// Kept with `hwm`, written under its entry's lock.
    positions: DashMap<[u8; 16], (RunPosition, u64)>,
    ttl_ms: u64,
    hwm_ttl_ms: u64,
}

/// Default high-water retention: longer than any run token can live
/// (`run_ttl_ms` is validated per pack; Lite's use ≤ 24 h).
pub const DEFAULT_HIGH_WATER_TTL_MS: u64 = 48 * 3_600_000;

/// Run data (run events, and on Lite the run rows) is deleted this long after
/// the run's last activity. The privacy policy promises deletion within 48
/// hours of a run's last activity; the hour of margin covers the gateway's
/// maintenance interval and a late or retried Durable Object alarm.
pub const RUN_DATA_RETENTION_MS: u64 = 47 * 3_600_000;

/// Run data is deleted this long after the run started, however recently it
/// was active. The policy promises never more than 7 days after the run
/// starts; the hour of margin is as for [`RUN_DATA_RETENTION_MS`]. A run's
/// activity already ends within `run_ttl_ms` (≤ 48 h, enforced by pack
/// validation), so this cap is a backstop that does not depend on the engine.
pub const RUN_DATA_MAX_AGE_MS: u64 = 7 * 24 * 3_600_000 - 3_600_000;

impl InMemoryIdempotencyStore {
    /// `ttl_ms` bounds cached responses; high-water marks are kept for
    /// [`DEFAULT_HIGH_WATER_TTL_MS`].
    pub fn new(ttl_ms: u64) -> Self {
        Self::with_high_water_ttl(ttl_ms, DEFAULT_HIGH_WATER_TTL_MS)
    }

    /// `high_water_ttl_ms` must be at least the longest run-token lifetime,
    /// otherwise a stale token could be replayed after its mark is evicted.
    pub fn with_high_water_ttl(ttl_ms: u64, high_water_ttl_ms: u64) -> Self {
        Self {
            entries: DashMap::new(),
            hwm: DashMap::new(),
            positions: DashMap::new(),
            ttl_ms,
            hwm_ttl_ms: high_water_ttl_ms.max(ttl_ms),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl IdempotencyStore for InMemoryIdempotencyStore {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome {
        match self.entries.get(key) {
            Some(c) if now_ms.saturating_sub(c.stored_at_ms) < self.ttl_ms => {
                if crate::util::ct_eq(&c.fingerprint, fingerprint) {
                    IdemOutcome::Hit(c.body.clone())
                } else {
                    IdemOutcome::Conflict
                }
            }
            _ => IdemOutcome::Miss,
        }
    }

    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: Option<&RunPosition>,
        now_ms: u64,
    ) -> IdemOutcome {
        use dashmap::mapref::entry::Entry;
        let step_advancing =
            matches!(key.op, Op::NextStep | Op::Respond | Op::Cancel) && key.step_seq > 0;
        if !step_advancing {
            return match self.entries.entry(key) {
                Entry::Occupied(mut e) => {
                    if now_ms.saturating_sub(e.get().stored_at_ms) >= self.ttl_ms {
                        e.insert(Cached {
                            fingerprint,
                            body,
                            stored_at_ms: now_ms,
                        });
                        IdemOutcome::Miss
                    } else if crate::util::ct_eq(&e.get().fingerprint, &fingerprint) {
                        IdemOutcome::Hit(e.get().body.clone())
                    } else {
                        IdemOutcome::Conflict
                    }
                }
                Entry::Vacant(v) => {
                    v.insert(Cached {
                        fingerprint,
                        body,
                        stored_at_ms: now_ms,
                    });
                    IdemOutcome::Miss
                }
            };
        }

        // Lock the per-run high-water entry first so concurrent `/next-step`,
        // `/respond`, and `/cancel` calls for the same `(run_id, step_seq)`
        // are serialized and at most one operation can win the step.
        let target_hwm = if key.op == Op::Cancel {
            u32::MAX
        } else {
            key.step_seq
        };
        match self.hwm.entry(key.scope) {
            Entry::Occupied(mut h) => {
                // First allow idempotent replay of the exact winning op.
                if let Some(c) = self.entries.get(&key) {
                    if now_ms.saturating_sub(c.stored_at_ms) < self.ttl_ms {
                        return if crate::util::ct_eq(&c.fingerprint, &fingerprint) {
                            IdemOutcome::Hit(c.body.clone())
                        } else {
                            IdemOutcome::Conflict
                        };
                    }
                }
                let hwm_live = now_ms.saturating_sub(h.get().1) < self.hwm_ttl_ms;
                if hwm_live && h.get().0 >= key.step_seq {
                    return IdemOutcome::Conflict;
                }
                self.entries.insert(
                    key,
                    Cached {
                        fingerprint,
                        body,
                        stored_at_ms: now_ms,
                    },
                );
                let next_hwm = if hwm_live {
                    h.get().0.max(target_hwm)
                } else {
                    target_hwm
                };
                *h.get_mut() = (next_hwm, now_ms);
                if let Some(p) = position {
                    self.positions.insert(key.scope, (p.clone(), now_ms));
                }
                IdemOutcome::Miss
            }
            Entry::Vacant(hv) => {
                if let Some(c) = self.entries.get(&key) {
                    if now_ms.saturating_sub(c.stored_at_ms) < self.ttl_ms {
                        return if crate::util::ct_eq(&c.fingerprint, &fingerprint) {
                            IdemOutcome::Hit(c.body.clone())
                        } else {
                            IdemOutcome::Conflict
                        };
                    }
                }
                self.entries.insert(
                    key,
                    Cached {
                        fingerprint,
                        body,
                        stored_at_ms: now_ms,
                    },
                );
                if let Some(p) = position {
                    self.positions.insert(key.scope, (p.clone(), now_ms));
                }
                hv.insert((target_hwm, now_ms));
                IdemOutcome::Miss
            }
        }
    }

    fn high_water(&self, scope: &[u8; 16]) -> Option<u32> {
        self.hwm.get(scope).map(|h| h.0)
    }

    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable> {
        let live = |at: u64| now_ms.saturating_sub(at) < self.hwm_ttl_ms;
        Ok(RunMark {
            high_water: self.hwm.get(scope).filter(|h| live(h.1)).map(|h| h.0),
            position: self
                .positions
                .get(scope)
                .filter(|p| live(p.1))
                .map(|p| p.0.clone()),
        })
    }

    fn purge_expired(&self, now_ms: u64) -> usize {
        let before = self.entries.len();
        let ttl = self.ttl_ms;
        self.entries
            .retain(|_, c| now_ms.saturating_sub(c.stored_at_ms) < ttl);
        // Keep high-water marks longer than any token lives so stale tokens
        // stay rejected after their cached response has been evicted.
        let hwm_ttl = self.hwm_ttl_ms;
        self.hwm.retain(|_, h| now_ms.saturating_sub(h.1) < hwm_ttl);
        self.positions
            .retain(|_, p| now_ms.saturating_sub(p.1) < hwm_ttl);
        before - self.entries.len()
    }
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    DeviceRegistered,
    DeviceRevoked,
    SeatErased,
    RunStarted,
    StepAdvanced,
    ChildrenSpawned,
    RunCompleted,
    RunEscalated,
    RunHalted,
    RunAwaitingHuman,
    RunResumed,
    EventsQueried,
    Evaluated,
    OrcDecided,
    SecurityRejected,
}

/// Audit record. Contains identifiers only — never briefs, tokens or keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEvent {
    pub at_ms: u64,
    pub kind: AuditKind,
    pub tenant_id: String,
    pub seat_id: String,
    pub run_id: Option<String>,
    pub step_seq: Option<u32>,
    pub stage_id: Option<String>,
    pub watermark_id: Option<String>,
    pub detail: &'static str,
    /// The seat is an owner-made test seat (benchmarks), not a customer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test_seat: bool,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait AuditBackend: Send + Sync + 'static {
    fn write_batch(&self, batch: Vec<AuditEvent>) -> BoxFuture<'_, Result<(), String>>;
}

/// Test/dev backend that keeps events in memory.
#[derive(Default)]
pub struct InMemoryAuditBackend {
    events: Mutex<Vec<AuditEvent>>,
}

impl InMemoryAuditBackend {
    pub fn events(&self) -> Vec<AuditEvent> {
        self.events.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

impl AuditBackend for InMemoryAuditBackend {
    fn write_batch(&self, batch: Vec<AuditEvent>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.events
                .lock()
                .map_err(|_| "audit mutex poisoned".to_string())?
                .extend(batch);
            Ok(())
        })
    }
}

/// Emits audit events as structured `tracing` records (target `audit`).
#[derive(Default)]
pub struct TracingAuditBackend;

impl AuditBackend for TracingAuditBackend {
    fn write_batch(&self, batch: Vec<AuditEvent>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            for e in batch {
                tracing::info!(
                    target: "audit",
                    kind = ?e.kind,
                    tenant = %e.tenant_id,
                    seat = %e.seat_id,
                    run = e.run_id.as_deref().unwrap_or(""),
                    step_seq = e.step_seq.unwrap_or(0),
                    stage = e.stage_id.as_deref().unwrap_or(""),
                    detail = e.detail,
                    "audit"
                );
            }
            Ok(())
        })
    }
}

#[derive(Debug, Default)]
pub struct AuditStats {
    pub enqueued: AtomicU64,
    pub dropped: AtomicU64,
    pub written: AtomicU64,
    pub failed_batches: AtomicU64,
}

#[cfg(feature = "runtime")]
pub struct WriteBehindAuditor {
    tx: mpsc::Sender<AuditEvent>,
    stats: Arc<AuditStats>,
    shutdown: Arc<Notify>,
}

#[cfg(feature = "runtime")]
impl WriteBehindAuditor {
    /// Spawn the background flusher on the current Tokio runtime.
    pub fn spawn(
        backend: Arc<dyn AuditBackend>,
        capacity: usize,
        batch_size: usize,
        flush_every: Duration,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<AuditEvent>(capacity.max(1));
        let stats = Arc::new(AuditStats::default());
        let shutdown = Arc::new(Notify::new());
        let (st, sd) = (stats.clone(), shutdown.clone());
        let batch_size = batch_size.max(1);
        let handle = tokio::spawn(async move {
            let mut buf = Vec::with_capacity(batch_size);
            let mut tick = tokio::time::interval(flush_every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let stop = tokio::select! {
                    ev = rx.recv() => match ev {
                        Some(ev) => { buf.push(ev); buf.len() >= batch_size && { flush(&*backend, &mut buf, &st).await; false } }
                        None => true,
                    },
                    _ = tick.tick() => { flush(&*backend, &mut buf, &st).await; false }
                    _ = sd.notified() => true,
                };
                if stop {
                    while let Ok(ev) = rx.try_recv() {
                        buf.push(ev);
                    }
                    flush(&*backend, &mut buf, &st).await;
                    break;
                }
            }
        });
        (
            Self {
                tx,
                stats,
                shutdown,
            },
            handle,
        )
    }

    /// Non-blocking enqueue; drops (and counts) on overflow.
    pub fn record(&self, ev: AuditEvent) {
        match self.tx.try_send(ev) {
            Ok(()) => {
                self.stats.enqueued.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn stats(&self) -> &AuditStats {
        &self.stats
    }

    pub fn is_healthy(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Ask the flusher to drain and stop.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }
}

#[cfg(feature = "runtime")]
async fn flush(backend: &dyn AuditBackend, buf: &mut Vec<AuditEvent>, stats: &AuditStats) {
    if buf.is_empty() {
        return;
    }
    let batch = std::mem::take(buf);
    let n = batch.len() as u64;
    match backend.write_batch(batch).await {
        Ok(()) => {
            stats.written.fetch_add(n, Ordering::Relaxed);
        }
        Err(_) => {
            stats.failed_batches.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(events = n, "audit batch write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run's position is kept with its high-water mark, atomically with
    /// the answer, for as long as the mark: a token can be minted again at
    /// the step after it.
    #[test]
    fn a_position_is_kept_with_its_high_water_mark() {
        let s = InMemoryIdempotencyStore::with_high_water_ttl(1_000, 10_000);
        let scope = [7u8; 16];
        let body: Arc<[u8]> = Arc::from(&b"answer"[..]);
        assert_eq!(s.run_mark(&scope, 0), Ok(RunMark::default()));
        let p = RunPosition {
            answered: 1,
            step_seq: 2,
            prev_receipt_hash: [3; 32],
            total_steps: 1,
            run_started_ms: 5,
        };
        let key = |step_seq| IdemKey {
            scope,
            step_seq,
            op: Op::NextStep,
        };
        assert_eq!(
            s.store_at(key(1), [1; 32], body.clone(), Some(&p), 0),
            IdemOutcome::Miss
        );
        assert_eq!(
            s.run_mark(&scope, 0),
            Ok(RunMark {
                high_water: Some(1),
                position: Some(p.clone()),
            })
        );
        // A losing store changes nothing.
        let other = RunPosition {
            step_seq: 9,
            ..p.clone()
        };
        assert_eq!(
            s.store_at(key(1), [2; 32], body.clone(), Some(&other), 0),
            IdemOutcome::Conflict
        );
        assert_eq!(
            s.run_mark(&scope, 0).expect("mark").position,
            Some(p.clone())
        );
        // A step answered without a position keeps the older one, which
        // then no longer follows the mark.
        assert_eq!(s.store(key(2), [1; 32], body, 0), IdemOutcome::Miss);
        let mark = s.run_mark(&scope, 0).expect("mark");
        assert_eq!(mark.high_water, Some(2));
        assert_eq!(mark.position.map(|p| p.answered), Some(1));
        // Both go with the mark.
        assert_eq!(s.run_mark(&scope, 10_001), Ok(RunMark::default()));
        s.purge_expired(10_001);
        assert_eq!(s.run_mark(&scope, 0), Ok(RunMark::default()));
        // The wire form round-trips and refuses anything else.
        assert_eq!(RunPosition::decode(&p.encode()), Some(p.clone()));
        assert_eq!(RunPosition::decode(&p.encode()[1..]), None);
        let mut v = p.encode();
        v[0] = 9;
        assert_eq!(RunPosition::decode(&v), None);
    }

    fn idem_at(seq: u32) -> IdemKey {
        IdemKey {
            scope: [7; 16],
            step_seq: seq,
            op: Op::NextStep,
        }
    }

    #[test]
    fn idempotency_hit_conflict_and_high_water() {
        let s = InMemoryIdempotencyStore::new(10_000);
        let fp = [1u8; 32];
        assert_eq!(s.lookup(&idem_at(1), &fp, 0), IdemOutcome::Miss);
        let body: Arc<[u8]> = Arc::from(&b"{}"[..]);
        assert_eq!(s.store(idem_at(1), fp, body.clone(), 0), IdemOutcome::Miss);
        assert_eq!(
            s.lookup(&idem_at(1), &fp, 1),
            IdemOutcome::Hit(body.clone())
        );
        assert_eq!(s.lookup(&idem_at(1), &[2u8; 32], 1), IdemOutcome::Conflict);
        assert_eq!(
            s.store(idem_at(1), [2u8; 32], body, 1),
            IdemOutcome::Conflict
        );
        assert_eq!(s.high_water(&[7; 16]), Some(1));
        assert_eq!(s.lookup(&idem_at(1), &fp, 20_000), IdemOutcome::Miss, "ttl");
        assert_eq!(s.purge_expired(20_000), 1);
        assert_eq!(s.high_water(&[7; 16]), Some(1), "hwm outlives cache");
        // Still present well past the step TTL (parent/terminal tokens live up to run_ttl)...
        s.purge_expired(25 * 3_600_000);
        assert_eq!(s.high_water(&[7; 16]), Some(1));
        // ...and evicted only after the high-water retention.
        s.purge_expired(DEFAULT_HIGH_WATER_TTL_MS + 1);
        assert_eq!(s.high_water(&[7; 16]), None);
    }

    #[test]
    fn atomic_claim_across_ops_and_cancel_locks_run() {
        let s = InMemoryIdempotencyStore::new(10_000);
        let scope_a = [0xaa; 16];
        let body_a: Arc<[u8]> = Arc::from(&b"{\"decision\":\"cancel\"}"[..]);
        let body_b: Arc<[u8]> = Arc::from(&b"{\"decision\":\"execute\"}"[..]);
        let cancel_key = IdemKey {
            scope: scope_a,
            step_seq: 5,
            op: Op::Cancel,
        };
        let respond_key = IdemKey {
            scope: scope_a,
            step_seq: 5,
            op: Op::Respond,
        };
        let next_key = IdemKey {
            scope: scope_a,
            step_seq: 6,
            op: Op::NextStep,
        };
        assert_eq!(
            s.store(cancel_key, [1; 32], body_a.clone(), 100),
            IdemOutcome::Miss
        );
        // Same cancel request replays idempotently.
        assert_eq!(
            s.store(cancel_key, [1; 32], body_a.clone(), 101),
            IdemOutcome::Hit(body_a)
        );
        // Concurrent respond or later next-step on the same run loses atomically.
        assert_eq!(
            s.store(respond_key, [2; 32], body_b.clone(), 101),
            IdemOutcome::Conflict
        );
        assert_eq!(
            s.store(next_key, [3; 32], body_b.clone(), 101),
            IdemOutcome::Conflict
        );
        assert_eq!(s.high_water(&scope_a), Some(u32::MAX));

        // Reverse race: respond wins step 5, then cancel at step 5 loses atomically.
        let scope_b = [0xbb; 16];
        let r_key = IdemKey {
            scope: scope_b,
            step_seq: 5,
            op: Op::Respond,
        };
        let c_key = IdemKey {
            scope: scope_b,
            step_seq: 5,
            op: Op::Cancel,
        };
        assert_eq!(
            s.store(r_key, [4; 32], body_b.clone(), 100),
            IdemOutcome::Miss
        );
        assert_eq!(s.store(c_key, [5; 32], body_b, 101), IdemOutcome::Conflict);
        assert_eq!(s.high_water(&scope_b), Some(5));
    }

    struct Slow;
    impl AuditBackend for Slow {
        fn write_batch(&self, _batch: Vec<AuditEvent>) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(())
            })
        }
    }

    fn ev() -> AuditEvent {
        AuditEvent {
            at_ms: 0,
            kind: AuditKind::RunStarted,
            tenant_id: "t".into(),
            seat_id: "s".into(),
            run_id: None,
            step_seq: None,
            stage_id: None,
            watermark_id: None,
            detail: "",
            test_seat: false,
        }
    }

    #[cfg(feature = "runtime")]
    #[tokio::test]
    async fn write_behind_never_blocks_and_drains() {
        let mem = Arc::new(InMemoryAuditBackend::default());
        let (a, h) = WriteBehindAuditor::spawn(mem.clone(), 64, 8, Duration::from_millis(5));
        for _ in 0..20 {
            a.record(ev());
        }
        a.shutdown();
        h.await.expect("join");
        assert_eq!(mem.events().len(), 20);

        // A stalled backend: record() must still return immediately.
        let (slow, _h) = WriteBehindAuditor::spawn(Arc::new(Slow), 4, 1, Duration::from_millis(5));
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            slow.record(ev());
        }
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(slow.stats().dropped.load(Ordering::Relaxed) > 0);
    }
}
