//! After a gateway rollback, runs pinned to a version the gateway is too old
//! to run are left untouched and resume after the upgrade.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON;

const NEW: &str = "reference@2.0.0";
const OLD: &str = "reference@1.1.0";

/// 1.1.0's content as 2.0.0, needing `engine` and `gateway`.
fn v2(engine: &str, gateway: &str) -> Value {
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
    v["version"] = json!("2.0.0");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        w["requires"] = json!({"engine": engine, "gateway": gateway});
    }
    v
}

/// The same signed channel and bundles throughout; only the gateway changes.
/// The clock moves only when a test moves it.
fn deployment(packs: &[(&str, String)]) -> InProcess {
    let f = Fixture::new();
    f.publish(1, packs);
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    t
}

fn set_engine(t: &InProcess, cap: Option<u32>) {
    *t.fixture.engine_cap.lock().expect("lock") = cap;
    t.restart();
}

/// One request, without the client's retry of a short 429.
fn once(t: &InProcess, s: &Seat<'_>, path: &str, body: Value) -> Resp {
    to_resp(t.send(s.request(path, &body)))
}

fn refused(r: &Resp) {
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY");
    assert_eq!(r.body["needs_gateway"], ">=0.2.0");
    assert_eq!(r.body["message"], "reference@2.0.0 needs gateway ≥ 0.2.0");
}

#[test]
fn a_pinned_run_waits_through_a_rollback_and_resumes_after_the_upgrade() {
    let t = deployment(&[
        (NEW, v2(">=3", ">=0.2.0").to_string()),
        (OLD, REFERENCE_PACK_1_1_JSON.to_string()),
    ]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("issue-to-pr");
    assert_eq!(start.body["pack_version"], NEW, "{}", start.body);
    let mut run = Cursor::from_start(&start);
    let events = s.events(&run.run_token, 0).body["events"].clone();
    let before = t.run_states();
    assert!(before.iter().any(|s| !s.is_empty()));

    set_engine(&t, Some(2));
    t.advance(60_000);
    for _ in 0..5 {
        refused(&s.next(&run, receipt(&["plan"])));
        refused(&s.post("/v1/workflows/cancel", json!({"run_token": run.run_token})));
    }
    assert_eq!(
        t.run_states(),
        before,
        "a refused step or cancel writes nothing"
    );
    assert_eq!(s.events(&run.run_token, 0).body["events"], events);
    // New runs start on the newest version this gateway can run.
    let other = s.start_v2("issue-to-pr");
    assert_eq!(other.body["pack_version"], OLD, "{}", other.body);

    // Upgrade again: the same token and receipt go through, on the same version.
    set_engine(&t, None);
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["pack_version"], NEW);
}

#[test]
fn waiting_requests_leave_the_seats_budget_but_are_bounded() {
    let t = deployment(&[(NEW, v2(">=3", ">=0.2.0").to_string())]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-2");
    assert_eq!(s.register().status, 201);
    let run = Cursor::from_start(&s.start_v2("issue-to-pr"));
    set_engine(&t, Some(2));
    let next = || {
        let body = json!({
            "run_token": run.run_token, "step_seq": run.step_seq, "stage_id": run.stage,
            "receipt": receipt(&["plan"])
        });
        once(&t, &s, "/v1/workflows/next-step", body)
    };
    let burst = t.fixture.settings.rate.burst as usize;
    for _ in 0..burst {
        refused(&next());
    }
    // The whole budget is still there for the seat's other requests ...
    for _ in 0..burst {
        let r = once(
            &t,
            &s,
            "/v1/workflows/events",
            json!({"run_token": run.run_token, "after_seq": 0}),
        );
        assert_eq!(r.status, 200, "{}", r.body);
    }
    // ... and past their own budget, waiting requests use the seat's.
    t.advance(60_000);
    for _ in 0..2 * burst {
        refused(&next());
    }
    assert_eq!(next().status, 429);
}

#[test]
fn refused_starts_do_not_count_as_started_runs() {
    let mut t = deployment(&[(NEW, v2(">=3", ">=0.2.0").to_string())]);
    t.tick_ms = 1000;
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-3");
    assert_eq!(s.register().status, 201);
    set_engine(&t, Some(2));
    // More starts in a minute than the anomaly limit allows.
    for _ in 0..45 {
        refused(&s.start_v2("issue-to-pr"));
    }
}

/// A pack using a field this build does not know still says what it needs.
#[test]
fn a_pack_this_build_cannot_read_says_what_it_needs() {
    let mut v = v2(">=9999", ">=9.1.0");
    v["workflows"][0]["field_from_the_future"] = json!(true);
    let t = deployment(&[(NEW, v.to_string())]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-4");
    assert_eq!(s.register().status, 201);
    let r = s.start_v2("issue-to-pr");
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY");
    assert_eq!(r.body["needs_gateway"], ">=9.1.0");
}
