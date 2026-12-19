use std::sync::Arc;

use tamma_brain_protocol::{
    ActionOutcome, AnsweredBy, ChildRunSummary, DocumentKind, DocumentSummary, ExactCall,
    ModelOffer, ProviderOffer, ReceiptStatus, RespondRequest, ResumeState,
};

use super::*;
use crate::pack::{CompiledPack, REFERENCE_PACK_JSON};

const NOW: u64 = 1_800_000_000_000;

fn engine() -> Engine {
    let reg = Arc::new(PlaybookRegistry::reference_default(NOW).expect("pack"));
    Engine::new(reg, TokenCodec::generate(1), Watermarker::generate())
}

fn auth() -> AuthContext {
    AuthContext {
        tenant_id: "tenant-a".into(),
        seat_id: "seat-1".into(),
        device_id: "dev-1".into(),
        pool: tamma_brain_protocol::CellPool::Desktop,
        seat_tier: tamma_brain_protocol::SeatTier::Pro,
        test_seat: false,
    }
}

fn issue() -> IssueContext {
    IssueContext {
        title: "Login fails with emoji passwords".into(),
        summary: "Users with emoji in passwords get a 500 from `POST /login`.\nExpected: login succeeds.\n- reproducible on staging".into(),
        labels: vec!["bug".into()],
        language: Some("rust".into()),
    }
}

fn doc(kind: DocumentKind, summary: &str) -> DocumentSummary {
    DocumentSummary {
        kind,
        sha256: hex::encode(sha256(&[summary.as_bytes()])),
        byte_len: summary.len() as u64,
        summary: summary.into(),
    }
}

fn ok(kinds: &[DocumentKind]) -> StepReceipt {
    StepReceipt {
        acceptance: None,
        review_issues: None,
        coding: None,
        debug: None,
        requirements: None,
        status: ReceiptStatus::Succeeded,
        documents: kinds.iter().map(|k| doc(*k, "done")).collect(),
        tests_passed: Some(true),
        lint_passed: Some(true),
        review_approved: Some(true),
        notes: None,
        child_summaries: vec![],
        action_outcome: None,
        action_key: None,
        outcome: None,
        counts: None,
        rules_added: None,
        files_untracked: None,
        triage: None,
        changed: None,
        project_facts: None,
        check_facts: None,
        check_results: None,
        done_checks: None,
        premerge_facts: None,
        hygiene: None,
        review_verdict: None,
        unsupported_tools: None,
        interrupted: None,
        timed_out: None,
        attempts_used: None,
        autonomy_dial: None,
        executed_role: None,
    }
}

/// Deliver-stage receipt reporting `outcome` for `action_key`.
fn act(action_key: &str, outcome: ActionOutcome) -> StepReceipt {
    StepReceipt {
        action_key: Some(action_key.into()),
        action_outcome: Some(outcome),
        ..ok(&[])
    }
}

fn failed() -> StepReceipt {
    StepReceipt {
        acceptance: None,
        review_issues: None,
        coding: None,
        debug: None,
        requirements: None,
        status: ReceiptStatus::Failed,
        documents: vec![doc(
            DocumentKind::TestReport,
            "2 tests failing in auth::login",
        )],
        tests_passed: Some(false),
        lint_passed: Some(true),
        review_approved: None,
        notes: None,
        child_summaries: vec![],
        action_outcome: None,
        action_key: None,
        outcome: None,
        counts: None,
        rules_added: None,
        files_untracked: None,
        triage: None,
        changed: None,
        project_facts: None,
        check_facts: None,
        check_results: None,
        done_checks: None,
        premerge_facts: None,
        hygiene: None,
        review_verdict: None,
        unsupported_tools: None,
        interrupted: None,
        timed_out: None,
        attempts_used: None,
        autonomy_dial: None,
        executed_role: None,
    }
}

struct Run {
    sealed: String,
    seq: u32,
    stage: String,
}

fn start(e: &Engine, workflow: &str) -> (Run, StartRunResponse) {
    start_with(e, workflow, None)
}

fn start_with(
    e: &Engine,
    workflow: &str,
    protocol_version: Option<&str>,
) -> (Run, StartRunResponse) {
    let resp = e
        .start_run(
            &auth(),
            &StartRunRequest {
                capabilities: None,
                run_context: None,
                workflow_id: workflow.into(),
                issue: issue(),
                client_request_id: None,
                protocol_version: protocol_version.map(str::to_string),
                client_facts: None,
            },
            NOW,
        )
        .expect("start");
    (
        Run {
            sealed: resp.run_token.clone(),
            seq: resp.directive.as_ref().expect("directive").step_seq,
            stage: resp.directive.as_ref().expect("directive").stage_id.clone(),
        },
        resp,
    )
}

fn step(e: &Engine, run: &mut Run, receipt: StepReceipt) -> Decision {
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt,
    };
    let out = e.advance(claims, &req, NOW + 1).expect("advance");
    run.sealed = out.response.run_token.clone();
    match &out.response.decision {
        Decision::Execute(d) => {
            run.seq = d.step_seq;
            run.stage = d.stage_id.clone();
        }
        Decision::SpawnSubWorkflows(s) => {
            run.seq = s.step_seq;
            run.stage = s.stage_id.clone();
        }
        _ => {}
    }
    out.response.decision
}

/// Decision kind only (never Debug-format decisions: they carry run tokens).
fn kind(d: &Decision) -> &'static str {
    match d {
        Decision::Execute(_) => "execute",
        Decision::Complete(_) => "complete",
        Decision::Escalate(_) => "escalate",
        Decision::Halt(_) => "halt",
        Decision::SpawnSubWorkflows(_) => "spawn_sub_workflows",
        Decision::AwaitHuman(_) => "await_human",
    }
}

fn stage_of(d: &Decision) -> &str {
    match d {
        Decision::Execute(x) => &x.stage_id,
        other => panic!("expected execute, got {}", kind(other)),
    }
}

#[test]
fn happy_path_through_all_stages() {
    let e = engine();
    // A v1 client (no protocol_version) is pinned to reference@1.0.0, the
    // newest pack whose workflow supports v1, and completes there.
    let (mut run, resp) = start(&e, "issue-to-pr");
    assert_eq!(resp.protocol_version, "v1");
    assert_eq!(
        resp.directive.as_ref().expect("directive").stage_id,
        "clarify"
    );
    assert_eq!(resp.pack_version, "reference@1.0.0");
    assert_eq!(resp.workflow_version, "1.0.0");
    use DocumentKind::*;
    // Planner emits canonical Plan (and Summary alias also works on 1.0.0).
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "plan");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "implement");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "verify");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");
    match step(&e, &mut run, ok(&[Review])) {
        Decision::Complete(s) => {
            assert_eq!(s.steps_executed, 5);
            assert_eq!(s.receipt_chain_hash.len(), 64);
            assert!(s.parent_run_id.is_none());
            // v1 summaries carry no outcome field.
            assert_eq!(s.outcome, None);
        }
        other => panic!("expected complete: {}", kind(&other)),
    }
    // Terminal token cannot be advanced.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 2).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: claims.step_seq,
        stage_id: "review".into(),
        receipt: ok(&[Review]),
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 2),
        Err(CoreError::Conflict(_))
    ));
}

#[test]
fn repair_loop_and_review_revise_loop() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    // verify fails → repair → verify
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "repair");
    let d = step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&d), "verify");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");
    // review requests changes → back to implement
    let mut rev = ok(&[Review]);
    rev.review_approved = Some(false);
    assert_eq!(stage_of(&step(&e, &mut run, rev)), "implement");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(claims.loop_count, 2);
}

#[test]
fn missing_requirements_retry_until_satisfied() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    // plan without plan document: keeps retrying past legacy max_retries until satisfied.
    for attempt in 2..=6 {
        let d = step(&e, &mut run, ok(&[Summary]));
        match &d {
            Decision::Execute(x) => {
                assert_eq!(x.stage_id, "plan");
                assert!(
                    x.compiled_brief.contains(&format!("Attempt {attempt}\n")),
                    "{}",
                    x.compiled_brief
                );
            }
            other => panic!("{}", kind(other)),
        }
    }
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "implement");
}

#[test]
fn repair_loops_continue_past_legacy_loop_budget() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    // verify ↔ repair ping-pong: continues past 4+ backward edges until tests pass.
    for _ in 0..8 {
        assert_eq!(stage_of(&step(&e, &mut run, failed())), "repair");
        assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "verify");
    }
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(claims.loop_count, 8);
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");
    assert!(matches!(
        step(&e, &mut run, ok(&[Review])),
        Decision::Complete(_)
    ));
}

#[test]
fn blocked_escalates_immediately() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    let mut r = ok(&[]);
    r.status = ReceiptStatus::Blocked;
    assert!(matches!(step(&e, &mut run, r), Decision::Escalate(x) if x.reason_code == "blocked"));
}

#[test]
fn out_of_order_and_binding_rejected() {
    let e = engine();
    let (run, _) = start(&e, "issue-to-pr");
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let mut req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq + 1,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Summary]),
    };
    assert!(matches!(
        e.advance(claims.clone(), &req, NOW),
        Err(CoreError::StaleStep)
    ));
    req.step_seq = run.seq;
    req.stage_id = "review".into();
    assert!(matches!(
        e.advance(claims, &req, NOW),
        Err(CoreError::StaleStep)
    ));

    let mut other = auth();
    other.device_id = "dev-2".into();
    assert!(matches!(
        e.open_bound(&other, &run.sealed, NOW),
        Err(CoreError::Forbidden(_))
    ));
    let mut other = auth();
    other.seat_id = "seat-2".into();
    assert!(e.open_bound(&other, &run.sealed, NOW).is_err());
}

#[test]
fn brief_is_compiled_watermarked_and_leaks_nothing() {
    let e = engine();
    let (_, resp) = start(&e, "issue-to-pr");
    let brief = &resp.directive.as_ref().expect("directive").compiled_brief;
    assert!(!brief.contains("{{") && !brief.contains("}}"));
    for other_stage in ["plan", "implement", "verify", "repair", "review"] {
        assert!(
            !brief.contains(&format!("\"{other_stage}\"")),
            "no stage ids"
        );
    }
    for leak in [
        "pass_at",
        "revise_at",
        "on_pass",
        "on_fail",
        "goto",
        "max_loops",
        "0.7",
    ] {
        assert!(!brief.contains(leak), "brief leaked {leak}");
    }
    assert!(brief.contains("Login fails with emoji passwords"));
    let who = e.watermarker().attribute(brief).expect("attributed");
    assert_eq!(
        (who.tenant_id.as_str(), who.seat_id.as_str()),
        ("tenant-a", "seat-1")
    );
    assert_eq!(
        who.step_id,
        resp.directive.as_ref().expect("directive").step_id
    );
    assert_eq!(
        who.watermark_id,
        resp.directive.as_ref().expect("directive").watermark_id
    );
}

