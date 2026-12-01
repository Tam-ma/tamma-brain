//! Time-driven deletion: a seat's run data goes when its Durable Object
//! alarm fires, whether or not the seat makes another request.

mod common;

use common::*;
use serde_json::json;
use tamma_brain_core::{
    auth::SEAT_ERASE_GRACE_MS,
    store::{RUN_DATA_MAX_AGE_MS, RUN_DATA_RETENTION_MS},
};
use tamma_brain_lite::{retention::RETENTION, LiteRequest, SeatStorage};

const H: u64 = 3_600_000;

fn run_ids(s: &Seat<'_>, n: usize) -> Vec<String> {
    (0..n)
        .map(|_| {
            let r = s.start_v2("issue-to-pr");
            assert_eq!(r.status, 200, "{}", r.body);
            r.body["run_id"].as_str().expect("run_id").to_string()
        })
        .collect()
}

#[test]
fn an_idle_seat_loses_its_runs_by_alarm_within_48_hours() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-r", "seat-1");
    assert_eq!(s.register().status, 201);
    let runs = run_ids(&s, 3);
    let st = t.storage("tenant-r/seat-1");
    for r in &runs {
        assert!(!st.events_after(r, 0).is_empty());
    }
    let last = t.now();
    // The alarm is set, at the latest by the first expiry.
    let first = t.alarm("tenant-r/seat-1").expect("alarm set");
    assert!(first <= last + RUN_DATA_RETENTION_MS);

    // No more requests. Evictions lose nothing that matters.
    t.restart();
    t.advance(RUN_DATA_RETENTION_MS - H);
    t.fire_alarms();
    for r in &runs {
        assert!(!st.events_after(r, 0).is_empty(), "kept within 47 h");
    }

    t.advance(H);
    assert!(t.fire_alarms() > 0);
    for r in &runs {
        assert!(st.events_after(r, 0).is_empty(), "purged by 47 h");
    }
    // Under 48 hours after the last activity, every run row is gone; the
    // high-water marks (no run content) follow at 48 h, and then nothing
    // is left, so the alarm is cleared.
    assert!(t.now() - last < 48 * H);
    t.advance(H);
    t.fire_alarms();
    assert_eq!(st.next_expiry(&RETENTION), Ok(None));
    assert_eq!(t.alarm("tenant-r/seat-1"), None);
    // The binding and devices are untouched: the seat still works.
    let mut s = s;
    s.refresh(k);
    assert_eq!(s.start_v2("issue-to-pr").status, 200);
}

#[test]
fn a_run_kept_active_is_still_deleted_seven_days_after_it_starts() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-a", "seat-1");
    assert_eq!(s.register().status, 201);
    let run = run_ids(&s, 1).remove(0);
    let st = t.storage("tenant-a/seat-1");
    let started = t.now();
    // Keep touching the run's record (as activity would) every 6 hours.
    let mut seen = started;
    while seen < started + RUN_DATA_MAX_AGE_MS - 6 * H {
        t.advance(6 * H);
        seen = t.now();
        st.event_append(&run, &event(), seen);
        s.refresh(k);
        // A request keeps the alarm current, as the worker does.
        let _ = s.start_v2("issue-to-pr");
        t.fire_alarms();
        assert!(!st.events_after(&run, 0).is_empty());
    }
    t.advance(started + RUN_DATA_MAX_AGE_MS - t.now());
    t.fire_alarms();
    assert!(st.events_after(&run, 0).is_empty(), "capped at 7 days");
}

fn event() -> tamma_brain_protocol::RunEvent {
    serde_json::from_value(json!({"seq": 0, "at_ms": 0, "kind": "stage.changed"})).expect("event")
}

#[test]
fn a_seat_erase_takes_the_alarm_and_still_wins() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-x", "seat-1");
    assert_eq!(s.register().status, 201);
    run_ids(&s, 1);
    // A cached answer (client_request_id) expires in 15 minutes, well before
    // the erase would be due: the retention alarm is the earlier one.
    let r = s.post(
        "/v1/workflows/start",
        json!({"workflow_id": "issue-to-pr", "issue": issue(), "protocol_version": "v2",
               "client_request_id": "cid-1"}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let retention_alarm = t.alarm("tenant-x/seat-1").expect("retention alarm");
    assert!(retention_alarm < t.now() + SEAT_ERASE_GRACE_MS);

    let erased_at = t.now();
    let admin = t.fixture.keys.admin_token.clone().expect("admin");
    let r = t.send(LiteRequest {
        method: "POST".into(),
        path: "/v1/seats/erase".into(),
        headers: vec![
            ("authorization".into(), format!("Bearer {admin}")),
            ("content-type".into(), "application/json".into()),
        ],
        body: serde_json::to_vec(&json!({"tenant_id": "tenant-x", "seat_id": "seat-1"}))
            .expect("json"),
    });
    assert_eq!(r.status, 200);
    let erase_alarm = t.alarm("tenant-x/seat-1").expect("erase alarm");
    assert_eq!(erase_alarm, erased_at + SEAT_ERASE_GRACE_MS);
    assert_ne!(erase_alarm, retention_alarm);

    // Requests during the grace period never move it, nor does the time
    // the retention alarm would have fired.
    let _ = s.start_v2("issue-to-pr");
    assert_eq!(t.alarm("tenant-x/seat-1"), Some(erase_alarm));
    t.advance(retention_alarm.saturating_sub(t.now()));
    t.fire_alarms();
    assert_eq!(t.alarm("tenant-x/seat-1"), Some(erase_alarm));
    assert!(t
        .storage("tenant-x/seat-1")
        .bound_seat()
        .expect("read")
        .is_some());

    // At the erase time the whole storage goes, binding and tombstones too.
    t.advance(erase_alarm - t.now());
    assert_eq!(t.fire_alarms(), 1);
    let st = t.storage("tenant-x/seat-1");
    assert_eq!(st.bound_seat().expect("read"), None);
    assert_eq!(st.device_counts(), (0, 0));
    assert_eq!(t.alarm("tenant-x/seat-1"), None);
}
