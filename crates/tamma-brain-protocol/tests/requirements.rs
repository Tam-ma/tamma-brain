//! Tamma #626 shapes: `run_context`, wait questions, the `complete` body,
//! `cancelled` and requirements receipts.

use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::InternalCellDecision,
    triage::{check_receipt_fields, DESKTOP_REQUIREMENTS_WORKFLOW_ID},
    v1::{HaltCode, RunContext, StepReceipt, WaitQuestion},
};

fn ctx(v: Value) -> Result<RunContext, serde_json::Error> {
    serde_json::from_value(v)
}

#[test]
fn run_context_is_closed_and_bounded() {
    for origin in ["chat", "issue", "connector"] {
        let c = ctx(json!({"device_id": "d", "thread_id": "t", "origin": origin})).expect(origin);
        assert!(c.is_bounded());
    }
    let full = json!({"device_id": "d", "thread_id": "t", "project_id": "p",
        "request_id": "r", "origin": "chat"});
    assert_eq!(
        serde_json::to_value(ctx(full.clone()).expect("full")).expect("ser"),
        full
    );
    for bad in [
        json!({"device_id": "d", "thread_id": "t", "origin": "email"}),
        json!({"device_id": "d", "origin": "chat"}),
        json!({"device_id": "d", "thread_id": "t", "origin": "chat", "path": "/x"}),
    ] {
        assert!(ctx(bad.clone()).is_err(), "{bad}");
    }
    let long = ctx(json!({"device_id": "d", "thread_id": "x".repeat(257), "origin": "chat"}))
        .expect("parses");
    assert!(!long.is_bounded());
}

#[test]
fn schemas_allow_a_bodyless_complete() {
    fn complete_variants(v: &Value, out: &mut Vec<Value>) {
        match v {
            Value::Object(m) => {
                if m.get("properties")
                    .and_then(|p| p.get("kind"))
                    .and_then(|k| k.get("enum"))
                    == Some(&json!(["complete"]))
                {
                    out.push(v.clone());
                }
                m.values().for_each(|x| complete_variants(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| complete_variants(x, out)),
            _ => {}
        }
    }
    for (name, schema) in tamma_brain_protocol::schema::v1_schemas() {
        if !name.starts_with("internal_cell_directive") && name != "internal_active_runs_response" {
            continue;
        }
        let mut found = Vec::new();
        complete_variants(&serde_json::to_value(&schema).expect("schema"), &mut found);
        assert!(!found.is_empty(), "{name}");
        for f in found {
            assert_eq!(f["required"], json!(["kind"]), "{name}");
        }
    }
}

#[test]
fn complete_body_is_optional() {
    for v in [
        json!({"kind": "complete"}),
        json!({"kind": "complete", "body": null}),
    ] {
        assert_eq!(
            serde_json::from_value::<InternalCellDecision>(v).expect("no body"),
            InternalCellDecision::Complete(None)
        );
    }
    let d: InternalCellDecision = serde_json::from_value(json!({"kind": "complete",
        "body": {"stage_id": "requirements.write", "assumed": true,
                 "next_workflow_id": "desktop-issue-cycle"}}))
    .expect("body");
    let InternalCellDecision::Complete(Some(b)) = d else {
        panic!("complete body");
    };
    assert!(b.assumed && b.document.is_none());
    assert_eq!(
        serde_json::from_value::<HaltCode>(json!("cancelled")).expect("code"),
        HaltCode::Cancelled
    );
}

#[test]
fn requirements_receipts_only_on_their_workflow() {
    let r: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "requirements": {"verdict": "clarify", "new_questions": true,
            "questions": [{"id": "q1", "text": "Which?", "options": ["a", "b"]}]}}))
    .expect("receipt");
    check_receipt_fields(DESKTOP_REQUIREMENTS_WORKFLOW_ID, "requirements.check", &r)
        .expect("allowed");
    assert!(check_receipt_fields("desktop-issue-cycle", "plan", &r).is_err());
    assert!(serde_json::from_value::<StepReceipt>(
        json!({"status": "succeeded", "requirements": {"verdict": "maybe"}})
    )
    .is_err());
    let many: Vec<Value> = (0..9).map(|i| json!({"text": format!("q{i}")})).collect();
    let r: StepReceipt =
        serde_json::from_value(json!({"status": "succeeded", "requirements": {"questions": many}}))
            .expect("parses");
    assert!(check_receipt_fields(DESKTOP_REQUIREMENTS_WORKFLOW_ID, "x", &r).is_err());
    let blank: WaitQuestion = serde_json::from_value(json!({"text": " "})).expect("q");
    assert!(!blank.is_bounded());
}

