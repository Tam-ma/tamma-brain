//! Stable `run_id` derivation and `start-once` routing for
//! `POST /v1/workflows/start` with `client_request_id`.

mod common;

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::store::{IdempotencyStore, InMemoryIdempotencyStore};
use tamma_brain_protocol::{
    internal::{
        InternalAwaitHuman, InternalCellDecision, InternalChildSpawn, InternalStep, PATH_START,
        PATH_START_ONCE,
    },
    CellPool, HumanWaitKind, ModelTier, Role, CAPABILITY_APPROVAL_CHANGES,
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READ_ONLY_STEPS, CLIENT_CAPABILITIES_HEADER,
    IDEMPOTENT_REPLAY_HEADER, PROTOCOL_VERSION_HEADER,
};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
use tamma_brain_server::{backend::derive_start_run_id, client_version::PlainVersion};

fn stable_desktop() -> BTreeSet<CellPool> {
    [CellPool::Desktop].into_iter().collect()
}

fn redis_stores(url: &str) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    RedisStores::connect(&cfg, StoreSettings::default()).expect("redis")
}

fn start_body(wf: &str, cid: Option<&str>, title: &str) -> Value {
    let mut v = json!({
        "workflow_id": wf,
        "issue": {
            "title": title,
            "summary": "summary",
            "labels": ["bug"],
        },
        "protocol_version": "v2",
    });
    if let Some(cid) = cid {
        v["client_request_id"] = json!(cid);
    }
    v
}

fn req_ctx(device_id: &str) -> Value {
    json!({
        "device_id": device_id,
        "thread_id": "thr-1",
        "project_id": "proj-1",
        "origin": "chat",
    })
}

#[tokio::test]
async fn off_mode_uses_random_run_id_and_legacy_expiry() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    // Default `stable_starts` is empty (off for all pools).
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-off", "seat-1").await;
    let body = start_body("sample-main", Some("req-off-1"), "Off");

    let first = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let rid1 = first.body["run_id"].as_str().expect("run_id").to_string();
    let derived = derive_start_run_id(CellPool::Desktop, "tenant-off", "seat-1", "req-off-1");
    assert_ne!(rid1, derived.to_string(), "off mode must use random run_id");
    assert!(pools.desktop.hits_on(PATH_START_ONCE).is_empty());
    let hit = &pools.desktop.hits_on(PATH_START)[0];
    assert!(hit.body.get("start_hash").is_none());
    assert!(hit.body.get("start_device").is_none());
    assert!(hit.body.get("only_existing").is_none());

    // Just before the 15-minute expiry: legacy in-memory replay with header.
    h.advance(15 * 60_000 - 1);
    let rep = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep.status, StatusCode::OK, "{}", rep.body);
    assert_eq!(rep.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(rep.body["run_id"], rid1);
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);

    // At the 15-minute expiry boundary: cache entry expires, creates a new random run.
    h.advance(1);
    idem.purge_expired(h.now());
    let after = c.post("/v1/workflows/start", body).await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    assert_ne!(after.body["run_id"], rid1);
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeat_after_20_minutes_gateway_restart_and_redis_flush_reuses_single_run() {
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();
    pools.desktop.start_delivers_changes(Some(true));

    let mk_gateway = |initial_ms: u64| {
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis_stores(&m.url())),
            pools: Some(pools.clone()),
            initial_ms,
            stable_starts: stable_desktop(),
            ..Options::default()
        })
    };

    let t0 = 1_800_000_000_000u64;
    let gw1 = mk_gateway(t0);
    pools.desktop.set_clock(gw1.clock());
    let c1 = gw1.client("tenant-restart", "seat-1").await;
    let body = start_body("sample-main", Some("req-lost-20m"), "Fix crash");

    let first = c1.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let run_id = first.body["run_id"].as_str().expect("run_id").to_string();
    assert_eq!(first.body["delivers_changes"], json!(true));
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);

    let (bearer, device, device_id) = (c1.bearer.clone(), c1.device.clone(), c1.device_id.clone());
    gw1.advance(20 * 60_000);
    drop(c1);
    drop(gw1);

    let gw2 = mk_gateway(t0 + 20 * 60_000);
    let c2 = Client {
        h: &gw2,
        bearer,
        device,
        device_id,
    };
    let second = c2.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(second.body["run_id"], run_id);
    assert_eq!(second.body["directive"]["step_seq"], 1);
    assert_eq!(second.body["delivers_changes"], json!(true));
    assert_eq!(gw2.state.metrics.runs_started_total(), 0);
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);

    // Flushing Redis completely still returns the same single run from the cell.
    m.flush_all();
    assert_eq!(c2.register().await.status, StatusCode::CREATED);
    let third = c2.post("/v1/workflows/start", body).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.body);
    assert_eq!(third.body["run_id"], run_id);
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);

    let mut cur = Cursor::from_start(&third);
    let (kind, adv) = cur.step(&c2, receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);
    assert_eq!(kind, "execute");
}

