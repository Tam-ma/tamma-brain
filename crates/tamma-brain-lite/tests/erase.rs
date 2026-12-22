//! Admin seat erasure (account deletion) on Lite.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_lite::{
    storage::{IdemRow, MemSeatStorage},
    LiteRequest, SeatService, SeatStorage,
};

const ERASE: &str = "/v1/seats/erase";

fn erase_request(bearer: &str, body: &Value) -> LiteRequest {
    LiteRequest {
        method: "POST".into(),
        path: ERASE.into(),
        headers: vec![
            ("authorization".into(), format!("Bearer {bearer}")),
            ("content-type".into(), "application/json".into()),
        ],
        body: serde_json::to_vec(body).expect("json"),
    }
}

fn admin(t: &InProcess) -> String {
    t.fixture.keys.admin_token.clone().expect("admin token")
}

#[test]
fn erase_clears_seat_state_and_keeps_tombstones() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-e", "seat-1");
    assert_eq!(s.register().status, 201);
    let d2 = s.other_device(k, "dev-2");
    assert_eq!(d2.register().status, 201);
    let start = s.start_v2("sample-main");
    assert_eq!(start.status, 200, "{}", start.body);
    let run_id = start.body["run_id"].as_str().expect("run_id").to_string();
    let st = t.storage("tenant-e/seat-1");
    assert!(!st.events_after(&run_id, 0).is_empty());
    assert!(st.meta_get("day_starts").expect("read").is_some());

    let r = to_resp(t.send(erase_request(
        &admin(&t),
        &json!({"tenant_id": "tenant-e", "seat_id": "seat-1"}),
    )));
    assert_eq!(r.status, 200, "{}", r.body);
    // Exactly this: Lite never claims `logged` (only the router can).
    assert_eq!(r.body, json!({"erased": true}));
    assert!(r.body.get("logged").is_none());

    // Runs, events and counters are gone; the binding stays until the wipe.
    assert!(st.events_after(&run_id, 0).is_empty());
    assert_eq!(st.meta_get("day_starts").expect("read"), None);
    assert_eq!(
        st.bound_seat().expect("read").as_deref(),
        Some("tenant-e/seat-1")
    );
    // Both devices are tombstones (plus the erased-seat marker), keys gone.
    assert_eq!(st.device_counts(), (0, 3));
    assert_eq!(st.device_key(&s.device_id), None);
    assert!(st.device_is_revoked(&s.device_id) && st.device_is_revoked("dev-2"));

    // A still-valid bearer gets nothing back, from any instance.
    t.restart();
    assert_eq!(s.start_v2("sample-main").status, 401);
    assert_eq!(s.register().status, 403);
    // Not even a new device with its own key-bound bearer.
    let d3 = s.other_device(k, "dev-3");
    let r = d3.register();
    assert_eq!(r.status, 403, "{}", r.body);

    // Repeating is a success.
    let r = to_resp(t.send(erase_request(
        &admin(&t),
        &json!({"tenant_id": "tenant-e", "seat_id": "seat-1"}),
    )));
    assert_eq!(r.status, 200, "{}", r.body);
}

#[test]
fn erase_is_refused_to_a_seat_bearer_and_checks_ids() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-n", "seat-1");
    assert_eq!(s.register().status, 201);
    let own = json!({"tenant_id": "tenant-n", "seat_id": "seat-1"});

    // The seat's own bearer, with or without its device proof.
    let r = s.post(ERASE, own.clone());
    assert_eq!(r.status, 401, "{}", r.body);
    let r = to_resp(t.send(erase_request(&s.bearer, &own)));
    assert_eq!(r.status, 401, "{}", r.body);
    // The same refusal from the seat service itself (past the front).
    let svc = SeatService::new(t.storage("tenant-n/seat-1"), &t.fixture.settings);
    let req = s.request(ERASE, &own);
    let r = to_resp(svc.handle(&t.fixture.packs(&req, t.now()), &req, t.now()));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(s.start_v2("sample-main").status, 200, "nothing erased");

    for bad in [
        json!({"tenant_id": "tenant-n", "seat_id": "../seat-1"}),
        json!({"tenant_id": "tenant-n"}),
        json!({"tenant_id": "tenant-n", "seat_id": "seat-1", "x": 1}),
    ] {
        let r = to_resp(t.send(erase_request(&admin(&t), &bad)));
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
    }
}

#[test]
fn erase_refuses_a_storage_bound_to_another_seat() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let a = Seat::new(&t, k, "tenant-f", "seat-a");
    assert_eq!(a.register().status, 201);
    // A service over seat-a's storage asked to erase seat-b.
    let svc = SeatService::new(t.storage("tenant-f/seat-a"), &t.fixture.settings);
    let req = erase_request(
        &admin(&t),
        &json!({"tenant_id": "tenant-f", "seat_id": "seat-b"}),
    );
    let r = to_resp(svc.handle(&t.fixture.packs(&req, t.now()), &req, t.now()));
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(a.start_v2("sample-main").status, 200, "seat-a untouched");
}

#[test]
fn erase_of_an_unused_seat_writes_only_the_marker_and_blocks_enrolment() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let r = to_resp(t.send(erase_request(
        &admin(&t),
        &json!({"tenant_id": "tenant-u", "seat_id": "seat-never"}),
    )));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["erased"], true);
    // Only the binding and the opaque erased-seat marker; no channel
    // high-water mark or other value (the erase never loads packs).
    let st = t.storage("tenant-u/seat-never");
    assert_eq!(
        st.bound_seat().expect("read").as_deref(),
        Some("tenant-u/seat-never")
    );
    assert_eq!(st.device_counts(), (0, 1));
    assert!(st.device_is_revoked(tamma_brain_core::auth::ERASED_SEAT_MARKER));
    assert_eq!(st.meta_get("flow_index:lite:test").expect("read"), None);
    // A bearer issued before the erase cannot enrol a first device.
    let s = Seat::new(&t, k, "tenant-u", "seat-never");
    let r = s.register();
    assert_eq!(r.status, 403, "{}", r.body);
}

#[test]
fn storage_erase_drops_every_row_but_the_binding_and_tombstones() {
    let st = MemSeatStorage::default();
    assert!(st.bind_seat("t/s"));
    st.device_insert("d1", [7; 32], 1);
    st.device_insert("d2", [8; 32], 1);
    assert!(st.device_revoke("d2", 2));
    assert!(st.replay_insert([1; 32], 10_000, 3));
    assert!(st.idem_put(
        "k",
        IdemRow {
            fingerprint: [2; 32],
            body: b"{}".to_vec(),
            stored_at_ms: 3,
        }
    ));
    assert!(st.hwm_put("scope", 4, 3));
    assert!(st.meta_put("channel_seq", "9"));
    assert_eq!(st.erase(5), Ok(1));
    assert_eq!(st.bound_seat().expect("read").as_deref(), Some("t/s"));
    assert_eq!(st.device_key("d1"), None);
    assert!(st.device_is_revoked("d1") && st.device_is_revoked("d2"));
    assert!(st.device_is_revoked(tamma_brain_core::auth::ERASED_SEAT_MARKER));
    assert_eq!(st.idem_get("k"), Ok(None));
    assert_eq!(st.hwm_get("scope"), Ok(None));
    assert_eq!(st.meta_get("channel_seq").expect("read"), None);
    // The proof id record is gone too.
    assert!(st.replay_insert([1; 32], 10_000, 6));
}
