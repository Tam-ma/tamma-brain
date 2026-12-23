//! Tamma engine 20 (#862): from the cell, an `assumptions` item is read with
//! the keys this gateway knows and passed on with every other key unchanged;
//! from the client (an issue, a receipt) the field is raw JSON, any shape.
//! The list sits on the issue, the receipt, the wait and the `complete` body,
//! never in a question object; and every type is byte for byte as before
//! without it. Made-up text only.

use serde_json::{json, Value};
use tamma_brain_protocol::{
    assumptions_bounded, internal::InternalAwaitHuman, limits, Assumption, AwaitHumanDirective,
    IssueContext, RunSummary, StepReceipt, WaitQuestion,
};

fn item() -> Value {
    json!({
        "description": "The made-up gadget gets a blue lid.",
        "about": "gadget lid", "chose": "blue", "keeps_existing": false,
        "why": "made-up reason", "ask_id": "q1", "changes": "the lid was red",
        "x_later": {"a": [1, 2]}, "x_flag": true,
    })
}

#[test]
fn an_item_round_trips_with_unknown_keys() {
    let a: Assumption = serde_json::from_value(item()).expect("item");
    assert_eq!(
        a.description.as_deref(),
        Some("The made-up gadget gets a blue lid.")
    );
    assert_eq!(a.keeps_existing, Some(false));
    assert_eq!(a.extra.len(), 2);
    assert_eq!(serde_json::to_value(&a).expect("ser"), item());
    // Only some keys: the rest stay out.
    let a: Assumption = serde_json::from_value(json!({"description": "x"})).expect("item");
    assert_eq!(
        serde_json::to_value(&a).expect("ser"),
        json!({"description": "x"})
    );
}

#[test]
fn the_list_round_trips_on_each_carrier() {
    let list = json!([item(), {"description": "Another made-up choice.", "keeps_existing": true}]);
    let issue = json!({"title": "t", "summary": "", "labels": [], "assumptions": list});
    let i: IssueContext = serde_json::from_value(issue.clone()).expect("issue");
    assert_eq!(serde_json::to_value(&i).expect("ser"), issue);

    let receipt = json!({"status": "succeeded", "documents": [], "assumptions": list});
    let r: StepReceipt = serde_json::from_value(receipt.clone()).expect("receipt");
    assert_eq!(serde_json::to_value(&r).expect("ser")["assumptions"], list);

    let wait = json!({"wait_id": "w", "stage_id": "s", "kind": "plan_decision", "question": "q?",
        "options": [], "expires_at_ms": 0, "assumptions": list,
        "questions": [{"id": "q1", "text": "Which lid?", "options": ["blue"]}]});
    let w: InternalAwaitHuman = serde_json::from_value(wait.clone()).expect("wait");
    assert_eq!(serde_json::to_value(&w).expect("ser")["assumptions"], list);
    let mut wait = wait;
    wait["step_seq"] = json!(2);
    let d: AwaitHumanDirective = serde_json::from_value(wait).expect("directive");
    let out = serde_json::to_value(&d).expect("ser");
    assert_eq!(out["assumptions"], list);
    assert_eq!(
        out["questions"],
        json!([{"id": "q1", "text": "Which lid?", "options": ["blue"]}])
    );

    let summary = json!({"run_id": "r", "steps_executed": 1, "receipt_chain_hash": "h",
        "assumptions": list});
    let s: RunSummary = serde_json::from_value(summary.clone()).expect("summary");
    assert_eq!(serde_json::to_value(&s).expect("ser"), summary);
}

/// A client's field is raw: any shape the cell's reader takes decodes on an
/// issue and a receipt and goes back out unchanged (by value).
#[test]
fn a_clients_field_takes_any_shape() {
    for shape in [
        json!([{"description": "A made-up choice.", "ask_id": 7, "keeps_existing": "yes"}]),
        json!([{}, null, 3, "", {"description": "x"}]),
        json!("none"),
        json!({"description": "Not a list."}),
        json!(42),
    ] {
        let issue = json!({"title": "t", "summary": "", "labels": [], "assumptions": shape});
        let i: IssueContext = serde_json::from_value(issue.clone()).expect("issue");
        assert_eq!(serde_json::to_value(&i).expect("ser"), issue);
        let receipt = json!({"status": "succeeded", "documents": [], "assumptions": shape});
        let r: StepReceipt = serde_json::from_value(receipt).expect("receipt");
        assert_eq!(r.assumptions, Some(shape));
    }
}

