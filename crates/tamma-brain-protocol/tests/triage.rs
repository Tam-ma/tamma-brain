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
    // `changed` on the sync stage.
    let changed = step(json!({"status": "succeeded", "changed": true}));
    check_step_receipt("desktop-issue-cycle", SYNC_STAGE_ID, &changed).expect("sync");
    assert!(check_step_receipt("desktop-issue-cycle", "verify", &changed).is_err());
    // `changed` on non-sync stages is refused by check_step_receipt (Lite, packs, ordinary steps),
    // and allowed by check_receipt_fields_for_rework on WORK_STAGES outside closed-vocabulary flows.
    let unchanged = step(json!({"status": "succeeded", "changed": false}));
    for stage in WORK_STAGES {
        assert!(
            check_step_receipt("desktop-subtask", stage, &unchanged).is_err(),
            "{stage}"
        );
        assert!(check_step_receipt("lite-triage", stage, &unchanged).is_err());
        assert!(check_step_receipt("repo-hygiene", stage, &unchanged).is_err());
        tamma_brain_protocol::triage::check_receipt_fields_for_rework(
            "desktop-subtask",
            stage,
            &unchanged,
        )
        .expect(stage);
        assert!(
            tamma_brain_protocol::triage::check_receipt_fields_for_rework(
                "lite-triage",
                stage,
                &unchanged
            )
            .is_err()
        );
        assert!(
            tamma_brain_protocol::triage::check_receipt_fields_for_rework(
                "repo-hygiene",
                stage,
                &unchanged
            )
            .is_err()
        );
    }
    assert!(
        tamma_brain_protocol::triage::check_receipt_fields_for_rework(
            "desktop-subtask",
            "verify",
            &unchanged
        )
        .is_err()
    );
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

#[test]
fn canonical_roles_and_legacy_aliases_round_trip_and_triager_is_rejected() {
    use tamma_brain_protocol::v1::Role;

    let expected_canonical = [
        (Role::Orchestrator, "orchestrator"),
        (Role::ProductOwner, "product_owner"),
        (Role::Developer, "developer"),
        (Role::Devops, "devops"),
        (Role::Sre, "sre"),
        (Role::Tester, "tester"),
        (Role::Architect, "architect"),
        (Role::Reviewer, "reviewer"),
        (Role::Pentester, "pentester"),
        (Role::TechWriter, "tech_writer"),
        (Role::UxDesigner, "ux_designer"),
        (Role::Researcher, "researcher"),
        (Role::Dba, "dba"),
        (Role::ScrumMaster, "scrum_master"),
        (Role::Support, "support"),
    ];
    assert_eq!(Role::ALL_CANONICAL.len(), 15);
    for (role, wire) in expected_canonical {
        assert_eq!(role.as_str(), wire);
        assert!(!role.is_legacy());
        assert_eq!(role.canonical(), role);
        assert_eq!(serde_json::to_value(role).expect("ser"), json!(wire));
        assert_eq!(
            serde_json::from_value::<Role>(json!(wire)).expect("de"),
            role
        );
    }

    for (legacy, wire, canonical) in [
        (Role::Planner, "planner", Role::Architect),
        (Role::Implementer, "implementer", Role::Developer),
        (Role::Repairer, "repairer", Role::Developer),
    ] {
        assert_eq!(legacy.as_str(), wire);
        assert!(legacy.is_legacy());
        assert_eq!(legacy.canonical(), canonical);
        assert_eq!(serde_json::to_value(legacy).expect("ser"), json!(wire));
        assert_eq!(
            serde_json::from_value::<Role>(json!(wire)).expect("de"),
            legacy
        );
    }

    for bad in [
        "triager",
        "analyst",
        "security",
        "lead",
        "senior_developer",
        "chat",
        "writer",
        "debugger",
        "",
    ] {
        assert!(
            serde_json::from_value::<Role>(json!(bad)).is_err(),
            "role '{bad}' must be rejected"
        );
    }
}

