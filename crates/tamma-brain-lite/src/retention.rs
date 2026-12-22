//! Time-driven deletion for one seat's storage.
//!
//! A Durable Object has a single alarm. It serves two jobs:
//!
//! * **Erase.** After an admin seat erase, [`SeatStorage::erase`] records the
//!   time the whole storage must be deleted ([`ERASE_AT_KEY`]). While that
//!   marker is present, the alarm belongs to the erase: a request only
//!   restores it to the erase time when it is missing or later, and when it
//!   fires before the erase is due it is set back to the erase time, never
//!   later.
//! * **Retention.** Otherwise the alarm is kept no later than the moment the
//!   oldest stored row expires ([`SeatStorage::next_expiry`]). When it fires,
//!   expired rows are purged and the alarm is set for the next expiry, or
//!   cleared when nothing is left. Deletion therefore does not depend on the
//!   seat making further requests.
//!
//! The functions here are pure over [`SeatStorage`], so the Durable Object
//! (`tamma-brain-lite-worker`) and the in-process test harness drive the same
//! decisions.

use tamma_brain_core::{
    auth::SEAT_ERASE_GRACE_MS,
    store::{RUN_DATA_MAX_AGE_MS, RUN_DATA_RETENTION_MS},
};

use crate::{
    settings::{IDEMPOTENCY_TTL_MS, RETENTION_MS},
    storage::{SeatStorage, StorageError},
};

/// Named value holding the time (ms since epoch) at which an erased seat's
/// storage is deleted in full. Written by [`SeatStorage::erase`].
pub const ERASE_AT_KEY: &str = "erase_at";

/// How soon a failed alarm decision (unreadable storage) is retried.
pub const ALARM_RETRY_MS: u64 = 60_000;

/// How long each kind of row is kept. A row is deleted once `now` reaches
/// its expiry; [`SeatStorage::next_expiry`] reports the earliest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Cached idempotent answers: this long after they were stored.
    pub idem_ttl_ms: u64,
    /// Runs and their events: this long after the run's last activity...
    pub run_idle_ms: u64,
    /// ...or this long after the run started, whichever is sooner.
    pub run_max_age_ms: u64,
    /// Per-run high-water marks (a 16-byte scope and a step number; no run
    /// content): this long after they were last written. Must outlive any
    /// run token, so a stale token stays rejected.
    pub hwm_ms: u64,
}

/// Lite's retention.
pub const RETENTION: Retention = Retention {
    idem_ttl_ms: IDEMPOTENCY_TTL_MS,
    run_idle_ms: RUN_DATA_RETENTION_MS,
    run_max_age_ms: RUN_DATA_MAX_AGE_MS,
    hwm_ms: RETENTION_MS,
};

/// What the Durable Object does with its alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmAction {
    /// The erase grace period is over: delete the whole storage.
    DeleteAll,
    /// Set the alarm for this time (ms since epoch).
    SetAt(u64),
    /// Nothing is left to delete: clear the alarm.
    Clear,
}

/// When an erased seat's storage is due for deletion, if it was erased.
///
/// A seat erased before [`ERASE_AT_KEY`] existed carries only the erased-seat
/// marker tombstone. For such a seat the time is recorded now, a full grace
/// period from `now`, so the wipe still happens (and never sooner than the
/// grace period promises). The original erase's alarm already waited one
/// grace period, so such a seat is wiped up to two grace periods after its
/// erase; its run data was deleted at the erase itself. A failed read or
/// write is an error, never a reason to schedule a wipe.
pub fn erase_due_at<S: SeatStorage + ?Sized>(
    store: &S,
    now: u64,
) -> Result<Option<u64>, StorageError> {
    match store.meta_get(ERASE_AT_KEY)? {
        // Only `erase` writes it: unparseable means corrupt. Do not guess a
        // time in either direction.
        Some(v) => v.parse().map(Some).map_err(|_| StorageError),
        None if store.seat_erased()? => {
            let at = now.saturating_add(SEAT_ERASE_GRACE_MS);
            if store.meta_put(ERASE_AT_KEY, &at.to_string()) {
                Ok(Some(at))
            } else {
                Err(StorageError)
            }
        }
        None => Ok(None),
    }
}

/// After a request: the alarm time to set, or `None` to leave the alarm
/// alone. The alarm is only ever moved earlier:
///
/// * while an erase is pending, to the erase time if the alarm is missing or
///   later;
/// * otherwise, to the oldest stored row's expiry if the alarm is missing or
///   later;
/// * if storage cannot be read, to a retry shortly, if the alarm is missing
///   or later, so stored data never waits on a further request.
pub fn after_request<S: SeatStorage + ?Sized>(
    store: &S,
    current: Option<u64>,
    now: u64,
) -> Option<u64> {
    let due = match erase_due_at(store, now) {
        Ok(Some(at)) => at,
        Ok(None) => match store.next_expiry(&RETENTION) {
            Ok(Some(t)) => t.max(now),
            Ok(None) => return None,
            Err(_) => now + ALARM_RETRY_MS,
        },
        Err(_) => now + ALARM_RETRY_MS,
    };
    match current {
        Some(c) if c <= due => None,
        _ => Some(due),
    }
}