/// A question object never takes `assumptions`: it stays `id`, `text`,
/// `options`, as Desktop 0.1.70 requires.
#[test]
fn a_question_object_refuses_assumptions() {
    let q = json!({"id": "q1", "text": "Which lid?", "options": [], "assumptions": [item()]});
    assert!(serde_json::from_value::<WaitQuestion>(q).is_err());
}

#[test]
fn without_the_field_nothing_changes() {
    let issue = json!({"title": "t", "summary": "", "labels": []});
    let i: IssueContext = serde_json::from_value(issue.clone()).expect("issue");
    assert_eq!(i.assumptions, None);
    assert_eq!(
        serde_json::to_string(&i).expect("ser"),
        r#"{"title":"t","summary":"","labels":[]}"#
    );
    let r: StepReceipt =
        serde_json::from_value(json!({"status": "succeeded", "documents": []})).expect("r");
    assert!(!serde_json::to_string(&r)
        .expect("ser")
        .contains("assumptions"));
}

#[test]
fn bounds_follow_the_cells_caps() {
    let ok: Assumption = serde_json::from_value(item()).expect("item");
    assert!(ok.is_bounded());
    assert!(assumptions_bounded(None));
    assert!(assumptions_bounded(Some(&vec![
        ok.clone();
        limits::MAX_ASSUMPTIONS
    ])));
    assert!(!assumptions_bounded(Some(&vec![
        ok.clone();
        limits::MAX_ASSUMPTIONS + 1
    ])));

    let at = |f: fn(&mut Assumption, String), n: usize| {
        let mut a = ok.clone();
        f(&mut a, "x".repeat(n));
        a.is_bounded()
    };
    let about: fn(&mut Assumption, String) = |a, t| a.about = Some(t);
    assert!(at(about, limits::MAX_ASSUMPTION_ABOUT_CHARS));
    assert!(!at(about, limits::MAX_ASSUMPTION_ABOUT_CHARS + 1));
    let texts: [fn(&mut Assumption, String); 5] = [
        |a, t| a.description = Some(t),
        |a, t| a.chose = Some(t),
        |a, t| a.why = Some(t),
        |a, t| a.ask_id = Some(t),
        |a, t| a.changes = Some(t),
    ];
    for f in texts {
        assert!(at(f, limits::MAX_ASSUMPTION_TEXT_CHARS));
        assert!(!at(f, limits::MAX_ASSUMPTION_TEXT_CHARS + 1));
    }
    // Characters, not bytes.
    let mut wide = ok.clone();
    wide.about = Some("é".repeat(limits::MAX_ASSUMPTION_ABOUT_CHARS));
    assert!(wide.is_bounded());

    // Unknown keys never make an item invalid: past their bound they are
    // trimmed, last first.
    let mut many = ok.clone();
    for k in 0..=limits::MAX_ASSUMPTION_EXTRA_KEYS {
        many.extra.insert(format!("x_{k}"), json!(k));
    }
    assert!(many.is_bounded());
    many.trim_extra();
    assert_eq!(many.extra.len(), limits::MAX_ASSUMPTION_EXTRA_KEYS);
    assert!(!many
        .extra
        .contains_key(&format!("x_{}", limits::MAX_ASSUMPTION_EXTRA_KEYS)));
    let mut big = ok.clone();
    big.extra.insert(
        "x_y".to_string(),
        json!("y".repeat(limits::MAX_ASSUMPTION_EXTRA_BYTES)),
    );
    assert!(big.is_bounded());
    big.trim_extra();
    assert!(!big.extra.contains_key("x_y"));
    assert!(
        big.extra.contains_key("x_later"),
        "the keys within the bound stay"
    );
    // Within the bound nothing is trimmed.
    let mut same = ok.clone();
    same.trim_extra();
    assert_eq!(same, ok);
}
