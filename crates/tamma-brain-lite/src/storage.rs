//! Per-seat durable state.
//!
//! One [`SeatStorage`] holds everything one seat needs between requests:
//! devices and revocation tombstones, used DPoP proof ids, idempotent
//! responses, per-run high-water marks and run events. On Cloudflare it is the
//! seat's Durable Object (SQLite); in tests it is [`MemSeatStorage`].
//!
//! Callers run each request to completion without yielding, so a sequence of
//! calls on one storage is atomic for that seat (a Durable Object runs one
//! request's synchronous code at a time).

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use tamma_brain_protocol::{limits::MAX_RUN_EVENTS, RunEvent};

use crate::retention::{Retention, ERASE_AT_KEY};

/// A storage read failed. Callers fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageError;

/// How an atomic step claim ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The mark advanced and the answer is cached, together.
    Claimed,
    /// The mark is already at or past the step: another answer won it.
    Conflict,
    /// Storage failed: nothing is known to be written (retry later).
    Failed,
}

/// A cached idempotent response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdemRow {
    pub fingerprint: [u8; 32],
    pub body: Vec<u8>,
    pub stored_at_ms: u64,
}

/// What a run, root or child, goes on with after its client lost the last
/// answer (`POST /v1/workflows/continue`).
///
/// It is deleted with the run's other data ([`Retention::run_idle_ms`] after
/// `at_ms`, [`Retention::run_max_age_ms`] after `began_ms`), but never while
/// the run, or a run it started, waits for a person: a wait has no end. A
/// child of a run that is over protects nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHeadRow {
    /// The run's newest token, sealed. Of a run that is over, without the
    /// request.
    pub token: String,
    /// The run went on with a new token at this time: every token with an
    /// earlier `continued_at_ms` is refused. `0` when it never did.
    pub since_ms: u64,
    /// The run's start, or the last time it stopped waiting for a person.
    pub began_ms: u64,
    /// Its last step, or that of a run it started.
    pub at_ms: u64,
    pub waits: bool,
    pub parent: Option<String>,
    /// How it ended, as JSON.
    pub ended: Option<String>,
}

