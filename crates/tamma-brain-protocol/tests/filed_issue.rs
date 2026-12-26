//! `filed_issue` of a `file_issue` step: it reaches the cell, and a value the
//! cell could not use is as if it was not there, never an error.

use serde_json::{json, Value};
use tamma_brain_protocol::{LeftOutFields, StepReceipt};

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
fn unknown_fields_are_named_and_not_sent_on() {
    let read = |v: Value| -> StepReceipt { serde_json::from_value(v).expect("parses") };
    let r = read(json!({"status": "succeeded", "notes": "kept",
        "settle": {"decision": "revise", "reason": "words"}, "new_list": ["words"],
        "new_nothing": null, "Some words of a person": 1, ("x".repeat(41)): "words"}));
    assert_eq!(
        r.left_out.names().collect::<Vec<_>>(),
        ["(other)", "new_list", "new_nothing", "settle"]
    );
    assert_eq!(
        serde_json::to_value(&r).expect("ser"),
        serde_json::to_value(read(json!({"status": "succeeded", "notes": "kept"}))).expect("ser")
    );
    assert!(!format!("{r:?}").contains("words"));
}

#[test]
fn a_known_receipt_has_nothing_left_out_and_many_names_are_cut() {
    let known: StepReceipt = serde_json::from_value(json!({"status": "succeeded",
        "action_outcome": "done", "filed_issue": 1}))
    .expect("parses");
    assert!(known.left_out.is_empty());

    let mut many = json!({"status": "succeeded"});
    for i in 0..100 {
        many[format!("new_{i}")] = json!(i);
    }
    let many: StepReceipt = serde_json::from_value(many).expect("parses");
    assert_eq!(many.left_out.names().count(), LeftOutFields::MAX);
}
