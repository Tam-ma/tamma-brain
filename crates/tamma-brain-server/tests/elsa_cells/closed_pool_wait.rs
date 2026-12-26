//! Waiting when a cell pool is intentionally closed (all cells `offline`, or
//! `draining`/`offline` for new `start` calls) during a cell move.
//!
//! Uses Tokio's paused test clock (`tokio::time::pause` / `advance`) so 45 s
//! waits complete immediately without real wall-clock sleeping.

use std::future::Future;

use tamma_brain_core::limits::AnomalyConfig;
use tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER;
use tamma_brain_server::state::ClosedPoolWaitConfig;

use super::*;

const START: &str = "/v1/workflows/start";
const CONTINUE: &str = "/v1/workflows/continue";
const CANCEL: &str = "/v1/workflows/cancel";
const ACTIVE: &str = "/v1/workflows/active";
const OPEN: &str = "/v1/workflows/open";
const CANCEL_OPEN: &str = "/v1/workflows/open/cancel";

async fn topology_wait(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    wait_secs: u64,
    max_waiters: usize,
) -> Topology {
    topology_opts(
        desktop_ids,
        saas_ids,
        None,
        true,
        Options {
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(wait_secs),
                max_waiters,
            },
            ..Options::default()
        },
    )
    .await
}

fn assert_cell_unavailable(r: &Resp, what: &str) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: {}",
        r.body
    );
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{what}: {}", r.body);
    assert_eq!(
        r.headers.get("retry-after").and_then(|v| v.to_str().ok()),
        Some("5"),
        "{what}: missing Retry-After: 5"
    );
}

fn close_desktop_offline(t: &Topology) {
    for cell in &t.desktop {
        t.h.state
            .cells
            .set_offline(&cell.registration().cell_id)
            .expect("offline");
    }
}

fn reopen_desktop(t: &Topology) {
    for cell in &t.desktop {
        t.h.state
            .cells
            .register_cell(&cell.registration())
            .expect("reopen");
    }
}

async fn wait_for_waiters(h: &Harness, want: usize) {
    for _ in 0..1_000 {
        if h.state.closed_pool_wait.active_waiters() >= want {
            return;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        h.state.closed_pool_wait.active_waiters(),
        want,
        "expected {want} active closed-pool waiter(s)"
    );
}

/// Runs `req` while the Desktop pool is closed, advances the paused test clock
/// by `wait_s` seconds (confirming the request stays held), resumes time before
/// calling `reopen`, and returns the request's response.
async fn hold_then_reopen<F>(t: &Topology, wait_s: u64, req: F) -> Resp
where
    F: Future<Output = Resp>,
{
    tokio::time::pause();
    let (resp, ()) = tokio::join!(req, async {
        wait_for_waiters(&t.h, 1).await;
        tokio::time::advance(Duration::from_secs(wait_s)).await;
        t.h.advance(wait_s * 1_000);
        assert_eq!(
            t.h.state.closed_pool_wait.active_waiters(),
            1,
            "still waiting after {wait_s} s"
        );
        // Resume before reopening so loopback HTTP to MockCell runs on real time.
        tokio::time::resume();
        reopen_desktop(t);
    });
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);
    resp
}

fn clarify_receipt() -> Value {
    let mut r = receipt(&["plan"]);
    r["requirements"] = json!({
        "verdict": "clarify",
        "new_questions": true,
        "questions": [{"id": "q1", "text": "Which platforms?", "options": ["macOS"]}]
    });
    r
}

fn start_body(workflow: &str, cid: Option<&str>) -> Value {
    let mut body = json!({
        "workflow_id": workflow,
        "issue": issue(),
        "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"},
    });
    if let Some(cid) = cid {
        body["client_request_id"] = json!(cid);
    }
    body
}

