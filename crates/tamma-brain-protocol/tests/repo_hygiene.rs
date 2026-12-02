//! `git-commit-push` / `repo-hygiene` receipts (contract v1).

use serde_json::{json, Value};
use tamma_brain_protocol::{repo_hygiene::*, v1::StepReceipt};

fn step(v: Value) -> StepReceipt {
    serde_json::from_value(v).expect("step receipt")
}

const RUN: &str = "0190f5b2-7c1a-7d3e-9a4b-1c2d3e4f5a6b";

fn receipt(workflow: &str, step: &str, outcome: &str) -> Value {
    json!({
        "workflow_id": workflow, "run_id": RUN, "step_id": step, "outcome": outcome,
        "counts": {"secret": 1, "generated": 0, "local": 2},
        "rules_added": 0, "files_untracked": 0
    })
}

fn parse(v: Value) -> Result<RepoHygieneReceipt, serde_json::Error> {
    serde_json::from_value(v)
}

/// (workflow, step, step outcomes) exactly as the contract lists them.
const STEPS: &[(&str, &str, &[&str])] = &[
    (
        "git-commit-push",
        "stage",
        &["staged", "nothing-to-commit", "failed"],
    ),
    (
        "git-commit-push",
        "hygiene-check",
        &[
            "clean",
            "gaps-found",
            "secret-staged",
            "secret-tracked",
            "failed",
        ],
    ),
    (
        "git-commit-push",
        "approve",
        &["not-needed", "waiting-approval", "approved", "declined"],
    ),
    ("git-commit-push", "commit", &["committed", "failed"]),
    (
        "git-commit-push",
        "push",
        &["pushed", "not-requested", "blocked-secret", "failed"],
    ),
    ("git-commit-push", "report", &["reported"]),
    (
        "repo-hygiene",
        "hygiene-check",
        &[
            "clean",
            "gaps-found",
            "secret-staged",
            "secret-tracked",
            "failed",
        ],
    ),
    (
        "repo-hygiene",
        "propose",
        &["proposed", "nothing-to-propose"],
    ),
    (
        "repo-hygiene",
        "approve",
        &["not-needed", "waiting-approval", "approved", "declined"],
    ),
    ("repo-hygiene", "apply", &["applied", "skipped", "failed"]),
    ("repo-hygiene", "report", &["reported"]),
];

const WORKFLOW_OUTCOMES: &[(&str, &[&str])] = &[
    (
        "git-commit-push",
        &[
            "committed",
            "pushed",
            "nothing-to-commit",
            "blocked-secret",
            "waiting-approval",
            "declined",
            "failed",
        ],
    ),
    (
        "repo-hygiene",
        &[
            "clean",
            "fixed",
            "needs-you",
            "secret-tracked-rotate",
            "failed",
        ],
    ),
];

#[test]
fn every_contract_step_outcome_is_accepted_and_round_trips() {
    for (wf, step, outcomes) in STEPS {
        for o in *outcomes {
            let v = receipt(wf, step, o);
            let r = parse(v.clone()).unwrap_or_else(|e| panic!("{wf}/{step}/{o}: {e}"));
            assert_eq!(serde_json::to_value(&r).expect("test value"), v);
        }
    }
}

#[test]
fn every_workflow_outcome_is_accepted_at_report() {
    for (wf, outcomes) in WORKFLOW_OUTCOMES {
        for o in *outcomes {
            parse(receipt(wf, "report", o)).unwrap_or_else(|e| panic!("{wf}/{o}: {e}"));
        }
    }
}

#[test]
fn triggers_and_sources_are_exact_strings() {
    for (wf, triggers) in [
        (
            RepoWorkflowId::GitCommitPush,
            vec!["agent-commit", "agent-push"],
        ),
        (
            RepoWorkflowId::RepoHygiene,
            vec![
                "project-added",
                "project-opened",
                "schedule",
                "chat-request",
            ],
        ),
    ] {
        let got: Vec<Value> = wf
            .triggers()
            .iter()
            .map(|t| serde_json::to_value(t).expect("test value"))
            .collect();
        assert_eq!(got, triggers.iter().map(|t| json!(t)).collect::<Vec<_>>());
        for t in triggers {
            serde_json::from_value::<RepoTrigger>(json!(t)).expect("test value");
        }
    }
    for s in ["agent-tool", "workflow", "brain"] {
        serde_json::from_value::<RepoSource>(json!(s)).expect("test value");
    }
    assert!(serde_json::from_value::<RepoTrigger>(json!("cron")).is_err());
    assert!(serde_json::from_value::<RepoSource>(json!("Brain")).is_err());
}