#[test]
fn directives_carry_exact_calls() {
    let e = engine();
    let (mut run, resp) = start(&e, "issue-to-pr");
    // Synthesised default for an un-authored stage.
    assert!(matches!(
        resp.directive
            .as_ref()
            .expect("directive")
            .exact_calls
            .as_slice(),
        [ExactCall::ProviderTurn {
            role: Role::Planner,
            tier: ModelTier::Fast,
            ..
        }]
    ));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    step(&e, &mut run, ok(&[Plan]));
    let d = step(&e, &mut run, ok(&[Patch]));
    match d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "verify");
            assert!(x.exact_calls.iter().any(|c| matches!(c,
                ExactCall::VerifyGate { gate_id, required_checks, .. } if gate_id == "ci-equivalent" && required_checks == &["tests", "lint"])));
        }
        other => panic!("{}", kind(&other)),
    }
    step(&e, &mut run, ok(&[TestReport]));
}

fn finish_child(e: &Engine, spawn: &SubWorkflowSpawn, pass: bool) -> ChildRunSummary {
    let mut run = Run {
        sealed: spawn.child_run_token.clone(),
        seq: spawn.directive.step_seq,
        stage: spawn.directive.stage_id.clone(),
    };
    assert_eq!(
        stage_of(&step(e, &mut run, ok(&[DocumentKind::Patch]))),
        "check"
    );
    let receipt = if pass {
        ok(&[DocumentKind::TestReport])
    } else {
        let mut r = ok(&[DocumentKind::TestReport]);
        r.status = ReceiptStatus::Blocked;
        r
    };
    let d = step(e, &mut run, receipt);
    let outcome = match d {
        Decision::Complete(s) => {
            assert!(s.parent_run_id.is_some());
            ChildOutcome::Completed
        }
        Decision::Escalate(_) => ChildOutcome::Escalated,
        other => panic!("{}", kind(&other)),
    };
    ChildRunSummary {
        child_run_id: spawn.child_run_id.clone(),
        outcome,
        completion_proof: run.sealed,
    }
}

fn to_fanout(e: &Engine) -> (Run, SpawnSubWorkflows) {
    let (mut run, _) = start(e, "parallel-feature");
    match step(e, &mut run, ok(&[DocumentKind::Plan])) {
        Decision::SpawnSubWorkflows(s) => (run, s),
        other => panic!("expected spawn: {}", kind(&other)),
    }
}

#[test]
fn parent_spawns_children_and_fans_in() {
    let e = engine();
    let (mut run, spawn) = to_fanout(&e);
    assert!(spawn.await_all);
    assert_eq!(spawn.stage_id, "delegate");
    assert_eq!(spawn.children.len(), 2);
    for c in &spawn.children {
        assert_eq!(c.depth, 1);
        assert_eq!(c.workflow_id, "subtask");
        assert_eq!(c.directive.pack_version, "reference@1.0.0");
        assert!(c.directive.compiled_brief.contains("track"));
        let cc = e
            .open_bound(&auth(), &c.child_run_token, NOW)
            .expect("child");
        assert!(cc.parent_run_id.is_some());
    }
    let summaries: Vec<_> = spawn
        .children
        .iter()
        .map(|c| finish_child(&e, c, true))
        .collect();

    // Missing one child → conflict while awaiting all.
    let mut partial = ok(&[]);
    partial.child_summaries = vec![summaries[0].clone()];
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: partial,
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 1),
        Err(CoreError::Conflict(_))
    ));

    let mut fan_in = ok(&[]);
    fan_in.child_summaries = summaries;
    let d = step(&e, &mut run, fan_in);
    match &d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "integrate");
            assert!(x.compiled_brief.contains("Child runs: 2 of 2 completed"));
        }
        other => panic!("{}", kind(other)),
    }
    assert!(matches!(
        step(&e, &mut run, ok(&[DocumentKind::Review])),
        Decision::Complete(_)
    ));
}

#[test]
fn failed_child_fails_fan_in() {
    let e = engine();
    let (mut run, spawn) = to_fanout(&e);
    let summaries = vec![
        finish_child(&e, &spawn.children[0], true),
        finish_child(&e, &spawn.children[1], false),
    ];
    let mut fan_in = ok(&[]);
    fan_in.child_summaries = summaries;
    assert!(matches!(step(&e, &mut run, fan_in), Decision::Escalate(_)));
}

#[test]
fn forged_or_foreign_child_proofs_rejected() {
    let e = engine();
    let (run, spawn) = to_fanout(&e);
    let good: Vec<_> = spawn
        .children
        .iter()
        .map(|c| finish_child(&e, c, true))
        .collect();
    let attempt = |summaries: Vec<ChildRunSummary>| {
        let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
        let mut r = ok(&[]);
        r.child_summaries = summaries;
        let req = NextStepRequest {
            run_token: run.sealed.clone(),
            step_seq: run.seq,
            stage_id: run.stage.clone(),
            receipt: r,
        };
        e.advance(claims, &req, NOW + 1)
    };
    // Lying about outcome.
    let mut lie = good.clone();
    lie[1].outcome = ChildOutcome::Escalated;
    assert!(attempt(lie).is_err());
    // Duplicate child.
    assert!(attempt(vec![good[0].clone(), good[0].clone()]).is_err());
    // Non-terminal child token as proof.
    let mut not_done = good.clone();
    not_done[0].completion_proof = spawn.children[0].child_run_token.clone();
    assert!(attempt(not_done).is_err());
    // A child of a *different* parent run.
    let (_, other_spawn) = to_fanout(&e);
    let foreign = finish_child(&e, &other_spawn.children[0], true);
    assert!(attempt(vec![foreign, good[1].clone()]).is_err());
    // Garbage proof.
    let mut garbage = good.clone();
    garbage[0].completion_proof = "v1.AAAA".into();
    assert!(attempt(garbage).is_err());
    // Correct receipts still work afterwards.
    assert!(attempt(good).is_ok());
}

#[test]
fn recursion_respects_max_depth() {
    let e = engine();
    let (mut run, _) = start(&e, "recursive-decompose");
    let mut depth = 0u8;
    loop {
        // assess → split
        match step(&e, &mut run, ok(&[])) {
            Decision::SpawnSubWorkflows(s) => {
                assert_eq!(s.children.len(), 1);
                let child = &s.children[0];
                depth = child.depth;
                assert!(depth <= tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH);
                run = Run {
                    sealed: child.child_run_token.clone(),
                    seq: child.directive.step_seq,
                    stage: child.directive.stage_id.clone(),
                };
            }
            Decision::Execute(d) => {
                // Depth limit reached: solve directly instead of spawning.
                assert_eq!(d.stage_id, "solve");
                break;
            }
            other => panic!("{}", kind(&other)),
        }
    }
    assert_eq!(depth, tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH);
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(
        claims.depth,
        tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH
    );
}