/// All supported routes (`start`, `next-step`, `respond`, `continue`, `cancel`,
/// `/active`, `/open`, and `/open/cancel`) wait when the pool is closed and
/// succeed once a cell is back — even past the old 10 s route timeout — while
/// the other pool is unaffected.
#[tokio::test]
async fn reopened_while_waiting_succeeds_for_all_routes() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 32).await;
    let d =
        t.h.client_on("tenant-all", "seat-all", CellPool::Desktop)
            .await;
    let s =
        t.h.client_on("tenant-all", "seat-all", CellPool::Saas)
            .await;

    // 1. `start` waits when all cells in the pool are draining (and SaaS is unaffected).
    t.h.state.cells.drain_cell("d-1").expect("drain");
    assert_eq!(
        s.start_v2("single-issue-cycle").await.status,
        StatusCode::OK,
        "SaaS must not wait while Desktop is draining"
    );
    let started = hold_then_reopen(
        &t,
        30,
        d.post(
            START,
            start_body("desktop-requirements", Some("cid-start-1")),
        ),
    )
    .await;
    assert_eq!(started.status, StatusCode::OK, "start: {}", started.body);
    let run_id = started.body["run_id"].as_str().expect("run_id").to_string();
    let mut cur = Cursor::from_start(&started);

    // 2. `next-step` waits when all cells are offline (and SaaS is unaffected).
    close_desktop_offline(&t);
    assert_eq!(
        s.post(ACTIVE, json!({})).await.status,
        StatusCode::OK,
        "SaaS must not wait while Desktop is offline"
    );
    let stepped = hold_then_reopen(
        &t,
        30,
        d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()),
    )
    .await;
    assert_eq!(
        stepped.status,
        StatusCode::OK,
        "next-step: {}",
        stepped.body
    );
    assert_eq!(cur.apply(&stepped), "await_human");

    // 3. `/active` waits when all cells are offline.
    close_desktop_offline(&t);
    let active = hold_then_reopen(&t, 30, d.post(ACTIVE, json!({}))).await;
    assert_eq!(active.status, StatusCode::OK, "active: {}", active.body);

    // 4. `/open` waits when all cells are offline.
    close_desktop_offline(&t);
    let open = hold_then_reopen(&t, 30, d.post(OPEN, json!({}))).await;
    assert_eq!(open.status, StatusCode::OK, "open: {}", open.body);

    // 5. `continue` waits when all cells are offline.
    close_desktop_offline(&t);
    let continued = hold_then_reopen(&t, 30, d.post(CONTINUE, json!({"run_id": run_id}))).await;
    assert_eq!(
        continued.status,
        StatusCode::OK,
        "continue: {}",
        continued.body
    );
    assert_eq!(continued.body["outcome"], "continued", "{}", continued.body);
    let next = &continued.body["next"];
    let cont_cur = Cursor {
        run_token: next["run_token"].clone(),
        step_seq: cur.step_seq,
        stage: cur.stage.clone(),
    };
    let cont_wait = next["decision"]["body"].clone();

    // 6. `respond` waits when all cells are offline.
    close_desktop_offline(&t);
    let responded = hold_then_reopen(
        &t,
        30,
        answer_wait(
            &d,
            &cont_cur,
            &cont_wait,
            "answer",
            Some("user"),
            "req-resp-1",
        ),
    )
    .await;
    assert_eq!(
        responded.status,
        StatusCode::OK,
        "respond: {}",
        responded.body
    );
    let mut after_resp = cont_cur;
    assert_eq!(after_resp.apply(&responded), "execute");

    // 7. `cancel` waits when all cells are offline.
    close_desktop_offline(&t);
    let cancelled = hold_then_reopen(
        &t,
        30,
        d.post(CANCEL, json!({"run_token": after_resp.run_token})),
    )
    .await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "cancel: {}",
        cancelled.body
    );

    // 8. `/open/cancel` waits when all cells are offline.
    let started2 = d.start_v2("single-issue-cycle").await;
    assert_eq!(started2.status, StatusCode::OK, "{}", started2.body);
    let run_id2 = started2.body["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    close_desktop_offline(&t);
    let cancelled_open =
        hold_then_reopen(&t, 30, d.post(CANCEL_OPEN, json!({"run_id": run_id2}))).await;
    assert_eq!(
        cancelled_open.status,
        StatusCode::OK,
        "open/cancel: {}",
        cancelled_open.body
    );
}

