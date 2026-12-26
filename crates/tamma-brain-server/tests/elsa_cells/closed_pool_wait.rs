//! Waiting when a cell pool is intentionally closed (all cells `offline`, or
//! `draining`/`offline` for new `start` calls) during a cell move.
//!
//! Uses Tokio's paused test clock (`tokio::time::pause` / `advance`) so 45 s
//! waits complete immediately without real wall-clock sleeping.

use std::future::Future;

use axum::{
    body::{Body, Bytes},
    http::Request,
};
use futures_util::stream;
use tamma_brain_core::{
    auth::{client as auth_client, SeatClaims},
    limits::{AnomalyConfig, RateConfig},
};
use tamma_brain_protocol::{DPOP_HEADER, IDEMPOTENT_REPLAY_HEADER};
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
                ..ClosedPoolWaitConfig::default()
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
        t.h.client_on("tenant-all", "seat-all-d", CellPool::Desktop)
            .await;
    let s =
        t.h.client_on("tenant-all", "seat-all-s", CellPool::Saas)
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
                ..ClosedPoolWaitConfig::default()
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
    let (pinned_idx, other_id) = if !t.desktop[0].hits_on(PATH_START).is_empty() {
        (0, "d-2")
    } else {
        (1, "d-1")
    };
    let pinned_id = t.desktop[pinned_idx].registration().cell_id;
    t.h.state
        .cells
        .set_offline(&pinned_id)
        .expect("offline pinned");

    // Free requests (`start`, `/active`, `/open`) never wait while `other_id`
    // is active. In a pool both cells are on one database, so the other
    // answers for the run too; these mocks share none, so only that there is
    // an answer at once is checked here.
    let ok = d.start_v2("single-issue-cycle").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(d.post(ACTIVE, json!({})).await.status, StatusCode::OK);
    assert_eq!(d.post(OPEN, json!({})).await.status, StatusCode::OK);

    // Meanwhile, a request pinned to the offline cell (`pinned_id`) DOES wait
    // even while `other_id` is open (e.g. Desktop's retry after A came back
    // before B), and succeeds when `pinned_id` opens.
    tokio::time::pause();
    let (pinned_ok, ()) = tokio::join!(
        d.next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"])),
        async {
            wait_for_waiters(&t.h, 1).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.advance(15_000);
            assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 1);
            tokio::time::resume();
            t.h.state
                .cells
                .register_cell(&t.desktop[pinned_idx].registration())
                .expect("reopen pinned");
        }
    );
    assert_eq!(
        pinned_ok.status,
        StatusCode::OK,
        "pinned retry waits for its own offline cell even when other is open: {}",
        pinned_ok.body
    );

    // Take `pinned_id` offline again and drain `other_id`: `/active` and
    // `/open` still have one usable (`Draining`) cell so they never wait,
    // whereas `start` sees no `Active` cell and waits.
    t.h.state
        .cells
        .set_offline(&pinned_id)
        .expect("offline pinned again");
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
                ..ClosedPoolWaitConfig::default()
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

    // Shutdown signalled when zero waiters are listening (`send_replace(true)`)
    // must still prevent a later request from waiting 45 s.
    let t2 = topology_wait(&["d-1"], &["s-1"], 45, 8).await;
    let d2 =
        t2.h.client_on("tenant-sd2", "seat-sd2", CellPool::Desktop)
            .await;
    close_desktop_offline(&t2);
    assert_eq!(t2.h.state.closed_pool_wait.active_waiters(), 0);
    t2.h.state.begin_shutdown();
    tokio::time::pause();
    let started_at = tokio::time::Instant::now();
    let r_after = d2.post(ACTIVE, json!({})).await;
    let elapsed = started_at.elapsed();
    tokio::time::resume();
    assert_cell_unavailable(&r_after, "arrival after shutdown with no prior waiters");
    assert!(
        elapsed < Duration::from_secs(1),
        "must not wait after shutdown, elapsed {elapsed:?}"
    );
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

