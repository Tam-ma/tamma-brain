//! An automatic answer (`answered_by: auto`) never sends a run back past
//! `max_loops` (#125). A choice the flow routes to the same or an earlier
//! stage starts another round: within the loop budget `auto` may pick it,
//! once the budget is spent only the person may, whatever the choice
//! (`request_changes`, a question's `answer`, `skip` or `needs-human`). A
//! refused answer leaves no trace. Made-up packs only.

use serde_json::{json, Value};
use tamma_brain_protocol::triage::{TriageReceipt, LITE_TRIAGE_WORKFLOW_ID};

use super::*;

const LIMITS: &str =
    r#"{"max_total_steps": 0, "max_loops": 1, "run_ttl_ms": 0, "step_ttl_ms": 60000}"#;

fn flow(id: &str, min_protocol: u32, entry: &str, stages: Value) -> Value {
    json!({
        "workflow_id": id, "version": "1.0.0", "title": "t",
        "min_protocol": min_protocol, "entry": entry,
        "limits": serde_json::from_str::<Value>(LIMITS).expect("limits"),
        "gates": {"ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
            "plan": {"pass_at": 0.7, "revise_at": 0.4}, "gate": {"pass_at": 0.7, "revise_at": 0.4},
            "autonomy": {"guided": 0.5, "autonomous": 0.8}},
        "stages": stages,
    })
}

/// `made-up-loop`: `draft` (work) → `check` (review, which sends changes
/// back to `draft`) → complete. The made-up triage flow: `prep` →
/// `ambiguity.ask`, whose every answer goes back to `prep`. Both allow one
/// loop.
fn pack() -> CompiledPack {
    let triage_stage = |id: &str, routes: Value| {
        let mut s = json!({"stage_id": id, "title": id, "role": "product_owner",
            "tier": "fast", "kind": "work", "template": "x", "max_retries": 1,
            "on_exhausted": "escalate"});
        for (k, v) in routes.as_object().expect("routes") {
            s[k] = v.clone();
        }
        s
    };
    let back = json!({"goto": "prep"});
    let workflows = vec![
        flow(
            "made-up-loop",
            2,
            "draft",
            json!([
                {"stage_id": "draft", "title": "draft", "role": "implementer", "tier": "fast",
                 "kind": "work", "template": "x", "max_retries": 1,
                 "on_pass": {"goto": "check"}, "on_fail": "retry", "on_exhausted": "escalate"},
                {"stage_id": "check", "title": "check", "role": "reviewer", "tier": "fast",
                 "kind": "review", "template": "x", "max_retries": 1,
                 "on_pass": "complete", "on_fail": "retry", "on_revise": {"goto": "draft"},
                 "on_exhausted": "escalate"}
            ]),
        ),
        flow(
            LITE_TRIAGE_WORKFLOW_ID,
            2,
            "prep",
            json!([
                triage_stage(
                    "prep",
                    json!({"on_pass": {"goto": "ambiguity.ask"}, "on_fail": "retry"})
                ),
                triage_stage(
                    "ambiguity.ask",
                    json!({"on_pass": back.clone(), "on_revise": back.clone(), "on_fail": back})
                ),
            ]),
        ),
    ];
    let pack =
        json!({"pack_id": "made-up", "version": "1.0.0", "workflows": workflows}).to_string();
    CompiledPack::compile(&pack, &|_| None).expect("compiles")
}