#[test]
fn depth_limit_without_redirect_halts() {
    // A pack whose recursive fan-out halts at the bound.
    let mut v: serde_json::Value =
        serde_json::from_str(crate::pack::REFERENCE_PACK_1_0_JSON).expect("json");
    let wfs = v["workflows"].as_array_mut().expect("arr");
    let rd = wfs
        .iter_mut()
        .find(|w| w["workflow_id"] == "recursive-decompose")
        .expect("wf");
    rd["stages"][1]["on_depth_limit"] = "halt".into();
    rd["stages"][0]["on_fail"] = serde_json::json!({"goto": "solve"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start(&e, "recursive-decompose");
    loop {
        match step(&e, &mut run, ok(&[])) {
            Decision::SpawnSubWorkflows(s) => {
                let c = &s.children[0];
                run = Run {
                    sealed: c.child_run_token.clone(),
                    seq: c.directive.step_seq,
                    stage: c.directive.stage_id.clone(),
                };
            }
            Decision::Halt(h) => {
                assert_eq!(h.code, HaltCode::PolicyViolation);
                break;
            }
            other => panic!("{}", kind(&other)),
        }
    }
}

#[test]
fn child_only_workflows_cannot_be_started() {
    let e = engine();
    let r = e.start_run(
        &auth(),
        &StartRunRequest {
            capabilities: None,
            run_context: None,
            workflow_id: "subtask".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
            client_facts: None,
        },
        NOW,
    );
    assert!(matches!(r, Err(CoreError::NotFound(_))));
    let r = e.start_run(
        &auth(),
        &StartRunRequest {
            capabilities: None,
            run_context: None,
            workflow_id: "custom-user-flow".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
            client_facts: None,
        },
        NOW,
    );
    assert!(matches!(r, Err(CoreError::NotFound(_))));
}

#[test]
fn evaluate_scores_and_autonomy_dial() {
    let e = engine();
    let (run, _) = start(&e, "issue-to-pr");
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let mut req = EvaluateRequest {
        run_token: run.sealed.clone(),
        kind: EvaluateKind::Ambiguity,
        autonomy: AutonomyLevel::Autonomous,
        issue: Some(IssueContext {
            title: "Fix it".into(),
            summary: "maybe something is broken somehow?".into(),
            labels: vec![],
            language: None,
        }),
        receipt: None,
    };
    let vague = e.evaluate(&claims, &req).expect("eval");
    assert_eq!(vague.verdict, GateVerdict::Escalate);
    assert!(!vague.proceed_autonomously);
    assert!(vague.findings.iter().any(|f| f.code == "vague_language"));

    req.issue = Some(IssueContext {
        title: "Login fails for passwords containing emoji".into(),
        summary: "When a user's password contains an emoji, `POST /login` in src/auth/login.rs returns 500 with error `InvalidUtf8`.\n\nSteps to reproduce:\n1. Create a user with password 'pa😀ss'\n2. Log in\n\nExpected: login succeeds and a session cookie is set. The fix must keep the existing bcrypt cost and should add a regression test covering multi-byte characters in both username and password fields.".into(),
        labels: vec!["bug".into(), "auth".into()],
        language: Some("rust".into()),
    });
    let clear = e.evaluate(&claims, &req).expect("eval");
    assert_eq!(clear.verdict, GateVerdict::Pass);
    assert!(clear.proceed_autonomously);
    req.autonomy = AutonomyLevel::Supervised;
    assert!(
        !e.evaluate(&claims, &req)
            .expect("eval")
            .proceed_autonomously
    );

    req.kind = EvaluateKind::Gate;
    req.receipt = None;
    assert!(e.evaluate(&claims, &req).is_err());
    req.receipt = Some(failed());
    let g = e.evaluate(&claims, &req).expect("gate");
    assert_ne!(g.verdict, GateVerdict::Pass);
    req.receipt = Some(ok(&[DocumentKind::Patch]));
    assert_eq!(
        e.evaluate(&claims, &req).expect("gate").verdict,
        GateVerdict::Pass
    );

    req.kind = EvaluateKind::PlanCritique;
    req.receipt = Some(StepReceipt {
        documents: vec![doc(
            DocumentKind::Plan,
            "1. Normalise password bytes in src/auth/login.rs 2. Add regression test for emoji 3. Risk: hash mismatch; rollback by reverting the commit",
        )],
        ..ok(&[])
    });
    assert_eq!(
        e.evaluate(&claims, &req).expect("plan").verdict,
        GateVerdict::Pass
    );
}

#[test]
fn orc_selects_cross_provider_reviewer_and_escalates_on_retry() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    for r in [ok(&[Summary]), ok(&[Plan]), ok(&[Patch]), ok(&[TestReport])] {
        step(&e, &mut run, r);
    }
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let offers = vec![
        ProviderOffer {
            provider: "anthropic".into(),
            healthy: true,
            models: vec![ModelOffer {
                model_id: "model-a-frontier".into(),
                tier: ModelTier::Frontier,
                cost_weight: Some(3.0),
            }],
        },
        ProviderOffer {
            provider: "openai".into(),
            healthy: true,
            models: vec![
                ModelOffer {
                    model_id: "model-o-frontier".into(),
                    tier: ModelTier::Frontier,
                    cost_weight: Some(3.0),
                },
                ModelOffer {
                    model_id: "model-o-fast".into(),
                    tier: ModelTier::Fast,
                    cost_weight: Some(0.5),
                },
            ],
        },
        ProviderOffer {
            provider: "google".into(),
            healthy: false,
            models: vec![ModelOffer {
                model_id: "model-g".into(),
                tier: ModelTier::Frontier,
                cost_weight: None,
            }],
        },
    ];
    let req = OrcDecideRequest {
        run_token: run.sealed.clone(),
        providers: offers.clone(),
        budget: None,
        previous_provider: Some("openai".into()),
    };
    let d = e.orc_decide(&claims, &req).expect("orc");
    assert_eq!(d.role, Role::Reviewer);
    assert_eq!(d.tier, ModelTier::Frontier);
    let sel = d.selection.expect("selection");
    assert_eq!(
        sel.provider, "anthropic",
        "reviewer avoids the implementing provider"
    );
    assert_eq!(d.rationale_code, "cross_provider_review");
    assert!(
        d.fallbacks.iter().all(|f| f.provider != "google"),
        "unhealthy excluded"
    );

    // Retry escalates the tier for a fast stage.
    let (mut run2, _) = start(&e, "issue-to-pr");
    let mut r = ok(&[]);
    r.status = ReceiptStatus::Failed;
    step(&e, &mut run2, r);
    let c2 = e.open_bound(&auth(), &run2.sealed, NOW + 1).expect("open");
    let d2 = e
        .orc_decide(
            &c2,
            &OrcDecideRequest {
                run_token: run2.sealed.clone(),
                providers: offers,
                budget: Some(BudgetHint::Economy),
                previous_provider: None,
            },
        )
        .expect("orc");
    assert_eq!(d2.tier, ModelTier::Balanced);
    assert_eq!(d2.rationale_code, "retry_escalation");
}

#[test]
fn in_flight_runs_stay_pinned_across_publish_and_retire() {
    let e = engine();
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));

    let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    v["version"] = "2.0.0".into();
    v["workflows"][0]["version"] = "2.0.0".into();
    let v2 = CompiledPack::compile(&v.to_string(), &|_| None).expect("v2");
    e.registry()
        .publish(v2, false, vec![], NOW)
        .expect("publish");

    // Old run continues on 1.1.0.
    match step(&e, &mut run, ok(&[Plan])) {
        Decision::Execute(d) => {
            assert_eq!(d.pack_version, "reference@1.1.0");
            assert_eq!(d.workflow_version, "1.1.0");
        }
        other => panic!("{}", kind(&other)),
    }
    // New v2 run gets v2.
    let (_, resp) = start_with(&e, "issue-to-pr", Some("v2"));
    assert_eq!(resp.pack_version, "reference@2.0.0");
    assert_eq!(resp.workflow_version, "2.0.0");

    e.registry().retire("reference@1.1.0").expect("retire");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[Patch]),
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 1),
        Err(CoreError::VersionRetired)
    ));
}

#[test]
fn run_and_step_budgets_never_halt_unfinished_work() {
    let e = engine();
    let (run, _) = start(&e, "issue-to-pr");
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Summary]),
    };
    // Elapsed run time beyond 24 h (and 48 h) does not halt active work.
    let mut old = claims.clone();
    old.run_started_ms = NOW - 72 * 3_600_000;
    let out = e.advance(old, &req, NOW).expect("advance");
    assert_eq!(stage_of(&out.response.decision), "plan");
    // Fresh step token is anchored to `now`, not `run_started_ms`.
    let reopened = e
        .open_bound(&auth(), &out.response.run_token, NOW + 60_000)
        .expect("fresh token");
    assert_eq!(reopened.step_seq, 2);

    // 40+ total steps do not halt unfinished work.
    let mut many = claims;
    many.total_steps = 120;
    let out = e.advance(many, &req, NOW).expect("advance");
    assert_eq!(stage_of(&out.response.decision), "plan");
}

#[test]
fn receipt_bounds_enforced() {
    let mut r = ok(&[DocumentKind::Patch]);
    r.documents[0].sha256 = "XYZ".into();
    assert!(validate_receipt(&r).is_err());
    let mut r = ok(&[]);
    r.notes = Some("x".repeat(5000));
    assert!(validate_receipt(&r).is_err());
    let mut r = ok(&[]);
    r.documents = (0..17).map(|_| doc(DocumentKind::Other, "x")).collect();
    assert!(validate_receipt(&r).is_err());
}

fn respond_req(run: &Run, wait_id: Option<&str>, choice: Option<&str>) -> RespondRequest {
    RespondRequest {
        run_token: run.sealed.clone(),
        wait_id: wait_id.map(str::to_string),
        choice: choice.map(str::to_string),
        answer: None,
        answered_by: Some(AnsweredBy::User),
        resume_state: None,
        client_request_id: None,
    }
}

/// Apply a respond and track the run like `step` does.
fn respond(e: &Engine, req: RespondRequest, run: &mut Run, now: u64) -> Decision {
    let claims = e
        .open_bound_for_resume(&auth(), &run.sealed, now, 86_400_000)
        .expect("open");
    let out = e.respond(claims, &req, now).expect("respond");
    run.sealed = out.response.run_token.clone();
    if let Decision::Execute(d) = &out.response.decision {
        run.seq = d.step_seq;
        run.stage = d.stage_id.clone();
    }
    out.response.decision
}

fn await_of(d: Decision) -> AwaitHumanDirective {
    match d {
        Decision::AwaitHuman(w) => w,
        other => panic!("expected await_human, got {}", kind(&other)),
    }
}

/// Drive a v2 issue-to-pr run up to its first delivery stage (`push`).
fn issue_to_pr_at_push(e: &Engine) -> Run {
    let (mut run, resp) = start_with(e, "issue-to-pr", Some("v2"));
    assert_eq!(resp.protocol_version, "v2");
    assert_eq!(resp.pack_version, "reference@1.1.0");
    use DocumentKind::*;
    assert_eq!(stage_of(&step(e, &mut run, ok(&[Plan]))), "plan");
    assert_eq!(stage_of(&step(e, &mut run, ok(&[Plan]))), "implement");
    assert_eq!(stage_of(&step(e, &mut run, ok(&[Patch]))), "verify");
    assert_eq!(stage_of(&step(e, &mut run, ok(&[TestReport]))), "review");
    let push = match step(e, &mut run, ok(&[Review])) {
        Decision::Execute(d) => d,
        other => panic!("expected push, got {}", kind(&other)),
    };
    assert_eq!(push.stage_id, "push");
    assert_eq!(
        push.exact_calls,
        vec![ExactCall::GitAction {
            action_key: "push".into(),
            base_ref: None,
            allow_detached: None,
        }]
    );
    run
}

fn summary_of(d: Decision) -> RunSummary {
    match d {
        Decision::Complete(s) => s,
        other => panic!("expected complete, got {}", kind(&other)),
    }
}

#[test]
fn delivery_done_completes_as_succeeded() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    let s = summary_of(step(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Done),
    ));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
}

#[test]
fn delivery_needs_approval_waits_then_approve_resumes() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(wait.kind, HumanWaitKind::ActionApproval);
    assert_eq!(wait.action_key.as_deref(), Some("push"));
    assert_eq!(wait.reason_code.as_deref(), Some("action_needs_approval"));
    let ids: Vec<&str> = wait.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["approve", "deny", "abort"]);
    assert!(wait.options.iter().all(|o| !o.label.is_empty()));

    // next-step is refused while the run waits.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    assert!(claims.is_awaiting_human());
    assert!(matches!(
        e.advance(
            claims.clone(),
            &NextStepRequest {
                run_token: run.sealed.clone(),
                step_seq: claims.step_seq,
                stage_id: "push".into(),
                receipt: act("push", ActionOutcome::Done),
            },
            NOW + 5
        ),
        Err(CoreError::Conflict(_))
    ));
    // A choice that is not an option is rejected.
    let bad = e.respond(
        claims,
        &respond_req(&run, Some(&wait.wait_id), Some("merge_anyway")),
        NOW + 5,
    );
    assert!(matches!(bad, Err(CoreError::BadRequest(_))));

    // Approve: the push stage is re-issued with the approval in its brief.
    let d = respond(
        &e,
        respond_req(&run, Some(&wait.wait_id), Some("approve")),
        &mut run,
        NOW + 10,
    );
    match &d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "push");
            assert!(x.compiled_brief.contains("push:approve"));
        }
        other => panic!("expected execute, got {}", kind(other)),
    }
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    let s = summary_of(step(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Done),
    ));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
}

#[test]
fn delivery_denied_falls_back_to_local_merge() {
    let e = engine();
    // PR denied → local merge; an allowed local merge counts as delivery.
    let mut run = issue_to_pr_at_push(&e);
    step(&e, &mut run, act("push", ActionOutcome::Done));
    assert_eq!(
        stage_of(&step(
            &e,
            &mut run,
            act("open_pull_request", ActionOutcome::Denied)
        )),
        "merge_local"
    );
    let s = summary_of(step(&e, &mut run, act("merge", ActionOutcome::Done)));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));

    // Push denied and merge denied → a clear `not_delivered` finish, not a failure.
    let mut run = issue_to_pr_at_push(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Denied))),
        "merge_local"
    );
    let s = summary_of(step(&e, &mut run, act("merge", ActionOutcome::Denied)));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));
    let claims = e
        .open_bound(&auth(), &run.sealed, NOW + 2)
        .expect("terminal token");
    assert!(claims.is_terminal());
}

