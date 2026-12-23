//! An automatic answer (`answered_by: auto`) never sends a run back past
//! `max_loops` (#125). A choice the flow routes to the same or an earlier
//! stage starts another round: within the loop budget `auto` may pick it,
//! once the budget is spent only the person may, whatever the choice
//! (`request_changes`, a question's `answer`, `skip` or `needs-human`). A
//! refused answer leaves no trace. The route is read as the engine takes
//! it: through a retry's `on_exhausted` fallback and a fan-out's
//! `on_depth_limit`, and a route that ends in another attempt at the stage
//! spends its retry budget, as #129's automatic retry does. Made-up packs
//! only; the triage flow's stages are lite-triage stage ids.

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

/// `draft` (work) → `check` (review) → complete, where `check` asks for a
/// verdict and `request_changes` takes `routes` (its `on_fail`,
/// `max_retries`, `on_exhausted`, `on_revise`).
fn review_flow(id: &str, routes: Value) -> Value {
    let mut check = json!({"stage_id": "check", "title": "check", "role": "reviewer",
        "tier": "fast", "kind": "review", "template": "x", "on_pass": "complete"});
    for (k, v) in routes.as_object().expect("routes") {
        check[k] = v.clone();
    }
    flow(
        id,
        2,
        "draft",
        json!([
            {"stage_id": "draft", "title": "draft", "role": "implementer", "tier": "fast",
             "kind": "work", "template": "x", "max_retries": 1,
             "on_pass": {"goto": "check"}, "on_fail": "retry", "on_exhausted": "escalate"},
            check
        ]),
    )
}

