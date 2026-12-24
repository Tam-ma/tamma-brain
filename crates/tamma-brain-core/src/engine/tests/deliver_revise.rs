//! Engine 7: a deliver stage's `needs_revision` (Desktop's
//! `git_action.unverified_change`) follows the stage's `on_revise` back
//! through the flow's own stages, never carries an approval over, and is
//! bounded by `limits.max_loops`. Made-up packs only.

use serde_json::{json, Value};

use super::*;

/// The stages of the made-up `ship` flow, in the order a run goes through them.
const ORDER: [&str; 8] = [
    "build", "verify", "sync", "review", "accept", "push", "pr", "merge",
];

/// Each delivery stage and the action it requests.
const DELIVERIES: [(&str, &str); 3] = [
    ("push", "push"),
    ("pr", "open_pull_request"),
    ("merge", "merge"),
];

fn stage(id: &str, kind: &str, role: &str, routes: Value) -> Value {
    let mut s = json!({"stage_id": id, "title": id, "role": role, "tier": "fast",
        "kind": kind, "template": "x", "max_retries": 1});
    for (k, v) in routes.as_object().expect("routes") {
        s[k] = v.clone();
    }
    s
}

fn deliver(id: &str, action_key: &str, next: Value, revise: bool) -> Value {
    let mut s = stage(
        id,
        "deliver",
        "implementer",
        json!({"exact_calls": [{"type": "git_action", "action_key": action_key}],
               "on_pass": next, "on_fail": "retry"}),
    );
    if revise {
        s["on_revise"] = json!({"goto": "verify"});
    }
    s
}

/// build → verify → sync → review → accept → push → pr → merge. The playbook
/// declares `engine`; with `revise`, each deliver stage's `on_revise` goes
/// back to `verify`.
fn ship_pack(engine: u32, revise: bool, max_loops: u8) -> String {
    let gates = json!({"ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
        "plan": {"pass_at": 0.7, "revise_at": 0.4}, "gate": {"pass_at": 0.7, "revise_at": 0.4},
        "autonomy": {"guided": 0.5, "autonomous": 0.8}});
    let stages = json!([
        stage(
            "build",
            "work",
            "implementer",
            json!({"on_pass": {"goto": "verify"}, "on_fail": "retry"})
        ),
        stage(
            "verify",
            "verify",
            "tester",
            json!({"requires": {"tests_pass": true},
                   "on_pass": {"goto": "sync"}, "on_fail": {"goto": "build"}})
        ),
        stage(
            "sync",
            "work",
            "implementer",
            json!({"on_pass": {"goto": "review"}, "on_fail": "retry"})
        ),
        stage(
            "review",
            "review",
            "reviewer",
            json!({"on_pass": {"goto": "accept"}, "on_fail": "escalate",
                   "on_revise": {"goto": "build"}})
        ),
        stage(
            "accept",
            "work",
            "tester",
            json!({"on_pass": {"goto": "push"}, "on_fail": "retry"})
        ),
        deliver("push", "push", json!({"goto": "pr"}), revise),
        deliver("pr", "open_pull_request", json!({"goto": "merge"}), revise),
        deliver("merge", "merge", json!("complete"), revise),
    ]);
    json!({"pack_id": "made-up", "version": "1.0.0", "workflows": [{
        "workflow_id": "ship", "version": "1.0.0", "title": "Ship", "entry": "build",
        "min_protocol": 2,
        "requires": {"engine": format!(">={engine}"), "gateway": format!(">=0.{engine}.0")},
        "limits": {"max_total_steps": 0, "max_loops": max_loops, "run_ttl_ms": 0,
                   "step_ttl_ms": 60000},
        "gates": gates, "stages": stages}]})
    .to_string()
}

fn ship_engine(pack_json: &str) -> Engine {
    let pack = CompiledPack::compile(pack_json, &|_| None).expect("compile");
    Engine::new(
        Arc::new(PlaybookRegistry::new(pack, NOW)),
        TokenCodec::generate(1),
        Watermarker::generate(),
    )
}

fn ship_request(protocol_version: Option<&str>) -> StartRunRequest {
    StartRunRequest {
        measured_failure: None,
        capabilities: Some(vec![
            tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
        ]),
        run_context: None,
        workflow_id: "ship".into(),
        issue: issue(),
        client_request_id: None,
        protocol_version: protocol_version.map(str::to_string),
        inputs: None,
    }
}

