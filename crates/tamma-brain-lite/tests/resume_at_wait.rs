//! A resume of a run stopped at a wait (Tamma Desktop after a restart,
//! tamma-desktop #1094). Lite keeps no run state at rest: the same wait is
//! rebuilt from the sealed token and the pinned stage. Like a resume on Full,
//! it takes no step, is never cached and records no event, so the person's
//! answer with that token still continues the run.

mod common;

use common::*;
use serde_json::{json, Value};

fn resume(run: &Cursor) -> Value {
    json!({"run_token": run.run_token, "resume_state": "interrupted"})
}

/// The run's wait, as the step that opened it showed it.
fn wait_of(r: &Resp) -> Value {
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "await_human", "{}", r.body);
    r.body["decision"]["body"].clone()
}

/// A resume at the wait gives back the same wait under the same token.
fn assert_same_wait(r: &Resp, run: &Cursor, wait: &Value) {
    assert!(!r.replay, "a resume is never a replay: {}", r.body);
    assert_eq!(&wait_of(r), wait);
    assert_eq!(r.body["run_token"], run.run_token);
}

fn count(kinds: &[String], kind: &str) -> usize {
    kinds.iter().filter(|k| *k == kind).count()
}

#[test]
fn a_question_wait_is_shown_again_and_its_answer_still_continues_the_run() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-resume", "seat-question");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let stage = run.stage.clone();
    let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = wait_of(&r);
    assert_ne!(wait["kind"], "action_approval", "{wait}");
    let events_before = event_kinds(&s.events(&run.run_token, 0).body);

    // The Desktop restarts: a new connection, a fresh sign-in and proof.
    t.restart();
    s.refresh(k);
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
    // Again, also with a request id: the same wait each time.
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
    let mut with_id = resume(&run);
    with_id["client_request_id"] = "resume-1".into();
    assert_same_wait(&s.respond(with_id.clone()), &run, &wait);
    assert_same_wait(&s.respond(with_id), &run, &wait);
    // Nothing was recorded.
    assert_eq!(
        event_kinds(&s.events(&run.run_token, 0).body),
        events_before
    );

    // The person's answer at that step is taken, not "a different response".
    let answered = run.clone();
    let r = s.respond(json!({
        "run_token": run.run_token, "wait_id": wait["wait_id"], "choice": "retry", "answered_by": "user",
    }));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, stage);

    // A resume of the answered wait is stale: it never shows it again.
    let r = s.respond(resume(&answered));
    assert_eq!(r.status, 409, "{}", r.body);
    let kinds = event_kinds(&s.events(&run.run_token, 0).body);
    assert_eq!(count(&kinds, "run.awaiting_human"), 1, "{kinds:?}");
}

#[test]
fn an_action_approval_is_shown_again_and_the_run_finishes_once() {
    let t = InProcess::new(Fixture::new(), 3);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-resume", "seat-approval");
    assert_eq!(s.register().status, 201);
    let mut run = at_push(&s, k);
    let (kind, r) = run.step(&s, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = wait_of(&r);
    assert_eq!(wait["kind"], "action_approval", "{wait}");
    assert_eq!(wait["action_key"], "push", "{wait}");

    t.restart();
    s.refresh(k);
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
    t.restart();
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);

    let approve = json!({
        "run_token": run.run_token, "wait_id": wait["wait_id"], "choice": "approve", "answered_by": "user",
    });
    let first = s.respond(approve.clone());
    // The answer is still the one cached for this wait.
    let again = s.respond(approve);
    assert!(again.replay, "{}", again.body);
    assert_eq!(first.body, again.body);
    assert_eq!(run.apply(&first), "execute", "{}", first.body);
    assert_eq!(run.action.as_deref(), Some("push"));
    let (kind, r) = run.step(&s, action_receipt("push", "done"));
    assert_eq!(kind, "execute", "{}", r.body);
    let (kind, r) = run.step(&s, action_receipt("open_pull_request", "done"));
    assert_eq!(kind, "complete", "{}", r.body);

    let kinds = event_kinds(&s.events(&run.run_token, 0).body);
    assert_eq!(count(&kinds, "run.finished"), 1, "{kinds:?}");
    assert_eq!(count(&kinds, "run.awaiting_human"), 1, "{kinds:?}");
    assert_eq!(kinds.last().map(String::as_str), Some("run.finished"));
}

