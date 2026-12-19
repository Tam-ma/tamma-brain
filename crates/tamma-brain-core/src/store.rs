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
use tamma_brain_protocol::{limits::MAX_RUN_EVENTS, RunEvent};
#[cfg(feature = "runtime")]
use tokio::sync::{mpsc, Notify};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Start,
    NextStep,
    Respond,
    Cancel,
    Intervene,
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

pub trait IdempotencyStore: Send + Sync {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome;
    /// Insert-if-absent. Returns `Miss` when inserted.
    fn store(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        now_ms: u64,
    ) -> IdemOutcome;
    /// Highest step sequence answered for a run scope.
    fn high_water(&self, scope: &[u8; 16]) -> Option<u32>;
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
    ttl_ms: u64,
    hwm_ttl_ms: u64,
}

/// Default high-water retention: longer than any run token can live
/// (`run_ttl_ms` is validated per pack; reference packs use ≤ 24 h).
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

    fn store(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        now_ms: u64,
    ) -> IdemOutcome {
        use dashmap::mapref::entry::Entry;
        let step_advancing = matches!(
            key.op,
            Op::NextStep | Op::Respond | Op::Cancel | Op::Intervene
        ) && key.step_seq > 0;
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
                hv.insert((target_hwm, now_ms));
                IdemOutcome::Miss
            }
        }
    }

    fn high_water(&self, scope: &[u8; 16]) -> Option<u32> {
        self.hwm.get(scope).map(|h| h.0)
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
    RunIntervened,
    TriggerFired,
    TriggersPolled,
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

// ---------------------------------------------------------------------------
// Per-run lifecycle events (pack engine)
// ---------------------------------------------------------------------------

/// Per-run lifecycle events for pack-engine runs, served by
/// `POST /v1/workflows/events`. Elsa cells keep their own ledger. Ownership is
/// enforced by the caller (the request's run token is opened and bound to the
/// seat first), so lookups are by run id only.
///
/// In-memory and per-replica: events recorded on one replica are not visible
/// on another. A run's events are dropped [`RUN_DATA_RETENTION_MS`] after its
/// last event, or [`RUN_DATA_MAX_AGE_MS`] after its first, whichever is
/// sooner: hidden from [`list`](Self::list) at once, removed from memory by
/// the next [`purge_expired`](Self::purge_expired).
pub struct InMemoryRunEventLog {
    runs: DashMap<String, LoggedRun>,
    /// Monotonic last assigned `(seq, updated_at_ms)` per run, kept until
    /// `seq_ttl_ms` (`>= DEFAULT_HIGH_WATER_TTL_MS`, strictly longer than the
    /// 47h event payload purge) so live runs keep sequence continuity across
    /// event payload purges while expired/dead runs are garbage-collected.
    last_seq: DashMap<String, (u32, u64)>,
    ttl_ms: u64,
    max_age_ms: u64,
    seq_ttl_ms: u64,
}

struct LoggedRun {
    started_ms: u64,
    updated_ms: u64,
    next_seq: u32,
    events: Vec<RunEvent>,
}

impl Default for InMemoryRunEventLog {
    fn default() -> Self {
        Self::new(RUN_DATA_RETENTION_MS, RUN_DATA_MAX_AGE_MS)
    }
}

impl InMemoryRunEventLog {
    /// Drop a run `ttl_ms` after its last event or `max_age_ms` after its
    /// first.
    pub fn new(ttl_ms: u64, max_age_ms: u64) -> Self {
        Self {
            runs: DashMap::new(),
            last_seq: DashMap::new(),
            ttl_ms,
            max_age_ms,
            seq_ttl_ms: ttl_ms.max(DEFAULT_HIGH_WATER_TTL_MS),
        }
    }

    fn live(&self, r: &LoggedRun, now_ms: u64) -> bool {
        now_ms.saturating_sub(r.updated_ms) < self.ttl_ms
            && now_ms.saturating_sub(r.started_ms) < self.max_age_ms
    }

    /// Append `event` (its `seq` is assigned here, 1-based and monotonically
    /// increasing). Keeps at most `MAX_RUN_EVENTS` entries per run by retaining
    /// the first stored event and evicting the oldest intermediate events so
    /// later waits and `run.finished` are never dropped.
    pub fn append(&self, run_id: &str, mut event: RunEvent, now_ms: u64) {
        let mut entry = self
            .runs
            .entry(run_id.to_string())
            .or_insert_with(|| LoggedRun {
                started_ms: now_ms,
                updated_ms: now_ms,
                next_seq: self
                    .last_seq
                    .get(run_id)
                    .filter(|s| now_ms.saturating_sub(s.1) < self.seq_ttl_ms)
                    .map_or(0, |s| s.0),
                events: Vec::new(),
            });
        let run = entry.value_mut();
        if !run.events.is_empty() && !self.live(run, now_ms) {
            run.started_ms = now_ms;
            run.events.clear();
        }
        run.updated_ms = now_ms;
        let Some(seq) = run.next_seq.checked_add(1) else {
            return;
        };
        run.next_seq = seq;
        self.last_seq.insert(run_id.to_string(), (seq, now_ms));
        event.seq = seq;
        if run.events.len() >= MAX_RUN_EVENTS {
            run.events.remove(1);
        }
        run.events.push(event);
    }

    /// Events with `seq > after_seq`.
    pub fn list(&self, run_id: &str, after_seq: u32, now_ms: u64) -> Vec<RunEvent> {
        match self.runs.get(run_id) {
            Some(r) if self.live(&r, now_ms) => r
                .events
                .iter()
                .filter(|ev| ev.seq > after_seq)
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn purge_expired(&self, now_ms: u64) -> usize {
        let before = self.runs.len();
        self.runs.retain(|_, r| self.live(r, now_ms));
        let seq_ttl = self.seq_ttl_ms;
        self.last_seq
            .retain(|_, &mut (_, at)| now_ms.saturating_sub(at) < seq_ttl);
        before - self.runs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn run_ev() -> RunEvent {
        serde_json::from_value(serde_json::json!({
            "seq": 0, "at_ms": 0, "kind": "run.started"
        }))
        .expect("run event")
    }

    #[test]
    fn run_events_expire_after_idle_ttl_or_max_age() {
        // Idle: gone RUN_DATA_RETENTION_MS after the last event.
        let log = InMemoryRunEventLog::default();
        log.append("r1", run_ev(), 0);
        log.append("r1", run_ev(), 1_000);
        let idle_end = 1_000 + RUN_DATA_RETENTION_MS;
        assert_eq!(log.list("r1", 0, idle_end - 1).len(), 2);
        assert_eq!(log.purge_expired(idle_end - 1), 0);
        assert!(log.list("r1", 0, idle_end).is_empty(), "hidden at once");
        assert_eq!(log.purge_expired(idle_end), 1);

        // Active: still gone RUN_DATA_MAX_AGE_MS after the first event.
        let log = InMemoryRunEventLog::default();
        let mut t = 0;
        while t < RUN_DATA_MAX_AGE_MS {
            log.append("r2", run_ev(), t);
            t += 3_600_000;
        }
        assert!(log.list("r2", 0, RUN_DATA_MAX_AGE_MS).is_empty());
        assert_eq!(log.purge_expired(RUN_DATA_MAX_AGE_MS), 1);
        const { assert!(RUN_DATA_RETENTION_MS < 48 * 3_600_000) };
        const { assert!(RUN_DATA_MAX_AGE_MS < 7 * 24 * 3_600_000) };
    }

    #[test]
    fn run_events_retain_started_and_latest_past_max_run_events() {
        let log = InMemoryRunEventLog::default();
        log.append("long", run_ev(), 1);
        for i in 2..=300u32 {
            let kind = if i == 300 {
                "run.finished"
            } else {
                "stage.changed"
            };
            let ev: RunEvent = serde_json::from_value(serde_json::json!({
                "seq": 0, "at_ms": u64::from(i), "kind": kind
            }))
            .expect("ev");
            log.append("long", ev, u64::from(i));
        }
        let all = log.list("long", 0, 301);
        assert_eq!(all.len(), MAX_RUN_EVENTS);
        assert_eq!(all.first().expect("first").seq, 1);
        assert_eq!(all.first().expect("first").kind, "run.started");
        assert_eq!(all.last().expect("last").seq, 300);
        assert_eq!(all.last().expect("last").kind, "run.finished");
        let tail = log.list("long", 295, 301);
        let seqs: Vec<u32> = tail.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![296, 297, 298, 299, 300]);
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

    #[test]
    fn run_events_sequence_stays_monotonic_across_retention_purge() {
        let log = InMemoryRunEventLog::default();
        log.append("r-seq", run_ev(), 1_000);
        log.append("r-seq", run_ev(), 2_000);
        let initial = log.list("r-seq", 0, 2_001);
        assert_eq!(initial.len(), 2);
        let cursor = initial.last().expect("last").seq;
        assert_eq!(cursor, 2);

        // Idle retention purge removes the old event payload rows.
        let purged_at = 2_000 + RUN_DATA_RETENTION_MS;
        assert_eq!(log.purge_expired(purged_at), 1);
        assert!(log.list("r-seq", 0, purged_at).is_empty());

        // Appending `run.finished` after purge continues at seq = 3, so the
        // client's prior `after_seq = 2` cursor still receives it!
        let finished: RunEvent = serde_json::from_value(serde_json::json!({
            "seq": 0, "at_ms": purged_at + 10, "kind": "run.finished"
        }))
        .expect("finished");
        log.append("r-seq", finished, purged_at + 10);
        let seen = log.list("r-seq", cursor, purged_at + 20);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].seq, 3);
        assert_eq!(seen[0].kind, "run.finished");

        // Once idle past DEFAULT_HIGH_WATER_TTL_MS (48h), purge_expired
        // garbage-collects the sequence counter too so dead runs never leak.
        let gc_at = purged_at + 10 + DEFAULT_HIGH_WATER_TTL_MS;
        log.purge_expired(gc_at);
        assert!(log.last_seq.get("r-seq").is_none());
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