fn start_ship(e: &Engine) -> Run {
    let resp = e
        .start_run(&auth(), &ship_request(Some("v2")), NOW)
        .expect("start");
    assert_eq!(resp.protocol_version, "v2");
    assert_eq!(resp.directive.stage_id, "build");
    Run {
        sealed: resp.run_token.clone(),
        seq: resp.directive.step_seq,
        stage: resp.directive.stage_id.clone(),
    }
}

/// What Desktop 0.1.71 sends for a delivery whose change is no longer verified.
fn unverified() -> StepReceipt {
    StepReceipt {
        status: ReceiptStatus::NeedsRevision,
        notes: Some("git_action.unverified_change".into()),
        action_outcome: None,
        action_key: None,
        ..ok(&[])
    }
}

/// A receipt that passes `stage_id`.
fn pass(stage_id: &str) -> StepReceipt {
    match DELIVERIES.iter().find(|(s, _)| *s == stage_id) {
        Some((_, key)) => act(key, ActionOutcome::Done),
        None => ok(&[]),
    }
}

/// Pass every stage until the run is at `at`; the stages it went through.
fn walk_to(e: &Engine, run: &mut Run, at: &str) -> Vec<String> {
    let mut seen = Vec::new();
    while run.stage != at {
        let here = run.stage.clone();
        seen.push(stage_of(&step(e, run, pass(&here))).to_string());
        assert!(seen.len() <= ORDER.len(), "never reached {at}: {seen:?}");
    }
    seen
}

fn claims_of(e: &Engine, run: &Run) -> RunClaims {
    e.open_bound_unchecked_expiry(&auth(), &run.sealed)
        .expect("open")
}

fn option_ids(w: &AwaitHumanDirective) -> Vec<&str> {
    w.options.iter().map(|o| o.id.as_str()).collect()
}

fn brief_of(d: &Decision) -> &str {
    match d {
        Decision::Execute(x) => &x.compiled_brief,
        other => panic!("expected execute, got {}", kind(other)),
    }
}

/// The case: each delivery stage's `needs_revision` goes to verify, then
/// through every following stage in order, back to the same delivery stage,
/// counted as one loop; the run then delivers as usual.
#[test]
fn an_unverified_delivery_goes_back_through_verify_and_every_stage_after_it() {
    for (at, _) in DELIVERIES {
        let e = ship_engine(&ship_pack(7, true, 2));
        let mut run = start_ship(&e);
        walk_to(&e, &mut run, at);
        assert_eq!(claims_of(&e, &run).loop_count, 0);

        let mut seen = vec![stage_of(&step(&e, &mut run, unverified())).to_string()];
        seen.extend(walk_to(&e, &mut run, at));
        let i = ORDER.iter().position(|s| *s == at).expect("stage");
        assert_eq!(seen, ORDER[1..=i], "{at}");
        assert_eq!(claims_of(&e, &run).loop_count, 1, "{at}");

        // Then it delivers: every later stage, and the run succeeds.
        walk_to(&e, &mut run, "merge");
        let s = summary_of(step(&e, &mut run, pass("merge")));
        assert_eq!(s.outcome, Some(RunOutcome::Succeeded), "{at}");
    }
}

/// An approval the person gave for the earlier content does not carry over:
/// the revise drops it from the run, and the next delivery's brief does not
/// carry it, so the client asks again.
#[test]
fn an_approval_for_the_earlier_content_does_not_carry_over() {
    let e = ship_engine(&ship_pack(7, true, 2));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "push");
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(wait.kind, HumanWaitKind::ActionApproval);
    let mut req = respond_req(&run, Some(&wait.wait_id), Some("approve"));
    req.answer = Some("ship it".into());
    let d = respond(&e, req, &mut run, NOW + 1);
    assert!(brief_of(&d).contains("push:approve"));
    assert!(claims_of(&e, &run)
        .user_decisions
        .iter()
        .any(|u| u.starts_with("push:approve")));

    // The change is no longer verified when the approved push runs.
    let d = step(&e, &mut run, unverified());
    assert_eq!(stage_of(&d), "verify");
    assert!(!brief_of(&d).contains("push:approve"));
    let c = claims_of(&e, &run);
    assert!(!c.is_awaiting_human());
    assert!(c.pending_wait.is_none());
    assert!(
        !c.user_decisions.iter().any(|u| u.contains(":approve")),
        "an approval is still held"
    );

    // The next push goes out without the approval, and asks for it again.
    walk_to(&e, &mut run, "accept");
    let d = step(&e, &mut run, pass("accept"));
    assert_eq!(stage_of(&d), "push");
    assert!(!brief_of(&d).contains("push:approve"));
    let again = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(again.kind, HumanWaitKind::ActionApproval);
    assert_eq!(again.reason_code.as_deref(), Some("action_needs_approval"));
    assert_ne!(again.wait_id, wait.wait_id);
}

