//! Stable `run_id` derivation and permanent start-record deduplication for
//! `POST /v1/workflows/start` with `client_request_id`.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    store::{IdemKey, IdempotencyStore, InMemoryIdempotencyStore, Op, StartRecord},
    util::sha256,
};
use tamma_brain_protocol::{
    internal::{PATH_CONTINUE, PATH_START},
    CAPABILITY_APPROVAL_CHANGES, CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READ_ONLY_STEPS,
    CLIENT_CAPABILITIES_HEADER, IDEMPOTENT_REPLAY_HEADER, PROTOCOL_VERSION_HEADER,
};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeat_after_20_minutes_and_gateway_restart_reuses_single_run() {
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();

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

    // Simulate answer lost + 20 minutes passing (past the short-lived
    // idempotency TTL) AND a gateway restart (brand-new process state, same Redis).
    gw1.advance(20 * 60_000);
    drop(c1);
    drop(gw1);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let gw2 = mk_gateway(t0 + 20 * 60_000);
    let c2 = Client {
        h: &gw2,
        bearer: c1_bearer,
        device: c1_device,
        device_id: c1_device_id,
    };
    let second = c2.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(second.body["run_id"], run_id);
    assert_eq!(second.body["directive"]["step_seq"], 1);
    assert_eq!(
        pools.desktop.instances_of("tenant-restart", "seat-1"),
        1,
        "must never create a second cell instance"
    );

    let second_claims = gw2
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(second.body["run_token"].as_str().expect("token"))
        .expect("claims");
    assert_eq!(second_claims.step_seq, 1);
    assert_eq!(second_claims.run_started_ms, first_started_ms);

    // The returned token must be usable to advance step 1.
    let mut cur = Cursor::from_start(&second);
    let (kind, adv) = cur.step(&c2, receipt(&["plan"])).await;
    assert_eq!(adv.status, StatusCode::OK, "{}", adv.body);
    assert_eq!(kind, "execute");
    assert_eq!(pools.desktop.instances_of("tenant-restart", "seat-1"), 1);
}

#[tokio::test]
async fn repeat_after_20_minutes_past_short_lived_cache_uses_head_without_calling_cell_start() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let c = h.client("tenant-20m", "seat-1").await;
    let body = start_body("sample-main", Some("req-20m-mem"), "Lost answer");

    let first = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let run_id = first.body["run_id"].as_str().expect("run_id").to_string();
    let first_started_ms = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(first.body["run_token"].as_str().expect("token"))
        .expect("claims")
        .run_started_ms;
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);

    // Advance 20 minutes and purge expired short-lived entries.
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());

    let second = c.post("/v1/workflows/start", body).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(second.body["run_id"], run_id);
    assert_eq!(second.body["directive"]["step_seq"], 1);
    assert_eq!(
        pools.desktop.hits_on(PATH_START).len(),
        1,
        "head exists: must NOT call cell PATH_START again"
    );
    assert_eq!(
        pools.desktop.hits_on(PATH_CONTINUE).len(),
        1,
        "must read run via PATH_CONTINUE"
    );
    assert_eq!(pools.desktop.instances_of("tenant-20m", "seat-1"), 1);
    let second_claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(second.body["run_token"].as_str().expect("token"))
        .expect("claims");
    assert_eq!(second_claims.run_started_ms, first_started_ms);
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

    // Case A: cell creates the run, then answers 500 (gateway stored record
    // before cell call, but never stored head or short-lived cache).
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

    // Retry: record exists with no head -> calls cell START with same run_id
    // -> replays existing single instance, returns usable 200.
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
async fn concurrent_identical_starts_one_gateway_and_two_gateways_sharing_redis() {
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

    // 2. Two identical starts at once on TWO gateways sharing Redis.
    let m = MockRedis::start().expect("mock redis");
    let id = ReplicaIdentity::generate();
    let pools2 = cell::Pools::start();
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
        "run_started must be counted once across both gateways"
    );
}

