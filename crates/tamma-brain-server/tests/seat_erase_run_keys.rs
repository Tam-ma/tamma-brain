//! End-to-end tests for indexed per-run key cleanup on `POST /v1/seats/erase`,
//! in-memory and two-replica Redis late-write refusal, backup-restore replay,
//! slow-sibling proof retention across > 7 days, and day-8 post-expiry
//! behaviour across every route.

mod common;

use std::{
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{DeviceRegistry, InMemoryDeviceRegistry},
    store::{
        IdemKey, IdemOutcome, IdempotencyStore, InMemoryIdempotencyStore, Op, PositionWrite,
        RunOwner, DEFAULT_TERMINAL_TTL_MS,
    },
};
use tamma_brain_protocol::{CellPool, SeatTier};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
use uuid::Uuid;

fn redis_stores(url: &str, terminal_ttl_ms: u64) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    RedisStores::connect(
        &cfg,
        StoreSettings {
            terminal_ttl_ms,
            ..StoreSettings::default()
        },
    )
    .expect("redis")
}

fn scope_of(run_id: &str) -> [u8; 16] {
    *Uuid::parse_str(run_id).expect("uuid").as_bytes()
}

fn run_id_of(resp: &Resp) -> String {
    resp.body["run_id"]
        .as_str()
        .expect("run_id string")
        .to_string()
}

/// Complete a `sample-main` run (plan -> implement -> complete).
async fn finish_sample_main(c: &Client<'_>) -> (String, Value, u64) {
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK, "status {}", start.status);
    let run_id = run_id_of(&start);
    let mut cur = Cursor::from_start(&start);

    let (d, _) = cur.step(c, receipt(&["plan"])).await;
    assert_eq!(d, "execute");
    let last_token = cur.run_token.clone();
    let last_seq = cur.step_seq;
    let (d, _) = cur.step(c, receipt(&["patch"])).await;
    assert_eq!(d, "complete");
    (run_id, last_token, last_seq)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erase_seat_covers_both_pools_same_seat_in_two_tenants_children_and_cid_entries() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let h = Harness::with(Options {
            redis: mock
                .as_ref()
                .map(|m| redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS)),
            ..Options::default()
        });

        let alice_desktop = h.client("tenant-a", "seat-shared").await;
        let alice_saas = Client {
            h: &h,
            bearer: h.bearer_on(
                "tenant-a",
                "seat-shared",
                SeatTier::Pro,
                true,
                CellPool::Saas,
            ),
            device: alice_desktop.device.clone(),
            device_id: alice_desktop.device_id.clone(),
        };
        let other_tenant = h.client("tenant-b", "seat-shared").await;

        // Unrelated unreadable head next to Alice's runs must never block erase.
        let bad_scope = [0xAAu8; 16];
        h.state
            .idem
            .head_note(&bad_scope, "corrupt-token-not-openable", 0)
            .expect("seed corrupt");

        // 1. Desktop: start with client_request_id + open run + finished run + fanout children.
        let cid_start = alice_desktop
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "sample-main",
                    "issue": issue(),
                    "client_request_id": "req-start-alice-1",
                }),
            )
            .await;
        assert_eq!(cid_start.status, StatusCode::OK);
        let alice_open_scope = scope_of(&run_id_of(&cid_start));

        let (alice_finished_id, _, _) = finish_sample_main(&alice_desktop).await;
        let alice_finished = scope_of(&alice_finished_id);

        let fan_start = alice_desktop.start_v2("fanout-review").await;
        assert_eq!(fan_start.status, StatusCode::OK);
        let parent_scope = scope_of(&run_id_of(&fan_start));
        let mut fan = Cursor::from_start(&fan_start);
        let (d, spawned) = fan.step(&alice_desktop, receipt(&["plan"])).await;
        assert_eq!(d, "spawn_sub_workflows");
        let child_scopes: Vec<[u8; 16]> = spawned.body["decision"]["body"]["children"]
            .as_array()
            .expect("children")
            .iter()
            .map(|ch| {
                let tok = ch["child_run_token"].as_str().expect("child_run_token");
                *h.state
                    .engine
                    .tokens()
                    .open_unchecked_expiry(tok)
                    .expect("open")
                    .run_id
                    .as_bytes()
            })
            .collect();
        assert!(!child_scopes.is_empty());

        // 2. SaaS pool run for the same seat.
        let saas_start = alice_saas.start("sample-main").await;
        assert_eq!(saas_start.status, StatusCode::OK);
        let saas_scope = scope_of(&run_id_of(&saas_start));

        // 3. Same seat_id in another tenant ("tenant-b"): must stay untouched.
        let (other_finished_id, _, _) = finish_sample_main(&other_tenant).await;
        let other_finished = scope_of(&other_finished_id);
        let other_open_start = other_tenant.start("sample-main").await;
        assert_eq!(other_open_start.status, StatusCode::OK);
        let other_open_scope = scope_of(&run_id_of(&other_open_start));

        // Erase tenant-a / seat-shared.
        let erased = h
            .admin(
                Method::POST,
                "/v1/seats/erase",
                Some(json!({"tenant_id": "tenant-a", "seat_id": "seat-shared"})),
            )
            .await;
        assert_eq!(erased.status, StatusCode::OK);

        // All of tenant-a/seat-shared's runs (both pools + children) are gone.
        assert_eq!(h.state.idem.head(&alice_open_scope), Ok(None));
        assert_eq!(h.state.idem.terminal(&alice_finished), Ok(None));
        assert_eq!(h.state.idem.head(&parent_scope), Ok(None));
        for cs in &child_scopes {
            assert_eq!(h.state.idem.head(cs), Ok(None));
        }
        assert_eq!(h.state.idem.head(&saas_scope), Ok(None));

        // tenant-b/seat-shared and the unrelated corrupt head are untouched.
        assert!(h
            .state
            .idem
            .terminal(&other_finished)
            .expect("read")
            .is_some());
        assert!(h
            .state
            .idem
            .head(&other_open_scope)
            .expect("read")
            .is_some());
        assert!(h.state.idem.head(&bad_scope).expect("read").is_some());
    }
}

