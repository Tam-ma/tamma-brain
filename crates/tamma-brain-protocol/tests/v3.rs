//! Protocol v3 wire contract (D14-1) and canonical roles (D15-1 / D15-2).

use serde_json::{json, Value};
use tamma_brain_protocol::{
    repo_hygiene::{check_nested_hygiene, RepoOutcome, RepoStepId, RepoWorkflowId},
    triage::{check_receipt_fields, DESKTOP_TRIAGE_STAGES, NEW_PROJECT_WORKFLOW_ID},
    v1::*,
};

fn ctx() -> Value {
    json!({"device_id": "dev-1", "thread_id": "thread-1", "project_id": "proj-1", "origin": "chat"})
}

fn pull_facts() -> Value {
    json!({
        "source": "live_pull", "commits_received": 3, "files_changed": 7,
        "ignore_files_changed": false, "hygiene_relevant_files_changed": true,
        "tracked_files_added": true, "hygiene_seq": 42
    })
}

fn fire(v: Value) -> FireTriggerRequest {
    serde_json::from_value(v).expect("fire trigger request")
}

// ---------------------------------------------------------------------------
// Roles (D15-1 / D15-2)
// ---------------------------------------------------------------------------

#[test]
fn all_fifteen_canonical_roles_round_trip() {
    let names = [
        "orchestrator",
        "product_owner",
        "developer",
        "devops",
        "sre",
        "tester",
        "architect",
        "reviewer",
        "pentester",
        "tech_writer",
        "ux_designer",
        "researcher",
        "dba",
        "scrum_master",
        "support",
    ];
    assert_eq!(Role::CANONICAL_ROLES.len(), 15);
    for (name, role) in names.iter().zip(Role::CANONICAL_ROLES) {
        let parsed: Role = serde_json::from_value(json!(name)).expect(name);
        assert_eq!(parsed, role);
        assert!(role.is_canonical());
        assert_eq!(role.as_str(), *name);
        assert_eq!(serde_json::to_value(role).expect("ser"), json!(name));
    }
}

#[test]
fn legacy_roles_map_to_canonical_and_triager_is_rejected() {
    for (legacy, canonical) in [
        ("security", Role::Pentester),
        ("analyst", Role::ProductOwner),
        ("debugger", Role::Developer),
        ("senior_developer", Role::Developer),
        ("chat", Role::Orchestrator),
        ("writer", Role::TechWriter),
    ] {
        let r: Role = serde_json::from_value(json!(legacy)).expect(legacy);
        assert_eq!(r, canonical, "{legacy}");
    }
    // Wire roles still used by signed reference packs and v1/v2 clients.
    for (legacy, canonical) in [
        ("planner", Role::Architect),
        ("implementer", Role::Developer),
        ("repairer", Role::Developer),
    ] {
        let r: Role = serde_json::from_value(json!(legacy)).expect(legacy);
        assert!(!r.is_canonical());
        assert_eq!(r.canonical(), canonical);
        assert_eq!(serde_json::to_value(r).expect("ser"), json!(legacy));
    }
    for bad in ["triager", "lead", "Developer", "", "root"] {
        assert!(serde_json::from_value::<Role>(json!(bad)).is_err(), "{bad}");
    }
    // An active directive carrying `triager` is refused.
    let call =
        json!({"type": "provider_turn", "role": "triager", "tier": "fast", "allowed_tools": []});
    assert!(serde_json::from_value::<ExactCall>(call).is_err());
}

#[test]
fn executed_role_round_trips_and_is_omitted_on_bookkeeping_steps() {
    let r: StepReceipt =
        serde_json::from_value(json!({"status": "succeeded", "executed_role": "pentester"}))
            .expect("receipt");
    assert_eq!(r.executed_role, Some(Role::Pentester));
    assert_eq!(
        serde_json::to_value(&r).expect("ser")["executed_role"],
        "pentester"
    );
    let bookkeeping: StepReceipt =
        serde_json::from_value(json!({"status": "succeeded"})).expect("receipt");
    assert_eq!(bookkeeping.executed_role, None);
    assert!(serde_json::to_value(&bookkeeping)
        .expect("ser")
        .get("executed_role")
        .is_none());
    assert!(serde_json::from_value::<StepReceipt>(
        json!({"status": "succeeded", "executed_role": "triager"})
    )
    .is_err());
}