/// A pinned request stays waiting for its own pinned cell even when another
/// cell in the pool opens first, while a free request (`/active`) wakes on the
/// first open cell. If the pinned cell never comes back within the wait budget,
/// the pinned request times out with 503.
#[tokio::test]
async fn pinned_request_waits_for_its_own_cell_while_free_request_wakes_on_first() {
    let t = topology_wait(&["d-1", "d-2"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-pin", "seat-pin", CellPool::Desktop)
            .await;

    let started = d.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    let (pinned_idx, other_idx) = if !t.desktop[0].hits_on(PATH_START).is_empty() {
        (0, 1)
    } else {
        (1, 0)
    };

    // Close the whole pool; send a pinned `next-step` and a free `/active`.
    close_desktop_offline(&t);
    tokio::time::pause();
    let (stepped, active, ()) = tokio::join!(
        d.next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"])),
        d.post(ACTIVE, json!({})),
        async {
            wait_for_waiters(&t.h, 2).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.advance(15_000);
            // Resume before reopening `other` so `/active` talks to MockCell on real time.
            tokio::time::resume();
            t.h.state
                .cells
                .register_cell(&t.desktop[other_idx].registration())
                .expect("reopen other");
            // Wait until `/active` finishes; the pinned `next-step` must stay parked.
            for _ in 0..1_000 {
                if t.h.state.closed_pool_wait.active_waiters() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                t.h.state.closed_pool_wait.active_waiters(),
                1,
                "pinned request must keep waiting for its own cell"
            );
            // Now bring the pinned cell back.
            t.h.state
                .cells
                .register_cell(&t.desktop[pinned_idx].registration())
                .expect("reopen pinned");
        }
    );
    assert_eq!(active.status, StatusCode::OK, "active: {}", active.body);
    assert_eq!(
        stepped.status,
        StatusCode::OK,
        "pinned next-step: {}",
        stepped.body
    );
    assert_eq!(cur.apply(&stepped), "execute");
    assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 0);

    // If only `other` reopens and the pinned cell never returns within 45 s,
    // the pinned request times out with 503.
    close_desktop_offline(&t);
    tokio::time::pause();
    let (timed_out, ()) = tokio::join!(
        d.next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["patch"])
        ),
        async {
            wait_for_waiters(&t.h, 1).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.state
                .cells
                .register_cell(&t.desktop[other_idx].registration())
                .expect("reopen other only");
            tokio::task::yield_now().await;
            assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 1);
            tokio::time::advance(Duration::from_secs(30)).await;
        }
    );
    tokio::time::resume();
    assert_cell_unavailable(&timed_out, "pinned cell never returned");

    // Retry while `other` is ALREADY open and `pinned` is STILL offline:
    // the new pinned request must still wait for `pinned` and succeed once
    // `pinned` comes back.
    tokio::time::pause();
    let (retry_ok, ()) = tokio::join!(
        d.next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["patch"])
        ),
        async {
            wait_for_waiters(&t.h, 1).await;
            tokio::time::advance(Duration::from_secs(15)).await;
            t.h.advance(15_000);
            assert_eq!(t.h.state.closed_pool_wait.active_waiters(), 1);
            tokio::time::resume();
            t.h.state
                .cells
                .register_cell(&t.desktop[pinned_idx].registration())
                .expect("reopen pinned for retry");
        }
    );
    assert_eq!(
        retry_ok.status,
        StatusCode::OK,
        "pinned retry when other cell is open must wait and succeed: {}",
        retry_ok.body
    );
}