/// `made-up-loop`: `draft` (work) → `check` (review, which sends changes
/// back to `draft`) → complete. `made-up-fallback0` and `-fallback1`: the
/// review's `request_changes` is its `on_fail: retry`, with 0 or 1 retries
/// and `on_exhausted` back to `draft`. `made-up-no-exit`: the same retry with
/// no fallback (`escalate`). `made-up-split`: `start` → `check` (whose
/// changes go to the fan-out `fan`) → `fan`, whose `on_depth_limit` goes
/// back to `start`. The made-up triage flow: `ambiguity.score` →
/// `ambiguity.ask`, whose every answer goes back to `ambiguity.score`. All
/// allow one loop.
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
    let back = json!({"goto": "ambiguity.score"});
    let to_draft = json!({"goto": "draft"});
    let workflows = vec![
        review_flow(
            "made-up-fallback0",
            json!({"on_fail": "retry", "max_retries": 0, "on_exhausted": to_draft.clone()}),
        ),
        review_flow(
            "made-up-fallback1",
            json!({"on_fail": "retry", "max_retries": 1, "on_exhausted": to_draft}),
        ),
        review_flow(
            "made-up-halt",
            json!({"on_fail": "retry", "max_retries": 1, "on_revise": "halt",
                   "on_exhausted": "escalate"}),
        ),
        review_flow(
            "made-up-escalate",
            json!({"on_fail": "retry", "max_retries": 1, "on_revise": "escalate",
                   "on_exhausted": "escalate"}),
        ),
        review_flow(
            "made-up-done",
            json!({"on_fail": "retry", "max_retries": 1, "on_revise": "complete",
                   "on_exhausted": "escalate"}),
        ),
        review_flow(
            "made-up-no-exit",
            json!({"on_fail": "retry", "max_retries": 1, "on_exhausted": "escalate"}),
        ),
        flow(
            "made-up-split",
            2,
            "start",
            json!([
                {"stage_id": "start", "title": "start", "role": "implementer", "tier": "fast",
                 "kind": "work", "template": "x", "max_retries": 1,
                 "on_pass": {"goto": "check"}, "on_fail": "retry", "on_exhausted": "escalate"},
                {"stage_id": "check", "title": "check", "role": "reviewer", "tier": "fast",
                 "kind": "review", "template": "x", "max_retries": 1,
                 "on_pass": "complete", "on_fail": "retry", "on_revise": {"goto": "fan"},
                 "on_exhausted": "escalate"},
                {"stage_id": "fan", "title": "fan", "role": "orchestrator", "tier": "fast",
                 "kind": "fanout", "max_retries": 0, "on_pass": "complete",
                 "on_fail": {"goto": "start"}, "on_depth_limit": {"goto": "start"},
                 "spawn": [{"workflow_id": "made-up-child", "role": "implementer", "label": "one"}]}
            ]),
        ),
        {
            let mut child = flow(
                "made-up-child",
                2,
                "only",
                json!([{"stage_id": "only", "title": "only", "role": "implementer",
                    "tier": "fast", "kind": "work", "template": "x", "max_retries": 1,
                    "on_pass": "complete", "on_fail": "retry", "on_exhausted": "escalate"}]),
            );
            child["child_only"] = true.into();
            child
        },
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
        // `assess` → `fan`, which runs itself again, one level deeper each
        // time; at the depth limit `fan` goes on to `check` instead, whose
        // changes go forward to the fan-out `fan2`, which halts there.
        flow(
            "made-up-deep",
            2,
            "assess",
            json!([
                {"stage_id": "assess", "title": "assess", "role": "implementer", "tier": "fast",
                 "kind": "work", "template": "x", "max_retries": 1,
                 "on_pass": {"goto": "fan"}, "on_fail": "retry", "on_exhausted": "escalate"},
                {"stage_id": "fan", "title": "fan", "role": "orchestrator", "tier": "fast",
                 "kind": "fanout", "max_retries": 0, "on_pass": "complete",
                 "on_fail": "escalate", "on_depth_limit": {"goto": "check"},
                 "spawn": [{"workflow_id": "made-up-deep", "role": "implementer", "label": "one"}]},
                {"stage_id": "check", "title": "check", "role": "reviewer", "tier": "fast",
                 "kind": "review", "template": "x", "max_retries": 1,
                 "on_pass": "complete", "on_fail": "retry", "on_revise": {"goto": "fan2"},
                 "on_exhausted": "escalate"},
                {"stage_id": "fan2", "title": "fan2", "role": "orchestrator", "tier": "fast",
                 "kind": "fanout", "max_retries": 0, "on_pass": "complete",
                 "on_fail": "escalate", "on_depth_limit": "halt",
                 "spawn": [{"workflow_id": "made-up-child", "role": "implementer", "label": "one"}]}
            ]),
        ),
        flow(
            LITE_TRIAGE_WORKFLOW_ID,
            2,
            "ambiguity.score",
            json!([
                triage_stage(
                    "ambiguity.score",
                    // Its spent retries complete the run: the flow's one
                    // route to `complete`, which every pack needs. The
                    // tests never fail this stage.
                    json!({"on_pass": {"goto": "ambiguity.ask"}, "on_fail": "retry",
                           "on_exhausted": "complete"})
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
/// all go back to `ambiguity.score` here, so once the budget is spent each is the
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
        assert_eq!(stage_of(&d), "ambiguity.score", "{choice}");
        assert_eq!(claims_of(&e, &run).loop_count, 1, "{choice}");

        let wait = question_wait(&e, &mut run);
        assert_auto_refused(&e, &run, &wait, choice);
        let d = respond(
            &e,
            by(&run, &wait, choice, AnsweredBy::User),
            &mut run,
            NOW + 10,
        );
        assert_eq!(stage_of(&d), "ambiguity.score", "{choice}");
    }
}

fn missing_review() -> StepReceipt {
    let mut missing = ok(&[DocumentKind::Review]);
    missing.review_approved = None;
    missing
}

/// The review escalation `check` raises again, the run already at `check`.
fn review_wait_again(e: &Engine, run: &mut Run) -> AwaitHumanDirective {
    let wait = await_of(step(e, run, missing_review()));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    wait
}

fn auto(e: &Engine, run: &mut Run, wait: &AwaitHumanDirective, choice: &str) -> Decision {
    respond(e, by(run, wait, choice, AnsweredBy::Auto), run, NOW + 10)
}

/// `request_changes` is `check`'s `on_fail: retry`. With no retries, it goes
/// at once to `on_exhausted`, back to `draft`: a round. Taken while the run
/// has a loop left; once it is spent, the person's.
#[test]
fn a_retry_that_falls_back_to_an_earlier_stage_counts_as_a_round() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-fallback0", Some("v2"));
    let wait = review_wait(&e, &mut run);
    assert_eq!(
        stage_of(&auto(&e, &mut run, &wait, "request_changes")),
        "draft"
    );
    assert_eq!(claims_of(&e, &run).loop_count, 1);
    let wait = review_wait(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "draft");
    assert_eq!(claims_of(&e, &run).loop_count, 2);
}

/// With one retry: the first `request_changes` is another attempt at
/// `check` (it adds to the count), the next falls back to `draft`, a round.
/// In the next round an automatic `retry` spends the attempt, so the
/// automatic `request_changes` after it would fall back past `max_loops`:
/// the person's.
#[test]
fn an_auto_retry_then_request_changes_cannot_go_round_past_max_loops() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-fallback1", Some("v2"));
    let wait = review_wait(&e, &mut run);
    assert_eq!(
        stage_of(&auto(&e, &mut run, &wait, "request_changes")),
        "check"
    );
    assert_eq!(claims_of(&e, &run).retry_count, 1);
    let wait = review_wait_again(&e, &mut run);
    assert_eq!(
        stage_of(&auto(&e, &mut run, &wait, "request_changes")),
        "draft"
    );
    assert_eq!(claims_of(&e, &run).loop_count, 1);

    let wait = review_wait(&e, &mut run);
    assert_eq!(stage_of(&auto(&e, &mut run, &wait, "retry")), "check");
    assert_eq!(claims_of(&e, &run).retry_count, 1);
    let wait = review_wait_again(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "draft");
}

/// With no fallback, the engine retries `check` without limit. An automatic
/// `request_changes` there spends the stage's retry budget like an
/// automatic `retry`: once it is spent, the person's.
#[test]
fn auto_request_changes_cannot_re_run_a_review_without_limit() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-no-exit", Some("v2"));
    let wait = review_wait(&e, &mut run);
    assert_eq!(
        stage_of(&auto(&e, &mut run, &wait, "request_changes")),
        "check"
    );
    assert_eq!(claims_of(&e, &run).retry_count, 1);
    let wait = review_wait_again(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(stage_of(&d), "check");
    assert_eq!(claims_of(&e, &run).retry_count, 2);
    let wait = review_wait_again(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
}

fn place(stage_idx: u16, loop_count: u8, retry_count: u8, depth: u8) -> WaitPlace {
    WaitPlace {
        stage_idx,
        loop_count,
        retry_count,
        depth,
        is_v2: true,
    }
}

/// A child at the depth limit: `check`'s changes go forward to the fan-out
/// `fan`, which cannot spawn there, so its `on_depth_limit` takes the run
/// back to `start`: a round, as the engine routes it.
#[test]
fn a_fan_out_at_the_depth_limit_that_goes_back_is_a_round() {
    use tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH;
    use HumanWaitKind::Escalation;
    let pack = pack();
    let wf = &pack.workflows["made-up-split"];
    let (check, reason) = (1, "review_approval_unknown");
    let (target, why) = choice_target(wf, check, reason, "request_changes").expect("routed");
    assert_eq!(target, Target::Goto(2));
    let deep = resolve_route(wf, place(check, 0, 0, MAX_WORKFLOW_DEPTH), target, why).expect("r");
    assert_eq!(deep.end, RouteEnd::Execute);
    assert_eq!((deep.stage_idx, deep.loops), (0, 1));
    assert_eq!(deep.reason, "max_workflow_depth");
    let root = resolve_route(wf, place(check, 0, 0, 0), target, why).expect("r");
    assert_eq!(
        (root.end, root.stage_idx, root.loops),
        (RouteEnd::Spawn, 2, 0)
    );

    let may = |at| auto_may_answer(wf, at, Escalation, reason, "request_changes");
    assert!(may(place(check, 0, 0, MAX_WORKFLOW_DEPTH)), "a loop left");
    assert!(!may(place(check, 1, 0, MAX_WORKFLOW_DEPTH)), "loops spent");
    assert!(may(place(check, 1, 0, 0)), "a root run spawns: forward");
}

/// The shared check, as the flow runner asks it: a route that goes back
/// counts once the loops are spent; one that does the stage again counts
/// against its retries.
#[test]
fn auto_may_answer_judges_where_the_choice_goes() {
    use HumanWaitKind::Escalation;
    let pack = pack();
    let reason = "review_approval_unknown";
    let check = 1;
    let wf = &pack.workflows["made-up-loop"];
    for (loops, choice, may) in [
        (0, "request_changes", true),
        (1, "request_changes", false),
        (9, "request_changes", false),
        // `retry` is no route: #129 counts it.
        (1, "retry", true),
        // Still refused by the floor, whatever the loops.
        (0, "approve", false),
        (0, "abort", false),
    ] {
        assert_eq!(
            auto_may_answer(wf, place(check, loops, 0, 0), Escalation, reason, choice),
            may,
            "{loops} {choice}"
        );
    }
    let wf = &pack.workflows["made-up-no-exit"];
    for (retries, may) in [(0, true), (1, false), (5, false)] {
        assert_eq!(
            auto_may_answer(
                wf,
                place(check, 0, retries, 0),
                Escalation,
                reason,
                "request_changes"
            ),
            may,
            "{retries}"
        );
    }
}

/// A choice whose route ends the run is the person's, as `abort` is: here
/// the review's changes `halt` it.
#[test]
fn auto_may_not_halt_a_run() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-halt", Some("v2"));
    let wait = review_wait(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(kind(&d), "halt");
}

/// An escalation ends the run on v1 and is a wait on v2: only the one that
/// ends it is the person's. Lite raises waits on v2 only, so on Lite an
/// answer's escalation is always the wait, which `auto` may give.
#[test]
fn auto_may_not_give_an_escalation_that_ends_the_run() {
    use HumanWaitKind::Escalation;
    let pack = pack();
    let wf = &pack.workflows["made-up-escalate"];
    let (check, reason) = (1, "review_approval_unknown");
    let v1 = WaitPlace {
        is_v2: false,
        ..place(check, 0, 0, 0)
    };
    assert!(!auto_may_answer(
        wf,
        v1,
        Escalation,
        reason,
        "request_changes"
    ));
    assert!(auto_may_answer(
        wf,
        place(check, 0, 0, 0),
        Escalation,
        reason,
        "request_changes"
    ));

    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-escalate", Some("v2"));
    let wait = review_wait(&e, &mut run);
    let d = auto(&e, &mut run, &wait, "request_changes");
    assert_ne!(await_of(d).wait_id, wait.wait_id);
}

/// Finishing the work past a review that gave no approval is the person's:
/// the review's changes `complete` the run here.
#[test]
fn auto_may_not_complete_past_an_unapproved_review() {
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-done", Some("v2"));
    let wait = review_wait(&e, &mut run);
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(kind(&d), "complete");
    for reason in [
        "review_approval_unknown",
        "done_checks_failed",
        "change_unverified",
    ] {
        assert!(has_open_findings(reason), "{reason}");
    }
    for reason in ["blocked", "clarifying_questions", "retries_exhausted"] {
        assert!(!has_open_findings(reason), "{reason}");
    }
}

/// A made-up triage flow whose question, answered, completes the run.
fn ask_done_engine() -> Engine {
    let pack = json!({"pack_id": "made-up-ask", "version": "1.0.0", "workflows": [flow(
        LITE_TRIAGE_WORKFLOW_ID,
        2,
        "ambiguity.ask",
        json!([{"stage_id": "ambiguity.ask", "title": "ask", "role": "product_owner",
            "tier": "fast", "kind": "work", "template": "x", "max_retries": 1,
            "on_pass": "complete", "on_revise": "complete", "on_fail": "retry",
            "on_exhausted": "escalate"}]),
    )]})
    .to_string();
    let pack = CompiledPack::compile(&pack, &|_| None).expect("compiles");
    Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    )
}

/// A route to `complete` with nothing open stays automatic.
#[test]
fn auto_may_still_complete_a_run() {
    let e = ask_done_engine();
    let (mut run, _) = start_with(&e, LITE_TRIAGE_WORKFLOW_ID, Some("v3"));
    let mut r = ok(&[]);
    r.executed_role = Some(Role::ProductOwner);
    r.triage = Some(TriageReceipt::default());
    let wait = await_of(step(&e, &mut run, r));
    assert_eq!(wait.reason_code.as_deref(), Some("clarifying_questions"));
    let d = auto(&e, &mut run, &wait, "answer");
    assert_eq!(kind(&d), "complete");
}

/// `max_loops` at its largest, 255: the count and the round are added
/// without stopping at 255, so a run that has used all 255 loops cannot be
/// sent round again by `auto`.
#[test]
fn auto_may_not_go_round_past_255_loops() {
    use HumanWaitKind::Escalation;
    let mut wf = review_flow(
        "made-up-loop255",
        json!({"on_fail": "retry", "max_retries": 1, "on_revise": {"goto": "draft"},
               "on_exhausted": "escalate"}),
    );
    wf["limits"]["max_loops"] = 255.into();
    let pack = json!({"pack_id": "made-up", "version": "1.0.0", "workflows": [wf]}).to_string();
    let pack = CompiledPack::compile(&pack, &|_| None).expect("compiles");
    let wf = &pack.workflows["made-up-loop255"];
    assert_eq!(wf.limits.max_loops, 255);
    for (loops, may) in [(0, true), (254, true), (255, false)] {
        assert_eq!(
            auto_may_answer(
                wf,
                place(1, loops, 0, 0),
                Escalation,
                "review_approval_unknown",
                "request_changes"
            ),
            may,
            "{loops}"
        );
    }
}

/// A child at the depth limit, through `respond`: its review's changes go
/// forward to a fan-out that cannot spawn there and halts the run, so
/// `auto` may not give them and leaves no trace; the person may, and the
/// child halts.
#[test]
fn auto_may_not_halt_a_child_at_the_depth_limit() {
    use tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH;
    let e = engine();
    let (mut run, _) = start_with(&e, "made-up-deep", Some("v2"));
    let mut depth = 0;
    loop {
        match step(&e, &mut run, ok(&[])) {
            Decision::SpawnSubWorkflows(s) => {
                let child = &s.children[0];
                depth = child.depth;
                run = Run {
                    sealed: child.child_run_token.clone(),
                    seq: child.directive.step_seq,
                    stage: child.directive.stage_id.clone(),
                };
            }
            Decision::Execute(d) => {
                assert_eq!(d.stage_id, "check");
                break;
            }
            other => panic!("{}", kind(&other)),
        }
    }
    assert_eq!(depth, MAX_WORKFLOW_DEPTH);
    let mut missing = ok(&[DocumentKind::Review]);
    missing.review_approved = None;
    let wait = await_of(step(&e, &mut run, missing));
    assert_eq!(wait.reason_code.as_deref(), Some("review_approval_unknown"));
    assert_auto_refused(&e, &run, &wait, "request_changes");
    let d = respond(
        &e,
        by(&run, &wait, "request_changes", AnsweredBy::User),
        &mut run,
        NOW + 10,
    );
    assert_eq!(kind(&d), "halt");
}