#[test]
fn delivery_denied_by_human_uses_the_fallback() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("deny")),
            &mut run,
            NOW + 10
        )),
        "merge_local"
    );
    // The merge also needs approval; abort ends the run as escalated.
    let wait = await_of(step(
        &e,
        &mut run,
        act("merge", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(wait.action_key.as_deref(), Some("merge"));
    match respond(
        &e,
        respond_req(&run, Some(&wait.wait_id), Some("abort")),
        &mut run,
        NOW + 20,
    ) {
        Decision::Escalate(x) => assert_eq!(x.reason_code, "aborted_by_human"),
        other => panic!("expected escalate, got {}", kind(&other)),
    }
}

#[test]
fn bugfix_fast_merges_first_and_falls_back_to_a_pull_request() {
    let e = engine();
    use DocumentKind::*;
    let (mut run, resp) = start_with(&e, "bugfix-fast", Some("v2"));
    assert_eq!(resp.pack_version, "reference@1.1.0");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "fix");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "check");
    assert_eq!(
        stage_of(&step(&e, &mut run, ok(&[TestReport]))),
        "merge_local"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, act("merge", ActionOutcome::Denied))),
        "push"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    let s = summary_of(step(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Denied),
    ));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));
}

#[test]
fn delivery_receipts_are_checked() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    // An outcome for a different action is a failed attempt (stage retried).
    assert_eq!(
        stage_of(&step(&e, &mut run, act("merge", ActionOutcome::Done))),
        "push"
    );
    // So is an outcome without its action_key (the shared receipt check allows
    // it, because Elsa cells judge it themselves).
    let mut keyless = ok(&[]);
    keyless.action_outcome = Some(ActionOutcome::Done);
    assert!(validate_receipt(&keyless).is_ok());
    // No outcome at all is a failed attempt too; on a deliver stage with a
    // fallback (`on_denied: goto merge_local`), reaching max_retries opens the
    // non-terminal human delivery fallback instead of dead-ending or halting.
    let wait = await_of(step(&e, &mut run, ok(&[])));
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
    assert_eq!(wait.expires_at_ms, 0);
    assert!(wait.options.iter().any(|o| o.id == "use_fallback"));
    // Choosing retry grants another attempt on push, which can then succeed.
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("retry")),
            &mut run,
            NOW + 5
        )),
        "push"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );

    // action_outcome outside a deliver stage is rejected.
    let (mut run2, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let claims = e.open_bound(&auth(), &run2.sealed, NOW + 1).expect("open");
    let res = e.advance(
        claims,
        &NextStepRequest {
            run_token: run2.sealed.clone(),
            step_seq: run2.seq,
            stage_id: run2.stage.clone(),
            receipt: act("push", ActionOutcome::Done),
        },
        NOW + 1,
    );
    assert!(matches!(res, Err(CoreError::BadRequest(_))));
    assert_eq!(
        stage_of(&step(&e, &mut run2, ok(&[DocumentKind::Plan]))),
        "plan"
    );
}

#[test]
fn v2_blocked_respond_resume_carries_guidance() {
    let e = engine();
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run, blocked));
    assert_eq!(wait.stage_id, "clarify");
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert_eq!(wait.reason_code.as_deref(), Some("blocked"));
    assert!(wait.options.iter().any(|o| o.id == "resume"));
    assert!(wait.action_key.is_none());

    let mut req = respond_req(&run, Some(&wait.wait_id), Some("resume"));
    req.answer = Some("Target main and preserve legacy error codes".into());
    req.answered_by = Some(AnsweredBy::Auto);
    match respond(&e, req, &mut run, NOW + 20) {
        Decision::Execute(d) => {
            assert_eq!(d.stage_id, "clarify");
            assert!(d.compiled_brief.contains("preserve legacy error codes"));
        }
        other => panic!("expected execute, got {}", kind(&other)),
    }
    // resume_state is refused when combined with a wait answer.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 21).expect("open");
    let mut both = respond_req(&run, Some("wait_x"), Some("resume"));
    both.resume_state = Some(ResumeState::Interrupted);
    assert!(matches!(
        e.respond(claims, &both, NOW + 21),
        Err(CoreError::BadRequest(_))
    ));
}

#[test]
fn v1_runs_never_wait_and_resume_like_elsa() {
    let e = engine();
    // A v1 client is pinned to reference@1.0.0 and gets a terminal escalate.
    let (mut run, resp) = start(&e, "issue-to-pr");
    assert_eq!(resp.protocol_version, "v1");
    assert_eq!(resp.pack_version, "reference@1.0.0");
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    assert_eq!(kind(&step(&e, &mut run, blocked)), "escalate");

    // There is never a wait to answer on v1.
    let (mut run, _) = start(&e, "bugfix-fast");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert!(matches!(
        e.respond(
            claims,
            &respond_req(&run, Some("wait_x"), Some("retry")),
            NOW + 1
        ),
        Err(CoreError::Conflict(_))
    ));

    // resume_state within the window re-issues the step (answer not kept on v1).
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Interrupted);
    req.answer = Some("restarted the app".into());
    match respond(&e, req, &mut run, NOW + 60_000) {
        Decision::Execute(d) => {
            assert_eq!(d.stage_id, "reproduce");
            assert!(!d.compiled_brief.contains("restarted the app"));
        }
        other => panic!("expected execute, got {}", kind(&other)),
    }
    // Even past the legacy 30-min window, resuming still continues the work.
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Suspended);
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000 + 1_800_000)),
        "reproduce"
    );
}

#[test]
fn resume_state_is_refused_while_waiting_for_children() {
    let e = engine();
    let (mut run, _) = start(&e, "parallel-feature");
    let spawn = match step(&e, &mut run, ok(&[DocumentKind::Plan])) {
        Decision::SpawnSubWorkflows(s) => s,
        other => panic!("expected spawn, got {}", kind(&other)),
    };
    assert!(!spawn.children.is_empty());
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Interrupted);
    assert!(matches!(
        e.respond(claims, &req, NOW + 1),
        Err(CoreError::Conflict(_))
    ));
}

#[test]
fn lite_pack_drops_fanout_flows_but_v1_keeps_them() {
    let e = engine();
    for wf in ["parallel-feature", "recursive-decompose"] {
        let r = e.start_run(
            &auth(),
            &StartRunRequest {
                capabilities: None,
                run_context: None,
                workflow_id: wf.into(),
                issue: issue(),
                client_request_id: None,
                protocol_version: Some("v2".into()),
                client_facts: None,
            },
            NOW,
        );
        assert!(matches!(r, Err(CoreError::NotFound(_))), "{wf} on v2");
        let (_, resp) = start(&e, wf);
        assert_eq!(resp.pack_version, "reference@1.0.0", "{wf} on v1");
    }
}

#[test]
fn suspension_and_human_wait_continue_past_legacy_windows() {
    let e = engine();
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));

    // Resume an interrupted run after 1 min.
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Interrupted);
    req.answer = Some("resuming after restart".into());
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000)),
        "clarify"
    );

    // Resume a suspended run after 3 hours (past legacy 30-min window) → still executes!
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Suspended);
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000 + 3 * 3_600_000)),
        "clarify"
    );

    // A human wait has no deadline (`expires_at_ms == 0`) and stays answerable
    // past the old 30m wait TTL and 24h run TTL (up to HWM retention).
    let (mut run2, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run2, blocked));
    assert_eq!(wait.expires_at_ms, 0);
    assert!(wait
        .options
        .iter()
        .any(|o| o.id == "abort" && o.label == "Cancel request"));
    let later = NOW + 36 * 3_600_000;
    let claims = e.open_bound(&auth(), &run2.sealed, later).expect("open");
    let out = e
        .respond(
            claims,
            &respond_req(&run2, Some(&wait.wait_id), Some("resume")),
            later,
        )
        .expect("respond");
    assert_eq!(stage_of(&out.response.decision), "clarify");

    // Once past the 48h HWM retention window from when the token was issued,
    // stateless tokens are rejected so already-consumed or pre-cancel tokens
    // can never replay after HWM eviction.
    let wait_issued_at = e
        .open_bound(&auth(), &run2.sealed, later)
        .expect("open before expiry")
        .issued_at_ms;
    let past_hwm = wait_issued_at + crate::store::DEFAULT_HIGH_WATER_TTL_MS;
    assert!(matches!(
        e.open_bound(&auth(), &run2.sealed, past_hwm),
        Err(CoreError::RunTokenExpired)
    ));
    assert!(matches!(
        e.open_bound_for_resume(
            &auth(),
            &run2.sealed,
            past_hwm,
            crate::store::DEFAULT_HIGH_WATER_TTL_MS,
        ),
        Err(CoreError::RunTokenExpired)
    ));
}

#[test]
fn missing_review_approved_waits_with_explicit_unknown_reason() {
    let e = engine();
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");

    let mut missing_review = ok(&[Review]);
    missing_review.review_approved = None;

    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let eval = e
        .evaluate(
            &claims,
            &EvaluateRequest {
                run_token: run.sealed.clone(),
                kind: EvaluateKind::Gate,
                autonomy: AutonomyLevel::Autonomous,
                issue: None,
                receipt: Some(missing_review.clone()),
            },
        )
        .expect("eval");
    assert_eq!(eval.verdict, GateVerdict::Escalate);
    assert!(!eval.proceed_autonomously);
    assert!(eval
        .findings
        .iter()
        .any(|f| f.code == "review_approval_unknown"));

    let wait = await_of(step(&e, &mut run, missing_review));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    assert!(wait.options.iter().any(|o| o.id == "approve"));
    let mut req = respond_req(&run, Some(&wait.wait_id), Some("approve"));
    req.answer = Some("Reviewed the diff manually".into());
    assert_eq!(stage_of(&respond(&e, req, &mut run, NOW + 10)), "push");
}

#[test]
fn in_flight_reference_1_0_completes_while_1_1_is_active() {
    // Start a run while 1.0.0 is active, then publish 1.1.0; the 1.0.0 run
    // finishes cleanly even when Planner emits Plan for clarify!
    let reg = Arc::new(PlaybookRegistry::new(
        CompiledPack::reference_1_0().expect("1.0"),
        NOW,
    ));
    let e = Engine::new(
        reg.clone(),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run_1_0, resp_1_0) = start(&e, "issue-to-pr");
    assert_eq!(resp_1_0.pack_version, "reference@1.0.0");

    // Publish 1.1.0 as active (1.0.0 becomes draining).
    reg.publish(
        CompiledPack::reference().expect("1.1"),
        false,
        vec![],
        NOW + 1,
    )
    .expect("publish 1.1");

    // New v2 run gets 1.1.0; new v1 run pins to 1.0.0.
    let (_, resp_1_1) = start_with(&e, "issue-to-pr", Some("v2"));
    assert_eq!(resp_1_1.pack_version, "reference@1.1.0");
    let (_, resp_v1) = start(&e, "issue-to-pr");
    assert_eq!(resp_v1.pack_version, "reference@1.0.0");

    // In-flight 1.0.0 run completes on 1.0.0; Plan alias satisfies clarify's summary requirement.
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[Plan]))), "plan");
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[Plan]))), "implement");
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[Patch]))), "verify");
    assert_eq!(
        stage_of(&step(&e, &mut run_1_0, ok(&[TestReport]))),
        "review"
    );
    assert!(matches!(
        step(&e, &mut run_1_0, ok(&[Review])),
        Decision::Complete(_)
    ));
}