#[test]
fn extra_fields_are_rejected() {
    for extra in ["path", "files", "message", "diff"] {
        let mut v = receipt("git-commit-push", "hygiene-check", "secret-staged");
        v[extra] = json!(".env");
        assert!(parse(v).is_err(), "top-level {extra}");
    }
    let mut v = receipt("git-commit-push", "hygiene-check", "clean");
    v["counts"]["path"] = json!(".env");
    assert!(parse(v).is_err(), "counts.path");
    let mut v = receipt("git-commit-push", "hygiene-check", "clean");
    v["counts"]["files"] = json!([".env"]);
    assert!(parse(v).is_err(), "counts.files");
}

#[test]
fn counts_must_be_bounded_non_negative_integers() {
    for bad in [
        json!("1"),
        json!(-1),
        json!(1.5),
        json!(null),
        json!(MAX_HYGIENE_COUNT + 1),
    ] {
        let mut v = receipt("repo-hygiene", "hygiene-check", "gaps-found");
        v["counts"]["secret"] = bad.clone();
        assert!(parse(v).is_err(), "counts.secret = {bad}");
        let mut v = receipt("repo-hygiene", "hygiene-check", "gaps-found");
        v["rules_added"] = bad.clone();
        assert!(parse(v).is_err(), "rules_added = {bad}");
        let mut v = receipt("repo-hygiene", "hygiene-check", "gaps-found");
        v["files_untracked"] = bad.clone();
        assert!(parse(v).is_err(), "files_untracked = {bad}");
    }
    let mut v = receipt("repo-hygiene", "apply", "applied");
    v["counts"]["local"] = json!(MAX_HYGIENE_COUNT);
    parse(v).expect("max count");
    let mut v = receipt("repo-hygiene", "apply", "applied");
    v["counts"]
        .as_object_mut()
        .expect("test value")
        .remove("generated");
    assert!(parse(v).is_err(), "missing count");
}

#[test]
fn unknown_or_misplaced_values_are_rejected() {
    // Unknown strings, wrong case, snake_case.
    for (wf, step, o) in [
        ("git-commit-push", "push", "push_rejected"),
        ("git-commit-push", "push", "Pushed"),
        ("git-commit-push", "stage", "nothing_to_commit"),
        ("git-commit-push", "scan", "clean"),
        ("git-commit-push", "classify", "clean"),
        ("commit-push", "stage", "staged"),
        ("repo-hygiene", "hygiene-check", "src/.env"),
    ] {
        assert!(parse(receipt(wf, step, o)).is_err(), "{wf}/{step}/{o}");
    }
    // A step from the other workflow.
    assert!(parse(receipt("repo-hygiene", "commit", "committed")).is_err());
    assert!(parse(receipt("git-commit-push", "propose", "proposed")).is_err());
    // An outcome of another step or the other workflow.
    assert!(parse(receipt("git-commit-push", "stage", "pushed")).is_err());
    assert!(parse(receipt("git-commit-push", "report", "fixed")).is_err());
    assert!(parse(receipt("repo-hygiene", "report", "pushed")).is_err());
}

#[test]
fn run_id_is_a_uuid_never_a_path() {
    for bad in [
        "src/.env",
        "/home/me/repo/.env",
        "",
        "0190f5b2-7c1a-7d3e-9a4b-1c2d3e4f5a6",
        "0190f5b2/7c1a-7d3e-9a4b-1c2d3e4f5a6b",
        "0190f5b2-7c1a-4d3e-9a4b-1c2d3e4f5a6b",
    ] {
        let mut v = receipt("git-commit-push", "commit", "committed");
        v["run_id"] = json!(bad);
        assert!(parse(v).is_err(), "run_id {bad:?}");
    }
    let mut v = receipt("git-commit-push", "commit", "committed");
    v["run_id"] = json!(1);
    assert!(parse(v).is_err());
}

