use crate::sample;
use std::sync::Arc;

use tamma_brain_protocol::{
    ActionOutcome, AnsweredBy, ChildRunSummary, DocumentKind, DocumentSummary, ExactCall,
    ModelOffer, ProviderOffer, ReceiptStatus, RespondRequest, ResumeState,
};

use super::*;
use crate::pack::CompiledPack;

const NOW: u64 = 1_800_000_000_000;

fn engine() -> Engine {
    let reg = Arc::new(sample::registry(NOW).expect("pack"));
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
        assumptions: None,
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
        refusal: None,
        dispute: None,
        verification: None,
        filed_issue: None,
        assumptions: None,
        acceptance: None,
        review_issues: None,
        coding: None,
        debug: None,
        requirements: None,
        status: ReceiptStatus::Succeeded,
        documents: kinds.iter().map(|k| doc(*k, "done")).collect(),
        tests_passed: Some(true),
        lint_passed: Some(true),
        checks_absent: Vec::new(),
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
        executed_role: None,
        result: None,
        items: None,
        hashes: None,
        calls: None,
        reason_code: None,
        votes: None,
        targets: None,
        report: None,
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
        refusal: None,
        dispute: None,
        verification: None,
        filed_issue: None,
        assumptions: None,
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
        checks_absent: Vec::new(),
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
        executed_role: None,
        result: None,
        items: None,
        hashes: None,
        calls: None,
        reason_code: None,
        votes: None,
        targets: None,
        report: None,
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
                capabilities: Some(vec![
                    tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
                ]),
                run_context: None,
                workflow_id: workflow.into(),
                issue: issue(),
                client_request_id: None,
                protocol_version: protocol_version.map(str::to_string),
                inputs: None,
                measured_failure: None,
            },
            NOW,
        )
        .expect("start");
    (
        Run {
            sealed: resp.run_token.clone(),
            seq: resp.directive.step_seq,
            stage: resp.directive.stage_id.clone(),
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
    // A v1 client (no protocol_version) is pinned to sample@1.0.0, the
    // newest pack whose workflow supports v1, and completes there.
    let (mut run, resp) = start(&e, "sample-main");
    assert_eq!(resp.protocol_version, "v1");
    assert_eq!(resp.directive.stage_id, "outline");
    assert_eq!(resp.pack_version, "sample@1.0.0");
    assert_eq!(resp.workflow_version, "1.0.0");
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "build");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "probe");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "look");
    match step(&e, &mut run, ok(&[Review])) {
        Decision::Complete(s) => {
            assert_eq!(s.steps_executed, 4);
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
        stage_id: "look".into(),
        receipt: ok(&[Review]),
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 2),
        Err(CoreError::Conflict(_))
    ));
}

#[test]
fn failed_check_and_review_revise_loops() {
    let e = engine();
    let (mut run, _) = start(&e, "sample-main");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    // the check fails → build → check
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "build");
    let d = step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&d), "probe");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "look");
    // review requests changes → back to build
    let mut rev = ok(&[Review]);
    rev.review_approved = Some(false);
    assert_eq!(stage_of(&step(&e, &mut run, rev)), "build");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(claims.loop_count, 2);
}

#[test]
fn missing_requirements_retry_until_satisfied() {
    let e = engine();
    let (mut run, _) = start(&e, "sample-main");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    // build without a patch: keeps retrying past legacy max_retries until satisfied.
    for attempt in 2..=6 {
        let d = step(&e, &mut run, ok(&[Summary]));
        match &d {
            Decision::Execute(x) => {
                assert_eq!(x.stage_id, "build");
                assert!(
                    x.compiled_brief.contains(&format!("Attempt {attempt}\n")),
                    "{}",
                    x.compiled_brief
                );
            }
            other => panic!("{}", kind(other)),
        }
    }
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "probe");
}

#[test]
fn repair_loops_continue_past_legacy_loop_budget() {
    let e = engine();
    let (mut run, _) = start(&e, "sample-main");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    // build ↔ check ping-pong: continues past 4+ backward edges until tests pass.
    for _ in 0..8 {
        assert_eq!(stage_of(&step(&e, &mut run, failed())), "build");
        assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "probe");
    }
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(claims.loop_count, 8);
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "look");
    assert!(matches!(
        step(&e, &mut run, ok(&[Review])),
        Decision::Complete(_)
    ));
}

#[test]
fn blocked_escalates_immediately() {
    let e = engine();
    let (mut run, _) = start(&e, "sample-main");
    let mut r = ok(&[]);
    r.status = ReceiptStatus::Blocked;
    assert!(matches!(step(&e, &mut run, r), Decision::Escalate(x) if x.reason_code == "blocked"));
}

#[test]
fn out_of_order_and_binding_rejected() {
    let e = engine();
    let (run, _) = start(&e, "sample-main");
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
    req.stage_id = "look".into();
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
    let (_, resp) = start(&e, "sample-main");
    let brief = &resp.directive.compiled_brief;
    assert!(!brief.contains("{{") && !brief.contains("}}"));
    for other_stage in ["build", "probe", "look"] {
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
    assert_eq!(who.step_id, resp.directive.step_id);
    assert_eq!(who.watermark_id, resp.directive.watermark_id);
}

#[test]
fn directives_carry_exact_calls() {
    let e = engine();
    let (mut run, resp) = start(&e, "sample-main");
    // Synthesised default for an un-authored stage.
    assert!(matches!(
        resp.directive.exact_calls.as_slice(),
        [ExactCall::ProviderTurn {
            role: Role::Planner,
            tier: ModelTier::Fast,
            ..
        }]
    ));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    let d = step(&e, &mut run, ok(&[Patch]));
    match d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "probe");
            assert!(x.exact_calls.iter().any(|c| matches!(c,
                ExactCall::VerifyGate { gate_id, required_checks, .. } if gate_id == "sample-gate" && required_checks == &["tests", "lint"])));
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
    let receipt = if pass {
        ok(&[DocumentKind::Patch])
    } else {
        let mut r = ok(&[DocumentKind::Patch]);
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
        summary_id: None,
    }
}

fn to_fanout(e: &Engine) -> (Run, SpawnSubWorkflows) {
    let (mut run, _) = start(e, "sample-fanout");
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
    assert_eq!(spawn.stage_id, "hand_out");
    assert_eq!(spawn.children.len(), 2);
    for c in &spawn.children {
        assert_eq!(c.depth, 1);
        assert_eq!(c.workflow_id, "sample-part");
        assert_eq!(c.directive.pack_version, "sample@1.0.0");
        assert!(c.directive.compiled_brief.contains("sample part"));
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
            assert_eq!(x.stage_id, "join");
            assert!(x.compiled_brief.contains("Child runs: 2 of 2 completed"));
        }
        other => panic!("{}", kind(other)),
    }
    assert!(matches!(
        step(&e, &mut run, ok(&[DocumentKind::Summary])),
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
    let (mut run, _) = start(&e, "sample-nested");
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
                assert_eq!(d.stage_id, "direct");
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
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_0_0).expect("json");
    let wfs = v["workflows"].as_array_mut().expect("arr");
    let rd = wfs
        .iter_mut()
        .find(|w| w["workflow_id"] == "sample-nested")
        .expect("wf");
    rd["stages"][1]["on_depth_limit"] = "halt".into();
    rd["stages"][0]["on_fail"] = serde_json::json!({"goto": "direct"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start(&e, "sample-nested");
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
            capabilities: Some(vec![
                tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
            ]),
            run_context: None,
            workflow_id: "sample-part".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
            inputs: None,
            measured_failure: None,
        },
        NOW,
    );
    assert!(matches!(r, Err(CoreError::NotFound(_))));
    let r = e.start_run(
        &auth(),
        &StartRunRequest {
            capabilities: Some(vec![
                tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
            ]),
            run_context: None,
            workflow_id: "custom-user-flow".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
            inputs: None,
            measured_failure: None,
        },
        NOW,
    );
    assert!(matches!(r, Err(CoreError::NotFound(_))));
}

#[test]
fn evaluate_scores_and_autonomy_dial() {
    let e = engine();
    let (run, _) = start(&e, "sample-main");
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let mut req = EvaluateRequest {
        run_token: run.sealed.clone(),
        kind: EvaluateKind::Ambiguity,
        autonomy: AutonomyLevel::Autonomous,
        issue: Some(IssueContext {
            assumptions: None,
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
        assumptions: None,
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
    let (mut run, _) = start(&e, "sample-main");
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
    let (mut run2, _) = start(&e, "sample-main");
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
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));

    let mut v: serde_json::Value = serde_json::from_str(sample::LATEST).expect("json");
    v["version"] = "2.0.0".into();
    v["workflows"][0]["version"] = "2.0.0".into();
    let v2 = CompiledPack::compile(&v.to_string(), &|_| None).expect("v2");
    e.registry()
        .publish(v2, false, vec![], NOW)
        .expect("publish");

    // Old run continues on 1.1.1.
    match step(&e, &mut run, ok(&[Plan])) {
        Decision::Execute(d) => {
            assert_eq!(d.pack_version, "sample@1.1.1");
            assert_eq!(d.workflow_version, "1.1.1");
        }
        other => panic!("{}", kind(&other)),
    }
    // New v2 run gets v2.
    let (_, resp) = start_with(&e, "sample-main", Some("v2"));
    assert_eq!(resp.pack_version, "sample@2.0.0");
    assert_eq!(resp.workflow_version, "2.0.0");

    e.registry().retire("sample@1.1.1").expect("retire");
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
    let (run, _) = start(&e, "sample-main");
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
    assert_eq!(stage_of(&out.response.decision), "build");
    // Fresh step token is anchored to `now`, not `run_started_ms`.
    let reopened = e
        .open_bound(&auth(), &out.response.run_token, NOW + 60_000)
        .expect("fresh token");
    assert_eq!(reopened.step_seq, 2);

    // 40+ total steps do not halt unfinished work.
    let mut many = claims;
    many.total_steps = 120;
    let out = e.advance(many, &req, NOW).expect("advance");
    assert_eq!(stage_of(&out.response.decision), "build");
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
        reason_code: None,
        answer: None,
        answered_by: Some(AnsweredBy::User),
        resume_state: None,
        step_waits_for_person: None,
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

/// Drive a v2 sample-main run up to its first delivery stage (`send`).
fn main_at_send(e: &Engine) -> Run {
    let (mut run, resp) = start_with(e, "sample-main", Some("v2"));
    assert_eq!(resp.protocol_version, "v2");
    let active = e.registry().active().expect("active");
    assert_eq!(resp.pack_version, active.version_tag);
    use DocumentKind::*;
    assert_eq!(stage_of(&step(e, &mut run, ok(&[Plan]))), "build");
    assert_eq!(stage_of(&step(e, &mut run, ok(&[Patch]))), "probe");
    assert_eq!(stage_of(&step(e, &mut run, ok(&[TestReport]))), "look");
    let push = match step(e, &mut run, ok(&[Review])) {
        Decision::Execute(d) => d,
        other => panic!("expected push, got {}", kind(&other)),
    };
    assert_eq!(push.stage_id, "send");
    assert_eq!(
        push.exact_calls,
        vec![ExactCall::GitAction {
            action_key: "push".into(),
            base_ref: None,
            allow_detached: None,
            params: None,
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
    let mut run = main_at_send(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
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
    let mut run = main_at_send(&e);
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
                stage_id: "send".into(),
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
            assert_eq!(x.stage_id, "send");
            assert!(x.compiled_brief.contains("send:approve"));
        }
        other => panic!("expected execute, got {}", kind(other)),
    }
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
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
    let mut run = main_at_send(&e);
    step(&e, &mut run, act("push", ActionOutcome::Done));
    assert_eq!(
        stage_of(&step(
            &e,
            &mut run,
            act("open_pull_request", ActionOutcome::Denied)
        )),
        "fold"
    );
    let s = summary_of(step(&e, &mut run, act("merge", ActionOutcome::Done)));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));

    // Push denied and merge denied → a clear `not_delivered` finish, not a failure.
    let mut run = main_at_send(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Denied))),
        "fold"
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
    let mut run = main_at_send(&e);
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
        "fold"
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
fn quick_merges_first_and_falls_back_to_a_pull_request() {
    let e = engine();
    use DocumentKind::*;
    let (mut run, resp) = start_with(&e, "sample-quick", Some("v2"));
    assert_eq!(resp.pack_version, "sample@1.1.1");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "mend");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "recheck");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "fold");
    assert_eq!(
        stage_of(&step(&e, &mut run, act("merge", ActionOutcome::Denied))),
        "send"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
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
    let mut run = main_at_send(&e);
    // An outcome for a different action is a failed attempt (stage retried).
    assert_eq!(
        stage_of(&step(&e, &mut run, act("merge", ActionOutcome::Done))),
        "send"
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
        "send"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
    );

    // action_outcome outside a deliver stage is rejected.
    let (mut run2, _) = start_with(&e, "sample-main", Some("v2"));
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
        "build"
    );
}