#[test]
fn desktop_triage_v3_stages_and_executed_role_allowlist() {
    use tamma_brain_protocol::v1::Role;

    // Canonical v3 pentester + split review + split decide + legacy security alias.
    for stage in [
        PENTESTER_REVIEW_STAGE,
        LEGACY_SECURITY_REVIEW_STAGE,
        "split.review.product_owner",
        "split.review.tester",
        "split.review.pentester",
        "split.review.devops",
        "split.decide",
    ] {
        assert!(is_desktop_triage_review_stage(stage), "{stage}");
        let vote = step(json!({
            "status": "succeeded",
            "review_approved": true,
            "executed_role": "pentester"
        }));
        assert_eq!(vote.executed_role, Some(Role::Pentester));
        assert_eq!(
            serde_json::to_value(&vote).expect("ser")["executed_role"],
            json!("pentester")
        );
        check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, stage, &vote)
            .unwrap_or_else(|e| panic!("{stage}: {e}"));
        assert_eq!(
            allowed_receipt_fields(DESKTOP_TRIAGE_WORKFLOW_ID, stage),
            Some(ALLOWED_RECEIPT_FIELDS)
        );
    }

    // Bookkeeping stages must omit executed_role; AI stages preserve it.
    let with_role = step(json!({"status": "succeeded", "executed_role": "orchestrator"}));
    let without_role = step(json!({"status": "succeeded"}));
    assert!(serde_json::to_value(&without_role)
        .expect("ser")
        .get("executed_role")
        .is_none());

    for stage in TRIAGE_BOOKKEEPING_STAGES {
        assert!(is_triage_bookkeeping_stage(stage));
        check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, stage, &without_role).expect("no role");
        assert!(
            check_step_receipt(DESKTOP_TRIAGE_WORKFLOW_ID, stage, &with_role).is_err(),
            "bookkeeping stage {stage} must reject executed_role"
        );
        assert_eq!(
            allowed_receipt_fields(DESKTOP_TRIAGE_WORKFLOW_ID, stage),
            Some(TRIAGE_BOOKKEEPING_ALLOWED_RECEIPT_FIELDS)
        );
    }

    // Reject "triager" in executed_role.
    assert!(parse(json!({"status": "succeeded", "executed_role": "triager"})).is_err());
}

#[test]
fn lite_triage_allowlist_preserves_executed_role_on_ai_turns_and_omits_on_bookkeeping() {
    assert!(is_closed_vocabulary_workflow(LITE_TRIAGE_WORKFLOW_ID));
    assert!(answers_stay_local(LITE_TRIAGE_WORKFLOW_ID));

    let ai = step(json!({
        "status": "succeeded",
        "executed_role": "product_owner",
        "triage": {"kind": "feature", "priority": "p2", "automation": "auto", "split": false}
    }));
    let bookkeeping = step(json!({"status": "succeeded"}));
    let bookkeeping_with_role =
        step(json!({"status": "succeeded", "executed_role": "orchestrator"}));

    for stage in LITE_TRIAGE_STAGES {
        if is_triage_bookkeeping_stage(stage) {
            check_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, stage, &bookkeeping)
                .unwrap_or_else(|e| panic!("{stage}: {e}"));
            assert!(
                check_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, stage, &bookkeeping_with_role)
                    .is_err(),
                "{stage} must reject executed_role"
            );
            assert_eq!(
                allowed_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, stage),
                Some(TRIAGE_BOOKKEEPING_ALLOWED_RECEIPT_FIELDS)
            );
        } else {
            check_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, stage, &ai)
                .unwrap_or_else(|e| panic!("{stage}: {e}"));
            assert_eq!(
                allowed_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, stage),
                Some(LITE_TRIAGE_ALLOWED_RECEIPT_FIELDS)
            );
        }
    }

    // Full-only stages are rejected on lite-triage.
    for full_only in [
        "triage.context",
        "decision.review.developer",
        "decision.review.pentester",
        "decision.review.security",
        "split.decompose",
        "split.review.product_owner",
        "split.decide",
        "split.create",
    ] {
        assert!(
            check_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, full_only, &ai).is_err(),
            "lite-triage must reject full-only stage {full_only}"
        );
        assert_eq!(
            allowed_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, full_only),
            None
        );
    }

    // Free text never crosses on lite-triage.
    let noted = step(json!({"status": "succeeded", "notes": "private issue body"}));
    assert!(check_receipt_fields(LITE_TRIAGE_WORKFLOW_ID, "decision.draft", &noted).is_err());
}