pub trait SeatStorage: Send + Sync + 'static {
    // Seat binding: the first verified seat this storage serves.
    fn bound_seat(&self) -> Result<Option<String>, StorageError>;
    /// `false` if the binding could not be written.
    fn bind_seat(&self, seat_key: &str) -> bool;

    // Devices.
    fn device_key(&self, device_id: &str) -> Option<[u8; 32]>;
    /// `(active, revoked)` device counts.
    fn device_counts(&self) -> (u32, u32);
    /// Fails closed (`true`) on a read error: use it only to refuse access.
    fn device_is_revoked(&self, device_id: &str) -> bool;
    /// Whether the erased-seat marker tombstone is present. Unlike
    /// [`device_is_revoked`](Self::device_is_revoked), a read error is an
    /// error: this decides whether to schedule a full wipe.
    fn seat_erased(&self) -> Result<bool, StorageError>;
    fn device_insert(&self, device_id: &str, key: [u8; 32], now_ms: u64);
    /// Move an active device to the tombstones. `false` if it was not active.
    fn device_revoke(&self, device_id: &str, now_ms: u64) -> bool;

    /// Record a DPoP proof id. `false` if it is already recorded and unexpired.
    fn replay_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool;

    // Idempotency and high-water marks.
    /// `Err` when the read failed (not a miss).
    fn idem_get(&self, key: &str) -> Result<Option<IdemRow>, StorageError>;
    /// `false` if the row could not be written.
    fn idem_put(&self, key: &str, row: IdemRow) -> bool;
    /// `Err` when the read failed (not a stale step).
    fn hwm_get(&self, scope: &str) -> Result<Option<u32>, StorageError>;
    /// `false` if the mark could not be written.
    fn hwm_put(&self, scope: &str, step_seq: u32, now_ms: u64) -> bool;
    /// Atomically verify `hwm(scope) < step_seq`, advance `hwm(scope)` to
    /// `max(current, target_hwm)`, and cache `row` under `key`. On a
    /// conflict or a storage failure neither `hwm` nor `idem` is modified;
    /// the two are told apart.
    fn idem_claim_step(
        &self,
        key: &str,
        row: IdemRow,
        scope: &str,
        step_seq: u32,
        target_hwm: u32,
    ) -> Claim;

    /// Append a run event, assigning the next `seq` (1-based). Events past
    /// `MAX_RUN_EVENTS` for a run are dropped (`None`). The first event of a
    /// run records its start time; every event records its last activity.
    fn event_append(&self, run_id: &str, event: &RunEvent, now_ms: u64) -> Option<u32>;
    /// Events of a run with `seq > after_seq`, in order.
    fn events_after(&self, run_id: &str, after_seq: u32) -> Vec<RunEvent>;

    /// The stage prompts a run pinned when it started (engine 6): the value
    /// [`run_prompts_put`](Self::run_prompts_put) wrote, `None` when it
    /// pinned none. `Err` when the read failed.
    fn run_prompts_get(&self, run_id: &str) -> Result<Option<String>, StorageError>;
    /// Pin a run's stage prompts (`pins`, written once, at its start or as
    /// a child of a run that pinned some). Kept until the run's maximum age
    /// ([`Retention::run_max_age_ms`] after `now_ms`). `false` if it could
    /// not be written.
    fn run_prompts_put(&self, run_id: &str, pins: &str, now_ms: u64) -> bool;

    /// `Err` when the read failed.
    fn head_get(&self, run_id: &str) -> Result<Option<RunHeadRow>, StorageError>;
    /// `false` if it could not be written.
    fn head_put(&self, run_id: &str, row: &RunHeadRow) -> bool;

    /// Small named values (channel sequence, daily counters).
    fn meta_get(&self, key: &str) -> Result<Option<String>, StorageError>;
    /// `false` if the value could not be written.
    fn meta_put(&self, key: &str, value: &str) -> bool;

    /// Erase the seat (account deletion): delete every idempotent response,
    /// high-water mark, run, run event, used proof id and named value except
    /// the seat binding, and turn every device into a revoked tombstone with
    /// its key cleared. Also add the erased-seat marker tombstone
    /// ([`ERASED_SEAT_MARKER`](tamma_brain_core::auth::ERASED_SEAT_MARKER)),
    /// so first-device enrolment stays closed, and record
    /// [`ERASE_AT_KEY`] = `now_ms` + [`SEAT_ERASE_GRACE_MS`](tamma_brain_core::auth::SEAT_ERASE_GRACE_MS),
    /// the time the whole storage is deleted (the Durable Object's alarm). A
    /// repeated erase keeps the time already recorded, if it is readable.
    /// The tombstones and the binding remain until then.
    /// Returns the number of active devices removed.
    fn erase(&self, now_ms: u64) -> Result<usize, StorageError>;

    /// Drop every row whose expiry under `r` is at or before `now_ms`, and
    /// replay ids past their expiry. `false` if a delete failed (the purge is
    /// idempotent; retry it).
    fn purge(&self, now_ms: u64, r: &Retention) -> bool;

    /// The earliest time a stored cached answer, high-water mark or run
    /// expires under `r`; `None` if there is none. Replay ids are not
    /// counted: they hold no run data and are dropped by any purge.
    fn next_expiry(&self, r: &Retention) -> Result<Option<u64>, StorageError>;
}

/// In-memory [`SeatStorage`] (tests and the in-process contract harness).
#[derive(Default)]
pub struct MemSeatStorage {
    inner: Mutex<MemInner>,
}

#[derive(Default)]
struct MemInner {
    seat: Option<String>,
    devices: HashMap<String, [u8; 32]>,
    revoked: HashMap<String, u64>,
    replay: HashMap<[u8; 32], u64>,
    idem: HashMap<String, IdemRow>,
    hwm: HashMap<String, (u32, u64)>,
    runs: HashMap<String, MemRun>,
    run_last_seq: HashMap<String, (u32, u64)>,
    run_prompts: HashMap<String, (String, u64)>,
    heads: HashMap<String, RunHeadRow>,
    meta: HashMap<String, String>,
}