#[test]
fn v2_blocked_respond_resume_carries_guidance() {
    let e = engine();
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run, blocked));
    assert_eq!(wait.stage_id, "outline");
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert_eq!(wait.reason_code.as_deref(), Some("blocked"));
    assert!(wait.options.iter().any(|o| o.id == "resume"));
    assert!(wait.action_key.is_none());

    let mut req = respond_req(&run, Some(&wait.wait_id), Some("resume"));
    req.answer = Some("Target main and preserve legacy error codes".into());
    req.answered_by = Some(AnsweredBy::Auto);
    match respond(&e, req, &mut run, NOW + 20) {
        Decision::Execute(d) => {
            assert_eq!(d.stage_id, "outline");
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
    // Lite closes no quiet run, so it takes no report about one.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 22).expect("open");
    let mut card = respond_req(&run, None, None);
    card.resume_state = Some(ResumeState::Interrupted);
    card.step_waits_for_person = Some(true);
    assert!(matches!(
        e.respond(claims, &card, NOW + 22),
        Err(CoreError::BadRequest(m)) if m.contains("full Brain")
    ));
}

#[test]
fn v1_runs_never_wait_and_resume_like_elsa() {
    let e = engine();
    // A v1 client is pinned to sample@1.0.0 and gets a terminal escalate.
    let (mut run, resp) = start(&e, "sample-main");
    assert_eq!(resp.protocol_version, "v1");
    assert_eq!(resp.pack_version, "sample@1.0.0");
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    assert_eq!(kind(&step(&e, &mut run, blocked)), "escalate");

    // There is never a wait to answer on v1.
    let (mut run, _) = start(&e, "sample-quick");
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
            assert_eq!(d.stage_id, "mend");
            assert!(!d.compiled_brief.contains("restarted the app"));
        }
        other => panic!("expected execute, got {}", kind(&other)),
    }
    // Even past the legacy 30-min window, resuming still continues the work.
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Suspended);
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000 + 1_800_000)),
        "mend"
    );
}

#[test]
fn resume_state_is_refused_while_waiting_for_children() {
    let e = engine();
    let (mut run, _) = start(&e, "sample-fanout");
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
    for wf in ["sample-fanout", "sample-nested"] {
        let r = e.start_run(
            &auth(),
            &StartRunRequest {
                capabilities: Some(vec![
                    tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
                ]),
                run_context: None,
                workflow_id: wf.into(),
                issue: issue(),
                client_request_id: None,
                protocol_version: Some("v2".into()),
                inputs: None,
                measured_failure: None,
            },
            NOW,
        );
        assert!(matches!(r, Err(CoreError::NotFound(_))), "{wf} on v2");
        let (_, resp) = start(&e, wf);
        assert_eq!(resp.pack_version, "sample@1.0.0", "{wf} on v1");
    }
}

#[test]
fn suspension_and_human_wait_continue_past_legacy_windows() {
    let e = engine();
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));

    // Resume an interrupted run after 1 min.
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Interrupted);
    req.answer = Some("resuming after restart".into());
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000)),
        "outline"
    );

    // Resume a suspended run after 3 hours (past legacy 30-min window) → still executes!
    let mut req = respond_req(&run, None, None);
    req.resume_state = Some(ResumeState::Suspended);
    assert_eq!(
        stage_of(&respond(&e, req, &mut run, NOW + 60_000 + 3 * 3_600_000)),
        "outline"
    );

    // A human wait has no deadline (`expires_at_ms == 0`) and stays answerable
    // past the old 30m wait TTL and 24h run TTL (up to HWM retention).
    let (mut run2, _) = start_with(&e, "sample-main", Some("v2"));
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
    assert_eq!(stage_of(&out.response.decision), "outline");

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
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "look");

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
    assert_eq!(stage_of(&respond(&e, req, &mut run, NOW + 10)), "send");
}

#[test]
fn in_flight_reference_1_0_completes_while_1_1_is_active() {
    // Start a run while 1.0.0 is active, then publish 1.1.0; the 1.0.0 run
    // finishes cleanly even when Planner emits Plan for the first step.
    let reg = Arc::new(PlaybookRegistry::new(sample::v1_0_0().expect("1.0"), NOW));
    let e = Engine::new(
        reg.clone(),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run_1_0, resp_1_0) = start(&e, "sample-main");
    assert_eq!(resp_1_0.pack_version, "sample@1.0.0");

    // Publish 1.1.0 as active (1.0.0 becomes draining).
    reg.publish(sample::latest().expect("1.1"), false, vec![], NOW + 1)
        .expect("publish 1.1");

    // New v2 run gets 1.1.0; new v1 run pins to 1.0.0.
    let (_, resp_1_1) = start_with(&e, "sample-main", Some("v2"));
    assert_eq!(resp_1_1.pack_version, "sample@1.1.1");
    let (_, resp_v1) = start(&e, "sample-main");
    assert_eq!(resp_v1.pack_version, "sample@1.0.0");

    // In-flight 1.0.0 run completes on 1.0.0; Plan alias satisfies the first step's summary requirement.
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[Plan]))), "build");
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[Patch]))), "probe");
    assert_eq!(stage_of(&step(&e, &mut run_1_0, ok(&[TestReport]))), "look");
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
    let (mut run, resp) = start(&e, "sample-main");
    assert_eq!(resp.pack_version, "sample@1.0.0");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "look");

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
        assert_eq!(stage_of(&step(&e, &mut run, missing.clone())), "look");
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
    let mut run = main_at_send(&e);
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "send");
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
        "fold"
    );

    // The merge fails too; using its fallback completes as not_delivered.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "fold");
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
    let (mut run2, _) = start_with(&e, "sample-main", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(&e, &mut run2, blocked));
    assert!(!wait.options.iter().any(|o| o.id == "use_fallback"));
}

#[test]
fn use_fallback_is_not_offered_when_the_denied_route_escalates() {
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_1_0).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "sample-main")
        .expect("wf");
    let push = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "send")
        .expect("push");
    push["on_denied"] = "escalate".into();
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let mut run = main_at_send(&e);
    // Without a non-escalating fallback, failed attempts keep retrying.
    for _ in 0..3 {
        assert_eq!(stage_of(&step(&e, &mut run, failed())), "send");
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
    let mut run = main_at_send(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
    );
    // First failure retries open_pr; second opens non-terminal fallback wait.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "propose");
    let wait = await_of(step(&e, &mut run, failed()));
    assert_eq!(wait.stage_id, "propose");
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
        "fold"
    );
    let s = summary_of(step(&e, &mut run, act("merge", ActionOutcome::Done)));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
}

#[test]
fn non_terminal_on_exhausted_goto_recovery_is_followed() {
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_1_0).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "sample-main")
        .expect("wf");
    let build = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "build")
        .expect("build");
    build["max_retries"] = 2.into();
    build["on_exhausted"] = serde_json::json!({"goto": "outline"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "build");
    // Two retries, then follows non-terminal `on_exhausted: goto outline`.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "build");
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "build");
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "outline");
}

#[test]
fn max_retries_zero_with_on_exhausted_goto_follows_recovery_immediately() {
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_1_0).expect("json");
    let wf = v["workflows"]
        .as_array_mut()
        .expect("wfs")
        .iter_mut()
        .find(|w| w["workflow_id"] == "sample-main")
        .expect("wf");
    let build = wf["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "build")
        .expect("build");
    build["max_retries"] = 0.into();
    build["on_fail"] = "retry".into();
    build["on_exhausted"] = serde_json::json!({"goto": "outline"});
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "build");
    // With `max_retries = 0` and non-terminal `on_exhausted = goto outline`,
    // the very first failure follows the recovery route instead of looping.
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "outline");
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
        let d = step_at(&e, &mut r, ok(&[DocumentKind::Patch]), at + 1);
        assert!(matches!(d, Decision::Complete(_)));
        ChildRunSummary {
            child_run_id: sp.child_run_id.clone(),
            outcome: ChildOutcome::Completed,
            completion_proof: r.sealed,
            summary_id: None,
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
        "join"
    );
    assert!(matches!(
        step_at(&e, &mut parent, ok(&[DocumentKind::Summary]), fan_in_at + 1),
        Decision::Complete(_)
    ));
}

#[test]
fn step_seq_overflow_is_rejected_and_steps_executed_tracks_past_u16_max() {
    let e = engine();
    let (run, _) = start_with(&e, "sample-main", Some("v2"));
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
    let mut run2 = main_at_send(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run2, act("push", ActionOutcome::Done))),
        "propose"
    );
    let mut claims = e.open_bound(&auth(), &run2.sealed, NOW + 1).expect("open");
    claims.total_steps = u32::from(u16::MAX);
    claims.step_seq = 70_000;
    let req = NextStepRequest {
        run_token: run2.sealed.clone(),
        step_seq: 70_000,
        stage_id: "propose".into(),
        receipt: act("open_pull_request", ActionOutcome::Done),
    };
    let out = e.advance(claims, &req, NOW + 2).expect("complete");
    let s = summary_of(out.response.decision);
    assert_eq!(s.steps_executed, 70_000);
}

#[test]
fn explicit_cancel_halts_active_run_and_rejects_already_finished() {
    let e = engine();
    let (run, _) = start_with(&e, "sample-main", Some("v2"));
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
fn main_works_until_done_past_steps_loops_retries_and_time() {
    let e = engine();
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    let mut advance_clock = || {
        now += 45 * 60_000; // 45 min per step (within 2h step_ttl_ms, crosses > 30h total)
        now
    };

    // Clarify retries 4 times before succeeding.
    for _ in 0..4 {
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "outline");
    }
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Plan]), t)), "build");

    // 5 full review-revision rounds, each with multiple build retries and failed checks.
    for _ in 0..5 {
        for _ in 0..3 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "build");
        }
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "probe");

        for _ in 0..2 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "build");
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "build");
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "probe");
        }
        let t = advance_clock();
        assert_eq!(
            stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
            "look"
        );
        let mut revise = ok(&[Review]);
        revise.review_approved = Some(false);
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, revise, t)), "build");
    }

    // Final pass through build, check, review and delivery.
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "probe");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "look"
    );
    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Review]), t)), "send");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, act("push", ActionOutcome::Done), t)),
        "propose"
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
fn quick_works_until_done_past_steps_loops_retries_and_time() {
    let e = engine();
    let (mut run, _) = start_with(&e, "sample-quick", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    let mut advance_clock = || {
        now += 30 * 60_000; // 30 min per step (within 1h step_ttl_ms, crosses > 24h total)
        now
    };

    // Reproduce retries 4 times before succeeding.
    for _ in 0..4 {
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "mend");
    }
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "mend"
    );

    // 10 fix/check loops with 3 fix retries per loop (> 50 steps total, > 24h elapsed).
    for _ in 0..10 {
        for _ in 0..3 {
            let t = advance_clock();
            assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "mend");
        }
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "recheck");
        let t = advance_clock();
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), t)), "mend");
    }

    let t = advance_clock();
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), t)), "recheck");
    let t = advance_clock();
    assert_eq!(
        stage_of(&step_at(&e, &mut run, ok(&[TestReport]), t)),
        "fold"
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
    // Mirrors the already-signed production R2 sample@1.1.0 bundle, which
    // still carries finite numeric caps in its signed JSON.
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_1_0).expect("json");
    for wf in v["workflows"].as_array_mut().expect("wfs") {
        wf["limits"]["max_total_steps"] = 20.into();
        wf["limits"]["max_loops"] = 2.into();
        wf["limits"]["run_ttl_ms"] = 86_400_000u64.into();
        wf["limits"]["wait_ttl_ms"] = 1_800_000u64.into();
        wf["limits"]["suspension_ttl_ms"] = 1_800_000u64.into();
        for st in wf["stages"].as_array_mut().expect("stages") {
            if st["kind"] != "probe" {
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

    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    use DocumentKind::*;
    let mut now = NOW;
    // Past 24h run_ttl_ms, 20 max_total_steps, 2 max_loops, and 1 max_retries.
    for _ in 0..3 {
        now += 60 * 60_000;
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), now)), "outline");
    }
    now += 60 * 60_000;
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Plan]), now)), "build");
    now += 60 * 60_000;
    assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), now)), "probe");
    for _ in 0..12 {
        now += 60 * 60_000;
        assert_eq!(stage_of(&step_at(&e, &mut run, failed(), now)), "build");
        now += 60 * 60_000;
        assert_eq!(stage_of(&step_at(&e, &mut run, ok(&[Patch]), now)), "probe");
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
    assert_eq!(stage_of(&out.response.decision), "probe");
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

/// Build → probe → look on a run that was sent back from delivery, back to `send`.
fn build_round_to_send(e: &Engine, run: &mut Run) {
    use DocumentKind::*;
    assert_eq!(stage_of(&step(e, run, ok(&[Patch]))), "probe");
    assert_eq!(stage_of(&step(e, run, ok(&[TestReport]))), "look");
    assert_eq!(stage_of(&step(e, run, ok(&[Review]))), "send");
}

/// The benchmark case: the done checks fail at delivery. The run does not retry the same
/// delivery or wait for the person; it goes back to `build` (where the check sends a
/// failure), then through the check and the review to delivery again.
#[test]
fn failed_done_checks_at_delivery_go_back_to_build() {
    let e = engine();
    let mut run = main_at_send(&e);
    let build = match step(&e, &mut run, premerge_failed()) {
        Decision::Execute(d) => d,
        other => panic!("expected build, got {}", kind(&other)),
    };
    assert_eq!(build.stage_id, "build");
    // The repair brief says why it was sent back (the Desktop adds what failed locally).
    assert!(
        build.compiled_brief.contains(PREMERGE_FAILED),
        "{}",
        build.compiled_brief
    );
    build_round_to_send(&e, &mut run);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
    );
    let s = summary_of(step(
        &e,
        &mut run,
        act("open_pull_request", ActionOutcome::Done),
    ));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));

    // The same at the local merge (the stage that paused in the benchmark).
    let mut run = main_at_send(&e);
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Denied))),
        "fold"
    );
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "build");

    // sample-quick sends it back to `mend`, where its `recheck` stage sends a failure.
    use DocumentKind::*;
    let (mut run, _) = start_with(&e, "sample-quick", Some("v2"));
    step(&e, &mut run, ok(&[TestReport]));
    step(&e, &mut run, ok(&[Patch]));
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "fold");
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "mend");
}