#[test]
fn pentester_review_stage_is_accepted_with_legacy_security_alias() {
    assert!(DESKTOP_TRIAGE_STAGES.contains(&"decision.review.pentester"));
    assert!(DESKTOP_TRIAGE_STAGES.contains(&"decision.review.security"));
    let r: StepReceipt = serde_json::from_value(json!({
        "status": "succeeded", "review_approved": true, "executed_role": "pentester"
    }))
    .expect("receipt");
    for stage in ["decision.review.pentester", "decision.review.security"] {
        assert_eq!(check_receipt_fields("desktop-triage", stage, &r), Ok(()));
    }
    assert!(check_receipt_fields("desktop-triage", "decision.review.triager", &r).is_err());
}

#[test]
fn review_vote_and_output_schema_ride_on_step_directive() {
    let d: StepDirective = serde_json::from_value(json!({
        "step_id": "s1", "step_seq": 2, "stage_id": "decision.review.tester",
        "pack_version": "elsa@1", "workflow_version": "desktop-triage@1",
        "role": "tester", "recommended_tier": "balanced", "compiled_brief": "b",
        "acceptance_checks": [], "exact_calls": [], "max_retries": 0,
        "directive_hash": "h", "expires_at_ms": 0, "watermark_id": "w",
        "review_vote": true, "output_schema": "triage-vote.v1"
    }))
    .expect("directive");
    assert_eq!(d.review_vote, Some(true));
    assert_eq!(d.output_schema.as_deref(), Some("triage-vote.v1"));
}

// ---------------------------------------------------------------------------
// Triggers (D14-1)
// ---------------------------------------------------------------------------

#[test]
fn fire_trigger_requires_client_request_id() {
    let missing = json!({"trigger": "project_added", "run_context": ctx()});
    assert!(serde_json::from_value::<FireTriggerRequest>(missing).is_err());
    for empty in ["", "   "] {
        let r = fire(
            json!({"trigger": "project_added", "run_context": ctx(), "client_request_id": empty}),
        );
        assert!(r.validate().is_err(), "{empty:?}");
    }
    let ok =
        fire(json!({"trigger": "project_added", "run_context": ctx(), "client_request_id": "c-1"}));
    assert_eq!(ok.validate(), Ok(()));
}

#[test]
fn pull_facts_are_required_iff_repo_pulled() {
    let missing =
        fire(json!({"trigger": "repo_pulled", "run_context": ctx(), "client_request_id": "c-1"}));
    assert!(missing.validate().is_err());
    let ok = fire(json!({"trigger": "repo_pulled", "run_context": ctx(),
        "client_request_id": "c-1", "pull_facts": pull_facts()}));
    assert_eq!(ok.validate(), Ok(()));
    for trigger in [
        "project_added",
        "project_opened",
        "project_removed",
        "issue_queued",
        "manual_project_check",
        "queued_work_ready",
    ] {
        let extra = fire(json!({"trigger": trigger, "run_context": ctx(),
            "client_request_id": "c-1", "pull_facts": pull_facts()}));
        assert!(extra.validate().is_err(), "{trigger}");
        let plain =
            fire(json!({"trigger": trigger, "run_context": ctx(), "client_request_id": "c-1"}));
        assert_eq!(plain.validate(), Ok(()), "{trigger}");
    }
}

#[test]
fn pull_facts_are_closed_and_need_an_explicit_source() {
    let mut extra = pull_facts();
    extra["path"] = json!("secrets/.env");
    assert!(serde_json::from_value::<PullFacts>(extra).is_err());
    let mut no_source = pull_facts();
    no_source.as_object_mut().expect("obj").remove("source");
    assert!(serde_json::from_value::<PullFacts>(no_source).is_err());
    let mut no_seq = pull_facts();
    no_seq.as_object_mut().expect("obj").remove("hygiene_seq");
    assert!(serde_json::from_value::<PullFacts>(no_seq).is_err());
    let p: PullFacts = serde_json::from_value(pull_facts()).expect("pull facts");
    assert_eq!(p.source, PullSource::LivePull);
    assert_eq!(p.hygiene_seq, 42);
    assert_eq!(serde_json::to_value(&p).expect("ser"), pull_facts());
}