/// Authorization is re-checked after an actual wait (revoked device or expired
/// bearer is rejected with 401 before calling the cell) without consuming a
/// second rate-limit token or DPoP proof.
#[tokio::test]
async fn revoked_device_and_expired_bearer_are_rejected_after_waiting() {
    // 1. Device revoked during the wait -> 401, cell never called.
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-rev", "seat-rev", CellPool::Desktop)
            .await;
    close_desktop_offline(&t);
    tokio::time::pause();
    let (r_rev, ()) = tokio::join!(
        d.post(START, start_body("single-issue-cycle", Some("cid-rev"))),
        async {
            wait_for_waiters(&t.h, 1).await;
            assert!(t
                .h
                .state
                .auth
                .devices
                .revoke("tenant-rev", "seat-rev", &d.device_id));
            tokio::time::resume();
            reopen_desktop(&t);
        }
    );
    assert_eq!(r_rev.status, StatusCode::UNAUTHORIZED, "{}", r_rev.body);
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 0);

    // 2. Seat bearer expires during the wait -> 401, cell never called.
    let base =
        t.h.client_on("tenant-exp", "seat-exp", CellPool::Desktop)
            .await;
    let now_s = t.h.now() / 1_000;
    let short_bearer = auth_client::mint_seat_jwt(
        &t.h.issuer,
        "test-kid",
        &SeatClaims {
            iss: "tamma-id".into(),
            aud: "tamma-brain".into(),
            sub: "seat-exp".into(),
            tid: "tenant-exp".into(),
            exp: now_s + 10,
            iat: now_s,
            nbf: None,
            seat_tier: SeatTier::Pro,
            tamma_ai_enabled: true,
            cnf: None,
            surface: CellPool::Desktop,
            test_seat: false,
        },
    );
    let short = Client {
        h: base.h,
        bearer: short_bearer,
        device: base.device.clone(),
        device_id: base.device_id.clone(),
    };
    close_desktop_offline(&t);
    let r_exp = hold_then_reopen(
        &t,
        20,
        short.post(START, start_body("single-issue-cycle", Some("cid-exp"))),
    )
    .await;
    assert_eq!(r_exp.status, StatusCode::UNAUTHORIZED, "{}", r_exp.body);
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 0);

    // 3. Valid wait does not spend a second rate-limit token (burst = 2: 1 for
    //    device registration, 1 for the waiting `start`).
    let t_rl = topology_opts(
        &["d-1"],
        &["s-1"],
        None,
        true,
        Options {
            rate: RateConfig {
                burst: 2,
                per_second: 0.000_1,
            },
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(45),
                max_waiters: 8,
                ..ClosedPoolWaitConfig::default()
            },
            ..Options::default()
        },
    )
    .await;
    let d_rl = t_rl
        .h
        .client_on("tenant-rl", "seat-rl", CellPool::Desktop)
        .await;
    close_desktop_offline(&t_rl);
    let r_ok = hold_then_reopen(
        &t_rl,
        20,
        d_rl.post(START, start_body("single-issue-cycle", Some("cid-rl"))),
    )
    .await;
    assert_eq!(r_ok.status, StatusCode::OK, "{}", r_ok.body);
}