/// Tamma engine 25: `settled_by` goes to the cell as sent. An unknown value
/// is as if it was not there: no error, and never taken as settled.
#[test]
fn settled_by_is_one_of_two_values_or_missing() {
    let receipt = |settled_by: Value| -> StepReceipt {
        serde_json::from_value(json!({"status": "succeeded",
            "requirements": {"settled_by": settled_by}}))
        .expect("parses")
    };
    for value in ["answers", "left_to_tamma"] {
        let r = receipt(json!(value));
        check_receipt_fields(DESKTOP_REQUIREMENTS_WORKFLOW_ID, "ask", &r).expect("allowed");
        let sent = serde_json::to_value(&r).expect("ser");
        assert_eq!(sent["requirements"], json!({"settled_by": value}));
        assert!(check_receipt_fields("desktop-issue-cycle", "plan", &r).is_err());
    }
    for value in [
        json!("Answers"),
        json!("answered"),
        json!(" answers"),
        json!(""),
        json!(null),
        json!(true),
        json!(1),
        json!(["answers"]),
        json!({"answers": null}),
        json!({"by": "answers"}),
    ] {
        let sent = serde_json::to_value(receipt(value.clone())).expect("ser");
        assert_eq!(sent["requirements"], json!({}), "{value}");
    }
}

#[test]
fn debug_receipts_and_cause_unknown() {
    use tamma_brain_protocol::triage::DESKTOP_DEBUG_WORKFLOW_ID;
    let r: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "lint_passed": true, "debug": {"verdict": "ready", "hypotheses": [{"id": "h1", "rank": 1}]}}))
    .expect("debug receipt");
    check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID, "hypothesize", &r).expect("allowed");
    assert!(check_receipt_fields("desktop-issue-cycle", "plan", &r).is_err());
    let back = serde_json::to_value(&r).expect("ser");
    assert_eq!(back["debug"]["hypotheses"][0]["id"], "h1");
    assert_eq!(back["lint_passed"], true);
    assert!(serde_json::from_value::<StepReceipt>(
        json!({"status": "succeeded", "debug": ["not", "an", "object"]})
    )
    .is_err());
    // The cell's largest intake: 5 questions of 500 three-byte characters,
    // each with 4 options of 151 of them.
    let q = json!({"text": "界".repeat(500), "options": vec!["界".repeat(151); 4]});
    let intake: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "debug": {"verdict": "clarify", "environment": "prod", "questions": vec![q; 5]}}))
    .expect("parses");
    check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID, "intake", &intake).expect("fits");
    let big: StepReceipt = serde_json::from_value(
        json!({"status": "succeeded", "debug": {"pad": "x".repeat(33_000)}}),
    )
    .expect("parses");
    assert!(check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID, "gather", &big).is_err());
    // instrumentation_added only where the workflow adds instrumentation.
    let stray: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "debug": {"evidence": "enough", "instrumentation_added": true}}))
    .expect("parses");
    assert!(check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID, "gather", &stray).is_err());
    for stage in ["instrument", "experiment"] {
        check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID, stage, &stray).expect(stage);
    }

    let req: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "requirements": {"verdict": "proceed", "cause_unknown": true}}))
    .expect("requirements");
    assert_eq!(req.requirements.and_then(|r| r.cause_unknown), Some(true));
    let tri: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "triage": {"kind": "backend-bug", "cause_unknown": true}}))
    .expect("triage");
    assert_eq!(tri.triage.and_then(|t| t.cause_unknown), Some(true));
}