/// When the wait budget expires, the gateway answers with today's 503
/// (`CELL.UNAVAILABLE`, `Retry-After: 5`) without spending run-start quota,
/// continue quota, or leaving an idempotency entry behind.
#[tokio::test]
async fn time_runs_out_returns_503_without_consuming_quotas_or_idempotency() {
    let t = topology_opts(
        &["d-1"],
        &["s-1"],
        None,
        true,
        Options {
            anomaly: AnomalyConfig {
                // Only one run start allowed before anomaly block!
                max_run_starts: 1,
                ..AnomalyConfig::default()
            },
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(45),
                max_waiters: 16,
            },
            ..Options::default()
        },
    )
    .await;
    let d =
        t.h.client_on("tenant-to", "seat-to", CellPool::Desktop)
            .await;

    // Close pool and let a `start` time out at 45 s on the paused clock.
    close_desktop_offline(&t);
    tokio::time::pause();
    let started_at = tokio::time::Instant::now();
    let timed_out = d
        .post(
            START,
            start_body("single-issue-cycle", Some("cid-timeout-1")),
        )
        .await;
    let elapsed = started_at.elapsed();
    tokio::time::resume();
    assert_cell_unavailable(&timed_out, "start timeout");
    assert!(
        elapsed >= Duration::from_secs(45),
        "waited only {elapsed:?} before 503"
    );
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 0);

    // Reopen: the exact same `start` with the same `client_request_id` succeeds,
    // proving neither the run-start anomaly budget (1) nor the idempotency slot
    // was consumed by the failed wait.
    reopen_desktop(&t);
    let ok = d
        .post(
            START,
            start_body("single-issue-cycle", Some("cid-timeout-1")),
        )
        .await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "retry after timeout: {}",
        ok.body
    );
    assert!(ok.headers.get(IDEMPOTENT_REPLAY_HEADER).is_none());
    let run_id = ok.body["run_id"].as_str().expect("run_id").to_string();

    // Drain 19 of the 20 `continue` burst tokens (1 left), close the pool, and
    // let `continue` time out: the last token must remain available afterwards.
    for _ in 0..19 {
        let r = d.post(CONTINUE, json!({"run_id": run_id})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
    close_desktop_offline(&t);
    tokio::time::pause();
    let cont_timeout = d.post(CONTINUE, json!({"run_id": run_id})).await;
    tokio::time::resume();
    assert_cell_unavailable(&cont_timeout, "continue timeout");

    reopen_desktop(&t);
    let cont_ok = d.post(CONTINUE, json!({"run_id": run_id})).await;
    assert_eq!(
        cont_ok.status,
        StatusCode::OK,
        "last continue token must not have been spent while waiting: {}",
        cont_ok.body
    );
    let cont_429 = d.post(CONTINUE, json!({"run_id": run_id})).await;
    assert_eq!(
        cont_429.status,
        StatusCode::TOO_MANY_REQUESTS,
        "20th continue used the last token: {}",
        cont_429.body
    );
}

/// An unhealthy or crashed cell is still `Active` in the directory, not a
/// closed pool: the gateway answers 503 immediately without waiting.
#[tokio::test]
async fn unhealthy_cell_returns_503_immediately_without_waiting() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-unh", "seat-unh", CellPool::Desktop)
            .await;

    t.desktop[0].fail_next_with(503);
    let started = std::time::Instant::now();
    let r = d.start_v2("single-issue-cycle").await;
    assert_cell_unavailable(&r, "unhealthy active cell");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unhealthy cell should not wait, took {:?}",
        started.elapsed()
    );
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 1);
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);
}

