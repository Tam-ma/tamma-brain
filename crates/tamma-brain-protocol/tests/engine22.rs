//! Tamma engine 22 (#877, #878, #880, #887 at b1bd00b5): a disputed refusal
//! of `desktop-coding` and the flows it can start. The examples are the
//! shared contract file's (every value made up; `the_examples_are_the_
//! contracts`). Each must read and write back exactly, each needs its
//! capability, and each field's shape is bounded.

use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::{InternalAwaitHuman, InternalCellNextStepRequest, InternalCellRespondRequest},
    known_capabilities, refusal_flow_inputs_ok, refusal_flow_lacks, step_capabilities, step_lacks,
    ExactCall, MeasuredFailure, StartRunRequest, StepExtras, StepLack, StepReceipt, StepRefusal,
    CAPABILITY_REFUSAL_DISPUTE, CAPABILITY_REFUSAL_FLOWS, ENGINE_22_CELL_ERRORS,
    KNOWN_CAPABILITIES, REFUSAL_FLOWS, SEALED_STEP_CAPABILITIES, STAGE_REFUSAL_FLOW,
    WAIT_REFUSAL_DISPUTED,
};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn verify_call() -> Value {
    json!({"type": "verify_refusal", "refusal_id": "rf-0123456789abcdef",
           "dispute_id": "dp-0123456789abcdef", "evidence_sha256": E})
}

fn step_refusals() -> Vec<Value> {
    vec![
        json!({"refusal_id": "rf-0123456789abcdef", "code": "red_tests_edited", "stage": "green",
               "step_seq": 4, "subject_sha256": B, "measured_seq": 10, "dispute_allowed": true}),
        json!({"refusal_id": "rf-0123456789abcdef", "code": "evidence_missing", "stage": "green",
               "step_seq": 4, "subject_sha256": B, "dispute_allowed": false}),
        json!({"refusal_id": "rf-0123456789abcdef", "code": "red_tests_edited", "stage": "green",
               "step_seq": 4, "subject_sha256": B, "measured_seq": 10, "dispute_allowed": false,
               "dispute_id": "dp-0123456789abcdef"}),
    ]
}

fn receipts() -> Vec<Value> {
    vec![
        json!({"status": "needs_revision", "documents": [], "tests_passed": true,
               "coding": {"red_tests_sha256": A, "tests_total": 9, "change_sha256": C, "measured_seq": 10},
               "refusal": {"code": "existing_tests_edited", "subject_sha256": B, "measured_seq": 10}}),
        json!({"status": "needs_revision", "documents": [], "coding": {"change_sha256": C},
               "dispute": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                           "claim_code": "not_edited", "evidence_sha256": E, "evidence_count": 2},
               "verification": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                                "verdict": "lifted",
                                "facts": [{"code": "blob_equal", "expected_sha256": A, "observed_sha256": A, "count": 1}],
                                "measured_seq": 11, "evidence_sha256": E,
                                "allowed_outcomes": ["refusal_wrong", "refusal_agreed", "unsettled"]}}),
        json!({"status": "needs_revision", "documents": [],
               "dispute": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                           "claim_code": "tests_wrong", "evidence_sha256": E, "evidence_count": 2,
                           "reason_sha256": C}}),
        json!({"status": "succeeded", "documents": [],
               "verification": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                                "verdict": "upheld",
                                "facts": [{"code": "blob_differs"},
                                          {"code": "check_denied", "tool_state": "denied"},
                                          {"code": "command_not_found", "tool_state": "absent", "tool_sha256": E},
                                          {"code": "doc_hash_match", "kind": "requirement",
                                           "expected_sha256": C, "observed_sha256": C}],
                                "measured_seq": 11, "evidence_sha256": E,
                                "allowed_outcomes": ["refusal_agreed", "real_bug", "unsettled"],
                                "measured": {"tests_total": 9, "tests_failed": 2, "failed_checks": [],
                                             "red_tests_sha256": A, "change_sha256": C}}}),
    ]
}