struct MemRun {
    started_ms: u64,
    updated_ms: u64,
    next_seq: u32,
    events: Vec<RunEvent>,
}

impl MemSeatStorage {
    /// Everything stored about runs (answers, high-water marks, events and
    /// counters), one line each, for tests to compare. Single-use device
    /// proofs are left out.
    pub fn run_state(&self) -> Vec<String> {
        let m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = Vec::new();
        out.extend(m.idem.keys().map(|k| format!("idem {k}")));
        out.extend(m.hwm.iter().map(|(k, v)| format!("hwm {k} {v:?}")));
        out.extend(m.run_last_seq.iter().map(|(k, v)| format!("seq {k} {v:?}")));
        out.extend(m.meta.iter().map(|(k, v)| format!("meta {k} {v}")));
        out.extend(
            m.run_prompts
                .iter()
                .map(|(k, (v, at))| format!("prompts {k} {v} {at}")),
        );
        out.extend(m.heads.iter().map(|(k, h)| format!("head {k} {h:?}")));
        out.extend(m.runs.iter().map(|(k, r)| {
            format!(
                "run {k} {} {} {} {:?}",
                r.started_ms, r.updated_ms, r.next_seq, r.events
            )
        }));
        out.sort();
        out
    }
}

fn run_expiry(run: &MemRun, r: &Retention) -> u64 {
    run.updated_ms
        .saturating_add(r.run_idle_ms)
        .min(run.started_ms.saturating_add(r.run_max_age_ms))
}

impl MemInner {
    /// The runs that wait for a person, or for a run that does.
    fn held(&self) -> HashSet<String> {
        let live = |id: &String| self.heads.get(id).filter(|h| h.ended.is_none());
        let mut held = HashSet::new();
        for id in self.heads.keys() {
            let mut line = Vec::new();
            let mut at = Some(id.clone());
            let waits = self.heads[id].waits;
            while let Some(run) = at.take() {
                // A run above it is over or gone: nobody waits for this one.
                let Some(h) = live(&run) else {
                    line.clear();
                    break;
                };
                line.push(run);
                at = h.parent.clone();
            }
            if waits {
                held.extend(line);
            }
        }
        // The runs below those: a run that goes on needs the ended ones too,
        // for their proofs. Nobody waits for one below an ended run.
        loop {
            let more: Vec<String> = self
                .heads
                .iter()
                .filter(|(id, _)| !held.contains(*id))
                .filter(|(_, h)| {
                    let above = h.parent.as_ref().filter(|p| held.contains(*p));
                    above.is_some_and(|p| self.goes_on(p))
                })
                .map(|(id, _)| id.clone())
                .collect();
            if more.is_empty() {
                return held;
            }
            held.extend(more);
        }
    }
    /// Whether the run may still go on, so that what it needs is kept.
    fn goes_on(&self, run_id: &str) -> bool {
        self.heads.get(run_id).is_some_and(|h| h.ended.is_none())
    }
}

fn head_expiry(h: &RunHeadRow, r: &Retention) -> u64 {
    h.at_ms
        .saturating_add(r.run_idle_ms)
        .min(h.began_ms.saturating_add(r.run_max_age_ms))
}

impl MemSeatStorage {
    fn with<T>(&self, f: impl FnOnce(&mut MemInner) -> T) -> T {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        f(&mut g)
    }
}