#[test]
fn trigger_decision_and_pending_shapes() {
    let d = TriggerDecision::NoOp {
        reason_code: "stopped_interruption_open".into(),
        narration: None,
    };
    assert_eq!(
        serde_json::to_value(&d).expect("ser"),
        json!({"kind": "no_op", "body": {"reason_code": "stopped_interruption_open"}})
    );
    let due: DueTrigger = serde_json::from_value(json!({
        "kind": "pull_hygiene_follow_up", "trigger_fire_id": "tf-1", "project_id": "proj-1",
        "workflow_id": "repo-hygiene", "narration": {"label": "Hygiene", "message": "Checking again."}
    }))
    .expect("due");
    assert_eq!(due.queue_id, None);
    assert_eq!(due.narration.importance, ImportanceLevel::Normal);
    let cancel: CancelRunRequest =
        serde_json::from_value(json!({"run_token": "t", "stopped_hygiene_seq": 9}))
            .expect("cancel");
    assert_eq!(cancel.stopped_hygiene_seq, Some(9));
}

// ---------------------------------------------------------------------------
// autonomy_dial: strictly 0..=100, never clamped
// ---------------------------------------------------------------------------

#[test]
fn autonomy_dial_rejects_101_to_255_without_clamping() {
    for ok in [0u8, 30, 75, 100] {
        let facts = ClientStartFacts {
            autonomy_dial: Some(ok),
            ..Default::default()
        };
        assert_eq!(facts.validate(), Ok(()), "{ok}");
        let r: StepReceipt =
            serde_json::from_value(json!({"status": "succeeded", "autonomy_dial": ok}))
                .expect("receipt");
        assert_eq!(check_receipt_fields("desktop-coding", "green", &r), Ok(()));
        assert_eq!(r.autonomy_dial, Some(ok));
    }
    for bad in [101u8, 150, 255] {
        let facts = ClientStartFacts {
            autonomy_dial: Some(bad),
            ..Default::default()
        };
        assert!(facts.validate().is_err(), "{bad}");
        let r: StepReceipt =
            serde_json::from_value(json!({"status": "succeeded", "autonomy_dial": bad}))
                .expect("receipt");
        assert!(check_receipt_fields("desktop-coding", "green", &r).is_err());
        // Not clamped: the value is left as sent for the 400 to report.
        assert_eq!(r.autonomy_dial, Some(bad));
        let f = fire(json!({"trigger": "project_opened", "run_context": ctx(),
            "client_request_id": "c-1", "client_facts": {"autonomy_dial": bad}}));
        assert!(f.validate().is_err(), "{bad}");
    }
    assert!(serde_json::from_value::<ClientStartFacts>(json!({"autonomy_dial": 256})).is_err());
}

#[test]
fn client_facts_are_closed() {
    assert!(serde_json::from_value::<ClientStartFacts>(json!({"request_text": "x"})).is_err());
    assert!(serde_json::from_value::<ProjectFacts>(json!({"repo_path": "/home/me"})).is_err());
    let start: StartRunRequest = serde_json::from_value(json!({
        "workflow_id": "auto", "issue": {"title": "t", "body": "b", "labels": []},
        "protocol_version": "v3", "capabilities": ["full_v3"],
        "client_facts": {"caller_kind": "person", "autonomy_dial": 75,
            "provider_offers": [{"provider": "p", "models": [{"model_id": "m", "tier": "fast", "cost_weight": 0.5}]}]}
    }))
    .expect("start");
    assert_eq!(
        start.client_facts.as_ref().and_then(|f| f.caller_kind),
        Some(CallerKind::Person)
    );
    assert_eq!(
        start.client_facts.as_ref().map(|f| f.validate()),
        Some(Ok(()))
    );
}

// ---------------------------------------------------------------------------
// Directives, waits, privacy
// ---------------------------------------------------------------------------