#[test]
fn in_memory_concurrent_write_and_erase_never_leaves_orphaned_key() {
    let devices = Arc::new(InMemoryDeviceRegistry::new(4));
    let store = Arc::new(InMemoryIdempotencyStore::new(60_000).with_devices(devices.clone()));

    for round in 0..64u64 {
        let tenant = format!("t-race-{round}");
        let seat = "seat-race";
        let root: [u8; 16] = *Uuid::new_v4().as_bytes();
        let barrier = Arc::new(Barrier::new(2));

        let d_w = devices.clone();
        let s_w = store.clone();
        let b_w = barrier.clone();
        let t_w = tenant.clone();
        let writer = thread::spawn(move || {
            let _ = d_w;
            let owner = RunOwner {
                tenant: &t_w,
                seat,
                root_scope: root,
                is_root: true,
            };
            b_w.wait();
            let _ = s_w.head_note_for_seat(&root, "tok", 0, owner);
            let _ = s_w.store_at_for_seat(
                IdemKey {
                    scope: root,
                    step_seq: 1,
                    op: Op::NextStep,
                },
                [1u8; 32],
                Arc::from(&b"{}"[..]),
                PositionWrite::Keep,
                owner,
                1_000,
            );
        });

        let d_e = devices.clone();
        let s_e = store.clone();
        let b_e = barrier.clone();
        let t_e = tenant.clone();
        let eraser = thread::spawn(move || {
            b_e.wait();
            d_e.erase_seat(&t_e, seat, 1_000).expect("erase devices");
            s_e.erase_seat_runs(&t_e, seat).expect("erase runs");
        });

        writer.join().expect("writer");
        eraser.join().expect("eraser");

        // After both complete, zero entries for `root` may remain.
        assert_eq!(store.head(&root), Ok(None));
        assert_eq!(store.high_water(&root, 1_000), Ok(None));
        assert_eq!(
            store.lookup(
                &IdemKey {
                    scope: root,
                    step_seq: 1,
                    op: Op::NextStep,
                },
                &[1u8; 32],
                1_000,
            ),
            IdemOutcome::Miss
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_gateways_on_one_redis_and_mid_erase_failure_retry() {
    let mock = MockRedis::start().expect("mock");
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();
    let mk = || {
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
            pools: Some(pools.clone()),
            ..Options::default()
        })
    };
    let (ha, hb) = (mk(), mk());

    let ca = ha.client("tenant-rep", "seat-1").await;
    let start = ca.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let scope = scope_of(&run_id_of(&start));
    let cur = Cursor::from_start(&start);
    let tok = cur.run_token.as_str().expect("token");

    // Simulate Redis failing mid-erase on A -> 503, then retry succeeds.
    mock.fail_after_commands(4);
    let mid_fail = ha
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-rep", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(mid_fail.status, StatusCode::SERVICE_UNAVAILABLE);

    mock.set_failing(false);
    let ok = ha
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-rep", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(hb.state.idem.head(&scope), Ok(None));

    // Late write on gateway B after gateway A erased is refused.
    let owner = RunOwner {
        tenant: "tenant-rep",
        seat: "seat-1",
        root_scope: scope,
        is_root: true,
    };
    assert_eq!(
        hb.state.idem.head_note_for_seat(&scope, tok, 0, owner),
        Ok(false)
    );
    assert_eq!(hb.state.idem.head(&scope), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_restore_replay_deletes_gateway_run_keys() {
    let mock = MockRedis::start().expect("mock");
    let stores = redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS);
    let root: [u8; 16] = *Uuid::new_v4().as_bytes();
    let owner = RunOwner {
        tenant: "tenant-bak",
        seat: "seat-bak",
        root_scope: root,
        is_root: true,
    };
    stores
        .idempotency
        .head_note_for_seat(&root, "tok-bak", 0, owner)
        .expect("note");
    assert!(stores.idempotency.head(&root).expect("head").is_some());

    let t0 = 1_800_000_000_000u64;
    let kv = serde_json::to_string(&vec![json!({
        "name": format!("erase/{t0}/tenant-bak/seat-bak"),
        "expiration": 1
    })])
    .expect("json");
    let sel = tamma_brain_server::replay::select(&kv, t0).expect("select");
    let report = tamma_brain_server::replay::replay(
        stores.devices.as_ref(),
        None,
        Some(stores.pins.as_ref()),
        Some(stores.idempotency.as_ref()),
        &sel,
        t0 + 60_000,
    );
    assert_eq!(report.erased, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(stores.idempotency.head(&root), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_sibling_over_seven_days_keeps_finished_child_proof_until_parent_ends() {
    let h = Harness::new();
    let c = h.client("tenant-sib", "seat-1").await;
    let start = c.start_v2("fanout-review").await;
    assert_eq!(start.status, StatusCode::OK);
    let parent_id = run_id_of(&start);
    let parent_scope = scope_of(&parent_id);
    let mut parent = Cursor::from_start(&start);
    let (d, spawned) = parent.step(&c, receipt(&["plan"])).await;
    assert_eq!(d, "spawn_sub_workflows");
    let children = spawned.body["decision"]["body"]["children"]
        .as_array()
        .expect("children");
    assert_eq!(children.len(), 2);

    // Finish child 0 immediately; leave child 1 open.
    let mut child0 = Cursor {
        run_token: children[0]["child_run_token"].clone(),
        step_seq: children[0]["directive"]["step_seq"].as_u64().expect("seq"),
        stage: children[0]["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    let child0_id = children[0]["child_run_id"]
        .as_str()
        .expect("child0_id")
        .to_string();
    let child0_scope = scope_of(&child0_id);
    let (d0, _) = child0.step(&c, receipt(&["review"])).await;
    assert_eq!(d0, "complete");
    assert!(h
        .state
        .idem
        .terminal(&child0_scope)
        .expect("term")
        .is_some());

    // Advance 8 days while sibling child 1 is still open and purge expired entries.
    h.advance(DEFAULT_TERMINAL_TTL_MS + 24 * 3_600_000);
    h.state.idem.purge_expired(h.now());

    // Child 0's terminal proof MUST still be present so /continue can return it to the parent!
    assert!(
        h.state
            .idem
            .terminal(&child0_scope)
            .expect("term")
            .is_some(),
        "finished child's proof must not expire while parent root is still open"
    );
    let c = Client {
        bearer: h.bearer_for("tenant-sib", "seat-1", SeatTier::Pro, true),
        ..c
    };
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": parent_id}))
        .await;
    assert_eq!(cont.status, StatusCode::OK);
    let states = cont.body["next"]["decision"]["body"]["child_states"]
        .as_array()
        .expect("child_states");
    let child0_state = states
        .iter()
        .find(|s| s["child_run_id"] == child0_id)
        .expect("child0 state");
    assert!(
        child0_state["completion_proof"].is_string(),
        "continue must still return child 0's completion proof after 8 days"
    );

    // Now cancel the parent root, then advance 8 days: BOTH parent and child 0 expire.
    let cancel_parent = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": cont.body["next"]["run_token"]}),
        )
        .await;
    assert_eq!(cancel_parent.status, StatusCode::OK);
    assert!(h
        .state
        .idem
        .terminal(&parent_scope)
        .expect("term")
        .is_some());

    h.advance(DEFAULT_TERMINAL_TTL_MS + 60_000);
    h.state.idem.purge_expired(h.now());
    assert_eq!(h.state.idem.terminal(&parent_scope), Ok(None));
    assert_eq!(h.state.idem.terminal(&child0_scope), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn day_eight_every_route_gives_final_answer_and_never_reseals_or_503s() {
    let h = Harness::new();
    let c = h.client("tenant-d8", "seat-1").await;
    let (finished_id, last_token, last_seq) = finish_sample_main(&c).await;
    let finished_scope = scope_of(&finished_id);
    assert!(h
        .state
        .idem
        .terminal(&finished_scope)
        .expect("term")
        .is_some());

    // Advance to day 8 and purge: head, term, pos, hwm, idem are all gone.
    h.advance(DEFAULT_TERMINAL_TTL_MS + 24 * 3_600_000);
    h.state.idem.purge_expired(h.now());
    assert_eq!(h.state.idem.head(&finished_scope), Ok(None));
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    let c = Client {
        bearer: h.bearer_for("tenant-d8", "seat-1", SeatTier::Pro, true),
        ..c
    };

    // 1. next-step -> 409 or 404, never 503, never reseals `term`.
    let ns = c
        .next(&last_token, last_seq, "implement", receipt(&["patch"]))
        .await;
    assert!(
        ns.status == StatusCode::CONFLICT || ns.status == StatusCode::NOT_FOUND,
        "day-8 next-step must be 409/404, got {}",
        ns.status
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    // 2. respond -> 409 or 404, never 503, never reseals `term`.
    let resp = c
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": last_token,
                "resume_state": "interrupted",
            }),
        )
        .await;
    assert!(
        resp.status == StatusCode::CONFLICT || resp.status == StatusCode::NOT_FOUND,
        "day-8 respond must be 409/404, got {}",
        resp.status
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    // 3. continue -> 404 unknown_instance (final), never 503.
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": finished_id}))
        .await;
    assert_eq!(cont.status, StatusCode::NOT_FOUND);

    // 4. events -> 200 (cell still has them) or 404 (cell purged), never 503.
    let ev = c
        .post("/v1/workflows/events", json!({"run_token": last_token}))
        .await;
    assert!(
        ev.status == StatusCode::OK || ev.status == StatusCode::NOT_FOUND,
        "day-8 events must be 200/404, got {}",
        ev.status
    );

    // 5. cancel -> 409 instance_finished or 404 (never 503, never reseals `term`).
    let can = c
        .post("/v1/workflows/cancel", json!({"run_token": last_token}))
        .await;
    assert!(
        can.status == StatusCode::CONFLICT
            || can.status == StatusCode::NOT_FOUND
            || can.status == StatusCode::UNAUTHORIZED,
        "day-8 cancel must be final (409/404/401), got {}",
        can.status
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));
}