#[test]
fn another_seat_cannot_resume_the_wait() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-resume", "seat-owner");
    assert_eq!(s.register().status, 201);
    let other = Seat::new(&t, k, "tenant-resume", "seat-other");
    assert_eq!(other.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let (kind, r) = run.step(&s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = wait_of(&r);

    // Refused exactly as an answer from that seat is.
    let answer = other.respond(json!({
        "run_token": run.run_token, "wait_id": wait["wait_id"], "choice": "retry",
    }));
    let r = other.respond(resume(&run));
    assert_ne!(r.status, 200, "{}", r.body);
    assert_eq!((r.status, &r.body), (answer.status, &answer.body));
    // The owner still gets the wait.
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
}

#[test]
fn a_resume_of_a_run_not_at_a_wait_gives_back_its_step() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-resume", "seat-step");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let (seq, stage) = (run.step_seq, run.stage.clone());
    t.restart();
    s.refresh(k);
    let r = s.respond(json!({"run_token": run.run_token, "resume_state": "suspended"}));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, stage);
    assert!(run.step_seq > seq, "a Lite resume re-issues the step");
}

/// A run of `seat` stopped at a question wait.
fn at_question(s: &Seat<'_>) -> (Cursor, Value) {
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    let (kind, r) = run.step(s, json!({"status": "blocked", "documents": []}));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = wait_of(&r);
    (run, wait)
}

#[test]
fn a_resume_with_an_answer_is_refused_and_records_nothing() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-resume", "seat-mixed");
    assert_eq!(s.register().status, 201);
    let (run, wait) = at_question(&s);
    let before = event_kinds(&s.events(&run.run_token, 0).body);
    for extra in [
        json!({"wait_id": wait["wait_id"]}),
        json!({"choice": "retry"}),
        json!({"wait_id": wait["wait_id"], "choice": "retry"}),
    ] {
        let mut body = resume(&run);
        for (k, v) in extra.as_object().expect("object") {
            body[k] = v.clone();
        }
        let r = s.respond(body);
        assert_eq!(r.status, 400, "{}", r.body);
    }
    assert_eq!(event_kinds(&s.events(&run.run_token, 0).body), before);
    // The wait is still open, and shown again.
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
}

#[test]
fn another_tenant_cannot_resume_the_wait() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-resume-a", "seat-shared-name");
    assert_eq!(s.register().status, 201);
    let other = Seat::new(&t, k, "tenant-resume-b", "seat-shared-name");
    assert_eq!(other.register().status, 201);
    let (run, wait) = at_question(&s);
    let r = other.respond(resume(&run));
    assert_ne!(r.status, 200, "{}", r.body);
    assert!(r.body.get("decision").is_none(), "{}", r.body);
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
}

#[test]
fn a_resume_of_a_wait_opened_more_than_48h_ago_is_expired() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-resume", "seat-old-wait");
    assert_eq!(s.register().status, 201);
    let (run, wait) = at_question(&s);
    // Within the window the wait is shown again; a re-shown wait renews
    // nothing, so the window still counts from when it opened.
    t.advance(47 * 3_600_000);
    s.refresh(k);
    assert_same_wait(&s.respond(resume(&run)), &run, &wait);
    t.advance(2 * 3_600_000);
    s.refresh(k);
    let r = s.respond(resume(&run));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.body["code"], "run_token_expired", "{}", r.body);
}

#[test]
fn a_resume_after_cancel_is_stale() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-resume", "seat-cancelled");
    assert_eq!(s.register().status, 201);
    let (run, _) = at_question(&s);
    let c = s.post("/v1/workflows/cancel", json!({"run_token": run.run_token}));
    assert_eq!(c.status, 200, "{}", c.body);
    assert_eq!(c.body["decision"]["body"]["code"], "cancelled");
    let r = s.respond(resume(&run));
    assert_eq!(r.status, 409, "{}", r.body);
    assert!(r.body.get("decision").is_none(), "{}", r.body);
}
