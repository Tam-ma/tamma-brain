//! `filed_issue` of a `file_issue` step: it reaches the cell, and a value the
//! cell could not use is as if it was not there, never an error.

use serde_json::{json, Value};
use tamma_brain_protocol::{unread_fields::MAX_NAMES, unread_receipt_fields, StepReceipt};

fn sent(filed_issue: Value) -> Value {
    let r: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "action_outcome": "done", "filed_issue": filed_issue}))
    .expect("parses");
    serde_json::to_value(&r).expect("ser")
}

#[test]
fn a_filed_issue_goes_to_the_cell() {
    for place in [
        "dev_bugs",
        "wiki",
        "code_comment",
        "changelog",
        "pr_body",
        "none",
    ] {
        let filed = json!({"number": 41, "reused": true, "doc_location": place});
        assert_eq!(sent(filed.clone())["filed_issue"], filed);
    }
    let last = json!({"number": i32::MAX, "reused": false, "doc_location": "wiki"});
    assert_eq!(sent(last.clone())["filed_issue"], last);
    let short = json!({"number": 1, "doc_location": "none"});
    assert_eq!(sent(short.clone())["filed_issue"], short);
}

#[test]
fn the_address_of_the_issue_is_not_sent_on() {
    let r = sent(
        json!({"number": 41, "reused": false, "doc_location": "none",
        "url": "https://example.com/o/r/issues/41"}),
    );
    assert_eq!(
        r["filed_issue"],
        json!({"number": 41, "reused": false, "doc_location": "none"})
    );
    assert!(!r.to_string().contains("example.com"));
}

#[test]
fn a_value_the_cell_could_not_use_counts_as_missing() {
    for bad in [
        json!(null),
        json!(41),
        json!([]),
        json!([41, false, "wiki"]),
        json!({"number": 41, "doc_location": {"wiki": null}}),
        json!({"number": 41.0, "doc_location": "none"}),
        json!({}),
        json!({"number": 0, "doc_location": "none"}),
        json!({"number": -1, "doc_location": "none"}),
        json!({"number": 2_147_483_648_i64, "doc_location": "none"}),
        json!({"number": "41", "doc_location": "none"}),
        json!({"number": 41}),
        json!({"number": 41, "doc_location": "elsewhere"}),
        json!({"number": 41, "doc_location": "none", "reused": "yes"}),
    ] {
        assert!(sent(bad.clone()).get("filed_issue").is_none(), "{bad}");
    }
}

#[test]
fn unrecognized_fields_are_named_and_not_sent_on() {
    let receipt = json!({"status": "succeeded", "notes": "kept",
        "new_object": {"status": "words"}, "new_list": ["words"], "new_nothing": null,
        "Some words of a person": 1, ("x".repeat(41)): "words"});
    let body = json!({"new_of_request": 1, "receipt": receipt, "step_seq": 1}).to_string();
    assert_eq!(
        unread_receipt_fields(body.as_bytes()),
        ["(other)", "new_list", "new_nothing", "new_object"]
    );
    let read = |v: Value| -> StepReceipt { serde_json::from_value(v).expect("parses") };
    assert_eq!(
        read(receipt),
        read(json!({"status": "succeeded", "notes": "kept"}))
    );
}

#[test]
fn a_known_receipt_names_nothing_and_many_names_are_cut() {
    let known = json!({"receipt": {"status": "succeeded", "action_outcome": "done",
        "filed_issue": 1, "calls": [], "coding": {"measured_seq": 1}}});
    assert!(unread_receipt_fields(known.to_string().as_bytes()).is_empty());
    for odd in ["", "[]", "{\"receipt\": [1]}", "{\"receipt\": "] {
        assert!(unread_receipt_fields(odd.as_bytes()).is_empty(), "{odd}");
    }

    let mut many = json!({"receipt": {"status": "succeeded"}});
    for i in 0..100 {
        many["receipt"][format!("new_{i}")] = json!(i);
    }
    let names = unread_receipt_fields(many.to_string().as_bytes());
    assert_eq!(names.len(), MAX_NAMES);
}