#[test]
fn coding_receipts() {
    use tamma_brain_protocol::triage::{needs_run_context, DESKTOP_CODING_WORKFLOW_ID};
    assert!(needs_run_context(DESKTOP_CODING_WORKFLOW_ID));
    // The cell's largest coding receipt: 16 checks of 1000 three-byte chars.
    let check = json!({"id": "tests_fail_first", "status": "done", "evidence": "界".repeat(1000)});
    let r: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "coding": {"checks": vec![check; 16], "tests_written": 2, "tests_failed": 2,
            "fail_reason": "assertion", "red_tests_sha256": "a".repeat(64),
            "red_change_reason": "界".repeat(500)}}))
    .expect("coding receipt");
    check_receipt_fields(DESKTOP_CODING_WORKFLOW_ID, "red", &r).expect("fits");
    // Terminal output escapes to 6 bytes per character.
    let esc =
        json!({"id": "tests_fail_first", "status": "done", "evidence": "\u{1b}".repeat(1000)});
    let r2: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "coding": {"checks": vec![esc; 16]}}))
    .expect("escaped receipt");
    check_receipt_fields(DESKTOP_CODING_WORKFLOW_ID, "red", &r2).expect("escaped fits");
    assert!(check_receipt_fields(DESKTOP_DEBUG_WORKFLOW_ID_FOR_TEST, "red", &r).is_err());
    let big: StepReceipt = serde_json::from_value(
        json!({"status": "succeeded", "coding": {"pad": "x".repeat(140_000)}}),
    )
    .expect("parses");
    assert!(check_receipt_fields(DESKTOP_CODING_WORKFLOW_ID, "red", &big).is_err());
    // An older cell's bodyless or coding-less complete still parses.
    let d: InternalCellDecision = serde_json::from_value(json!({"kind": "complete",
        "body": {"stage_id": "complete", "coding": {"tests_written": 1}}}))
    .expect("coding body");
    let InternalCellDecision::Complete(Some(b)) = d else {
        panic!("complete body");
    };
    assert_eq!(
        b.coding.and_then(|c| c.get("tests_written").cloned()),
        Some(json!(1))
    );
}

const DESKTOP_DEBUG_WORKFLOW_ID_FOR_TEST: &str = "desktop-debug";

#[test]
fn wait_metadata_fields_are_optional_and_round_trip() {
    use tamma_brain_protocol::v1::{internal::InternalAwaitHuman, ActiveWait, AwaitHumanDirective};

    // Old payloads without action_key / assumed / assumption_reason still deserialize.
    let old_internal: InternalAwaitHuman = serde_json::from_value(json!({
        "wait_id": "w1",
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve?",
        "options": []
    }))
    .expect("old internal");
    assert_eq!(old_internal.action_key, None);
    assert_eq!(old_internal.assumed, None);
    assert_eq!(old_internal.assumption_reason, None);

    let old_active: ActiveWait = serde_json::from_value(json!({
        "wait_id": "w1",
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve?"
    }))
    .expect("old active");
    assert_eq!(old_active.action_key, None);
    assert_eq!(old_active.assumed, None);
    assert_eq!(old_active.assumption_reason, None);

    // New payloads carrying all three fields round-trip cleanly.
    let directive: AwaitHumanDirective = serde_json::from_value(json!({
        "wait_id": "w2",
        "step_seq": 3,
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve?",
        "options": [],
        "action_key": "doc.accept.acceptance_criteria",
        "assumed": true,
        "assumption_reason": "round_cap",
        "expires_at_ms": 0
    }))
    .expect("new directive");
    assert_eq!(
        directive.action_key.as_deref(),
        Some("doc.accept.acceptance_criteria")
    );
    assert_eq!(directive.assumed, Some(true));
    assert_eq!(directive.assumption_reason.as_deref(), Some("round_cap"));

    let active: ActiveWait = serde_json::from_value(json!({
        "wait_id": "w2",
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve?",
        "action_key": "doc.accept.acceptance_criteria",
        "assumed": true,
        "assumption_reason": "round_cap"
    }))
    .expect("new active");
    let wire = serde_json::to_value(&active).expect("serialize");
    assert_eq!(wire["action_key"], "doc.accept.acceptance_criteria");
    assert_eq!(wire["assumed"], true);
    assert_eq!(wire["assumption_reason"], "round_cap");
}