fn measured_failure() -> Value {
    json!({"measured_seq": 11, "stage": "green", "tests_total": 9, "tests_failed": 2,
           "failed_checks": [], "red_tests_sha256": A, "change_sha256": C})
}

fn waits() -> Vec<Value> {
    vec![
        json!({"wait_id": "wait-green-1", "stage_id": "green", "kind": "escalation",
               "reason_code": "refusal_disputed", "question": "Sample question?",
               "options": [{"id": "refusal_agreed", "label": "The refusal is right: fix it", "orchestrator": true},
                           {"id": "real_bug", "label": "It is a bug: debug it", "orchestrator": true},
                           {"id": "unsettled", "label": "None of these: go on with my answer"},
                           {"id": "abort", "label": "Stop this work"}]}),
        json!({"wait_id": "wait-green-2", "stage_id": "green", "kind": "escalation",
               "reason_code": "needs_debug", "question": "Sample question?",
               "options": [{"id": "retry", "label": "Retry with the root cause"},
                           {"id": "abort", "label": "Stop the run"}],
               "measured_failure": measured_failure()}),
    ]
}

fn round_trip<T: serde::de::DeserializeOwned + serde::Serialize>(v: &Value) -> T {
    let t: T = serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{e}: {v}"));
    assert_eq!(&serde_json::to_value(&t).expect("write"), v);
    t
}

#[test]
fn the_capabilities_are_known_negotiable_and_never_sealed() {
    assert_eq!(CAPABILITY_REFUSAL_DISPUTE, "refusal_dispute");
    assert_eq!(CAPABILITY_REFUSAL_FLOWS, "refusal_flows");
    for c in [CAPABILITY_REFUSAL_DISPUTE, CAPABILITY_REFUSAL_FLOWS] {
        assert!(KNOWN_CAPABILITIES.contains(&c));
        assert!(!SEALED_STEP_CAPABILITIES.contains(&c));
    }
    let mut req: StartRunRequest = serde_json::from_value(
        json!({"workflow_id": "w", "issue": {"title": "t", "summary": "s"}}),
    )
    .expect("start");
    tamma_brain_protocol::merge_header_capabilities_all(
        &mut req,
        ["refusal_flows", "refusal_dispute"],
    )
    .expect("header");
    assert_eq!(
        known_capabilities(req.capabilities.as_deref()),
        Some(vec![
            "refusal_dispute".to_string(),
            "refusal_flows".to_string()
        ])
    );
}

/// The copies in this file are the pinned contract file's own examples.
#[test]
fn the_examples_are_the_contracts() {
    let f: Value = serde_json::from_str(include_str!(
        "../../../schemas/contract/brain-protocol-contract.v1.json"
    ))
    .expect("fixture");
    let has = |key: &str, v: &Value| f[key].as_array().is_some_and(|a| a.contains(v));
    assert!(has("exact_calls", &verify_call()));
    for r in receipts() {
        assert!(has("receipts", &r), "{r}");
    }
    let text = f.to_string();
    for v in step_refusals()
        .into_iter()
        .chain(waits())
        .chain([measured_failure()])
    {
        assert!(text.contains(&v.to_string()), "{v}");
    }
}