/// Repair rounds after failed done checks share the run's loop budget (`max_loops`). Once it
/// is spent the person is asked, with a question that says the done checks still fail; they
/// can allow one more repair round, take the delivery fallback, or cancel.
#[test]
fn failed_done_checks_wait_for_the_person_once_the_loop_budget_is_spent() {
    let e = engine();
    let mut run = main_at_send(&e);
    let max_loops = e
        .registry()
        .resolve_pinned("sample@1.1.1", "sample-main", "1.1.1")
        .expect("pack")
        .1
        .limits
        .max_loops;
    let mut rounds = 0;
    let wait = loop {
        match step(&e, &mut run, premerge_failed()) {
            Decision::Execute(d) => {
                assert_eq!(d.stage_id, "build");
                rounds += 1;
                assert!(rounds <= max_loops, "repair rounds are bounded");
                build_round_to_send(&e, &mut run);
            }
            other => break await_of(other),
        }
    };
    assert!(rounds >= 1, "at least one repair round before the person");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert!(claims.loop_count >= max_loops, "{}", claims.loop_count);
    assert_eq!(wait.stage_id, "send");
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
        "build"
    );
    build_round_to_send(&e, &mut run);
    let again = await_of(step(&e, &mut run, premerge_failed()));
    assert_eq!(again.reason_code.as_deref(), Some("done_checks_failed"));
}

/// Only the done-check failure goes back to repair: any other failed delivery keeps the
/// stage's retry and then waits for the person, as before.
#[test]
fn other_failed_deliveries_still_retry_then_wait() {
    let e = engine();
    let mut run = main_at_send(&e);
    let mut failed_push = premerge_failed();
    failed_push.notes = Some("git_action.failed".into());
    assert_eq!(stage_of(&step(&e, &mut run, failed_push.clone())), "send");
    let wait = await_of(step(&e, &mut run, failed_push));
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
}

/// Turn limits come only from the flow. A client that cannot read a provider
/// turn without one (no `optional_max_turns`: Tamma Desktop before 0.1.67)
/// is told to update, at start and on a run it started earlier; nothing
/// fills a limit in for it.
#[test]
fn clients_without_optional_max_turns_are_told_to_update() {
    let e = engine();
    let request = |protocol: Option<&str>, capabilities: Option<Vec<String>>| StartRunRequest {
        workflow_id: "sample-main".into(),
        issue: IssueContext {
            assumptions: None,
            title: "Fix the login timeout bug".into(),
            summary: String::new(),
            labels: vec![],
            language: None,
        },
        client_request_id: None,
        protocol_version: protocol.map(Into::into),
        run_context: None,
        capabilities,
        inputs: None,
        measured_failure: None,
    };
    for (protocol, caps) in [
        (Some("v2"), None),
        (Some("v2"), Some(vec!["file_issue".to_string()])),
        (None, None),
    ] {
        let err = e
            .start_run(&auth(), &request(protocol, caps), NOW)
            .expect_err("old client start");
        assert!(matches!(err, CoreError::ClientUpdateRequired), "{err:?}");
        assert_eq!(err.http_status(), 426);
        assert_eq!(
            err.code(),
            tamma_brain_protocol::ErrorCode::ProtocolUpdateRequired
        );
    }

    // Current clients, on v1 and v2: no limit appears that the flow lacks.
    let current = || {
        Some(vec![
            "file_issue".to_string(),
            tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.to_string(),
        ])
    };
    for protocol in [None, Some("v2")] {
        let start = e
            .start_run(&auth(), &request(protocol, current()), NOW)
            .expect("current client start");
        let wire = serde_json::to_value(&start.directive.exact_calls).expect("ser");
        assert!(
            wire.as_array()
                .expect("array")
                .iter()
                .all(|c| c.get("max_turns").is_none()),
            "{wire}"
        );
    }

    // A run an old client started before the refusal: its next directive is
    // refused too, since the flow gives no limit.
    let start = e
        .start_run(&auth(), &request(Some("v2"), current()), NOW)
        .expect("start");
    let mut claims = e
        .open_bound(&auth(), &start.run_token, NOW + 1)
        .expect("open");
    assert!(claims.optional_max_turns);
    claims.optional_max_turns = false;
    let err = e
        .advance(
            claims,
            &NextStepRequest {
                run_token: start.run_token.clone(),
                step_seq: start.directive.step_seq,
                stage_id: start.directive.stage_id.clone(),
                receipt: ok(&[DocumentKind::Plan]),
            },
            NOW + 2,
        )
        .err()
        .expect("old run refused");
    assert!(matches!(err, CoreError::ClientUpdateRequired), "{err:?}");
}

/// A limit the flow sets itself reaches every client unchanged; a provider
/// turn without one is refused only for a client that cannot read it.
#[test]
fn finalize_keeps_flow_limits_and_refuses_unlimited_turns_for_old_runs() {
    let e = engine();
    let (run, _) = start(&e, "sample-main");
    let mut claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let wm = Watermarker::generate();
    let turn = |max_turns| tamma_brain_protocol::ExactCall::ProviderTurn {
        role: Role::Tester,
        tier: ModelTier::Balanced,
        allowed_tools: vec!["read".into()],
        max_turns,
        timeout_ms: None,
        skill: None,
    };
    let parts = |calls| crate::engine::DirectiveParts {
        step_id: "s-1".into(),
        stage_id: "check",
        role: Role::Tester,
        tier: ModelTier::Balanced,
        brief: "check".into(),
        acceptance_checks: &[],
        exact_calls: calls,
        max_retries: 1,
        pack_version: "sample@1.0.0",
        workflow_version: "1.0.0",
        output_schema: None,
        review_vote: None,
        labels: None,
        reads_stages: &[],
        extras: &crate::engine::NO_EXTRAS,
        prompt_head: Vec::new(),
    };
    let limited = [turn(Some(7))];
    let unlimited = [turn(Some(7)), turn(None)];
    for optional in [true, false] {
        claims.optional_max_turns = optional;
        let dir = crate::engine::finalize_directive(&wm, &claims, parts(&limited), NOW + 2)
            .expect("flow limit");
        assert_eq!(dir.exact_calls, limited.to_vec());
    }
    claims.optional_max_turns = true;
    let dir = crate::engine::finalize_directive(&wm, &claims, parts(&unlimited), NOW + 2)
        .expect("current client");
    assert_eq!(dir.exact_calls, unlimited.to_vec());
    claims.optional_max_turns = false;
    let err = crate::engine::finalize_directive(&wm, &claims, parts(&unlimited), NOW + 2)
        .expect_err("old run");
    assert!(matches!(err, CoreError::ClientUpdateRequired), "{err:?}");
}

#[test]
fn fanout_events_name_each_child_by_its_own_flow() {
    // Parent and child at different workflow versions, so a child stamped
    // with its parent's flow would show.
    let mut v: serde_json::Value = serde_json::from_str(sample::V1_0_0).expect("json");
    v["version"] = "1.4.0".into();
    for w in v["workflows"].as_array_mut().expect("workflows") {
        match w["workflow_id"].as_str() {
            Some("sample-fanout") => w["version"] = "1.2.0".into(),
            Some("sample-part") => w["version"] = "1.0.3".into(),
            _ => {}
        }
    }
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("compile");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    let (run, resp) = start(&e, "sample-fanout");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let flow = crate::run_events::FlowRef::of(&claims);
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Plan]),
    };
    let adv = e.advance(claims, &req, NOW + 1).expect("advance");
    let Decision::SpawnSubWorkflows(sp) = &adv.response.decision else {
        panic!("expected spawn: {}", kind(&adv.response.decision));
    };
    let children: Vec<String> = sp.children.iter().map(|c| c.child_run_id.clone()).collect();
    assert_eq!(children.len(), 2);
    let evs = crate::run_events::on_advance(&resp.run_id, &flow, &run.stage, &req, &adv, NOW + 1);
    let mut started = 0;
    for (run_id, ev) in &evs {
        assert_eq!(ev.pack_version.as_deref(), Some("sample@1.4.0"));
        if *run_id == resp.run_id {
            assert_eq!(ev.flow_id.as_deref(), Some("sample-fanout"), "{}", ev.kind);
            assert_eq!(ev.flow_version.as_deref(), Some("1.2.0"));
        } else {
            assert!(children.contains(run_id), "unknown run {run_id}");
            assert_eq!(ev.kind, "run.started");
            assert_eq!(ev.flow_id.as_deref(), Some("sample-part"));
            assert_eq!(ev.flow_version.as_deref(), Some("1.0.3"));
            started += 1;
        }
    }
    assert_eq!(started, 2);
}