#[tokio::test]
async fn repeat_after_step_advanced_wait_children_ended_cancelled_deleted_and_cleaned_up() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    pools.desktop.set_clock(h.clock());
    let mut c = h.client("tenant-states", "seat-1").await;

    // 1. After step 1 is reported (run moved on to step 2) -> 409 run_already_advanced with run_id.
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
    //    zero new runs, zero PATH_START calls to the cell.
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
    let starts_before = pools.desktop.hits_on(PATH_START).len();
    let rep_end = c.post("/v1/workflows/start", b_end).await;
    assert_eq!(rep_end.status, StatusCode::CONFLICT, "{}", rep_end.body);
    assert_eq!(rep_end.body["code"], "instance_finished");
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), starts_before);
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

    // 6. After cell deleted/swept an open run (never ended in gateway) ->
    //    409 instance_finished and zero new runs!
    let b_del = start_body("sample-main", Some("req-deleted"), "Deleted");
    let s_del = c.post("/v1/workflows/start", b_del.clone()).await;
    assert_eq!(s_del.status, StatusCode::OK);
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    c = c.refreshed();
    pools.desktop.prune_instances();
    let starts_before_del = pools.desktop.hits_on(PATH_START).len();
    let rep_del = c.post("/v1/workflows/start", b_del.clone()).await;
    assert_eq!(rep_del.status, StatusCode::CONFLICT, "{}", rep_del.body);
    assert_eq!(rep_del.body["code"], "instance_finished");
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), starts_before_del);
    assert_eq!(pools.desktop.instances_of("tenant-states", "seat-1"), 0);
    // Repeating a second time after sweep also stays 409 instance_finished with zero cell calls.
    let rep_del2 = c.post("/v1/workflows/start", b_del).await;
    assert_eq!(rep_del2.status, StatusCode::CONFLICT, "{}", rep_del2.body);
    assert_eq!(rep_del2.body["code"], "instance_finished");
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), starts_before_del);
}

#[tokio::test]
async fn other_device_sign_out_re_signin_and_continue_plus_isolation_and_revoked() {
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

    // Within 15-min short-lived cache window:
    let d2_short = dev2.post("/v1/workflows/start", body1.clone()).await;
    assert_eq!(d2_short.status, StatusCode::CONFLICT, "{}", d2_short.body);
    assert_eq!(d2_short.body["code"], "run_owned_by_other_device");
    assert_eq!(d2_short.body["run_id"], rid1);
    assert!(d2_short.body.get("run_token").is_none());

    // After 20 min (short-lived cache gone):
    h.advance(20 * 60_000);
    idem.purge_expired(h.now());
    let d2_late = dev2.post("/v1/workflows/start", body1).await;
    assert_eq!(d2_late.status, StatusCode::CONFLICT, "{}", d2_late.body);
    assert_eq!(d2_late.body["code"], "run_owned_by_other_device");
    assert_eq!(d2_late.body["run_id"], rid1);
    assert!(d2_late.body.get("run_token").is_none());

    // Continue with the returned run_id under the new device gives step 1.
    let cont1 = dev2
        .post("/v1/workflows/continue", json!({"run_id": rid1}))
        .await;
    assert_eq!(cont1.status, StatusCode::OK, "{}", cont1.body);
    assert_eq!(cont1.body["outcome"], "continued");
    assert_eq!(cont1.body["next"]["decision"]["body"]["step_seq"], 1);
    assert_eq!(pools.desktop.instances_of("tenant-dev", "seat-1"), 1);

    // (2) Gateway stopped before storing head (record exists, no head), then
    //     another device of the same seat sends the same START -> finishes
    //     start sealed for the record's device, stores head, returns 409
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

    // (3) Another seat and another tenant with the same client_request_id get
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

    // (4) Revoked device gets 401 and nothing.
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

    // Cancel the run: ended comes before device (other device gets instance_finished),
    // while different body STILL gets start_request_mismatch (hash first).
    let can = dev1
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK);

    let d_ended_diff = dev2.post("/v1/workflows/start", body_diff).await;
    assert_eq!(d_ended_diff.body["code"], "start_request_mismatch");
    assert!(d_ended_diff.body.get("run_id").is_none());

    let d_ended_same = dev2.post("/v1/workflows/start", body_orig).await;
    assert_eq!(d_ended_same.status, StatusCode::CONFLICT);
    assert_eq!(d_ended_same.body["code"], "instance_finished");
    assert!(d_ended_same.body.get("run_id").is_none());
}

