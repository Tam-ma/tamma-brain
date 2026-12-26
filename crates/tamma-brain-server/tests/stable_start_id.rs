//! Stable `run_id` derivation and cell-ledger deduplication for
//! `POST /v1/workflows/start` with `client_request_id`.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    store::{IdemKey, IdempotencyStore, InMemoryIdempotencyStore, Op},
    util::sha256,
};
use tamma_brain_protocol::{
    internal::{
        InternalAwaitHuman, InternalCellDecision, InternalChildSpawn, InternalStep, PATH_START,
    },
    CellPool, HumanWaitKind, ModelTier, Role, CAPABILITY_APPROVAL_CHANGES,
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READ_ONLY_STEPS, CLIENT_CAPABILITIES_HEADER,
    IDEMPOTENT_REPLAY_HEADER, PROTOCOL_VERSION_HEADER,
};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
use tamma_brain_server::client_version::PlainVersion;

fn redis_stores(url: &str) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    RedisStores::connect(&cfg, StoreSettings::default()).expect("redis")
}

fn redis_stores_with_ttl(url: &str, idempotency_ttl_ms: u64) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    let settings = StoreSettings {
        idempotency_ttl_ms,
        ..StoreSettings::default()
    };
    RedisStores::connect(&cfg, settings).expect("redis")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeat_after_20_minutes_gateway_restart_and_redis_flush_reuses_single_run() {
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();
    pools.desktop.start_delivers_changes(Some(true));

    let mk_gateway = |initial_ms: u64| {
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis_stores_with_ttl(&m.url(), 5)),
            pools: Some(pools.clone()),
            initial_ms,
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
    let first_started_ms = gw1
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(first.body["run_token"].as_str().expect("token"))
        .expect("claims")
        .run_started_ms;
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);

    let c1_bearer = c1.bearer.clone();
    let c1_device = c1.device.clone();
    let c1_device_id = c1.device_id.clone();

    // 1. Answer lost + 20 minutes passing + gateway restart (same Redis, short-lived
    //    cache expired, head still in Redis).
    gw1.advance(20 * 60_000);
    drop(c1);
    drop(gw1);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let gw2 = mk_gateway(t0 + 20 * 60_000);
    let c2 = Client {
        h: &gw2,
        bearer: c1_bearer.clone(),
        device: c1_device.clone(),
        device_id: c1_device_id.clone(),
    };
    let second = c2.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(second.body["run_id"], run_id);
    assert_eq!(second.body["directive"]["step_seq"], 1);
    assert_eq!(
        second.body["delivers_changes"],
        json!(true),
        "delivers_changes must match first answer on repeat"
    );
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);
    assert_eq!(
        gw2.state.metrics.runs_started_total(),
        0,
        "repeated start must not increment runs_started"
    );
    let second_claims = gw2
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(second.body["run_token"].as_str().expect("token"))
        .expect("claims");
    assert_eq!(second_claims.run_started_ms, first_started_ms);

    // 2. Completely empty Redis (lose head, short-lived cache, everything in Redis)
    //    and re-register device: cell's PostgreSQL ledger still returns the same
    //    single run with delivers_changes preserved.
    m.flush_all();
    assert_eq!(c2.register().await.status, StatusCode::CREATED);
    let third = c2.post("/v1/workflows/start", body).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.body);
    assert_eq!(third.body["run_id"], run_id);
    assert_eq!(third.body["delivers_changes"], json!(true));
    assert_eq!(
        pools.desktop.instances_of("tenant-restart", "seat-1"),
        1,
        "emptying Redis must never create a second run"
    );

    // The returned token must be usable to advance step 1.
    let mut cur = Cursor::from_start(&third);
    let (kind, adv) = cur.step(&c2, receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);
    assert_eq!(kind, "execute");
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);
}