#[test]
fn lite_triage_runs_end_to_end_with_canonical_roles_clarity_routing_and_labels() {
    use serde_json::json;
    use tamma_brain_protocol::triage::{
        TriageAutomation, TriageClarity, TriageKind, TriagePriority, TriageReceipt,
        LITE_TRIAGE_WORKFLOW_ID,
    };

    let pack_json = json!({
        "pack_id": "reference",
        "version": "1.2.0",
        "workflows": [{
            "workflow_id": LITE_TRIAGE_WORKFLOW_ID,
            "version": "1.0.0",
            "title": "Lite triage",
            "min_protocol": 2,
            "entry": "triage.mark",
            "limits": {
                "max_total_steps": 0,
                "max_loops": 2,
                "run_ttl_ms": 0,
                "step_ttl_ms": 60000
            },
            "gates": {
                "ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
                "plan": {"pass_at": 0.7, "revise_at": 0.4},
                "gate": {"pass_at": 0.7, "revise_at": 0.4},
                "autonomy": {"guided": 0.5, "autonomous": 0.8}
            },
            "stages": [
                {
                    "stage_id": "triage.mark",
                    "title": "Mark triaging",
                    "role": "orchestrator",
                    "tier": "fast",
                    "kind": "work",
                    "template": "Add tamma:triaging.",
                    "max_retries": 2,
                    "exact_calls": [],
                    "on_pass": {"goto": "ambiguity.score"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "triage.unmark"}
                },
                {
                    "stage_id": "ambiguity.score",
                    "title": "Score clarity",
                    "role": "product_owner",
                    "tier": "balanced",
                    "kind": "work",
                    "template": "Score clarity of {{issue.title}}.",
                    "max_retries": 2,
                    "on_pass": {"goto": "decision.ac"},
                    "on_revise": {"goto": "ambiguity.ask"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "labels.write"}
                },
                {
                    "stage_id": "ambiguity.ask",
                    "title": "Ask clarifying questions",
                    "role": "product_owner",
                    "tier": "balanced",
                    "kind": "work",
                    "template": "Write clarifying questions.",
                    "max_retries": 2,
                    "on_pass": {"goto": "ambiguity.fold"},
                    "on_revise": {"goto": "decision.ac"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "labels.write"}
                },
                {
                    "stage_id": "ambiguity.fold",
                    "title": "Fold answers",
                    "role": "product_owner",
                    "tier": "balanced",
                    "kind": "work",
                    "template": "Fold user answers.",
                    "max_retries": 2,
                    "on_pass": {"goto": "decision.ac"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "labels.write"}
                },
                {
                    "stage_id": "decision.ac",
                    "title": "Acceptance criteria",
                    "role": "product_owner",
                    "tier": "balanced",
                    "kind": "work",
                    "template": "Ensure testable acceptance criteria.",
                    "max_retries": 2,
                    "on_pass": {"goto": "decision.draft"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "labels.write"}
                },
                {
                    "stage_id": "decision.draft",
                    "title": "Draft triage decision",
                    "role": "product_owner",
                    "tier": "frontier",
                    "kind": "work",
                    "template": "Draft triage kind, priority, automation.",
                    "max_retries": 2,
                    "on_pass": {"goto": "labels.write"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "labels.write"}
                },
                {
                    "stage_id": "labels.write",
                    "title": "Write labels",
                    "role": "orchestrator",
                    "tier": "fast",
                    "kind": "work",
                    "template": "Write decided labels.",
                    "max_retries": 2,
                    "exact_calls": [],
                    "on_pass": {"goto": "triage.unmark"},
                    "on_fail": "retry",
                    "on_exhausted": {"goto": "triage.unmark"}
                },
                {
                    "stage_id": "triage.unmark",
                    "title": "Remove triaging marker",
                    "role": "orchestrator",
                    "tier": "fast",
                    "kind": "work",
                    "template": "Remove tamma:triaging.",
                    "max_retries": 2,
                    "exact_calls": [],
                    "on_pass": "complete",
                    "on_fail": "retry",
                    "on_exhausted": "escalate"
                }
            ]
        }]
    })
    .to_string();

    let pack = CompiledPack::compile(&pack_json, &|_| None).expect("lite-triage compiles");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );

    let triage_receipt = |role: Option<Role>, triage: Option<TriageReceipt>| StepReceipt {
        assumptions: None,
        status: ReceiptStatus::Succeeded,
        documents: vec![],
        tests_passed: None,
        lint_passed: None,
        checks_absent: Vec::new(),
        review_approved: None,
        notes: None,
        child_summaries: vec![],
        action_outcome: None,
        action_key: None,
        outcome: None,
        counts: None,
        rules_added: None,
        files_untracked: None,
        triage,
        changed: None,
        requirements: None,
        debug: None,
        coding: None,
        review_issues: None,
        acceptance: None,
        executed_role: role,
        result: None,
        items: None,
        hashes: None,
        calls: None,
        reason_code: None,
        votes: None,
        targets: None,
        report: None,
        refusal: None,
        dispute: None,
        verification: None,
        filed_issue: None,
    };

    // 1. Ambiguous path -> ambiguity.ask -> AwaitHuman(clarifying_questions) -> answer -> fold -> draft -> labels -> unmark -> complete.
    let (mut run, start_resp) = start_with(&e, LITE_TRIAGE_WORKFLOW_ID, Some("v3"));
    assert_eq!(start_resp.protocol_version, "v3");
    assert_eq!(start_resp.directive.stage_id, "triage.mark");
    assert_eq!(start_resp.directive.role, Role::Orchestrator);
    assert!(start_resp.directive.exact_calls.is_empty());

    // Bookkeeping stage must reject executed_role.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert!(claims.is_v3());
    assert!(e
        .advance(
            claims.clone(),
            &NextStepRequest {
                run_token: run.sealed.clone(),
                step_seq: run.seq,
                stage_id: run.stage.clone(),
                receipt: triage_receipt(Some(Role::Orchestrator), None),
            },
            NOW + 1,
        )
        .is_err());

    // Evaluate is refused for closed-vocabulary lite-triage.
    assert!(e
        .evaluate(
            &claims,
            &EvaluateRequest {
                run_token: run.sealed.clone(),
                kind: EvaluateKind::Ambiguity,
                autonomy: AutonomyLevel::Guided,
                issue: None,
                receipt: None,
            }
        )
        .is_err());

    // Bookkeeping succeeds with executed_role: None.
    let d = match step(&e, &mut run, triage_receipt(None, None)) {
        Decision::Execute(d) => d,
        other => panic!("expected execute: {}", kind(&other)),
    };
    assert_eq!(d.stage_id, "ambiguity.score");
    assert_eq!(d.role, Role::ProductOwner);

    // Ambiguous clarity routes to ambiguity.ask.
    let d = match step(
        &e,
        &mut run,
        triage_receipt(
            Some(Role::ProductOwner),
            Some(TriageReceipt {
                clarity: Some(TriageClarity::Ambiguous),
                ..Default::default()
            }),
        ),
    ) {
        Decision::Execute(d) => d,
        other => panic!("expected ambiguity.ask: {}", kind(&other)),
    };
    assert_eq!(d.stage_id, "ambiguity.ask");
    assert_eq!(d.role, Role::ProductOwner);

    // ambiguity.ask pauses for clarifying_questions.
    let wait = await_of(step(
        &e,
        &mut run,
        triage_receipt(Some(Role::ProductOwner), None),
    ));
    assert_eq!(wait.kind, HumanWaitKind::Question);
    assert_eq!(wait.reason_code.as_deref(), Some("clarifying_questions"));
    let option_ids: Vec<&str> = wait.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(option_ids, ["answer", "skip", "needs-human"]);

    // Answering with free text keeps the answer local (not stored in user_decisions).
    let mut ans = respond_req(&run, Some(&wait.wait_id), Some("answer"));
    ans.answer = Some("PRIVATE-SECRET-ANSWER".into());
    let d = match respond(&e, ans, &mut run, NOW + 5) {
        Decision::Execute(d) => d,
        other => panic!("expected ambiguity.fold: {}", kind(&other)),
    };
    assert_eq!(d.stage_id, "ambiguity.fold");
    assert!(!d.compiled_brief.contains("PRIVATE-SECRET-ANSWER"));

    // ambiguity.fold -> decision.ac -> decision.draft.
    assert_eq!(
        stage_of(&step(
            &e,
            &mut run,
            triage_receipt(Some(Role::ProductOwner), None)
        )),
        "decision.ac"
    );
    assert_eq!(
        stage_of(&step(
            &e,
            &mut run,
            triage_receipt(Some(Role::ProductOwner), None)
        )),
        "decision.draft"
    );

    // decision.draft supplies Brain labels on labels.write.
    let labels_dir = match step(
        &e,
        &mut run,
        triage_receipt(
            Some(Role::ProductOwner),
            Some(TriageReceipt {
                kind: Some(TriageKind::Feature),
                priority: Some(TriagePriority::P2),
                automation: Some(TriageAutomation::Auto),
                split: Some(false),
                ..Default::default()
            }),
        ),
    ) {
        Decision::Execute(d) => d,
        other => panic!("expected labels.write: {}", kind(&other)),
    };
    assert_eq!(labels_dir.stage_id, "labels.write");
    assert_eq!(labels_dir.role, Role::Orchestrator);
    assert_eq!(
        labels_dir.labels,
        Some(vec![
            "tamma:feature".to_string(),
            "tamma:p2".to_string(),
            "tamma:auto".to_string(),
        ])
    );

    // labels.write -> triage.unmark -> complete.
    assert_eq!(
        stage_of(&step(&e, &mut run, triage_receipt(None, None))),
        "triage.unmark"
    );
    let summary = summary_of(step(&e, &mut run, triage_receipt(None, None)));
    assert_eq!(summary.outcome, Some(RunOutcome::Succeeded));

    // 2. Clear path skips ambiguity.ask and goes straight to decision.ac.
    let (mut clear_run, _) = start_with(&e, LITE_TRIAGE_WORKFLOW_ID, Some("v2"));
    assert_eq!(
        stage_of(&step(&e, &mut clear_run, triage_receipt(None, None))),
        "ambiguity.score"
    );
    assert_eq!(
        stage_of(&step(
            &e,
            &mut clear_run,
            triage_receipt(
                Some(Role::ProductOwner),
                Some(TriageReceipt {
                    clarity: Some(TriageClarity::Clear),
                    ..Default::default()
                })
            )
        )),
        "decision.ac"
    );

    // 3. needs-human wait choice routes to labels.write with ["tamma:needs-human"].
    let (mut nh_run, _) = start_with(&e, LITE_TRIAGE_WORKFLOW_ID, Some("v2"));
    step(&e, &mut nh_run, triage_receipt(None, None));
    step(
        &e,
        &mut nh_run,
        triage_receipt(
            Some(Role::ProductOwner),
            Some(TriageReceipt {
                clarity: Some(TriageClarity::Ambiguous),
                ..Default::default()
            }),
        ),
    );
    let wait = await_of(step(
        &e,
        &mut nh_run,
        triage_receipt(Some(Role::ProductOwner), None),
    ));
    let labels_dir = match respond(
        &e,
        respond_req(&nh_run, Some(&wait.wait_id), Some("needs-human")),
        &mut nh_run,
        NOW + 10,
    ) {
        Decision::Execute(d) => d,
        other => panic!("expected labels.write: {}", kind(&other)),
    };
    assert_eq!(labels_dir.stage_id, "labels.write");
    assert_eq!(labels_dir.labels, Some(vec!["tamma:needs-human".into()]));
}

