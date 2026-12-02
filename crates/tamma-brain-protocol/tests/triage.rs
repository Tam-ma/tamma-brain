//! `desktop-triage` receipts (Tamma #608) and the `sync` stage's `changed`
//! flag (Tamma #610).

use serde_json::{json, Value};
use tamma_brain_protocol::{triage::*, v1::StepReceipt};

fn parse(v: Value) -> Result<StepReceipt, serde_json::Error> {
    serde_json::from_value(v)
}

fn step(v: Value) -> StepReceipt {
    parse(v).expect("step receipt")
}

fn with_triage(t: Value) -> Value {
    json!({"status": "succeeded", "triage": t})
}

const KINDS: &[&str] = &[
    "ui-bug",
    "backend-bug",
    "security-bug",
    "feature",
    "docs",
    "design",
    "test",
    "investigation",
    "chore",
    "question",
];

#[test]
fn every_fixed_label_value_is_accepted_and_round_trips() {
    for kind in KINDS {
        for priority in ["p0", "p1", "p2", "p3"] {
            for automation in ["auto", "assist", "needs-human"] {
                let t = json!({"kind": kind, "priority": priority,
                    "automation": automation, "split": true});
                let r = step(with_triage(t.clone()));
                assert_eq!(serde_json::to_value(r.triage).expect("ser"), t);
            }
        }
    }
    for clarity in ["clear", "ambiguous"] {
        step(with_triage(json!({"clarity": clarity})));
    }
    for n in [0, 2, 8, MAX_TRIAGE_CHILD_COUNT] {
        step(with_triage(json!({"child_count": n})));
    }
    step(with_triage(json!({})));
}

#[test]
fn free_text_and_unknown_values_are_rejected() {
    for bad in [
        json!({"kind": "bug"}),
        json!({"kind": "tamma:ui-bug"}),
        json!({"kind": "UI-BUG"}),
        json!({"kind": "Login button is broken"}),
        json!({"priority": "p4"}),
        json!({"priority": "urgent"}),
        json!({"priority": "P1"}),
        json!({"automation": "tamma-auto"}),
        json!({"automation": "needs_human"}),
        json!({"clarity": "unclear"}),
        json!({"split": "true"}),
        json!({"child_count": "3"}),
        json!({"child_count": -1}),
        json!({"child_count": MAX_TRIAGE_CHILD_COUNT + 1}),
        json!({"splitReason": "two parts"}),
        json!({"reasoning": "because"}),
        json!({"title": "Issue title"}),
        json!({"labels": ["tamma:auto"]}),
        json!({"comment": "hello"}),
    ] {
        assert!(parse(with_triage(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn changed_is_a_bool() {
    for c in [true, false] {
        let r = step(json!({"status": "succeeded", "changed": c}));
        assert_eq!(r.changed, Some(c));
        assert_eq!(serde_json::to_value(&r).expect("ser")["changed"], json!(c));
    }
    for bad in [json!("true"), json!(1), json!({})] {
        assert!(parse(json!({"status": "succeeded", "changed": bad})).is_err());
    }
    let plain = serde_json::to_value(step(json!({"status": "succeeded"}))).expect("ser");
    assert!(plain.get("changed").is_none() && plain.get("triage").is_none());
}

#[test]
fn gateway_checks_triage_and_changed_against_run_and_stage() {
    let draft = step(with_triage(
        json!({"kind": "feature", "priority": "p2", "automation": "auto", "split": false}),
    ));
    for stage in DESKTOP_TRIAGE_STAGES {
        check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, stage, &draft)
            .unwrap_or_else(|e| panic!("{stage}: {e}"));
    }
    // Unknown stage on a triage run.
    assert!(check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, "decision.review.ceo", &draft).is_err());
    assert!(check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, "plan", &draft).is_err());
    // Free text never rides along on a triage run.
    let noted = step(json!({"status": "succeeded", "notes": "Login button is broken"}));
    assert!(check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, "triage.context", &noted).is_err());
    let doc = step(
        json!({"status": "succeeded", "documents": [{"kind": "other",
        "sha256": "0".repeat(64), "byte_len": 1, "summary": "issue text"}]}),
    );
    assert!(check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, "triage.context", &doc).is_err());
    // Triage fields on another workflow are refused.
    assert!(check_step_receipt("desktop-issue-cycle", "plan", &draft).is_err());
    // `changed` only on the sync stage.
    let changed = step(json!({"status": "succeeded", "changed": true}));
    check_step_receipt("desktop-issue-cycle", SYNC_STAGE_ID, &changed).expect("sync");
    assert!(check_step_receipt("desktop-issue-cycle", "verify", &changed).is_err());
    assert!(check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, "triage.mark", &changed).is_err());
    // Other workflows are unchanged.
    let plain = step(json!({"status": "succeeded", "notes": "anything"}));
    check_step_receipt("desktop-issue-cycle", "review", &plain).expect("unchanged");
}