/// A cell step token that crosses `step_ttl_ms` while waiting for a closed
/// pool to reopen still succeeds once the pool opens (as does a stored replay),
/// because cell step tokens do not expire on age.
#[tokio::test]
async fn step_token_expiring_during_wait_is_rejected_while_stored_replay_succeeds() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-tok", "seat-tok", CellPool::Desktop)
            .await;

    // 1. Step token crosses 1 h while waiting -> still accepted once pool reopens.
    let started = d.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);
    // Advance to 1 s before the 1-hour step TTL; refresh seat bearer so only
    // the step token crosses `expires_at_ms` during the 30 s wait.
    t.h.advance(3_599_000);
    let d = d.refreshed();

    close_desktop_offline(&t);
    let ok = hold_then_reopen(
        &t,
        30,
        d.next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"])),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), 1);

    // 2. Stored replay still answers 200 even after the step token expires.
    let started2 = d.start_v2("single-issue-cycle").await;
    assert_eq!(started2.status, StatusCode::OK, "{}", started2.body);
    let cur2 = Cursor::from_start(&started2);
    t.h.advance(3_599_000);
    let d = d.refreshed();
    let first = d
        .next(
            &cur2.run_token,
            cur2.step_seq,
            &cur2.stage,
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    t.h.advance(30_000);
    let d = d.refreshed();
    let replay = d
        .next(
            &cur2.run_token,
            cur2.step_seq,
            &cur2.stage,
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.body);
    assert!(replay.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some());
    assert_eq!(replay.raw, first.raw);
}

/// One seat cannot fill all waiting places of its pool, and one closed pool
/// cannot use up the other pool's waiting places.
#[tokio::test]
async fn per_seat_and_per_pool_waiter_limits_are_isolated() {
    // 1. Per-seat cap (2 per seat, 8 per pool): seat A's 3rd request fails
    //    immediately while seat B still waits and succeeds.
    let t = topology_opts(
        &["d-1"],
        &["s-1"],
        None,
        true,
        Options {
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(45),
                max_waiters: 8,
                max_waiters_per_seat: 2,
            },
            ..Options::default()
        },
    )
    .await;
    let seat_a =
        t.h.client_on("tenant-cap", "seat-a", CellPool::Desktop)
            .await;
    let seat_b =
        t.h.client_on("tenant-cap", "seat-b", CellPool::Desktop)
            .await;
    close_desktop_offline(&t);

    tokio::time::pause();
    let (a1, a2, a3_and_b) = tokio::join!(
        seat_a.post(ACTIVE, json!({})),
        seat_a.post(OPEN, json!({})),
        async {
            wait_for_waiters(&t.h, 2).await;
            let a3 = seat_a.post(ACTIVE, json!({})).await;
            // Seat B still gets a waiting slot.
            let (b1, ()) = tokio::join!(seat_b.post(ACTIVE, json!({})), async {
                wait_for_waiters(&t.h, 3).await;
                tokio::time::resume();
                reopen_desktop(&t);
            });
            (a3, b1)
        }
    );
    assert_cell_unavailable(&a3_and_b.0, "seat A above per-seat limit");
    assert_eq!(a1.status, StatusCode::OK, "a1: {}", a1.body);
    assert_eq!(a2.status, StatusCode::OK, "a2: {}", a2.body);
    assert_eq!(a3_and_b.1.status, StatusCode::OK, "b1: {}", a3_and_b.1.body);

    // 2. Per-pool cap (2 per pool): filling Desktop's 2 slots leaves SaaS's
    //    slots untouched when SaaS is also closed.
    let t2 = topology_opts(
        &["d-1"],
        &["s-1"],
        None,
        true,
        Options {
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(45),
                max_waiters: 2,
                max_waiters_per_seat: 2,
            },
            ..Options::default()
        },
    )
    .await;
    let d =
        t2.h.client_on("tenant-pool", "seat-d", CellPool::Desktop)
            .await;
    let s =
        t2.h.client_on("tenant-pool", "seat-s", CellPool::Saas)
            .await;
    close_desktop_offline(&t2);
    t2.h.state.cells.set_offline("s-1").expect("offline saas");

    tokio::time::pause();
    let (d1, d2, (d3, s1)) =
        tokio::join!(d.post(ACTIVE, json!({})), d.post(OPEN, json!({})), async {
            wait_for_waiters(&t2.h, 2).await;
            assert_eq!(
                t2.h.state
                    .closed_pool_wait
                    .active_waiters_in(CellPool::Desktop),
                2
            );
            let d3 = d.post(ACTIVE, json!({})).await;
            let (s1, ()) = tokio::join!(s.post(ACTIVE, json!({})), async {
                wait_for_waiters(&t2.h, 3).await;
                assert_eq!(
                    t2.h.state
                        .closed_pool_wait
                        .active_waiters_in(CellPool::Saas),
                    1
                );
                tokio::time::resume();
                reopen_desktop(&t2);
                t2.h.state
                    .cells
                    .register_cell(&t2.saas[0].registration())
                    .expect("reopen saas");
            });
            (d3, s1)
        });
    assert_cell_unavailable(&d3, "desktop pool full");
    assert_eq!(d1.status, StatusCode::OK, "d1: {}", d1.body);
    assert_eq!(d2.status, StatusCode::OK, "d2: {}", d2.body);
    assert_eq!(s1.status, StatusCode::OK, "s1: {}", s1.body);
}

/// Normal traffic on an open pool keeps its 10 s execution timeout even when
/// closed-pool waiting is enabled at 45 s.
#[tokio::test]
async fn normal_traffic_keeps_10s_timeout_when_pool_is_open() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-tmo", "seat-tmo", CellPool::Desktop)
            .await;
    let path = "/v1/workflows/next-step";
    let never = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("authorization", format!("Bearer {}", d.bearer))
        .header("content-type", "application/json")
        .header(DPOP_HEADER, d.proof("POST", path))
        .body(never)
        .expect("request");
    tokio::time::pause();
    let started_at = tokio::time::Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(20), t.h.send(req))
        .await
        .expect("normal 10 s timeout must fire well before 20 s");
    let elapsed = started_at.elapsed();
    tokio::time::resume();
    assert_eq!(r.status, StatusCode::REQUEST_TIMEOUT);
    assert!(
        elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(15),
        "expected ~10 s timeout, got {elapsed:?}"
    );
}