#[test]
fn v1_missing_review_approved_keeps_retry_then_escalate() {
    // Desktop v0.1.x sends review_approved: None when no reviewer gave a
    // verdict. On v1 that stays a failed attempt (retried), not a human wait.
    let e = engine();
    let (mut run, resp) = start(&e, "issue-to-pr");
    assert_eq!(resp.pack_version, "reference@1.0.0");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");

    let mut missing = ok(&[Review]);
    missing.review_approved = None;

    // The gate scores it as before: no unknown-approval finding, no forced escalate.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let eval = e
        .evaluate(
            &claims,
            &EvaluateRequest {
                run_token: run.sealed.clone(),
                kind: EvaluateKind::Gate,
                autonomy: AutonomyLevel::Autonomous,
                issue: None,
                receipt: Some(missing.clone()),
            },
        )
        .expect("eval");
    assert!(!eval
        .findings
        .iter()
        .any(|f| f.code == "review_approval_unknown"));
    let mut approved = missing.clone();
    approved.review_approved = Some(true);
    assert_eq!(
        score_gate(&missing, false).0,
        score_gate(&approved, false).0
    );
    assert!(score_gate(&missing, true).0 < score_gate(&approved, true).0);

    // Missing verdict on v1 retries without waiting or halting on retries_exhausted.
    for _ in 0..4 {
        assert_eq!(stage_of(&step(&e, &mut run, missing.clone())), "review");
    }
    assert!(matches!(
        step(&e, &mut run, ok(&[Review])),
        Decision::Complete(_)
    ));
}

#[test]
fn failing_delivery_offers_the_fallback_and_ends_not_delivered() {
    // A push that keeps failing (e.g. no remote) retries up to its recovery
    // threshold, then opens the non-terminal human fallback (`use_fallback`)
    // leading to local merge and then a clear `not_delivered`.
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "push");
    let wait = await_of(step(&e, &mut run, failed()));
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
    assert_eq!(wait.expires_at_ms, 0);
    let ids: Vec<&str> = wait.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["retry", "use_fallback", "abort"]);
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("use_fallback")),
            &mut run,
            NOW + 10
        )),
        "merge_local"
    );

    // The merge fails too; using its fallback completes as not_delivered.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "merge_local");
    let wait = await_of(step(&e, &mut run, failed()));
    assert!(wait.options.iter().any(|o| o.id == "use_fallback"));
    let s = summary_of(respond(
        &e,
        respond_req(&run, Some(&wait.wait_id), Some("use_fallback")),
        &mut run,
        NOW + 20,
    ));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));

    // Non-deliver stages never offer it.
    let (mut run2, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run2, blocked));
    assert!(!wait.options.iter().any(|o| o.id == "use_fallback"));
}

#[test]
fn use_fallback_is_not_offered_when_the_denied_route_escalates() {
    let mut v: serde_json::Value =
        serde_json::from_str(crate::pack::REFERENCE_PACK_1_1_JSON).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "issue-to-pr")
        .expect("wf");
    let push = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "push")
        .expect("push");
    push["on_denied"] = "escalate".into();
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let mut run = issue_to_pr_at_push(&e);
    // Without a non-escalating fallback, failed attempts keep retrying.
    for _ in 0..3 {
        assert_eq!(stage_of(&step(&e, &mut run, failed())), "push");
    }
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run, blocked));
    let ids: Vec<&str> = wait.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["resume", "retry", "abort"]);
}

#[test]
fn repeated_failed_open_pull_request_reaches_local_merge_fallback() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    // First failure retries open_pr; second opens non-terminal fallback wait.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "open_pr");
    let wait = await_of(step(&e, &mut run, failed()));
    assert_eq!(wait.stage_id, "open_pr");
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
    assert_eq!(wait.expires_at_ms, 0);
    assert!(wait.options.iter().any(|o| o.id == "use_fallback"));
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("use_fallback")),
            &mut run,
            NOW + 10
        )),
        "merge_local"
    );
    let s = summary_of(step(&e, &mut run, act("merge", ActionOutcome::Done)));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
}

#[test]
fn non_terminal_on_exhausted_goto_recovery_is_followed() {
    let mut v: serde_json::Value =
        serde_json::from_str(crate::pack::REFERENCE_PACK_1_1_JSON).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "issue-to-pr")
        .expect("wf");
    let implement = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "implement")
        .expect("implement");
    implement["max_retries"] = 2.into();
    implement["on_exhausted"] = serde_json::json!({"goto": "repair"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "plan");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "implement");
    // Two retries, then follows non-terminal `on_exhausted: goto repair`.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "implement");
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "implement");
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "repair");
}

#[test]
fn max_retries_zero_with_on_exhausted_goto_follows_recovery_immediately() {
    let mut v: serde_json::Value =
        serde_json::from_str(crate::pack::REFERENCE_PACK_1_1_JSON).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "issue-to-pr")
        .expect("wf");
    let implement = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "implement")
        .expect("implement");
    implement["max_retries"] = 0.into();
    implement["on_fail"] = "retry".into();
    implement["on_exhausted"] = serde_json::json!({"goto": "repair"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "plan");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "implement");
    // With `max_retries = 0` and non-terminal `on_exhausted = goto repair`,
    // the very first failure follows the recovery route instead of looping.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "repair");
}

#[test]
fn long_running_parent_and_child_proofs_never_expire() {
    let e = engine();
    let (mut parent, spawn) = to_fanout(&e);
    // Child 1 finishes after 1 hour; child 2 finishes after 4 days (96 hours).
    let finish_at = |sp: &SubWorkflowSpawn, at: u64| -> ChildRunSummary {
        let mut r = Run {
            sealed: sp.child_run_token.clone(),
            seq: sp.directive.step_seq,
            stage: sp.directive.stage_id.clone(),
        };
        // Resume child if step token expired, then advance.
        let claims = e
            .open_bound_for_resume(&auth(), &r.sealed, at, 0)
            .expect("resume open");
        let mut resume_req = respond_req(&r, None, None);
        resume_req.resume_state = Some(ResumeState::Suspended);
        let resumed = e.respond(claims, &resume_req, at).expect("resume");
        r.sealed = resumed.response.run_token;
        if let Decision::Execute(d) = resumed.response.decision {
            r.seq = d.step_seq;
            r.stage = d.stage_id;
        }
        assert_eq!(
            stage_of(&step_at(&e, &mut r, ok(&[DocumentKind::Patch]), at + 1)),
            "check"
        );
        let d = step_at(&e, &mut r, ok(&[DocumentKind::TestReport]), at + 2);
        assert!(matches!(d, Decision::Complete(_)));
        ChildRunSummary {
            child_run_id: sp.child_run_id.clone(),
            outcome: ChildOutcome::Completed,
            completion_proof: r.sealed,
        }
    };
    // Child 1 finishes after 1 hour; child 2 finishes after 36 hours (past the
    // old 24h run_ttl_ms, within the 48h HWM retention window).
    let c1 = finish_at(&spawn.children[0], NOW + 3_600_000);
    let c2 = finish_at(&spawn.children[1], NOW + 36 * 3_600_000);
    // Parent fans in at 36+ hours with both child proofs intact.
    let fan_in_at = NOW + 36 * 3_600_000 + 10;
    let mut fan_in = ok(&[]);
    fan_in.child_summaries = vec![c1, c2];
    assert_eq!(
        stage_of(&step_at(&e, &mut parent, fan_in, fan_in_at)),
        "integrate"
    );
    assert!(matches!(
        step_at(&e, &mut parent, ok(&[DocumentKind::Review]), fan_in_at + 1),
        Decision::Complete(_)
    ));
}

#[test]
fn step_seq_overflow_is_rejected_and_steps_executed_tracks_past_u16_max() {
    let e = engine();
    let (run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let mut claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    claims.step_seq = u32::MAX;
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: u32::MAX,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Plan]),
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 1),
        Err(CoreError::Conflict(_))
    ));

    // steps_executed reports > u16::MAX accurately via step_seq.
    let mut run2 = issue_to_pr_at_push(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run2, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    let mut claims = e.open_bound(&auth(), &run2.sealed, NOW + 1).expect("open");
    claims.total_steps = u32::from(u16::MAX);
    claims.step_seq = 70_000;
    let req = NextStepRequest {
        run_token: run2.sealed.clone(),
        step_seq: 70_000,
        stage_id: "open_pr".into(),
        receipt: act("open_pull_request", ActionOutcome::Done),
    };
    let out = e.advance(claims, &req, NOW + 2).expect("complete");
    let s = summary_of(out.response.decision);
    assert_eq!(s.steps_executed, 70_000);
}

#[test]
fn explicit_cancel_halts_active_run_and_rejects_already_finished() {
    let e = engine();
    let (run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let cancelled = e.cancel(claims, NOW + 1).expect("cancel");
    assert!(matches!(
        cancelled.response.decision,
        Decision::Halt(HaltReason {
            code: HaltCode::Cancelled,
            ..
        })
    ));
    let term_claims = e
        .open_bound(&auth(), &cancelled.response.run_token, NOW + 2)
        .expect("terminal token");
    assert!(term_claims.is_terminal());
    assert!(matches!(
        e.cancel(term_claims, NOW + 3),
        Err(CoreError::InstanceFinished)
    ));
}

fn step_at(e: &Engine, run: &mut Run, receipt: StepReceipt, now: u64) -> Decision {
    let claims = e.open_bound(&auth(), &run.sealed, now).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt,
    };
    let out = e.advance(claims, &req, now).expect("advance");
    run.sealed = out.response.run_token.clone();
    if let Decision::Execute(d) = &out.response.decision {
        run.seq = d.step_seq;
        run.stage = d.stage_id.clone();
    }
    out.response.decision
}