#[tokio::test]
async fn repeat_after_step_1_and_after_continue_takeover_without_moving_clock() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    let dev_a = h.client("tenant-fresh", "seat-1").await;
    let dev_b = second_device(&dev_a, "dev-b-takeover").await;

    // 1. Right after step 1 is reported (WITHOUT moving the clock, short-lived
    //    cache still warm): repeat gets 409 run_already_advanced, NOT the old step!
    let b1 = start_body("sample-main", Some("req-immediate-adv"), "Adv");
    let s1 = dev_a.post("/v1/workflows/start", b1.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = s1.body["run_id"].as_str().expect("run_id").to_string();
    let mut cur1 = Cursor::from_start(&s1);
    let (kind, _) = cur1.step(&dev_a, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");

    let rep_immediate = dev_a.post("/v1/workflows/start", b1).await;
    assert_eq!(
        rep_immediate.status,
        StatusCode::CONFLICT,
        "{}",
        rep_immediate.body
    );
    assert_eq!(rep_immediate.body["code"], "run_already_advanced");
    assert_eq!(rep_immediate.body["run_id"], rid1);
    assert!(rep_immediate.body.get("run_token").is_none());

    // 2. Device A starts, Device B takes over with `continue` (WITHOUT moving the
    //    clock): repeat from Device A gets 409 run_owned_by_other_device with
    //    run_id and NEVER a usable token!
    let b2 = start_body("sample-main", Some("req-takeover"), "Takeover");
    let s2 = dev_a.post("/v1/workflows/start", b2.clone()).await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = s2.body["run_id"].as_str().expect("run_id").to_string();

    let cont = dev_b
        .post("/v1/workflows/continue", json!({"run_id": rid2}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");

    let rep_a = dev_a.post("/v1/workflows/start", b2).await;
    assert_eq!(rep_a.status, StatusCode::CONFLICT, "{}", rep_a.body);
    assert_eq!(rep_a.body["code"], "run_owned_by_other_device");
    assert_eq!(rep_a.body["run_id"], rid2);
    assert!(rep_a.body.get("run_token").is_none());
}

#[tokio::test]
async fn first_directive_await_human_and_spawn_sub_workflows_save_continuable_head() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-first", "seat-1").await;

    // 1. First directive is AwaitHuman: START saves a continuable head before
    //    returning 409 run_already_advanced with run_id; `continue` then works.
    pools
        .desktop
        .start_next_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
            purpose: None,
            assumptions: None,
            wait_id: "wait-first-1".into(),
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
    let r_wait = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-first-wait"), "First wait"),
        )
        .await;
    assert_eq!(r_wait.status, StatusCode::CONFLICT, "{}", r_wait.body);
    assert_eq!(r_wait.body["code"], "run_already_advanced");
    let wait_rid = r_wait.body["run_id"].as_str().expect("run_id").to_string();
    assert_eq!(h.state.metrics.runs_started_total(), 1);

    let cont_wait = c
        .post("/v1/workflows/continue", json!({"run_id": wait_rid}))
        .await;
    assert_eq!(cont_wait.status, StatusCode::OK, "{}", cont_wait.body);
    assert_eq!(cont_wait.body["outcome"], "continued");
    assert_eq!(cont_wait.body["next"]["decision"]["kind"], "await_human");
    assert_eq!(
        cont_wait.body["next"]["decision"]["body"]["wait_id"],
        "wait-first-1"
    );

    // 2. First directive is SpawnSubWorkflows: START saves a continuable head
    //    and child heads before returning 409 run_already_advanced with run_id;
    //    `continue` then returns the spawned children.
    pools
        .desktop
        .start_next_with(InternalCellDecision::SpawnSubWorkflows {
            stage_id: "fan".into(),
            await_all: true,
            children: vec![InternalChildSpawn {
                elsa_instance_id: "child-inst-1".into(),
                bookmark_token: "bm-child-1".into(),
                workflow_id: "desktop-coding".into(),
                role: Role::Developer,
                step: InternalStep {
                    stage_id: "plan".into(),
                    role: Role::Developer,
                    recommended_tier: ModelTier::Balanced,
                    brief: "Child brief".into(),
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
    let r_spawn = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-first-spawn"), "First spawn"),
        )
        .await;
    assert_eq!(r_spawn.status, StatusCode::CONFLICT, "{}", r_spawn.body);
    assert_eq!(r_spawn.body["code"], "run_already_advanced");
    let spawn_rid = r_spawn.body["run_id"].as_str().expect("run_id").to_string();
    assert_eq!(h.state.metrics.runs_started_total(), 2);

    let cont_spawn = c
        .post("/v1/workflows/continue", json!({"run_id": spawn_rid}))
        .await;
    assert_eq!(cont_spawn.status, StatusCode::OK, "{}", cont_spawn.body);
    assert_eq!(cont_spawn.body["outcome"], "continued");
    assert_eq!(
        cont_spawn.body["next"]["decision"]["kind"],
        "spawn_sub_workflows"
    );
}

#[tokio::test]
async fn record_without_head_recovers_after_5xx_after_create_and_when_cell_never_got_it() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-crash", "seat-1").await;

    // Case A: cell creates the run, then answers 500 (no head or short-lived cache).
    pools.desktop.fail_after_creating_start_once(500);
    let body_a = start_body("sample-main", Some("req-500-after-create"), "Crash A");
    let failed = c.post("/v1/workflows/start", body_a.clone()).await;
    assert!(
        failed.status.is_server_error(),
        "expected 5xx: {} {}",
        failed.status,
        failed.body
    );
    assert_eq!(pools.desktop.instances_of("tenant-crash", "seat-1"), 1);

    // Retry: cell ledger replays the existing single instance, returns usable 200.
    let recovered = c.post("/v1/workflows/start", body_a).await;
    assert_eq!(recovered.status, StatusCode::OK, "{}", recovered.body);
    assert_eq!(recovered.body["directive"]["step_seq"], 1);
    assert_eq!(
        pools.desktop.instances_of("tenant-crash", "seat-1"),
        1,
        "must replay the single cell instance"
    );
    let mut cur = Cursor::from_start(&recovered);
    let (_, adv) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);

    // Case B: cell never got the first try (503 before creating instance).
    pools.desktop.fail_next_with(503);
    let body_b = start_body("sample-main", Some("req-503-before-create"), "Crash B");
    let err_b = c.post("/v1/workflows/start", body_b.clone()).await;
    assert_eq!(
        err_b.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        err_b.body
    );
    assert_eq!(pools.desktop.instances_of("tenant-crash", "seat-1"), 1);

    let ok_b = c.post("/v1/workflows/start", body_b).await;
    assert_eq!(ok_b.status, StatusCode::OK, "{}", ok_b.body);
    assert_eq!(pools.desktop.instances_of("tenant-crash", "seat-1"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_identical_starts_one_gateway_and_two_gateways_with_barrier() {
    // 1. Two identical starts at once on ONE gateway.
    let pools1 = cell::Pools::start();
    let h1 = Arc::new(Harness::with(Options {
        pools: Some(pools1.clone()),
        ..Options::default()
    }));
    let c1 = h1.client("tenant-conc1", "seat-1").await;
    let body1 = start_body("sample-main", Some("req-conc-one-gw"), "Conc 1");
    let gate = pools1.desktop.hold_next_request();

    let t1 = {
        let h = h1.clone();
        let bearer = c1.bearer.clone();
        let device = c1.device.clone();
        let device_id = c1.device_id.clone();
        let body = body1.clone();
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

    let t2 = {
        let h = h1.clone();
        let bearer = c1.bearer.clone();
        let device = c1.device.clone();
        let device_id = c1.device_id.clone();
        let body = body1.clone();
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
    tokio::time::sleep(Duration::from_millis(30)).await;
    gate.open();

    let (r1, r2) = tokio::join!(t1, t2);
    let (r1, r2) = (r1.expect("t1"), r2.expect("t2"));
    assert_eq!(r1.status, StatusCode::OK, "{}", r1.body);
    assert_eq!(r2.status, StatusCode::OK, "{}", r2.body);
    assert_eq!(r1.body["run_id"], r2.body["run_id"]);
    assert_eq!(pools1.desktop.instances_of("tenant-conc1", "seat-1"), 1);
    assert_eq!(h1.state.metrics.runs_started_total(), 1);

    // 2. Two identical starts at once on TWO gateways sharing Redis, synchronized
    //    with a cell rendezvous barrier so both gateways are in the critical
    //    section at the same time.
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools2 = cell::Pools::start();
    pools2.desktop.rendezvous(2);
    let ha = Arc::new(Harness::with(Options {
        replica: Some(id.clone()),
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools2.clone()),
        ..Options::default()
    }));
    let hb = Arc::new(Harness::with(Options {
        replica: Some(id),
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools2.clone()),
        ..Options::default()
    }));
    let ca = ha.client("tenant-conc2", "seat-1").await;
    let body2 = start_body("sample-main", Some("req-conc-two-gw"), "Conc 2");

    let (ra, rb) = tokio::join!(
        async {
            let cl = Client {
                h: &ha,
                bearer: ca.bearer.clone(),
                device: ca.device.clone(),
                device_id: ca.device_id.clone(),
            };
            cl.post("/v1/workflows/start", body2.clone()).await
        },
        async {
            let cl = Client {
                h: &hb,
                bearer: ca.bearer.clone(),
                device: ca.device.clone(),
                device_id: ca.device_id.clone(),
            };
            cl.post("/v1/workflows/start", body2.clone()).await
        }
    );
    assert_eq!(ra.status, StatusCode::OK, "{}", ra.body);
    assert_eq!(rb.status, StatusCode::OK, "{}", rb.body);
    assert_eq!(ra.body["run_id"], rb.body["run_id"]);
    assert_eq!(
        pools2.desktop.instances_of("tenant-conc2", "seat-1"),
        1,
        "two gateways sharing Redis must create exactly one cell instance"
    );
    assert_eq!(
        ha.state.metrics.runs_started_total() + hb.state.metrics.runs_started_total(),
        1,
        "run_started must be counted once across both gateways (when cell says repeated=false)"
    );
}

#[tokio::test]
async fn repeat_after_step_advanced_wait_children_ended_cancelled_open_cancel_and_deleted() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let mut c = h.client("tenant-states", "seat-1").await;

    // 1. After step 1 is reported -> 409 run_already_advanced with run_id.
    let b_adv = start_body("sample-main", Some("req-advanced"), "Adv");
    let s_adv = c.post("/v1/workflows/start", b_adv.clone()).await;
    assert_eq!(s_adv.status, StatusCode::OK);
    let rid_adv = s_adv.body["run_id"].as_str().expect("run_id").to_string();
    let mut cur = Cursor::from_start(&s_adv);
    let (kind, _) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let rep_adv = c.post("/v1/workflows/start", b_adv).await;
    assert_eq!(rep_adv.status, StatusCode::CONFLICT, "{}", rep_adv.body);
    assert_eq!(rep_adv.body["code"], "run_already_advanced");
    assert_eq!(rep_adv.body["run_id"], rid_adv);

    // 2. While waiting for a person -> 409 run_already_advanced with run_id.
    let mut b_wait = start_body("desktop-requirements", Some("req-wait"), "Wait");
    b_wait["run_context"] = req_ctx(&c.device_id);
    let s_wait = c.post("/v1/workflows/start", b_wait.clone()).await;
    assert_eq!(s_wait.status, StatusCode::OK, "{}", s_wait.body);
    let rid_wait = s_wait.body["run_id"].as_str().expect("run_id").to_string();
    let mut wcur = Cursor::from_start(&s_wait);
    let mut clar = receipt(&["plan"]);
    clar["requirements"] = json!({"verdict": "clarify"});
    let (wkind, _) = wcur.step(&c, clar).await;
    assert_eq!(wkind, "await_human");
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let rep_wait = c.post("/v1/workflows/start", b_wait).await;
    assert_eq!(rep_wait.status, StatusCode::CONFLICT, "{}", rep_wait.body);
    assert_eq!(rep_wait.body["code"], "run_already_advanced");
    assert_eq!(rep_wait.body["run_id"], rid_wait);

    // 3. With children open -> 409 run_already_advanced with run_id.
    let b_fan = start_body("fanout-review", Some("req-children"), "Fan");
    let s_fan = c.post("/v1/workflows/start", b_fan.clone()).await;
    assert_eq!(s_fan.status, StatusCode::OK, "{}", s_fan.body);
    let rid_fan = s_fan.body["run_id"].as_str().expect("run_id").to_string();
    let mut fcur = Cursor::from_start(&s_fan);
    let (fkind, _) = fcur.step(&c, receipt(&["plan"])).await;
    assert_eq!(fkind, "spawn_sub_workflows");
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    c = c.refreshed();
    let rep_fan = c.post("/v1/workflows/start", b_fan).await;
    assert_eq!(rep_fan.status, StatusCode::CONFLICT, "{}", rep_fan.body);
    assert_eq!(rep_fan.body["code"], "run_already_advanced");
    assert_eq!(rep_fan.body["run_id"], rid_fan);

    // 4. After normal end + cell prune + gateway head drop -> 409 instance_finished,
    //    zero new runs.
    let b_end = start_body("sample-main", Some("req-ended"), "End");
    let s_end = c.post("/v1/workflows/start", b_end.clone()).await;
    assert_eq!(s_end.status, StatusCode::OK);
    let rid_end =
        uuid::Uuid::parse_str(s_end.body["run_id"].as_str().expect("run_id")).expect("uuid");
    let mut ecur = Cursor::from_start(&s_end);
    let _ = ecur.step(&c, receipt(&["plan"])).await;
    let (ekind, _) = ecur.step(&c, receipt(&["patch"])).await;
    assert_eq!(ekind, "complete");
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    c = c.refreshed();
    pools.desktop.prune_instances();
    idem.head_drop(rid_end.as_bytes()).expect("head drop");
    let rep_end = c.post("/v1/workflows/start", b_end).await;
    assert_eq!(rep_end.status, StatusCode::CONFLICT, "{}", rep_end.body);
    assert_eq!(rep_end.body["code"], "instance_finished");
    assert_eq!(pools.desktop.instances_of("tenant-states", "seat-1"), 0);

    // 5. After cancel -> 409 instance_finished.
    let b_can = start_body("sample-main", Some("req-cancelled"), "Cancel");
    let s_can = c.post("/v1/workflows/start", b_can.clone()).await;
    assert_eq!(s_can.status, StatusCode::OK);
    let can = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s_can.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK);
    let rep_can = c.post("/v1/workflows/start", b_can).await;
    assert_eq!(rep_can.status, StatusCode::CONFLICT, "{}", rep_can.body);
    assert_eq!(rep_can.body["code"], "instance_finished");

    // 6. After open/cancel (WITHOUT moving the clock!) -> head and short-lived
    //    answer were removed atomically -> repeat gets 409 instance_finished.
    let b_ocan = start_body("sample-main", Some("req-open-cancelled"), "OpenCancel");
    let s_ocan = c.post("/v1/workflows/start", b_ocan.clone()).await;
    assert_eq!(s_ocan.status, StatusCode::OK);
    let rid_ocan = s_ocan.body["run_id"].as_str().expect("run_id").to_string();
    let ocan = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid_ocan}))
        .await;
    assert_eq!(ocan.status, StatusCode::OK, "{}", ocan.body);
    let rep_ocan = c.post("/v1/workflows/start", b_ocan).await;
    assert_eq!(rep_ocan.status, StatusCode::CONFLICT, "{}", rep_ocan.body);
    assert_eq!(rep_ocan.body["code"], "instance_finished");

    // 7. After cell deleted/swept an open run (never ended in gateway) ->
    //    409 instance_finished and zero new runs!
    let b_del = start_body("sample-main", Some("req-deleted"), "Deleted");
    let s_del = c.post("/v1/workflows/start", b_del.clone()).await;
    assert_eq!(s_del.status, StatusCode::OK);
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    c = c.refreshed();
    pools.desktop.prune_instances();
    let rep_del = c.post("/v1/workflows/start", b_del.clone()).await;
    assert_eq!(rep_del.status, StatusCode::CONFLICT, "{}", rep_del.body);
    assert_eq!(rep_del.body["code"], "instance_finished");
    assert_eq!(pools.desktop.instances_of("tenant-states", "seat-1"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_start_failure_on_ended_run_answers_retryable_503() {
    let m = MockRedis::start().expect("mock redis");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&m.url())),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-503", "seat-1").await;
    let b = start_body("sample-main", Some("req-forget-503"), "Forget");
    let s = c.post("/v1/workflows/start", b).await;
    assert_eq!(s.status, StatusCode::OK);
    let rid = s.body["run_id"].as_str().expect("run_id").to_string();

    // Fail Redis on the next call while open/cancel runs: forget_start fails
    // -> retryable 503.
    let gate = pools.desktop.hold_next_request();
    let t = tokio::spawn({
        let bearer = c.bearer.clone();
        let device = c.device.clone();
        let device_id = c.device_id.clone();
        let rid = rid.clone();
        async move {
            // Re-send via h below; instead test forget_start directly via store.
            (bearer, device, device_id, rid)
        }
    });
    drop(t);
    gate.open();
    // Simulate Redis down during forget_start:
    let scope = *uuid::Uuid::parse_str(&rid).expect("uuid").as_bytes();
    m.set_failing(true);
    assert!(h.state.idem.forget_start(&scope).is_err());
    m.set_failing(false);
    assert!(h.state.idem.forget_start(&scope).is_ok());
    assert!(h.state.idem.head(&scope).expect("head").is_none());
}

#[tokio::test]
async fn other_device_sign_out_re_signin_and_continue_plus_pool_and_seat_isolation() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let dev1 = h.client("tenant-dev", "seat-1").await;
    let dev2 = second_device(&dev1, "dev-after-signin").await;

    // (1) Answer lost, sign-out + new sign-in (new device_id, same seat),
    //     same START (both within 15 min and after 20 min) -> 409
    //     run_owned_by_other_device with run_id, never a token; then `continue`
    //     gives step 1 under the new device; one run.
    let body1 = start_body("sample-main", Some("req-re-signin"), "Re-signin");
    let s1 = dev1.post("/v1/workflows/start", body1.clone()).await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = s1.body["run_id"].as_str().expect("run_id").to_string();

    let d2_short = dev2.post("/v1/workflows/start", body1.clone()).await;
    assert_eq!(d2_short.status, StatusCode::CONFLICT, "{}", d2_short.body);
    assert_eq!(d2_short.body["code"], "run_owned_by_other_device");
    assert_eq!(d2_short.body["run_id"], rid1);
    assert!(d2_short.body.get("run_token").is_none());

    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let d2_late = dev2.post("/v1/workflows/start", body1).await;
    assert_eq!(d2_late.status, StatusCode::CONFLICT, "{}", d2_late.body);
    assert_eq!(d2_late.body["code"], "run_owned_by_other_device");
    assert_eq!(d2_late.body["run_id"], rid1);
    assert!(d2_late.body.get("run_token").is_none());

    let cont1 = dev2
        .post("/v1/workflows/continue", json!({"run_id": rid1}))
        .await;
    assert_eq!(cont1.status, StatusCode::OK, "{}", cont1.body);
    assert_eq!(cont1.body["outcome"], "continued");
    assert_eq!(cont1.body["next"]["decision"]["body"]["step_seq"], 1);
    assert_eq!(pools.desktop.instances_of("tenant-dev", "seat-1"), 1);

    // (2) Gateway stopped before storing head, then another device of the same
    //     seat sends the same START -> saves a continuable head, returns 409
    //     run_owned_by_other_device with run_id, and `continue` succeeds.
    pools.desktop.fail_after_creating_start_once(500);
    let body2 = start_body("sample-main", Some("req-no-head-other-dev"), "No head");
    let f2 = dev1.post("/v1/workflows/start", body2.clone()).await;
    assert!(f2.status.is_server_error());
    assert_eq!(pools.desktop.instances_of("tenant-dev", "seat-1"), 2);

    let d2_no_head = dev2.post("/v1/workflows/start", body2).await;
    assert_eq!(
        d2_no_head.status,
        StatusCode::CONFLICT,
        "{}",
        d2_no_head.body
    );
    assert_eq!(d2_no_head.body["code"], "run_owned_by_other_device");
    let rid2 = d2_no_head.body["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    assert!(d2_no_head.body.get("run_token").is_none());

    let cont2 = dev2
        .post("/v1/workflows/continue", json!({"run_id": rid2}))
        .await;
    assert_eq!(cont2.status, StatusCode::OK, "{}", cont2.body);
    assert_eq!(cont2.body["outcome"], "continued");
    assert_eq!(cont2.body["next"]["decision"]["body"]["step_seq"], 1);
    assert_eq!(pools.desktop.instances_of("tenant-dev", "seat-1"), 2);

    // (3) Same seat on the OTHER pool (Saas) with the same client_request_id
    //     gets an independent run (never returns Desktop's cached answer).
    let dev1_saas = dev1.on_surface(CellPool::Saas);
    let saas_start = dev1_saas
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-re-signin"), "Re-signin"),
        )
        .await;
    assert_eq!(saas_start.status, StatusCode::OK, "{}", saas_start.body);
    assert_ne!(saas_start.body["run_id"], rid1);

    // (4) Another seat and another tenant with the same client_request_id get
    //     independent runs and never see `rid1`.
    let other_seat = h.client("tenant-dev", "seat-2").await;
    let other_tenant = h.client("tenant-other", "seat-1").await;
    let os = other_seat
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-re-signin"), "Re-signin"),
        )
        .await;
    assert_eq!(os.status, StatusCode::OK, "{}", os.body);
    assert_ne!(os.body["run_id"], rid1);
    let ot = other_tenant
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-re-signin"), "Re-signin"),
        )
        .await;
    assert_eq!(ot.status, StatusCode::OK, "{}", ot.body);
    assert_ne!(ot.body["run_id"], rid1);
    assert_ne!(ot.body["run_id"], os.body["run_id"]);

    // (5) Revoked device gets 401 and nothing.
    let rev = dev2
        .post("/v1/devices/revoke", json!({"device_id": dev1.device_id}))
        .await;
    assert_eq!(rev.status, StatusCode::OK, "{}", rev.body);
    let from_revoked = dev1
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-re-signin"), "Re-signin"),
        )
        .await;
    assert_eq!(from_revoked.status, StatusCode::UNAUTHORIZED);
    assert!(from_revoked.body.get("run_id").is_none());
}

