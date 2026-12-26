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
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{atomic::AtomicU64, Arc, Mutex},
};
#[cfg(feature = "runtime")]
use std::{sync::atomic::Ordering, time::Duration};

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
    /// The store could not be read or written (Redis down or slow): nothing
    /// is known to be recorded, so the answer is not sent. Retry later.
    Unavailable,
    /// The seat has an active erasure marker; nothing was written.
    SeatErased,
    /// The run's root index is closed or expired; nothing was written.
    RootClosed,
}

/// Owner metadata passed on guarded store writes so entries are indexed under
/// the seat and root run and refused when the seat is under erasure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOwner<'a> {
    pub tenant: &'a str,
    pub seat: &'a str,
    pub root_scope: [u8; 16],
    pub is_root: bool,
}

/// Counts returned by [`IdempotencyStore::erase_seat_runs`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeatRunEraseReport {
    pub roots_deleted: usize,
    pub keys_deleted: usize,
}

/// Default retention for an ended root's terminal records and index entries (7 days).
pub const DEFAULT_TERMINAL_TTL_MS: u64 = 7 * 24 * 3_600_000;

/// Where a child run stands once a step of it was answered: what a token
/// minted for it again must carry for the step and high-water checks to
/// pass, and the cell bookmark that answer left it at. Written in the same
/// store call as the answer and the high-water mark. It is kept for as long
/// as the run can still be asked for (no TTL: a cell run waiting on a
/// person has no deadline) and deleted when the run ends through the
/// gateway. A position is used only while the cell still reports that
/// bookmark, so one that is late, lost or kept past its mark is never
/// taken for where the child is.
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
    /// [`bookmark_tag`] of the cell bookmark the answer left the run at.
    pub bookmark: [u8; 16],
}

impl RunPosition {
    const VERSION: u8 = 2;
    const LEN: usize = 1 + 4 + 4 + 32 + 4 + 8 + 16;

    /// Fixed-size bytes: a version, then the fields, little-endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(Self::LEN);
        v.push(Self::VERSION);
        v.extend_from_slice(&self.answered.to_le_bytes());
        v.extend_from_slice(&self.step_seq.to_le_bytes());
        v.extend_from_slice(&self.prev_receipt_hash);
        v.extend_from_slice(&self.total_steps.to_le_bytes());
        v.extend_from_slice(&self.run_started_ms.to_le_bytes());
        v.extend_from_slice(&self.bookmark);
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
            bookmark: b[53..69].try_into().ok()?,
        })
    }
}

/// A short, domain-separated digest of a cell bookmark: what a position and
/// a parent token keep of it (the bookmark itself stays in the child's
/// token). The cell gives each suspension its own bookmark, so equal tags
/// mean the child is where it was.
pub fn bookmark_tag(bookmark: &str) -> [u8; 16] {
    let h = crate::util::sha256(&[b"tamma-brain-bookmark:v1\n", bookmark.as_bytes()]);
    h[..16].try_into().expect("16 bytes")
}

/// What a won step does to the run's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionWrite<'a> {
    /// Leave it as it is (root runs, and every write that is not a child's
    /// step).
    Keep,
    /// The child goes on: this is where it now stands.
    Set(&'a RunPosition),
    /// The child has ended: nothing will ask for it again.
    Clear,
    /// The run has ended with this very answer (an ending a receipt or an
    /// answer produces): the position goes, and the answer (`body`) is
    /// claimed as the run's terminal record in the same write, once. When
    /// the run already has one, nothing is written and the write is a
    /// `Hit` of that record.
    End,
}

/// A run's high-water mark and position, read together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunMark {
    pub high_water: Option<u32>,
    pub position: Option<RunPosition>,
}

/// What a run needs to go on after its client lost the last answer
/// (`POST /v1/workflows/continue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHead {
    /// The newest token noted for the run, sealed. On the full gateway it
    /// may be behind the run by a step (the run's position is exact) and
    /// holds nothing of the request.
    pub token: String,
    /// The run went on with a new token at this time: every token with an
    /// earlier `continued_at_ms` is refused. `0` when it never did.
    pub since_ms: u64,
}

/// The store could not answer (Redis down or slow): retry later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreUnavailable;