#[test]
fn issue_to_pr_works_until_done_past_steps_loops_retries_and_time() {
    let e = engine();
    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    let mut advance_clock = || {
        now += 45 * 60_000; // 45 min per step (within 2h step_ttl_ms, crosses > 30h total)
        now
    };

    // Clarify retries 4 times before succeeding.
    for _ in 0..4 {
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "clarify");
    }
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Plan]), t)), "plan");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[Plan]), t)),
        "implement"
    );

    // 5 full review-revision rounds, each with multiple implement retries & verify/repair loops.
    for _ in 0..5 {
        for _ in 0..3 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "implement");
        }
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "verify");

        for _ in 0..2 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "repair");
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "repair");
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "verify");
        }
        let t = advance_clock();
        assert_eq!(
            stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
            "review"
        );
        let mut revise = ok(&[Review]);
        revise.review_approved = Some(false);
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, revise, t)), "implement");
    }

    // Final pass through implement -> verify -> review -> push -> open_pr -> complete.
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "verify");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "review"
    );
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Review]), t)), "push");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, act("push", ActionOutcome::Done), t)),
        "open_pr"
    );
    let t = advance_clock();
    let s = summary_of(step_at(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Done),
        t,
    ));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
    assert!(
        s.steps_executed > 60,
        "expected > 60 steps, got {}",
        s.steps_executed
    );
    assert!(
        now - NOW > 36 * 3_600_000,
        "expected > 36 hours total run duration"
    );
}

#[test]
fn bugfix_fast_works_until_done_past_steps_loops_retries_and_time() {
    let e = engine();
    let (mut run, _) = start_with(&e, "bugfix-fast", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    let mut advance_clock = || {
        now += 30 * 60_000; // 30 min per step (within 1h step_ttl_ms, crosses > 24h total)
        now
    };

    // Reproduce retries 4 times before succeeding.
    for _ in 0..4 {
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "reproduce");
    }
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "fix"
    );

    // 10 fix/check loops with 3 fix retries per loop (> 50 steps total, > 24h elapsed).
    for _ in 0..10 {
        for _ in 0..3 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "fix");
        }
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "check");
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "fix");
    }

    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "check");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "merge_local"
    );
    let t = advance_clock();
    let s = summary_of(step_at(&e, &mut run, act("merge", ActionOutcome::Done), t));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
    assert!(
        s.steps_executed > 50,
        "expected > 50 steps, got {}",
        s.steps_executed
    );
    assert!(
        now - NOW > 24 * 3_600_000,
        "expected > 24 hours total run duration"
    );
}

#[test]
fn legacy_signed_1_1_0_pack_limits_still_work_until_done_and_cancel_cleanly() {
    // Mirrors the already-signed production R2 reference@1.1.0 bundle, which
    // still carries finite numeric caps in its signed JSON.
    let mut v: serde_json::Value =
        serde_json::from_str(crate::pack::REFERENCE_PACK_1_1_JSON).expect("json");
    for wf in v["workflows"].as_array_mut().expect("wfs") {
        wf["limits"]["max_total_steps"] = 20.into();
        wf["limits"]["max_loops"] = 2.into();
        wf["limits"]["run_ttl_ms"] = 86_400_000u64.into();
        wf["limits"]["wait_ttl_ms"] = 1_800_000u64.into();
        wf["limits"]["suspension_ttl_ms"] = 1_800_000u64.into();
        for st in wf["stages"].as_array_mut().expect("stages") {
            if st["kind"] != "verify" {
                st["max_retries"] = 1.into();
            }
        }
    }
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("compile");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );

    let (mut run, _) = start_with(&e, "issue-to-pr", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    // Past 24h run_ttl_ms, 20 max_total_steps, 2 max_loops, and 1 max_retries.
    for _ in 0..3 {
        now += 60 * 60_000;
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), now)), "clarify");
    }
    now += 60 * 60_000;
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Plan]), now)), "plan");
    now += 60 * 60_000;
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[Plan]), now)),
        "implement"
    );
    now += 60 * 60_000;
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[Patch]), now)),
        "verify"
    );
    for _ in 0..12 {
        now += 60 * 60_000;
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), now)), "repair");
        now += 60 * 60_000;
        assert_eq!(
            stage_of(&step_at(&e, &mut run, ok(&[Patch]), now)),
            "verify"
        );
    }
    assert!(now - NOW > 24 * 3_600_000);

    // Suspended resume past the old 1h step TTL and 24h run TTL (within 48h HWM)
    // refreshes `issued_at_ms` so active work continues unboundedly past 72h total.
    let resume_at = now + 36 * 3_600_000;
    let claims = e
        .open_bound_for_resume(
            &auth(),
            &run.sealed,
            resume_at,
            crate::store::DEFAULT_HIGH_WATER_TTL_MS,
        )
        .expect("resume open");
    let mut rreq = respond_req(&run, None, None);
    rreq.resume_state = Some(ResumeState::Suspended);
    let out = e.respond(claims, &rreq, resume_at).expect("resume");
    run.sealed = out.response.run_token.clone();
    if let Decision::Execute(d) = &out.response.decision {
        run.seq = d.step_seq;
        run.stage = d.stage_id.clone();
    }
    assert_eq!(stage_of(&out.response.decision), "verify");
    assert!(resume_at - NOW > 60 * 3_600_000);

    // Normal single-step token still expires after step_ttl_ms on `open_bound`.
    assert!(matches!(
        e.open_bound(&auth(), &run.sealed, resume_at + 7_200_000 + 1),
        Err(CoreError::RunTokenExpired)
    ));

    // Explicit human cancel ("abort") still stops cleanly after a 36h wait
    // (total elapsed > 96h across active steps + pauses).
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step_at(&e, &mut run, blocked, resume_at + 1_000));
    assert_eq!(wait.expires_at_ms, 0);
    let cancel_at = resume_at + 36 * 3_600_000;
    let claims = e.open_bound(&auth(), &run.sealed, cancel_at).expect("open");
    let out = e
        .respond(
            claims,
            &respond_req(&run, Some(&wait.wait_id), Some("abort")),
            cancel_at,
        )
        .expect("cancel");
    match out.response.decision {
        Decision::Escalate(x) => assert_eq!(x.reason_code, "aborted_by_human"),
        other => panic!("expected escalate, got {}", kind(&other)),
    }
}

/// A deliver-stage receipt from a Desktop whose done checks (acceptance criteria evidence,
/// tests, …) failed on the commit before the action: nothing was delivered.
fn premerge_failed() -> StepReceipt {
    StepReceipt {
        status: ReceiptStatus::Failed,
        notes: Some(PREMERGE_FAILED.into()),
        tests_passed: None,
        lint_passed: None,
        review_approved: None,
        ..ok(&[])
    }
}

/// Repair → verify → review on a run that was sent back from delivery, back to `push`.
fn repair_round_to_push(e: &Engine, run: &mut Run) {
    use DocumentKind::*;
    assert_eq!(stage_of(&step(e, run, ok(&[Patch]))), "verify");
    assert_eq!(stage_of(&step(e, run, ok(&[TestReport]))), "review");
    assert_eq!(stage_of(&step(e, run, ok(&[Review]))), "push");
}

/// The benchmark case: the done checks fail at delivery. The run does not retry the same
/// delivery or wait for the person; it goes back to `repair` (where the verify stage sends a
/// failure), then verify → review → deliver again.
#[test]
fn failed_done_checks_at_delivery_go_back_to_repair() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    let repair = match step(&e, &mut run, premerge_failed()) {
        Decision::Execute(d) => d,
        other => panic!("expected repair, got {}", kind(&other)),
    };
    assert_eq!(repair.stage_id, "repair");
    // The repair brief says why it was sent back (the Desktop adds what failed locally).
    assert!(
        repair.compiled_brief.contains(PREMERGE_FAILED),
        "{}",
        repair.compiled_brief
    );
    repair_round_to_push(&e, &mut run);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "open_pr"
    );
    let s = summary_of(step(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Done),
    ));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));

    // The same at the local merge (the stage that paused in the benchmark).
    let mut run = issue_to_pr_at_push(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Denied))),
        "merge_local"
    );
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "repair");

    // bugfix-fast sends it back to `fix`, where its `check` stage sends a failure.
    use DocumentKind::*;
    let (mut run, _) = start_with(&e, "bugfix-fast", Some("v2"));
    step(&e, &mut run, ok(&[TestReport]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(
        stage_of(&step(&e, &mut run, ok(&[TestReport]))),
        "merge_local"
    );
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "fix");
}

/// Repair rounds after failed done checks share the run's loop budget (`max_loops`). Once it
/// is spent the person is asked, with a question that says the done checks still fail; they
/// can allow one more repair round, take the delivery fallback, or cancel.
#[test]
fn failed_done_checks_wait_for_the_person_once_the_loop_budget_is_spent() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    let max_loops = e
        .registry()
        .resolve_pinned("reference@1.1.0", "issue-to-pr", "1.1.0")
        .expect("pack")
        .1
        .limits
        .max_loops;
    let mut rounds = 0;
    let wait = loop {
        match step(&e, &mut run, premerge_failed()) {
            Decision::Execute(d) => {
                assert_eq!(d.stage_id, "repair");
                rounds += 1;
                assert!(rounds <= max_loops, "repair rounds are bounded");
                repair_round_to_push(&e, &mut run);
            }
            other => break await_of(other),
        }
    };
    assert!(rounds >= 1, "at least one repair round before the person");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert!(claims.loop_count >= max_loops, "{}", claims.loop_count);
    assert_eq!(wait.stage_id, "push");
    assert_eq!(wait.reason_code.as_deref(), Some("done_checks_failed"));
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert!(wait.question.contains("done checks"), "{}", wait.question);
    let ids: Vec<&str> = wait.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["repair", "use_fallback", "abort"]);

    // One more repair round, granted by the person; a further failure asks again.
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("repair")),
            &mut run,
            NOW + 10
        )),
        "repair"
    );
    repair_round_to_push(&e, &mut run);
    let again = await_of(step(&e, &mut run, premerge_failed()));
    assert_eq!(again.reason_code.as_deref(), Some("done_checks_failed"));
}

/// Only the done-check failure goes back to repair: any other failed delivery keeps the
/// stage's retry and then waits for the person, as before.
#[test]
fn other_failed_deliveries_still_retry_then_wait() {
    let e = engine();
    let mut run = issue_to_pr_at_push(&e);
    let mut failed_push = premerge_failed();
    failed_push.notes = Some("git_action.failed".into());
    assert_eq!(stage_of(&step(&e, &mut run, failed_push.clone())), "push");
    let wait = await_of(step(&e, &mut run, failed_push));
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
}

