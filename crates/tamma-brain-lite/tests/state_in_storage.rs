//! S2: run state lives in the seat's storage, not in process memory.
//!
//! A Durable Object can be evicted and recreated at any time, and the front
//! Worker runs in any number of isolates. These tests serve one seat from
//! several independent service instances (each with its own engine, caches
//! and limiters) over one shared storage, and throw all of them away in the
//! middle of a run.

mod common;

use common::*;
use serde_json::json;
use tamma_brain_lite::SeatStorage;

#[test]
fn a_run_survives_restarts_and_instance_changes() {
    let t = InProcess::new(Fixture::new(), 3);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-s2", "seat-1");
    assert_eq!(s.register().status, 201);

    let mut run = at_push(&s, k);
    t.restart();
    let (kind, r) = run.step(&s, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"]["wait_id"].clone();
    t.restart();

    // The device and its tombstone-free record survived; the wait is answered
    // (by the person: Lite takes an approval only with `answered_by: user`).
    let r = s.respond(json!({"run_token": run.run_token, "wait_id": wait, "choice": "approve", "answered_by": "user"}));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    t.restart();

    // Idempotency survives a restart: the same receipt replays.
    let before = run.clone();
    let first = s.next(&before, action_receipt("push", "done"));
    t.restart();
    let again = s.next(&before, action_receipt("push", "done"));
    assert!(again.replay);
    assert_eq!(first.body, again.body);
    run.apply(&first);

    let (kind, _) = run.step(&s, action_receipt("open_pull_request", "done"));
    assert_eq!(kind, "complete");
    t.restart();

    // Every event, from every instance, in one gap-free sequence.
    let ev = s.events(&run.run_token, 0);
    assert_eq!(ev.status, 200, "{}", ev.body);
    let kinds = event_kinds(&ev.body);
    assert_eq!(kinds.first().map(String::as_str), Some("run.started"));
    assert_eq!(kinds.last().map(String::as_str), Some("run.finished"));
    assert!(kinds.iter().any(|k| k == "run.resumed"));
    let seqs: Vec<u64> = ev.body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
}

#[test]
fn replayed_proofs_and_stale_tokens_are_refused_by_another_instance() {
    let t = InProcess::new(Fixture::new(), 4);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-s2", "seat-2");
    assert_eq!(s.register().status, 201);

    // The same DPoP proof sent to two different instances.
    let req = s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2"}),
    );
    let first = to_resp(t.send(req.clone()));
    assert_eq!(first.status, 200, "{}", first.body);
    let second = to_resp(t.send(req));
    assert_eq!(
        second.body["code"], "replay_detected",
        "replay on another instance: {}",
        second.body
    );

    // A token older than the run's high-water mark, with a new receipt,
    // sent after a restart: refused.
    let mut run = Cursor::from_start(&first);
    let old = run.clone();
    run.step(&s, receipt(&["plan"]));
    run.step(&s, receipt(&["patch"]));
    t.restart();
    let stale = s.next(&old, receipt(&["plan", "patch"]));
    assert_eq!(stale.status, 409, "{}", stale.body);
}

#[test]
fn device_revocation_holds_across_restarts() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-s2", "seat-3");
    assert_eq!(s.register().status, 201);
    assert_eq!(
        s.post("/v1/devices/revoke", json!({"device_id": s.device_id}))
            .body["revoked"],
        true
    );
    t.restart();
    assert_eq!(s.start_v2("sample-main").status, 401);
    assert_eq!(s.register().status, 403);
    // The seat's next device still needs its own key-bound token, and the
    // device cap counts only active devices.
    let d2 = s.other_device(k, "dev-2");
    assert_eq!(d2.register().status, 201);
}

#[test]
fn storage_serves_one_seat_only() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let a = Seat::new(&t, k, "tenant-x", "seat-a");
    assert_eq!(a.register().status, 201);
    let st = t.storage("tenant-x/seat-a");
    assert_eq!(
        st.bound_seat().expect("read").as_deref(),
        Some("tenant-x/seat-a")
    );
    // A service built over seat-a's storage refuses seat-b outright.
    let b = Seat::new(&t, k, "tenant-x", "seat-b");
    let svc = tamma_brain_lite::SeatService::new(st, &t.fixture.settings);
    let key = tamma_brain_core::util::b64e(b.device.verifying_key().as_bytes());
    let req = b.request(
        "/v1/devices/register",
        &json!({"device_id": b.device_id, "public_key": key}),
    );
    let r = to_resp(svc.handle(&t.fixture.packs(&req, t.now()), &req, t.now()));
    assert_eq!(r.status, 403, "{}", r.body);
}

#[test]
fn run_starts_have_no_daily_cap_by_default() {
    uncapped(Fixture::with(|_| {}));
}

#[test]
fn daily_run_starts_zero_means_no_cap() {
    // Production sets the variable explicitly.
    uncapped(Fixture::with(|v| {
        v.insert("DAILY_RUN_STARTS".into(), "0".into());
    }));
}

fn uncapped(fixture: Fixture) {
    let t = InProcess::new(fixture, 2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-u", "seat-1");
    assert_eq!(s.register().status, 201);
    // Well past the old free-tier cap of 10, spaced out so the per-minute
    // anomaly guard and the request rate limit are not what is tested.
    for _ in 0..15 {
        assert_eq!(s.start_v2("sample-quick").status, 200);
        t.advance(10 * 60_000);
        s.refresh(k);
    }
}

#[test]
fn daily_run_starts_are_capped_per_seat() {
    let t = InProcess::new(
        Fixture::with(|v| {
            v.insert("DAILY_RUN_STARTS".into(), "2".into());
        }),
        2,
    );
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-q", "seat-1");
    assert_eq!(s.register().status, 201);
    assert_eq!(s.start_v2("sample-quick").status, 200);
    t.restart();
    assert_eq!(s.start_v2("sample-quick").status, 200);
    t.restart();
    let r = to_resp(t.send(s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-quick", "issue": issue(), "protocol_version": "v2"}),
    )));
    assert_eq!(r.status, 429, "{}", r.body);
    assert!(r.body["retry_after_ms"].as_u64().expect("retry") > 5_000);
    // A new UTC day resets the count.
    t.advance(24 * 3_600_000);
    s.refresh(k);
    assert_eq!(s.start_v2("sample-quick").status, 200);
}