/// The alarm fired: erase, or purge and pick the next alarm.
pub fn on_alarm<S: SeatStorage + ?Sized>(store: &S, now: u64) -> AlarmAction {
    match erase_due_at(store, now) {
        Ok(Some(at)) if now >= at => return AlarmAction::DeleteAll,
        // Early (clock skew): back to the erase time, never later.
        Ok(Some(at)) => return AlarmAction::SetAt(at),
        Err(_) => return AlarmAction::SetAt(now + ALARM_RETRY_MS),
        Ok(None) => {}
    }
    if !store.purge(now, &RETENTION) {
        return AlarmAction::SetAt(now + ALARM_RETRY_MS);
    }
    match store.next_expiry(&RETENTION) {
        // A purge leaves only rows expiring after `now`.
        Ok(Some(t)) => AlarmAction::SetAt(t.max(now + 1)),
        Ok(None) => AlarmAction::Clear,
        Err(_) => AlarmAction::SetAt(now + ALARM_RETRY_MS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{IdemRow, MemSeatStorage};
    use tamma_brain_core::auth::ERASED_SEAT_MARKER;
    use tamma_brain_protocol::RunEvent;

    const H: u64 = 3_600_000;

    fn ev() -> RunEvent {
        serde_json::from_value(serde_json::json!({"seq": 0, "at_ms": 0, "kind": "run.started"}))
            .expect("event")
    }

    #[test]
    fn empty_storage_needs_no_alarm() {
        let st = MemSeatStorage::default();
        assert_eq!(after_request(&st, None, 10), None);
        assert_eq!(on_alarm(&st, 10), AlarmAction::Clear);
    }

    #[test]
    fn alarm_is_set_at_the_oldest_expiry_and_only_moved_earlier() {
        let st = MemSeatStorage::default();
        st.event_append("r", &ev(), 1_000);
        let due = 1_000 + RUN_DATA_RETENTION_MS;
        assert_eq!(after_request(&st, None, 1_000), Some(due));
        // An alarm already at or before the expiry is left alone...
        assert_eq!(after_request(&st, Some(due), 2_000), None);
        assert_eq!(after_request(&st, Some(5), 2_000), None);
        // ...a later one is pulled in.
        assert_eq!(after_request(&st, Some(due + 1), 2_000), Some(due));
        // A cached answer expires first.
        assert!(st.idem_put(
            "k",
            IdemRow {
                fingerprint: [0; 32],
                body: b"{}".to_vec(),
                stored_at_ms: 3_000,
            }
        ));
        assert_eq!(
            after_request(&st, Some(due), 3_000),
            Some(3_000 + IDEMPOTENCY_TTL_MS)
        );
    }

    #[test]
    fn alarm_purges_and_reschedules_until_empty() {
        let st = MemSeatStorage::default();
        st.event_append("old", &ev(), 0);
        st.event_append("new", &ev(), 10 * H);
        assert!(st.hwm_put("scope", 1, 0));
        // First expiry: the old run.
        assert_eq!(
            on_alarm(&st, RUN_DATA_RETENTION_MS),
            AlarmAction::SetAt(RETENTION_MS)
        );
        assert!(st.events_after("old", 0).is_empty());
        assert_eq!(st.events_after("new", 0).len(), 1);
        // Then the high-water mark and old sequence counter, then the new run
        // at 47h, then its sequence counter at 48h, then nothing.
        assert_eq!(
            on_alarm(&st, RETENTION_MS),
            AlarmAction::SetAt(10 * H + RUN_DATA_RETENTION_MS)
        );
        assert_eq!(st.hwm_get("scope"), Ok(None));
        assert_eq!(
            on_alarm(&st, 10 * H + RUN_DATA_RETENTION_MS),
            AlarmAction::SetAt(10 * H + RETENTION_MS)
        );
        assert!(st.events_after("new", 0).is_empty());
        assert_eq!(on_alarm(&st, 10 * H + RETENTION_MS), AlarmAction::Clear);
    }

    #[test]
    fn sequence_counter_survives_47h_purge_and_is_pruned_at_48h() {
        let st = MemSeatStorage::default();
        assert_eq!(st.event_append("r1", &ev(), 1_000), Some(1));
        assert_eq!(st.event_append("r1", &ev(), 2_000), Some(2));
        // 47h alarm purges event payloads, keeps sequence counter until 48h.
        assert_eq!(
            on_alarm(&st, 2_000 + RUN_DATA_RETENTION_MS),
            AlarmAction::SetAt(2_000 + RETENTION_MS)
        );
        assert!(st.events_after("r1", 0).is_empty());
        // Appending within the 48h window continues monotonically at seq 3.
        let t_fin = 2_000 + RUN_DATA_RETENTION_MS + 10_000;
        assert_eq!(st.event_append("r1", &ev(), t_fin), Some(3));
        let seen = st.events_after("r1", 2);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].seq, 3);
        // Once idle past 48h from the last event, both payload and sequence
        // counter are pruned and the alarm clears cleanly.
        assert_eq!(
            on_alarm(&st, t_fin + RUN_DATA_RETENTION_MS),
            AlarmAction::SetAt(t_fin + RETENTION_MS)
        );
        assert_eq!(on_alarm(&st, t_fin + RETENTION_MS), AlarmAction::Clear);
        assert_eq!(st.next_expiry(&RETENTION), Ok(None));
        // A fresh append after 48h GC starts clean at 1 (no leaked row).
        assert_eq!(
            st.event_append("r1", &ev(), t_fin + RETENTION_MS + 1),
            Some(1)
        );
    }

    #[test]
    fn an_active_run_is_capped_at_its_max_age() {
        let st = MemSeatStorage::default();
        let mut t = 0;
        while t < RUN_DATA_MAX_AGE_MS {
            st.event_append("r", &ev(), t);
            t += 6 * H;
        }
        // Still active 162 h in; the cap, not the idle time, sets the alarm.
        assert_eq!(
            after_request(&st, None, t - 6 * H),
            Some(RUN_DATA_MAX_AGE_MS)
        );
        on_alarm(&st, RUN_DATA_MAX_AGE_MS);
        assert!(st.events_after("r", 0).is_empty());
    }

    #[test]
    fn a_pending_erase_owns_the_alarm() {
        let st = MemSeatStorage::default();
        st.event_append("r", &ev(), 0);
        assert!(st.bind_seat("t/s"));
        st.erase(100).expect("erase");
        let at = erase_due_at(&st, 100).expect("read").expect("pending");
        assert_eq!(at, 100 + tamma_brain_core::auth::SEAT_ERASE_GRACE_MS);
        // Requests leave it alone, whatever the current alarm.
        st.event_append("late", &ev(), 200);
        assert_eq!(after_request(&st, Some(at), 200), None);
        assert_eq!(after_request(&st, Some(at - 1), 200), None);
        // ...except to restore a missing or later alarm, never past the erase.
        assert_eq!(after_request(&st, None, 200), Some(at));
        assert_eq!(after_request(&st, Some(at + 1), 200), Some(at));
        // Fired early: back to the erase time. Due: delete everything.
        assert_eq!(on_alarm(&st, at - 1), AlarmAction::SetAt(at));
        assert_eq!(on_alarm(&st, at), AlarmAction::DeleteAll);
    }

    #[test]
    fn a_corrupt_erase_marker_is_neither_purged_over_nor_erased() {
        let st = MemSeatStorage::default();
        assert!(st.meta_put(ERASE_AT_KEY, "soon"));
        assert_eq!(after_request(&st, None, 5), Some(5 + ALARM_RETRY_MS));
        assert_eq!(after_request(&st, Some(1), 5), None);
        assert_eq!(on_alarm(&st, 5), AlarmAction::SetAt(5 + ALARM_RETRY_MS));
        assert_eq!(
            st.meta_get(ERASE_AT_KEY).expect("read").as_deref(),
            Some("soon")
        );
    }

    #[test]
    fn a_seat_erased_before_the_erase_time_was_recorded_is_still_wiped() {
        // The old erase wrote the marker tombstone and an alarm, no erase_at.
        let st = MemSeatStorage::default();
        assert!(st.bind_seat("t/s"));
        st.device_insert("d", [1; 32], 0);
        assert!(st.device_revoke("d", 0));
        st.device_insert(ERASED_SEAT_MARKER, [0; 32], 0);
        assert!(st.device_revoke(ERASED_SEAT_MARKER, 0));
        // Its alarm fires after the new code deploys: the wipe is scheduled
        // a full grace period out and then happens.
        let at = 1_000 + SEAT_ERASE_GRACE_MS;
        assert_eq!(on_alarm(&st, 1_000), AlarmAction::SetAt(at));
        assert_eq!(erase_due_at(&st, 5_000).expect("read"), Some(at));
        assert_eq!(on_alarm(&st, at), AlarmAction::DeleteAll);
    }

    #[test]
    fn a_repeated_erase_keeps_the_first_erase_time() {
        let st = MemSeatStorage::default();
        st.erase(100).expect("erase");
        st.erase(5_000).expect("erase again");
        assert_eq!(
            erase_due_at(&st, 5_000).expect("read"),
            Some(100 + SEAT_ERASE_GRACE_MS)
        );
    }

    #[test]
    fn a_repeated_erase_replaces_a_corrupt_erase_time() {
        let st = MemSeatStorage::default();
        assert!(st.meta_put(ERASE_AT_KEY, "soon"));
        st.erase(100).expect("erase");
        assert_eq!(
            erase_due_at(&st, 100).expect("read"),
            Some(100 + SEAT_ERASE_GRACE_MS)
        );
    }
}