#[test]
fn step_receipt_carries_hygiene_fields_through() {
    let v = json!({
        "status": "succeeded",
        "outcome": "secret-staged",
        "counts": {"secret": 1, "generated": 0, "local": 2},
        "rules_added": 3, "files_untracked": 4
    });
    let r: StepReceipt = serde_json::from_value(v.clone()).expect("accepted");
    assert_eq!(r.outcome, Some(RepoOutcome::SecretStaged));
    assert_eq!(r.rules_added.map(HygieneCount::get), Some(3));
    // Re-serialized as forwarded to the cell: same fields, same values.
    let back = serde_json::to_value(&r).expect("test value");
    for k in ["outcome", "counts", "rules_added", "files_untracked"] {
        assert_eq!(back[k], v[k], "{k}");
    }
    // Absent fields stay absent.
    let plain: StepReceipt =
        serde_json::from_value(json!({"status": "succeeded"})).expect("test value");
    let out = serde_json::to_value(&plain).expect("test value");
    assert!(out.get("outcome").is_none() && out.get("counts").is_none());
}

#[test]
fn step_receipt_rejects_bad_hygiene_values() {
    for (k, bad) in [
        ("outcome", json!("push_rejected")),
        ("outcome", json!("src/.env")),
        ("counts", json!({"secret": "1", "generated": 0, "local": 0})),
        (
            "counts",
            json!({"secret": 1, "generated": 0, "local": 0, "path": ".env"}),
        ),
        (
            "counts",
            json!({"secret": 1, "generated": 0, "local": 0, "files": [".env"]}),
        ),
        ("rules_added", json!("2")),
        ("files_untracked", json!(-1)),
        ("files_untracked", json!(MAX_HYGIENE_COUNT + 1)),
    ] {
        let mut v = json!({"status": "succeeded"});
        v[k] = bad.clone();
        assert!(
            serde_json::from_value::<StepReceipt>(v).is_err(),
            "{k} = {bad}"
        );
    }
}

#[test]
fn gateway_checks_step_receipt_against_run_and_stage() {
    let ok = step(json!({"status": "succeeded", "outcome": "secret-staged",
        "counts": {"secret": 1, "generated": 0, "local": 0}, "rules_added": 0, "files_untracked": 0}));
    check_step_receipt("git-commit-push", "hygiene-check", &ok).expect("valid");
    check_step_receipt("repo-hygiene", "hygiene-check", &ok).expect("valid");
    // Every contract step outcome passes on its own stage.
    for (wf, st, outcomes) in STEPS {
        for o in *outcomes {
            let r = step(json!({"status": "succeeded", "outcome": o}));
            check_step_receipt(wf, st, &r).unwrap_or_else(|e| panic!("{wf}/{st}/{o}: {e}"));
        }
    }
    // Outcome of another step.
    let pushed = step(json!({"status": "succeeded", "outcome": "pushed"}));
    assert!(check_step_receipt("git-commit-push", "stage", &pushed).is_err());
    // Stage that is not a step of the workflow.
    assert!(check_step_receipt("repo-hygiene", "commit", &pushed).is_err());
    assert!(check_step_receipt(
        "git-commit-push",
        "plan",
        &step(json!({"status": "succeeded"}))
    )
    .is_err());
    // Free text never rides along.
    let noted = step(json!({"status": "succeeded", "outcome": "staged", "notes": "src/.env"}));
    assert!(check_step_receipt("git-commit-push", "stage", &noted).is_err());
    let doc = step(
        json!({"status": "succeeded", "documents": [{"kind": "other",
        "sha256": "0".repeat(64), "byte_len": 1, "summary": "src/.env"}]}),
    );
    assert!(check_step_receipt("git-commit-push", "stage", &doc).is_err());
    // Hygiene fields on another workflow are refused; plain receipts are untouched.
    assert!(check_step_receipt("issue-to-pr", "plan", &ok).is_err());
    let plain = step(json!({"status": "succeeded", "notes": "anything"}));
    check_step_receipt("issue-to-pr", "plan", &plain).expect("other workflows unchanged");
}
