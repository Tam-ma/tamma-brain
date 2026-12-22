//! Tamma #805 (engine 10): Lite runs no review with `seats`. A start that
//! declares `seats` runs as before; `votes` on `next-step` and on
//! `evaluate` are refused alike, with the cell's codes, and the run stays
//! where it was.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

fn start_declaring_seats(t: &InProcess, s: &Seat<'_>) -> Resp {
    let mut req = s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2",
                "capabilities": ["seats"]}),
    );
    for (k, v) in req.headers.iter_mut() {
        if k == CLIENT_CAPABILITIES_HEADER {
            v.push_str(",seats");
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

#[test]
fn votes_are_refused_on_next_step_and_evaluate_alike() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-st", "seat-st");
    assert_eq!(s.register().status, 201);
    let start = start_declaring_seats(&t, &s);
    let mut cur = Cursor::from_start(&start);
    let with_votes = |approved: i64, result: Option<&str>| {
        let mut r = receipt(&["plan"]);
        r["votes"] = json!({"approved": approved, "rejected": 0, "undecided": 0});
        if let Some(result) = result {
            r["result"] = Value::from(result);
        }
        r
    };
    for (what, receipt, code) in [
        ("votes", with_votes(2, Some("approved")), "unexpected_votes"),
        ("votes below zero", with_votes(-1, None), "invalid_votes"),
        (
            "more votes than seats",
            with_votes(7, None),
            "invalid_votes",
        ),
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