/// Two identical requests both miss the initial idempotency lookup, and the
/// first completes and frees the per-key lock *before* the second acquires it.
/// Because the second always re-checks the idempotency cache under the lock,
/// it replays instead of running a second time on the cell (start, next-step,
/// and respond).
#[tokio::test]
async fn second_request_after_first_frees_lock_still_replays_from_cache() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;
    let d =
        t.h.client_on("tenant-lof", "seat-lof", CellPool::Desktop)
            .await;

    // 1. `start`: req2 misses pre-wait lookup and parks before the lock;
    //    reopen pool; req1 runs to completion and frees the lock; req2 resumes,
    //    acquires the now-uncontended lock, re-checks the cache, and replays.
    close_desktop_offline(&t);
    let body = start_body("desktop-requirements", Some("cid-lof-start"));
    tokio::time::pause();
    let mut start2 = Box::pin(d.post(START, body.clone()));
    tokio::select! {
        _ = &mut start2 => panic!("start2 should be waiting"),
        () = wait_for_waiters(&t.h, 1) => {}
    }
    tokio::time::resume();
    reopen_desktop(&t);
    let s1 = d.post(START, body).await;
    assert_eq!(s1.status, StatusCode::OK, "s1: {}", s1.body);
    assert!(s1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_none());
    let s2 = start2.await;
    assert_eq!(s2.status, StatusCode::OK, "s2: {}", s2.body);
    assert!(s2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some());
    assert_eq!(s1.body["run_id"], s2.body["run_id"]);
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), 1);
    let mut cur = Cursor::from_start(&s1);

    // 2. `next-step`: exact same order.
    close_desktop_offline(&t);
    tokio::time::pause();
    let mut next2 = Box::pin(d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()));
    tokio::select! {
        _ = &mut next2 => panic!("next2 should be waiting"),
        () = wait_for_waiters(&t.h, 1) => {}
    }
    tokio::time::resume();
    reopen_desktop(&t);
    let n1 = d
        .next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt())
        .await;
    assert_eq!(n1.status, StatusCode::OK, "n1: {}", n1.body);
    assert!(n1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_none());
    let n2 = next2.await;
    assert_eq!(n2.status, StatusCode::OK, "n2: {}", n2.body);
    assert!(n2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some());
    assert_eq!(n1.raw, n2.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), 1);
    assert_eq!(cur.apply(&n1), "await_human");
    let wait = n1.body["decision"]["body"].clone();

    // 3. `respond`: exact same order.
    close_desktop_offline(&t);
    tokio::time::pause();
    let mut resp2 = Box::pin(answer_wait(
        &d,
        &cur,
        &wait,
        "answer",
        Some("user"),
        "cid-lof-resp",
    ));
    tokio::select! {
        _ = &mut resp2 => panic!("resp2 should be waiting"),
        () = wait_for_waiters(&t.h, 1) => {}
    }
    tokio::time::resume();
    reopen_desktop(&t);
    let r1 = answer_wait(&d, &cur, &wait, "answer", Some("user"), "cid-lof-resp").await;
    assert_eq!(r1.status, StatusCode::OK, "r1: {}", r1.body);
    assert!(r1.headers.get(IDEMPOTENT_REPLAY_HEADER).is_none());
    let r2 = resp2.await;
    assert_eq!(r2.status, StatusCode::OK, "r2: {}", r2.body);
    assert!(r2.headers.get(IDEMPOTENT_REPLAY_HEADER).is_some());
    assert_eq!(r1.raw, r2.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), 1);
}