/// Today's behaviour, kept: the same delivery is issued again, then the
/// person is asked with `retries_exhausted`.
fn reissued_then_retries_exhausted(pack_json: &str) {
    for (at, _) in DELIVERIES {
        let e = ship_engine(pack_json);
        let mut run = start_ship(&e);
        walk_to(&e, &mut run, at);
        assert_eq!(stage_of(&step(&e, &mut run, unverified())), at);
        let wait = await_of(step(&e, &mut run, unverified()));
        assert_eq!(
            wait.reason_code.as_deref(),
            Some("retries_exhausted"),
            "{at}"
        );
        assert_eq!(wait.stage_id, at);
        assert_eq!(option_ids(&wait), ["retry", "use_fallback", "abort"]);
        assert_eq!(claims_of(&e, &run).loop_count, 0);
    }
}

#[test]
fn without_on_revise_an_unverified_delivery_is_reissued_as_before() {
    let pack = ship_pack(7, false, 2);
    let compiled = CompiledPack::compile(&pack, &|_| None).expect("compile");
    assert!(compiled.workflows["ship"]
        .stages
        .iter()
        .all(|s| !s.revises_delivery));
    reissued_then_retries_exhausted(&pack);
}

/// A playbook that declares an older engine keeps today's behaviour, even
/// with `on_revise` on its deliver stages (as does every run pinned to it).
#[test]
fn an_older_engine_pack_with_on_revise_on_delivery_is_unchanged() {
    let pack = ship_pack(6, true, 2);
    let compiled = CompiledPack::compile(&pack, &|_| None).expect("compile");
    let wf = &compiled.workflows["ship"];
    for (at, _) in DELIVERIES {
        let s = wf.stages.iter().find(|s| s.stage_id == at).expect("stage");
        assert!(s.on_revise.is_some() && !s.revises_delivery, "{at}");
    }
    reissued_then_retries_exhausted(&pack);
}

/// Past `max_loops` the run waits for the person with `change_unverified`;
/// it does not end. The wait's choices: check again (one more round through
/// the flow's own `on_revise`), the stage's fallback, or cancel.
#[test]
fn past_max_loops_the_run_waits_with_change_unverified() {
    let e = ship_engine(&ship_pack(7, true, 1));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "pr");
    assert_eq!(stage_of(&step(&e, &mut run, unverified())), "verify");
    walk_to(&e, &mut run, "pr");

    let wait = await_of(step(&e, &mut run, unverified()));
    assert_eq!(wait.kind, HumanWaitKind::Escalation);
    assert_eq!(wait.reason_code.as_deref(), Some(CHANGE_UNVERIFIED));
    assert_eq!(wait.stage_id, "pr");
    assert!(
        wait.question.contains("'pr' is no longer verified")
            && wait.question.contains("nothing was delivered"),
        "{}",
        wait.question
    );
    assert_eq!(option_ids(&wait), [REVERIFY, "use_fallback", "abort"]);
    assert!(wait
        .options
        .iter()
        .all(|o| !o.label.is_empty() && !o.orchestrator && !o.approves));
    assert_eq!(wait.expires_at_ms, 0);
    let c = claims_of(&e, &run);
    assert!(c.is_awaiting_human() && !c.is_terminal());

    // A resume shows the same wait.
    let mut resume = respond_req(&run, None, None);
    resume.resume_state = Some(ResumeState::Interrupted);
    let shown = await_of(
        e.respond(claims_of(&e, &run), &resume, NOW + 2)
            .expect("resume")
            .response
            .decision,
    );
    assert_eq!(shown.wait_id, wait.wait_id);
    assert_eq!(shown.question, wait.question);
    assert_eq!(option_ids(&shown), option_ids(&wait));

    // Check again: one more round through verify and every stage after it.
    let mut checked = run_from(&run);
    let d = respond(
        &e,
        respond_req(&checked, Some(&wait.wait_id), Some(REVERIFY)),
        &mut checked,
        NOW + 3,
    );
    assert_eq!(stage_of(&d), "verify");
    assert_eq!(
        walk_to(&e, &mut checked, "pr"),
        ["sync", "review", "accept", "push", "pr"]
    );
    // Still unverified: the person is asked again, once a round.
    let again = await_of(step(&e, &mut checked, unverified()));
    assert_eq!(again.reason_code.as_deref(), Some(CHANGE_UNVERIFIED));

    // The fallback ends the run not delivered.
    let mut fallback = run_from(&run);
    let s = summary_of(respond(
        &e,
        respond_req(&fallback, Some(&wait.wait_id), Some("use_fallback")),
        &mut fallback,
        NOW + 3,
    ));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));

    // Cancel ends it escalated, as every other wait.
    let mut abort = run_from(&run);
    match respond(
        &e,
        respond_req(&abort, Some(&wait.wait_id), Some("abort")),
        &mut abort,
        NOW + 3,
    ) {
        Decision::Escalate(x) => assert_eq!(x.reason_code, "aborted_by_human"),
        other => panic!("expected escalate, got {}", kind(&other)),
    }
}