/// P0-1 mixed-version contract:
/// 1. Old Desktop client (no `optional_max_turns` capability) × new gateway receives a legacy
///    integer `max_turns` on both `start_run` and `next_step` so its strict `max_turns: u16`
///    decoder succeeds, including for in-flight v2 tokens.
/// 2. New Desktop client (declaring `optional_max_turns`) × new gateway receives omitted
///    `max_turns` (`None`) on both `start_run` and `next_step` so no turn cap is silently
///    re-imposed.
#[test]
fn mixed_version_optional_max_turns_preserves_old_clients_and_in_flight_runs() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum StrictLegacyExactCall {
        ProviderTurn {
            #[allow(dead_code)]
            role: Role,
            #[allow(dead_code)]
            tier: ModelTier,
            #[allow(dead_code)]
            allowed_tools: Vec<String>,
            max_turns: u16,
        },
        VerifyGate {},
        GitAction {},
        McpTool {},
    }

    let e = engine();
    // 1) Old client (no `optional_max_turns` capability) on v2 Lite pack:
    let old_start = e
        .start_run(
            &auth(),
            &StartRunRequest {
                workflow_id: "issue-to-pr".into(),
                issue: IssueContext {
                    title: "Old client".into(),
                    summary: "Check compat".into(),
                    labels: vec![],
                    language: None,
                },
                client_request_id: None,
                protocol_version: Some("v2".into()),
                client_facts: None,
                run_context: None,
                capabilities: Some(vec!["file_issue".into()]),
            },
            NOW,
        )
        .expect("old client start");
    assert_eq!(
        old_start.directive.as_ref().expect("directive").stage_id,
        "clarify"
    );
    let wire_old_start =
        serde_json::to_value(&old_start.directive.as_ref().expect("directive").exact_calls)
            .expect("ser");
    let decoded_old: Vec<StrictLegacyExactCall> =
        serde_json::from_value(wire_old_start).expect("old client strict decoder must succeed");
    assert!(
        decoded_old
            .iter()
            .any(|c| matches!(c, StrictLegacyExactCall::ProviderTurn { max_turns: 40, .. })),
        "old client on Lite issue-to-pr/clarify must receive pre-change budget (40)"
    );
    // In-flight token from that old client advancing through `plan` (40) -> `implement` (60) ->
    // `verify` (20) -> `review` (30) receives every exact pre-change Lite pack budget:
    let old_claims = e
        .open_bound(&auth(), &old_start.run_token, NOW + 1)
        .expect("open old token");
    assert!(!old_claims.optional_max_turns);
    let old_next = e
        .advance(
            old_claims,
            &NextStepRequest {
                run_token: old_start.run_token.clone(),
                step_seq: old_start.directive.as_ref().expect("directive").step_seq,
                stage_id: old_start
                    .directive
                    .as_ref()
                    .expect("directive")
                    .stage_id
                    .clone(),
                receipt: ok(&[DocumentKind::Summary]),
            },
            NOW + 2,
        )
        .expect("old client next -> plan");
    let Decision::Execute(old_plan_dir) = old_next.response.decision else {
        panic!("expected execute for plan");
    };
    assert_eq!(old_plan_dir.stage_id, "plan");
    let wire_old_plan = serde_json::to_value(&old_plan_dir.exact_calls).expect("ser");
    let decoded_old_plan: Vec<StrictLegacyExactCall> = serde_json::from_value(wire_old_plan)
        .expect("in-flight old client token must still decode strictly on plan");
    assert!(
        decoded_old_plan
            .iter()
            .any(|c| matches!(c, StrictLegacyExactCall::ProviderTurn { max_turns: 40, .. })),
        "old client on Lite issue-to-pr/plan must receive pre-change budget (40)"
    );
    let old_plan_claims = e
        .open_bound(&auth(), &old_next.response.run_token, NOW + 3)
        .expect("open old plan token");
    let old_impl = e
        .advance(
            old_plan_claims,
            &NextStepRequest {
                run_token: old_next.response.run_token.clone(),
                step_seq: old_plan_dir.step_seq,
                stage_id: old_plan_dir.stage_id.clone(),
                receipt: ok(&[DocumentKind::Plan]),
            },
            NOW + 4,
        )
        .expect("old client next -> implement");
    let Decision::Execute(old_impl_dir) = old_impl.response.decision else {
        panic!("expected execute for implement");
    };
    assert_eq!(old_impl_dir.stage_id, "implement");
    let wire_old_impl = serde_json::to_value(&old_impl_dir.exact_calls).expect("ser");
    let decoded_old_impl: Vec<StrictLegacyExactCall> = serde_json::from_value(wire_old_impl)
        .expect("in-flight old client token must still decode strictly on implement");
    assert!(
        decoded_old_impl
            .iter()
            .any(|c| matches!(c, StrictLegacyExactCall::ProviderTurn { max_turns: 60, .. })),
        "old client on Lite issue-to-pr/implement must receive pre-change budget (60)"
    );
    let old_impl_claims = e
        .open_bound(&auth(), &old_impl.response.run_token, NOW + 5)
        .expect("open old impl token");
    let old_verify = e
        .advance(
            old_impl_claims,
            &NextStepRequest {
                run_token: old_impl.response.run_token.clone(),
                step_seq: old_impl_dir.step_seq,
                stage_id: old_impl_dir.stage_id.clone(),
                receipt: ok(&[DocumentKind::Patch]),
            },
            NOW + 6,
        )
        .expect("old client next -> verify");
    let Decision::Execute(old_verify_dir) = old_verify.response.decision else {
        panic!("expected execute for verify");
    };
    assert_eq!(old_verify_dir.stage_id, "verify");
    assert!(
        old_verify_dir.exact_calls.iter().any(|c| matches!(
            c,
            tamma_brain_protocol::ExactCall::ProviderTurn {
                max_turns: Some(20),
                ..
            }
        )),
        "old client on Lite issue-to-pr/verify must receive pre-change budget (20)"
    );
    let old_verify_claims = e
        .open_bound(&auth(), &old_verify.response.run_token, NOW + 7)
        .expect("open old verify token");
    let old_review = e
        .advance(
            old_verify_claims,
            &NextStepRequest {
                run_token: old_verify.response.run_token.clone(),
                step_seq: old_verify_dir.step_seq,
                stage_id: old_verify_dir.stage_id.clone(),
                receipt: ok(&[DocumentKind::TestReport]),
            },
            NOW + 8,
        )
        .expect("old client next -> review");
    let Decision::Execute(old_review_dir) = old_review.response.decision else {
        panic!("expected execute for review");
    };
    assert_eq!(old_review_dir.stage_id, "review");
    assert!(
        old_review_dir.exact_calls.iter().any(|c| matches!(
            c,
            tamma_brain_protocol::ExactCall::ProviderTurn {
                max_turns: Some(30),
                ..
            }
        )),
        "old client on Lite issue-to-pr/review must receive pre-change budget (30)"
    );

    // Regression fixture covering every pre-change Lite pack stage and Full Brain cell directive
    // (including multi-call `desktop-issue-cycle/accept` tester=24 + reviewer=12).
    let expected_legacy: &[(&str, &str, Role, usize, u16)] = &[
        // Lite packs (pack.json & pack-1.1.0.json)
        ("issue-to-pr", "clarify", Role::Planner, 0, 40),
        ("issue-to-pr", "plan", Role::Planner, 0, 40),
        ("issue-to-pr", "implement", Role::Implementer, 0, 60),
        ("issue-to-pr", "verify", Role::Tester, 0, 20),
        ("issue-to-pr", "repair", Role::Repairer, 0, 40),
        ("issue-to-pr", "review", Role::Reviewer, 0, 30),
        ("bugfix-fast", "reproduce", Role::Tester, 0, 40),
        ("bugfix-fast", "fix", Role::Repairer, 0, 40),
        ("bugfix-fast", "check", Role::Tester, 0, 40),
        ("parallel-feature", "plan", Role::Planner, 0, 40),
        ("parallel-feature", "delegate", Role::Orchestrator, 0, 40),
        ("parallel-feature", "integrate", Role::Implementer, 0, 40),
        ("subtask", "execute", Role::Implementer, 0, 40),
        ("subtask", "check", Role::Tester, 0, 40),
        ("recursive-decompose", "assess", Role::Planner, 0, 40),
        ("recursive-decompose", "split", Role::Planner, 0, 40),
        ("recursive-decompose", "solve", Role::Implementer, 0, 40),
        ("recursive-decompose", "merge", Role::Implementer, 0, 40),
        // Full Brain: DesktopCyclePolicy
        ("desktop-issue-cycle", "plan", Role::Planner, 0, 24),
        ("desktop-issue-cycle", "implement", Role::Implementer, 0, 60),
        ("desktop-issue-cycle", "repair", Role::Repairer, 0, 40),
        ("desktop-issue-cycle", "sync", Role::Implementer, 0, 40),
        ("desktop-issue-cycle", "review", Role::Reviewer, 0, 24),
        ("desktop-issue-cycle", "accept", Role::Tester, 0, 24),
        ("desktop-issue-cycle", "accept", Role::Reviewer, 1, 12),
        ("desktop-subtask", "plan", Role::Planner, 0, 24),
        ("desktop-subtask", "implement", Role::Implementer, 0, 60),
        // Full Brain: DesktopCodingPolicy
        ("desktop-coding", "design", Role::Planner, 0, 24),
        ("desktop-coding", "red", Role::Tester, 0, 40),
        ("desktop-coding", "green", Role::Implementer, 0, 60),
        ("desktop-coding", "red_review", Role::Reviewer, 0, 16),
        ("desktop-coding", "refactor", Role::Implementer, 0, 40),
        ("desktop-coding", "verify", Role::Tester, 0, 24),
        ("desktop-coding", "self_review", Role::Implementer, 0, 24),
        // Full Brain: DesktopDebugPolicy
        ("desktop-debug", "intake", Role::Planner, 0, 12),
        ("desktop-debug", "gather", Role::Tester, 0, 32),
        ("desktop-debug", "instrument", Role::Implementer, 0, 32),
        ("desktop-debug", "reproduce", Role::Tester, 0, 40),
        ("desktop-debug", "hypothesize", Role::Planner, 0, 24),
        ("desktop-debug", "experiment", Role::Implementer, 0, 40),
        ("desktop-debug", "root_cause", Role::Planner, 0, 12),
        ("desktop-debug", "root_cause_review", Role::Reviewer, 0, 16),
        ("desktop-debug", "fix", Role::Implementer, 0, 60),
        ("desktop-debug", "verify", Role::Tester, 0, 24),
        ("desktop-debug", "review", Role::Reviewer, 0, 24),
        // Full Brain: DesktopRequirementsPolicy
        ("desktop-requirements", "assess", Role::Planner, 0, 8),
        ("desktop-requirements", "ask", Role::Planner, 0, 8),
        ("desktop-requirements", "incorporate", Role::Planner, 0, 8),
        ("desktop-requirements", "write", Role::Planner, 0, 16),
        // Full Brain: DesktopTriagePolicy
        ("desktop-triage", "triage.context", Role::Planner, 0, 24),
        ("desktop-triage", "ambiguity.score", Role::Planner, 0, 8),
        ("desktop-triage", "ambiguity.ask", Role::Planner, 0, 8),
        ("desktop-triage", "ambiguity.fold", Role::Planner, 0, 8),
        ("desktop-triage", "decision.ac", Role::Planner, 0, 8),
        ("desktop-triage", "decision.draft", Role::Planner, 0, 12),
        (
            "desktop-triage",
            "decision.review.architect",
            Role::Reviewer,
            0,
            16,
        ),
        ("desktop-triage", "split.decompose", Role::Planner, 0, 16),
        // Shared DesktopReviewSettle stages
        ("desktop-issue-cycle", "settle", Role::Reviewer, 0, 8),
        (
            "desktop-issue-cycle",
            "settle_orchestrator",
            Role::Orchestrator,
            0,
            8,
        ),
        (
            "desktop-coding",
            "settle_orchestrator",
            Role::Orchestrator,
            0,
            8,
        ),
        // Unknown future stage falls back to 40
        (
            "unknown-workflow",
            "unknown-stage",
            Role::Planner,
            0,
            crate::engine::LEGACY_DEFAULT_MAX_TURNS,
        ),
    ];
    for &(wf, st, role, idx, want) in expected_legacy {
        assert_eq!(
            crate::engine::legacy_max_turns_for_call(wf, st, role, idx),
            want,
            "legacy max_turns mismatch for ({wf}, {st}, {role:?}, call #{idx})"
        );
    }

    // Verify `finalize_directive` assigns distinct legacy limits to multi-call `accept` stage:
    let mut accept_claims = e
        .open_bound(&auth(), &old_start.run_token, NOW + 9)
        .expect("open claims");
    accept_claims.workflow_id = "desktop-issue-cycle".into();
    accept_claims.optional_max_turns = false;
    let wm = crate::watermark::Watermarker::new(b"test-watermark-key-32-bytes-long!").expect("wm");
    let accept_dir = crate::engine::finalize_directive(
        &wm,
        &accept_claims,
        crate::engine::DirectiveParts {
            step_id: "s-accept".into(),
            stage_id: "accept",
            role: Role::Reviewer,
            tier: ModelTier::Frontier,
            brief: "accept".into(),
            acceptance_checks: &[],
            exact_calls: &[
                tamma_brain_protocol::ExactCall::ProviderTurn {
                    role: Role::Tester,
                    tier: ModelTier::Balanced,
                    allowed_tools: vec!["read".into(), "grep".into(), "glob".into()],
                    max_turns: None,
                    timeout_ms: None,
                },
                tamma_brain_protocol::ExactCall::ProviderTurn {
                    role: Role::Reviewer,
                    tier: ModelTier::Frontier,
                    allowed_tools: vec!["read".into(), "grep".into(), "glob".into()],
                    max_turns: None,
                    timeout_ms: None,
                },
            ],
            max_retries: 2,
            pack_version: "elsa@1.0.0",
            workflow_version: "desktop-issue-cycle@5",
            step_kind: None,
            narration: None,
            timeout_ms: None,
            poll_interval_ms: None,
            retry_policy: None,
            approval_policy: None,
            output_schema: None,
            review_vote: None,
        },
        NOW + 10,
    )
    .expect("finalize accept");
    assert_eq!(
        accept_dir.exact_calls,
        vec![
            tamma_brain_protocol::ExactCall::ProviderTurn {
                role: Role::Tester,
                tier: ModelTier::Balanced,
                allowed_tools: vec!["read".into(), "grep".into(), "glob".into()],
                max_turns: Some(24),
                timeout_ms: None,
            },
            tamma_brain_protocol::ExactCall::ProviderTurn {
                role: Role::Reviewer,
                tier: ModelTier::Frontier,
                allowed_tools: vec!["read".into(), "grep".into(), "glob".into()],
                max_turns: Some(12),
                timeout_ms: None,
            },
        ]
    );

    // 2) New client (declaring `optional_max_turns` on plain v1 — no protocol_version) receives omitted `max_turns`:
    let new_v1_start = e
        .start_run(
            &auth(),
            &StartRunRequest {
                workflow_id: "issue-to-pr".into(),
                issue: IssueContext {
                    title: "New v1 client".into(),
                    summary: "No cap on plain v1 start".into(),
                    labels: vec![],
                    language: None,
                },
                client_request_id: None,
                protocol_version: None,
                client_facts: None,
                run_context: None,
                capabilities: Some(vec![
                    tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
                ]),
            },
            NOW,
        )
        .expect("new v1 client start");
    let wire_new_v1 = serde_json::to_value(
        &new_v1_start
            .directive
            .as_ref()
            .expect("directive")
            .exact_calls,
    )
    .expect("ser");
    assert!(
        wire_new_v1
            .as_array()
            .expect("array")
            .iter()
            .all(|c| c.get("max_turns").is_none()),
        "plain v1 client declaring optional_max_turns must omit max_turns: {wire_new_v1}"
    );

    // 3) New client (declaring `optional_max_turns` on v2) receives omitted `max_turns` (no cap):
    let new_start = e
        .start_run(
            &auth(),
            &StartRunRequest {
                workflow_id: "issue-to-pr".into(),
                issue: IssueContext {
                    title: "New client".into(),
                    summary: "No cap".into(),
                    labels: vec![],
                    language: None,
                },
                client_request_id: None,
                protocol_version: Some("v2".into()),
                client_facts: None,
                run_context: None,
                capabilities: Some(vec![
                    "file_issue".into(),
                    tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into(),
                ]),
            },
            NOW,
        )
        .expect("new client start");
    let wire_new_start =
        serde_json::to_value(&new_start.directive.as_ref().expect("directive").exact_calls)
            .expect("ser");
    assert!(
        wire_new_start
            .as_array()
            .expect("array")
            .iter()
            .all(|c| c.get("max_turns").is_none()),
        "new client must not get a silently re-imposed max_turns: {wire_new_start}"
    );
    let new_claims = e
        .open_bound(&auth(), &new_start.run_token, NOW + 1)
        .expect("open new v5 token");
    assert!(new_claims.optional_max_turns);
    let new_next = e
        .advance(
            new_claims,
            &NextStepRequest {
                run_token: new_start.run_token.clone(),
                step_seq: new_start.directive.as_ref().expect("directive").step_seq,
                stage_id: new_start
                    .directive
                    .as_ref()
                    .expect("directive")
                    .stage_id
                    .clone(),
                receipt: ok(&[DocumentKind::Plan]),
            },
            NOW + 2,
        )
        .expect("new client next");
    let Decision::Execute(new_next_dir) = new_next.response.decision else {
        panic!("expected execute");
    };
    let wire_new_next = serde_json::to_value(&new_next_dir.exact_calls).expect("ser");
    assert!(
        wire_new_next
            .as_array()
            .expect("array")
            .iter()
            .all(|c| c.get("max_turns").is_none()),
        "new client next_step must stay unlimited: {wire_new_next}"
    );
}