#[tokio::test]
async fn two_repeats_by_first_device_after_other_device_continues_are_refused_and_new_owner_advances(
) {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let dev_a = h.client("tenant-cont", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-cont-b").await;
    let body = start_body("sample-main", Some("req-cont-own"), "Owner");

    let s1 = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();

    // Device B takes over via `continue` (gateway sends `start_device` to cell).
    let cont = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");
    let b_token = cont.body["next"]["run_token"].clone();

    // Two repeats by Device A are both refused with 409 run_owned_by_other_device.
    for attempt in 1..=2 {
        let rep = dev_a.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(
            rep.status,
            StatusCode::CONFLICT,
            "attempt {attempt}: {}",
            rep.body
        );
        assert_eq!(rep.body["code"], "run_owned_by_other_device");
        assert_eq!(rep.body["run_id"], rid);
        assert!(rep.body.get("run_token").is_none());
    }

    // Device B's next step still works.
    let adv = dev_b.next(&b_token, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_start_answer_while_run_advances_keeps_head_and_old_token_refused() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let c = h.client("tenant-held-adv", "seat-1").await;
    let body = start_body("sample-main", Some("req-held-adv"), "HeldAdv");
    let s1 = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();
    let mut cur = Cursor::from_start(&s1);

    // Repeat START; hold its 200 answer at the cell.
    let gate = pools.desktop.hold_next_request();
    let rep_task = {
        let h = h.clone();
        let (bearer, device, device_id) = (c.bearer.clone(), c.device.clone(), c.device_id.clone());
        let body = body.clone();
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", body).await
        })
    };
    gate.held().await;

    // While START is held, advance step 1.
    let (kind, adv) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);
    assert_eq!(kind, "execute");
    let head_after_step = h.state.idem.head(&scope).expect("head").expect("some");

    // Release held START: head must not go back, and the old step-1 token is
    // refused by next-step.
    gate.open();
    let rep = rep_task.await.expect("rep");
    assert_eq!(
        h.state.idem.head(&scope).expect("head"),
        Some(head_after_step),
        "head must not roll back"
    );
    if rep.status == StatusCode::OK {
        let stale = c
            .next(&rep.body["run_token"], 1, "plan", receipt(&["plan"]))
            .await;
        assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.body);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_start_answer_while_run_cancelled_and_open_cancelled_refuses_old_token() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let c = h.client("tenant-held-can", "seat-1").await;

    // 1. Cancelled via /v1/workflows/cancel while START answer is held.
    let b1 = start_body("sample-main", Some("req-held-can1"), "Can1");
    let s1 = c.post("/v1/workflows/start", b1.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let gate1 = pools.desktop.hold_next_request();
    let t1 = {
        let h = h.clone();
        let (bearer, device, device_id) = (c.bearer.clone(), c.device.clone(), c.device_id.clone());
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", b1).await
        })
    };
    gate1.held().await;
    let can = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s1.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK);
    gate1.open();
    let r1 = t1.await.expect("t1");
    if r1.status == StatusCode::OK {
        let stale = c
            .next(&r1.body["run_token"], 1, "plan", receipt(&["plan"]))
            .await;
        // Either refused (409) or replays the recorded cancelled halt (never executes).
        assert!(
            stale.status == StatusCode::CONFLICT
                || (stale.status == StatusCode::OK
                    && stale.body["decision"]["kind"] == "halt"
                    && stale.body["decision"]["body"]["code"] == "cancelled"),
            "unexpected next-step after cancel: {} {}",
            stale.status,
            stale.body
        );
    }

    // 2. Cancelled via /v1/workflows/open/cancel while START answer is held.
    let b2 = start_body("sample-main", Some("req-held-can2"), "Can2");
    let s2 = c.post("/v1/workflows/start", b2.clone()).await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = s2.body["run_id"].as_str().expect("run_id").to_string();
    let gate2 = pools.desktop.hold_next_request();
    let t2 = {
        let h = h.clone();
        let (bearer, device, device_id) = (c.bearer.clone(), c.device.clone(), c.device_id.clone());
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", b2).await
        })
    };
    gate2.held().await;
    let ocan = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(ocan.status, StatusCode::OK);
    gate2.open();
    let r2 = t2.await.expect("t2");
    if r2.status == StatusCode::OK {
        let stale = c
            .next(&r2.body["run_token"], 1, "plan", receipt(&["plan"]))
            .await;
        assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.body);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_start_answer_while_seat_erased_returns_401_and_leaves_no_head() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let c = h.client("tenant-erase", "seat-1").await;
    let body = start_body("sample-main", Some("req-erase-held"), "Erase");
    let expected_rid = derive_start_run_id(
        CellPool::Desktop,
        "tenant-erase",
        "seat-1",
        "req-erase-held",
    );

    let gate = pools.desktop.hold_next_request();
    let task = {
        let h = h.clone();
        let (bearer, device, device_id) = (c.bearer.clone(), c.device.clone(), c.device_id.clone());
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", body).await
        })
    };
    gate.held().await;

    let erased = h
        .admin(
            axum::http::Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-erase", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    gate.open();

    let res = task.await.expect("task");
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);
    assert!(
        h.state
            .idem
            .head(expected_rid.as_bytes())
            .expect("head")
            .is_none(),
        "erased seat must leave no head"
    );
}

#[tokio::test]
async fn old_cell_without_start_once_route_returns_503_and_creates_no_run() {
    let pools = cell::Pools::start();
    pools.desktop.disable_start_once_route();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-oldcell", "seat-1").await;
    let res = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-oldcell"), "OldCell"),
        )
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{}", res.body);
    assert_eq!(res.body["code"], "CELL.UNAVAILABLE");
    assert!(res.body["retry_after_ms"].as_u64().is_some());
    assert_eq!(pools.desktop.instances_of("tenant-oldcell", "seat-1"), 0);
}