/// `reads_stages` reaches the client on the step's directive, in the pack's
/// order, and is part of the directive hash; a stage that reads nothing
/// carries no field.
#[test]
fn a_stage_tells_the_client_which_earlier_stages_it_reads() {
    let mut v: serde_json::Value = serde_json::from_str(sample::LATEST).expect("json");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if w["workflow_id"] != "sample-main" {
            continue;
        }
        for st in w["stages"].as_array_mut().expect("stages") {
            if st["stage_id"] == "build" {
                st["reads_stages"] = serde_json::json!(["look", "outline"]);
            }
        }
    }
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("compile");
    let e = Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    );
    // A client that does not declare `reads_stages` is told to update.
    let request = |caps: &[&str]| StartRunRequest {
        capabilities: Some(caps.iter().map(|c| c.to_string()).collect()),
        run_context: None,
        workflow_id: "sample-main".into(),
        issue: issue(),
        client_request_id: None,
        protocol_version: Some("v2".into()),
        inputs: None,
        measured_failure: None,
    };
    let err = e
        .start_run(&auth(), &request(&["optional_max_turns"]), NOW)
        .expect_err("old client");
    assert!(
        matches!(err, CoreError::ClientLacks("reads_stages")),
        "{err:?}"
    );
    assert_eq!(err.http_status(), 426);
    // A workflow that reads nothing starts for it as before.
    let quick = StartRunRequest {
        workflow_id: "sample-quick".into(),
        ..request(&["optional_max_turns"])
    };
    e.start_run(&auth(), &quick, NOW).expect("no reads");
    let resp = e
        .start_run(
            &auth(),
            &request(&["optional_max_turns", "reads_stages"]),
            NOW,
        )
        .expect("start");
    let mut run = Run {
        sealed: resp.run_token.clone(),
        seq: resp.directive.step_seq,
        stage: resp.directive.stage_id.clone(),
    };
    assert_eq!(resp.directive.stage_id, "outline");
    assert_eq!(resp.directive.reads_stages, None);
    let wire = serde_json::to_value(&resp.directive).expect("ser");
    assert!(wire.get("reads_stages").is_none(), "{wire}");
    let d = step(&e, &mut run, ok(&[DocumentKind::Plan]));
    let Decision::Execute(dir) = d else {
        panic!("expected execute: {}", kind(&d));
    };
    assert_eq!(dir.stage_id, "build");
    // `look` comes later and has not run: not named on the first round.
    assert_eq!(
        dir.reads_stages.as_deref(),
        Some(&["outline".to_string()][..])
    );
    let wire = serde_json::to_value(&dir).expect("ser");
    assert_eq!(wire["reads_stages"], serde_json::json!(["outline"]));
    // Old runs stay readable by gateways before this one: nothing is kept
    // until a stage that an earlier one reads has run.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert!(claims.tracks_ran);
    assert_eq!(claims.ran_stages, 0);
    // A run whose token predates the history names every declared stage.
    let wf = e
        .registry()
        .resolve_pinned(
            &claims.pack_version,
            "sample-main",
            &claims.workflow_version,
        )
        .expect("pinned")
        .1;
    let legacy = RunClaims {
        tracks_ran: false,
        ..claims.clone()
    };
    assert_eq!(
        crate::engine::reads_to_send(&wf, &legacy),
        ["look".to_string(), "outline".to_string()]
    );
    // A failed check goes back to build: `look` has still not run.
    let d = step(&e, &mut run, ok(&[DocumentKind::Patch]));
    assert_eq!(stage_of(&d), "probe");
    let Decision::Execute(dir) = step(&e, &mut run, failed()) else {
        panic!("expected build");
    };
    assert_eq!(dir.stage_id, "build");
    assert_eq!(dir.reads_stages, Some(vec!["outline".to_string()]));
    // Once the review asked for changes, build names it, in declared order.
    step(&e, &mut run, ok(&[DocumentKind::Patch]));
    let d = step(&e, &mut run, ok(&[DocumentKind::TestReport]));
    assert_eq!(stage_of(&d), "look");
    let mut revise = ok(&[DocumentKind::Review]);
    revise.status = ReceiptStatus::NeedsRevision;
    let Decision::Execute(dir) = step(&e, &mut run, revise) else {
        panic!("expected build");
    };
    assert_eq!(dir.stage_id, "build");
    assert_eq!(
        dir.reads_stages,
        Some(vec!["look".to_string(), "outline".to_string()])
    );

    // The list is covered by the directive hash.
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    let wm = Watermarker::generate();
    let parts = |reads: &'static [String]| crate::engine::DirectiveParts {
        step_id: "s-1".into(),
        stage_id: "build",
        role: Role::Implementer,
        tier: ModelTier::Balanced,
        brief: "build".into(),
        acceptance_checks: &[],
        exact_calls: &[],
        max_retries: 1,
        pack_version: "sample@1.1.1",
        workflow_version: "1.0.0",
        output_schema: None,
        review_vote: None,
        labels: None,
        reads_stages: reads,
        extras: &crate::engine::NO_EXTRAS,
        prompt_head: Vec::new(),
    };
    static ONE: std::sync::LazyLock<Vec<String>> =
        std::sync::LazyLock::new(|| vec!["outline".to_string()]);
    let none = crate::engine::finalize_directive(&wm, &claims, parts(&[]), NOW).expect("none");
    let again = crate::engine::finalize_directive(&wm, &claims, parts(&[]), NOW).expect("again");
    assert_eq!(none.directive_hash, again.directive_hash);
    let one = crate::engine::finalize_directive(&wm, &claims, parts(&ONE), NOW).expect("one");
    assert_ne!(none.directive_hash, one.directive_hash);
    // Step extras are hashed and passed on when set, and only then.
    static TIMED: std::sync::LazyLock<tamma_brain_protocol::StepExtras> =
        std::sync::LazyLock::new(|| tamma_brain_protocol::StepExtras {
            timeout_ms: Some(1000),
            ..Default::default()
        });
    let mut p = parts(&[]);
    p.extras = &TIMED;
    let timed = crate::engine::finalize_directive(&wm, &claims, p, NOW).expect("timed");
    assert_ne!(none.directive_hash, timed.directive_hash);
    assert_eq!(timed.extras.timeout_ms, Some(1000));
    assert!(none.extras.is_empty());

    // Engine 13: the prompt's step part is the brief as sent, watermark and
    // all; the role part is unchanged, and the hash covers the part.
    use tamma_brain_protocol::{limits as PL, PromptPart, StepExtras, StepPrompt};
    let with_prompt = |parts: Vec<PromptPart>| StepExtras {
        prompt: Some(Box::new(StepPrompt { parts })),
        ..Default::default()
    };
    let role = |n: usize| PromptPart::Role {
        role: "security".into(),
        text: "r".repeat(n),
    };
    let step = |t: &str| PromptPart::Step { text: t.into() };
    let prompted = with_prompt(vec![role(10), step("build")]);
    let mut p = parts(&[]);
    p.extras = &prompted;
    let d = crate::engine::finalize_directive(&wm, &claims, p, NOW).expect("prompted");
    assert!(d.compiled_brief.starts_with("build\n") && d.compiled_brief.len() > 6);
    let got = &d.extras.prompt.as_ref().expect("prompt").parts;
    assert_eq!(got[0], role(10));
    assert_eq!(got[1], step(&d.compiled_brief));
    assert_ne!(d.directive_hash, none.directive_hash);
    let mark = d.compiled_brief.len() - "build".len();

    // Exactly one step part, or the cell's fault.
    for parts_of in [vec![role(10)], vec![role(10), step("build"), step("build")]] {
        let extras = with_prompt(parts_of);
        let mut p = parts(&[]);
        p.extras = &extras;
        let err = crate::engine::finalize_directive(&wm, &claims, p, NOW).expect_err("refused");
        assert!(matches!(err, CoreError::CellUpstream(_)), "{err:?}");
    }
    // The bounds hold once the watermark is in: refused, never exceeded.
    let fits = |extra: usize| {
        let total =
            PL::MAX_PROMPT_TEXT_BYTES - PL::MAX_PROMPT_PART_TEXT_BYTES - "build".len() - mark;
        with_prompt(vec![
            role(PL::MAX_PROMPT_PART_TEXT_BYTES),
            PromptPart::Action {
                role: "security".into(),
                action: "probe".into(),
                text: "a".repeat(total + extra),
            },
            step("build"),
        ])
    };
    let at = fits(0);
    let mut p = parts(&[]);
    p.extras = &at;
    let d = crate::engine::finalize_directive(&wm, &claims, p, NOW).expect("at the bound");
    let sent = &d.extras.prompt.as_ref().expect("prompt").parts;
    assert_eq!(
        sent.iter().map(|p| p.text().len()).sum::<usize>(),
        PL::MAX_PROMPT_TEXT_BYTES
    );
    let past = fits(1);
    let mut p = parts(&[]);
    p.extras = &past;
    assert!(matches!(
        crate::engine::finalize_directive(&wm, &claims, p, NOW),
        Err(CoreError::CellUpstream(_))
    ));
    // A step part at 64 KiB before the watermark is past it after.
    let long = "b".repeat(PL::MAX_PROMPT_PART_TEXT_BYTES);
    let extras = with_prompt(vec![step(&long)]);
    let mut p = parts(&[]);
    p.brief = long.clone();
    p.extras = &extras;
    assert!(matches!(
        crate::engine::finalize_directive(&wm, &claims, p, NOW),
        Err(CoreError::CellUpstream(_))
    ));
}

#[test]
fn a_start_says_whether_the_pinned_workflow_delivers_changes() {
    let e = engine();
    // v2: sample@1.1.1, whose flows end by delivering the change.
    let (_, r) = start_with(&e, "sample-main", Some("v2"));
    assert_eq!(r.pack_version, "sample@1.1.1");
    assert_eq!(r.delivers_changes, Some(true));
    // v1: sample@1.0.0, whose flows have no deliver stage.
    let (_, r) = start_with(&e, "sample-main", None);
    assert_eq!(r.pack_version, "sample@1.0.0");
    assert_eq!(r.delivers_changes, Some(false));
}

#[test]
fn a_workflow_lists_its_roles_once_in_stage_order() {
    let p = crate::sample::latest().expect("pack");
    let wf = &p.workflows["sample-quick"];
    assert!(wf.delivers_changes());
    assert_eq!(
        wf.roles(),
        [
            tamma_brain_protocol::Role::Implementer,
            tamma_brain_protocol::Role::Tester
        ]
    );
    let old = crate::sample::v1_0_0().expect("pack");
    assert!(!old.workflows["sample-main"].delivers_changes());
}

#[test]
fn new_run_workflow_ids_are_those_of_the_active_pack() {
    let reg = sample::registry(NOW).expect("registry");
    let ids: Vec<_> = reg.new_run_workflow_ids("tenant-a").into_iter().collect();
    let active = sample::latest().expect("pack");
    let mut want: Vec<_> = active.workflows.keys().cloned().collect();
    want.sort();
    assert_eq!(ids, want);
}

/// The cell's bounds on `items`, `report` and `hashes` are checked by the
/// shared receipt check, so every path (Elsa advance, evaluate, and the
/// pack engine of Full and Lite) refuses the same receipts with the cell's
/// codes.
#[test]
fn receipt_bounds_are_checked_on_every_path_with_the_cells_codes() {
    use tamma_brain_protocol::{ReportValue, StepReceiptItem, TargetStatus};
    let item = |n: usize| StepReceiptItem {
        id: format!("target-{n}"),
        status: TargetStatus::Succeeded,
        reason_code: None,
    };
    let code = |r: &StepReceipt| match validate_receipt(r) {
        Err(CoreError::BadRequest(m)) => Some(m),
        Err(e) => panic!("{e:?}"),
        Ok(()) => None,
    };
    let mut r = ok(&[]);
    r.items = Some((0..32).map(item).collect());
    assert_eq!(code(&r), None);
    r.items = Some((0..33).map(item).collect());
    assert_eq!(code(&r).as_deref(), Some("invalid_items"));

    let mut r = ok(&[]);
    let sha = "a".repeat(64);
    r.hashes = Some((0..4).map(|n| (format!("h{n}"), sha.clone())).collect());
    assert_eq!(code(&r), None);
    r.hashes = Some((0..5).map(|n| (format!("h{n}"), sha.clone())).collect());
    assert_eq!(code(&r).as_deref(), Some("invalid_hashes"));
    r.hashes = Some([("h".to_string(), sha.to_uppercase())].into());
    assert_eq!(code(&r).as_deref(), Some("invalid_hashes"));

    let mut r = ok(&[]);
    r.report = Some([("met".to_string(), ReportValue::Count(1_000_000))].into());
    assert_eq!(code(&r), None);
    r.report = Some([("met".to_string(), ReportValue::Count(1_000_001))].into());
    assert_eq!(code(&r).as_deref(), Some("invalid_report"));
    r.report = Some([("met".to_string(), ReportValue::Text("Free text".into()))].into());
    assert_eq!(code(&r).as_deref(), Some("invalid_report"));
    r.report = Some(
        (0..17)
            .map(|n| (format!("f{n}"), ReportValue::Bool(true)))
            .collect(),
    );
    assert_eq!(code(&r).as_deref(), Some("invalid_report"));

    // The pack engine refuses it before anything else.
    let e = engine();
    let (run, _) = start_with(&e, "sample-main", Some("v2"));
    let mut r = ok(&[]);
    r.items = Some((0..33).map(item).collect());
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: r,
    };
    let Err(err) = e.advance(claims, &req, NOW + 1) else {
        panic!("33 items were taken");
    };
    assert!(
        matches!(&err, CoreError::BadRequest(m) if m == "invalid_items"),
        "{err:?}"
    );
}

/// Tamma #803: the shared receipt check keeps `calls` within the cell's
/// bounds (at most four, `call-0` … each once), with the cell's code.
#[test]
fn receipt_calls_are_checked_with_the_cells_code() {
    use tamma_brain_protocol::{CallStatus, StepReceiptCall};
    let call = |id: &str| StepReceiptCall {
        id: id.into(),
        status: CallStatus::Done,
    };
    let code = |calls: Vec<StepReceiptCall>| {
        let mut r = ok(&[]);
        r.calls = Some(calls);
        match validate_receipt(&r) {
            Err(CoreError::BadRequest(m)) => Some(m),
            Err(e) => panic!("{e:?}"),
            Ok(()) => None,
        }
    };
    assert_eq!(code(vec![]), None);
    assert_eq!(
        code((0..4).map(|i| call(&format!("call-{i}"))).collect()),
        None
    );
    for bad in [
        (0..5).map(|i| call(&format!("call-{i}"))).collect(),
        vec![call("call-1")],
        vec![call("call-0"), call("call-0")],
        vec![call("call-0"), call("first")],
    ] {
        assert_eq!(code(bad).as_deref(), Some("invalid_calls"));
    }
}

