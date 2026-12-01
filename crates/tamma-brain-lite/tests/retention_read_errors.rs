//! Retention decisions when seat storage reads fail. A failed read must never
//! schedule a wipe, and stored data must still get an alarm.

use std::sync::atomic::{AtomicBool, Ordering};

use tamma_brain_lite::{
    retention::{after_request, on_alarm, AlarmAction, Retention, ALARM_RETRY_MS, ERASE_AT_KEY},
    storage::{IdemRow, MemSeatStorage, SeatStorage, StorageError},
};
use tamma_brain_protocol::RunEvent;

/// In-memory storage whose erased-seat check and expiry read can be made to
/// fail. `device_is_revoked` fails closed (`true`) while failing, as the SQL
/// storage does.
#[derive(Default)]
struct Failing {
    m: MemSeatStorage,
    fail: AtomicBool,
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
    fn idem_get(&self, k: &str) -> Option<IdemRow> {
        self.m.idem_get(k)
    }
    fn idem_put(&self, k: &str, r: IdemRow) -> bool {
        self.m.idem_put(k, r)
    }
    fn hwm_get(&self, s: &str) -> Option<u32> {
        self.m.hwm_get(s)
    }
    fn hwm_put(&self, s: &str, q: u32, n: u64) -> bool {
        self.m.hwm_put(s, q, n)
    }
    fn event_append(&self, r: &str, e: &RunEvent, n: u64) -> Option<u32> {
        self.m.event_append(r, e, n)
    }
    fn events_after(&self, r: &str, a: u32) -> Vec<RunEvent> {
        self.m.events_after(r, a)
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