fn engine() -> Engine {
    Engine::new(
        Arc::new(PlaybookRegistry::new(pack(), NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    )
}

fn claims_of(e: &Engine, run: &Run) -> RunClaims {
    e.open_bound_for_resume(&auth(), &run.sealed, NOW + 50, 86_400_000)
        .expect("open")
}

fn by(run: &Run, wait: &AwaitHumanDirective, choice: &str, who: AnsweredBy) -> RespondRequest {
    let mut req = respond_req(run, Some(&wait.wait_id), Some(choice));
    req.answered_by = Some(who);
    req
}

/// `auto` choosing `choice` is refused, and nothing changed: the run is at
/// the same wait with the same counts and decisions.
fn assert_auto_refused(e: &Engine, run: &Run, wait: &AwaitHumanDirective, choice: &str) {
    let before = claims_of(e, run);
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 5).expect("open");
    let req = by(run, wait, choice, AnsweredBy::Auto);
    assert_eq!(
        e.respond(claims, &req, NOW + 5).err(),
        Some(CoreError::BadRequest(
            tamma_brain_protocol::CELL_ERROR_APPROVAL_REQUIRES_USER.into()
        )),
        "{choice}"
    );
    let after = claims_of(e, run);
    assert!(after.is_awaiting_human(), "{choice}");
    assert_eq!(
        after.pending_wait.as_ref().map(|w| w.wait_id.as_str()),
        Some(wait.wait_id.as_str()),
        "{choice}"
    );
    assert_eq!(after.loop_count, before.loop_count, "{choice}");
    assert_eq!(after.retry_count, before.retry_count, "{choice}");
    assert_eq!(after.step_seq, before.step_seq, "{choice}");
    assert_eq!(after.user_decisions, before.user_decisions, "{choice}");
}

/// `check` with no review verdict: the review escalation.
fn review_wait(e: &Engine, run: &mut Run) -> AwaitHumanDirective {
    assert_eq!(stage_of(&step(e, run, ok(&[DocumentKind::Patch]))), "check");
    let mut missing = ok(&[DocumentKind::Review]);
    missing.review_approved = None;
    let wait = await_of(step(e, run, missing));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    wait
}

#[test]
fn auto_sends_a_review_back_while_loops_last_and_never_past_max_loops() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-loop", Some("v2"));
    let wait = review_wait(&e, &mut run);
    // Within the budget: taken, and it is a loop.
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::Auto),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "draft");
    assert_eq!(claims_of(&e, &run).loop_count, 1);

    // The budget is spent: the person's.
    let wait = review_wait(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    // `retry` keeps the run at `check`: not a round, still automatic.
    let d = respond(
        &e,
        by(&run, &wait, "retry", AnsweredBy::Auto),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "check");
    let mut missing = ok(&[DocumentKind::Review]);
    missing.review_approved = None;
    let wait = await_of(step(&e, &mut run, missing));
    assert_auto_refused(&e, &run, &wait, "request_changes");
    // The person may send it back.
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "draft");
    assert_eq!(claims_of(&e, &run).loop_count, 2);
}

/// The made-up triage flow at `ambiguity.ask`: its clarifying questions.
fn question_wait(e: &Engine, run: &mut Run) -> AwaitHumanDirective {
    let mut r = ok(&[]);
    r.executed_role = Some(Role::ProductOwner);
    r.triage = Some(TriageReceipt::default());
    assert_eq!(stage_of(&step(e, run, r.clone())), "ambiguity.ask");
    let wait = await_of(step(e, run, r));
    assert_eq!(wait.kind, HumanWaitKind::Question);
    assert_eq!(wait.reason_code.as_deref(), Some("clarifying_questions"));
    wait
}

/// Whatever the choice: a question's `answer`, `skip` and `needs-human`
/// all go back to `prep` here, so once the budget is spent each is the
/// person's.
#[test]
fn every_choice_that_goes_back_is_the_persons_once_loops_are_spent() {
    let e = engine();
    for choice in ["answer", "skip", "needs-human"] {
        let (mut run, _) = start_with(&e, LITE_TRIAGE_WORKFLOW_ID, Some("v3"));
        let wait = question_wait(&e, &mut run);
        let d = respond(
            &e,
            by(&run, &wait, choice, AnsweredBy::Auto),
            &mut run,
            NOW + 10,
        );
        assert_eq!(stage_of(&d), "prep", "{choice}");
        assert_eq!(claims_of(&e, &run).loop_count, 1, "{choice}");

        let wait = question_wait(&e, &mut run);
        assert_auto_refused(&e, &run, &wait, choice);
        let d = respond(
            &e,
            by(&run, &wait, choice, AnsweredBy::User),
            &mut run,
            NOW + 10,
        );
        assert_eq!(stage_of(&d), "prep", "{choice}");
    }
}

/// The shared check, as the flow runner asks it: only a goto to the same or
/// an earlier stage counts, and only once the budget is spent.
#[test]
fn auto_may_answer_judges_where_the_choice_goes() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-loop", Some("v2"));
    let wait = review_wait(&e, &mut run);
    let pack = pack();
    let wf = &pack.workflows["made-up-loop"];
    let check = 1;
    let reason = "review_approval_unknown";
    use HumanWaitKind::Escalation;
    for (loops, choice, may) in [
        (0, "request_changes", true),
        (1, "request_changes", false),
        (9, "request_changes", false),
        // `retry` does the same stage again: no round.
        (1, "retry", true),
        // Still refused by the floor, whatever the loops.
        (0, "approve", false),
        (0, "abort", false),
    ] {
        assert_eq!(
            auto_may_answer(wf, check, loops, Escalation, reason, choice),
            may,
            "{loops} {choice}"
        );
    }
    assert_eq!(wait.stage_id, "check");
}