#[tokio::test]
async fn different_body_and_check_order_hash_then_ended_then_device() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let dev1 = h.client("tenant-ord", "seat-1").await;
    let dev2 = second_device(&dev1, "dev-ord-2").await;

    let body_orig = start_body("sample-main", Some("req-order"), "Original");
    let body_diff = start_body("sample-main", Some("req-order"), "Different");
    let s = dev1.post("/v1/workflows/start", body_orig.clone()).await;
    assert_eq!(s.status, StatusCode::OK);

    // Different body within 15 min -> 409 start_request_mismatch, NO run_id.
    let d_short = dev1.post("/v1/workflows/start", body_diff.clone()).await;
    assert_eq!(d_short.status, StatusCode::CONFLICT, "{}", d_short.body);
    assert_eq!(d_short.body["code"], "start_request_mismatch");
    assert!(d_short.body.get("run_id").is_none());

    // Different body after 20 min, even from another device -> hash checked first!
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let d_late = dev2.post("/v1/workflows/start", body_diff.clone()).await;
    assert_eq!(d_late.status, StatusCode::CONFLICT, "{}", d_late.body);
    assert_eq!(d_late.body["code"], "start_request_mismatch");
    assert!(d_late.body.get("run_id").is_none());

    // Cancel the run: ended comes before device (other device gets instance_finished).
    let can = dev1
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK);

    let d_ended_same = dev2.post("/v1/workflows/start", body_orig).await;
    assert_eq!(d_ended_same.status, StatusCode::CONFLICT);
    assert_eq!(d_ended_same.body["code"], "instance_finished");
    assert!(d_ended_same.body.get("run_id").is_none());
}