/// Tamma #803: a pack has no step with `after_calls` and no text to fill
/// or questions to show, so the pack engine (Lite) refuses what a client
/// sends for them with the cell's codes, never takes it silently: `calls`
/// are `unexpected_calls`; a receipt's `reason_code` is
/// `invalid_reason_code` (the cell's code for a workflow that is not a
/// catalog flow); a respond's `reason_code` is `unexpected_reason_code`.
#[test]
fn pack_runs_refuse_calls_and_fill_with_the_cells_codes() {
    use tamma_brain_protocol::{CallStatus, FillReasonCode, StepReceiptCall};
    let e = engine();
    let refused = |edit: fn(&mut StepReceipt)| {
        let (run, _) = start_with(&e, "sample-main", Some("v2"));
        let mut r = ok(&[DocumentKind::Plan]);
        edit(&mut r);
        let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
        let req = NextStepRequest {
            run_token: run.sealed.clone(),
            step_seq: run.seq,
            stage_id: run.stage.clone(),
            receipt: r,
        };
        match e.advance(claims, &req, NOW + 1) {
            Err(CoreError::BadRequest(m)) => m,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("taken"),
        }
    };
    assert_eq!(
        refused(|r| r.calls = Some(vec![StepReceiptCall {
            id: "call-0".into(),
            status: CallStatus::Done,
        }])),
        "unexpected_calls"
    );
    assert_eq!(
        refused(|r| r.reason_code = Some(FillReasonCode::FillTooLong)),
        "invalid_reason_code"
    );
    // Engine 13: a pack step has no prompt, so its code is refused too.
    assert_eq!(
        refused(|r| r.reason_code = Some(FillReasonCode::PromptTemplateInvalid)),
        "invalid_reason_code"
    );

    let mut run = main_at_send(&e);
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    let mut req = respond_req(&run, Some(&wait.wait_id), None);
    req.reason_code = Some(FillReasonCode::MissingStageOutput);
    match e.respond(claims.clone(), &req, NOW + 5) {
        Err(CoreError::BadRequest(m)) => assert_eq!(m, "unexpected_reason_code"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("taken"),
    }
    req.reason_code = Some(FillReasonCode::PromptTemplateInvalid);
    match e.respond(claims.clone(), &req, NOW + 5) {
        Err(CoreError::BadRequest(m)) => assert_eq!(m, "unexpected_reason_code"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("taken"),
    }
    req.reason_code = Some(FillReasonCode::MissingStageOutput);
    // Never with a choice either.
    req.choice = Some("approve".into());
    assert!(matches!(
        e.respond(claims, &req, NOW + 5),
        Err(CoreError::BadRequest(_))
    ));
}

/// An evaluation checks any receipt it is given, whatever its kind: an
/// ambiguity evaluation does not read it, but it is still refused out of
/// bounds, as on the other paths.
#[test]
fn every_evaluation_checks_a_receipt_it_is_given() {
    use tamma_brain_protocol::{AutonomyLevel, EvaluateKind, StepReceiptItem, TargetStatus};
    let e = engine();
    let (run, _) = start_with(&e, "sample-main", Some("v2"));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let mut r = ok(&[]);
    r.items = Some(
        (0..33)
            .map(|n| StepReceiptItem {
                id: format!("target-{n}"),
                status: TargetStatus::Succeeded,
                reason_code: None,
            })
            .collect(),
    );
    for kind in [
        EvaluateKind::Ambiguity,
        EvaluateKind::PlanCritique,
        EvaluateKind::Gate,
    ] {
        let req = EvaluateRequest {
            run_token: run.sealed.clone(),
            kind,
            autonomy: AutonomyLevel::Guided,
            issue: None,
            receipt: Some(r.clone()),
        };
        let err = e.evaluate(&claims, &req).expect_err("refused");
        assert!(
            matches!(&err, CoreError::BadRequest(m) if m == "invalid_items"),
            "{kind:?}: {err:?}"
        );
    }
}

/// Tamma #805: the shared receipt check keeps `votes` within the cell's
/// bounds (`StepVotes.Fits` for the most seats a step has: no count below
/// zero, at most six in all), with the cell's code. Whether the step has
/// that many seats is the cell's to judge.
#[test]
fn receipt_votes_are_checked_with_the_cells_code() {
    use tamma_brain_protocol::StepVotes;
    let code = |approved: i32, rejected: i32, undecided: i32| {
        let mut r = ok(&[]);
        r.votes = Some(StepVotes {
            approved,
            rejected,
            undecided,
        });
        match validate_receipt(&r) {
            Err(CoreError::BadRequest(m)) => Some(m),
            Err(e) => panic!("{e:?}"),
            Ok(()) => None,
        }
    };
    assert_eq!(code(0, 0, 0), None);
    assert_eq!(code(2, 3, 1), None);
    for (a, r, u) in [
        (-1, 0, 0),
        (0, 0, -1),
        (7, 0, 0),
        (3, 3, 1),
        (i32::MAX, i32::MAX, 2),
    ] {
        assert_eq!(
            code(a, r, u).as_deref(),
            Some("invalid_votes"),
            "{a} {r} {u}"
        );
    }
}

/// Tamma #805: a pack has no step with `seats`, so the pack engine (Lite)
/// refuses `votes` with the cell's code for such a step
/// (`unexpected_votes`), on `next-step` and on `evaluate` alike, as it
/// refuses the other fields only a catalog step asks for. Votes out of the
/// cell's bounds get `invalid_votes` first, as in the cell's gateway.
/// Tamma #806 the same: a pack step never counts targets for a flow per
/// target (`unexpected_targets`, or `invalid_targets` out of bounds), and
/// no pack child is such a flow, so `merge_conflict` is `invalid_items`.
#[test]
fn pack_runs_refuse_votes_on_advance_and_evaluate_with_the_cells_codes() {
    use tamma_brain_protocol::{
        AutonomyLevel, CallStatus, EvaluateKind, FillReasonCode, StepReceiptCall, StepReceiptItem,
        StepVotes, TargetReasonCode, TargetStatus,
    };
    let e = engine();
    type Edit = fn(&mut StepReceipt);
    let cases: [(Edit, &str); 8] = [
        (|r| r.targets = Some(3), "unexpected_targets"),
        (|r| r.targets = Some(-1), "invalid_targets"),
        (|r| r.targets = Some(1_000_001), "invalid_targets"),
        (
            |r| {
                r.status = ReceiptStatus::Failed;
                r.items = Some(vec![StepReceiptItem {
                    id: "target-0".into(),
                    status: TargetStatus::Failed,
                    reason_code: Some(TargetReasonCode::MergeConflict),
                }]);
            },
            "invalid_items",
        ),
        (
            |r| {
                r.result = Some("approved".into());
                r.votes = Some(StepVotes {
                    approved: 2,
                    rejected: 1,
                    undecided: 0,
                });
            },
            "unexpected_votes",
        ),
        (
            |r| {
                r.votes = Some(StepVotes {
                    approved: -1,
                    rejected: 0,
                    undecided: 0,
                })
            },
            "invalid_votes",
        ),
        (
            |r| {
                r.calls = Some(vec![StepReceiptCall {
                    id: "call-0".into(),
                    status: CallStatus::Done,
                }])
            },
            "unexpected_calls",
        ),
        (
            |r| r.reason_code = Some(FillReasonCode::FillTooLong),
            "invalid_reason_code",
        ),
    ];
    for (edit, code) in cases {
        let (run, _) = start_with(&e, "sample-main", Some("v2"));
        let mut r = ok(&[DocumentKind::Plan]);
        edit(&mut r);
        let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
        let req = NextStepRequest {
            run_token: run.sealed.clone(),
            step_seq: run.seq,
            stage_id: run.stage.clone(),
            receipt: r.clone(),
        };
        match e.advance(claims.clone(), &req, NOW + 1) {
            Err(CoreError::BadRequest(m)) => assert_eq!(m, code, "advance"),
            Err(other) => panic!("advance {code}: {other:?}"),
            Ok(_) => panic!("advance {code}: taken"),
        }
        for kind in [
            EvaluateKind::Ambiguity,
            EvaluateKind::PlanCritique,
            EvaluateKind::Gate,
        ] {
            let req = EvaluateRequest {
                run_token: run.sealed.clone(),
                kind,
                autonomy: AutonomyLevel::Guided,
                issue: None,
                receipt: Some(r.clone()),
            };
            match e.evaluate(&claims, &req) {
                Err(CoreError::BadRequest(m)) => assert_eq!(m, code, "evaluate {kind:?}"),
                Err(other) => panic!("evaluate {kind:?} {code}: {other:?}"),
                Ok(_) => panic!("evaluate {kind:?} {code}: taken"),
            }
        }
        // The run did not move: the same step still takes a plain receipt.
        let req = NextStepRequest {
            run_token: run.sealed.clone(),
            step_seq: run.seq,
            stage_id: run.stage.clone(),
            receipt: ok(&[DocumentKind::Plan]),
        };
        assert!(e.advance(claims, &req, NOW + 1).is_ok(), "{code}");
    }
}

#[test]
fn evaluate_refuses_calls_and_fill_with_the_cells_codes() {
    use tamma_brain_protocol::{
        AutonomyLevel, CallStatus, EvaluateKind, FillReasonCode, StepReceiptCall,
    };
    let e = engine();
    let (run, _) = start_with(&e, "sample-main", Some("v2"));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let mut with_calls = ok(&[]);
    with_calls.calls = Some(vec![StepReceiptCall {
        id: "call-0".into(),
        status: CallStatus::Done,
    }]);
    let mut with_reason = ok(&[]);
    with_reason.reason_code = Some(FillReasonCode::FillTooLong);
    let mut both = with_calls.clone();
    both.reason_code = Some(FillReasonCode::MissingStageOutput);
    for (r, code) in [
        (with_calls, "unexpected_calls"),
        (with_reason, "invalid_reason_code"),
        (both, "invalid_reason_code"),
    ] {
        for kind in [
            EvaluateKind::Ambiguity,
            EvaluateKind::PlanCritique,
            EvaluateKind::Gate,
        ] {
            let req = EvaluateRequest {
                run_token: run.sealed.clone(),
                kind,
                autonomy: AutonomyLevel::Guided,
                issue: None,
                receipt: Some(r.clone()),
            };
            let err = e.evaluate(&claims, &req).expect_err("refused");
            assert!(
                matches!(&err, CoreError::BadRequest(m) if m == code),
                "{kind:?}: {err:?}"
            );
        }
    }
}

/// Tamma #806: a receipt's `targets` within the cell's bounds, 0 to
/// 1,000,000; anything else gets the cell's code.
#[test]
fn receipt_targets_are_checked_with_the_cells_code() {
    let code = |n: i32| {
        let mut r = ok(&[]);
        r.targets = Some(n);
        match validate_receipt(&r) {
            Err(CoreError::BadRequest(m)) => Some(m),
            Err(e) => panic!("{e:?}"),
            Ok(()) => None,
        }
    };
    for n in [0, 1, 8, 1_000_000] {
        assert_eq!(code(n), None, "{n}");
    }
    for n in [-1, 1_000_001, i32::MAX, i32::MIN] {
        assert_eq!(code(n).as_deref(), Some("invalid_targets"), "{n}");
    }
}

/// `sample@1.1.1` whose `build` stage names the made-up prompt
/// `builder/patch`, in an engine with no prompt texts.
fn prompt_engine() -> Engine {
    let mut v: serde_json::Value = serde_json::from_str(sample::LATEST).expect("json");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if w["workflow_id"] != "sample-main" {
            continue;
        }
        for st in w["stages"].as_array_mut().expect("stages") {
            if st["stage_id"] == "build" {
                st["prompt"] = serde_json::json!({"role": "builder", "action": "patch"});
            }
        }
    }
    let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("compile");
    Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    )
}

fn prompt_texts(role: &str, action: &str) -> Arc<crate::stage_prompt::PromptTexts> {
    let mut t = crate::stage_prompt::PromptTexts::default();
    t.insert("builder/_system".into(), role.into());
    t.insert("builder/patch".into(), action.into());
    Arc::new(t)
}

fn prompt_start(e: &Engine, caps: &[&str]) -> CoreResult<(Run, StartRunResponse)> {
    let req = StartRunRequest {
        capabilities: Some(caps.iter().map(|c| c.to_string()).collect()),
        run_context: None,
        workflow_id: "sample-main".into(),
        issue: issue(),
        client_request_id: None,
        protocol_version: Some("v2".into()),
        inputs: None,
        measured_failure: None,
    };
    let resp = e.start_run(&auth(), &req, NOW)?;
    let run = Run {
        sealed: resp.run_token.clone(),
        seq: resp.directive.step_seq,
        stage: resp.directive.stage_id.clone(),
    };
    Ok((run, resp))
}

const PROMPT_CAPS: &[&str] = &["optional_max_turns", "stage_prompts"];

/// Engine 6: a stage that names a prompt sends, in order, the role's text,
/// the action's text and the stage's compiled brief as it goes out, with
/// their placeholders unfilled; the brief itself stays as it was. A stage
/// that names none sends no `prompt`.
#[test]
fn a_stage_prompt_goes_out_as_role_action_then_step() {
    let e = prompt_engine().with_prompts(prompt_texts(
        "You are {{role}}.",
        "Patch it per {{conventions}} and {{other}}.",
    ));
    let (mut run, resp) = prompt_start(&e, PROMPT_CAPS).expect("start");
    assert_eq!(resp.directive.stage_id, "outline");
    assert!(resp.directive.extras.prompt.is_none());
    let wire = serde_json::to_value(&resp.directive).expect("ser");
    assert!(wire.get("prompt").is_none(), "{wire}");

    let Decision::Execute(dir) = step(&e, &mut run, ok(&[DocumentKind::Plan])) else {
        panic!("expected build");
    };
    assert_eq!(dir.stage_id, "build");
    let prompt = dir.extras.prompt.clone().expect("prompt");
    assert_eq!(
        prompt.parts,
        vec![
            tamma_brain_protocol::PromptPart::Role {
                role: "builder".into(),
                text: "You are {{role}}.".into(),
            },
            tamma_brain_protocol::PromptPart::Action {
                role: "builder".into(),
                action: "patch".into(),
                text: "Patch it per {{conventions}} and {{other}}.".into(),
            },
            tamma_brain_protocol::PromptPart::Step {
                text: dir.compiled_brief.clone(),
            },
        ]
    );
    assert!(prompt.is_valid());
    // The brief is the one a stage without a prompt gets: the same pack
    // without the prompt.
    let plain = engine();
    let (mut other, _) = start_with(&plain, "sample-main", Some("v2"));
    let Decision::Execute(plain_dir) = step(&plain, &mut other, ok(&[DocumentKind::Plan])) else {
        panic!("expected build");
    };
    let strip = |b: &str| b.split("## Working agreements").next().map(str::to_string);
    assert_eq!(strip(&dir.compiled_brief), strip(&plain_dir.compiled_brief));
    assert!(plain_dir.extras.prompt.is_none());
    // On the wire, next to the brief.
    let wire = serde_json::to_value(&dir).expect("ser");
    assert_eq!(wire["prompt"]["parts"][0]["source"], "role");
    assert_eq!(wire["prompt"]["parts"][1]["source"], "action");
    assert_eq!(wire["prompt"]["parts"][2]["source"], "step");
    assert_eq!(wire["prompt"]["parts"][2]["text"], wire["compiled_brief"]);
    // The prompt is in the directive hash.
    let other_text = prompt_engine().with_prompts(prompt_texts("You are {{role}}.", "Other."));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let wf = e
        .registry()
        .resolve_pinned(
            &claims.pack_version,
            "sample-main",
            &claims.workflow_version,
        )
        .expect("pinned")
        .1;
    let stage = &wf.stages[claims.stage_idx as usize];
    let head = |e: &Engine| e.prompts().head_for(stage).expect("head");
    let wm = Watermarker::generate();
    let parts = |head| crate::engine::DirectiveParts {
        step_id: "s-1".into(),
        stage_id: "build",
        role: Role::Implementer,
        tier: ModelTier::Balanced,
        brief: "build".into(),
        acceptance_checks: &[],
        exact_calls: &[],
        max_retries: 1,
        pack_version: "sample@1.1.1",
        workflow_version: "1.0.0",
        output_schema: None,
        review_vote: None,
        labels: None,
        reads_stages: &[],
        extras: &crate::engine::NO_EXTRAS,
        prompt_head: head,
    };
    let a = crate::engine::finalize_directive(&wm, &claims, parts(head(&e)), NOW).expect("a");
    let b =
        crate::engine::finalize_directive(&wm, &claims, parts(head(&other_text)), NOW).expect("b");
    let none =
        crate::engine::finalize_directive(&wm, &claims, parts(Vec::new()), NOW).expect("none");
    assert_ne!(a.directive_hash, b.directive_hash);
    assert_ne!(a.directive_hash, none.directive_hash);
    assert_eq!(a.compiled_brief, none.compiled_brief);
}

