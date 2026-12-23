//! The automatic-answer floor: an `answered_by: auto` answer may not abort a
//! run, approve or decline an action approval, sign off a missing review,
//! fall back (`use_fallback`) or grant the extra round `reverify` gives. Each is refused with the
//! cells' `approval_requires_user`, leaving the run at the wait. Every other
//! automatic choice is taken, and a person (`user`, or `answered_by` left
//! out) may pick all three. Made-up packs only.

use serde_json::json;
use tamma_brain_protocol::triage::{TriageReceipt, LITE_TRIAGE_WORKFLOW_ID};

use super::*;

fn refused() -> Option<CoreError> {
    Some(CoreError::BadRequest(
        tamma_brain_protocol::CELL_ERROR_APPROVAL_REQUIRES_USER.into(),
    ))
}

fn by(
    run: &Run,
    wait: &AwaitHumanDirective,
    choice: &str,
    who: Option<AnsweredBy>,
) -> RespondRequest {
    let mut req = respond_req(run, Some(&wait.wait_id), Some(choice));
    req.answered_by = who;
    req
}

/// `auto` choosing `choice` is refused, and the run is still at the wait.
fn assert_auto_refused(e: &Engine, run: &Run, wait: &AwaitHumanDirective, choice: &str) {
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    let req = by(run, wait, choice, Some(AnsweredBy::Auto));
    assert_eq!(
        e.respond(claims, &req, NOW + 5).err(),
        refused(),
        "{choice}"
    );
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 6).expect("open");
    assert!(claims.is_awaiting_human(), "{choice}");
    assert_eq!(
        claims.pending_wait.as_ref().map(|w| w.wait_id.as_str()),
        Some(wait.wait_id.as_str()),
        "{choice}"
    );
}

fn approval_wait(e: &Engine) -> (Run, AwaitHumanDirective) {
    let mut run = main_at_send(e);
    let wait = await_of(step(e, &mut run, act("push", ActionOutcome::NeedsApproval)));
    assert_eq!(wait.kind, HumanWaitKind::ActionApproval);
    assert!(wait.options.iter().all(|o| !o.orchestrator));
    (run, wait)
}

fn blocked_wait(e: &Engine) -> (Run, AwaitHumanDirective) {
    let (mut run, _) = start_with(e, "sample-main", Some("v2"));
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let wait = await_of(step(e, &mut run, blocked));
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert_eq!(wait.reason_code.as_deref(), Some("blocked"));
    (run, wait)
}

fn review_wait(e: &Engine) -> (Run, AwaitHumanDirective) {
    let (mut run, _) = start_with(e, "sample-main", Some("v2"));
    use DocumentKind::*;
    step(e, &mut run, ok(&[Plan]));
    step(e, &mut run, ok(&[Patch]));
    step(e, &mut run, ok(&[TestReport]));
    let mut missing_review = ok(&[Review]);
    missing_review.review_approved = None;
    let wait = await_of(step(e, &mut run, missing_review));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    (run, wait)
}