#[tokio::test]
async fn caller_with_fewer_capabilities_returns_422_with_head_unchanged() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-caps", "seat-1").await;
    let body = json!({
        "workflow_id": "sample-main",
        "client_request_id": "req-caps",
        "issue": {"title": "Caps", "summary": "summary", "labels": ["bug"]},
    });
    let r1 = c
        .post_with_headers(
            "/v1/workflows/start",
            body.clone(),
            &[
                (
                    CLIENT_CAPABILITIES_HEADER,
                    &format!("{CAPABILITY_OPTIONAL_MAX_TURNS}, {CAPABILITY_READ_ONLY_STEPS}"),
                ),
                (PROTOCOL_VERSION_HEADER, "v2"),
            ],
        )
        .await;
    assert_eq!(r1.status, StatusCode::OK, "{}", r1.body);
    let rid = r1.body["run_id"].as_str().expect("run_id").to_string();
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();
    let head_before = h.state.idem.head(&scope).expect("head").expect("some");

    // Repeat with more capabilities succeeds.
    let r_more = c
        .post_with_headers(
            "/v1/workflows/start",
            body.clone(),
            &[
                (
                    CLIENT_CAPABILITIES_HEADER,
                    &format!(
                        "{CAPABILITY_OPTIONAL_MAX_TURNS}, {CAPABILITY_READ_ONLY_STEPS}, {CAPABILITY_APPROVAL_CHANGES}"
                    ),
                ),
                (PROTOCOL_VERSION_HEADER, "v3"),
            ],
        )
        .await;
    assert_eq!(r_more.status, StatusCode::OK, "{}", r_more.body);
    assert_eq!(r_more.body["run_id"], rid);

    // Repeat lacking `read_only_steps`: 422 PROTOCOL.UPDATE_REQUIRED, head unchanged.
    let r_lack = c
        .post_with_headers(
            "/v1/workflows/start",
            body,
            &[(CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS)],
        )
        .await;
    assert_eq!(
        r_lack.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r_lack.body
    );
    assert_eq!(r_lack.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    assert_eq!(h.state.idem.head(&scope).expect("head"), Some(head_before));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_heads_after_partial_write_failure_then_repeat_succeeds() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let c = h.client("tenant-spawn-fail", "seat-1").await;
    let spawn = |id1: &str, id2: &str| InternalCellDecision::SpawnSubWorkflows {
        stage_id: "fan".into(),
        await_all: true,
        children: vec![
            InternalChildSpawn {
                elsa_instance_id: id1.into(),
                bookmark_token: "bm-c1".into(),
                workflow_id: "desktop-coding".into(),
                role: Role::Developer,
                step: InternalStep {
                    stage_id: "plan".into(),
                    role: Role::Developer,
                    recommended_tier: ModelTier::Balanced,
                    brief: "Child 1".into(),
                    acceptance_checks: vec!["done".into()],
                    exact_calls: vec![],
                    max_retries: 2,
                    output_schema: None,
                    review_vote: None,
                    labels: None,
                    reads_stages: None,
                    extras: Default::default(),
                },
                target: None,
                inputs: None,
                reads_stages: None,
            },
            InternalChildSpawn {
                elsa_instance_id: id2.into(),
                bookmark_token: "bm-c2".into(),
                workflow_id: "desktop-coding".into(),
                role: Role::Reviewer,
                step: InternalStep {
                    stage_id: "plan".into(),
                    role: Role::Reviewer,
                    recommended_tier: ModelTier::Balanced,
                    brief: "Child 2".into(),
                    acceptance_checks: vec!["done".into()],
                    exact_calls: vec![],
                    max_retries: 2,
                    output_schema: None,
                    review_vote: None,
                    labels: None,
                    reads_stages: None,
                    extras: Default::default(),
                },
                target: None,
                inputs: None,
                reads_stages: None,
            },
        ],
        child_states: None,
        for_each: None,
        output: None,
        count_targets: None,
    };
    pools.desktop.start_next_with(spawn("ch-1", "ch-2"));
    let body = start_body("sample-main", Some("req-spawn-partial"), "Spawn");

    // Hold cell reply, fail Redis so head_init fails -> retryable 503.
    let gate = pools.desktop.hold_next_request();
    let task = {
        let h = h.clone();
        let (bearer, device, device_id) = (c.bearer.clone(), c.device.clone(), c.device_id.clone());
        let body = body.clone();
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", body).await
        })
    };
    gate.held().await;
    m.set_failing(true);
    gate.open();
    let first = task.await.expect("task");
    assert_eq!(
        first.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        first.body
    );

    // Recover Redis and repeat: parent and child heads are written, and
    // `continue` returns the spawned children.
    m.set_failing(false);
    let rep = c.post("/v1/workflows/start", body).await;
    assert_eq!(rep.status, StatusCode::CONFLICT, "{}", rep.body);
    assert_eq!(rep.body["code"], "run_already_advanced");
    let rid = rep.body["run_id"].as_str().expect("run_id").to_string();

    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");
    assert_eq!(cont.body["next"]["decision"]["kind"], "spawn_sub_workflows");
}

#[tokio::test]
async fn open_cancel_then_continue_answers_as_on_main_with_on_mode() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-oc-cont", "seat-1").await;
    let s = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-oc-cont"), "OC"),
        )
        .await;
    assert_eq!(s.status, StatusCode::OK);
    let rid = s.body["run_id"].as_str().expect("run_id").to_string();

    let ocan = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
        .await;
    assert_eq!(ocan.status, StatusCode::OK, "{}", ocan.body);
    assert_eq!(ocan.body["outcome"], "cancelled");

    // Same as main: `continue` finds the head, asks the cell, and answers `already_ended`.
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "already_ended");
}