/// A flow with stage prompts starts only for a client that declares
/// `stage_prompts` (426 otherwise), and only while every text it can need
/// is here; a flow without prompts starts as before.
#[test]
fn a_flow_with_prompts_needs_the_capability_and_its_texts() {
    let bare = prompt_engine();
    let e = bare.with_prompts(prompt_texts("Role.", "Action."));
    let err = prompt_start(&e, &["optional_max_turns"])
        .err()
        .expect("old client");
    assert!(
        matches!(err, CoreError::ClientLacks("stage_prompts")),
        "{err:?}"
    );
    assert_eq!(err.http_status(), 426);
    // Without the texts: not available, in neutral words.
    let err = prompt_start(&bare, PROMPT_CAPS).err().expect("no texts");
    assert_eq!(
        err,
        CoreError::NotAvailable(tamma_brain_protocol::WORKFLOW_UNAVAILABLE_REASON.into())
    );
    // One of the two is not enough.
    let mut only_role = crate::stage_prompt::PromptTexts::default();
    only_role.insert("builder/_system".into(), "Role.".into());
    let err = prompt_start(&bare.with_prompts(Arc::new(only_role)), PROMPT_CAPS)
        .err()
        .expect("no action text");
    assert!(matches!(err, CoreError::NotAvailable(_)), "{err:?}");
    // A flow without prompts needs neither.
    let quick = StartRunRequest {
        capabilities: Some(vec!["optional_max_turns".into()]),
        run_context: None,
        workflow_id: "sample-quick".into(),
        issue: issue(),
        client_request_id: None,
        protocol_version: Some("v2".into()),
        inputs: None,
        measured_failure: None,
    };
    bare.start_run(&auth(), &quick, NOW).expect("no prompts");
    prompt_start(&e, PROMPT_CAPS).expect("both");
    // A run whose texts are gone by its prompt's step stops there: the step
    // is not sent without them, nor with others.
    let (mut run, _) = prompt_start(&e, PROMPT_CAPS).expect("start");
    let claims = bare
        .open_bound(&auth(), &run.sealed, NOW + 1)
        .expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Plan]),
    };
    assert!(matches!(
        bare.advance(claims, &req, NOW + 1),
        Err(CoreError::NotAvailable(_))
    ));
    assert!(matches!(
        step(&e, &mut run, ok(&[DocumentKind::Plan])),
        Decision::Execute(_)
    ));
}

/// Over the bounds a prompt is never cut: the flow is not offered, and a
/// step that would go over them is not sent.
#[test]
fn a_prompt_over_its_bounds_makes_the_flow_unavailable() {
    use tamma_brain_protocol::limits as PL;
    let bare = prompt_engine();
    let at = |role: usize, action: usize| {
        bare.with_prompts(prompt_texts(&"r".repeat(role), &"a".repeat(action)))
    };
    // One text over 64 KiB.
    let err = prompt_start(&at(PL::MAX_PROMPT_PART_TEXT_BYTES + 1, 1), PROMPT_CAPS)
        .err()
        .expect("too long");
    assert!(matches!(err, CoreError::NotAvailable(_)), "{err:?}");
    // Both at 64 KiB: with any step text, over 128 KiB in all.
    let full = PL::MAX_PROMPT_PART_TEXT_BYTES;
    let err = prompt_start(&at(full, full), PROMPT_CAPS)
        .err()
        .expect("128 KiB");
    assert!(matches!(err, CoreError::NotAvailable(_)), "{err:?}");
    // Readiness keeps room for the least a step of the stage is sent: its
    // brief for the shortest issue and the shortest working agreements.
    // The old one-byte room offered a flow that could never run.
    let (_, wf) = bare
        .registry()
        .resolve_new(&auth().tenant_id, "sample-main")
        .expect("resolve");
    let build = wf
        .stages
        .iter()
        .find(|s| s.stage_id == "build")
        .expect("build");
    let least = crate::stage_prompt::least_step_bytes(build);
    assert!(least > crate::watermark::shortest_block_len(), "{least}");
    let room = PL::MAX_PROMPT_TEXT_BYTES - full;
    let err = prompt_start(&at(full, full - 1), PROMPT_CAPS)
        .err()
        .expect("one byte of room");
    assert!(matches!(err, CoreError::NotAvailable(_)), "{err:?}");
    let err = prompt_start(&at(full, room - least + 1), PROMPT_CAPS)
        .err()
        .expect("one byte short");
    assert!(matches!(err, CoreError::NotAvailable(_)), "{err:?}");
    // Exactly the least: offered. This issue's brief is longer than the
    // shortest, so its step is not sent rather than cut.
    let e = at(full, room - least);
    let (run, _) = prompt_start(&e, PROMPT_CAPS).expect("offered");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Plan]),
    };
    assert!(matches!(
        e.advance(claims, &req, NOW + 1),
        Err(CoreError::NotAvailable(_))
    ));
    // Well within: sent whole.
    let e = at(1000, 2000);
    let (mut ok_run, _) = prompt_start(&e, PROMPT_CAPS).expect("start");
    let Decision::Execute(dir) = step(&e, &mut ok_run, ok(&[DocumentKind::Plan])) else {
        panic!("expected build");
    };
    let parts = dir.extras.prompt.expect("prompt").parts;
    assert_eq!(parts[0].text().len(), 1000);
    assert_eq!(parts[1].text().len(), 2000);
}

/// On a step whose stage names a prompt, a `failed` receipt may say
/// `prompt.template_invalid`: it counts as a failed step. Anywhere else,
/// and with any other status or code, it is refused as before.
#[test]
fn a_prompt_step_takes_prompt_template_invalid_on_a_failed_receipt() {
    use tamma_brain_protocol::FillReasonCode;
    let e = prompt_engine().with_prompts(prompt_texts("Role.", "Action."));
    let at_build = || {
        let (mut run, _) = prompt_start(&e, PROMPT_CAPS).expect("start");
        assert_eq!(
            stage_of(&step(&e, &mut run, ok(&[DocumentKind::Plan]))),
            "build"
        );
        run
    };
    let attempt = |r: StepReceipt| -> CoreResult<(String, u8)> {
        let run = at_build();
        let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
        let req = NextStepRequest {
            run_token: run.sealed.clone(),
            step_seq: run.seq,
            stage_id: run.stage.clone(),
            receipt: r,
        };
        let out = e.advance(claims, &req, NOW + 1)?;
        let next = e
            .open_bound(&auth(), &out.response.run_token, NOW + 2)
            .expect("open");
        Ok((
            stage_of(&out.response.decision).to_string(),
            next.retry_count,
        ))
    };
    let mut invalid = failed();
    invalid.reason_code = Some(FillReasonCode::PromptTemplateInvalid);
    let taken = attempt(invalid).expect("taken");
    assert_eq!(taken, attempt(failed()).expect("failed"));
    assert_eq!(taken, ("build".to_string(), 1));
    let code = |r: StepReceipt| match attempt(r) {
        Err(CoreError::BadRequest(m)) => m,
        other => panic!("{:?}", other.map(|_| ())),
    };
    // Not with another status.
    let mut succeeded = ok(&[DocumentKind::Patch]);
    succeeded.reason_code = Some(FillReasonCode::PromptTemplateInvalid);
    assert_eq!(code(succeeded), "invalid_reason_code");
    let mut blocked = failed();
    blocked.status = ReceiptStatus::Blocked;
    blocked.reason_code = Some(FillReasonCode::PromptTemplateInvalid);
    assert_eq!(code(blocked), "invalid_reason_code");
    // Nor another code on a prompt step.
    for other in [
        FillReasonCode::FillTooLong,
        FillReasonCode::MissingStageOutput,
    ] {
        let mut r = failed();
        r.reason_code = Some(other);
        assert_eq!(code(r), "invalid_reason_code");
    }
    // Nor on a stage without a prompt in the same flow.
    let (run, _) = prompt_start(&e, PROMPT_CAPS).expect("start");
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let mut r = failed();
    r.reason_code = Some(FillReasonCode::PromptTemplateInvalid);
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: r,
    };
    match e.advance(claims, &req, NOW + 1) {
        Err(CoreError::BadRequest(m)) => assert_eq!(m, "invalid_reason_code"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("taken"),
    }
}

/// A resume at a wait (Tamma Desktop after a restart) shows the same wait
/// again, rebuilt from the token and the pinned stage: same `wait_id`,
/// `step_seq`, question and options (the deliver stage's fallback included).
/// Nothing moves, so the answer with the same token still continues the run.
#[test]
fn a_resume_at_a_wait_shows_the_same_wait() {
    let e = engine();
    let reshown = |run: &Run, wait: &AwaitHumanDirective, at: u64| {
        let claims = e.open_bound(&auth(), &run.sealed, at).expect("open");
        let mut req = respond_req(run, None, None);
        req.resume_state = Some(ResumeState::Interrupted);
        let out = e.respond(claims.clone(), &req, at).expect("resume");
        let again = e
            .tokens()
            .open_unchecked_expiry(&out.response.run_token)
            .expect("token");
        assert_eq!(again.step_seq, claims.step_seq);
        assert_eq!(again.pending_wait, claims.pending_wait);
        assert!(out.watermark_ids.is_empty());
        let got = await_of(out.response.decision);
        assert_eq!(
            serde_json::to_value(&got).expect("json"),
            serde_json::to_value(wait).expect("json")
        );
    };

    // An action approval.
    let mut run = main_at_send(&e);
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(wait.kind, HumanWaitKind::ActionApproval);
    reshown(&run, &wait, NOW + 5);
    reshown(&run, &wait, NOW + 6);
    assert_eq!(
        kind(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("approve")),
            &mut run,
            NOW + 7
        )),
        "execute"
    );

    // A deliver stage out of retries, with its fallback option.
    let mut run = main_at_send(&e);
    let wait = (0..10)
        .find_map(|_| match step(&e, &mut run, ok(&[])) {
            Decision::AwaitHuman(w) => Some(w),
            _ => None,
        })
        .expect("the stage runs out of retries");
    assert_eq!(wait.reason_code.as_deref(), Some("retries_exhausted"));
    assert!(wait.options.iter().any(|o| o.id == "use_fallback"));
    reshown(&run, &wait, NOW + 5);
    assert_eq!(
        stage_of(&respond(
            &e,
            respond_req(&run, Some(&wait.wait_id), Some("retry")),
            &mut run,
            NOW + 6
        )),
        "send"
    );
}

// #125: an automatic retry or resume keeps the stage's retry count.
mod auto_retry;
// Engine 7: a deliver stage that sends an unverified change back (on_revise).
mod deliver_revise;

// The automatic-answer floor: `auto` may not abort, decline or approve.
mod auto_floor;
// #125: an automatic answer never sends a run back past `max_loops`.
mod auto_loops;
// Tamma engine 22: a pack has no refusal to dispute or measure.
mod refusals;