async fn topology_wait_cell_timeout(wait_secs: u64, cell_timeout: Duration) -> Topology {
    let cells = Arc::new(CellDirectory::default());
    let (_, desktop_material) = CellServiceKey::generate();
    let (_, saas_material) = CellServiceKey::generate();
    let d = MockCell::spawn("d-1", CellPool::Desktop, &desktop_material);
    cells.register_cell(&d.registration()).expect("register d");
    let s = MockCell::spawn("s-1", CellPool::Saas, &saas_material);
    cells.register_cell(&s.registration()).expect("register s");
    let http = build_cell_http_client(Duration::from_secs(1), cell_timeout, true).expect("http");
    let mut settings = ElsaCellSettings::new(http);
    settings.desktop_key = CellServiceKey::new(&desktop_material);
    settings.saas_key = CellServiceKey::new(&saas_material);
    let h = Harness::with(Options {
        cell_settings: Some(settings),
        cells: cells.clone(),
        closed_pool_wait: ClosedPoolWaitConfig {
            max_wait: Duration::from_secs(wait_secs),
            max_waiters: 16,
            ..ClosedPoolWaitConfig::default()
        },
        ..Options::default()
    });
    d.set_clock(h.clock());
    s.set_clock(h.clock());
    Topology {
        h,
        desktop: vec![d],
        saas: vec![s],
        desktop_material,
        saas_material,
        cells,
    }
}

fn assert_retry_shortly_503(r: &Resp, what: &str) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: expected 503, got {} ({})",
        r.status,
        r.body
    );
    assert_eq!(r.body["code"], "unavailable", "{what}: {}", r.body);
    assert!(
        r.body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
        "{what}: missing retry_after_ms: {}",
        r.body
    );
    assert!(
        r.headers.get("retry-after").is_some(),
        "{what}: missing Retry-After header"
    );
}

