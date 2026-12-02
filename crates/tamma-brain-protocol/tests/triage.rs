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
    for n in [0, 1, 2, 8, 9, 33, 1_000] {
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
        json!({"child_count": 2.5}),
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

#[test]
fn closed_vocabulary_runs_refuse_actions_and_evaluate() {
    let acted = step(json!({"status": "succeeded", "action_key": "private-issue-title"}));
    assert!(check_receipt_fields(DESKTOP_TRIAGE_WORKFLOW_ID, "triage.mark", &acted).is_err());
    assert!(check_receipt_fields("repo-hygiene", "report", &acted).is_err());
    let outcome = step(json!({"status": "succeeded", "action_outcome": "done"}));
    assert!(check_receipt_fields(DESKTOP_TRIAGE_WORKFLOW_ID, "triage.mark", &outcome).is_err());
    // Other workflows keep their delivery actions.
    let push = step(json!({"status": "succeeded", "action_key": "push", "action_outcome": "done"}));
    check_receipt_fields("desktop-issue-cycle", "push", &push).expect("delivery action");

    for wf in [
        DESKTOP_TRIAGE_WORKFLOW_ID,
        "git-commit-push",
        "repo-hygiene",
    ] {
        assert!(is_closed_vocabulary_workflow(wf), "{wf}");
    }
    for wf in ["desktop-issue-cycle", "issue-to-pr", "Repo-Hygiene", ""] {
        assert!(!is_closed_vocabulary_workflow(wf), "{wf}");
    }
}

#[test]
fn a_wait_without_deadline_parses() {
    use tamma_brain_protocol::internal::InternalAwaitHuman;
    let base = json!({"wait_id": "wait-ambiguity.ask-1", "stage_id": "ambiguity.ask",
        "kind": "question", "question": "q", "options": []});
    for expires in [json!(null), json!(0), json!(123)] {
        let mut v = base.clone();
        v["expires_at_ms"] = expires.clone();
        serde_json::from_value::<InternalAwaitHuman>(v)
            .unwrap_or_else(|e| panic!("{expires}: {e}"));
    }
    serde_json::from_value::<InternalAwaitHuman>(base).expect("missing expiry");
}