#[test]
fn directive_optional_review_vote_output_schema_and_labels_round_trip() {
    use tamma_brain_protocol::{
        internal::InternalStep,
        v1::{ModelTier, Role, StepDirective},
    };

    let internal = InternalStep {
        stage_id: PENTESTER_REVIEW_STAGE.into(),
        role: Role::Pentester,
        recommended_tier: ModelTier::Frontier,
        brief: "review".into(),
        acceptance_checks: vec!["review_approved reported".into()],
        exact_calls: vec![],
        max_retries: 2,
        output_schema: Some(REVIEW_VOTE_OUTPUT_SCHEMA.into()),
        review_vote: Some(true),
        labels: None,
        reads_stages: None,
        extras: Default::default(),
    };
    let wire = serde_json::to_value(&internal).expect("ser");
    assert_eq!(wire["role"], "pentester");
    assert_eq!(wire["output_schema"], "review_vote");
    assert_eq!(wire["review_vote"], true);
    assert!(wire.get("labels").is_none());
    assert_eq!(
        serde_json::from_value::<InternalStep>(wire).expect("de"),
        internal
    );

    let labels_step = StepDirective {
        step_id: "stp_1".into(),
        step_seq: 1,
        stage_id: "labels.write".into(),
        pack_version: "reference@1.2.0".into(),
        workflow_version: "1.0.0".into(),
        role: Role::Orchestrator,
        recommended_tier: ModelTier::Fast,
        compiled_brief: "write labels".into(),
        acceptance_checks: vec!["labels written".into()],
        exact_calls: vec![],
        max_retries: 2,
        directive_hash: "0".repeat(64),
        expires_at_ms: 1000,
        watermark_id: "wm_1".into(),
        output_schema: None,
        review_vote: None,
        labels: Some(vec![
            "tamma:feature".into(),
            "tamma:p2".into(),
            "tamma:auto".into(),
        ]),
        reads_stages: None,
        extras: Default::default(),
    };
    let wire = serde_json::to_value(&labels_step).expect("ser");
    assert!(wire.get("output_schema").is_none());
    assert!(wire.get("review_vote").is_none());
    assert_eq!(
        wire["labels"],
        json!(["tamma:feature", "tamma:p2", "tamma:auto"])
    );
    assert_eq!(
        serde_json::from_value::<StepDirective>(wire).expect("de"),
        labels_step
    );

    // Every label computed by labels_for_decision is in ALLOWED_TAMMA_LABELS.
    let t = TriageReceipt {
        clarity: None,
        kind: Some(TriageKind::BackendBug),
        priority: Some(TriagePriority::P1),
        automation: Some(TriageAutomation::Auto),
        split: Some(false),
        child_count: None,
        cause_unknown: Some(true),
    };
    let labels = labels_for_decision(&t).expect("labels");
    assert_eq!(
        labels,
        vec![
            "tamma:backend-bug",
            "tamma:p1",
            "tamma:auto",
            "tamma:cause-unknown"
        ]
    );
    assert!(labels.iter().all(|l| is_allowed_tamma_label(l)));
}

#[test]
fn answer_may_cross_allows_only_debug_retry_direction_document_hash() {
    let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let exact = format!("direction document sha256:{hex64}");

    // The one exception: desktop-debug + choice "retry", in any case as the
    // cell reads it, + exact hash marker.
    for retry in ["retry", "RETRY", " retry "] {
        assert!(
            answer_may_cross(DESKTOP_DEBUG_WORKFLOW_ID, Some(retry), &exact),
            "choice {retry:?} must cross"
        );
    }

    // Other choices or missing choice on desktop-debug drop even the exact string.
    for other_choice in [
        None,
        Some("abort"),
        Some("escalate"),
        Some("no_repro"),
        Some("retry-now"),
    ] {
        assert!(
            !answer_may_cross(DESKTOP_DEBUG_WORKFLOW_ID, other_choice, &exact),
            "choice {other_choice:?} must drop"
        );
    }

    // Near misses on desktop-debug + "retry" are all dropped.
    let near_misses = [
        format!("Direction document sha256:{hex64}"),
        format!("direction document SHA256:{hex64}"),
        format!("direction document sha256:{}", hex64.to_ascii_uppercase()),
        format!(" direction document sha256:{hex64}"),
        format!("direction document sha256:{hex64} "),
        format!("direction document sha256:{hex64}\n"),
        format!("direction  document sha256:{hex64}"),
        format!("direction document sha256: {hex64}"),
        format!("see direction document sha256:{hex64}"),
        format!("direction document sha256:{hex64} please"),
        format!("direction document sha256:{}", &hex64[..63]),
        format!("direction document sha256:{hex64}0"),
        format!("direction document sha256:{}g", &hex64[..63]),
        "ordinary person note".to_string(),
        String::new(),
    ];
    for miss in &near_misses {
        assert!(
            !answer_may_cross(DESKTOP_DEBUG_WORKFLOW_ID, Some("retry"), miss),
            "near miss must drop: {miss:?}"
        );
    }

    // Other local-answer workflows still drop even the exact string on "retry".
    for wf in [
        DESKTOP_REQUIREMENTS_WORKFLOW_ID,
        DESKTOP_TRIAGE_WORKFLOW_ID,
        LITE_TRIAGE_WORKFLOW_ID,
    ] {
        assert!(answers_stay_local(wf));
        assert!(
            !answer_may_cross(wf, Some("retry"), &exact),
            "{wf} must still drop answer"
        );
    }

    // Non-local workflows (coding, cycle, etc.) are unchanged.
    for wf in [
        DESKTOP_CODING_WORKFLOW_ID,
        "desktop-issue-cycle",
        "single-issue-cycle",
    ] {
        assert!(!answers_stay_local(wf));
        assert!(answer_may_cross(wf, Some("retry"), "keep this note"));
        assert!(answer_may_cross(wf, Some("abort"), "keep this note"));
        assert!(answer_may_cross(wf, None, "keep this note"));
    }
}