/// Only the closed codes the cell starts a refusal's flow with; a text, an
/// unknown code or input, or a missing one is not taken.
#[test]
fn a_refusal_flows_inputs_are_codes_only() {
    let ok = |flow: &str, v: Value| {
        let inputs = serde_json::from_value(v).expect("inputs");
        refusal_flow_inputs_ok(flow, Some(&inputs))
    };
    let run = "00000000-0000-0000-0000-000000000001";
    for code in ["requirement_unclear", "requirement_conflict"] {
        assert!(ok(
            "requirement-question",
            json!({"question_code": code, "from_run_id": run})
        ));
    }
    for stage in ["red", "green", "refactor", "verify"] {
        for code in ["exit_127", "unavailable_check"] {
            assert!(ok(
                "tool-availability",
                json!({"needed_for": stage, "missing_code": code, "from_run_id": run})
            ));
        }
    }
    // The cell leaves the run id out when it has none.
    assert!(ok(
        "requirement-question",
        json!({"question_code": "requirement_unclear"})
    ));
    for (flow, bad) in [
        ("requirement-question", json!({})),
        ("requirement-question", json!({"from_run_id": run})),
        (
            "requirement-question",
            json!({"question_code": "What does the sample mean?"}),
        ),
        (
            "requirement-question",
            json!({"question_code": "requirement_unclear", "question": "What?"}),
        ),
        (
            "requirement-question",
            json!({"question_code": "requirement_unclear", "from_run_id": "a run id"}),
        ),
        (
            "requirement-question",
            json!({"question_code": "requirement_unclear", "missing_code": "exit_127"}),
        ),
        ("tool-availability", json!({"needed_for": "green"})),
        (
            "tool-availability",
            json!({"needed_for": "the sample tool", "missing_code": "exit_127"}),
        ),
        (
            "tool-availability",
            json!({"needed_for": "green", "missing_code": "sample-tool: not found"}),
        ),
        (
            "sample-flow",
            json!({"question_code": "requirement_unclear"}),
        ),
    ] {
        assert!(!ok(flow, bad.clone()), "{flow}: {bad}");
    }
    for flow in REFUSAL_FLOWS {
        assert!(!refusal_flow_inputs_ok(flow, None));
    }
}

/// The spawn at `refusal_flow` needs both capabilities, on `desktop-coding`
/// alone.
#[test]
fn a_refusal_flow_needs_its_capabilities() {
    let caps = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let lacks =
        |flow: &str, stage: &str, c: &[&str]| refusal_flow_lacks(flow, stage, Some(&caps(c)));
    assert_eq!(STAGE_REFUSAL_FLOW, "refusal_flow");
    let both = ["refusal_dispute", "refusal_flows"];
    assert_eq!(lacks("desktop-coding", "refusal_flow", &both), None);
    assert_eq!(
        lacks("desktop-coding", "refusal_flow", &["refusal_dispute"]),
        Some("refusal_flows")
    );
    assert_eq!(
        lacks("desktop-coding", "refusal_flow", &["refusal_flows"]),
        Some("refusal_dispute")
    );
    assert_eq!(
        refusal_flow_lacks("desktop-coding", "refusal_flow", None),
        Some("refusal_dispute")
    );
    assert_eq!(lacks("desktop-coding", "implement", &[]), None);
    assert_eq!(lacks("sample-flow", "refusal_flow", &[]), None);
}

#[test]
fn steps_with_a_refusal_or_its_check_need_the_capability() {
    let with = Some(&["refusal_dispute".to_string()][..]);
    for r in step_refusals() {
        let refusal: StepRefusal = round_trip(&r);
        assert!(refusal.is_valid(), "{r}");
        let extras = StepExtras {
            refusal: Some(Box::new(refusal)),
            ..StepExtras::default()
        };
        assert_eq!(
            step_capabilities(&extras, &[]),
            [CAPABILITY_REFUSAL_DISPUTE]
        );
        assert_eq!(
            step_lacks(&extras, &[], Some(&[])),
            Some(StepLack::Capability(CAPABILITY_REFUSAL_DISPUTE))
        );
        assert_eq!(step_lacks(&extras, &[], with), None);
    }
    let call: ExactCall = round_trip(&verify_call());
    assert!(ExactCall::TYPES.contains(&"verify_refusal"));
    let plain = StepExtras::default();
    assert_eq!(
        step_lacks(&plain, std::slice::from_ref(&call), None),
        Some(StepLack::Capability(CAPABILITY_REFUSAL_DISPUTE))
    );
    assert_eq!(step_lacks(&plain, &[call], with), None);
    // A step with neither needs nothing.
    assert_eq!(step_lacks(&plain, &[], Some(&[])), None);
}