/// Tamma #893: a pack has no commit stage, so `nothing_to_do` is refused at
/// its deliver stages, whatever the status, and never counts as delivered.
/// Nothing moves: the same step still takes its real outcome.
#[test]
fn nothing_to_do_is_refused_and_never_a_delivery() {
    let e = engine();
    let mut run = main_at_send(&e);
    for status in [ReceiptStatus::Succeeded, ReceiptStatus::Failed] {
        let mut receipt = act("push", ActionOutcome::NothingToDo);
        receipt.status = status;
        let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
        let res = e.advance(
            claims,
            &NextStepRequest {
                run_token: run.sealed.clone(),
                step_seq: run.seq,
                stage_id: run.stage.clone(),
                receipt,
            },
            NOW + 5,
        );
        assert!(
            matches!(&res, Err(CoreError::BadRequest(m))
                if m == "action_outcome nothing_to_do is only valid at a commit stage"),
            "{status:?}"
        );
    }
    assert_eq!(
        stage_of(&step(&e, &mut run, act("push", ActionOutcome::Done))),
        "propose"
    );
}

#[test]
fn old_lite_cursor_without_announcement_behaves_unchanged_with_checks_absent() {
    use tamma_brain_protocol::AbsentCheck;
    let e = engine();
    let (mut run, _) = start_with(&e, "sample-main", Some("v2"));
    assert_eq!(run.stage, "outline");
    step(&e, &mut run, ok(&[DocumentKind::Plan]));
    assert_eq!(run.stage, "build");
    step(&e, &mut run, ok(&[DocumentKind::Patch]));
    assert_eq!(run.stage, "probe");

    // Simulate a cursor sealed before checks_absent existed (no announcement saved).
    let mut old_claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    assert_eq!(
        old_claims.step_accepts_checks_absent,
        vec![AbsentCheck::Lint]
    );
    old_claims.step_accepts_checks_absent.clear();
    let old_token = e.tokens().seal(&old_claims).expect("seal");

    // Old cursor + lint missing + checks_absent ["lint"] -> fails back to build as before.
    let missing_lint = StepReceipt {
        tests_passed: Some(true),
        lint_passed: None,
        checks_absent: vec![AbsentCheck::Lint],
        ..ok(&[])
    };
    let out_missing = e
        .advance(
            e.open_bound(&auth(), &old_token, NOW + 2).expect("open"),
            &NextStepRequest {
                run_token: old_token.clone(),
                step_seq: run.seq,
                stage_id: "probe".into(),
                receipt: missing_lint,
            },
            NOW + 2,
        )
        .expect("advance");
    assert_eq!(
        stage_of(&out_missing.response.decision),
        "build",
        "old cursor without announcement must not accept absent lint"
    );

    // Old cursor + lint_passed=true + checks_absent ["lint"] -> passes to look as before.
    let lint_passed_with_absent = StepReceipt {
        tests_passed: Some(true),
        lint_passed: Some(true),
        checks_absent: vec![AbsentCheck::Lint],
        ..ok(&[])
    };
    let out_passed = e
        .advance(
            e.open_bound(&auth(), &old_token, NOW + 2).expect("open"),
            &NextStepRequest {
                run_token: old_token,
                step_seq: run.seq,
                stage_id: "probe".into(),
                receipt: lint_passed_with_absent,
            },
            NOW + 2,
        )
        .expect("advance");
    assert_eq!(
        stage_of(&out_passed.response.decision),
        "look",
        "old cursor without announcement must not treat lint_passed=true + checks_absent as contradiction"
    );
}

#[test]
fn lite_prior_summary_mentions_only_announced_and_accepted_absent_checks() {
    use tamma_brain_protocol::AbsentCheck;
    let e = engine();

    // outline announces nothing: checks_absent ["lint"] produces no sentence and no "lint absent".
    let (mut run_outline, _) = start_with(&e, "sample-main", Some("v2"));
    assert_eq!(run_outline.stage, "outline");
    let dec_build = step(
        &e,
        &mut run_outline,
        StepReceipt {
            tests_passed: None,
            lint_passed: None,
            checks_absent: vec![AbsentCheck::Lint],
            ..ok(&[DocumentKind::Plan])
        },
    );
    let Decision::Execute(build_dir) = dec_build else {
        panic!("expected build execute: {dec_build:?}");
    };
    assert_eq!(build_dir.stage_id, "build");
    assert!(
        !build_dir.compiled_brief.contains("This project has no"),
        "outline did not announce checks_absent: {}",
        build_dir.compiled_brief
    );
    assert!(
        !build_dir.compiled_brief.contains("lint absent"),
        "outline did not announce checks_absent: {}",
        build_dir.compiled_brief
    );

    // probe announces only ["lint"]: receipt naming ["typecheck"] produces no sentence.
    let (mut run_probe, _) = start_with(&e, "sample-main", Some("v2"));
    step(&e, &mut run_probe, ok(&[DocumentKind::Plan]));
    step(&e, &mut run_probe, ok(&[DocumentKind::Patch]));
    assert_eq!(run_probe.stage, "probe");
    let dec_look = step(
        &e,
        &mut run_probe,
        StepReceipt {
            tests_passed: Some(true),
            lint_passed: Some(true),
            checks_absent: vec![AbsentCheck::Typecheck],
            ..ok(&[])
        },
    );
    let Decision::Execute(look_dir) = dec_look else {
        panic!("expected look execute: {dec_look:?}");
    };
    assert_eq!(look_dir.stage_id, "look");
    assert!(
        !look_dir.compiled_brief.contains("This project has no"),
        "unannounced typecheck must not appear in summary: {}",
        look_dir.compiled_brief
    );

    // probe announces ["lint"]: contradictory lint_passed=true + ["lint"] produces no sentence.
    let (mut run_contra, _) = start_with(&e, "sample-main", Some("v2"));
    step(&e, &mut run_contra, ok(&[DocumentKind::Plan]));
    step(&e, &mut run_contra, ok(&[DocumentKind::Patch]));
    let dec_retry = step(
        &e,
        &mut run_contra,
        StepReceipt {
            tests_passed: Some(true),
            lint_passed: Some(true),
            checks_absent: vec![AbsentCheck::Lint],
            ..ok(&[])
        },
    );
    let Decision::Execute(retry_dir) = dec_retry else {
        panic!("expected build execute: {dec_retry:?}");
    };
    assert_eq!(retry_dir.stage_id, "build");
    assert!(
        !retry_dir.compiled_brief.contains("This project has no"),
        "contradictory lint report must not produce an absent-check sentence: {}",
        retry_dir.compiled_brief
    );
    assert!(
        !retry_dir.compiled_brief.contains("lint passed")
            && retry_dir.compiled_brief.contains("lint contradictory"),
        "the next brief names the contradiction: {}",
        retry_dir.compiled_brief
    );
}

/// The same token as a server that never announced an absent check sealed it.
fn without_announcement(e: &Engine, sealed: &str) -> String {
    let mut claims = e.open_bound(&auth(), sealed, NOW + 1).expect("open");
    claims.step_accepts_checks_absent.clear();
    e.tokens().seal(&claims).expect("seal")
}

#[test]
fn a_failed_or_contradictory_lint_takes_on_fail_with_or_without_the_announcement() {
    use tamma_brain_protocol::AbsentCheck;
    let pack_json = serde_json::json!({
        "pack_id": "revise-lint",
        "version": "1.0.0",
        "workflows": [
            {
                "workflow_id": "split-routes",
                "title": "Split routes",
                "version": "1.0.0",
                "entry": "verify",
                "limits": {
                    "max_total_steps": 16,
                    "max_loops": 4,
                    "run_ttl_ms": 3600000,
                    "step_ttl_ms": 300000
                },
                "gates": {
                    "ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
                    "plan": {"pass_at": 0.7, "revise_at": 0.4},
                    "gate": {"pass_at": 0.7, "revise_at": 0.4},
                    "autonomy": {"guided": 0.5, "autonomous": 0.8}
                },
                "stages": [
                    {
                        "stage_id": "verify",
                        "title": "Verify",
                        "role": "tester",
                        "tier": "balanced",
                        "kind": "verify",
                        "template": "Verify {{issue.title}}.",
                        "max_retries": 0,
                        "requires": {
                            "tests_pass": true,
                            "lint_pass": true
                        },
                        "on_pass": "complete",
                        "on_revise": "complete",
                        "on_fail": "escalate"
                    }
                ]
            }
        ]
    });
    let compiled = CompiledPack::compile(&pack_json.to_string(), &|_| None).expect("compile");
    let reg = Arc::new(PlaybookRegistry::new(compiled, NOW));
    let e = Engine::new(reg, TokenCodec::generate(1), Watermarker::generate());

    // A verify stage may send a revision straight to `complete`: a lint that did
    // not pass never takes that way, also on a step issued without announcement.
    for (lint, absent, announced) in [
        (Some(false), false, true),
        (Some(false), true, true),
        (Some(true), true, true),
        (None, false, true),
        (Some(false), false, false),
        (Some(false), true, false),
        (None, true, false),
    ] {
        let (mut run, _) = start_with(&e, "split-routes", Some("v1"));
        assert_eq!(run.stage, "verify");
        if !announced {
            run.sealed = without_announcement(&e, &run.sealed);
        }
        let d = step(
            &e,
            &mut run,
            StepReceipt {
                tests_passed: Some(true),
                lint_passed: lint,
                checks_absent: if absent {
                    vec![AbsentCheck::Lint]
                } else {
                    Vec::new()
                },
                ..ok(&[])
            },
        );
        assert!(
            matches!(d, Decision::Escalate(_)),
            "lint {lint:?}, absent {absent}, announced {announced}: {d:?}"
        );
    }
}

#[test]
fn a_gate_naming_lint_announces_it_only_where_lint_is_required() {
    use tamma_brain_protocol::AbsentCheck;
    let accepts = |lint_pass: bool| {
        let pack = serde_json::json!({
            "pack_id": "gate-lint", "version": "1.0.0",
            "workflows": [{
                "workflow_id": "w", "title": "W", "version": "1.0.0", "entry": "verify",
                "limits": {"max_total_steps": 16, "max_loops": 4, "run_ttl_ms": 3600000, "step_ttl_ms": 300000},
                "gates": {
                    "ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
                    "plan": {"pass_at": 0.7, "revise_at": 0.4},
                    "gate": {"pass_at": 0.7, "revise_at": 0.4},
                    "autonomy": {"guided": 0.5, "autonomous": 0.8}
                },
                "stages": [{
                    "stage_id": "verify", "title": "Verify", "role": "tester", "tier": "balanced",
                    "kind": "verify", "template": "Verify {{issue.title}}.", "max_retries": 0,
                    "requires": {"tests_pass": true, "lint_pass": lint_pass},
                    "exact_calls": [{"type": "verify_gate", "gate_id": "verify", "required_checks": ["build", "lint"]}],
                    "on_pass": "complete", "on_fail": "escalate"
                }]
            }]
        });
        let compiled = CompiledPack::compile(&pack.to_string(), &|_| None).expect("compile");
        let wf = compiled.workflows.get("w").expect("workflow").clone();
        stage_accepts_checks_absent(&wf.stages[0])
    };
    assert_eq!(accepts(true), vec![AbsentCheck::Build, AbsentCheck::Lint]);
    assert_eq!(accepts(false), vec![AbsentCheck::Build]);
}

#[test]
fn accepts_checks_absent_changes_directive_hash_only_when_non_empty() {
    use tamma_brain_protocol::{AbsentCheck, StepExtras};
    let e = engine();
    let run = main_at_send(&e);
    let mut claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    claims.tenant_id = "tenant-a".into();
    claims.seat_id = "seat-1".into();
    claims.step_seq = 3;
    claims.expires_at_ms = NOW + 60_000;
    let wm = Watermarker::new(&[7u8; 32]).expect("wm");
    let make = |extras: &StepExtras| {
        crate::engine::finalize_directive(
            &wm,
            &claims,
            crate::engine::DirectiveParts {
                step_id: "stp_fixed".into(),
                stage_id: "verify",
                role: Role::Tester,
                tier: ModelTier::Balanced,
                brief: "Verify.".into(),
                acceptance_checks: &[],
                exact_calls: &[],
                max_retries: 1,
                pack_version: "p@1",
                workflow_version: "1.0.0",
                output_schema: None,
                review_vote: None,
                labels: None,
                reads_stages: &[],
                extras,
                prompt_head: vec![],
            },
            NOW,
        )
        .expect("directive")
    };
    let none = make(&crate::engine::NO_EXTRAS);
    let empty = make(&StepExtras::default());
    let with_lint = make(&StepExtras {
        accepts_checks_absent: vec![AbsentCheck::Lint],
        ..StepExtras::default()
    });
    // Directive hash of this exact step on origin/main (before accepts_checks_absent).
    const ORIGIN_MAIN_HASH: &str =
        "b31bc5756ca0e8e78101aab3c7b7cb89bb8b6ffd9cdbe13f2be6e40eb8282242";
    assert_eq!(none.directive_hash, ORIGIN_MAIN_HASH);
    assert_eq!(empty.directive_hash, ORIGIN_MAIN_HASH);
    assert_ne!(with_lint.directive_hash, ORIGIN_MAIN_HASH);
}