fn run_from(run: &Run) -> Run {
    Run {
        sealed: run.sealed.clone(),
        seq: run.seq,
        stage: run.stage.clone(),
    }
}

/// `max_loops` 0 allows no round: the first unverified delivery asks.
#[test]
fn max_loops_zero_asks_at_once() {
    let e = ship_engine(&ship_pack(7, true, 0));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "merge");
    let wait = await_of(step(&e, &mut run, unverified()));
    assert_eq!(wait.reason_code.as_deref(), Some(CHANGE_UNVERIFIED));
    assert_eq!(wait.stage_id, "merge");
}

/// v1, pinned: a v1 client cannot start a flow with deliver stages; a run
/// on v1 past the budget would end `escalated` with `change_unverified`, as
/// every escalation does on v1.
#[test]
fn v1_cannot_start_it_and_a_v1_run_past_the_budget_ends_escalated() {
    let e = ship_engine(&ship_pack(7, true, 0));
    assert!(e.start_run(&auth(), &ship_request(None), NOW).is_err());

    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "push");
    let mut c = claims_of(&e, &run);
    c.flags &= !FLAG_PROTOCOL_V2;
    run.sealed = e.tokens().seal(&c).expect("seal");
    match step(&e, &mut run, unverified()) {
        Decision::Escalate(x) => {
            assert_eq!(x.reason_code, CHANGE_UNVERIFIED);
            assert_eq!(x.stage_id, "push");
            assert!(x.message.contains("no longer verified"), "{}", x.message);
        }
        other => panic!("expected escalate, got {}", kind(&other)),
    }
    assert!(claims_of(&e, &run).is_terminal());
}

/// Every other delivery receipt keeps its behaviour on a stage that revises.
#[test]
fn other_delivery_receipts_are_unchanged_on_a_revising_stage() {
    let e = ship_engine(&ship_pack(7, true, 2));
    let at_push = || {
        let mut run = start_ship(&e);
        walk_to(&e, &mut run, "push");
        run
    };
    // failed: the same delivery again.
    let mut run = at_push();
    assert_eq!(stage_of(&step(&e, &mut run, failed())), "push");
    // premerge_failed: where the verify stage sends a failure (build).
    let mut run = at_push();
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "build");
    assert_eq!(claims_of(&e, &run).loop_count, 1);
    // needs_approval: the person approves.
    let mut run = at_push();
    let w = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(w.kind, HumanWaitKind::ActionApproval);
    assert_eq!(option_ids(&w), ["approve", "deny", "abort"]);
    // denied: on_denied (complete, not delivered).
    let mut run = at_push();
    let s = summary_of(step(&e, &mut run, act("push", ActionOutcome::Denied)));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));
    // blocked: the person is asked.
    let mut run = at_push();
    let mut blocked = ok(&[]);
    blocked.status = ReceiptStatus::Blocked;
    let w = await_of(step(&e, &mut run, blocked));
    assert_eq!(w.reason_code.as_deref(), Some("blocked"));
}

/// A revising deliver stage's `on_revise` must go back to an earlier stage
/// that is not a delivery. Packs on an older engine are not checked.
#[test]
fn a_revising_deliver_stage_must_go_back_to_an_earlier_check() {
    let with = |engine: u32, on_revise: Value| {
        let mut v: Value = serde_json::from_str(&ship_pack(engine, true, 2)).expect("json");
        v["workflows"][0]["stages"][6]["on_revise"] = on_revise;
        CompiledPack::compile(&v.to_string(), &|_| None)
    };
    for (to, why) in [
        (json!("complete"), "must be a goto to an earlier stage"),
        (json!("escalate"), "must be a goto to an earlier stage"),
        (json!("retry"), "must be a goto to an earlier stage"),
        (json!({"goto": "merge"}), "must go back to an earlier stage"),
        (json!({"goto": "pr"}), "cannot go to the stage itself"),
        (
            json!({"goto": "push"}),
            "cannot go to another deliver stage",
        ),
    ] {
        let e = with(7, to.clone()).expect_err("refused");
        let text = e.to_string();
        assert!(
            text.contains("stage 'pr'") && text.contains(why),
            "{to}: {text}"
        );
        // Below engine 7 the field is not followed, so not checked.
        with(6, to).expect("older engine");
    }
    for to in ["build", "verify", "accept"] {
        let p = with(7, json!({"goto": to})).expect("accepted");
        let pr = &p.workflows["ship"].stages[6];
        assert!(pr.revises_delivery, "{to}");
    }
}

