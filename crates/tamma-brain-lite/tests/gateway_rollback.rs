//! After a gateway rollback, runs pinned to a version the gateway is too old
//! to run are left untouched and resume after the upgrade.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON;

const NEW: &str = "reference@2.0.0";
const OLD: &str = "reference@1.1.0";

fn v2() -> Value {
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
    v["version"] = json!("2.0.0");
    v
}

/// 2.0.0 as a gateway too old for it sees it: it needs a newer gateway and
/// uses a field this one does not know.
fn v2_too_new() -> String {
    let mut v = v2();
    v["workflows"][0]["requires"] = json!({"engine": ">=9999", "gateway": ">=9.1.0"});
    v["workflows"][0]["field_from_the_future"] = json!(true);
    v.to_string()
}

#[test]
fn a_pinned_run_waits_through_a_rollback_and_resumes_after_the_upgrade() {
    let old = || (OLD, REFERENCE_PACK_1_1_JSON.to_string());
    let f = Fixture::new();
    f.publish(1, &[(NEW, v2().to_string()), old()]);
    let t = InProcess::new(f, 2);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("issue-to-pr");
    assert_eq!(start.body["pack_version"], NEW, "{}", start.body);
    let mut run = Cursor::from_start(&start);
    let events = s.events(&run.run_token, 0).body["events"].clone();

    // Roll back.
    t.fixture.publish(1, &[(NEW, v2_too_new()), old()]);
    t.restart();
    let refused = |r: &Resp| {
        assert_eq!(r.status, 503, "{}", r.body);
        assert_eq!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY");
        assert_eq!(r.body["needs_gateway"], ">=9.1.0");
        assert_eq!(r.body["message"], "reference@2.0.0 needs gateway ≥ 9.1.0");
    };
    // More often than the anomaly limit allows bad tokens: waiting is not
    // held against the seat.
    for _ in 0..20 {
        refused(&s.next(&run, receipt(&["plan"])));
    }
    refused(&s.post("/v1/workflows/cancel", json!({"run_token": run.run_token})));
    // The run's history is readable and unchanged.
    assert_eq!(s.events(&run.run_token, 0).body["events"], events);
    // New runs start on the newest version this gateway can run.
    let other = s.start_v2("issue-to-pr");
    assert_eq!(other.body["pack_version"], OLD, "{}", other.body);

    // Upgrade again: the same token and receipt go through, on the same version.
    t.fixture.publish(1, &[(NEW, v2().to_string()), old()]);
    t.restart();
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["pack_version"], NEW);
}

#[test]
fn a_gateway_that_can_run_nothing_listed_says_what_it_needs() {
    let f = Fixture::new();
    f.publish(1, &[(NEW, v2_too_new())]);
    let t = InProcess::new(f, 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-rb", "seat-2");
    assert_eq!(s.register().status, 201);
    let r = s.start_v2("issue-to-pr");
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY");
}
