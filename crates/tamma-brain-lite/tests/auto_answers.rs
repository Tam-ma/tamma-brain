//! Who may answer a Lite wait. Lite's waits never flag `orchestrator`, and an
//! `answered_by: auto` answer (the Desktop or the Orchestrator answering on its
//! own) may not abort a run, nor approve or decline an action approval: those
//! are the person's (`answered_by: user`). It may answer any other wait.

mod common;

use common::*;
use serde_json::{json, Value};

fn wait_at_push(s: &Seat<'_>, k: &ClientKeys) -> (Cursor, Body) {
    let mut run = at_push(s, k);
    let (kind, r) = run.step(s, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_eq!(wait["kind"], "action_approval", "{wait}");
    for o in wait["options"].as_array().expect("options") {
        assert!(o.get("orchestrator").is_none(), "Lite flags no option: {o}");
        // The yes says so; every other option has no `approves` at all.
        let yes = (o["id"] == "approve").then_some(true);
        assert_eq!(o.get("approves").and_then(Body::as_bool), yes, "{o}");
    }
    (run, wait)
}

fn answer(run: &Cursor, wait: &Body, choice: &str, by: &str) -> Value {
    json!({"run_token": run.run_token, "wait_id": wait["wait_id"], "choice": choice, "answered_by": by})
}

#[test]
fn auto_may_not_approve_an_action_and_the_run_stays_at_the_wait() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-approve");
    assert_eq!(s.register().status, 201);
    let (mut run, wait) = wait_at_push(&s, k);

    let r = s.respond(answer(&run, &wait, "approve", "auto"));
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body,
        json!({"code": "bad_request", "message": "bad request: approval_requires_user"})
    );

    // Nothing moved: the same token still answers the same wait, and the
    // person's approval carries out the action.
    t.restart();
    let r = s.respond(answer(&run, &wait, "approve", "user"));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.action.as_deref(), Some("push"));
}

fn assert_refused(r: &Resp) {
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body,
        json!({"code": "bad_request", "message": "bad request: approval_requires_user"})
    );
}

#[test]
fn auto_may_not_decline_or_abort_an_action_approval() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-deny");
    assert_eq!(s.register().status, 201);
    let (mut run, wait) = wait_at_push(&s, k);
    assert_refused(&s.respond(answer(&run, &wait, "deny", "auto")));
    assert_refused(&s.respond(answer(&run, &wait, "abort", "auto")));
    // The person may decline it: the fallback, not the push again.
    let r = s.respond(answer(&run, &wait, "deny", "user"));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, "fold");
    assert_eq!(run.action.as_deref(), Some("merge"));
}

#[test]
fn auto_may_not_abort_a_wait_that_is_not_an_approval() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-abort");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_refused(&s.respond(answer(&run, &wait, "abort", "auto")));
    let r = s.respond(answer(&run, &wait, "abort", "user"));
    assert_eq!(run.apply(&r), "escalate", "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["reason_code"],
        "aborted_by_human"
    );
}

/// Only an explicit `auto` is refused: an approval without `answered_by`
/// still runs the action, as the cells allow.
#[test]
fn an_approval_without_answered_by_still_runs_the_action() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-unnamed");
    assert_eq!(s.register().status, 201);
    let (mut run, wait) = wait_at_push(&s, k);
    let r = s.respond(
        json!({"run_token": run.run_token, "wait_id": wait["wait_id"], "choice": "approve"}),
    );
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.action.as_deref(), Some("push"));
}

#[test]
fn a_person_may_approve_an_action() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-user");
    assert_eq!(s.register().status, 201);
    let (mut run, wait) = wait_at_push(&s, k);
    let r = s.respond(answer(&run, &wait, "approve", "user"));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.action.as_deref(), Some("push"));
}

#[test]
fn auto_may_answer_a_wait_that_is_not_an_approval() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-retry");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let stage = run.stage.clone();
    let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_ne!(wait["kind"], "action_approval", "{wait}");
    let r = s.respond(answer(&run, &wait, "retry", "auto"));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, stage);
}

