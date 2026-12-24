//! Tamma #888: a cell lists a run whose stored step or wait it cannot read,
//! marked, with `decision` left out. The JSON is what that cell's
//! `ActiveRunDto` writes; the shared contract fixture has no such run yet.
//! Made-up values only.

use serde_json::{json, Value};
use tamma_brain_protocol::{internal::InternalActiveRun, ActiveRun, UnreadableReason};

fn entry(waiting_for: &str) -> Value {
    json!({
        "run_id": "run-1", "elsa_instance_id": "inst-1", "workflow_id": "sample-flow",
        "workflow_version": "1.0.0", "stage_id": "first", "stage_label": "First",
        "waiting_for": waiting_for, "round": 0, "bookmark_token": "bm-1",
        "started_at_ms": 1, "updated_at_ms": 2,
    })
}

fn unreadable(waiting_for: &str, reason: Value) -> Value {
    let mut v = entry(waiting_for);
    v["decision_unreadable"] = json!(true);
    v["decision_unreadable_reason"] = reason;
    v
}

#[test]
fn a_run_the_cell_cannot_read_round_trips_unchanged() {
    for (reason, want) in [
        ("not_decodable", UnreadableReason::NotDecodable),
        ("not_readable", UnreadableReason::NotReadable),
    ] {
        for waiting_for in ["step", "human"] {
            let v = unreadable(waiting_for, json!(reason));
            let run: InternalActiveRun = serde_json::from_value(v.clone()).expect("parses");
            assert_eq!(run.decision_unreadable, Some(true));
            assert_eq!(run.decision_unreadable_reason, Some(want));
            assert_eq!(serde_json::to_value(&run).expect("json"), v);
        }
    }
}

/// A reason of a later cell, in any shape, never loses the run or its mark.
#[test]
fn an_unknown_reason_is_left_out_and_the_mark_stays() {
    for reason in [
        json!("made_up"),
        json!(7),
        json!({"code": "x"}),
        json!(null),
    ] {
        let v = unreadable("step", reason.clone());
        let run: InternalActiveRun =
            serde_json::from_value(v).unwrap_or_else(|e| panic!("{reason}: {e}"));
        assert_eq!(run.decision_unreadable, Some(true), "{reason}");
        assert_eq!(run.decision_unreadable_reason, None, "{reason}");
    }
}

/// A mark in another shape is read as left out: the run stays listed.
#[test]
fn a_mark_of_another_shape_never_loses_the_run() {
    for mark in [json!("true"), json!(1), json!({}), json!([]), json!(null)] {
        let mut v = unreadable("step", json!("not_decodable"));
        v["decision_unreadable"] = mark.clone();
        let run: InternalActiveRun =
            serde_json::from_value(v).unwrap_or_else(|e| panic!("{mark}: {e}"));
        assert_eq!(run.decision_unreadable, None, "{mark}");
    }
}

#[test]
fn a_readable_run_has_neither_field() {
    let v = entry("step");
    let run: InternalActiveRun = serde_json::from_value(v.clone()).expect("parses");
    assert_eq!(serde_json::to_value(&run).expect("json"), v);
    let public = json!({
        "run_id": "run-1", "workflow_id": "sample-flow", "workflow_version": "1.0.0",
        "stage_id": "first", "stage_label": "First", "waiting_for": "step", "round": 0,
        "started_at_ms": 1, "updated_at_ms": 2,
    });
    let run: ActiveRun = serde_json::from_value(public.clone()).expect("parses");
    assert_eq!(serde_json::to_value(&run).expect("json"), public);
}
