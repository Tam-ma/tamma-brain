//! Retention decisions when seat storage reads fail. A failed read must never
//! schedule a wipe, and stored data must still get an alarm.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tamma_brain_lite::{
    retention::{after_request, on_alarm, AlarmAction, Retention, ALARM_RETRY_MS, ERASE_AT_KEY},
    storage::{Claim, IdemRow, MemSeatStorage, RunHeadRow, SeatStorage, StorageError},
};
use tamma_brain_protocol::RunEvent;

/// In-memory storage whose erased-seat check and expiry read can be made to
/// fail. `device_is_revoked` fails closed (`true`) while failing, as the SQL
/// storage does.
#[derive(Default)]
struct Failing {
    m: MemSeatStorage,
    fail: AtomicBool,
    /// Only the atomic step claim fails; every read works.
    fail_claims: AtomicBool,
    /// Step claims attempted.
    claims: AtomicU32,
}

impl Failing {
    fn failing(&self) -> bool {
        self.fail.load(Ordering::SeqCst)
    }
}

impl SeatStorage for Failing {
    fn bound_seat(&self) -> Result<Option<String>, StorageError> {
        self.m.bound_seat()
    }
    fn bind_seat(&self, k: &str) -> bool {
        self.m.bind_seat(k)
    }
    fn device_key(&self, d: &str) -> Option<[u8; 32]> {
        self.m.device_key(d)
    }
    fn device_counts(&self) -> (u32, u32) {
        self.m.device_counts()
    }
    fn device_is_revoked(&self, d: &str) -> bool {
        self.failing() || self.m.device_is_revoked(d)
    }
    fn seat_erased(&self) -> Result<bool, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.seat_erased()
    }
    fn device_insert(&self, d: &str, k: [u8; 32], n: u64) {
        self.m.device_insert(d, k, n)
    }
    fn device_revoke(&self, d: &str, n: u64) -> bool {
        self.m.device_revoke(d, n)
    }
    fn replay_insert(&self, i: [u8; 32], e: u64, n: u64) -> bool {
        self.m.replay_insert(i, e, n)
    }
    fn idem_get(&self, k: &str) -> Result<Option<IdemRow>, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.idem_get(k)
    }
    fn run_prompts_get(&self, r: &str) -> Result<Option<String>, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.run_prompts_get(r)
    }
    fn run_prompts_put(&self, r: &str, p: &str, n: u64) -> bool {
        self.m.run_prompts_put(r, p, n)
    }
    fn idem_put(&self, k: &str, r: IdemRow) -> bool {
        self.m.idem_put(k, r)
    }
    fn hwm_get(&self, s: &str) -> Result<Option<u32>, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.hwm_get(s)
    }
    fn hwm_put(&self, s: &str, q: u32, n: u64) -> bool {
        self.m.hwm_put(s, q, n)
    }
    fn idem_claim_step(
        &self,
        k: &str,
        r: IdemRow,
        scope: &str,
        step_seq: u32,
        target_hwm: u32,
    ) -> Claim {
        self.claims.fetch_add(1, Ordering::SeqCst);
        if self.failing() || self.fail_claims.load(Ordering::SeqCst) {
            return Claim::Failed;
        }
        self.m.idem_claim_step(k, r, scope, step_seq, target_hwm)
    }
    fn event_append(&self, r: &str, e: &RunEvent, n: u64) -> Option<u32> {
        self.m.event_append(r, e, n)
    }
    fn events_after(&self, r: &str, a: u32) -> Vec<RunEvent> {
        self.m.events_after(r, a)
    }
    fn head_get(&self, r: &str) -> Result<Option<RunHeadRow>, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.head_get(r)
    }
    fn head_put(&self, r: &str, h: &RunHeadRow) -> bool {
        self.m.head_put(r, h)
    }
    fn meta_get(&self, k: &str) -> Result<Option<String>, StorageError> {
        self.m.meta_get(k)
    }
    fn meta_put(&self, k: &str, v: &str) -> bool {
        self.m.meta_put(k, v)
    }
    fn erase(&self, n: u64) -> Result<usize, StorageError> {
        self.m.erase(n)
    }
    fn purge(&self, n: u64, r: &Retention) -> bool {
        self.m.purge(n, r)
    }
    fn next_expiry(&self, r: &Retention) -> Result<Option<u64>, StorageError> {
        if self.failing() {
            return Err(StorageError);
        }
        self.m.next_expiry(r)
    }
}