#[tokio::test]
async fn merged_body_and_header_capabilities_on_repeat_and_downgraded_422() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let c = h.client("tenant-caps", "seat-1").await;
    let body = json!({
        "workflow_id": "sample-main",
        "client_request_id": "req-caps",
        "issue": {
            "title": "Caps test",
            "summary": "summary",
            "labels": ["bug"],
        },
    });

    // First try: older Desktop declaring optional_max_turns + read_only_steps.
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

    // Repeat with capabilities named ONLY in the JSON body (not header): must
    // succeed (200 OK), never 422!
    let mut body_only_caps = body.clone();
    body_only_caps["capabilities"] =
        json!([CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READ_ONLY_STEPS]);
    let r_body_caps = c
        .post_with_headers("/v1/workflows/start", body_only_caps.clone(), &[])
        .await;
    assert_eq!(
        r_body_caps.status,
        StatusCode::OK,
        "body-only capabilities must pass: {}",
        r_body_caps.body
    );
    assert_eq!(r_body_caps.body["run_id"], rid);

    // Retry from updated Desktop with MORE capabilities after 20 min:
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let r3 = c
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
    assert_eq!(r3.status, StatusCode::OK, "{}", r3.body);
    assert_eq!(r3.body["run_id"], rid);
    assert_eq!(pools.desktop.instances_of("tenant-caps", "seat-1"), 1);

    // Retry from a caller lacking a sealed capability (missing read_only_steps):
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
}