/// Result of an atomic read of a run's head and terminal record.
pub type HeadAndTerminal = (Option<RunHead>, Option<Arc<[u8]>>);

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
        self.store_at(key, fingerprint, body, PositionWrite::Keep, now_ms)
    }
    /// [`IdempotencyStore::store`], and when it wins a step, applies
    /// `position` to the run's position in the same write. A run with a
    /// terminal record answers an `End` or `Set` write with `Hit(record)`
    /// and writes nothing.
    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        now_ms: u64,
    ) -> IdemOutcome;
    /// Highest step sequence answered for a run scope: its mark while the
    /// mark lives, and never below the step its kept position follows (a
    /// position outlives the mark). `Err` when the store cannot say.
    fn high_water(&self, scope: &[u8; 16], now_ms: u64) -> Result<Option<u32>, StoreUnavailable>;
    /// The run's high-water mark and position, read at once, or `Err` when
    /// the store cannot say (never guessed).
    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable>;
    /// Deletes the positions of runs that have ended (a cancelled parent's
    /// children). Their terminal records stay.
    fn clear_positions(&self, scopes: &[[u8; 16]]) -> Result<(), StoreUnavailable>;
    /// The run's [`RunHead`]; `None` for a run that is over or was never
    /// noted.
    fn head(&self, scope: &[u8; 16]) -> Result<Option<RunHead>, StoreUnavailable>;
    /// Notes a token the run got, which has `since_ms`
    /// ([`RunHead::since_ms`], which stays). `false`, and nothing written,
    /// when the run went on after that: the token is one it left behind.
    fn head_note(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable>;
    /// The run goes on with `token`, which has `since_ms`, and with no token
    /// that has an earlier one. `false`, and nothing written, when it already went
    /// on at that time or later: of two computers that ask at once, one gets
    /// the run.
    fn head_renew(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable>;
    /// No token of the run with an earlier `since_ms` counts any more, and it
    /// has no newer one yet: a part of a run that went on. Nothing for a run
    /// without a head.
    fn head_raise(&self, scope: &[u8; 16], since_ms: u64) -> Result<(), StoreUnavailable>;
    /// The run is over.
    fn head_drop(&self, scope: &[u8; 16]) -> Result<(), StoreUnavailable>;
    fn purge_expired(&self, now_ms: u64) -> usize;
    /// The run's terminal record, once one was claimed. It holds the gateway's
    /// terminal response and proof. Kept until its root run ends plus
    /// [`DEFAULT_TERMINAL_TTL_MS`]. A store that keeps none (Lite: no cell
    /// runs) cannot say.
    fn terminal(&self, _scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        Err(StoreUnavailable)
    }
    /// Claims the run's terminal record: `record` when the run has none
    /// yet (and its position goes, in the same write), else the record it
    /// has. Either way the answer is the run's one record.
    fn claim_terminal(
        &self,
        _scope: &[u8; 16],
        _record: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, StoreUnavailable> {
        Err(StoreUnavailable)
    }
    /// [`Self::store_at`] guarded against writing after the seat was erased
    /// and indexed under `owner`.
    fn store_at_for_seat(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        _owner: RunOwner<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        self.store_at(key, fingerprint, body, position, now_ms)
    }
    /// [`Self::head_note`] when starting a new root run: may create the root's
    /// ownership index when it does not exist yet.
    fn head_start_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        self.head_note_for_seat(scope, token, since_ms, owner)
    }
    /// [`Self::head_note`] guarded against writing after the seat was erased
    /// and indexed under `owner`. Requires the root to already exist and be open.
    fn head_note_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        _owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        self.head_note(scope, token, since_ms)
    }
    /// [`Self::head_renew`] guarded against writing after the seat was erased
    /// and indexed under `owner`.
    fn head_renew_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        _owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        self.head_renew(scope, token, since_ms)
    }
    /// [`Self::head_raise`] guarded against writing after the seat was erased
    /// and indexed under `owner`.
    fn head_raise_for_seat(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
        _owner: RunOwner<'_>,
    ) -> Result<(), StoreUnavailable> {
        self.head_raise(scope, since_ms)
    }
    /// [`Self::claim_terminal`] guarded against writing after the seat was
    /// erased and indexed under `owner`. Returns `Ok(None)` when the seat is
    /// erased (nothing is written).
    fn claim_terminal_for_seat(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        _owner: RunOwner<'_>,
        _now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.claim_terminal(scope, record).map(Some)
    }
    /// Atomically claims the terminal record, closes the root (if root), and
    /// optionally records `cancel_meta` in the same operation (even if another
    /// request already won the terminal proof).
    fn claim_terminal_with_cancel_meta(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        cancel_meta: Option<Arc<[u8]>>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let won = self.claim_terminal_for_seat(scope, record, owner, now_ms)?;
        if won.is_some() {
            if let Some(meta) = cancel_meta {
                self.close_root_with_cancel_meta(owner, meta, now_ms)?;
            }
        }
        Ok(won)
    }
    /// Reads the run's head and terminal record together atomically.
    fn head_and_terminal(&self, scope: &[u8; 16]) -> Result<HeadAndTerminal, StoreUnavailable> {
        Ok((self.head(scope)?, self.terminal(scope).ok().flatten()))
    }
    /// Idempotently closes a root run (keeps its head until the closing
    /// deadline and starts the closing deadline on its index and indexed
    /// entries if still open). No proof is required.
    fn close_root(&self, _owner: RunOwner<'_>, _now_ms: u64) -> Result<(), StoreUnavailable> {
        Ok(())
    }
    /// Reads the root's saved cancel-by-id metadata (`outcome`, `ended`,
    /// `ended_code`, `done_actions`, `open_actions`), if recorded.
    fn cancel_meta(&self, _scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        Ok(None)
    }
    /// Atomically records the root's cancel-by-id metadata (clamped to the
    /// root's 7-day closing deadline and indexed for erasure) and closes the
    /// root if it is still open. Does nothing if the root is absent or expired
    /// or the seat is under erasure.
    fn close_root_with_cancel_meta(
        &self,
        owner: RunOwner<'_>,
        _meta: Arc<[u8]>,
        now_ms: u64,
    ) -> Result<(), StoreUnavailable> {
        self.close_root(owner, now_ms)
    }
    /// Deletes every run entry (heads, terminal records, positions, high-water
    /// marks, cached idempotency responses, and index entries) belonging to
    /// `(tenant, seat)` across all pools. Fails closed (`Err(StoreUnavailable)`)
    /// on store errors so the caller retries.
    fn erase_seat_runs(
        &self,
        _tenant: &str,
        _seat: &str,
    ) -> Result<SeatRunEraseReport, StoreUnavailable> {
        Ok(SeatRunEraseReport::default())
    }
    /// Atomically commits a `/v1/workflows/continue` ownership transfer: optional
    /// unrecorded position claim, parent and spawned child head renewals, and
    /// descendant head raises — all validated before the first write.
    ///
    /// Both production stores (`InMemoryIdempotencyStore` and
    /// `RedisIdempotencyStore`) override this with a single atomic operation.
    /// The default fallback exists for thin test wrappers that only forward the
    /// underlying primitive methods.
    fn commit_continue(
        &self,
        owner: RunOwner<'_>,
        since_ms: u64,
        position: Option<ContinuePosition<'_>>,
        renews: &[ContinueHeadRenew<'_>],
        raises: &[ContinueHeadRaise],
        now_ms: u64,
    ) -> Result<ContinueCommitOutcome, StoreUnavailable> {
        if let Some(pos) = position {
            match self.store_at_for_seat(
                pos.key,
                pos.fingerprint,
                pos.body,
                PositionWrite::Set(pos.position),
                owner,
                now_ms,
            ) {
                IdemOutcome::Miss => {}
                IdemOutcome::SeatErased => return Ok(ContinueCommitOutcome::SeatErased),
                IdemOutcome::RootClosed => return Ok(ContinueCommitOutcome::RootClosed),
                IdemOutcome::Unavailable => return Err(StoreUnavailable),
                IdemOutcome::Hit(_) | IdemOutcome::Conflict => {
                    return Ok(ContinueCommitOutcome::PositionConflict)
                }
            }
        }
        for r in renews {
            let child_owner = RunOwner {
                is_root: r.scope == owner.root_scope,
                ..owner
            };
            if !self.head_renew_for_seat(&r.scope, r.token, since_ms, child_owner)? {
                return Ok(match self.head_and_terminal(&r.scope)? {
                    (_, Some(_)) => ContinueCommitOutcome::RootClosed,
                    (Some(h), None) if h.since_ms >= since_ms => {
                        ContinueCommitOutcome::TokenReplaced
                    }
                    _ => ContinueCommitOutcome::RootClosed,
                });
            }
        }
        for r in raises {
            let child_owner = RunOwner {
                is_root: false,
                ..owner
            };
            self.head_raise_for_seat(&r.scope, r.since_ms, child_owner)?;
        }
        Ok(ContinueCommitOutcome::Committed)
    }
}