#[test]
fn the_engine_22_receipts_round_trip_and_are_in_bounds() {
    for r in receipts() {
        let receipt: StepReceipt = round_trip(&r);
        let refusals = receipt.refusals();
        assert!(refusals.any(), "{r}");
        assert!(refusals.is_valid(), "{r}");
    }
    let plain: StepReceipt = serde_json::from_value(
        json!({"status": "succeeded", "documents": [], "coding": {"tests_total": 9}}),
    )
    .expect("plain");
    assert!(!plain.refusals().any());
    // coding.measured_seq is an ordinary count of any coding receipt.
    let seq: StepReceipt = serde_json::from_value(
        json!({"status": "succeeded", "documents": [], "coding": {"measured_seq": 3}}),
    )
    .expect("seq");
    assert!(!seq.refusals().any());
    assert!(seq.refusals().is_valid());
}

/// Each change makes the receipt's engine 22 fields out of bounds.
#[test]
fn engine_22_receipt_fields_out_of_bounds_are_refused() {
    let base = receipts();
    let bad: Vec<(usize, &str, Value)> = vec![
        (0, "/refusal/code", json!("Not A Code")),
        (0, "/refusal/subject_sha256", json!("abc")),
        (0, "/coding/measured_seq", json!(-1)),
        (0, "/coding/measured_seq", json!(4_294_967_296u64)),
        (0, "/coding/measured_seq", json!("10")),
        (1, "/dispute/refusal_id", json!("rf-XYZ")),
        (1, "/dispute/dispute_id", json!("rf-0123456789abcdef")),
        (1, "/dispute/evidence_count", json!(0)),
        (1, "/dispute/evidence_count", json!(17)),
        (
            1,
            "/verification/allowed_outcomes",
            json!(["a", "b", "c", "d", "e", "f", "g", "h", "i"]),
        ),
        (1, "/verification/facts/0/count", json!(10_001)),
        (2, "/dispute/reason_sha256", json!("not-a-hash")),
        (3, "/verification/measured/failed_checks", json!(["lint"])),
        (3, "/verification/measured/tests_failed", json!(-2)),
    ];
    for (i, path, value) in bad {
        let mut r = base[i].clone();
        *r.pointer_mut(path).unwrap_or_else(|| panic!("{path}")) = value.clone();
        let ok = serde_json::from_value::<StepReceipt>(r.clone())
            .map(|s| s.refusals().is_valid())
            .unwrap_or(false);
        assert!(!ok, "{path} = {value}");
    }
    // An unknown key in any of them does not read.
    for (i, path) in [
        (0, "/refusal"),
        (1, "/dispute"),
        (1, "/verification"),
        (1, "/verification/facts/0"),
    ] {
        let mut r = base[i].clone();
        r.pointer_mut(path).expect("object")["note"] = json!("made-up");
        assert!(serde_json::from_value::<StepReceipt>(r).is_err(), "{path}");
    }
}