/// A pool with at least one usable cell never waits.
#[tokio::test]
async fn one_usable_cell_never_waits() {
    let t = topology_wait(&["d-1", "d-2"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-one", "seat-one", CellPool::Desktop)
            .await;

    let started = d.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);

    // Find which cell holds the run and take ONLY that cell offline; the other
    // stays `Active`.
    let (pinned_id, other_id) = if !t.desktop[0].hits_on(PATH_START).is_empty() {
        ("d-1", "d-2")
    } else {
        ("d-2", "d-1")
    };
    t.h.state
        .cells
        .set_offline(pinned_id)
        .expect("offline pinned");

    // Pinned `next-step` gets 503 immediately (pool is NOT closed because
    // `other_id` is still usable).
    let wall = std::time::Instant::now();
    let pinned_err = d
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_cell_unavailable(&pinned_err, "one cell offline, other active");
    assert!(
        wall.elapsed() < Duration::from_secs(5),
        "should not wait when another cell is active: {:?}",
        wall.elapsed()
    );

    // New `start` routes immediately to `other_id` without waiting.
    let ok = d.start_v2("single-issue-cycle").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);

    // Now drain `other_id` too: `pinned_id` is Offline and `other_id` is
    // Draining. `/active` and `/open` still have one usable (`Draining`) cell
    // so they never wait, whereas `start` sees no `Active` cell and waits.
    t.h.state.cells.drain_cell(other_id).expect("drain other");
    assert_eq!(d.post(ACTIVE, json!({})).await.status, StatusCode::OK);
    assert_eq!(d.post(OPEN, json!({})).await.status, StatusCode::OK);

    let waited_start = hold_then_reopen(
        &t,
        20,
        d.post(
            START,
            start_body("single-issue-cycle", Some("cid-drain-wait")),
        ),
    )
    .await;
    assert_eq!(
        waited_start.status,
        StatusCode::OK,
        "start waits when all cells are draining/offline: {}",
        waited_start.body
    );
}

/// Dropping a waiting request (client hangup) immediately ends its wait and
/// releases its waiter slot without side effects.
#[tokio::test]
async fn client_hangup_ends_wait_and_frees_slot() {
    let t = topology_opts(
        &["d-1"],
        &["s-1"],
        None,
        true,
        Options {
            anomaly: AnomalyConfig {
                max_run_starts: 1,
                ..AnomalyConfig::default()
            },
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(45),
                max_waiters: 1,
            },
            ..Options::default()
        },
    )
    .await;
    let d =
        t.h.client_on("tenant-hu", "seat-hu", CellPool::Desktop)
            .await;
    close_desktop_offline(&t);

    tokio::time::pause();
    let mut fut = Box::pin(d.post(
        START,
        start_body("single-issue-cycle", Some("cid-hangup-1")),
    ));
    let parked = tokio::select! {
        _ = &mut fut => false,
        () = wait_for_waiters(&t.h, 1) => true,
    };
    assert!(parked, "request should have parked waiting");
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 1);

    // Client disconnects -> drop future -> waiter slot freed immediately.
    drop(fut);
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);
    tokio::time::resume();

    reopen_desktop(&t);
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 0);
    // Same request sent again succeeds (neither quota nor idempotency was used).
    let ok = d
        .post(
            START,
            start_body("single-issue-cycle", Some("cid-hangup-1")),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

/// Requests beyond `max_waiters` get 503 immediately while earlier waiters stay
/// held and succeed once the pool reopens.
#[tokio::test]
async fn waiter_limit_reached_returns_503_immediately() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 2).await;
    let d =
        t.h.client_on("tenant-lim", "seat-lim", CellPool::Desktop)
            .await;
    close_desktop_offline(&t);

    tokio::time::pause();
    let (r1, r2, r3) = tokio::join!(d.post(ACTIVE, json!({})), d.post(OPEN, json!({})), async {
        wait_for_waiters(&t.h, 2).await;
        let overflow = d.post(ACTIVE, json!({})).await;
        assert_eq!(
            t.h.state.closed_pool_wait.active_waiters(),
            2,
            "existing waiters remain parked"
        );
        tokio::time::resume();
        reopen_desktop(&t);
        overflow
    });
    assert_cell_unavailable(&r3, "above waiter limit");
    assert_eq!(r1.status, StatusCode::OK, "waiter 1: {}", r1.body);
    assert_eq!(r2.status, StatusCode::OK, "waiter 2: {}", r2.body);
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);
}

