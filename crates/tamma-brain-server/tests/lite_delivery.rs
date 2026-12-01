//! Tamma AI Lite (pack backend): per-action delivery outcomes, human waits
//! answered through `/v1/workflows/respond`, and the run event feed.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};

/// Drive a v2 issue-to-pr run to its first delivery stage (`push`).
async fn at_push(c: &Client<'_>) -> Cursor {
    let s = c.start_v2("issue-to-pr").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    assert_eq!(s.body["protocol_version"], "v2");
    assert_eq!(s.body["pack_version"], "reference@1.1.0");
    let mut run = Cursor::from_start(&s);
    for kinds in [["plan"], ["plan"], ["patch"], ["test_report"]] {
        assert_eq!(run.step(c, receipt(&kinds)).await.0, "execute");
    }
    let (k, r) = run.step(c, receipt(&["review"])).await;
    assert_eq!(k, "execute");
    assert_eq!(run.stage, "push");
    assert_eq!(
        r.body["decision"]["body"]["exact_calls"],
        json!([{"type": "git_action", "action_key": "push"}])
    );
    run
}

fn kinds(events: &Value) -> Vec<String> {
    events["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind").to_string())
        .collect()
}

#[tokio::test]
async fn needs_approval_waits_then_respond_resumes_and_events_record_it() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let mut run = at_push(&c).await;

    let (k, r) = run.step(&c, action_receipt("push", "needs_approval")).await;
    assert_eq!(k, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_eq!(wait["kind"], "action_approval");
    assert_eq!(wait["action_key"], "push");
    assert_eq!(wait["reason_code"], "action_needs_approval");
    assert_eq!(
        wait["options"]
            .as_array()
            .expect("options")
            .iter()
            .map(|o| o["id"].as_str().expect("id"))
            .collect::<Vec<_>>(),
        ["approve", "deny", "abort"]
    );

    // next-step is refused while the run waits.
    let blocked = c
        .next(
            &run.run_token,
            run.step_seq,
            &run.stage,
            action_receipt("push", "done"),
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT, "{}", blocked.body);

    // Approve → the push stage is issued again.
    let r = c
        .respond(json!({
            "run_token": run.run_token,
            "wait_id": wait["wait_id"],
            "choice": "approve",
            "answered_by": "user",
        }))
        .await;
    assert_eq!(run.apply(&r), "execute");
    assert_eq!(run.stage, "push");

    run.step(&c, action_receipt("push", "done")).await;
    let (k, r) = run
        .step(&c, action_receipt("open_pull_request", "done"))
        .await;
    assert_eq!(k, "complete");
    assert_eq!(r.body["decision"]["body"]["outcome"], "succeeded");

    // The event feed tells the story, in order, for the owning seat.
    let ev = c.events(&run.run_token, 0).await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    assert_eq!(ev.body["protocol_version"], "v2");
    let k = kinds(&ev.body);
    assert_eq!(k.first().map(String::as_str), Some("run.started"));
    assert_eq!(k.last().map(String::as_str), Some("run.finished"));
    for needed in [
        "stage.changed",
        "action.outcome",
        "run.awaiting_human",
        "run.resumed",
    ] {
        assert!(k.iter().any(|x| x == needed), "missing {needed}: {k:?}");
    }
    let events = ev.body["events"].as_array().expect("events");
    let resumed = events
        .iter()
        .find(|e| e["kind"] == "run.resumed")
        .expect("resumed");
    assert_eq!(resumed["choice"], "approve");
    assert_eq!(resumed["answered_by"], "user");
    assert_eq!(events.last().expect("last")["outcome"], "succeeded");
    // after_seq pages forward.
    let last_seq = events.last().expect("last")["seq"].as_u64().expect("seq");
    let tail = c.events(&run.run_token, last_seq).await;
    assert_eq!(tail.body["events"], json!([]));

    // Another seat cannot read this run's events.
    let other = h.client("tenant-a", "seat-2").await;
    assert_ne!(other.events(&run.run_token, 0).await.status, StatusCode::OK);
}

#[tokio::test]
async fn denied_actions_fall_back_and_end_not_delivered() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;

    // PR denied → local merge, which counts as delivery.
    let mut run = at_push(&c).await;
    run.step(&c, action_receipt("push", "done")).await;
    run.step(&c, action_receipt("open_pull_request", "denied"))
        .await;
    assert_eq!(run.stage, "merge_local");
    let (k, r) = run.step(&c, action_receipt("merge", "done")).await;
    assert_eq!(k, "complete");
    assert_eq!(r.body["decision"]["body"]["outcome"], "succeeded");

    // Everything denied → a clear not_delivered finish.
    let mut run = at_push(&c).await;
    run.step(&c, action_receipt("push", "denied")).await;
    assert_eq!(run.stage, "merge_local");
    let (k, r) = run.step(&c, action_receipt("merge", "denied")).await;
    assert_eq!(k, "complete");
    assert_eq!(r.body["decision"]["body"]["outcome"], "not_delivered");
    let ev = c.events(&run.run_token, 0).await;
    let events = ev.body["events"].as_array().expect("events");
    assert!(events
        .iter()
        .any(|e| e["kind"] == "action.outcome" && e["action_outcome"] == "denied"));
    assert_eq!(events.last().expect("last")["outcome"], "not_delivered");
}

#[tokio::test]
async fn v1_clients_resume_like_elsa_and_never_wait() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    assert_eq!(s.body["protocol_version"], "v1");
    let mut run = Cursor::from_start(&s);
    // No wait to answer on v1.
    let r = c
        .respond(json!({"run_token": run.run_token, "wait_id": "wait_x", "choice": "retry"}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    // resume_state is accepted (as on Elsa cells) and re-issues the step.
    let r = c
        .respond(json!({"run_token": run.run_token, "resume_state": "interrupted"}))
        .await;
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1");
    // After the resume window it halts with run_expired, not 409.
    h.advance(31 * 60_000);
    let r = c
        .respond(json!({"run_token": run.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "halt");
    assert_eq!(r.body["decision"]["body"]["code"], "run_expired");
}

#[tokio::test]
async fn idle_maintenance_purges_run_events_within_48_hours() {
    use tamma_brain_core::store::RUN_DATA_RETENTION_MS;
    let h = Harness::new();
    let c = h.client("tenant-p", "seat-1").await;
    let s = c.start_v2("issue-to-pr").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    // What the maintenance task calls each tick (every 30 s), with no run
    // started since: the run is gone 47 hours after its last event.
    let t0 = h.now();
    assert_eq!(h.state.backend.purge_expired(t0), 0);
    assert_eq!(
        h.state
            .backend
            .purge_expired(t0 + RUN_DATA_RETENTION_MS - 60_000),
        0
    );
    assert_eq!(
        h.state
            .backend
            .purge_expired(t0 + RUN_DATA_RETENTION_MS + 30_000),
        1
    );
}