#[test]
fn importance_defaults_to_normal() {
    assert_eq!(ImportanceLevel::default(), ImportanceLevel::Normal);
    let n: NarrationCue =
        serde_json::from_value(json!({"label": "L", "message": "M"})).expect("cue");
    assert_eq!(n.importance, ImportanceLevel::Normal);
}

#[test]
fn v3_exact_calls_round_trip_and_stay_closed() {
    for call in [
        json!({"type": "project_probe", "probes": ["git_status", "check_discovery"]}),
        json!({"type": "hygiene_action", "action": "propose"}),
        json!({"type": "done_facts", "checks": ["tests", "lint"]}),
        json!({"type": "tracker_action", "action": "close_issue"}),
        json!({"type": "git_action", "action_key": "create_worktree", "base_ref": "main", "allow_detached": false}),
        json!({"type": "verify_gate", "gate_id": "ci", "required_checks": ["tests"],
            "checks": [{"check_id": "tests", "source": "manifest_discovered", "required": true, "timeout_ms": 60000}]}),
        json!({"type": "provider_turn", "role": "developer", "tier": "balanced", "allowed_tools": [], "timeout_ms": 1000}),
    ] {
        let parsed: ExactCall = serde_json::from_value(call.clone()).expect("exact call");
        assert_eq!(serde_json::to_value(&parsed).expect("ser"), call);
    }
    // Pre-v3 shapes are unchanged on the wire.
    let legacy = json!({"type": "git_action", "action_key": "push"});
    let parsed: ExactCall = serde_json::from_value(legacy.clone()).expect("legacy");
    assert_eq!(serde_json::to_value(&parsed).expect("ser"), legacy);
    assert!(serde_json::from_value::<ExactCall>(
        json!({"type": "hygiene_action", "action": "rm_rf"})
    )
    .is_err());
}

#[test]
fn start_response_may_carry_a_preflight_wait_without_a_directive() {
    let r: StartRunResponse = serde_json::from_value(json!({
        "protocol_version": "v3", "run_id": "r", "workflow_id": "new-project",
        "pack_version": "p", "workflow_version": "w", "run_token": "t",
        "decision": {"kind": "await_human", "body": {
            "wait_id": "w1", "step_seq": 1, "stage_id": "preflight", "kind": "plan_decision",
            "question": "Which test command?", "options": [], "expires_at_ms": 0,
            "answer_stays_local": true, "allow_auto_answer": true,
            "insistence": {"level": "important", "why": "w", "risk_summary": "r"}
        }}
    }))
    .expect("start response");
    assert!(r.directive.is_none());
    let Some(Decision::AwaitHuman(w)) = r.decision else {
        panic!("await_human");
    };
    assert!(w.answer_stays_local && w.allow_auto_answer);
    assert_eq!(
        w.insistence.map(|i| i.level),
        Some(ImportanceLevel::Important)
    );
}

#[test]
fn intervene_instruction_is_never_debug_printed() {
    let r = InterveneRequest {
        run_token: "secret-token".into(),
        kind: InterventionKind::Steer,
        instruction: "my private plan".into(),
        client_request_id: Some("c-1".into()),
    };
    let dbg = format!("{r:?}");
    assert!(
        !dbg.contains("my private plan") && !dbg.contains("secret-token"),
        "{dbg}"
    );
    assert!(serde_json::from_value::<InterveneRequest>(
        json!({"run_token": "t", "kind": "skip_step", "instruction": "", "extra": 1})
    )
    .is_err());
}

// ---------------------------------------------------------------------------
// Nested hygiene for new-project
// ---------------------------------------------------------------------------

const RUN: &str = "0190f5b2-7c1a-7d3e-9a4b-1c2d3e4f5a6b";

fn nested(step: &str, outcome: &str) -> Value {
    json!({"workflow_id": "repo-hygiene", "run_id": RUN, "step_id": step, "outcome": outcome,
        "counts": {"secret": 0, "generated": 1, "local": 0}, "rules_added": 1, "files_untracked": 0})
}

fn receipt(v: Value) -> StepReceipt {
    serde_json::from_value(v).expect("receipt")
}