/// Optional unrecorded position claim included in [`IdempotencyStore::commit_continue`].
pub struct ContinuePosition<'a> {
    pub key: IdemKey,
    pub fingerprint: [u8; 32],
    pub body: Arc<[u8]>,
    pub position: &'a RunPosition,
}

/// One head ownership renewal included in [`IdempotencyStore::commit_continue`].
pub struct ContinueHeadRenew<'a> {
    pub scope: [u8; 16],
    pub token: &'a str,
}

/// One descendant head raise included in [`IdempotencyStore::commit_continue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinueHeadRaise {
    pub scope: [u8; 16],
    pub since_ms: u64,
}

/// Outcome of [`IdempotencyStore::commit_continue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueCommitOutcome {
    Committed,
    SeatErased,
    RootClosed,
    TokenReplaced,
    PositionConflict,
}

struct Cached {
    fingerprint: [u8; 32],
    body: Arc<[u8]>,
    expires_at_ms: u64,
    /// Owning root scope when written through a seat-indexed path, so reusing
    /// a `client_request_id` after TTL expiry never lets an older root's close,
    /// expiry, or erase remove the newer root's cached entry.
    owner_root: Option<[u8; 16]>,
}

/// A run's high-water mark (with its expiry timestamp), position, terminal
/// record and head.
#[derive(Default)]
struct RunEntry {
    hwm: Option<(u32, u64)>,
    position: Option<RunPosition>,
    /// The run's terminal record and optional expiry timestamp (`Some(deadline_ms)`
    /// once the root has closed; `None` for a finished child whose root is still open).
    terminal: Option<(Arc<[u8]>, Option<u64>)>,
    /// Root cancel-by-id metadata (`outcome`, `done_actions`, `open_actions`),
    /// clamped to the root's closing deadline.
    cancel_meta: Option<(Arc<[u8]>, Option<u64>)>,
    head: Option<RunHead>,
    /// Optional expiry for `head` and `position` once the root has closed.
    head_expires_at: Option<u64>,
}

#[derive(Default)]
struct RootIndex {
    run_scopes: HashSet<[u8; 16]>,
    idem_keys: HashSet<IdemKey>,
    /// Closing deadline in ms once the root has ended; `None` while open.
    closes_at_ms: Option<u64>,
}

#[derive(Default)]
struct MemState {
    entries: HashMap<IdemKey, Cached>,
    runs: HashMap<[u8; 16], RunEntry>,
    seat_runs: HashMap<(String, String), HashSet<[u8; 16]>>,
    root_keys: HashMap<[u8; 16], RootIndex>,
}

impl MemState {
    /// Returns the closing deadline if `root_scope` is already closed, or `None`
    /// while the root is open.
    fn root_deadline(&self, root_scope: &[u8; 16]) -> Option<u64> {
        self.root_keys
            .get(root_scope)
            .and_then(|idx| idx.closes_at_ms)
    }

    fn index_run(&mut self, owner: RunOwner<'_>, scope: [u8; 16]) {
        self.seat_runs
            .entry((owner.tenant.to_string(), owner.seat.to_string()))
            .or_default()
            .insert(owner.root_scope);
        self.root_keys
            .entry(owner.root_scope)
            .or_default()
            .run_scopes
            .insert(scope);
    }

    fn index_idem(&mut self, owner: RunOwner<'_>, key: IdemKey) {
        self.seat_runs
            .entry((owner.tenant.to_string(), owner.seat.to_string()))
            .or_default()
            .insert(owner.root_scope);
        let idx = self.root_keys.entry(owner.root_scope).or_default();
        idx.idem_keys.insert(key);
        idx.run_scopes.insert(key.scope);
    }

    /// Idempotently closes an existing open `root_scope` at `deadline_ms`.
    /// Does nothing if `root_scope` is absent or already expired. Never extends
    /// an existing deadline and keeps `head` until `deadline_ms`.
    fn close_root(&mut self, owner: RunOwner<'_>, now_ms: u64, deadline_ms: u64) {
        let Some(idx) = self.root_keys.get_mut(&owner.root_scope) else {
            return;
        };
        if let Some(existing) = idx.closes_at_ms {
            let _ = (existing, now_ms);
            return;
        }
        idx.closes_at_ms = Some(deadline_ms);
        let scopes: Vec<[u8; 16]> = idx.run_scopes.iter().copied().collect();
        let keys: Vec<IdemKey> = idx.idem_keys.iter().copied().collect();
        for sc in scopes {
            if let Some(run) = self.runs.get_mut(&sc) {
                if let Some((_, exp)) = &mut run.terminal {
                    *exp = Some(exp.map_or(deadline_ms, |e| e.min(deadline_ms)));
                }
                if let Some((_, exp)) = &mut run.hwm {
                    *exp = (*exp).min(deadline_ms);
                }
                run.head_expires_at = Some(
                    run.head_expires_at
                        .map_or(deadline_ms, |e| e.min(deadline_ms)),
                );
            }
        }
        for k in keys {
            if let Some(c) = self.entries.get_mut(&k) {
                if c.owner_root.map_or(true, |r| r == owner.root_scope) {
                    c.expires_at_ms = c.expires_at_ms.min(deadline_ms);
                }
            }
        }
    }
}