fn live_seat_with_a_run() -> Failing {
    let st = Failing::default();
    assert!(st.bind_seat("t/s"));
    st.device_insert("dev1", [1; 32], 0);
    let ev: RunEvent =
        serde_json::from_value(serde_json::json!({"seq": 0, "at_ms": 0, "kind": "run.started"}))
            .expect("event");
    st.event_append("r", &ev, 1_000);
    st.fail.store(true, Ordering::SeqCst);
    st
}

#[test]
fn a_failed_read_never_schedules_a_wipe_of_a_live_seat() {
    let st = live_seat_with_a_run();
    // A request and an alarm while reads fail: retry soon, record nothing.
    assert_eq!(
        after_request(&st, None, 1_000),
        Some(1_000 + ALARM_RETRY_MS)
    );
    assert_eq!(
        on_alarm(&st, 2_000),
        AlarmAction::SetAt(2_000 + ALARM_RETRY_MS)
    );
    assert_eq!(st.meta_get(ERASE_AT_KEY).expect("read"), None);
    // Reads work again: ordinary retention, no wipe.
    st.fail.store(false, Ordering::SeqCst);
    assert!(matches!(on_alarm(&st, 3_000), AlarmAction::SetAt(_)));
    assert!(st.device_key("dev1").is_some());
}

#[test]
fn stored_data_gets_a_retry_alarm_when_its_expiry_cannot_be_read() {
    let st = live_seat_with_a_run();
    assert_eq!(
        after_request(&st, None, 1_000),
        Some(1_000 + ALARM_RETRY_MS)
    );
    // An alarm already sooner is left alone.
    assert_eq!(after_request(&st, Some(1_500), 1_000), None);
}

#[test]
fn failed_atomic_step_claim_leaves_no_replayable_cache_or_hwm() {
    use std::sync::Arc;
    use tamma_brain_core::store::{IdemKey, IdemOutcome, IdempotencyStore, Op};
    use tamma_brain_lite::adapters::SeatIdempotency;

    let st = Arc::new(live_seat_with_a_run());
    let idem = SeatIdempotency::new(st.clone(), 60_000);
    let key = IdemKey {
        scope: [0x99; 16],
        step_seq: 1,
        op: Op::Cancel,
    };
    let fp = [0x11; 32];
    // Reads that fail are unavailable, not a miss (503).
    assert_eq!(idem.lookup(&key, &fp, 1_001), IdemOutcome::Unavailable);
    assert_eq!(
        idem.high_water(&key.scope, 0),
        Err(tamma_brain_core::store::StoreUnavailable)
    );
    // Reads work and only the claim itself fails: the write gets as far as
    // the claim, and that failure is not a conflict: nothing is known (503).
    st.fail.store(false, Ordering::SeqCst);
    st.fail_claims.store(true, Ordering::SeqCst);
    assert_eq!(
        idem.store(key, fp, Arc::from(&b"{\"decision\":\"halt\"}"[..]), 1_000),
        IdemOutcome::Unavailable
    );
    assert_eq!(st.claims.load(Ordering::SeqCst), 1, "the claim was tried");
    // Neither cached response nor HWM was written when the atomic claim failed.
    assert_eq!(idem.lookup(&key, &fp, 1_001), IdemOutcome::Miss);
    assert_eq!(idem.high_water(&key.scope, 0), Ok(None));
    st.fail_claims.store(false, Ordering::SeqCst);
    // A real conflict stays one.
    assert_eq!(
        idem.store(key, fp, Arc::from(&b"{}"[..]), 1_002),
        IdemOutcome::Miss
    );
    let later = IdemKey {
        op: Op::NextStep,
        ..key
    };
    assert_eq!(
        idem.store(later, [0x22; 32], Arc::from(&b"{}"[..]), 1_003),
        IdemOutcome::Conflict
    );
}
