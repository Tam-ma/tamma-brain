use std::sync::Arc;

use tamma_brain_protocol::{
    ChildRunSummary, DocumentKind, DocumentSummary, ExactCall, ModelOffer, ProviderOffer,
    ReceiptStatus,
};

use super::*;
use crate::pack::{CompiledPack, REFERENCE_PACK_JSON};

const NOW: u64 = 1_800_000_000_000;

fn engine() -> Engine {
    let reg = Arc::new(PlaybookRegistry::new(
        CompiledPack::reference().expect("pack"),
        NOW,
    ));
    Engine::new(reg, TokenCodec::generate(1), Watermarker::generate())
}

fn auth() -> AuthContext {
    AuthContext {
        tenant_id: "tenant-a".into(),
        seat_id: "seat-1".into(),
        device_id: "dev-1".into(),
        pool: tamma_brain_protocol::CellPool::Desktop,
        seat_tier: tamma_brain_protocol::SeatTier::Pro,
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
        status: ReceiptStatus::Succeeded,
        documents: kinds.iter().map(|k| doc(*k, "done")).collect(),
        tests_passed: Some(true),
        lint_passed: Some(true),
        review_approved: Some(true),
        notes: None,
        child_summaries: vec![],
        action_outcome: None,
        action_key: None,
    }
}

fn failed() -> StepReceipt {
    StepReceipt {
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
    }
}

struct Run {
    sealed: String,
    seq: u32,
    stage: String,
}

fn start(e: &Engine, workflow: &str) -> (Run, StartRunResponse) {
    let resp = e
        .start_run(
            &auth(),
            &StartRunRequest {
                workflow_id: workflow.into(),
                issue: issue(),
                client_request_id: None,
                protocol_version: None,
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
    let (mut run, resp) = start(&e, "issue-to-pr");
    assert_eq!(resp.directive.stage_id, "clarify");
    assert_eq!(resp.pack_version, "reference@1.0.0");
    assert_eq!(resp.workflow_version, "1.0.0");
    use DocumentKind::*;
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Summary]))), "plan");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Plan]))), "implement");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[Patch]))), "verify");
    assert_eq!(stage_of(&step(&e, &mut run, ok(&[TestReport]))), "review");
    match step(&e, &mut run, ok(&[Review])) {
        Decision::Complete(s) => {
            assert_eq!(s.steps_executed, 5);
            assert_eq!(s.receipt_chain_hash.len(), 64);
            assert!(s.parent_run_id.is_none());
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
fn missing_requirements_retry_then_escalate() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    // plan without plan document: retry ×2 then escalate.
    let d = step(&e, &mut run, ok(&[Summary]));
    match &d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "plan");
            assert!(x.compiled_brief.contains("Attempt 2 of 3"));
        }
        other => panic!("{}", kind(other)),
    }
    step(&e, &mut run, ok(&[Summary]));
    match step(&e, &mut run, ok(&[Summary])) {
        Decision::Escalate(x) => {
            assert_eq!(x.reason_code, "retries_exhausted");
            assert_eq!(x.stage_id, "plan");
        }
        other => panic!("{}", kind(&other)),
    }
}

#[test]
fn loop_budget_escalates() {
    let e = engine();
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));
    step(&e, &mut run, ok(&[Plan]));
    step(&e, &mut run, ok(&[Patch]));
    // verify ↔ repair ping-pong: each repair→verify is a backward edge.
    let mut last = None;
    for _ in 0..10 {
        let d = step(&e, &mut run, failed());
        if let Decision::Escalate(_) = d {
            last = Some(d);
            break;
        }
        let d = step(&e, &mut run, ok(&[Patch]));
        if let Decision::Escalate(_) = d {
            last = Some(d);
            break;
        }
    }
    match last {
        Some(Decision::Escalate(x)) => assert_eq!(x.reason_code, "loop_budget_exhausted"),
        other => panic!("{}", other.as_ref().map_or("none", kind)),
    }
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
    let brief = &resp.directive.compiled_brief;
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
    assert_eq!(who.step_id, resp.directive.step_id);
    assert_eq!(who.watermark_id, resp.directive.watermark_id);
}

#[test]
fn directives_carry_exact_calls() {
    let e = engine();
    let (mut run, resp) = start(&e, "issue-to-pr");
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
    step(&e, &mut run, ok(&[Summary]));
    step(&e, &mut run, ok(&[Plan]));
    let d = step(&e, &mut run, ok(&[Patch]));
    match d {
        Decision::Execute(x) => {
            assert_eq!(x.stage_id, "verify");
            assert!(x.exact_calls.iter().any(|c| matches!(c,
                ExactCall::VerifyGate { gate_id, required_checks } if gate_id == "ci-equivalent" && required_checks == &["tests", "lint"])));
        }
        other => panic!("{}", kind(&other)),
    }
    step(&e, &mut run, ok(&[TestReport]));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let (_, wf) = e
        .registry()
        .resolve_pinned(&claims.pack_version, "issue-to-pr", "1.0.0")
        .expect("wf");
    let review = &wf.stages[claims.stage_idx as usize];
    assert!(review
        .exact_calls
        .iter()
        .any(|c| matches!(c, ExactCall::McpTool { server, .. } if server == "github")));
    assert!(review.exact_calls.iter().any(
        |c| matches!(c, ExactCall::GitAction { action_key } if action_key == "open_pull_request")
    ));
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
    let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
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
            workflow_id: "subtask".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
        },
        NOW,
    );
    assert!(matches!(r, Err(CoreError::NotFound(_))));
    let r = e.start_run(
        &auth(),
        &StartRunRequest {
            workflow_id: "custom-user-flow".into(),
            issue: issue(),
            client_request_id: None,
            protocol_version: None,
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
    let (mut run, _) = start(&e, "issue-to-pr");
    use DocumentKind::*;
    step(&e, &mut run, ok(&[Summary]));

    let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    v["version"] = "2.0.0".into();
    v["workflows"][0]["version"] = "2.0.0".into();
    let v2 = CompiledPack::compile(&v.to_string(), &|_| None).expect("v2");
    e.registry()
        .publish(v2, false, vec![], NOW)
        .expect("publish");

    // Old run continues on v1.
    match step(&e, &mut run, ok(&[Plan])) {
        Decision::Execute(d) => {
            assert_eq!(d.pack_version, "reference@1.0.0");
            assert_eq!(d.workflow_version, "1.0.0");
        }
        other => panic!("{}", kind(&other)),
    }
    // New run gets v2.
    let (_, resp) = start(&e, "issue-to-pr");
    assert_eq!(resp.pack_version, "reference@2.0.0");
    assert_eq!(resp.workflow_version, "2.0.0");

    e.registry().retire("reference@1.0.0").expect("retire");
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
fn run_and_step_budgets_halt() {
    let e = engine();
    let (run, _) = start(&e, "issue-to-pr");
    let claims = e.open_bound(&auth(), &run.sealed, NOW).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: ok(&[DocumentKind::Summary]),
    };
    // Past the run budget (token itself still valid in this direct call).
    let mut old = claims.clone();
    old.run_started_ms = NOW - 86_400_001;
    let out = e.advance(old, &req, NOW).expect("advance");
    assert!(matches!(
        out.response.decision,
        Decision::Halt(HaltReason {
            code: HaltCode::RunExpired,
            ..
        })
    ));
    let mut many = claims;
    many.total_steps = 39;
    let out = e.advance(many, &req, NOW).expect("advance");
    assert!(matches!(
        out.response.decision,
        Decision::Halt(HaltReason {
            code: HaltCode::StepBudgetExhausted,
            ..
        })
    ));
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