#[tokio::test]
async fn updated_desktop_with_more_capabilities_gets_same_run_and_downgraded_gets_422() {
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

    // Retry from updated Desktop with MORE capabilities (within 15 min AND after 20 min):
    let r2 = c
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
    assert_eq!(r2.status, StatusCode::OK, "{}", r2.body);
    assert_eq!(r2.body["run_id"], rid);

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

    // Retry from a caller lacking a capability the run was started with (missing file_issue):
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
async fn refused_start_leaves_no_record_then_same_id_accepted() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-ref", "seat-1").await;

    // Cell returns 404 (unknown-workflow) -> definite 4xx -> record released!
    let bad = c
        .post(
            "/v1/workflows/start",
            start_body("unknown-workflow", Some("req-refused"), "Bad"),
        )
        .await;
    assert_eq!(bad.status, StatusCode::NOT_FOUND, "{}", bad.body);

    // Same client_request_id with a valid workflow succeeds and starts 1 run.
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

    // Start a run without client_request_id to obtain a real sealed StartRunResponse,
    // then manually store it in the exact pre-deploy format: Op::Start keyed by
    // sha256(tenant\0seat\0cid)[..16], hashed over the negotiated request, with NO StartRecord.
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

    // Same device gets the stored replay!
    let rep = dev1.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(rep.status, StatusCode::OK, "{}", rep.body);
    assert_eq!(rep.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(rep.body["run_id"], legacy_rid);

    // Another device of the same seat gets 409 run_owned_by_other_device with run_id,
    // never the stored token!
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

    // Without client_request_id: two starts produce two distinct runs.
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

    // Closed pool: mark the desktop cell draining/offline via pool close, send two
    // identical starts with client_request_id, then re-open -> both wait, 1 run!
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

    // Smoke-check StartRecord encode/decode round-trip.
    let rec = StartRecord {
        device_id: "dev-1234567890abcdef1234567890abcdef".into(),
        request_hash: [0xAB; 32],
        cell_id: "desktop-cell-1".into(),
        ended: false,
    };
    let enc = rec.encode();
    assert_eq!(StartRecord::decode(&enc), Some(rec));
}

#[tokio::test]
async fn record_without_head_instance_faulted_returns_retryable_503_then_succeeds_same_run_id() {
    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        idempotency: Some(idem.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-faulted", "seat-1").await;
    let body = start_body("sample-main", Some("req-half-made"), "Half made");

    // 1. Initial start: cell dies with 500 while creating (no head stored, record kept).
    pools.desktop.fail_next_with(500);
    let r0 = c.post("/v1/workflows/start", body.clone()).await;
    assert!(r0.status.is_server_error(), "{}", r0.body);

    // 2. Two repeats while the cell answers 500 `instance_faulted`:
    //    must answer retryable 503, keep the record, never mark ended, same run_id.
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

    // 3. Once the cell can replace the half-made start, the same request succeeds
    //    with 200 OK and the exact same run_id throughout.
    let ok = c.post("/v1/workflows/start", body).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(ok.body["directive"]["step_seq"], 1);
    let run_id = ok.body["run_id"].as_str().expect("run_id");

    let start_hits = pools.desktop.hits_on(PATH_START);
    assert_eq!(start_hits.len(), 4);
    for hit in &start_hits {
        assert_eq!(
            hit.body["run_id"], run_id,
            "every retry must send the exact same run_id"
        );
    }
    assert_eq!(pools.desktop.instances_of("tenant-faulted", "seat-1"), 1);
}
