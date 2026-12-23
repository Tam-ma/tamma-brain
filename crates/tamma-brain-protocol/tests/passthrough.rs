//! Fields the gateway passes between Tamma Desktop and the Elsa cell
//! unchanged: `review_issues` and `acceptance` on the step receipt
//! (Tamma #739, #732), `capabilities` on start (Tamma #732), and
//! `acceptance` on `run.finished` (Tamma #737).

use serde_json::{json, Value};
use tamma_brain_protocol::{
    limits::{MAX_CAPABILITIES, MAX_CAPABILITY_CHARS, MAX_REVIEW_ISSUES, MAX_REVIEW_ISSUE_CHARS},
    triage::{check_receipt_fields, check_review_issues},
    v1::{check_capabilities, RunEvent, StartRunRequest, StepReceipt},
};

fn receipt(v: Value) -> StepReceipt {
    serde_json::from_value(v).expect("step receipt")
}

fn issue(id: &str, severity: &str, category: &str) -> Value {
    json!({"id": id, "severity": severity, "category": category})
}

#[test]
fn review_issues_and_acceptance_survive_a_round_trip() {
    let sent = json!({
        "status": "succeeded",
        "review_issues": [issue("sec-1", "high", "security"), issue("perf_2", "low", "performance")],
        "acceptance": {"criteria": 4, "met": 2, "unmet": 1, "untested": 1}
    });
    let back = serde_json::to_value(receipt(sent.clone())).expect("serialize");
    assert_eq!(back["review_issues"], sent["review_issues"]);
    assert_eq!(back["acceptance"], sent["acceptance"]);
}

#[test]
fn old_receipts_serialize_without_the_new_fields() {
    let back = serde_json::to_value(receipt(json!({"status": "succeeded"}))).expect("serialize");
    assert!(back.get("review_issues").is_none(), "{back}");
    assert!(back.get("acceptance").is_none(), "{back}");
}

#[test]
fn review_issues_within_the_cells_limits_pass() {
    let max = "x".repeat(MAX_REVIEW_ISSUE_CHARS);
    let issues: Vec<Value> = (0..MAX_REVIEW_ISSUES)
        .map(|i| issue(&format!("{i:0>32}"), &max, &max))
        .collect();
    let r = receipt(json!({"status": "succeeded", "review_issues": issues}));
    check_review_issues(&r).expect("at the limits");
    check_receipt_fields("desktop-coding", "self_review", &r).expect("all checks");
    // An item may leave a field out: the cell reads that, not the gateway.
    let r = receipt(json!({"status": "succeeded", "review_issues": [{"id": "a"}]}));
    check_review_issues(&r).expect("missing fields are the cell's to judge");
}

#[test]
fn review_issues_over_the_cells_limits_are_refused() {
    let too_many: Vec<Value> = (0..=MAX_REVIEW_ISSUES)
        .map(|i| issue(&format!("i{i}"), "low", "style"))
        .collect();
    let r = receipt(json!({"status": "succeeded", "review_issues": too_many}));
    assert!(check_review_issues(&r).is_err());
    assert!(check_receipt_fields("desktop-coding", "self_review", &r).is_err());

    let long = "x".repeat(MAX_REVIEW_ISSUE_CHARS + 1);
    for bad in [
        issue(&long, "low", "style"),
        issue("a", &long, "style"),
        issue("a", "low", &long),
    ] {
        let r = receipt(json!({"status": "succeeded", "review_issues": [bad]}));
        assert!(check_review_issues(&r).is_err(), "{:?}", r.review_issues);
    }
}

#[test]
fn review_issue_length_counts_utf16_units_like_the_cell() {
    // 16 emoji = 32 UTF-16 units (the cell's string.Length): allowed.
    let ok = "😀".repeat(16);
    let r = receipt(json!({"status": "succeeded", "review_issues": [issue(&ok, "low", "style")]}));
    check_review_issues(&r).expect("32 UTF-16 units");
    // 17 emoji = 34 units, though only 17 chars: refused, as the cell does.
    let bad = "😀".repeat(17);
    let r = receipt(json!({"status": "succeeded", "review_issues": [issue(&bad, "low", "style")]}));
    assert!(check_review_issues(&r).is_err());
}

fn start(extra: Value) -> StartRunRequest {
    let mut v = json!({"workflow_id": "desktop-issue-cycle",
        "issue": {"title": "t", "summary": "s", "labels": []}});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    serde_json::from_value(v).expect("start")
}

#[test]
fn start_accepts_optional_capabilities() {
    let old = start(json!({}));
    assert!(old.capabilities.is_none());
    check_capabilities(&old).expect("absent is fine");
    let back = serde_json::to_value(&old).expect("serialize");
    assert!(back.get("capabilities").is_none(), "{back}");

    let new = start(json!({"capabilities": ["acceptance"]}));
    assert_eq!(new.capabilities, Some(vec!["acceptance".to_string()]));
    check_capabilities(&new).expect("bounded");
}

#[test]
fn capabilities_are_bounded() {
    let mk = |caps: Vec<String>| start(json!({ "capabilities": caps }));
    // Desktop sends 11 and adds more with each release (0.1.71 adds 4).
    assert_eq!(MAX_CAPABILITIES, 64);
    check_capabilities(&mk(vec!["a".into(); 64])).expect("at the limit");
    assert!(check_capabilities(&mk(vec!["a".into(); 65])).is_err());
    check_capabilities(&mk(vec!["a".repeat(MAX_CAPABILITY_CHARS)])).expect("at the limit");
    assert!(check_capabilities(&mk(vec!["a".repeat(MAX_CAPABILITY_CHARS + 1)])).is_err());
}

#[test]
fn run_finished_keeps_acceptance() {
    let ev = json!({"seq": 3, "at_ms": 1, "kind": "run.finished",
        "outcome": "succeeded", "acceptance": "accepted_by_person"});
    let parsed: RunEvent = serde_json::from_value(ev.clone()).expect("event");
    assert_eq!(parsed.acceptance.as_deref(), Some("accepted_by_person"));
    assert_eq!(serde_json::to_value(&parsed).expect("serialize"), ev);

    let old = json!({"seq": 1, "at_ms": 1, "kind": "run.started"});
    let parsed: RunEvent = serde_json::from_value(old.clone()).expect("event");
    assert!(parsed.acceptance.is_none());
    assert_eq!(serde_json::to_value(&parsed).expect("serialize"), old);
}