/// An automatic `retry` keeps the stage's retry count (#125): once the
/// stage's retries are spent, it gets the person's `retries_exhausted` wait,
/// and the run waits there.
#[test]
fn auto_retries_at_a_blocked_stage_spend_its_retry_budget() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-budget");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let stage = run.stage.clone();
    // sample-main's first stage allows two retries.
    for _ in 0..2 {
        let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
        assert_eq!(kind, "await_human", "{}", r.body);
        let wait = r.body["decision"]["body"].clone();
        let r = s.respond(answer(&run, &wait, "retry", "auto"));
        assert_eq!(run.apply(&r), "execute", "{}", r.body);
        assert_eq!(run.stage, stage);
    }
    let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    let r = s.respond(answer(&run, &wait, "retry", "auto"));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "await_human", "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["reason_code"], "retries_exhausted",
        "{}",
        r.body
    );
    assert_ne!(r.body["decision"]["body"]["wait_id"], wait["wait_id"]);
}

#[test]
fn auto_without_a_choice_is_answered_as_before() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-shown");
    assert_eq!(s.register().status, 201);
    let (run, wait) = wait_at_push(&s, k);
    // As the Desktop driver's `answer_not_shown` sends it: a reason, no
    // choice. No Lite wait has anything to fill, so this is refused as before.
    let r = s.respond(json!({
        "run_token": run.run_token, "wait_id": wait["wait_id"],
        "reason_code": "missing_stage_output", "answered_by": "auto",
    }));
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(
        r.body,
        json!({"code": "bad_request", "message": "bad request: unexpected_reason_code"})
    );
}

/// `sample-main` allowing one loop, as a made-up pack.
fn one_loop() -> InProcess {
    let f = Fixture::new();
    let mut v: Value = serde_json::from_str(tamma_brain_core::sample::V1_1_0).expect("json");
    v["pack_id"] = json!("made-up-loops");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if w["workflow_id"] == "sample-main" {
            w["limits"]["max_loops"] = json!(1);
        }
    }
    f.publish(2, &[("made-up-loops@1.1.0", v.to_string())]);
    InProcess::new(f, 1)
}

/// Steps on to the review and gets its escalation for a missing verdict.
fn review_wait(s: &Seat<'_>, run: &mut Cursor) -> Body {
    let all = receipt(&["plan", "patch", "test_report", "review"]);
    while run.stage != "look" {
        assert_eq!(run.step(s, all.clone()).0, "execute");
    }
    let mut missing = all;
    missing
        .as_object_mut()
        .expect("receipt")
        .remove("review_approved");
    let (kind, r) = run.step(s, missing);
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_eq!(wait["reason_code"], "review_approval_unknown", "{wait}");
    wait
}

fn event_count(s: &Seat<'_>, run: &Cursor) -> usize {
    let r = s.events(&run.run_token, 0);
    assert_eq!(r.status, 200, "{}", r.body);
    event_kinds(&r.body).len()
}

/// #125: once the run has used its `max_loops`, an automatic answer that
/// sends it back is refused and records nothing. The person's same answer,
/// on the same token, is taken, with one `run.resumed`.
#[test]
fn auto_may_not_send_a_run_back_past_max_loops() {
    let t = one_loop();
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-auto", "seat-loops");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let wait = review_wait(&s, &mut run);
    // A loop left: taken.
    let r = s.respond(answer(&run, &wait, "request_changes", "auto"));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, "build");

    let wait = review_wait(&s, &mut run);
    let before = event_count(&s, &run);
    assert_refused(&s.respond(answer(&run, &wait, "request_changes", "auto")));
    assert_eq!(
        event_count(&s, &run),
        before,
        "a refused answer records nothing"
    );

    let r = s.respond(answer(&run, &wait, "request_changes", "user"));
    let token_before = run.run_token.clone();
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_ne!(run.run_token, token_before);
    assert_eq!(run.stage, "build");
    let events = s.events(&run.run_token, before as u64);
    assert_eq!(events.status, 200, "{}", events.body);
    let resumed = event_kinds(&events.body)
        .into_iter()
        .filter(|k| k == "run.resumed")
        .count();
    assert_eq!(resumed, 1, "{}", events.body);
}