#[tokio::test]
async fn other_device_finishes_unfinished_creating_start_and_becomes_owner() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let dev_a = h.client("tenant-creating", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-creating-b").await;
    let body = start_body("sample-main", Some("req-creating"), "Creating");

    // Device A's start gets 500 `instance_faulted` -> retryable 503.
    pools.desktop.fail_next_with_error(500, "instance_faulted");
    let r1 = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(r1.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r1.body);
    let hit0 = &pools.desktop.hits_on(PATH_START_ONCE)[0];
    let rid = hit0.body["run_id"].as_str().expect("run_id").to_string();
    let shash = hit0.body["start_hash"]
        .as_str()
        .expect("start_hash")
        .to_string();
    let sdev = hit0.body["start_device"]
        .as_str()
        .expect("start_device")
        .to_string();
    pools
        .desktop
        .seed_creating_start("tenant-creating", "seat-1", &rid, &shash, &sdev);

    // Device B finishes the unfinished start and becomes the owner.
    let rb = dev_b.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rb.status, StatusCode::OK, "{}", rb.body);
    assert_eq!(rb.body["run_id"], rid);
    assert_eq!(h.state.metrics.runs_started_total(), 1);

    // Device A repeating now gets 409 run_owned_by_other_device.
    let ra = dev_a.post("/v1/workflows/start", body).await;
    assert_eq!(ra.status, StatusCode::CONFLICT, "{}", ra.body);
    assert_eq!(ra.body["code"], "run_owned_by_other_device");
    assert_eq!(ra.body["run_id"], rid);
    assert!(ra.body.get("run_token").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_identical_starts_one_gateway_and_two_gateways_with_barrier() {
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();
    pools.desktop.rendezvous(2);

    let ha = Arc::new(Harness::with(Options {
        replica: Some(id.clone()),
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let hb = Arc::new(Harness::with(Options {
        replica: Some(id),
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let ca = ha.client("tenant-conc", "seat-1").await;
    let body = start_body("sample-main", Some("req-conc-two"), "Conc");

    let (ra, rb) = tokio::join!(
        async {
            let cl = Client {
                h: &ha,
                bearer: ca.bearer.clone(),
                device: ca.device.clone(),
                device_id: ca.device_id.clone(),
            };
            cl.post("/v1/workflows/start", body.clone()).await
        },
        async {
            let cl = Client {
                h: &hb,
                bearer: ca.bearer.clone(),
                device: ca.device.clone(),
                device_id: ca.device_id.clone(),
            };
            cl.post("/v1/workflows/start", body.clone()).await
        }
    );
    assert_eq!(ra.status, StatusCode::OK, "{}", ra.body);
    assert_eq!(rb.status, StatusCode::OK, "{}", rb.body);
    assert_eq!(ra.body["run_id"], rb.body["run_id"]);
    assert_eq!(pools.desktop.instances_of("tenant-conc", "seat-1"), 1);
    assert_eq!(
        ha.state.metrics.runs_started_total() + hb.state.metrics.runs_started_total(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_version_gate_only_existing_and_refusal_metric() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 85)),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-ver", "seat-1").await;

    // 1. Start on 0.1.85, flush Redis, repeat from 0.1.80 -> 200 OK, NOT counted as refused.
    let body = start_body("sample-main", Some("req-ver-known"), "Known");
    let first = c
        .post_with_headers(
            "/v1/workflows/start",
            body.clone(),
            &[
                ("user-agent", "tamma-desktop/0.1.85"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .await;
    assert_eq!(first.status, StatusCode::OK);
    let rid = first.body["run_id"].as_str().expect("run_id").to_string();

    m.flush_all();
    assert_eq!(c.register().await.status, StatusCode::CREATED);
    let rep = c
        .post_with_headers(
            "/v1/workflows/start",
            body,
            &[
                ("user-agent", "tamma-desktop/0.1.80"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .await;
    assert_eq!(rep.status, StatusCode::OK, "{}", rep.body);
    assert_eq!(rep.body["run_id"], rid);
    assert!(!h
        .state
        .metrics
        .render(0, 0)
        .contains("tamma_brain_client_version_total{outcome=\"refused\"} 1"));

    // 2. Unknown start from 0.1.80 -> only_existing: true -> 426, creates 0 runs, counts refused.
    let unk = c
        .post_with_headers(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-ver-unk"), "Unk"),
            &[
                ("user-agent", "tamma-desktop/0.1.80"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .await;
    assert_eq!(unk.status, StatusCode::UPGRADE_REQUIRED, "{}", unk.body);
    assert_eq!(unk.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    assert_eq!(pools.desktop.instances_of("tenant-ver", "seat-1"), 1);
    assert!(h
        .state
        .metrics
        .render(0, 0)
        .contains("tamma_brain_client_version_total{outcome=\"refused\"} 1"));
}

#[tokio::test]
async fn uncertain_outcomes_return_503_with_retry_after_and_429_stays_429() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-unc", "seat-1").await;
    let body = start_body("sample-main", Some("req-unc"), "Unc");

    // 500, missing repeated, both 503 flow reasons, undecodable 200, truncated 404/409 -> 503.
    pools.desktop.fail_next_with(500);
    let r = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body["retry_after_ms"].as_u64().is_some());

    pools.desktop.omit_repeated_next_start();
    let r = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body["retry_after_ms"].as_u64().is_some());

    for reason in ["not_in_store", "no_valid_version"] {
        pools
            .desktop
            .fail_next_with_body(503, json!({"error": "flow_unavailable", "reason": reason}));
        let r = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{reason}");
        assert!(r.body["retry_after_ms"].as_u64().is_some());
    }

    pools.desktop.fail_next_with_text(200, "bad-json".into());
    let r = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.body["retry_after_ms"].as_u64().is_some());

    for status in [404, 409] {
        pools
            .desktop
            .fail_next_with_text(status, "{\"error\":\"trunc".into());
        let r = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{status}");
        assert!(r.body["retry_after_ms"].as_u64().is_some());
    }

    // 429 stays 429.
    pools.desktop.fail_next_with(429);
    let r429 = c.post("/v1/workflows/start", body).await;
    assert_eq!(r429.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn start_hash_conflict_codes_first_wait_and_no_cid_random() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let dev1 = h.client("tenant-misc", "seat-1").await;
    let dev2 = second_device(&dev1, "dev-misc-2").await;

    // Unknown workflow -> 404, leaves no record, same id accepted next.
    let bad = dev1
        .post(
            "/v1/workflows/start",
            start_body("unknown-workflow", Some("req-bad"), "Bad"),
        )
        .await;
    assert_eq!(bad.status, StatusCode::NOT_FOUND, "{}", bad.body);
    let ok = dev1
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-bad"), "Good"),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);

    // Different body -> 409 start_request_mismatch (no run_id).
    let mis = dev1
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-bad"), "Changed"),
        )
        .await;
    assert_eq!(mis.status, StatusCode::CONFLICT, "{}", mis.body);
    assert_eq!(mis.body["code"], "start_request_mismatch");
    assert!(mis.body.get("run_id").is_none());

    // `run_context.device_id` ignored in hash -> other device gets run_owned_by_other_device.
    let mut b_req1 = start_body("desktop-requirements", Some("req-rc"), "Req");
    b_req1["run_context"] = req_ctx(&dev1.device_id);
    let sr1 = dev1.post("/v1/workflows/start", b_req1).await;
    assert_eq!(sr1.status, StatusCode::OK, "{}", sr1.body);
    let mut b_req2 = start_body("desktop-requirements", Some("req-rc"), "Req");
    b_req2["run_context"] = req_ctx(&dev2.device_id);
    let sr2 = dev2.post("/v1/workflows/start", b_req2).await;
    assert_eq!(sr2.status, StatusCode::CONFLICT, "{}", sr2.body);
    assert_eq!(sr2.body["code"], "run_owned_by_other_device");
    assert_eq!(sr2.body["run_id"], sr1.body["run_id"]);

    // First directive AwaitHuman saves head and returns 409 run_already_advanced.
    pools
        .desktop
        .start_next_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
            purpose: None,
            assumptions: None,
            wait_id: "w-1".into(),
            stage_id: "ask".into(),
            kind: HumanWaitKind::Question,
            reason_code: Some("need_input".into()),
            question: "Proceed?".into(),
            options: vec![tamma_brain_protocol::WaitOption {
                id: "yes".into(),
                label: "Yes".into(),
                approves: false,
                action_key: None,
                orchestrator: false,
            }],
            action_key: None,
            assumed: None,
            assumption_reason: None,
            expires_at_ms: None,
            questions: None,
            binds: None,
            question_fill: None,
            questions_from: None,
            reads_stages: None,
            answer_stays_local: None,
            measured_failure: None,
        }));
    let rw = dev1
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-wait-1"), "Wait"),
        )
        .await;
    assert_eq!(rw.status, StatusCode::CONFLICT, "{}", rw.body);
    assert_eq!(rw.body["code"], "run_already_advanced");
    let cont_w = dev1
        .post(
            "/v1/workflows/continue",
            json!({"run_id": rw.body["run_id"]}),
        )
        .await;
    assert_eq!(cont_w.status, StatusCode::OK, "{}", cont_w.body);
    assert_eq!(cont_w.body["next"]["decision"]["kind"], "await_human");

    // No client_request_id stays random.
    let a = dev1
        .post("/v1/workflows/start", start_body("sample-main", None, "A"))
        .await;
    let b = dev1
        .post("/v1/workflows/start", start_body("sample-main", None, "B"))
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(b.status, StatusCode::OK);
    assert_ne!(a.body["run_id"], b.body["run_id"]);
}

async fn re_register_second(authorizer: &Client<'_>, second: &Client<'_>) {
    let path = "/v1/devices/register";
    let proof = tamma_brain_core::auth::client::dpop_proof(
        &second.device,
        &second.device_id,
        "POST",
        path,
        &authorizer.bearer,
        authorizer.h.now(),
    );
    let approval = tamma_brain_core::auth::client::dpop_authorizer_proof(
        &authorizer.device,
        &authorizer.device_id,
        "POST",
        path,
        &authorizer.bearer,
        authorizer.h.now(),
        &second.device_id,
        &second.device.verifying_key(),
    );
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(path)
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", authorizer.bearer),
        )
        .header(tamma_brain_protocol::DPOP_HEADER, proof)
        .header(tamma_brain_protocol::DPOP_AUTHORIZER_HEADER, approval)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&json!({
                "device_id": second.device_id,
                "public_key": tamma_brain_core::util::b64e(second.device.verifying_key().as_bytes()),
            }))
            .expect("json"),
        ))
        .expect("req");
    let resp = authorizer.h.send(req).await;
    assert_eq!(resp.status, StatusCode::CREATED, "{}", resp.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_enforced_by_cell_after_redis_flush_refuses_old_device_on_all_routes() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let dev_a = h.client("tenant-own-flush", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-own-flush-b").await;
    let body = start_body("sample-main", Some("req-own-flush"), "Ownership");

    let s1 = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let a_token = s1.body["run_token"].clone();

    // Device B takes over via continue.
    let cont = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");

    // Empty Redis completely and re-register devices.
    m.flush_all();
    assert_eq!(dev_a.register().await.status, StatusCode::CREATED);
    re_register_second(&dev_a, &dev_b).await;

    // Device B repeats START -> succeeds with B's token (still at first step).
    let sb = dev_b.post("/v1/workflows/start", body).await;
    assert_eq!(sb.status, StatusCode::OK, "{}", sb.body);
    assert_eq!(sb.body["run_id"], rid);
    let b_token = sb.body["run_token"].clone();

    // Device A tries its old token on next-step, respond, and cancel -> all 409 token_replaced.
    let a_next = dev_a.next(&a_token, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(a_next.status, StatusCode::CONFLICT, "{}", a_next.body);
    assert_eq!(a_next.body["code"], "conflict");
    assert_eq!(a_next.body["reason"], "token_replaced");

    let a_resp = dev_a
        .post(
            "/v1/workflows/respond",
            json!({"run_token": a_token, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(a_resp.status, StatusCode::CONFLICT, "{}", a_resp.body);
    assert_eq!(a_resp.body["code"], "conflict");
    assert_eq!(a_resp.body["reason"], "token_replaced");

    let a_can = dev_a
        .post("/v1/workflows/cancel", json!({"run_token": a_token}))
        .await;
    assert_eq!(a_can.status, StatusCode::CONFLICT, "{}", a_can.body);
    assert_eq!(a_can.body["code"], "conflict");
    assert_eq!(a_can.body["reason"], "token_replaced");

    // Device B's token advances cleanly.
    let b_next = dev_b.next(&b_token, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(b_next.status, StatusCode::OK, "{}", b_next.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_start_from_a_after_redis_loss_and_b_takeover_is_refused() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let dev_a = h.client("tenant-held-takeover", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-held-takeover-b").await;
    let body = start_body("sample-main", Some("req-held-takeover"), "Takeover");

    let s1 = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();

    // Hold Device A's repeat START reply at the cell.
    let gate = pools.desktop.hold_next_request();
    let a_task = {
        let h = h.clone();
        let (bearer, device, device_id) = (
            dev_a.bearer.clone(),
            dev_a.device.clone(),
            dev_a.device_id.clone(),
        );
        let body = body.clone();
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/start", body).await
        })
    };
    gate.held().await;

    // Lose Redis, re-register devices, and let Device B take over via headless continue.
    m.flush_all();
    assert_eq!(dev_a.register().await.status, StatusCode::CREATED);
    re_register_second(&dev_a, &dev_b).await;
    let cont_b = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont_b.status, StatusCode::OK, "{}", cont_b.body);
    let head_b = h.state.idem.head(&scope).expect("head").expect("b head");

    // Release Device A's stale START reply: must be refused and must not overwrite B's head.
    gate.open();
    let a_res = a_task.await.expect("a_task");
    assert_eq!(a_res.status, StatusCode::CONFLICT, "{}", a_res.body);
    assert_eq!(a_res.body["code"], "run_owned_by_other_device");
    assert_eq!(h.state.idem.head(&scope).expect("head"), Some(head_b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_takeovers_at_once_settle_on_cell_last_owner() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    }));
    let dev_a = h.client("tenant-two-cont", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-two-cont-b").await;
    let dev_c = second_device(&dev_a, "dev-two-cont-c").await;
    let body = start_body("sample-main", Some("req-two-cont"), "TwoCont");

    let s1 = dev_a.post("/v1/workflows/start", body).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();

    // B's continue reaches the cell first and is held before writing Redis.
    let gate_b = pools.desktop.hold_next_request();
    let task_b = {
        let h = h.clone();
        let (bearer, device, device_id) = (
            dev_b.bearer.clone(),
            dev_b.device.clone(),
            dev_b.device_id.clone(),
        );
        let rid = rid.clone();
        tokio::spawn(async move {
            let cl = Client {
                h: &h,
                bearer,
                device,
                device_id,
            };
            cl.post("/v1/workflows/continue", json!({"run_id": rid}))
                .await
        })
    };
    gate_b.held().await;

    // C's continue runs second at the cell (gets higher owner_since) and commits Redis first.
    let res_c = dev_c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(res_c.status, StatusCode::OK, "{}", res_c.body);
    let head_c = h.state.idem.head(&scope).expect("head").expect("c head");

    // Now B's reply arrives at Redis: older owner_since is rejected (409 token_replaced),
    // Redis stays on C, and C can advance.
    gate_b.open();
    let res_b = task_b.await.expect("task_b");
    assert_eq!(res_b.status, StatusCode::CONFLICT, "{}", res_b.body);
    assert_eq!(res_b.body["code"], "conflict");
    assert_eq!(res_b.body["reason"], "token_replaced");
    assert_eq!(h.state.idem.head(&scope).expect("head"), Some(head_c));

    let adv_c = dev_c
        .next(
            &res_c.body["next"]["run_token"],
            1,
            "plan",
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(adv_c.status, StatusCode::OK, "{}", adv_c.body);
}

#[tokio::test]
async fn continue_answer_lost_then_start_by_both_devices() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let dev_a = h.client("tenant-cont-lost", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-cont-lost-b").await;
    let body = start_body("sample-main", Some("req-cont-lost"), "ContLost");

    let s1 = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();

    // B calls continue and drops the answer.
    let cont_b = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont_b.status, StatusCode::OK, "{}", cont_b.body);

    // A repeats START -> 409 run_owned_by_other_device.
    let rep_a = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep_a.status, StatusCode::CONFLICT, "{}", rep_a.body);
    assert_eq!(rep_a.body["code"], "run_owned_by_other_device");

    // B repeats START -> 200 with a usable token at step 1.
    let rep_b = dev_b.post("/v1/workflows/start", body).await;
    assert_eq!(rep_b.status, StatusCode::OK, "{}", rep_b.body);
    assert_eq!(rep_b.body["run_id"], rid);
    let adv_b = dev_b
        .next(&rep_b.body["run_token"], 1, "plan", receipt(&["plan"]))
        .await;
    assert_eq!(adv_b.status, StatusCode::OK, "{}", adv_b.body);
}

#[tokio::test]
async fn unreadable_head_in_store_returns_503_not_404() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-corrupt", "seat-1").await;
    let s1 = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-corrupt"), "Corrupt"),
        )
        .await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();

    // Corrupt the stored head token.
    let owner = tamma_brain_core::store::RunOwner {
        tenant: "tenant-corrupt",
        seat: "seat-1",
        root_scope: scope,
        is_root: true,
    };
    let _ = idem
        .head_commit_batch(owner, u64::MAX - 1, &[(scope, "not-a-valid-sealed-token")])
        .expect("corrupt write");

    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(
        cont.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "unreadable head must return 503, not 404: {}",
        cont.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_cell_database_returns_final_answers_for_all_routes() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-empty-db", "seat-1").await;
    let body = start_body("sample-main", Some("req-empty-db"), "EmptyDB");
    let s1 = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();
    let tok = s1.body["run_token"].clone();

    // Wipe the cell database completely.
    pools.desktop.clear_database();

    // 1. With Redis entries still present:
    // - next-step -> 404 unknown_instance (final for Desktop 0.1.79)
    let r_next = c.next(&tok, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(r_next.status, StatusCode::NOT_FOUND, "{}", r_next.body);
    assert_eq!(r_next.body["code"], "unknown_instance");

    // - respond -> 404 unknown_instance
    let r_resp = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": tok, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(r_resp.status, StatusCode::NOT_FOUND, "{}", r_resp.body);
    assert_eq!(r_resp.body["code"], "unknown_instance");

    // - events -> 404 unknown_instance
    let r_ev = c
        .post(
            "/v1/workflows/events",
            json!({"run_token": tok, "after_seq": 0}),
        )
        .await;
    assert_eq!(r_ev.status, StatusCode::NOT_FOUND, "{}", r_ev.body);
    assert_eq!(r_ev.body["code"], "unknown_instance");

    // - cancel -> 404 unknown_instance
    let r_can = c
        .post("/v1/workflows/cancel", json!({"run_token": tok}))
        .await;
    assert_eq!(r_can.status, StatusCode::NOT_FOUND, "{}", r_can.body);
    assert_eq!(r_can.body["code"], "unknown_instance");

    // - continue -> 404 unknown_instance (also drops stale head)
    let r_cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(r_cont.status, StatusCode::NOT_FOUND, "{}", r_cont.body);
    assert_eq!(r_cont.body["code"], "unknown_instance");

    // 2. With Redis entries gone too:
    m.flush_all();
    assert_eq!(c.register().await.status, StatusCode::CREATED);

    for (name, res) in [
        (
            "next-step",
            c.next(&tok, 1, "plan", receipt(&["plan"])).await,
        ),
        (
            "respond",
            c.post(
                "/v1/workflows/respond",
                json!({"run_token": tok, "resume_state": "interrupted"}),
            )
            .await,
        ),
        (
            "events",
            c.post(
                "/v1/workflows/events",
                json!({"run_token": tok, "after_seq": 0}),
            )
            .await,
        ),
        (
            "cancel",
            c.post("/v1/workflows/cancel", json!({"run_token": tok}))
                .await,
        ),
        (
            "continue",
            c.post("/v1/workflows/continue", json!({"run_id": rid}))
                .await,
        ),
    ] {
        assert_eq!(
            res.status,
            StatusCode::NOT_FOUND,
            "{name} after redis flush: {}",
            res.body
        );
        assert_eq!(res.body["code"], "unknown_instance", "{name}");
    }

    // - repeated START against empty cell DB starts a fresh run (200 OK, never 503).
    let r_start = c.post("/v1/workflows/start", body).await;
    assert_eq!(r_start.status, StatusCode::OK, "{}", r_start.body);
    assert_eq!(r_start.body["run_id"], rid);
}

#[tokio::test]
async fn child_progress_causes_run_already_advanced_on_repeat_start() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let c = h.client("tenant-child-prog", "seat-1").await;
    pools
        .desktop
        .start_next_with(InternalCellDecision::SpawnSubWorkflows {
            stage_id: "fan".into(),
            await_all: true,
            children: vec![InternalChildSpawn {
                elsa_instance_id: "placeholder-child".into(),
                bookmark_token: "placeholder-bm".into(),
                workflow_id: "desktop-coding".into(),
                role: Role::Developer,
                step: InternalStep {
                    stage_id: "plan".into(),
                    role: Role::Developer,
                    recommended_tier: ModelTier::Balanced,
                    brief: "Child step".into(),
                    acceptance_checks: vec!["done".into()],
                    exact_calls: vec![],
                    max_retries: 2,
                    output_schema: None,
                    review_vote: None,
                    labels: None,
                    reads_stages: None,
                    extras: Default::default(),
                },
                target: None,
                inputs: None,
                reads_stages: None,
            }],
            child_states: None,
            for_each: None,
            output: None,
            count_targets: None,
        });
    let body = start_body("sample-main", Some("req-child-prog"), "ChildProg");
    let s1 = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::CONFLICT, "{}", s1.body);
    assert_eq!(s1.body["code"], "run_already_advanced");
    let rid = s1.body["run_id"].as_str().expect("run_id").to_string();

    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    let child_tok = cont.body["next"]["decision"]["body"]["children"][0]["child_run_token"].clone();
    let child_adv = c.next(&child_tok, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(child_adv.status, StatusCode::OK, "{}", child_adv.body);

    // Repeat START after child progressed -> 409 run_already_advanced (cell returns conflict directly).
    let rep = c.post("/v1/workflows/start", body).await;
    assert_eq!(rep.status, StatusCode::CONFLICT, "{}", rep.body);
    assert_eq!(rep.body["code"], "run_already_advanced");
}

/// Real-cell contract cases for `start-once` and cell-enforced ownership.
/// Invoked by `tests/cell-contract/run.sh` when the cell exposes `/workflows/start-once`.
#[tokio::test]
#[ignore = "requires the two compose cells"]
async fn real_cell_start_once() {
    use std::env::var;
    use tamma_brain_core::cells::{CellDirectory, CellServiceKey};
    use tamma_brain_core::util::b64d;
    use tamma_brain_protocol::admin::AdminRegisterCellRequest;
    use tamma_brain_server::backend::{build_cell_http_client, ElsaCellSettings};

    let desktop_url = var("DESKTOP_CELL_URL").expect("DESKTOP_CELL_URL");
    let desktop_key = CellServiceKey::new(
        &b64d(&var("CELL_KEY_DESKTOP").expect("CELL_KEY_DESKTOP")).expect("base64url key"),
    )
    .expect("valid key");
    let directory = Arc::new(CellDirectory::default());
    directory
        .register_cell(&AdminRegisterCellRequest {
            pool: CellPool::Desktop,
            cell_id: "desktop-cell-1".into(),
            base_url: desktop_url,
            region: "local".into(),
            weight: 100,
            max_tenants: 0,
        })
        .expect("register");
    let http = build_cell_http_client(Duration::from_secs(2), Duration::from_secs(15), true)
        .expect("http");
    let mut settings = ElsaCellSettings::new(http);
    settings.desktop_key = Some(desktop_key);

    let m = MockRedis::start().expect("mock redis");
    let h = Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        cells: directory,
        cell_settings: Some(settings),
        live_clock: true,
        stable_starts: stable_desktop(),
        ..Options::default()
    });
    let tenant = format!("tenant-real-ss-{}", uuid::Uuid::new_v4());
    let dev_a = h.client(&tenant, "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-real-ss-b").await;
    let cid = format!("real-ss-{}", uuid::Uuid::new_v4());
    let body = start_body("desktop-triage", Some(&cid), "Real cell start-once probe");

    // 1. First start + repeat -> same run_id; 503 is a failure, never a skip.
    let first = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let rid = first.body["run_id"].as_str().expect("run_id").to_string();
    let a_token = first.body["run_token"].clone();

    let rep = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep.status, StatusCode::OK, "{}", rep.body);
    assert_eq!(rep.body["run_id"], rid);

    // 2. Different body -> 409 start_request_mismatch.
    let mis = dev_a
        .post(
            "/v1/workflows/start",
            start_body("desktop-triage", Some(&cid), "Different title"),
        )
        .await;
    assert_eq!(mis.status, StatusCode::CONFLICT, "{}", mis.body);
    assert_eq!(mis.body["code"], "start_request_mismatch");

    // 3. Other device -> 409 run_owned_by_other_device; continue takes over even after Redis loss.
    let other = dev_b.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.body);
    assert_eq!(other.body["code"], "run_owned_by_other_device");
    assert_eq!(other.body["run_id"], rid);

    m.flush_all();
    assert_eq!(dev_a.register().await.status, StatusCode::CREATED);
    re_register_second(&dev_a, &dev_b).await;

    let cont = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");

    // 4. First device's repeat START and old token are refused after takeover + Redis loss.
    let after_cont = dev_a.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(
        after_cont.status,
        StatusCode::CONFLICT,
        "{}",
        after_cont.body
    );
    assert_eq!(after_cont.body["code"], "run_owned_by_other_device");

    let old_next = dev_a
        .next(&a_token, 1, "triage.mark", receipt(&["triage.mark"]))
        .await;
    assert_eq!(old_next.status, StatusCode::CONFLICT, "{}", old_next.body);
    assert_eq!(old_next.body["code"], "conflict");
    assert_eq!(old_next.body["reason"], "token_replaced");

    // 5. Device B can repeat START (lost continue answer) and cancel.
    let rep_b = dev_b.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep_b.status, StatusCode::OK, "{}", rep_b.body);
    assert_eq!(rep_b.body["run_id"], rid);

    let can = dev_b
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": rep_b.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK, "{}", can.body);

    let after_can = dev_b.post("/v1/workflows/start", body).await;
    assert_eq!(after_can.status, StatusCode::CONFLICT, "{}", after_can.body);
    assert_eq!(after_can.body["code"], "instance_finished");

    // 6. Seat erase removes the run and refuses further starts.
    let erased = h
        .admin(
            axum::http::Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": tenant, "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
}