impl SeatStorage for MemSeatStorage {
    fn bound_seat(&self) -> Result<Option<String>, StorageError> {
        Ok(self.with(|m| m.seat.clone()))
    }
    fn bind_seat(&self, seat_key: &str) -> bool {
        self.with(|m| m.seat.get_or_insert_with(|| seat_key.to_string()) == seat_key)
    }
    fn device_key(&self, device_id: &str) -> Option<[u8; 32]> {
        self.with(|m| m.devices.get(device_id).copied())
    }
    fn device_counts(&self) -> (u32, u32) {
        self.with(|m| (m.devices.len() as u32, m.revoked.len() as u32))
    }
    fn device_is_revoked(&self, device_id: &str) -> bool {
        self.with(|m| m.revoked.contains_key(device_id))
    }
    fn seat_erased(&self) -> Result<bool, StorageError> {
        Ok(self.with(|m| {
            m.revoked
                .contains_key(tamma_brain_core::auth::ERASED_SEAT_MARKER)
        }))
    }
    fn device_insert(&self, device_id: &str, key: [u8; 32], _now_ms: u64) {
        self.with(|m| {
            m.devices.insert(device_id.to_string(), key);
        });
    }
    fn device_revoke(&self, device_id: &str, now_ms: u64) -> bool {
        self.with(|m| {
            if m.devices.remove(device_id).is_some() {
                m.revoked.insert(device_id.to_string(), now_ms);
                true
            } else {
                false
            }
        })
    }
    fn replay_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        self.with(|m| match m.replay.get(&id) {
            Some(exp) if *exp > now_ms => false,
            _ => {
                m.replay.insert(id, expires_at_ms);
                true
            }
        })
    }
    fn idem_get(&self, key: &str) -> Result<Option<IdemRow>, StorageError> {
        Ok(self.with(|m| m.idem.get(key).cloned()))
    }
    fn idem_put(&self, key: &str, row: IdemRow) -> bool {
        self.with(|m| {
            m.idem.insert(key.to_string(), row);
        });
        true
    }
    fn hwm_get(&self, scope: &str) -> Result<Option<u32>, StorageError> {
        Ok(self.with(|m| m.hwm.get(scope).map(|h| h.0)))
    }
    fn hwm_put(&self, scope: &str, step_seq: u32, now_ms: u64) -> bool {
        self.with(|m| {
            let h = m.hwm.entry(scope.to_string()).or_insert((step_seq, now_ms));
            h.0 = h.0.max(step_seq);
            h.1 = now_ms;
        });
        true
    }
    fn idem_claim_step(
        &self,
        key: &str,
        row: IdemRow,
        scope: &str,
        step_seq: u32,
        target_hwm: u32,
    ) -> Claim {
        self.with(|m| {
            if m.hwm.get(scope).is_some_and(|h| h.0 >= step_seq) {
                return Claim::Conflict;
            }
            let now_ms = row.stored_at_ms;
            let h = m
                .hwm
                .entry(scope.to_string())
                .or_insert((target_hwm, now_ms));
            h.0 = h.0.max(target_hwm);
            h.1 = now_ms;
            m.idem.insert(key.to_string(), row);
            Claim::Claimed
        })
    }
    fn event_append(&self, run_id: &str, event: &RunEvent, now_ms: u64) -> Option<u32> {
        self.with(|m| {
            let prev_seq = m.run_last_seq.get(run_id).map_or(0, |s| s.0);
            let run = m.runs.entry(run_id.to_string()).or_insert_with(|| MemRun {
                started_ms: now_ms,
                updated_ms: now_ms,
                next_seq: prev_seq,
                events: Vec::new(),
            });
            run.updated_ms = now_ms;
            let seq = run.next_seq.max(prev_seq).checked_add(1)?;
            run.next_seq = seq;
            m.run_last_seq.insert(run_id.to_string(), (seq, now_ms));
            let mut ev = event.clone();
            ev.seq = seq;
            if run.events.len() >= MAX_RUN_EVENTS {
                // Keep the earliest retained event (index 0) and evict the oldest
                // intermediate event so later waits and `run.finished` stay visible.
                run.events.remove(1);
            }
            run.events.push(ev);
            Some(seq)
        })
    }
    fn events_after(&self, run_id: &str, after_seq: u32) -> Vec<RunEvent> {
        self.with(|m| {
            m.runs
                .get(run_id)
                .map(|r| {
                    r.events
                        .iter()
                        .filter(|e| e.seq > after_seq)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        })
    }
    fn run_prompts_get(&self, run_id: &str) -> Result<Option<String>, StorageError> {
        Ok(self.with(|m| m.run_prompts.get(run_id).map(|(v, _)| v.clone())))
    }
    fn run_prompts_put(&self, run_id: &str, pins: &str, now_ms: u64) -> bool {
        self.with(|m| {
            m.run_prompts
                .insert(run_id.to_string(), (pins.to_string(), now_ms));
        });
        true
    }
    fn head_get(&self, run_id: &str) -> Result<Option<RunHeadRow>, StorageError> {
        Ok(self.with(|m| m.heads.get(run_id).cloned()))
    }
    fn head_put(&self, run_id: &str, row: &RunHeadRow) -> bool {
        self.with(|m| m.heads.insert(run_id.to_string(), row.clone()));
        true
    }
    fn meta_get(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self.with(|m| m.meta.get(key).cloned()))
    }
    fn meta_put(&self, key: &str, value: &str) -> bool {
        self.with(|m| {
            m.meta.insert(key.to_string(), value.to_string());
        });
        true
    }
    fn erase(&self, now_ms: u64) -> Result<usize, StorageError> {
        Ok(self.with(|m| {
            let n = m.devices.len();
            for (id, _) in m.devices.drain() {
                m.revoked.insert(id, now_ms);
            }
            m.revoked
                .insert(tamma_brain_core::auth::ERASED_SEAT_MARKER.into(), now_ms);
            m.replay.clear();
            m.idem.clear();
            m.hwm.clear();
            m.runs.clear();
            m.run_last_seq.clear();
            m.run_prompts.clear();
            m.heads.clear();
            // A repeated erase keeps the first erase time (never later), if
            // it is readable; a corrupt one is replaced.
            let first = m
                .meta
                .remove(ERASE_AT_KEY)
                .filter(|v| v.parse::<u64>().is_ok());
            m.meta.clear();
            m.meta.insert(
                ERASE_AT_KEY.into(),
                first.unwrap_or_else(|| {
                    now_ms
                        .saturating_add(tamma_brain_core::auth::SEAT_ERASE_GRACE_MS)
                        .to_string()
                }),
            );
            n
        }))
    }
    fn purge(&self, now_ms: u64, r: &Retention) -> bool {
        self.with(|m| {
            m.replay.retain(|_, exp| *exp > now_ms);
            m.idem
                .retain(|_, i| i.stored_at_ms.saturating_add(r.idem_ttl_ms) > now_ms);
            m.hwm.retain(|_, h| h.1.saturating_add(r.hwm_ms) > now_ms);
            m.runs.retain(|_, run| run_expiry(run, r) > now_ms);
            let held = m.held();
            m.heads
                .retain(|id, h| held.contains(id) || head_expiry(h, r) > now_ms);
            let go_on: HashSet<String> = m.heads.keys().filter(|k| m.goes_on(k)).cloned().collect();
            m.run_last_seq
                .retain(|id, s| go_on.contains(id) || s.1.saturating_add(r.hwm_ms) > now_ms);
            m.run_prompts.retain(|id, p| {
                go_on.contains(id) || p.1.saturating_add(r.run_max_age_ms) > now_ms
            });
        });
        true
    }
    fn next_expiry(&self, r: &Retention) -> Result<Option<u64>, StorageError> {
        Ok(self.with(|m| {
            let idem = m
                .idem
                .values()
                .map(|i| i.stored_at_ms.saturating_add(r.idem_ttl_ms));
            let hwm = m.hwm.values().map(|h| h.1.saturating_add(r.hwm_ms));
            let runs = m.runs.values().map(|run| run_expiry(run, r));
            let seqs = m
                .run_last_seq
                .iter()
                .filter(|(id, _)| !m.goes_on(id))
                .map(|(_, s)| s.1.saturating_add(r.hwm_ms));
            let prompts = m
                .run_prompts
                .iter()
                .filter(|(id, _)| !m.goes_on(id))
                .map(|(_, p)| p.1.saturating_add(r.run_max_age_ms));
            let held = m.held();
            let heads = m
                .heads
                .iter()
                .filter(|(id, _)| !held.contains(*id))
                .map(|(_, h)| head_expiry(h, r));
            let all = idem.chain(hwm).chain(runs).chain(seqs);
            all.chain(prompts).chain(heads).min()
        }))
    }
}