/// A made-up one-stage triage flow whose only stage asks clarifying questions.
fn question_engine() -> Engine {
    let stage = |id: &str| {
        json!({"stage_id": id, "title": id, "role": "product_owner", "tier": "fast",
            "kind": "work", "template": "x", "max_retries": 1,
            "on_pass": "complete", "on_revise": "complete", "on_fail": "retry",
            "on_exhausted": "escalate"})
    };
    let pack = json!({
        "pack_id": "made-up", "version": "1.0.0",
        "workflows": [{
            "workflow_id": LITE_TRIAGE_WORKFLOW_ID, "version": "1.0.0", "title": "t",
            "min_protocol": 2, "entry": "ambiguity.ask",
            "limits": {"max_total_steps": 0, "max_loops": 2, "run_ttl_ms": 0, "step_ttl_ms": 60000},
            "gates": {
                "ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
                "plan": {"pass_at": 0.7, "revise_at": 0.4},
                "gate": {"pass_at": 0.7, "revise_at": 0.4},
                "autonomy": {"guided": 0.5, "autonomous": 0.8}
            },
            "stages": [stage("ambiguity.ask")]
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

fn question_wait(e: &Engine) -> (Run, AwaitHumanDirective) {
    let (mut run, _) = start_with(e, LITE_TRIAGE_WORKFLOW_ID, Some("v3"));
    let mut r = ok(&[]);
    r.executed_role = Some(Role::ProductOwner);
    r.triage = Some(TriageReceipt::default());
    let wait = await_of(step(e, &mut run, r));
    assert_eq!(wait.kind, HumanWaitKind::Question);
    assert_eq!(wait.reason_code.as_deref(), Some("clarifying_questions"));
    (run, wait)
}

#[test]
fn auto_may_not_approve_decline_or_abort_an_action_approval() {
    let e = engine();
    for choice in ["approve", "deny", "abort"] {
        let (run, wait) = approval_wait(&e);
        assert_auto_refused(&e, &run, &wait, choice);
    }
}

#[test]
fn auto_may_not_abort_any_wait() {
    let e = engine();
    let (run, wait) = blocked_wait(&e);
    assert_auto_refused(&e, &run, &wait, "abort");
    let (run, wait) = review_wait(&e);
    assert_auto_refused(&e, &run, &wait, "abort");
}

/// A review escalation's `approve` (`review_approval_unknown`) stands in
/// for the missing review verdict and routes on to `on_pass`: delivered
/// unreviewed. It is the person's: `auto` is refused, and the run is still
/// at the wait; a person (`user`, or `answered_by` left out) may give it.
#[test]
fn auto_may_not_sign_off_a_missing_review() {
    let e = engine();
    let (run, wait) = review_wait(&e);
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert!(wait.options.iter().any(|o| o.id == "approve"));
    assert_auto_refused(&e, &run, &wait, "approve");
    for who in [Some(AnsweredBy::User), None] {
        let (mut run, wait) = review_wait(&e);
        let req = by(&run, &wait, "approve", who);
        assert_eq!(stage_of(&respond(&e, req, &mut run, NOW + 10)), "send");
    }
}

#[test]
fn a_person_may_approve_decline_or_abort() {
    let e = engine();
    for who in [Some(AnsweredBy::User), None] {
        let (mut run, wait) = approval_wait(&e);
        let d = respond(&e, by(&run, &wait, "approve", who), &mut run, NOW + 10);
        assert_eq!(stage_of(&d), "send");

        // Declined: the fallback, a local merge.
        let (mut run, wait) = approval_wait(&e);
        let d = respond(&e, by(&run, &wait, "deny", who), &mut run, NOW + 10);
        assert_eq!(stage_of(&d), "fold");

        let (mut run, wait) = approval_wait(&e);
        match respond(&e, by(&run, &wait, "abort", who), &mut run, NOW + 10) {
            Decision::Escalate(x) => assert_eq!(x.reason_code, "aborted_by_human"),
            other => panic!("expected escalate, got {}", kind(&other)),
        }

        let (mut run, wait) = blocked_wait(&e);
        match respond(&e, by(&run, &wait, "abort", who), &mut run, NOW + 10) {
            Decision::Escalate(x) => assert_eq!(x.reason_code, "aborted_by_human"),
            other => panic!("expected escalate, got {}", kind(&other)),
        }
    }
}

#[test]
fn auto_may_answer_an_escalation() {
    let e = engine();
    for choice in ["resume", "retry"] {
        let (mut run, wait) = blocked_wait(&e);
        let req = by(&run, &wait, choice, Some(AnsweredBy::Auto));
        assert_eq!(stage_of(&respond(&e, req, &mut run, NOW + 10)), "outline");
    }
    // A review escalation's `request_changes` is the safe direction,
    // bounded by the loop budget.
    let (mut run, wait) = review_wait(&e);
    let req = by(&run, &wait, "request_changes", Some(AnsweredBy::Auto));
    assert!(matches!(
        respond(&e, req, &mut run, NOW + 10),
        Decision::Execute(_)
    ));
}

#[test]
fn auto_may_answer_a_question() {
    let e = question_engine();
    for choice in ["answer", "skip", "needs-human"] {
        let (mut run, wait) = question_wait(&e);
        let req = by(&run, &wait, choice, Some(AnsweredBy::Auto));
        // Taken: the run moves on (`needs-human` hands it to a person, a
        // new wait), never back to the same wait.
        match respond(&e, req, &mut run, NOW + 10) {
            Decision::AwaitHuman(w) => assert_ne!(w.wait_id, wait.wait_id, "{choice}"),
            Decision::Execute(_) | Decision::Complete(_) | Decision::Escalate(_) => {}
            other => panic!("{choice}: {}", kind(&other)),
        }
    }
}