pub struct InMemoryIdempotencyStore {
    state: Mutex<MemState>,
    ttl_ms: u64,
    hwm_ttl_ms: u64,
    terminal_ttl_ms: u64,
    devices: Option<Arc<dyn crate::auth::DeviceRegistry>>,
    /// Optional clock source for reads that do not take `now_ms`.
    clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Highest `now_ms` observed so expired entries are never served on reads
    /// even before `purge_expired` runs.
    last_now_ms: AtomicU64,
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
            state: Mutex::new(MemState::default()),
            ttl_ms,
            hwm_ttl_ms: high_water_ttl_ms.max(ttl_ms),
            terminal_ttl_ms: DEFAULT_TERMINAL_TTL_MS,
            devices: None,
            clock: None,
            last_now_ms: AtomicU64::new(0),
        }
    }

    pub fn with_terminal_ttl(mut self, terminal_ttl_ms: u64) -> Self {
        self.terminal_ttl_ms = terminal_ttl_ms;
        // Clamp member TTLs so no entry outlives its closed root index.
        self.ttl_ms = self.ttl_ms.min(terminal_ttl_ms);
        self.hwm_ttl_ms = self.hwm_ttl_ms.min(terminal_ttl_ms);
        self
    }

    pub fn with_devices(mut self, devices: Arc<dyn crate::auth::DeviceRegistry>) -> Self {
        self.devices = Some(devices);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    fn is_seat_erased(&self, tenant: &str, seat: &str) -> bool {
        self.devices
            .as_ref()
            .is_some_and(|d| d.seat_erased(tenant, seat))
    }

    fn observe_now(&self, now_ms: u64) {
        self.last_now_ms
            .fetch_max(now_ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn observed_now(&self) -> u64 {
        self.last_now_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Current time for read paths that do not take an explicit `now_ms`.
    /// Uses the configured clock when present; otherwise falls back to the
    /// system wall clock whenever observed timestamps are real Unix epoch ms.
    fn current_now_ms(&self) -> u64 {
        let obs = self.observed_now();
        if let Some(clock) = &self.clock {
            return clock().max(obs);
        }
        if obs >= 1_500_000_000_000 {
            let wall = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            return wall.max(obs);
        }
        obs
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MemState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn len(&self) -> usize {
        self.lock_state().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock_state().entries.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    fn store_at_locked(
        &self,
        st: &mut MemState,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        owner: Option<RunOwner<'_>>,
        now_ms: u64,
    ) -> IdemOutcome {
        self.observe_now(now_ms);
        let closed_deadline = if let Some(own) = owner {
            let can_create = own.is_root && key.op == Op::Start;
            match st.root_keys.get(&own.root_scope) {
                None if !can_create => return IdemOutcome::RootClosed,
                None => None,
                Some(idx) => match idx.closes_at_ms {
                    Some(d) if now_ms >= d => return IdemOutcome::RootClosed,
                    d => d,
                },
            }
        } else {
            None
        };
        let clamp_exp = |desired: u64| match closed_deadline {
            Some(d) => desired.min(d),
            None => desired,
        };
        let step_advancing =
            matches!(key.op, Op::NextStep | Op::Respond | Op::Cancel) && key.step_seq > 0;
        if !step_advancing {
            if let Some(c) = st.entries.get(&key) {
                if now_ms < c.expires_at_ms {
                    return if crate::util::ct_eq(&c.fingerprint, &fingerprint) {
                        IdemOutcome::Hit(c.body.clone())
                    } else {
                        IdemOutcome::Conflict
                    };
                }
            }
            let exp = clamp_exp(now_ms.saturating_add(self.ttl_ms));
            if exp > now_ms {
                st.entries.insert(
                    key,
                    Cached {
                        fingerprint,
                        body,
                        expires_at_ms: exp,
                        owner_root: owner.map(|o| o.root_scope),
                    },
                );
                if let Some(own) = owner {
                    st.index_idem(own, key);
                }
            }
            return IdemOutcome::Miss;
        }

        let target_hwm = if key.op == Op::Cancel {
            u32::MAX
        } else {
            key.step_seq
        };
        if let Some(c) = st.entries.get(&key) {
            if now_ms < c.expires_at_ms {
                return if crate::util::ct_eq(&c.fingerprint, &fingerprint) {
                    IdemOutcome::Hit(c.body.clone())
                } else {
                    IdemOutcome::Conflict
                };
            }
        }
        // Closed root: never create a position again.
        if closed_deadline.is_some() && matches!(position, PositionWrite::Set(_)) {
            if let Some(t) = st
                .runs
                .get(&key.scope)
                .and_then(|r| r.terminal.as_ref())
                .filter(|(_, exp)| exp.map_or(true, |e| now_ms < e))
                .map(|(b, _)| b.clone())
            {
                return IdemOutcome::Hit(t);
            }
            return IdemOutcome::RootClosed;
        }
        let run = st.runs.entry(key.scope).or_default();
        if let (PositionWrite::End | PositionWrite::Set(_), Some((t, exp))) =
            (position, &run.terminal)
        {
            if exp.map_or(true, |e| now_ms < e) {
                return IdemOutcome::Hit(t.clone());
            }
        }
        let live = run
            .hwm
            .filter(|h| now_ms < h.1)
            .map(|h| h.0)
            .max(run.position.as_ref().map(|p| p.answered));
        if live.is_some_and(|h| h >= key.step_seq) {
            return IdemOutcome::Conflict;
        }
        let idem_exp = clamp_exp(now_ms.saturating_add(self.ttl_ms));
        let hwm_exp = clamp_exp(now_ms.saturating_add(self.hwm_ttl_ms));
        if idem_exp > now_ms {
            st.entries.insert(
                key,
                Cached {
                    fingerprint,
                    body: body.clone(),
                    expires_at_ms: idem_exp,
                    owner_root: owner.map(|o| o.root_scope),
                },
            );
        }
        if hwm_exp > now_ms {
            run.hwm = Some((live.map_or(target_hwm, |h| h.max(target_hwm)), hwm_exp));
        }
        let is_root = owner.map_or(true, |o| o.is_root);
        let ended_root = match position {
            PositionWrite::Keep => false,
            PositionWrite::Set(p) => {
                run.position = Some(p.clone());
                false
            }
            PositionWrite::Clear => {
                run.position = None;
                false
            }
            PositionWrite::End => {
                run.position = None;
                let term_exp = if is_root {
                    Some(clamp_exp(now_ms.saturating_add(self.terminal_ttl_ms)))
                } else {
                    closed_deadline
                };
                if term_exp.map_or(true, |e| e > now_ms) {
                    run.terminal = Some((body, term_exp));
                }
                is_root
            }
        };
        if let Some(own) = owner {
            st.index_idem(own, key);
            if ended_root {
                st.close_root(own, now_ms, now_ms.saturating_add(self.terminal_ttl_ms));
            }
        }
        IdemOutcome::Miss
    }
}

impl IdempotencyStore for InMemoryIdempotencyStore {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome {
        self.observe_now(now_ms);
        let st = self.lock_state();
        match st.entries.get(key) {
            Some(c) if now_ms < c.expires_at_ms => {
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
        position: PositionWrite<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        let mut st = self.lock_state();
        self.store_at_locked(&mut st, key, fingerprint, body, position, None, now_ms)
    }

    fn high_water(&self, scope: &[u8; 16], now_ms: u64) -> Result<Option<u32>, StoreUnavailable> {
        self.observe_now(now_ms);
        let st = self.lock_state();
        Ok(st.runs.get(scope).and_then(|r| {
            let pos = r
                .position
                .as_ref()
                .filter(|_| r.head_expires_at.map_or(true, |exp| now_ms < exp))
                .map(|p| p.answered);
            r.hwm.filter(|h| now_ms < h.1).map(|h| h.0).max(pos)
        }))
    }

    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable> {
        self.observe_now(now_ms);
        let st = self.lock_state();
        Ok(match st.runs.get(scope) {
            None => RunMark::default(),
            Some(r) => RunMark {
                high_water: r.hwm.filter(|h| now_ms < h.1).map(|h| h.0),
                position: r
                    .position
                    .clone()
                    .filter(|_| r.head_expires_at.map_or(true, |exp| now_ms < exp)),
            },
        })
    }

    fn clear_positions(&self, scopes: &[[u8; 16]]) -> Result<(), StoreUnavailable> {
        let mut st = self.lock_state();
        for scope in scopes {
            if let Some(r) = st.runs.get_mut(scope) {
                r.position = None;
            }
        }
        Ok(())
    }

    fn head(&self, scope: &[u8; 16]) -> Result<Option<RunHead>, StoreUnavailable> {
        let now = self.current_now_ms();
        let st = self.lock_state();
        Ok(st
            .runs
            .get(scope)
            .filter(|r| r.head_expires_at.map_or(true, |exp| now < exp))
            .and_then(|r| r.head.clone()))
    }

    fn head_note(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable> {
        let mut st = self.lock_state();
        let run = st.runs.entry(*scope).or_default();
        let kept = run.head.as_ref().map_or(0, |h| h.since_ms);
        if kept > since_ms {
            return Ok(false);
        }
        run.head = Some(RunHead {
            token: token.to_string(),
            since_ms: kept,
        });
        Ok(true)
    }

    fn head_renew(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable> {
        let mut st = self.lock_state();
        let run = st.runs.entry(*scope).or_default();
        if run.head.as_ref().is_some_and(|h| h.since_ms >= since_ms) {
            return Ok(false);
        }
        run.head = Some(RunHead {
            token: token.to_string(),
            since_ms,
        });
        Ok(true)
    }

    fn head_raise(&self, scope: &[u8; 16], since_ms: u64) -> Result<(), StoreUnavailable> {
        let mut st = self.lock_state();
        if let Some(h) = st.runs.get_mut(scope).and_then(|r| r.head.as_mut()) {
            h.since_ms = h.since_ms.max(since_ms);
        }
        Ok(())
    }

    fn head_drop(&self, scope: &[u8; 16]) -> Result<(), StoreUnavailable> {
        let mut st = self.lock_state();
        if let Some(r) = st.runs.get_mut(scope) {
            r.head = None;
        }
        Ok(())
    }

    fn purge_expired(&self, now_ms: u64) -> usize {
        self.observe_now(now_ms);
        let mut st = self.lock_state();
        let before = st.entries.len();
        // Drop every run scope and cache entry indexed by an expired closed root
        // together so nothing can be orphaned past its root index.
        let expired_roots: Vec<[u8; 16]> = st
            .root_keys
            .iter()
            .filter_map(|(root, idx)| {
                idx.closes_at_ms
                    .is_some_and(|deadline| now_ms >= deadline)
                    .then_some(*root)
            })
            .collect();
        for root in &expired_roots {
            if let Some(idx) = st.root_keys.remove(root) {
                for sc in idx.run_scopes {
                    st.runs.remove(&sc);
                }
                for key in idx.idem_keys {
                    if st
                        .entries
                        .get(&key)
                        .is_some_and(|c| c.owner_root.map_or(true, |r| r == *root))
                    {
                        st.entries.remove(&key);
                    }
                }
            }
        }
        if !expired_roots.is_empty() {
            let expired_set: HashSet<[u8; 16]> = expired_roots.into_iter().collect();
            st.seat_runs.retain(|_, roots| {
                roots.retain(|r| !expired_set.contains(r));
                !roots.is_empty()
            });
        }
        st.entries.retain(|_, c| now_ms < c.expires_at_ms);
        st.runs.retain(|_, r| {
            if r.hwm.is_some_and(|h| now_ms >= h.1) {
                r.hwm = None;
            }
            if r.terminal
                .as_ref()
                .and_then(|(_, exp)| *exp)
                .is_some_and(|exp| now_ms >= exp)
            {
                r.terminal = None;
            }
            if r.cancel_meta
                .as_ref()
                .and_then(|(_, exp)| *exp)
                .is_some_and(|exp| now_ms >= exp)
            {
                r.cancel_meta = None;
            }
            r.hwm.is_some()
                || r.position.is_some()
                || r.terminal.is_some()
                || r.cancel_meta.is_some()
                || r.head.is_some()
        });
        before - st.entries.len()
    }

    fn head_and_terminal(&self, scope: &[u8; 16]) -> Result<HeadAndTerminal, StoreUnavailable> {
        let now = self.current_now_ms();
        let st = self.lock_state();
        Ok(match st.runs.get(scope) {
            None => (None, None),
            Some(r) => (
                r.head
                    .clone()
                    .filter(|_| r.head_expires_at.map_or(true, |exp| now < exp)),
                r.terminal
                    .as_ref()
                    .filter(|(_, exp)| exp.map_or(true, |e| now < e))
                    .map(|(b, _)| b.clone()),
            ),
        })
    }

    fn close_root(&self, owner: RunOwner<'_>, now_ms: u64) -> Result<(), StoreUnavailable> {
        self.observe_now(now_ms);
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat) {
            return Ok(());
        }
        st.close_root(owner, now_ms, now_ms.saturating_add(self.terminal_ttl_ms));
        Ok(())
    }

    fn cancel_meta(&self, scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let now = self.current_now_ms();
        let st = self.lock_state();
        Ok(st
            .runs
            .get(scope)
            .and_then(|r| r.cancel_meta.as_ref())
            .filter(|(_, exp)| exp.map_or(true, |e| now < e))
            .map(|(b, _)| b.clone()))
    }

    fn close_root_with_cancel_meta(
        &self,
        owner: RunOwner<'_>,
        meta: Arc<[u8]>,
        now_ms: u64,
    ) -> Result<(), StoreUnavailable> {
        self.observe_now(now_ms);
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat) {
            return Ok(());
        }
        let Some(idx) = st.root_keys.get(&owner.root_scope) else {
            return Ok(());
        };
        if idx.closes_at_ms.is_some_and(|at| now_ms >= at) {
            return Ok(());
        }
        let deadline = idx
            .closes_at_ms
            .unwrap_or_else(|| now_ms.saturating_add(self.terminal_ttl_ms));
        let run = st.runs.entry(owner.root_scope).or_default();
        if run
            .cancel_meta
            .as_ref()
            .map_or(true, |(_, exp)| exp.is_some_and(|e| now_ms >= e))
        {
            run.cancel_meta = Some((meta, Some(deadline)));
            st.index_run(owner, owner.root_scope);
        }
        st.close_root(owner, now_ms, deadline);
        Ok(())
    }

    fn terminal(&self, scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let now = self.current_now_ms();
        let st = self.lock_state();
        Ok(st
            .runs
            .get(scope)
            .and_then(|r| r.terminal.as_ref())
            .filter(|(_, exp)| exp.map_or(true, |e| now < e))
            .map(|(b, _)| b.clone()))
    }

    fn claim_terminal(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, StoreUnavailable> {
        let mut st = self.lock_state();
        let run = st.runs.entry(*scope).or_default();
        if let Some((t, _)) = &run.terminal {
            return Ok(t.clone());
        }
        run.position = None;
        run.terminal = Some((record.clone(), None));
        Ok(record)
    }

    fn store_at_for_seat(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat) {
            return IdemOutcome::SeatErased;
        }
        self.store_at_locked(
            &mut st,
            key,
            fingerprint,
            body,
            position,
            Some(owner),
            now_ms,
        )
    }

    fn head_start_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat)
            || !owner.is_root
            || st.root_deadline(&owner.root_scope).is_some()
        {
            return Ok(false);
        }
        let run = st.runs.entry(*scope).or_default();
        let kept = run.head.as_ref().map_or(0, |h| h.since_ms);
        if kept > since_ms {
            return Ok(false);
        }
        run.head = Some(RunHead {
            token: token.to_string(),
            since_ms: kept,
        });
        st.index_run(owner, *scope);
        Ok(true)
    }

    fn head_note_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        let mut st = self.lock_state();
        let root_open = st
            .root_keys
            .get(&owner.root_scope)
            .is_some_and(|idx| idx.closes_at_ms.is_none());
        if self.is_seat_erased(owner.tenant, owner.seat) || !root_open {
            return Ok(false);
        }
        let run = st.runs.entry(*scope).or_default();
        let kept = run.head.as_ref().map_or(0, |h| h.since_ms);
        if kept > since_ms {
            return Ok(false);
        }
        run.head = Some(RunHead {
            token: token.to_string(),
            since_ms: kept,
        });
        st.index_run(owner, *scope);
        Ok(true)
    }

    fn head_renew_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        let mut st = self.lock_state();
        let root_open = st
            .root_keys
            .get(&owner.root_scope)
            .is_some_and(|idx| idx.closes_at_ms.is_none());
        if self.is_seat_erased(owner.tenant, owner.seat) || !root_open {
            return Ok(false);
        }
        let run = st.runs.entry(*scope).or_default();
        if run.head.as_ref().is_some_and(|h| h.since_ms >= since_ms) {
            return Ok(false);
        }
        run.head = Some(RunHead {
            token: token.to_string(),
            since_ms,
        });
        st.index_run(owner, *scope);
        Ok(true)
    }

    fn head_raise_for_seat(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<(), StoreUnavailable> {
        let mut st = self.lock_state();
        let root_open = st
            .root_keys
            .get(&owner.root_scope)
            .is_some_and(|idx| idx.closes_at_ms.is_none());
        if self.is_seat_erased(owner.tenant, owner.seat) || !root_open {
            return Ok(());
        }
        if let Some(h) = st.runs.get_mut(scope).and_then(|r| r.head.as_mut()) {
            h.since_ms = h.since_ms.max(since_ms);
        }
        Ok(())
    }

    fn claim_terminal_for_seat(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.claim_terminal_with_cancel_meta(scope, record, None, owner, now_ms)
    }

    fn claim_terminal_with_cancel_meta(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        cancel_meta: Option<Arc<[u8]>>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.observe_now(now_ms);
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat) {
            return Ok(None);
        }
        let Some(idx) = st.root_keys.get(&owner.root_scope) else {
            return Ok(None);
        };
        if idx.closes_at_ms.is_some_and(|at| now_ms >= at) {
            return Ok(None);
        }
        let closed_deadline = idx.closes_at_ms;
        let deadline =
            closed_deadline.unwrap_or_else(|| now_ms.saturating_add(self.terminal_ttl_ms));
        let existing_term = st
            .runs
            .get(scope)
            .and_then(|r| r.terminal.as_ref())
            .filter(|(_, exp)| exp.map_or(true, |e| now_ms < e))
            .map(|(t, _)| t.clone());
        let won = if let Some(t) = existing_term {
            t
        } else {
            let run = st.runs.entry(*scope).or_default();
            run.position = None;
            let term_exp = if owner.is_root {
                Some(deadline)
            } else {
                closed_deadline
            };
            if term_exp.map_or(true, |e| e > now_ms) {
                run.terminal = Some((record.clone(), term_exp));
                st.index_run(owner, *scope);
            }
            record
        };
        if let Some(meta) = cancel_meta {
            let root_run = st.runs.entry(owner.root_scope).or_default();
            if root_run
                .cancel_meta
                .as_ref()
                .map_or(true, |(_, exp)| exp.is_some_and(|e| now_ms >= e))
            {
                root_run.cancel_meta = Some((meta, Some(deadline)));
                st.index_run(owner, owner.root_scope);
            }
        }
        if owner.is_root {
            st.close_root(owner, now_ms, deadline);
        }
        Ok(Some(won))
    }

    fn erase_seat_runs(
        &self,
        tenant: &str,
        seat: &str,
    ) -> Result<SeatRunEraseReport, StoreUnavailable> {
        let mut st = self.lock_state();
        let Some(roots) = st.seat_runs.remove(&(tenant.to_string(), seat.to_string())) else {
            return Ok(SeatRunEraseReport::default());
        };
        let mut report = SeatRunEraseReport::default();
        for root in roots {
            report.roots_deleted += 1;
            if let Some(idx) = st.root_keys.remove(&root) {
                for sc in idx.run_scopes {
                    if st.runs.remove(&sc).is_some() {
                        report.keys_deleted += 1;
                    }
                }
                for key in idx.idem_keys {
                    if st
                        .entries
                        .get(&key)
                        .is_some_and(|c| c.owner_root.map_or(true, |r| r == root))
                        && st.entries.remove(&key).is_some()
                    {
                        report.keys_deleted += 1;
                    }
                }
            }
        }
        Ok(report)
    }

    fn commit_continue(
        &self,
        owner: RunOwner<'_>,
        since_ms: u64,
        position: Option<ContinuePosition<'_>>,
        renews: &[ContinueHeadRenew<'_>],
        raises: &[ContinueHeadRaise],
        now_ms: u64,
    ) -> Result<ContinueCommitOutcome, StoreUnavailable> {
        self.observe_now(now_ms);
        let mut st = self.lock_state();
        if self.is_seat_erased(owner.tenant, owner.seat) {
            return Ok(ContinueCommitOutcome::SeatErased);
        }
        let root_open = st
            .root_keys
            .get(&owner.root_scope)
            .is_some_and(|idx| idx.closes_at_ms.is_none());
        if !root_open {
            return Ok(ContinueCommitOutcome::RootClosed);
        }
        // Validate every precondition before mutating anything.
        if let Some(pos) = &position {
            if st
                .entries
                .get(&pos.key)
                .is_some_and(|c| now_ms < c.expires_at_ms)
            {
                return Ok(ContinueCommitOutcome::PositionConflict);
            }
            if let Some(run) = st.runs.get(&pos.key.scope) {
                if run
                    .terminal
                    .as_ref()
                    .is_some_and(|(_, exp)| exp.map_or(true, |e| now_ms < e))
                {
                    return Ok(ContinueCommitOutcome::RootClosed);
                }
                let live = run
                    .hwm
                    .filter(|h| now_ms < h.1)
                    .map(|h| h.0)
                    .max(run.position.as_ref().map(|p| p.answered));
                if live.is_some_and(|h| h >= pos.key.step_seq) {
                    return Ok(ContinueCommitOutcome::PositionConflict);
                }
            }
        }
        for r in renews {
            if st
                .runs
                .get(&r.scope)
                .and_then(|e| e.head.as_ref())
                .is_some_and(|h| h.since_ms >= since_ms)
            {
                return Ok(ContinueCommitOutcome::TokenReplaced);
            }
        }
        // All checks passed: apply position, renews, and raises atomically.
        if let Some(pos) = position {
            let idem_exp = now_ms.saturating_add(self.ttl_ms);
            let hwm_exp = now_ms.saturating_add(self.hwm_ttl_ms);
            st.entries.insert(
                pos.key,
                Cached {
                    fingerprint: pos.fingerprint,
                    body: pos.body,
                    expires_at_ms: idem_exp,
                    owner_root: Some(owner.root_scope),
                },
            );
            let run = st.runs.entry(pos.key.scope).or_default();
            let live = run
                .hwm
                .filter(|h| now_ms < h.1)
                .map(|h| h.0)
                .max(run.position.as_ref().map(|p| p.answered));
            run.hwm = Some((
                live.map_or(pos.key.step_seq, |h| h.max(pos.key.step_seq)),
                hwm_exp,
            ));
            run.position = Some(pos.position.clone());
            st.index_idem(owner, pos.key);
        }
        for r in renews {
            let run = st.runs.entry(r.scope).or_default();
            run.head = Some(RunHead {
                token: r.token.to_string(),
                since_ms,
            });
            st.index_run(owner, r.scope);
        }
        for r in raises {
            if let Some(h) = st.runs.get_mut(&r.scope).and_then(|e| e.head.as_mut()) {
                h.since_ms = h.since_ms.max(r.since_ms);
            }
        }
        Ok(ContinueCommitOutcome::Committed)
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
    RunContinued,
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

    /// A run's position is written with its high-water mark, atomically with
    /// the answer, read with it under one lock, and outlives it until the
    /// run ends.
    #[test]
    fn a_position_is_written_and_read_with_its_mark() {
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
            bookmark: bookmark_tag("bookmark-a"),
        };
        let key = |step_seq| IdemKey {
            scope,
            step_seq,
            op: Op::NextStep,
        };
        assert_eq!(
            s.store_at(key(1), [1; 32], body.clone(), PositionWrite::Set(&p), 0),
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
            s.store_at(key(1), [2; 32], body.clone(), PositionWrite::Set(&other), 0),
            IdemOutcome::Conflict
        );
        assert_eq!(
            s.run_mark(&scope, 0).expect("mark").position,
            Some(p.clone())
        );
        // A step answered without a position keeps the older one.
        assert_eq!(s.store(key(2), [1; 32], body.clone(), 0), IdemOutcome::Miss);
        let mark = s.run_mark(&scope, 0).expect("mark");
        assert_eq!(mark.high_water, Some(2));
        assert_eq!(mark.position.map(|p| p.answered), Some(1));
        // The mark expires (read and purge alike); the position does not:
        // a parked child can wait longer than any mark lives.
        let later = 10_001;
        // The read never goes below the step the kept position follows.
        assert_eq!(s.high_water(&scope, later), Ok(Some(1)));
        assert_eq!(
            s.run_mark(&scope, later),
            Ok(RunMark {
                high_water: None,
                position: Some(p.clone()),
            })
        );
        s.purge_expired(later);
        assert_eq!(
            s.run_mark(&scope, later).expect("mark").position,
            Some(p.clone())
        );
        // A child that ends takes its position with it.
        assert_eq!(
            s.store_at(key(3), [1; 32], body.clone(), PositionWrite::Clear, later),
            IdemOutcome::Miss
        );
        assert_eq!(s.run_mark(&scope, later).expect("mark").position, None);
        // So does clearing it (a cancelled parent's child).
        let other_scope = [8u8; 16];
        let ok = |k: IdemKey| s.store_at(k, [1; 32], body.clone(), PositionWrite::Set(&p), later);
        assert_eq!(
            ok(IdemKey {
                scope: other_scope,
                step_seq: 1,
                op: Op::NextStep
            }),
            IdemOutcome::Miss
        );
        assert_eq!(s.clear_positions(&[other_scope]), Ok(()));
        assert_eq!(
            s.run_mark(&other_scope, later).expect("mark").position,
            None
        );
        // Nothing is left once the marks go too.
        s.purge_expired(later + 20_000);
        assert_eq!(s.lock_state().runs.len(), 0);
        // The wire form round-trips and refuses anything else.
        assert_eq!(RunPosition::decode(&p.encode()), Some(p.clone()));
        assert_eq!(RunPosition::decode(&p.encode()[1..]), None);
        let mut v = p.encode();
        v[0] = 1;
        assert_eq!(RunPosition::decode(&v), None, "the old form");
        assert_ne!(bookmark_tag("bookmark-a"), bookmark_tag("bookmark-b"));
    }

    /// A run's terminal record is claimed once: by the answer that ended
    /// it (`End`, with its step) or by `claim_terminal`, whichever is
    /// first. Every later claim, and a later `End` write, gets that one
    /// record; it outlives the position, the mark and a purge.
    #[test]
    fn a_terminal_record_is_claimed_once_and_kept() {
        let s = InMemoryIdempotencyStore::with_high_water_ttl(1_000, 10_000);
        let scope = idem_at(1).scope;
        let p = RunPosition {
            answered: 1,
            step_seq: 2,
            prev_receipt_hash: [1; 32],
            total_steps: 1,
            run_started_ms: 0,
            bookmark: bookmark_tag("bookmark-t"),
        };
        let first: Arc<[u8]> = Arc::from(&b"ending-one"[..]);
        let second: Arc<[u8]> = Arc::from(&b"ending-two"[..]);
        assert_eq!(s.terminal(&scope), Ok(None));
        assert_eq!(
            s.store_at(
                idem_at(1),
                [1; 32],
                first.clone(),
                PositionWrite::Set(&p),
                0
            ),
            IdemOutcome::Miss
        );
        // The cell's own ending: claimed once, and the position goes.
        assert_eq!(s.claim_terminal(&scope, first.clone()), Ok(first.clone()));
        assert_eq!(s.run_mark(&scope, 0).expect("mark").position, None);
        assert_eq!(s.claim_terminal(&scope, second.clone()), Ok(first.clone()));
        // An answer's ending after it: the record, nothing written.
        assert_eq!(
            s.store_at(idem_at(2), [2; 32], second.clone(), PositionWrite::End, 0),
            IdemOutcome::Hit(first.clone())
        );
        assert_eq!(s.high_water(&scope, 0), Ok(Some(1)));
        // A step write that lands late (its receipt answered before the
        // ending) never brings back a position: the record, nothing written.
        assert_eq!(
            s.store_at(
                idem_at(3),
                [4; 32],
                second.clone(),
                PositionWrite::Set(&p),
                0
            ),
            IdemOutcome::Hit(first.clone())
        );
        assert_eq!(s.run_mark(&scope, 0).expect("mark").position, None);
        assert_eq!(s.high_water(&scope, 0), Ok(Some(1)));
        s.clear_positions(&[scope]).expect("clear");
        s.purge_expired(1_000_000);
        assert_eq!(s.terminal(&scope), Ok(Some(first)));

        // An answer's ending first: written with its step, claimed once.
        let other = IdemKey {
            scope: [9; 16],
            ..idem_at(1)
        };
        assert_eq!(
            s.store_at(other, [3; 32], second.clone(), PositionWrite::End, 0),
            IdemOutcome::Miss
        );
        assert_eq!(s.terminal(&other.scope), Ok(Some(second.clone())));
        assert_eq!(
            s.claim_terminal(&other.scope, Arc::from(&b"late"[..])),
            Ok(second)
        );
    }

    /// A kept position never goes back: once the mark has expired, the
    /// step it follows still bounds both the read and the claim.
    #[test]
    fn a_kept_position_is_a_floor_after_its_mark_expires() {
        let s = InMemoryIdempotencyStore::with_high_water_ttl(1_000, 10_000);
        let body: Arc<[u8]> = Arc::from(&b"answer"[..]);
        let p = RunPosition {
            answered: 3,
            step_seq: 4,
            prev_receipt_hash: [3; 32],
            total_steps: 3,
            run_started_ms: 5,
            bookmark: bookmark_tag("bookmark-x"),
        };
        assert_eq!(
            s.store_at(idem_at(3), [1; 32], body.clone(), PositionWrite::Set(&p), 0),
            IdemOutcome::Miss
        );
        let later = 20_000;
        s.purge_expired(later);
        assert_eq!(
            s.run_mark(&idem_at(3).scope, later)
                .expect("mark")
                .high_water,
            None
        );
        assert_eq!(s.high_water(&idem_at(3).scope, later), Ok(Some(3)));
        for seq in [1, 2, 3] {
            let old = RunPosition {
                answered: seq,
                step_seq: seq + 1,
                ..p.clone()
            };
            assert_eq!(
                s.store_at(
                    idem_at(seq),
                    [2; 32],
                    body.clone(),
                    PositionWrite::Set(&old),
                    later
                ),
                IdemOutcome::Conflict,
                "step {seq}"
            );
        }
        assert_eq!(
            s.run_mark(&idem_at(3).scope, later).expect("mark").position,
            Some(p)
        );
        assert_eq!(
            s.store(idem_at(4), [2; 32], body, later),
            IdemOutcome::Miss,
            "the next step goes on"
        );
    }

    #[test]
    fn a_high_water_mark_past_its_ttl_is_gone_before_any_purge() {
        let s = InMemoryIdempotencyStore::with_high_water_ttl(1_000, 10_000);
        let body: Arc<[u8]> = Arc::from(&b"answer"[..]);
        assert_eq!(
            s.store(idem_at(3), [1; 32], body.clone(), 0),
            IdemOutcome::Miss
        );
        assert_eq!(s.high_water(&idem_at(3).scope, 9_999), Ok(Some(3)));
        assert_eq!(s.high_water(&idem_at(3).scope, 10_000), Ok(None));
        assert_eq!(
            s.run_mark(&idem_at(3).scope, 10_000)
                .expect("mark")
                .high_water,
            None
        );
        // And a step at or below the expired mark is taken again.
        assert_eq!(
            s.store(idem_at(2), [2; 32], body, 10_000),
            IdemOutcome::Miss
        );
        assert_eq!(s.high_water(&idem_at(2).scope, 10_000), Ok(Some(2)));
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
        assert_eq!(s.high_water(&[7; 16], 1), Ok(Some(1)));
        assert_eq!(s.lookup(&idem_at(1), &fp, 20_000), IdemOutcome::Miss, "ttl");
        assert_eq!(s.purge_expired(20_000), 1);
        assert_eq!(
            s.high_water(&[7; 16], 20_000),
            Ok(Some(1)),
            "hwm outlives cache"
        );
        // Still present well past the step TTL (parent/terminal tokens live up to run_ttl)...
        s.purge_expired(25 * 3_600_000);
        assert_eq!(s.high_water(&[7; 16], 25 * 3_600_000), Ok(Some(1)));
        // ...and evicted only after the high-water retention.
        s.purge_expired(DEFAULT_HIGH_WATER_TTL_MS + 1);
        assert_eq!(
            s.high_water(&[7; 16], DEFAULT_HIGH_WATER_TTL_MS + 1),
            Ok(None)
        );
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
        assert_eq!(s.high_water(&scope_a, 101), Ok(Some(u32::MAX)));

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
        assert_eq!(s.high_water(&scope_b, 101), Ok(Some(5)));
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