#[test]
fn the_engine_22_waits_need_the_capability() {
    for w in waits() {
        let wait: InternalAwaitHuman = round_trip(&w);
        let mut public = serde_json::to_value(&wait).expect("write");
        public["step_seq"] = json!(4);
        public["expires_at_ms"] = json!(0);
        let directive: tamma_brain_protocol::AwaitHumanDirective =
            serde_json::from_value(public).expect("directive");
        assert_eq!(
            directive.lacks("desktop-coding", None),
            Some(CAPABILITY_REFUSAL_DISPUTE),
            "{w}"
        );
        assert_eq!(
            directive.lacks("desktop-coding", Some(&["marked_answers".to_string()])),
            Some(CAPABILITY_REFUSAL_DISPUTE)
        );
        assert_eq!(
            directive.lacks("desktop-coding", Some(&["refusal_dispute".to_string()])),
            None
        );
    }
    let other: tamma_brain_protocol::AwaitHumanDirective = serde_json::from_value(json!({
        "wait_id": "wait-1", "step_seq": 1, "stage_id": "green", "kind": "escalation",
        "reason_code": "needs_debug", "question": "Sample question?", "options": [], "expires_at_ms": 0}))
    .expect("wait");
    assert_eq!(other.lacks("desktop-coding", None), None);
    assert_eq!(WAIT_REFUSAL_DISPUTED, "refusal_disputed");
    // A reason code of that name in another flow is that flow's own.
    let mut own = serde_json::to_value(&other).expect("write");
    own["reason_code"] = json!("refusal_disputed");
    let own: tamma_brain_protocol::AwaitHumanDirective = serde_json::from_value(own).expect("wait");
    assert_eq!(own.lacks("sample-flow", None), None);
    assert_eq!(
        own.lacks("desktop-coding", None),
        Some(CAPABILITY_REFUSAL_DISPUTE)
    );
}

#[test]
fn a_measured_failure_round_trips_and_is_bounded() {
    let f: MeasuredFailure = round_trip(&measured_failure());
    assert!(f.is_valid());
    for (path, value) in [
        ("/stage", json!("Green")),
        ("/red_tests_sha256", json!("short")),
        ("/tests_total", json!(10_001)),
        ("/failed_checks", json!(["lint"])),
        ("/change_sha256", json!("nope")),
    ] {
        let mut v = measured_failure();
        *v.pointer_mut(path).expect(path) = value;
        assert!(
            !serde_json::from_value::<MeasuredFailure>(v).is_ok_and(|f| f.is_valid()),
            "{path}"
        );
    }
    // On a start of desktop-debug.
    let start: StartRunRequest = round_trip(&json!({
        "workflow_id": "desktop-debug",
        "issue": {"title": "Sample issue", "summary": "A made-up issue.", "labels": ["sample"]},
        "protocol_version": "v2", "capabilities": ["refusal_dispute"],
        "measured_failure": measured_failure()}));
    assert!(start.measured_failure.is_some());
}

/// A next-step and a respond can carry the client's capabilities to the
/// cell, an empty list too, or leave them out.
#[test]
fn next_step_and_respond_may_carry_capabilities() {
    let caller = json!({"tenant_id": "t", "seat_id": "s", "seat_tier": "pro", "pool": "desktop"});
    let next = json!({"run_id": "r", "caller": caller, "elsa_instance_id": "i", "bookmark_token": "b",
                      "step_seq": 1, "stage_id": "green", "receipt": {"status": "succeeded", "documents": []},
                      "capabilities": ["optional_max_turns"]});
    let n: InternalCellNextStepRequest = round_trip(&next);
    assert_eq!(n.capabilities, Some(vec!["optional_max_turns".to_string()]));
    let mut bare = next.clone();
    bare.as_object_mut().expect("object").remove("capabilities");
    let n: InternalCellNextStepRequest = round_trip(&bare);
    assert_eq!(n.capabilities, None);
    let respond = json!({"run_id": "r", "caller": caller, "elsa_instance_id": "i", "bookmark_token": "b",
                         "wait_id": "wait-green-1", "choice": "unsettled", "answered_by": "user",
                         "capabilities": ["refusal_dispute"]});
    let r: InternalCellRespondRequest = round_trip(&respond);
    assert_eq!(r.capabilities, Some(vec!["refusal_dispute".to_string()]));
}

#[test]
fn the_cell_codes_of_engine_22() {
    assert_eq!(
        ENGINE_22_CELL_ERRORS,
        [
            "outcome_not_allowed",
            "unexpected_dispute",
            "no_measured_failure",
            "unexpected_measured_failure"
        ]
    );
}
