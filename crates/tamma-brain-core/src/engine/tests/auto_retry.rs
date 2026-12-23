//! An automatic `retry` or `resume` (`answered_by: auto`) at a `blocked`,
//! `review_approval_unknown` or default escalation keeps the stage's retry
//! count: the attempt it gives adds to it, as a failed attempt does. Once the
//! stage's retry budget is spent the run waits for the person
//! (`retries_exhausted`) and does not end. Only a person's answer resets the
//! count. Made-up packs only.

use serde_json::json;

use super::*;

/// The made-up flow's work stage allows this many retries.
const DRAFT_RETRIES: u8 = 2;

/// `draft` (work, fails to an escalation) → `check` (review) → complete.
fn engine_with(min_protocol: u32) -> Engine {
    let gates = json!({"ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
        "plan": {"pass_at": 0.7, "revise_at": 0.4}, "gate": {"pass_at": 0.7, "revise_at": 0.4},
        "autonomy": {"guided": 0.5, "autonomous": 0.8}});
    let pack = json!({
        "pack_id": "made-up", "version": "1.0.0",
        "workflows": [{
            "workflow_id": "made-up-flow", "version": "1.0.0", "title": "t",
            "min_protocol": min_protocol, "entry": "draft",
            "limits": {"max_total_steps": 0, "max_loops": 2, "run_ttl_ms": 0, "step_ttl_ms": 60000},
            "gates": gates,
            "stages": [
                {"stage_id": "draft", "title": "draft", "role": "implementer", "tier": "fast",
                 "kind": "work", "template": "x", "max_retries": DRAFT_RETRIES,
                 "on_pass": {"goto": "check"}, "on_fail": "escalate", "on_exhausted": "escalate"},
                {"stage_id": "check", "title": "check", "role": "reviewer", "tier": "fast",
                 "kind": "review", "template": "x", "max_retries": 1,
                 "on_pass": "complete", "on_fail": "escalate", "on_revise": {"goto": "draft"},
                 "on_exhausted": "escalate"}
            ]
        }]
    })
    .to_string();
    let pack = CompiledPack::compile(&pack, &|_| None).expect("compiles");
    Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    )
}

fn blocked() -> StepReceipt {
    let mut r = ok(&[]);
    r.status = ReceiptStatus::Blocked;
    r
}

fn retry_count(e: &Engine, run: &Run) -> u8 {
    e.open_bound_for_resume(&auth(), &run.sealed, NOW + 50, 86_400_000)
        .expect("open")
        .retry_count
}

fn answer(
    e: &Engine,
    run: &mut Run,
    wait: &AwaitHumanDirective,
    choice: &str,
    who: Option<AnsweredBy>,
) -> Decision {
    let mut req = respond_req(run, Some(&wait.wait_id), Some(choice));
    req.answered_by = who;
    respond(e, req, run, NOW + 10)
}

fn blocked_wait(e: &Engine, run: &mut Run) -> AwaitHumanDirective {
    let wait = await_of(step(e, run, blocked()));
    assert_eq!(wait.reason_code.as_deref(), Some("blocked"));
    wait
}

/// Blocked again and again, each time answered by `auto`: the run reaches the
/// person's `retries_exhausted` wait once the budget is spent, and waits.
#[test]
fn auto_answers_to_a_blocked_stage_spend_its_retry_budget() {
    for choice in ["retry", "resume"] {
        let e = engine_with(2);
        let (mut run, _) = start_with(&e, "made-up-flow", Some("v2"));
        for n in 1..=DRAFT_RETRIES {
            let wait = blocked_wait(&e, &mut run);
            let d = answer(&e, &mut run, &wait, choice, Some(AnsweredBy::Auto));
            assert_eq!(stage_of(&d), "draft", "{choice} {n}");
            assert_eq!(retry_count(&e, &run), n, "{choice}");
        }
        let wait = blocked_wait(&e, &mut run);
        let spent = await_of(answer(&e, &mut run, &wait, choice, Some(AnsweredBy::Auto)));
        assert_eq!(
            spent.reason_code.as_deref(),
            Some("retries_exhausted"),
            "{choice}"
        );
        assert_eq!(spent.kind, HumanWaitKind::Escalation);
        assert_ne!(spent.wait_id, wait.wait_id);
        // It waits for the person: the run has not ended.
        let claims = e
            .open_bound_for_resume(&auth(), &run.sealed, NOW + 50, 86_400_000)
            .expect("open");
        assert!(claims.is_awaiting_human(), "{choice}");
        assert_eq!(
            claims.pending_wait.as_ref().map(|w| w.wait_id.as_str()),
            Some(spent.wait_id.as_str())
        );
    }
}

