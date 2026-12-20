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
    assert_eq!(s.body["pack_version"], "reference@1.1.1");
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
    // Past the legacy 30-min window, resuming still continues the work.
    h.advance(31 * 60_000);
    let r = c
        .respond(json!({"run_token": run.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1");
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

#[tokio::test]
async fn pack_backend_supports_explicit_cancel_and_blocks_stale_resume() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start_v2("issue-to-pr").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let run = Cursor::from_start(&s);

    // Cancel an active in-flight run outside any human wait.
    let cancelled = c
        .post("/v1/workflows/cancel", json!({"run_token": run.run_token}))
        .await;
    assert_eq!(cancelled.status, StatusCode::OK, "{}", cancelled.body);
    assert_eq!(cancelled.body["decision"]["kind"], "halt");
    assert_eq!(cancelled.body["decision"]["body"]["code"], "cancelled");

    // Pre-cancel token can no longer advance or resume.
    let stale_next = c
        .next(&run.run_token, run.step_seq, &run.stage, receipt(&["plan"]))
        .await;
    assert_eq!(
        stale_next.status,
        StatusCode::CONFLICT,
        "{}",
        stale_next.body
    );

    // Calling cancel with the terminal token returns 409 instance_finished.
    let again = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": cancelled.body["run_token"]}),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    assert_eq!(again.body["code"], "instance_finished");

    // Event feed records run.finished for the cancelled run.
    let ev = c.events(&cancelled.body["run_token"], 0).await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    assert_eq!(
        kinds(&ev.body).last().map(String::as_str),
        Some("run.finished")
    );
    let event_count_after_cancel = ev.body["events"].as_array().expect("events").len();

    // Even after advancing past 48h HWM retention and purging expired HWM
    // entries, the pre-cancel token can NEVER revive the cancelled run.
    let purge_at = h.now() + tamma_brain_core::store::DEFAULT_HIGH_WATER_TTL_MS + 1;
    h.state.idem.purge_expired(purge_at);
    h.advance(tamma_brain_core::store::DEFAULT_HIGH_WATER_TTL_MS + 1);
    let c = c.refreshed();
    let zombie = c
        .respond(json!({
            "run_token": run.run_token,
            "resume_state": "suspended",
        }))
        .await;
    assert_eq!(zombie.status, StatusCode::UNAUTHORIZED, "{}", zombie.body);
    assert_eq!(zombie.body["code"], "run_token_expired", "{}", zombie.body);

    // Racing `/cancel` against `/next-step` on the same `(run_id, step_seq)`:
    // at most one operation wins and NO events are written for the loser.
    let s2 = c.start_v2("issue-to-pr").await;
    assert_eq!(s2.status, StatusCode::OK, "{}", s2.body);
    let run2 = Cursor::from_start(&s2);
    let (res_cancel, res_next) = tokio::join!(
        c.post("/v1/workflows/cancel", json!({"run_token": run2.run_token})),
        c.next(
            &run2.run_token,
            run2.step_seq,
            &run2.stage,
            receipt(&["plan"])
        ),
    );
    let statuses = [res_cancel.status, res_next.status];
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::OK).count(),
        1,
        "exactly one of cancel/next-step may win: cancel={} next={}",
        res_cancel.body,
        res_next.body
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::CONFLICT)
            .count(),
        1,
        "the losing op must get 409 Conflict: cancel={} next={}",
        res_cancel.body,
        res_next.body
    );
    let winner_tok = if res_cancel.status == StatusCode::OK {
        &res_cancel.body["run_token"]
    } else {
        &res_next.body["run_token"]
    };
    let ev2 = c.events(winner_tok, 0).await;
    assert_eq!(ev2.status, StatusCode::OK, "{}", ev2.body);
    let k2 = kinds(&ev2.body);
    // `on_start` records `run.started` + initial `stage.changed`. Only the
    // single winning operation appends its event (`run.finished` or a second
    // `stage.changed`); the losing op writes zero events.
    if res_cancel.status == StatusCode::OK {
        assert_eq!(k2, vec!["run.started", "stage.changed", "run.finished"]);
    } else {
        assert_eq!(k2, vec!["run.started", "stage.changed", "stage.changed"]);
    }
    let _ = event_count_after_cancel;
}

/// A Desktop whose done checks fail on the change before the push reports
/// `git_action.premerge_failed`. The run goes back to `repair` (not a retry of the push, not
/// a wait for the person), then verify → review → push again.
#[tokio::test]
async fn failed_done_checks_at_delivery_go_back_to_repair() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let mut run = at_push(&c).await;
    let failed = json!({
        "status": "failed",
        "documents": [],
        "notes": "git_action.premerge_failed",
    });
    let (k, r) = run.step(&c, failed).await;
    assert_eq!(k, "execute", "{}", r.body);
    assert_eq!(run.stage, "repair", "{}", r.body);
    for kinds in [["patch"], ["test_report"], ["review"]] {
        assert_eq!(run.step(&c, receipt(&kinds)).await.0, "execute");
    }
    assert_eq!(run.stage, "push");
}

#[tokio::test]
async fn respond_replay_after_token_expiry_returns_cached_response() {
    use tamma_brain_core::store::DEFAULT_HIGH_WATER_TTL_MS;
    use tamma_brain_protocol::SeatTier;

    let h = Harness::new();
    let mut c = h.client("tenant-a", "seat-1").await;
    let mut run = at_push(&c).await;

    let (k, r) = run.step(&c, action_receipt("push", "needs_approval")).await;
    assert_eq!(k, "await_human", "{}", r.body);
    let wait_id = r.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("wait_id")
        .to_string();

    // Advance to 10 seconds before the run token's idle expiry window.
    let window = h.state.backend.run_ttl_ms().min(DEFAULT_HIGH_WATER_TTL_MS);
    h.advance(window - 10_000);
    c.bearer = h.bearer_for("tenant-a", "seat-1", SeatTier::Pro, true);

    let body = json!({
        "run_token": run.run_token,
        "wait_id": wait_id,
        "choice": "approve",
        "answered_by": "user",
        "client_request_id": "cid-before-expiry",
    });
    let first = c.respond(body.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["kind"], "execute");

    // Advance past the token's idle expiry (still within the 15-minute response cache).
    h.advance(30_000);
    let replay = c.respond(body).await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.body);
    assert_eq!(replay.body, first.body);

    // Anything that is not an identical cache hit is refused as expired.
    let miss = c
        .respond(json!({
            "run_token": run.run_token,
            "wait_id": wait_id,
            "choice": "deny",
            "answered_by": "user",
            "client_request_id": "cid-before-expiry",
        }))
        .await;
    assert_eq!(miss.status, StatusCode::UNAUTHORIZED, "{}", miss.body);
    assert_eq!(miss.body["code"], "run_token_expired", "{}", miss.body);
}