/// Gateway shutdown ends every closed-pool wait immediately with today's 503.
#[tokio::test]
async fn shutdown_ends_all_waits_with_503() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 8).await;
    let d =
        t.h.client_on("tenant-sd", "seat-sd", CellPool::Desktop)
            .await;
    close_desktop_offline(&t);

    tokio::time::pause();
    let (r1, r2, ()) = tokio::join!(
        d.post(START, start_body("single-issue-cycle", Some("cid-sd-1"))),
        d.post(ACTIVE, json!({})),
        async {
            wait_for_waiters(&t.h, 2).await;
            t.h.state.begin_shutdown();
        }
    );
    let after_sd = d.post(OPEN, json!({})).await;
    tokio::time::resume();

    assert_cell_unavailable(&r1, "start on shutdown");
    assert_cell_unavailable(&r2, "active on shutdown");
    assert_cell_unavailable(&after_sd, "open after shutdown");
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 0);
}

/// Sending the exact same request twice while the first is still waiting must
/// run on the cell only once: the first stores its answer in the 15-minute
/// idempotency store and the second replays it (`x-tamma-idempotent-replay: true`).
#[tokio::test]
async fn same_request_sent_twice_while_waiting_runs_once_via_idempotency_store() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-dup", "seat-dup", CellPool::Desktop)
            .await;

    // 1. Duplicate `start` (same client_request_id) while closed.
    close_desktop_offline(&t);
    let body = start_body("desktop-requirements", Some("cid-dup-start"));
    tokio::time::pause();
    let (s1, s2, ()) = tokio::join!(d.post(START, body.clone()), d.post(START, body), async {
        wait_for_waiters(&t.h, 2).await;
        tokio::time::advance(Duration::from_secs(15)).await;
        t.h.advance(15_000);
        tokio::time::resume();
        reopen_desktop(&t);
    });
    assert_eq!(s1.status, StatusCode::OK, "s1: {}", s1.body);
    assert_eq!(s2.status, StatusCode::OK, "s2: {}", s2.body);
    assert_eq!(s1.body["run_id"], s2.body["run_id"]);
    assert_eq!(s1.body["run_token"], s2.body["run_token"]);
    assert_eq!(
        usize::from(s1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some())
            + usize::from(s2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some()),
        1,
        "exactly one start response must be an idempotent replay"
    );
    assert_eq!(
        t.desktop[0].hits_on(PATH_START).len(),
        1,
        "cell must receive start only once"
    );
    let mut cur = Cursor::from_start(&s1);

    // 2. Duplicate `next-step` (same token, step_seq, receipt) while closed.
    close_desktop_offline(&t);
    tokio::time::pause();
    let (n1, n2, ()) = tokio::join!(
        d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()),
        d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()),
        async {
            wait_for_waiters(&t.h, 2).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.advance(15_000);
            tokio::time::resume();
            reopen_desktop(&t);
        }
    );
    assert_eq!(n1.status, StatusCode::OK, "n1: {}", n1.body);
    assert_eq!(n2.status, StatusCode::OK, "n2: {}", n2.body);
    assert_eq!(n1.raw, n2.raw);
    assert_eq!(
        usize::from(n1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some())
            + usize::from(n2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some()),
        1,
        "exactly one next-step response must be an idempotent replay"
    );
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        1,
        "cell must receive next-step only once"
    );
    assert_eq!(cur.apply(&n1), "await_human");
    let wait = n1.body["decision"]["body"].clone();

    // 3. Duplicate `respond` (same wait, choice, client_request_id) while closed.
    close_desktop_offline(&t);
    tokio::time::pause();
    let (a1, a2, ()) = tokio::join!(
        answer_wait(&d, &cur, &wait, "answer", Some("user"), "cid-dup-resp"),
        answer_wait(&d, &cur, &wait, "answer", Some("user"), "cid-dup-resp"),
        async {
            wait_for_waiters(&t.h, 2).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.advance(15_000);
            tokio::time::resume();
            reopen_desktop(&t);
        }
    );
    assert_eq!(a1.status, StatusCode::OK, "a1: {}", a1.body);
    assert_eq!(a2.status, StatusCode::OK, "a2: {}", a2.body);
    assert_eq!(a1.raw, a2.raw);
    assert_eq!(
        usize::from(a1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some())
            + usize::from(a2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some()),
        1,
        "exactly one respond answer must be an idempotent replay"
    );
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).len(),
        1,
        "cell must receive respond only once"
    );
}
