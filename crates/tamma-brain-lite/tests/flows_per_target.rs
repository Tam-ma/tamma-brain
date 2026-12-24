//! Tamma #806 (engine 11): Lite runs no stage that starts a flow per
//! target. A start that declares `for_each_flows` runs as before; `targets`
//! and a `merge_conflict` item on `next-step` and on `evaluate` are refused
//! alike, with the cell's codes, and the run stays where it was.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

fn start_declaring_for_each_flows(t: &InProcess, s: &Seat<'_>) -> Resp {
    let mut req = s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2",
                "capabilities": ["for_each_flows"]}),
    );
    for (k, v) in req.headers.iter_mut() {
        if k == CLIENT_CAPABILITIES_HEADER {
            v.push_str(",for_each_flows");
        }
    }
    to_resp(t.send(req))
}

fn refused_with(r: &Resp, code: &str, what: &str) {
    assert_eq!(r.status, 400, "{what}: {}", r.body);
    assert_eq!(
        r.body["message"],
        format!("bad request: {code}"),
        "{what}: {}",
        r.body
    );
}

/// Tamma #893: only a cell's commit stage may have nothing to do. Lite refuses
/// the outcome at a deliver stage and records nothing.
#[test]
fn nothing_to_do_is_refused_and_the_step_stays_open() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-ntd", "seat-ntd");
    assert_eq!(s.register().status, 201);
    let mut run = at_push(&s, &t.fixture.keys);
    let r = s.next(&run, action_receipt("push", "nothing_to_do"));
    refused_with(
        &r,
        "action_outcome nothing_to_do is only valid at a commit stage",
        "push",
    );
    let (kind, r) = run.step(&s, action_receipt("push", "done"));
    assert!(
        ["execute", "complete"].contains(&kind.as_str()),
        "{}",
        r.body
    );
}

#[test]
fn targets_and_merge_conflicts_are_refused_on_next_step_and_evaluate_alike() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-ft", "seat-ft");
    assert_eq!(s.register().status, 201);
    let start = start_declaring_for_each_flows(&t, &s);
    assert_eq!(start.status, 200, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let with = |key: &str, value: Value| {
        let mut r = receipt(&["plan"]);
        r[key] = value;
        r
    };
    let mut merge_conflict = with(
        "items",
        json!([{"id": "target-0", "status": "failed", "reason_code": "merge_conflict"}]),
    );
    merge_conflict["status"] = json!("failed");
    for (what, receipt, code) in [
        ("targets", with("targets", json!(3)), "unexpected_targets"),
        (
            "no targets",
            with("targets", json!(0)),
            "unexpected_targets",
        ),
        (
            "targets below zero",
            with("targets", json!(-1)),
            "invalid_targets",
        ),
        (
            "targets above the cell's count",
            with("targets", json!(1_000_001)),
            "invalid_targets",
        ),
        ("merge_conflict", merge_conflict, "invalid_items"),
    ] {
        refused_with(&s.next(&cur, receipt.clone()), code, what);
        for kind in ["ambiguity", "plan_critique", "gate"] {
            let r = s.post(
                "/v1/workflows/evaluate",
                json!({"run_token": cur.run_token, "kind": kind, "autonomy": "guided",
                       "receipt": receipt}),
            );
            refused_with(&r, code, &format!("evaluate {kind} {what}"));
        }
    }
    // Nothing moved: the same step takes a plain receipt.
    let (kind, r) = cur.step(&s, receipt(&["plan"]));
    assert!(
        ["execute", "await_human", "complete"].contains(&kind.as_str()),
        "{}",
        r.body
    );
}