/// `answered_by: auto` may not send an unverified change round again, nor
/// take the fallback; a person may choose either.
#[test]
fn auto_may_not_choose_reverify() {
    let e = ship_engine(&ship_pack(7, true, 0));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "push");
    let wait = await_of(step(&e, &mut run, unverified()));
    assert_eq!(wait.reason_code.as_deref(), Some(CHANGE_UNVERIFIED));

    let mut auto = respond_req(&run, Some(&wait.wait_id), Some(REVERIFY));
    auto.answered_by = Some(AnsweredBy::Auto);
    assert_eq!(
        e.respond(claims_of(&e, &run), &auto, NOW + 2).err(),
        Some(CoreError::BadRequest("approval_requires_user".into()))
    );
    let c = claims_of(&e, &run);
    assert!(c.is_awaiting_human());
    assert_eq!(
        c.pending_wait.as_ref().map(|w| w.wait_id.as_str()),
        Some(wait.wait_id.as_str())
    );

    // Nor may auto fall back: `use_fallback` declines the delivery (the
    // `on_denied` route). The person's ends it as not delivered.
    let mut auto = respond_req(&run, Some(&wait.wait_id), Some("use_fallback"));
    auto.answered_by = Some(AnsweredBy::Auto);
    assert_eq!(
        e.respond(claims_of(&e, &run), &auto, NOW + 2).err(),
        Some(CoreError::BadRequest("approval_requires_user".into()))
    );
    assert!(claims_of(&e, &run).is_awaiting_human());
    let mut fallback = run_from(&run);
    let req = respond_req(&fallback, Some(&wait.wait_id), Some("use_fallback"));
    let s = summary_of(respond(&e, req, &mut fallback, NOW + 3));
    assert_eq!(s.outcome, Some(RunOutcome::NotDelivered));

    // A person may check it again.
    let mut person = run_from(&run);
    let d = respond(
        &e,
        respond_req(&person, Some(&wait.wait_id), Some(REVERIFY)),
        &mut person,
        NOW + 3,
    );
    assert_eq!(stage_of(&d), "verify");
}

/// An approval given at one deliver stage is dropped by a revise at
/// another: push approved and done, then `pr` comes back unverified, and the
/// next push asks again.
#[test]
fn a_revise_at_one_delivery_drops_an_approval_given_at_another() {
    let e = ship_engine(&ship_pack(7, true, 2));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "push");
    let wait = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    let d = respond(
        &e,
        respond_req(&run, Some(&wait.wait_id), Some("approve")),
        &mut run,
        NOW + 1,
    );
    assert!(brief_of(&d).contains("push:approve"));
    assert_eq!(stage_of(&step(&e, &mut run, pass("push"))), "pr");
    assert_eq!(stage_of(&step(&e, &mut run, unverified())), "verify");
    assert!(!claims_of(&e, &run)
        .user_decisions
        .iter()
        .any(|u| u.starts_with("push:approve")));

    walk_to(&e, &mut run, "accept");
    let d = step(&e, &mut run, pass("accept"));
    assert_eq!(stage_of(&d), "push");
    assert!(!brief_of(&d).contains("push:approve"));
    let again = await_of(step(
        &e,
        &mut run,
        act("push", ActionOutcome::NeedsApproval),
    ));
    assert_eq!(again.kind, HumanWaitKind::ActionApproval);
}

/// The loop budget is the run's, shared with failed done checks: with
/// `max_loops` 1, a repair round after `premerge_failed` leaves none for an
/// unverified change.
#[test]
fn the_loop_budget_is_shared_with_failed_done_checks() {
    let e = ship_engine(&ship_pack(7, true, 1));
    let mut run = start_ship(&e);
    walk_to(&e, &mut run, "push");
    assert_eq!(stage_of(&step(&e, &mut run, premerge_failed())), "build");
    assert_eq!(claims_of(&e, &run).loop_count, 1);
    walk_to(&e, &mut run, "push");
    let wait = await_of(step(&e, &mut run, unverified()));
    assert_eq!(wait.reason_code.as_deref(), Some(CHANGE_UNVERIFIED));
    assert_eq!(wait.stage_id, "push");
}