#[test]
fn proposal_changed_is_an_apply_outcome() {
    assert!(RepoStepId::Apply
        .outcomes()
        .contains(&RepoOutcome::ProposalChanged));
    assert_eq!(
        serde_json::to_value(RepoOutcome::ProposalChanged).expect("ser"),
        "proposal-changed"
    );
    assert!(RepoWorkflowId::RepoHygiene.accepts(RepoStepId::Apply, RepoOutcome::ProposalChanged));
    assert!(!RepoWorkflowId::RepoHygiene.accepts(RepoStepId::Propose, RepoOutcome::ProposalChanged));
}

#[test]
fn new_project_nested_hygiene_is_checked_per_stage() {
    let wf = NEW_PROJECT_WORKFLOW_ID;
    for (stage, step, outcome) in [
        ("hygiene_scan", "hygiene-check", "gaps-found"),
        ("hygiene_propose", "propose", "proposed"),
        ("hygiene_apply", "apply", "applied"),
        ("hygiene_apply", "apply", "proposal-changed"),
    ] {
        let r = receipt(json!({"status": "succeeded", "hygiene": nested(step, outcome)}));
        assert_eq!(
            check_nested_hygiene(wf, stage, &r),
            Ok(()),
            "{stage} {outcome}"
        );
        assert_eq!(
            check_receipt_fields(wf, stage, &r),
            Ok(()),
            "{stage} {outcome}"
        );
    }
    // Wrong step for the stage, or an outcome the step does not have.
    let r = receipt(json!({"status": "succeeded", "hygiene": nested("apply", "applied")}));
    assert!(check_nested_hygiene(wf, "hygiene_scan", &r).is_err());
    // An outcome the step does not have is refused when the receipt is read.
    assert!(serde_json::from_value::<StepReceipt>(
        json!({"status": "succeeded", "hygiene": nested("propose", "applied")})
    )
    .is_err());
    // Missing nested receipt on a non-failed hygiene stage.
    let r = receipt(json!({"status": "succeeded"}));
    assert!(check_nested_hygiene(wf, "hygiene_apply", &r).is_err());
    // Status-only failure is accepted on every hygiene stage.
    let failed = receipt(json!({"status": "failed"}));
    for stage in ["hygiene_scan", "hygiene_propose", "hygiene_apply"] {
        assert_eq!(check_receipt_fields(wf, stage, &failed), Ok(()), "{stage}");
    }
    // Top-level hygiene fields stay refused on new-project.
    let top = receipt(json!({"status": "failed", "outcome": "failed"}));
    assert!(check_receipt_fields(wf, "hygiene_apply", &top).is_err());
    // Nested hygiene on any other workflow or stage is refused.
    let r = receipt(json!({"status": "succeeded", "hygiene": nested("apply", "applied")}));
    assert!(check_receipt_fields(wf, "probe", &r).is_err());
    assert!(check_receipt_fields("repo-hygiene", "apply", &r).is_err());
    assert!(check_receipt_fields("desktop-coding", "green", &r).is_err());
    // A wf- prefixed run id is not a RepoRunId.
    let mut bad = nested("apply", "applied");
    bad["run_id"] = json!(format!("wf-{RUN}"));
    assert!(
        serde_json::from_value::<StepReceipt>(json!({"status": "succeeded", "hygiene": bad}))
            .is_err()
    );
}

#[test]
fn receipt_reason_and_event_kind_constants() {
    assert_eq!(
        receipt_reasons::VERIFY_GATE_PIN_BROKEN,
        "verify_gate.pin_broken"
    );
    assert_eq!(
        receipt_reasons::VERIFY_GATE_CONFINEMENT_FAILED,
        "verify_gate.confinement_failed"
    );
    assert_eq!(event_kind::STEP_SKIPPED, "step.skipped");
    assert_eq!(event_kind::INTERVENTION_APPLIED, "intervention.applied");
    assert_eq!(paths::TRIGGERS_FIRE, "/v1/triggers/fire");
    assert_eq!(paths::TRIGGERS_PENDING, "/v1/triggers/pending");
    assert_eq!(paths::INTERVENE, "/v1/workflows/intervene");
    assert_eq!(capabilities::FULL_V3, "full_v3");
    assert_eq!(PROTOCOL_VERSION_V3, "v3");
}