/// The same at a default escalation (a failed `draft`) and at a review
/// escalation (`review_approval_unknown`).
#[test]
fn auto_retries_at_other_escalations_keep_the_count() {
    let e = engine_with(2);
    let (mut run, _) = start_with(&e, "made-up-flow", Some("v2"));
    let mut failed = ok(&[]);
    failed.status = ReceiptStatus::Failed;
    let wait = await_of(step(&e, &mut run, failed.clone()));
    assert_ne!(wait.reason_code.as_deref(), Some("blocked"));
    assert!(wait.options.iter().any(|o| o.id == "retry"));
    answer(&e, &mut run, &wait, "retry", Some(AnsweredBy::Auto));
    assert_eq!(retry_count(&e, &run), 1);

    let wait = blocked_wait(&e, &mut run);
    answer(&e, &mut run, &wait, "resume", Some(AnsweredBy::Auto));
    assert_eq!(retry_count(&e, &run), 2);
    let wait = await_of(step(&e, &mut run, failed));
    let spent = await_of(answer(&e, &mut run, &wait, "retry", Some(AnsweredBy::Auto)));
    assert_eq!(spent.reason_code.as_deref(), Some("retries_exhausted"));

    // Review: `check` has one retry.
    let (mut run, _) = start_with(&e, "made-up-flow", Some("v2"));
    assert_eq!(
        stage_of(&step(&e, &mut run, ok(&[DocumentKind::Patch]))),
        "check"
    );
    let mut missing = ok(&[DocumentKind::Review]);
    missing.review_approved = None;
    let wait = await_of(step(&e, &mut run, missing.clone()));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    assert_eq!(
        stage_of(&answer(
            &e,
            &mut run,
            &wait,
            "retry",
            Some(AnsweredBy::Auto)
        )),
        "check"
    );
    assert_eq!(retry_count(&e, &run), 1);
    let wait = await_of(step(&e, &mut run, missing));
    let spent = await_of(answer(&e, &mut run, &wait, "retry", Some(AnsweredBy::Auto)));
    assert_eq!(spent.reason_code.as_deref(), Some("retries_exhausted"));
}

/// A person's `retry` or `resume` (`user`, or `answered_by` left out) still
/// gives a fresh attempt, at a spent budget or within it.
#[test]
fn a_persons_retry_resets_the_count() {
    let e = engine_with(2);
    for who in [Some(AnsweredBy::User), None] {
        let (mut run, _) = start_with(&e, "made-up-flow", Some("v2"));
        let wait = blocked_wait(&e, &mut run);
        answer(&e, &mut run, &wait, "retry", Some(AnsweredBy::Auto));
        assert_eq!(retry_count(&e, &run), 1);
        let wait = blocked_wait(&e, &mut run);
        assert_eq!(
            stage_of(&answer(&e, &mut run, &wait, "resume", who)),
            "draft"
        );
        assert_eq!(retry_count(&e, &run), 0);

        // Spend it with `auto`, then the person grants another attempt.
        let spent = loop {
            let wait = blocked_wait(&e, &mut run);
            match answer(&e, &mut run, &wait, "retry", Some(AnsweredBy::Auto)) {
                Decision::AwaitHuman(w) => break w,
                d => assert_eq!(stage_of(&d), "draft"),
            }
        };
        assert_eq!(spent.reason_code.as_deref(), Some("retries_exhausted"));
        assert_eq!(
            stage_of(&answer(&e, &mut run, &spent, "retry", who)),
            "draft"
        );
        assert_eq!(retry_count(&e, &run), 0);
        // Within the budget again, `auto` still answers.
        let wait = blocked_wait(&e, &mut run);
        assert_eq!(
            stage_of(&answer(
                &e,
                &mut run,
                &wait,
                "retry",
                Some(AnsweredBy::Auto)
            )),
            "draft"
        );
    }
}

/// `auto` within the budget gives the attempt and the run goes on.
#[test]
fn auto_within_the_budget_still_answers() {
    let e = engine_with(2);
    let (mut run, _) = start_with(&e, "made-up-flow", Some("v2"));
    let wait = blocked_wait(&e, &mut run);
    assert_eq!(
        stage_of(&answer(
            &e,
            &mut run,
            &wait,
            "resume",
            Some(AnsweredBy::Auto)
        )),
        "draft"
    );
    assert_eq!(
        stage_of(&step(&e, &mut run, ok(&[DocumentKind::Patch]))),
        "check"
    );
    let s = summary_of(step(&e, &mut run, ok(&[DocumentKind::Review])));
    assert_eq!(s.outcome, Some(RunOutcome::Succeeded));
}

/// A v1 run has no waits: a blocked stage ends it escalated, as before.
#[test]
fn a_v1_run_ends_at_a_blocked_stage_as_before() {
    let e = engine_with(1);
    let (mut run, resp) = start_with(&e, "made-up-flow", None);
    assert_eq!(resp.protocol_version, "v1");
    match step(&e, &mut run, blocked()) {
        Decision::Escalate(x) => assert_eq!(x.reason_code, "blocked"),
        other => panic!("expected escalate, got {}", kind(&other)),
    }
}