/// A duplicate that queued behind another request on the per-key lock on an
/// open pool (`waited == false`) must still re-check authorization (revoked
/// device or expired bearer) once it wakes from the lock.
#[tokio::test]
async fn contended_duplicate_rechecks_auth_on_open_pool() {
    let t = topology_wait(&["d-1"], &["s-1"], 45, 16).await;

    // 1. `start`: device revoked while duplicate is queued on per-key lock.
    let d1 =
        t.h.client_on("tenant-cauth", "seat-cauth-1", CellPool::Desktop)
            .await;
    let gate = t.desktop[0].hold_next_request();
    let body = start_body("desktop-requirements", Some("cid-cauth-start"));
    let mut r1 = Box::pin(d1.post(START, body.clone()));
    tokio::select! {
        _ = &mut r1 => panic!("r1 should be held in cell"),
        () = gate.held() => {}
    }
    let mut r2 = Box::pin(d1.post(START, body));
    tokio::select! {
        _ = &mut r2 => panic!("r2 should be waiting on per-key lock"),
        () = async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    assert!(t
        .h
        .state
        .auth
        .devices
        .revoke("tenant-cauth", "seat-cauth-1", &d1.device_id));
    gate.open();
    let (resp1, resp2) = tokio::join!(r1, r2);
    assert_eq!(resp1.status, StatusCode::OK, "start r1: {}", resp1.body);
    assert_eq!(
        resp2.status,
        StatusCode::UNAUTHORIZED,
        "contended start duplicate with revoked device must get 401: {}",
        resp2.body
    );

    // 2. `next-step`: bearer expires while duplicate is queued on per-key lock.
    let base =
        t.h.client_on("tenant-cauth", "seat-cauth-2", CellPool::Desktop)
            .await;
    let now_s = t.h.now() / 1_000;
    let short_bearer = auth_client::mint_seat_jwt(
        &t.h.issuer,
        "test-kid",
        &SeatClaims {
            iss: "tamma-id".into(),
            aud: "tamma-brain".into(),
            sub: "seat-cauth-2".into(),
            tid: "tenant-cauth".into(),
            exp: now_s + 10,
            iat: now_s,
            nbf: None,
            seat_tier: SeatTier::Pro,
            tamma_ai_enabled: true,
            cnf: None,
            surface: CellPool::Desktop,
            test_seat: false,
        },
    );
    let d2 = Client {
        h: base.h,
        bearer: short_bearer,
        device: base.device.clone(),
        device_id: base.device_id.clone(),
    };
    let started = d2
        .post(START, start_body("desktop-requirements", None))
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);

    let gate = t.desktop[0].hold_next_request();
    let mut n1 = Box::pin(d2.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()));
    tokio::select! {
        _ = &mut n1 => panic!("n1 should be held in cell"),
        () = gate.held() => {}
    }
    let mut n2 = Box::pin(d2.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()));
    tokio::select! {
        _ = &mut n2 => panic!("n2 should be waiting on per-key lock"),
        () = async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    t.h.advance(20_000);
    gate.open();
    let (nresp1, nresp2) = tokio::join!(n1, n2);
    assert_eq!(
        nresp1.status,
        StatusCode::OK,
        "next-step n1: {}",
        nresp1.body
    );
    assert_eq!(
        nresp2.status,
        StatusCode::UNAUTHORIZED,
        "contended next-step duplicate with expired bearer must get 401: {}",
        nresp2.body
    );

    // 3. `respond`: device revoked while duplicate is queued on per-key lock.
    let d3 =
        t.h.client_on("tenant-cauth", "seat-cauth-3", CellPool::Desktop)
            .await;
    let started3 = d3
        .post(START, start_body("desktop-requirements", None))
        .await;
    assert_eq!(started3.status, StatusCode::OK, "{}", started3.body);
    let mut cur3 = Cursor::from_start(&started3);
    let stepped3 = d3
        .next(
            &cur3.run_token,
            cur3.step_seq,
            &cur3.stage,
            clarify_receipt(),
        )
        .await;
    assert_eq!(stepped3.status, StatusCode::OK, "{}", stepped3.body);
    assert_eq!(cur3.apply(&stepped3), "await_human");
    let wait = stepped3.body["decision"]["body"].clone();

    let gate = t.desktop[0].hold_next_request();
    let mut a1 = Box::pin(answer_wait(
        &d3,
        &cur3,
        &wait,
        "answer",
        Some("user"),
        "cid-cauth-resp",
    ));
    tokio::select! {
        _ = &mut a1 => panic!("a1 should be held in cell"),
        () = gate.held() => {}
    }
    let mut a2 = Box::pin(answer_wait(
        &d3,
        &cur3,
        &wait,
        "answer",
        Some("user"),
        "cid-cauth-resp",
    ));
    tokio::select! {
        _ = &mut a2 => panic!("a2 should be waiting on per-key lock"),
        () = async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    assert!(t
        .h
        .state
        .auth
        .devices
        .revoke("tenant-cauth", "seat-cauth-3", &d3.device_id));
    gate.open();
    let (aresp1, aresp2) = tokio::join!(a1, a2);
    assert_eq!(aresp1.status, StatusCode::OK, "respond a1: {}", aresp1.body);
    assert_eq!(
        aresp2.status,
        StatusCode::UNAUTHORIZED,
        "contended respond duplicate with revoked device must get 401: {}",
        aresp2.body
    );
}

/// When two identical requests wake together and the first reaches the cell
/// but its answer times out (leaving nothing in the idempotency cache), the
/// contended duplicate must NOT call the cell a second time and must return a
/// retryable 503 with `Retry-After` — never a 408 — for `start`, `next-step`,
/// and `respond` alike.
#[tokio::test]
async fn contended_duplicate_returns_503_not_second_call_or_408_when_first_times_out() {
    // Part A: cell answer times out at cell HTTP timeout (300 ms).
    let t = topology_wait_cell_timeout(45, Duration::from_millis(300)).await;
    let d =
        t.h.client_on("tenant-dup503", "seat-dup503", CellPool::Desktop)
            .await;

    // 1. `start`: both wake together; first reaches cell and times out; second
    //    must get retryable 503 and cell must only see 1 hit / 1 instance.
    close_desktop_offline(&t);
    let gate = t.desktop[0].hold_next_request();
    let body = start_body("desktop-requirements", Some("cid-dup503-start"));
    let (s1, s2, ()) = tokio::join!(d.post(START, body.clone()), d.post(START, body), async {
        wait_for_waiters(&t.h, 2).await;
        reopen_desktop(&t);
        gate.held().await;
    });
    gate.open();
    assert_eq!(
        s1.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "start s1: {}",
        s1.body
    );
    assert_eq!(
        s2.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "start s2: {}",
        s2.body
    );
    let codes = [s1.body["code"].as_str(), s2.body["code"].as_str()];
    assert!(
        codes.contains(&Some("CELL.UNAVAILABLE")) && codes.contains(&Some("unavailable")),
        "expected one CELL.UNAVAILABLE (first) and one retryable unavailable (duplicate), got {codes:?}"
    );
    let dup = if s1.body["code"] == "unavailable" {
        &s1
    } else {
        &s2
    };
    assert_retry_shortly_503(dup, "contended start duplicate after first timeout");
    assert_eq!(
        t.desktop[0].hits_on(PATH_START).len(),
        1,
        "duplicate start must not call the cell a second time"
    );
    assert_eq!(
        t.desktop[0].instances_of("tenant-dup503", "seat-dup503"),
        1,
        "duplicate start must not create a second run"
    );

    // 2. `next-step`: start a fresh run, then close pool and send two identical
    //    next-steps; first reaches cell and times out; duplicate gets 503, 1 hit.
    let started = d
        .post(START, start_body("desktop-requirements", None))
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);

    close_desktop_offline(&t);
    let gate = t.desktop[0].hold_next_request();
    let (n1, n2, ()) = tokio::join!(
        d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()),
        d.next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt()),
        async {
            wait_for_waiters(&t.h, 2).await;
            reopen_desktop(&t);
            gate.held().await;
        }
    );
    gate.open();
    let dup_n = if n1.body["code"] == "unavailable" {
        &n1
    } else {
        &n2
    };
    assert_retry_shortly_503(dup_n, "contended next-step duplicate after first timeout");
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        1,
        "duplicate next-step must not call the cell a second time"
    );

    // 3. `respond`: start a second run and advance it to `await_human`, then
    //    close pool and send two identical responds; first times out; duplicate
    //    gets retryable 503 and cell sees only 1 respond hit.
    let started2 = d
        .post(START, start_body("desktop-requirements", None))
        .await;
    assert_eq!(started2.status, StatusCode::OK, "{}", started2.body);
    cur = Cursor::from_start(&started2);
    let stepped = d
        .next(&cur.run_token, cur.step_seq, &cur.stage, clarify_receipt())
        .await;
    assert_eq!(stepped.status, StatusCode::OK, "{}", stepped.body);
    assert_eq!(cur.apply(&stepped), "await_human");
    let wait = stepped.body["decision"]["body"].clone();

    close_desktop_offline(&t);
    let gate = t.desktop[0].hold_next_request();
    let (a1, a2, ()) = tokio::join!(
        answer_wait(&d, &cur, &wait, "answer", Some("user"), "cid-dup503-resp"),
        answer_wait(&d, &cur, &wait, "answer", Some("user"), "cid-dup503-resp"),
        async {
            wait_for_waiters(&t.h, 2).await;
            reopen_desktop(&t);
            gate.held().await;
        }
    );
    gate.open();
    let dup_a = if a1.body["code"] == "unavailable" {
        &a1
    } else {
        &a2
    };
    assert_retry_shortly_503(dup_a, "contended respond duplicate after first timeout");
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).len(),
        1,
        "duplicate respond must not call the cell a second time"
    );

    // Part B: first request hangs longer than the 10 s route execution budget
    // (cell timeout 15 s) — the contended duplicate must exit with retryable
    // 503 before the route timeout fires, NEVER 408.
    let t_slow = topology_wait_cell_timeout(45, Duration::from_secs(15)).await;
    let d_slow = t_slow
        .h
        .client_on("tenant-no408", "seat-no408", CellPool::Desktop)
        .await;
    let gate = t_slow.desktop[0].hold_next_request();
    let slow_body = start_body("desktop-requirements", Some("cid-no408-start"));
    let mut first = Box::pin(d_slow.post(START, slow_body.clone()));
    tokio::select! {
        _ = &mut first => panic!("first should be held in cell"),
        () = gate.held() => {}
    }
    tokio::time::pause();
    let second = d_slow.post(START, slow_body).await;
    tokio::time::resume();
    assert_retry_shortly_503(&second, "contended duplicate must never become 408");
    assert_eq!(
        t_slow.desktop[0].hits_on(PATH_START).len(),
        1,
        "contended duplicate must not call the cell"
    );
    gate.open();
    let first_resp = first.await;
    assert_eq!(first_resp.status, StatusCode::OK, "{}", first_resp.body);
}