#[test]
fn directive_hash_covers_every_v3_field() {
    use tamma_brain_protocol::{
        ImportanceLevel, NarrationCue, StepApprovalMode, StepApprovalPolicy, StepKind,
        StepRetryPolicy,
    };
    let e = engine();
    let (_, started) = start(&e, "bugfix-fast");
    let claims = e
        .open_bound(&auth(), &started.run_token, NOW + 1)
        .expect("open claims");
    let wm = crate::watermark::Watermarker::new(b"test-watermark-key-32-bytes-long!").expect("wm");
    let calls = [ExactCall::ProviderTurn {
        role: Role::Developer,
        tier: ModelTier::Balanced,
        allowed_tools: vec!["read".into()],
        max_turns: Some(4),
        timeout_ms: None,
    }];
    let base = || crate::engine::DirectiveParts {
        step_id: "s-1".into(),
        stage_id: "implement",
        role: Role::Developer,
        tier: ModelTier::Balanced,
        brief: "do it".into(),
        acceptance_checks: &[],
        exact_calls: &calls,
        max_retries: 1,
        pack_version: "elsa@1.0.0",
        workflow_version: "desktop-work@1",
        step_kind: None,
        narration: None,
        timeout_ms: None,
        poll_interval_ms: None,
        retry_policy: None,
        approval_policy: None,
        output_schema: None,
        review_vote: None,
    };
    let hash = |p: crate::engine::DirectiveParts<'_>| {
        crate::engine::finalize_directive(&wm, &claims, p, NOW + 1)
            .expect("finalize")
            .directive_hash
    };
    let h0 = hash(base());
    assert_eq!(h0, hash(base()), "hash is deterministic");
    let variants: Vec<crate::engine::DirectiveParts<'_>> = vec![
        crate::engine::DirectiveParts {
            step_kind: Some(StepKind::ProviderTurn),
            ..base()
        },
        crate::engine::DirectiveParts {
            narration: Some(NarrationCue {
                label: "Fixing".into(),
                message: "Working on the fix.".into(),
                why: None,
                importance: ImportanceLevel::Normal,
            }),
            ..base()
        },
        crate::engine::DirectiveParts {
            timeout_ms: Some(60_000),
            ..base()
        },
        crate::engine::DirectiveParts {
            poll_interval_ms: Some(5_000),
            ..base()
        },
        crate::engine::DirectiveParts {
            retry_policy: Some(StepRetryPolicy {
                max_retries: 2,
                backoff_base_ms: 100,
                backoff_max_ms: 1_000,
                max_turn_resumes: 1,
            }),
            ..base()
        },
        crate::engine::DirectiveParts {
            approval_policy: Some(StepApprovalPolicy {
                mode: StepApprovalMode::AlwaysAsk,
                action_id: Some("test.run".into()),
                action_level: Some(30),
            }),
            ..base()
        },
        crate::engine::DirectiveParts {
            output_schema: Some("triage-vote.v1".into()),
            ..base()
        },
        crate::engine::DirectiveParts {
            review_vote: Some(true),
            ..base()
        },
    ];
    let mut seen = std::collections::HashSet::from([h0.clone()]);
    for v in variants {
        let h = hash(v);
        assert!(seen.insert(h), "every v3 field changes directive_hash");
    }
    // The v3 fields reach the public directive as given.
    let d = crate::engine::finalize_directive(
        &wm,
        &claims,
        crate::engine::DirectiveParts {
            step_kind: Some(StepKind::VerifyGate),
            review_vote: Some(false),
            approval_policy: Some(StepApprovalPolicy {
                mode: StepApprovalMode::Auto,
                action_id: None,
                action_level: None,
            }),
            ..base()
        },
        NOW + 1,
    )
    .expect("finalize");
    assert_eq!(d.step_kind, Some(StepKind::VerifyGate));
    assert_eq!(d.review_vote, Some(false));
    assert_eq!(
        d.approval_policy.map(|p| p.mode),
        Some(StepApprovalMode::Auto)
    );
}