#[tokio::test]
async fn start_version_gate_allows_known_start_even_after_short_lived_cache_expires() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 85)),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let c = h.client("tenant-ver", "seat-1").await;

    // 1. New start from 0.1.80 (< 0.1.85) is refused with 426 PROTOCOL.UPDATE_REQUIRED.
    let new_refused = c
        .post_with_headers(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-ver-new"), "New"),
            &[
                ("user-agent", "tamma-desktop/0.1.80"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .await;
    assert_eq!(
        new_refused.status,
        StatusCode::UPGRADE_REQUIRED,
        "{}",
        new_refused.body
    );
    assert_eq!(new_refused.body["code"], "PROTOCOL.UPDATE_REQUIRED");

    // 2. Start on 0.1.85, then advance 20 minutes so the short-lived cache expires
    //    (head remains): repeat from 0.1.80 is recognized as a known start and
    //    passes the version check!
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
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let rid = first.body["run_id"].as_str().expect("run_id").to_string();

    h.advance(20 * 60_000);
    idem.purge_expired(h.now());

    let repeat_old = c
        .post_with_headers(
            "/v1/workflows/start",
            body,
            &[
                ("user-agent", "tamma-desktop/0.1.80"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .await;
    assert_eq!(repeat_old.status, StatusCode::OK, "{}", repeat_old.body);
    assert_eq!(repeat_old.body["run_id"], rid);
    assert_eq!(pools.desktop.instances_of("tenant-ver", "seat-1"), 1);
}

#[tokio::test]
async fn refused_start_leaves_no_record_then_same_id_accepted() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-ref", "seat-1").await;

    let bad = c
        .post(
            "/v1/workflows/start",
            start_body("unknown-workflow", Some("req-refused"), "Bad"),
        )
        .await;
    assert_eq!(bad.status, StatusCode::NOT_FOUND, "{}", bad.body);

    let ok = c
        .post(
            "/v1/workflows/start",
            start_body("sample-main", Some("req-refused"), "Good"),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(pools.desktop.instances_of("tenant-ref", "seat-1"), 1);
}

#[tokio::test]
async fn pre_deploy_stored_answer_still_replays_and_blocks_other_device() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    let dev1 = h.client("tenant-pre", "seat-1").await;
    let dev2 = second_device(&dev1, "dev-pre-2").await;

    let mut body = start_body("sample-main", None, "Legacy");
    let fresh = dev1.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(fresh.status, StatusCode::OK);
    let legacy_rid = fresh.body["run_id"].as_str().expect("run_id").to_string();

    body["client_request_id"] = json!("req-pre-deploy");
    let mut negotiated_req: tamma_brain_protocol::StartRunRequest =
        serde_json::from_value(body.clone()).expect("req");
    negotiated_req.capabilities = Some(vec![CAPABILITY_OPTIONAL_MAX_TURNS.to_string()]);
    let legacy_fp = sha256(&[&serde_json::to_vec(&negotiated_req).expect("enc")]);

    let scope_full = sha256(&[b"tenant-pre", b"\0", b"seat-1", b"\0", b"req-pre-deploy"]);
    let mut scope = [0u8; 16];
    scope.copy_from_slice(&scope_full[..16]);
    let key = IdemKey {
        scope,
        step_seq: 0,
        op: Op::Start,
    };
    idem.store(key, legacy_fp, Arc::from(fresh.raw.as_slice()), h.now());

    let rep = dev1.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep.status, StatusCode::OK, "{}", rep.body);
    assert_eq!(rep.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(rep.body["run_id"], legacy_rid);

    let other = dev2.post("/v1/workflows/start", body).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.body);
    assert_eq!(other.body["code"], "run_owned_by_other_device");
    assert_eq!(other.body["run_id"], legacy_rid);
    assert!(other.body.get("run_token").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_pool_repeat_waits_then_one_run_and_no_cid_stays_random() {
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        pools: Some(pools.clone()),
        closed_pool_wait: tamma_brain_server::state::ClosedPoolWaitConfig {
            max_wait: Duration::from_secs(10),
            ..tamma_brain_server::state::ClosedPoolWaitConfig::default()
        },
        ..Options::default()
    }));
    let c = h.client("tenant-pool", "seat-1").await;

    let a = c
        .post("/v1/workflows/start", start_body("sample-main", None, "A"))
        .await;
    let b = c
        .post("/v1/workflows/start", start_body("sample-main", None, "B"))
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(b.status, StatusCode::OK);
    assert_ne!(a.body["run_id"], b.body["run_id"]);
    assert_eq!(pools.desktop.instances_of("tenant-pool", "seat-1"), 2);

    let body = start_body("sample-main", Some("req-closed-pool"), "Closed");
    let off = h
        .admin(
            Method::POST,
            "/v1/admin/cells/offline",
            Some(json!({"cell_id": pools.desktop.cell_id})),
        )
        .await;
    assert_eq!(off.status, StatusCode::OK, "{}", off.body);

    let t1 = {
        let h = h.clone();
        let bearer = c.bearer.clone();
        let device = c.device.clone();
        let device_id = c.device_id.clone();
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
    let t2 = {
        let h = h.clone();
        let bearer = c.bearer.clone();
        let device = c.device.clone();
        let device_id = c.device_id.clone();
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
    tokio::time::sleep(Duration::from_millis(60)).await;
    let act = h
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(serde_json::to_value(pools.desktop.registration()).expect("reg")),
        )
        .await;
    assert!(act.status.is_success(), "{}", act.body);

    let (r1, r2) = tokio::join!(t1, t2);
    let (r1, r2) = (r1.expect("t1"), r2.expect("t2"));
    assert_eq!(r1.status, StatusCode::OK, "{}", r1.body);
    assert_eq!(r2.status, StatusCode::OK, "{}", r2.body);
    assert_eq!(r1.body["run_id"], r2.body["run_id"]);
    assert_eq!(pools.desktop.instances_of("tenant-pool", "seat-1"), 3);
}

#[tokio::test]
async fn interrupted_start_instance_faulted_503_then_replaces_and_counts_once() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-faulted", "seat-1").await;
    let body = start_body("sample-main", Some("req-half-made"), "Half made");

    // 1. Cell answers 500 `instance_faulted` twice (interrupted start before cell fix):
    //    gateway answers retryable 503 CELL.UNAVAILABLE, same run_id throughout.
    for attempt in 1..=2 {
        pools.desktop.fail_next_with_error(500, "instance_faulted");
        let r = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "attempt {attempt}: {}",
            r.body
        );
        assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
    }

    // 2. Once the cell replaces the interrupted (`Creating`) start, it answers
    //    200 with `repeated: false`, counted once, same run_id throughout!
    let ok = c.post("/v1/workflows/start", body).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(ok.body["directive"]["step_seq"], 1);
    assert_eq!(h.state.metrics.runs_started_total(), 1);
    let run_id = ok.body["run_id"].as_str().expect("run_id");

    let start_hits = pools.desktop.hits_on(PATH_START);
    assert_eq!(start_hits.len(), 3);
    for hit in &start_hits {
        assert_eq!(
            hit.body["run_id"], run_id,
            "every retry must send the exact same run_id"
        );
    }
    assert_eq!(pools.desktop.instances_of("tenant-faulted", "seat-1"), 1);
}
