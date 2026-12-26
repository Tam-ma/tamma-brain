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
            let _ = s_w.head_start_for_seat(&root, "tok", 0, owner);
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
        hb.state.idem.head_start_for_seat(&scope, tok, 0, owner),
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
        .head_start_for_seat(&root, "tok-bak", 0, owner)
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

    // 1. next-step -> 409 or 404 with exact final code, never 503, never reseals `term`.
    let ns = c
        .next(&last_token, last_seq, "implement", receipt(&["patch"]))
        .await;
    assert_eq!(ns.status, StatusCode::CONFLICT, "{}", ns.body);
    assert!(
        matches!(
            ns.body["code"].as_str(),
            Some("instance_finished" | "conflict")
        ),
        "unexpected day-8 next-step code: {}",
        ns.body
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    // 2. respond -> 409 instance_finished or conflict, never 503, never reseals `term`.
    let resp = c
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": last_token,
                "resume_state": "interrupted",
            }),
        )
        .await;
    assert_eq!(resp.status, StatusCode::CONFLICT, "{}", resp.body);
    assert!(
        matches!(
            resp.body["code"].as_str(),
            Some("instance_finished" | "conflict")
        ),
        "unexpected day-8 respond code: {}",
        resp.body
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    // 3. continue -> 404 unknown_instance (final), never 503.
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": finished_id}))
        .await;
    assert_eq!(cont.status, StatusCode::NOT_FOUND, "{}", cont.body);
    assert_eq!(cont.body["code"], "unknown_instance");

    // 4. events -> 200 (cell still has them) or 404 unknown_instance, never 503.
    let ev = c
        .post("/v1/workflows/events", json!({"run_token": last_token}))
        .await;
    assert!(
        ev.status == StatusCode::OK
            || (ev.status == StatusCode::NOT_FOUND && ev.body["code"] == "unknown_instance"),
        "day-8 events must be 200 or 404 unknown_instance, got {} {}",
        ev.status,
        ev.body
    );

    // 5. cancel -> 409 instance_finished or conflict (never 503, never reseals `term`).
    let can = c
        .post("/v1/workflows/cancel", json!({"run_token": last_token}))
        .await;
    assert_eq!(can.status, StatusCode::CONFLICT, "{}", can.body);
    assert!(
        matches!(
            can.body["code"].as_str(),
            Some("instance_finished" | "conflict")
        ),
        "unexpected day-8 cancel code: {}",
        can.body
    );
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_wait_resume_propagates_missing_and_finished_and_keeps_open_wait() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-wait-resume", "seat-1").await;

    // Start a desktop-requirements run and reach an open human wait.
    let start = c
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": c.device_id,
                    "thread_id": "thr-1",
                    "project_id": "proj-1",
                    "origin": "chat",
                },
            }),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let mut r = receipt(&["plan"]);
    r["requirements"] = json!({"verdict": "clarify"});
    let (d, wait_resp) = cur.step(&c, r).await;
    assert_eq!(d, "await_human", "{}", wait_resp.body);
    let wait_token = cur.run_token.clone();

    // 1. Ordinary open wait keeps its existing awaiting-human conflict answer.
    let open = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": wait_token, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(open.status, StatusCode::CONFLICT, "{}", open.body);
    assert_eq!(open.body["code"], "conflict");
    assert!(
        open.body["message"]
            .as_str()
            .is_some_and(|m| m.contains("awaiting human response")),
        "expected awaiting_human message, got {}",
        open.body
    );

    // 2. Confirmed finished from the cell -> 409 instance_finished (never awaiting_human).
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let fin = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": wait_token, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(fin.status, StatusCode::CONFLICT, "{}", fin.body);
    assert_eq!(fin.body["code"], "instance_finished");

    // 3. Confirmed missing from the cell -> 404 unknown_instance (never awaiting_human).
    pools.desktop.prune_instances();
    let gone = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": wait_token, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.body);
    assert_eq!(gone.body["code"], "unknown_instance");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_root_clamps_late_writes_refuses_head_and_purges_child_together() {
    // 1. In-memory: cancel parent while child still has head/position -> purge drops both.
    let store = InMemoryIdempotencyStore::new(60_000).with_terminal_ttl(10_000);
    let root: [u8; 16] = *Uuid::new_v4().as_bytes();
    let child: [u8; 16] = *Uuid::new_v4().as_bytes();
    let root_own = RunOwner {
        tenant: "t-closed-root",
        seat: "s-closed-root",
        root_scope: root,
        is_root: true,
    };
    let child_own = RunOwner {
        tenant: "t-closed-root",
        seat: "s-closed-root",
        root_scope: root,
        is_root: false,
    };
    assert_eq!(
        store.head_start_for_seat(&root, "rt", 0, root_own),
        Ok(true)
    );
    assert_eq!(
        store.head_note_for_seat(&child, "ct", 0, child_own),
        Ok(true)
    );
    assert_eq!(store.close_root(root_own, 1_000), Ok(()));
    // Closed root refuses updating head, and keeps the existing head until deadline.
    assert_eq!(
        store.head_note_for_seat(&root, "rt2", 0, root_own),
        Ok(false)
    );
    assert!(store.head(&root).expect("head").is_some());
    // After the closing deadline (1_000 + 10_000), purge removes root and child heads together.
    store.purge_expired(11_000);
    assert_eq!(store.head(&root), Ok(None));
    assert_eq!(store.head(&child), Ok(None));

    // 2. Redis: closing a root via cancel_open_run sets TTL; late request-id write does not PERSIST it.
    let mock = MockRedis::start().expect("mock");
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), 30_000)),
        ..Options::default()
    });
    let c = h.client("t-closed-root-r", "s-closed-root-r").await;
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let rid = run_id_of(&start);
    let scope = scope_of(&rid);
    let rk_key = format!("tamma:brain:v1:root_keys:{}", hex::encode(scope));

    // Cancel by run id closes the root while keeping head until the closing deadline.
    let can = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
        .await;
    assert_eq!(can.status, StatusCode::OK, "{}", can.body);
    assert!(h.state.idem.head(&scope).expect("head").is_some());

    // Late request-id cache write for the closed root must not PERSIST root_keys.
    let owner = RunOwner {
        tenant: "t-closed-root-r",
        seat: "s-closed-root-r",
        root_scope: scope,
        is_root: true,
    };
    let cid_key = IdemKey {
        scope: *Uuid::new_v4().as_bytes(),
        step_seq: 0,
        op: Op::Respond,
    };
    let _ = h.state.idem.store_at_for_seat(
        cid_key,
        [7u8; 32],
        Arc::from(&b"{}"[..]),
        PositionWrite::Keep,
        owner,
        h.now(),
    );
    if mock.key_names().contains(&rk_key) {
        assert!(
            mock.pttl(&rk_key).is_some(),
            "closed root_keys must never be PERSISTed by a late write"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cell_ended_run_without_later_request_is_still_found_by_account_erase() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-cell-ended", "seat-cell-ended").await;
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let scope = scope_of(&run_id_of(&start));
    assert!(h.state.idem.head(&scope).expect("head").is_some());

    // Cell ends the run on its own with no subsequent client request.
    pools
        .desktop
        .end_roots_with(tamma_brain_protocol::internal::InternalCellDecision::Halt(
            tamma_brain_protocol::HaltReason {
                code: tamma_brain_protocol::HaltCode::RunExpired,
                message: "expired".into(),
                reason_code: None,
                open_actions: vec![],
            },
        ));

    // Account deletion finds and deletes the indexed run entries.
    let erased = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-cell-ended", "seat_id": "seat-cell-ended"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    assert_eq!(h.state.idem.head(&scope), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erased_seat_blocks_local_cache_repopulation_and_allows_new_signin() {
    let h = Harness::new();
    let c = h.client("tenant-local-cache", "seat-local-cache").await;
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let old_bearer = c.bearer.clone();

    // Erase the seat.
    let erased = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-local-cache", "seat_id": "seat-local-cache"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK);
    let cached_after_erase = h.state.auth.seats.cached_len();

    // Replaying the pre-erasure bearer is refused and does NOT repopulate
    // claims cache, rate limiter, anomaly detector, or watermark ledger.
    let rep = c.start("sample-main").await;
    assert_eq!(rep.status, StatusCode::UNAUTHORIZED, "{}", rep.body);
    assert_eq!(h.state.auth.seats.cached_len(), cached_after_erase);
    assert!(h.state.limiter.is_empty());
    assert!(h.state.anomaly.is_empty());
    let (block, _) = h.state.engine.watermarker().embed(
        "tenant-local-cache",
        "seat-local-cache",
        "step-after-erase",
        h.now(),
    );
    assert!(
        h.state.engine.watermarker().attribute(&block).is_none(),
        "watermark ledger must not record attributions for an erased seat"
    );

    // A new account (different seat id) works immediately.
    let new_seat = h.client("tenant-local-cache", "seat-local-cache-new").await;
    let s_new = new_seat.start("sample-main").await;
    assert_eq!(s_new.status, StatusCode::OK, "{}", s_new.body);

    // After the grace period expires, a fresh sign-in for the same seat id works again.
    let _ = old_bearer;
    h.advance(tamma_brain_core::auth::SEAT_ERASE_GRACE_MS + 1_000);
    assert_eq!(h.state.auth.devices.purge_erased(h.now()), 1);
    let fresh = h.client("tenant-local-cache", "seat-local-cache").await;
    let s_fresh = fresh.start("sample-main").await;
    assert_eq!(s_fresh.status, StatusCode::OK, "{}", s_fresh.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erase_seat_storage_failures_return_503_at_every_stage() {
    use std::sync::atomic::Ordering;
    use tamma_brain_core::cells::CellDirectory;
    use tamma_brain_core::github::{GitHubStore, InstallationLink, SeatRef};
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let stores = redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS);
    let cells = Arc::new(CellDirectory::with_registry(
        stores.pins.clone(),
        stores.cells.clone(),
    ));
    cells.sync_from_registry().expect("sync");
    let mut gh = tamma_brain_server::github::GitHubSettings::unconfigured();
    gh.store = stores.github.clone();
    let seat_ref = SeatRef::new("tenant-erase-fail", "seat-erase-fail").expect("seat_ref");
    stores
        .github
        .link_installation(
            99,
            &InstallationLink {
                seat: seat_ref.clone(),
                github_user_id: 42,
                linked_at_ms: 1_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("link");
    stores
        .github
        .bind_repo(99, 777, &seat_ref, 1_000)
        .expect("bind");
    let h = Harness::with(Options {
        redis: Some(stores),
        cells,
        github: gh,
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-erase-fail", "seat-erase-fail").await;
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let scope = scope_of(&run_id_of(&start));

    // Fail each storage stage by NAMED key pattern (devices, github, run_keys,
    // pins) and assert each operation was actually reached and returned 503.
    for (stage, needle) in [
        ("devices", ":dev:"),
        ("github", ":gh:"),
        ("run_keys", ":seat_runs:"),
        ("pins", ":pin:"),
    ] {
        let hits = mock.fail_matching(Some(needle));
        let resp = h
            .admin(
                Method::POST,
                "/v1/seats/erase",
                Some(json!({"tenant_id": "tenant-erase-fail", "seat_id": "seat-erase-fail"})),
            )
            .await;
        mock.fail_matching(None);
        assert!(
            hits.load(Ordering::SeqCst) >= 1,
            "stage {stage} ({needle}) must have been reached"
        );
        assert_eq!(
            resp.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "stage {stage}: expected 503, got {} {}",
            resp.status,
            resp.body
        );
        if stage == "run_keys" {
            assert!(
                mock.key_names()
                    .iter()
                    .any(|k| k.contains(":head:") || k.contains(":root_keys:")),
                "run keys should still exist after run_keys stage fails"
            );
        }
        if stage == "pins" {
            assert!(
                mock.key_names().iter().any(|k| k.contains(":pin:")),
                "tenant pin should still exist after pins stage fails"
            );
        }
    }

    // Final retry with healthy Redis succeeds cleanly for the SAME seat and
    // leaves zero run keys or pin keys behind.
    let ok = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-erase-fail", "seat_id": "seat-erase-fail"})),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(h.state.idem.head(&scope), Ok(None));
    let leftover: Vec<String> = mock
        .key_names()
        .into_iter()
        .filter(|k| {
            k.contains(":head:")
                || k.contains(":term:")
                || k.contains(":pos:")
                || k.contains(":hwm:")
                || k.contains(":idem:")
                || k.contains(":root_keys:")
                || k.contains(":seat_runs:")
                || k.contains(":seat_open:")
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "no run keys may remain after successful retry: {leftover:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_token_without_known_root_refused_before_write_at_depth_2_and_3() {
    let h = Harness::new();
    let c = h.client("tenant-nested-root", "seat-nested-root").await;
    let start = c.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK);
    let base_tok = start.body["run_token"].as_str().expect("token");
    let base_claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(base_tok)
        .expect("open");

    for depth in [2u8, 3u8] {
        let mut legacy = base_claims.clone();
        legacy.run_id = Uuid::new_v4();
        legacy.parent_run_id = Some(Uuid::new_v4());
        legacy.root_run_id = None;
        legacy.depth = depth;
        let scope = *legacy.run_id.as_bytes();
        let sealed = h.state.engine.tokens().seal(&legacy).expect("seal");

        let resp = c.next(&json!(sealed), 1, "plan", receipt(&["plan"])).await;
        assert_eq!(
            resp.status,
            StatusCode::NOT_FOUND,
            "depth {depth} without known root must return 404: {}",
            resp.body
        );
        assert_eq!(resp.body["code"], "unknown_instance");
        assert_eq!(h.state.idem.head(&scope), Ok(None));
        assert_eq!(h.state.idem.high_water(&scope, h.now()), Ok(None));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_by_run_id_keeps_head_for_proof_expires_on_day_eight_and_erases_cleanly() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let short_ttl_ms = 250;
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), short_ttl_ms)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let owner = h.client("tenant-cbyid", "seat-cbyid").await;
    let s1 = owner.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = run_id_of(&s1);
    let tok1 = s1.body["run_token"].clone();

    // Cancel by run_id keeps head until the closing deadline so the computer
    // holding the token still receives the one cancelled proof.
    let can1 = owner
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    assert_eq!(can1.status, StatusCode::OK, "{}", can1.body);
    // Continue by run_id after cancel-by-id must still find the head and
    // answer 200 already_ended (cancelled), never 404 unknown_instance.
    let cont1 = owner
        .post("/v1/workflows/continue", json!({"run_id": rid1}))
        .await;
    assert_eq!(cont1.status, StatusCode::OK, "{}", cont1.body);
    assert_eq!(cont1.body["outcome"], "already_ended", "{}", cont1.body);
    assert_eq!(cont1.body["ended_code"], "cancelled", "{}", cont1.body);
    let proof1 = owner
        .post("/v1/workflows/cancel", json!({"run_token": tok1}))
        .await;
    assert_eq!(proof1.status, StatusCode::OK, "{}", proof1.body);
    assert_eq!(proof1.body["decision"]["body"]["code"], "cancelled");
    let proof1_again = owner
        .post("/v1/workflows/cancel", json!({"run_token": tok1}))
        .await;
    assert_eq!(proof1_again.raw, proof1.raw, "same proof bytes");

    // Day 8: after retention expires, cancel with the token gets 409 instance_finished.
    let s2 = owner.start("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = run_id_of(&s2);
    let tok2 = s2.body["run_token"].clone();
    let can2 = owner
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(can2.status, StatusCode::OK, "{}", can2.body);
    tokio::time::sleep(std::time::Duration::from_millis(short_ttl_ms + 100)).await;
    let day8 = owner
        .post("/v1/workflows/cancel", json!({"run_token": tok2}))
        .await;
    assert_eq!(day8.status, StatusCode::CONFLICT, "{}", day8.body);
    assert_eq!(day8.body["code"], "instance_finished");

    // Erase right after cancel-by-id leaves zero run keys behind.
    let s3 = owner.start("sample-main").await;
    assert_eq!(s3.status, StatusCode::OK);
    let rid3 = run_id_of(&s3);
    let can3 = owner
        .post("/v1/workflows/open/cancel", json!({"run_id": rid3}))
        .await;
    assert_eq!(can3.status, StatusCode::OK, "{}", can3.body);
    let erased = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-cbyid", "seat_id": "seat-cbyid"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    let leftover: Vec<String> = mock
        .key_names()
        .into_iter()
        .filter(|k| {
            k.contains(":head:")
                || k.contains(":term:")
                || k.contains(":pos:")
                || k.contains(":hwm:")
                || k.contains(":idem:")
                || k.contains(":root_keys:")
                || k.contains(":seat_runs:")
                || k.contains(":seat_open:")
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "erase right after cancel-by-id must leave no run keys: {leftover:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_root_failure_returns_503_on_cancel_open_and_continue() {
    use std::sync::atomic::Ordering;
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-close503", "seat-close503").await;
    let s1 = c.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = run_id_of(&s1);

    // 1. cancel_open_run: fail on root_keys (reached during close_root / claim) -> 503.
    let hits1 = mock.fail_matching(Some(":root_keys:"));
    let can = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    mock.fail_matching(None);
    assert!(
        hits1.load(Ordering::SeqCst) >= 1,
        "close_root must be reached"
    );
    assert_eq!(
        can.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "close_root failure on cancel_open_run must return 503: {}",
        can.body
    );

    // 2. continue_run when cell reports instance_finished: fail on root_keys -> 503.
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = run_id_of(&s2);
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let hits2 = mock.fail_matching(Some(":root_keys:"));
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid2}))
        .await;
    mock.fail_matching(None);
    assert!(
        hits2.load(Ordering::SeqCst) >= 1,
        "close_root on continue must be reached"
    );
    assert_eq!(
        cont.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "close_root failure on continue_run must return 503: {}",
        cont.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_write_crossing_root_deadline_is_refused_in_memory() {
    let store = InMemoryIdempotencyStore::new(60_000).with_terminal_ttl(5_000);
    let root = *Uuid::new_v4().as_bytes();
    let child = *Uuid::new_v4().as_bytes();
    let root_owner = RunOwner {
        tenant: "t-im4",
        seat: "s-im4",
        root_scope: root,
        is_root: true,
    };
    let child_owner = RunOwner {
        tenant: "t-im4",
        seat: "s-im4",
        root_scope: root,
        is_root: false,
    };
    assert_eq!(
        store.head_start_for_seat(&root, "tok-r", 0, root_owner),
        Ok(true)
    );
    store.close_root(root_owner, 1_000).expect("close");
    store.purge_expired(7_000);

    assert_eq!(
        store.head_note_for_seat(&child, "tok-c", 0, child_owner),
        Ok(false),
        "child head write after expired root must be refused in memory"
    );
    let k = IdemKey {
        scope: child,
        step_seq: 1,
        op: Op::NextStep,
    };
    let res = store.store_at_for_seat(
        k,
        [2u8; 32],
        Arc::from(&b"{}"[..]),
        PositionWrite::Keep,
        child_owner,
        7_000,
    );
    assert!(
        !matches!(res, IdemOutcome::Miss),
        "child store write after expired root must be refused in memory, got {res:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_run_on_closed_gateway_root_while_cell_is_open_returns_409_instance_finished() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-g12", "seat-g12").await;
    let s = c.start("sample-main").await;
    assert_eq!(s.status, StatusCode::OK);
    let rid = run_id_of(&s);
    let scope = scope_of(&rid);

    // Close the root in the gateway while the cell still thinks the run is open.
    h.state
        .idem
        .close_root(
            RunOwner {
                tenant: "tenant-g12",
                seat: "seat-g12",
                root_scope: scope,
                is_root: true,
            },
            h.now(),
        )
        .expect("close");

    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(
        cont.status,
        StatusCode::CONFLICT,
        "closed gateway root on continue must return 409 instance_finished, got {} {}",
        cont.status,
        cont.body
    );
    assert_eq!(cont.body["code"], "instance_finished", "{}", cont.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erased_seat_maps_drain_after_grace_period_for_10k_seats() {
    let h = Harness::new();
    let now = h.now();
    let until = now + tamma_brain_core::auth::SEAT_ERASE_GRACE_MS;
    for i in 0..10_000usize {
        let tenant = format!("t-10k-{}", i % 100);
        let seat = format!("s-10k-{i}");
        let key = format!("{tenant}:{seat}");
        h.state.auth.seats.forget_seat_until(&tenant, &seat, until);
        h.state.limiter.forget_until(&key, until);
        h.state.anomaly.forget_until(&key, until);
        h.state
            .engine
            .watermarker()
            .forget_seat_until(&tenant, &seat, until);
    }
    assert_eq!(h.state.auth.seats.erased_len(), 10_000);
    assert_eq!(h.state.limiter.erased_len(), 10_000);
    assert_eq!(h.state.anomaly.erased_len(), 10_000);
    assert_eq!(h.state.engine.watermarker().erased_len(), 10_000);

    // Advance past the grace period and run the maintenance purges.
    let after = until + 1;
    h.state.auth.seats.purge_expired(after);
    h.state.limiter.purge_idle(after);
    h.state.anomaly.purge_idle(after);
    h.state.engine.watermarker().purge_erased(after);

    assert_eq!(h.state.auth.seats.erased_len(), 0);
    assert_eq!(h.state.limiter.erased_len(), 0);
    assert_eq!(h.state.anomaly.erased_len(), 0);
    assert_eq!(h.state.engine.watermarker().erased_len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_and_cell_endings_keep_head_until_root_deadline() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-h1", "seat-h1").await;

    // 1. Ordinary step ending (next-step -> complete) keeps head until deadline.
    let s1 = c.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let scope1 = scope_of(&run_id_of(&s1));
    let mut cur1 = Cursor::from_start(&s1);
    let (k1, _) = cur1.step(&c, receipt(&["plan"])).await;
    assert_eq!(k1, "execute");
    let (k2, done) = cur1.step(&c, receipt(&["test_report"])).await;
    assert_eq!(k2, "complete", "{}", done.body);
    assert!(
        h.state.idem.head(&scope1).expect("head").is_some(),
        "ordinary ending must keep head until root deadline"
    );

    // 2. Cell-ended cancel (own_ending) keeps head until deadline.
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let scope2 = scope_of(&run_id_of(&s2));
    let can = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s2.body["run_token"]}),
        )
        .await;
    assert_eq!(can.status, StatusCode::OK, "{}", can.body);
    assert!(
        h.state.idem.head(&scope2).expect("head").is_some(),
        "cell ending (own_ending) must keep head until root deadline"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_by_id_checks_stored_ending_and_saves_outcome_after_cell_removes_run() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-h3", "seat-h3").await;
    let s = c.start_v2("sample-main").await;
    assert_eq!(s.status, StatusCode::OK);
    let rid = run_id_of(&s);

    // Cancel by run id while the cell has the run.
    let can = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
        .await;
    assert_eq!(can.status, StatusCode::OK, "{}", can.body);
    assert_eq!(can.body["outcome"], "cancelled");

    // Simulate cell removing the run (cell now returns 404 unknown_instance).
    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let can_after = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
        .await;
    assert_eq!(
        can_after.status,
        StatusCode::OK,
        "cancel_open_run must use saved ending after cell deletes run: {}",
        can_after.body
    );
    assert_eq!(can_after.body["outcome"], "cancelled");

    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let cont_after = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(
        cont_after.status,
        StatusCode::OK,
        "continue_run must use saved ending after cell deletes run: {}",
        cont_after.body
    );
    assert_eq!(cont_after.body["outcome"], "already_ended");
    assert_eq!(cont_after.body["ended_code"], "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_run_keys_cli_refuses_multiple_empty_or_unreadable_client_list_and_accepts_one() {
    let mock = MockRedis::start().expect("mock");
    let prefix = "tamma:brain:v1";
    let stores = redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS);
    let sc: [u8; 16] = rand::random();
    let own = RunOwner {
        tenant: "t-cli",
        seat: "s-cli",
        root_scope: sc,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&sc, "tok", 0, own),
        Ok(true)
    );
    let bin = env!("CARGO_BIN_EXE_tamma-brain-server");

    for (label, reply) in [
        (
            "two clients",
            Some(b"id=1 addr=127.0.0.1:1\nid=2 addr=127.0.0.1:2\n".to_vec()),
        ),
        ("empty", Some(Vec::new())),
        ("unreadable", Some(b"not-a-client-list\n".to_vec())),
        ("error", None),
    ] {
        mock.set_client_list_reply(reply);
        let out = std::process::Command::new(bin)
            .args(["clear-run-keys", "--delete"])
            .env("TAMMA_BRAIN_REDIS_URL", mock.url())
            .env("TAMMA_BRAIN_REDIS_PREFIX", prefix)
            .output()
            .expect("run bin");
        assert!(
            !out.status.success(),
            "clear-run-keys --delete must fail for CLIENT LIST={label}"
        );
        assert!(
            stores.idempotency.head(&sc).expect("head").is_some(),
            "keys must stay untouched when CLIENT LIST={label}"
        );
    }

    // One valid client line succeeds and deletes every run key.
    mock.set_client_list_reply(Some(b"id=1 addr=127.0.0.1:1\n".to_vec()));
    let out = std::process::Command::new(bin)
        .args(["clear-run-keys", "--delete"])
        .env("TAMMA_BRAIN_REDIS_URL", mock.url())
        .env("TAMMA_BRAIN_REDIS_PREFIX", prefix)
        .output()
        .expect("run bin");
    assert!(
        out.status.success(),
        "clear-run-keys --delete must succeed with 1 valid client: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stores.idempotency.head(&sc), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_cell_finished_closes_root_while_unknown_instance_never_does() {
    use std::sync::atomic::Ordering;
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-h2", "seat-h2").await;

    // 1. UnknownInstance NEVER closes the root on next_step, respond, continue, or cancel.
    // Check both key existence AND pttl == None (distinguishing PTTL -1 persistent from -2 deleted).
    let s1 = c.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = run_id_of(&s1);
    let rk1 = format!("tamma:brain:v1:root_keys:{}", hex::encode(scope_of(&rid1)));
    let assert_root_open_persistent = |label: &str| {
        assert!(
            mock.key_names().contains(&rk1),
            "{label}: root_keys must still exist (not deleted / PTTL -2)"
        );
        assert!(
            mock.pttl(&rk1).is_none(),
            "{label}: UnknownInstance must NEVER set a TTL on root_keys (must stay PTTL -1)"
        );
    };
    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let r1_next = c
        .next(&s1.body["run_token"], 1, "plan", receipt(&["plan"]))
        .await;
    assert_eq!(r1_next.status, StatusCode::NOT_FOUND, "{}", r1_next.body);
    assert_eq!(r1_next.body["code"], "unknown_instance");
    assert_root_open_persistent("next_step");

    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let r1_resp = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": s1.body["run_token"], "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(r1_resp.status, StatusCode::NOT_FOUND, "{}", r1_resp.body);
    assert_eq!(r1_resp.body["code"], "unknown_instance");
    assert_root_open_persistent("respond");

    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let r1_cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid1}))
        .await;
    assert_eq!(r1_cont.status, StatusCode::NOT_FOUND, "{}", r1_cont.body);
    assert_root_open_persistent("continue");

    pools.desktop.fail_next_with_error(404, "unknown_instance");
    let r1_can = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s1.body["run_token"]}),
        )
        .await;
    assert_eq!(r1_can.status, StatusCode::NOT_FOUND, "{}", r1_can.body);
    assert_root_open_persistent("cancel");

    // 2. Explicit InstanceFinished on cancel closes root (and returns 503 on store error).
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let rk2 = format!(
        "tamma:brain:v1:root_keys:{}",
        hex::encode(scope_of(&run_id_of(&s2)))
    );
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let hits2 = mock.fail_matching(Some(":root_keys:"));
    let r2_fail = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s2.body["run_token"]}),
        )
        .await;
    mock.fail_matching(None);
    assert!(hits2.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        r2_fail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        r2_fail.body
    );

    pools.desktop.fail_next_with_error(409, "instance_finished");
    let r2_ok = c
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": s2.body["run_token"]}),
        )
        .await;
    assert_eq!(r2_ok.status, StatusCode::CONFLICT, "{}", r2_ok.body);
    assert!(
        mock.pttl(&rk2).is_some(),
        "cancel InstanceFinished must close root"
    );

    // 3. events (409 instance_finished AND run.finished event), evaluate, and
    // orc_decide all close the root; a failed follow-up after next_step
    // InstanceFinished does not undo the close.
    let s3 = c.start_v2("sample-main").await;
    assert_eq!(s3.status, StatusCode::OK);
    let rk3 = format!(
        "tamma:brain:v1:root_keys:{}",
        hex::encode(scope_of(&run_id_of(&s3)))
    );
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let ev = c
        .post(
            "/v1/workflows/events",
            json!({"run_token": s3.body["run_token"]}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::CONFLICT, "{}", ev.body);
    assert!(
        mock.pttl(&rk3).is_some(),
        "events InstanceFinished must close root"
    );

    let s3b = c.start_v2("sample-main").await;
    assert_eq!(s3b.status, StatusCode::OK);
    let rid3b = run_id_of(&s3b);
    let rk3b = format!("tamma:brain:v1:root_keys:{}", hex::encode(scope_of(&rid3b)));
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "protocol_version": "v2",
            "run_id": rid3b,
            "workflow_version": "1",
            "events": [{
                "seq": 1,
                "at_ms": h.now(),
                "kind": "run.finished",
                "outcome": "succeeded"
            }]
        }),
    );
    let ev_fin = c
        .post(
            "/v1/workflows/events",
            json!({"run_token": s3b.body["run_token"]}),
        )
        .await;
    assert_eq!(ev_fin.status, StatusCode::OK, "{}", ev_fin.body);
    assert!(
        mock.pttl(&rk3b).is_some(),
        "events returning run.finished must close root"
    );

    let s3c = c.start_v2("sample-main").await;
    assert_eq!(s3c.status, StatusCode::OK);
    let rk3c = format!(
        "tamma:brain:v1:root_keys:{}",
        hex::encode(scope_of(&run_id_of(&s3c)))
    );
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let eval_fin = c
        .post(
            "/v1/workflows/evaluate",
            json!({
                "run_token": s3c.body["run_token"],
                "kind": "ambiguity",
                "autonomy": "supervised"
            }),
        )
        .await;
    assert_eq!(eval_fin.status, StatusCode::CONFLICT, "{}", eval_fin.body);
    assert!(
        mock.pttl(&rk3c).is_some(),
        "evaluate InstanceFinished must close root"
    );

    let s3d = c.start_v2("sample-main").await;
    assert_eq!(s3d.status, StatusCode::OK);
    let rk3d = format!(
        "tamma:brain:v1:root_keys:{}",
        hex::encode(scope_of(&run_id_of(&s3d)))
    );
    pools.desktop.fail_next_with_error(409, "instance_finished");
    let orc_fin = c
        .post(
            "/v1/orc/decide",
            json!({
                "run_token": s3d.body["run_token"],
                "providers": [],
                "budget": "standard"
            }),
        )
        .await;
    assert_eq!(orc_fin.status, StatusCode::CONFLICT, "{}", orc_fin.body);
    assert!(
        mock.pttl(&rk3d).is_some(),
        "orc_decide InstanceFinished must close root"
    );

    let s4 = c.start_v2("sample-main").await;
    assert_eq!(s4.status, StatusCode::OK);
    let rk4 = format!(
        "tamma:brain:v1:root_keys:{}",
        hex::encode(scope_of(&run_id_of(&s4)))
    );
    pools.desktop.fail_next_with_error(409, "instance_finished");
    pools.desktop.fail_next_with(503);
    let ns_follow_fail = c
        .next(&s4.body["run_token"], 1, "plan", receipt(&["plan"]))
        .await;
    assert_eq!(
        ns_follow_fail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        ns_follow_fail.body
    );
    assert!(
        mock.pttl(&rk4).is_some(),
        "failed follow-up call after next_step InstanceFinished must NOT undo root close"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_open_run_repeat_preserves_outcome_and_actions_on_v1_and_v2_and_refuses_child() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-l5", "seat-l5").await;

    // 1. v1 and v2 runs: cancel_open_run with done_actions + open_actions ->
    // second cancel_open_run returns the exact same outcome and action lists.
    for is_v2 in [false, true] {
        let s = if is_v2 {
            c.start_v2("sample-main").await
        } else {
            c.start("sample-main").await
        };
        assert_eq!(s.status, StatusCode::OK, "{}", s.body);
        let rid = run_id_of(&s);
        let tok = s.body["run_token"].as_str().expect("token");
        let claims = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(tok)
            .expect("open");
        let inst = claims
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();
        pools.desktop.fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": inst,
                "bookmark_token": format!("done:{inst}"),
                "workflow_version": claims.workflow_version,
                "pack_version": claims.pack_version,
                "decision": {
                    "kind": "halt",
                    "body": {
                        "code": "cancelled",
                        "message": "cancelled by user",
                        "open_actions": ["merge_pull_request"]
                    }
                },
                "done_actions": ["push"]
            }),
        );
        let first = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
            .await;
        assert_eq!(first.status, StatusCode::OK, "v2={is_v2}: {}", first.body);
        assert_eq!(first.body["outcome"], "cancelled", "v2={is_v2}");
        assert_eq!(first.body["done_actions"], json!(["push"]), "v2={is_v2}");
        assert_eq!(
            first.body["open_actions"],
            json!(["merge_pull_request"]),
            "v2={is_v2}"
        );

        let second = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
            .await;
        assert_eq!(second.status, StatusCode::OK, "v2={is_v2}: {}", second.body);
        assert_eq!(second.body["outcome"], first.body["outcome"], "v2={is_v2}");
        assert_eq!(
            second.body["done_actions"], first.body["done_actions"],
            "v2={is_v2}"
        );
        assert_eq!(
            second.body["open_actions"], first.body["open_actions"],
            "v2={is_v2}"
        );
    }

    // 2. Child run id on /v1/workflows/open/cancel (root-only route) is refused
    // BEFORE contacting any cell (injecting 500 on the cell proves 0 cell calls).
    let fan = c.start_v2("fanout-review").await;
    assert_eq!(fan.status, StatusCode::OK);
    let mut cur = Cursor::from_start(&fan);
    let (d, spawned) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(d, "spawn_sub_workflows");
    let child_id = spawned.body["decision"]["body"]["children"][0]["child_run_id"]
        .as_str()
        .expect("child_run_id");
    pools.desktop.fail_next_with(500);
    let child_cancel = c
        .post("/v1/workflows/open/cancel", json!({"run_id": child_id}))
        .await;
    assert_eq!(
        child_cancel.status,
        StatusCode::NOT_FOUND,
        "child run id on root-only open/cancel must be refused without calling cell: {}",
        child_cancel.body
    );
    assert_eq!(child_cancel.body["code"], "unknown_instance");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erased_seat_between_auth_and_placement_refuses_start_and_catalog_without_pin() {
    use tamma_brain_core::auth::AuthContext;
    use tamma_brain_protocol::StartRunRequest;
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let pools = cell::Pools::start();
        let stores = mock
            .as_ref()
            .map(|m| redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS));
        if !use_redis {
            let dev = Arc::new(InMemoryDeviceRegistry::new(4));
            let pins = Arc::new(
                tamma_brain_core::cells::InMemoryTenantCellStore::new().with_devices(dev.clone()),
            );
            let dir = Arc::new(tamma_brain_core::cells::CellDirectory::new(pins));
            pools.join(&dir);
            dev.erase_seat("t-m1-mem", "s-m1-mem", 1_000)
                .expect("erase");
            assert!(matches!(
                dir.assign_tenant_for_seat(CellPool::Desktop, "t-m1-mem", "s-m1-mem"),
                Err(tamma_brain_core::CoreError::Unauthorized(_))
            ));
            assert_eq!(dir.pinned_cell(CellPool::Desktop, "t-m1-mem"), None);
            continue;
        }
        let s = stores.expect("redis");
        let cells = Arc::new(tamma_brain_core::cells::CellDirectory::with_registry(
            s.pins.clone(),
            s.cells.clone(),
        ));
        cells.sync_from_registry().expect("sync");
        let h = Harness::with(Options {
            redis: Some(s),
            cells,
            pools: Some(pools.clone()),
            ..Options::default()
        });
        // Erase the seat BEFORE calling backend.start and backend.catalog with
        // an already-authenticated AuthContext (simulating erase between auth
        // and tenant placement).
        h.state
            .auth
            .devices
            .erase_seat("t-m1-red", "s-m1-red", h.now())
            .expect("erase");
        let ctx = AuthContext {
            tenant_id: "t-m1-red".into(),
            seat_id: "s-m1-red".into(),
            device_id: "dev-1".into(),
            seat_tier: SeatTier::Pro,
            pool: CellPool::Desktop,
            test_seat: false,
        };
        let start_req = StartRunRequest {
            workflow_id: "sample-main".into(),
            issue: serde_json::from_value(issue()).expect("issue"),
            protocol_version: Some("v2".into()),
            capabilities: Some(vec!["optional_max_turns".into()]),
            run_context: None,
            inputs: None,
            measured_failure: None,
            client_request_id: None,
        };
        let start_res = h.state.backend.start(&ctx, &start_req, h.now()).await;
        assert!(
            matches!(start_res, Err(tamma_brain_core::CoreError::Unauthorized(_))),
            "start for erased seat must return Unauthorized, got {start_res:?}"
        );
        let cat_res = h.state.backend.catalog(&ctx, &start_req, h.now()).await;
        assert!(
            matches!(cat_res, Err(tamma_brain_core::CoreError::Unauthorized(_))),
            "catalog for erased seat must return Unauthorized, got {cat_res:?}"
        );
        assert_eq!(
            h.state.cells.pinned_cell(CellPool::Desktop, "t-m1-red"),
            None,
            "neither start nor catalog may create a tenant pin for an erased seat"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_by_id_race_with_step_and_token_cancel_preserves_actions_and_erases() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let stores = redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS);
    let close_sha = stores.shared.root_close_script_hash().to_string();
    let h = Harness::with(Options {
        redis: Some(stores),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-m34", "seat-m34").await;

    // 1. Cancel-by-id finishes in a single atomic script (no separate root_close
    // call between proof and cancel_meta), and a racing next-step gets a valid
    // 200 JSON answer (no 500 in deliver) because `term` stays pure JSON.
    let s1 = c.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = run_id_of(&s1);
    let scope1 = scope_of(&rid1);
    let tok1 = s1.body["run_token"].clone();
    let close_hits = mock.fail_matching(Some(&close_sha));
    let can1 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    mock.fail_matching(None);
    assert_eq!(can1.status, StatusCode::OK, "{}", can1.body);
    assert_eq!(
        close_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "cancel-by-id must commit proof, close, and cancel_meta in one script"
    );
    assert!(h.state.idem.cancel_meta(&scope1).expect("meta").is_some());
    let racing_step = c.next(&tok1, 1, "plan", receipt(&["plan"])).await;
    assert_eq!(
        racing_step.status,
        StatusCode::OK,
        "racing step after cancel-by-id must not 500: {}",
        racing_step.body
    );
    assert_eq!(racing_step.body["decision"]["kind"], "halt");
    assert_eq!(racing_step.body["decision"]["body"]["code"], "cancelled");

    // 2. Run finishes via normal step (term exists, cancel_meta is absent):
    //    - If the cell cannot be reached, cancel-by-id returns 503 (never guesses
    //      from stored_term).
    //    - When the cell answers with action lists, the real path persists
    //      cancel_meta and returns outcome + done_actions + open_actions on
    //      first AND repeated calls.
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = run_id_of(&s2);
    let scope2 = scope_of(&rid2);
    let mut cur2 = Cursor::from_start(&s2);
    let (d2a, _) = cur2.step(&c, receipt(&["plan"])).await;
    assert_eq!(d2a, "execute");
    let (d2b, _) = cur2.step(&c, receipt(&["patch"])).await;
    assert_eq!(d2b, "complete");
    assert!(h.state.idem.terminal(&scope2).expect("term").is_some());
    assert_eq!(h.state.idem.cancel_meta(&scope2), Ok(None));

    // Cell unreachable while cancel_meta is absent -> must return 503, not guess.
    pools.desktop.fail_next_with(503);
    let unavail = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(
        unavail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "missing cancel_meta with unreachable cell must return 503: {}",
        unavail.body
    );

    // Cell answers with action lists -> real path persists cancel_meta.
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": format!("inst-{rid2}"),
            "bookmark_token": format!("done-{rid2}"),
            "workflow_version": "1",
            "pack_version": "1",
            "decision": {
                "kind": "halt",
                "body": {
                    "code": "cancelled",
                    "message": "cancelled by user",
                    "open_actions": ["merge_pull_request"]
                }
            },
            "ended_by_cell": true,
            "done_actions": ["push"]
        }),
    );
    let rep1 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(rep1.status, StatusCode::OK, "{}", rep1.body);
    assert_eq!(rep1.body["outcome"], "cancelled");
    assert_eq!(rep1.body["done_actions"], json!(["push"]));
    assert_eq!(rep1.body["open_actions"], json!(["merge_pull_request"]));
    assert!(h.state.idem.cancel_meta(&scope2).expect("meta").is_some());

    // Repeated cancel-by-id is served from stored cancel_meta without calling the cell.
    let rep2 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(rep2.status, StatusCode::OK, "{}", rep2.body);
    assert_eq!(rep2.body["outcome"], "cancelled");
    assert_eq!(rep2.body["done_actions"], json!(["push"]));
    assert_eq!(rep2.body["open_actions"], json!(["merge_pull_request"]));

    // 3. Token cancel on a v1 run records cancel_meta atomically with the proof,
    // preserving outcome="cancelled" and action lists for later cancel-by-id.
    let s3 = c.start("sample-main").await;
    assert_eq!(s3.status, StatusCode::OK);
    let rid3 = run_id_of(&s3);
    let scope3 = scope_of(&rid3);
    let tok3 = s3.body["run_token"].as_str().expect("token").to_string();
    let claims3 = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(&tok3)
        .expect("open v1");
    let inst3 = claims3
        .cell
        .as_ref()
        .expect("cursor")
        .elsa_instance_id
        .clone();
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": inst3,
            "bookmark_token": format!("done-{rid3}"),
            "workflow_version": claims3.workflow_version,
            "pack_version": claims3.pack_version,
            "decision": {
                "kind": "halt",
                "body": {
                    "code": "cancelled",
                    "message": "cancelled by user",
                    "open_actions": ["open_pr"]
                }
            },
            "ended_by_cell": true,
            "done_actions": ["commit"]
        }),
    );
    let tok_can_v1 = c
        .post("/v1/workflows/cancel", json!({"run_token": tok3}))
        .await;
    assert_eq!(tok_can_v1.status, StatusCode::OK, "{}", tok_can_v1.body);
    assert!(h.state.idem.terminal(&scope3).expect("term").is_some());
    assert!(h.state.idem.cancel_meta(&scope3).expect("meta").is_some());

    let rep_v1 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid3}))
        .await;
    assert_eq!(rep_v1.status, StatusCode::OK, "{}", rep_v1.body);
    assert_eq!(rep_v1.body["outcome"], "cancelled");
    assert_eq!(rep_v1.body["done_actions"], json!(["commit"]));
    assert_eq!(rep_v1.body["open_actions"], json!(["open_pr"]));

    // Erase removes cancel_meta and scope_owner keys for all runs.
    let erased = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-m34", "seat_id": "seat-m34"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    assert_eq!(h.state.idem.cancel_meta(&scope1), Ok(None));
    assert_eq!(h.state.idem.cancel_meta(&scope2), Ok(None));
    assert_eq!(h.state.idem.cancel_meta(&scope3), Ok(None));
    assert!(
        !mock
            .key_names()
            .iter()
            .any(|k| k.contains(":cancel_meta:") || k.contains(":scope_owner:")),
        "erase must remove cancel_meta and scope_owner keys: {:?}",
        mock.key_names()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_at_wait_terminal_without_ended_by_cell_closes_root_without_second_proof() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-m5", "seat-m5").await;
    let start = c
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": c.device_id,
                    "thread_id": "thr-m5",
                    "project_id": "proj-m5",
                    "origin": "chat",
                },
            }),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let rid = run_id_of(&start);
    let scope = scope_of(&rid);
    let rk = format!("tamma:brain:v1:root_keys:{}", hex::encode(scope));
    let mut cur = Cursor::from_start(&start);
    let mut r = receipt(&["plan"]);
    r["requirements"] = json!({"verdict": "clarify"});
    let (d, wait_resp) = cur.step(&c, r).await;
    assert_eq!(d, "await_human", "{}", wait_resp.body);
    let wait_tok = cur.run_token.as_str().expect("token");
    let claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(wait_tok)
        .expect("open");
    let inst = claims
        .cell
        .as_ref()
        .expect("cursor")
        .elsa_instance_id
        .clone();

    // Cell returns a terminal directive WITHOUT `ended_by_cell` (e.g. an answer
    // ended the run in the cell, but its reply never committed to the gateway).
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": inst,
            "bookmark_token": format!("done:{inst}"),
            "workflow_version": claims.workflow_version,
            "pack_version": claims.pack_version,
            "decision": {
                "kind": "escalate",
                "body": {
                    "stage_id": "plan",
                    "reason_code": "user_aborted",
                    "message": "stopped"
                }
            }
        }),
    );
    let res = c
        .post(
            "/v1/workflows/respond",
            json!({"run_token": wait_tok, "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.body);
    assert_eq!(h.state.idem.terminal(&scope), Ok(None));
    assert!(
        mock.pttl(&rk).is_some(),
        "terminal directive at human wait without ended_by_cell must close the root"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_with_clock_set_back_raises_child_and_grandchild_heads() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-m2", "seat-m2").await;
    let start = c.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK);
    let parent_id = run_id_of(&start);
    let parent_scope = scope_of(&parent_id);
    let mut cur = Cursor::from_start(&start);
    let (d, spawned) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(d, "spawn_sub_workflows", "{}", spawned.body);
    let child_id = spawned.body["decision"]["body"]["children"][0]["child_run_id"]
        .as_str()
        .expect("child_run_id")
        .to_string();
    let child_tok = spawned.body["decision"]["body"]["children"][0]["child_run_token"]
        .as_str()
        .expect("child_run_token")
        .to_string();
    let child_scope = scope_of(&child_id);
    let mut child_claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(&child_tok)
        .expect("open child");

    // Seed a grandchild waiting under the child with a future `since_ms`
    // (simulating the gateway clock being set back after the grandchild continued).
    let grand_id = Uuid::new_v4();
    let grand_scope = *grand_id.as_bytes();
    let future_since = h.now() + 60_000;
    let mut grand_claims = child_claims.clone();
    grand_claims.run_id = grand_id;
    grand_claims.parent_run_id = Some(Uuid::parse_str(&child_id).expect("uuid"));
    grand_claims.root_run_id = Some(Uuid::parse_str(&parent_id).expect("uuid"));
    grand_claims.depth = 2;
    grand_claims.continued_at_ms = future_since;
    let grand_old_tok = h.state.engine.tokens().seal(&grand_claims).expect("seal");

    child_claims.pending_children = vec![grand_id];
    child_claims.continued_at_ms = 0;
    let child_with_grand_tok = h.state.engine.tokens().seal(&child_claims).expect("seal");
    let child_owner = RunOwner {
        tenant: "tenant-m2",
        seat: "seat-m2",
        root_scope: parent_scope,
        is_root: false,
    };
    assert_eq!(
        h.state
            .idem
            .head_note_for_seat(&child_scope, &child_with_grand_tok, 0, child_owner),
        Ok(true)
    );
    assert_eq!(
        h.state
            .idem
            .head_renew_for_seat(&grand_scope, &grand_old_tok, future_since, child_owner),
        Ok(true)
    );

    let parent_head_tok = h
        .state
        .idem
        .head(&parent_scope)
        .expect("head")
        .expect("some")
        .token;
    let parent_claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(&parent_head_tok)
        .expect("open parent");
    let parent_cursor = parent_claims.cell.as_ref().expect("cursor");
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": parent_cursor.elsa_instance_id,
            "bookmark_token": parent_cursor.bookmark_token,
            "workflow_version": parent_claims.workflow_version,
            "pack_version": parent_claims.pack_version,
            "decision": {
                "kind": "spawn_sub_workflows",
                "body": {
                    "stage_id": parent_cursor.stage_id,
                    "await_all": true,
                    "children": [],
                    "child_states": [{
                        "child_run_id": child_claims.cell.as_ref().expect("c").elsa_instance_id,
                        "state": "running"
                    }]
                }
            }
        }),
    );

    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": parent_id}))
        .await;
    assert_eq!(cont.status, StatusCode::OK, "{}", cont.body);
    assert_eq!(cont.body["outcome"], "continued");

    let grand_head = h
        .state
        .idem
        .head(&grand_scope)
        .expect("grand head")
        .expect("some");
    assert!(
        grand_head.since_ms > future_since,
        "grandchild head since_ms ({}) must be raised past its prior future_since ({future_since})",
        grand_head.since_ms
    );
    let old_child_req = c
        .next(&json!(child_tok), 1, "review", receipt(&["review"]))
        .await;
    assert_eq!(
        old_child_req.status,
        StatusCode::CONFLICT,
        "old child token must be refused: {}",
        old_child_req.body
    );
    assert_eq!(old_child_req.body["code"], "conflict");
    assert_eq!(old_child_req.body["reason"], "token_replaced");

    let old_grand_req = c
        .next(&json!(grand_old_tok), 1, "review", receipt(&["review"]))
        .await;
    assert_eq!(
        old_grand_req.status,
        StatusCode::CONFLICT,
        "old grandchild token must be refused: {}",
        old_grand_req.body
    );
    assert_eq!(old_grand_req.body["code"], "conflict");
    assert_eq!(old_grand_req.body["reason"], "token_replaced");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_ending_storage_failure_is_not_swallowed_on_cancel_open_and_continue() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let stores = redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS);
    let term_script_sha = stores.shared.terminal_claim_script_hash().to_string();
    let h = Harness::with(Options {
        redis: Some(stores),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-l3", "seat-l3").await;

    // Fail ONLY the terminal claim write (not head_and_terminal or close_root):
    // cancel_open_run must return 503 instead of swallowing own_ending's error.
    let s1 = c.start_v2("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK);
    let rid1 = run_id_of(&s1);
    let hits1 = mock.fail_matching(Some(&term_script_sha));
    let can = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    mock.fail_matching(None);
    assert!(
        hits1.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "terminal_claim_script must be reached"
    );
    assert_eq!(
        can.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "storage error in own_ending on cancel_open_run must return 503, not fall back: {}",
        can.body
    );

    // Same for continue_run when the cell returns a real ending.
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK);
    let rid2 = run_id_of(&s2);
    pools
        .desktop
        .end_roots_with(tamma_brain_protocol::internal::InternalCellDecision::Halt(
            tamma_brain_protocol::HaltReason {
                code: tamma_brain_protocol::HaltCode::RunExpired,
                message: "expired".into(),
                reason_code: None,
                open_actions: vec![],
            },
        ));
    let hits2 = mock.fail_matching(Some(&term_script_sha));
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": rid2}))
        .await;
    mock.fail_matching(None);
    assert!(
        hits2.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "terminal_claim_script on continue must be reached"
    );
    assert_eq!(
        cont.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "storage error in own_ending on continue_run must return 503, not fall back: {}",
        cont.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_storage_failure_returns_503_before_ownership_change() {
    use std::sync::atomic::Ordering;
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-h4", "seat-h4").await;
    let s = c.start_v2("subflow-parent").await;
    assert_eq!(s.status, StatusCode::OK);
    let rid = run_id_of(&s);
    let scope = scope_of(&rid);
    let mut cur = Cursor::from_start(&s);
    let (kind, spawn) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let child_id = spawn.body["decision"]["body"]["children"][0]["child_run_id"]
        .as_str()
        .expect("child_run_id");
    let child_term_needle = format!(":term:{{{}}}", hex::encode(scope_of(child_id)));
    let before = h.state.idem.head(&scope).expect("head").expect("some");

    // Fail on the child's `:term:` read (inside `give_proofs`): must return 503
    // BEFORE `renew` mutates `head.since_ms`, then succeed cleanly when recovered.
    let hits = mock.fail_matching(Some(&child_term_needle));
    let r_fail = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    mock.fail_matching(None);
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "child term read must be reached"
    );
    assert_eq!(
        r_fail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        r_fail.body
    );
    let mid = h.state.idem.head(&scope).expect("head").expect("some");
    assert_eq!(
        mid.since_ms, before.since_ms,
        "parent head ownership must not change when give_proofs fails with 503"
    );

    let r_ok = c
        .post("/v1/workflows/continue", json!({"run_id": rid}))
        .await;
    assert_eq!(r_ok.status, StatusCode::OK, "{}", r_ok.body);
    assert_eq!(r_ok.body["outcome"], "continued");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_memory_device_purge_keeps_renewed_erasure_deadline() {
    use tamma_brain_core::auth::{DeviceRegistry, InMemoryDeviceRegistry, SEAT_ERASE_GRACE_MS};
    let reg = Arc::new(InMemoryDeviceRegistry::new(4));
    for round in 0..64u64 {
        let tenant = format!("t-h6-{round}");
        let seat = "s-h6";
        let t0 = 10_000u64;
        reg.erase_seat(&tenant, seat, t0).expect("erase 1");
        let t1 = t0 + SEAT_ERASE_GRACE_MS;
        let barrier = Arc::new(Barrier::new(2));

        let r1 = reg.clone();
        let b1 = barrier.clone();
        let t_a = tenant.clone();
        let renewer = thread::spawn(move || {
            b1.wait();
            r1.erase_seat(&t_a, seat, t1).expect("erase 2");
        });

        let r2 = reg.clone();
        let b2 = barrier.clone();
        let purger = thread::spawn(move || {
            b2.wait();
            let _ = r2.purge_erased(t1);
        });

        renewer.join().expect("renewer");
        purger.join().expect("purger");
        assert!(
            reg.seat_erased(&tenant, seat),
            "round {round}: renewed erasure must survive concurrent purge at old deadline"
        );
        assert_eq!(reg.purge_erased(t1 + SEAT_ERASE_GRACE_MS), 1);
        assert!(!reg.seat_erased(&tenant, seat));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_request_id_reuse_after_expiry_creates_one_new_run_and_erases_cleanly() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-cid", "seat-cid").await;

    let body = json!({
        "workflow_id": "sample-main",
        "issue": issue(),
        "protocol_version": "v2",
        "client_request_id": "cid-reuse-after-ttl",
        "run_context": {
            "device_id": c.device_id,
            "thread_id": "thr-cid",
            "project_id": "proj-cid",
            "origin": "chat",
        },
    });

    let s1 = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
    let rid1 = run_id_of(&s1);

    // Expire the 15-minute request-id cache entry while run 1 is still open.
    let idem_key = mock
        .key_names()
        .into_iter()
        .find(|k| k.contains(":idem:") && k.ends_with(":start:0"))
        .expect("request-id idem key");
    mock.expire_now(&idem_key);

    // Reusing the same client_request_id after expiry starts one new run with no 503.
    let s2 = c.post("/v1/workflows/start", body.clone()).await;
    assert_eq!(s2.status, StatusCode::OK, "{}", s2.body);
    let rid2 = run_id_of(&s2);
    assert_ne!(rid1, rid2);

    // Closing run 1 leaves run 2's cached start answer intact.
    let can1 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    assert_eq!(can1.status, StatusCode::OK, "{}", can1.body);

    let replay2 = c.post("/v1/workflows/start", body).await;
    assert_eq!(replay2.status, StatusCode::OK, "{}", replay2.body);
    assert_eq!(run_id_of(&replay2), rid2);

    // Erasing the seat removes both runs and the cached start answer.
    let erased = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-cid", "seat_id": "seat-cid"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    assert!(
        !mock
            .key_names()
            .iter()
            .any(|k| k.contains(":idem:") || k.contains(":head:") || k.contains(":root_keys:")),
        "seat erase must remove both runs and the cached start answer: {:?}",
        mock.key_names()
    );
}

struct RunMarkPause {
    scope: [u8; 16],
    enter: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

struct PauseHandle {
    enter: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    release: std::sync::mpsc::SyncSender<()>,
}

impl PauseHandle {
    fn wait_enter(&self, label: &str) {
        self.enter
            .lock()
            .expect("lock")
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("timed out waiting for pause enter ({label}): {e}"));
    }

    fn release(&self) {
        let _ = self.release.send(());
    }
}

fn new_pause(scope: [u8; 16]) -> (RunMarkPause, PauseHandle) {
    let (enter_tx, enter_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    (
        RunMarkPause {
            scope,
            enter: enter_tx,
            release: std::sync::Mutex::new(release_rx),
        },
        PauseHandle {
            enter: std::sync::Mutex::new(enter_rx),
            release: release_tx,
        },
    )
}

impl RunMarkPause {
    fn hit(&self) {
        tokio::task::block_in_place(|| {
            let _ = self.enter.send(());
            let _ = self
                .release
                .lock()
                .expect("lock")
                .recv_timeout(Duration::from_secs(10));
        });
    }
}

/// Wrapper that pauses a single `run_mark`, `cancel_meta`, or
/// `claim_terminal_with_cancel_meta` call for a target scope, and can inject
/// transient `claim_terminal_with_cancel_meta` failures, so tests can
/// deterministically exercise concurrency and write-retry paths.
struct PausedRunMarkStore {
    inner: Arc<dyn IdempotencyStore>,
    pause: std::sync::Mutex<Option<RunMarkPause>>,
    cancel_meta_pause: std::sync::Mutex<Option<RunMarkPause>>,
    claim_terminal_pause: std::sync::Mutex<Option<RunMarkPause>>,
    fail_claim_terminal: std::sync::atomic::AtomicUsize,
}

impl PausedRunMarkStore {
    fn new(inner: Arc<dyn IdempotencyStore>) -> Self {
        Self {
            inner,
            pause: std::sync::Mutex::new(None),
            cancel_meta_pause: std::sync::Mutex::new(None),
            claim_terminal_pause: std::sync::Mutex::new(None),
            fail_claim_terminal: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn arm(&self, scope: [u8; 16]) -> PauseHandle {
        let (p, h) = new_pause(scope);
        *self.pause.lock().expect("lock") = Some(p);
        h
    }

    fn arm_cancel_meta(&self, scope: [u8; 16]) -> PauseHandle {
        let (p, h) = new_pause(scope);
        *self.cancel_meta_pause.lock().expect("lock") = Some(p);
        h
    }

    fn arm_claim_terminal(&self, scope: [u8; 16]) -> PauseHandle {
        let (p, h) = new_pause(scope);
        *self.claim_terminal_pause.lock().expect("lock") = Some(p);
        h
    }

    fn fail_next_claim_terminal(&self, count: usize) {
        self.fail_claim_terminal
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }
}

impl IdempotencyStore for PausedRunMarkStore {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome {
        self.inner.lookup(key, fingerprint, now_ms)
    }

    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        self.inner
            .store_at(key, fingerprint, body, position, now_ms)
    }

    fn store_at_for_seat(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        self.inner
            .store_at_for_seat(key, fingerprint, body, position, owner, now_ms)
    }

    fn high_water(
        &self,
        scope: &[u8; 16],
        now_ms: u64,
    ) -> Result<Option<u32>, tamma_brain_core::store::StoreUnavailable> {
        self.inner.high_water(scope, now_ms)
    }

    fn run_mark(
        &self,
        scope: &[u8; 16],
        now_ms: u64,
    ) -> Result<tamma_brain_core::store::RunMark, tamma_brain_core::store::StoreUnavailable> {
        let maybe = {
            let mut g = self.pause.lock().expect("lock");
            if g.as_ref().is_some_and(|p| p.scope == *scope) {
                g.take()
            } else {
                None
            }
        };
        if let Some(p) = maybe {
            p.hit();
        }
        self.inner.run_mark(scope, now_ms)
    }

    fn clear_positions(
        &self,
        scopes: &[[u8; 16]],
    ) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.clear_positions(scopes)
    }

    fn head(
        &self,
        scope: &[u8; 16],
    ) -> Result<Option<tamma_brain_core::store::RunHead>, tamma_brain_core::store::StoreUnavailable>
    {
        self.inner.head(scope)
    }

    fn head_note(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_note(scope, token, since_ms)
    }

    fn head_start_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, tamma_brain_core::store::StoreUnavailable> {
        self.inner
            .head_start_for_seat(scope, token, since_ms, owner)
    }

    fn head_note_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_note_for_seat(scope, token, since_ms, owner)
    }

    fn head_renew(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_renew(scope, token, since_ms)
    }

    fn head_renew_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<bool, tamma_brain_core::store::StoreUnavailable> {
        self.inner
            .head_renew_for_seat(scope, token, since_ms, owner)
    }

    fn head_raise(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
    ) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_raise(scope, since_ms)
    }

    fn head_raise_for_seat(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
        owner: RunOwner<'_>,
    ) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_raise_for_seat(scope, since_ms, owner)
    }

    fn head_drop(&self, scope: &[u8; 16]) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.head_drop(scope)
    }

    fn purge_expired(&self, now_ms: u64) -> usize {
        self.inner.purge_expired(now_ms)
    }

    fn terminal(
        &self,
        scope: &[u8; 16],
    ) -> Result<Option<Arc<[u8]>>, tamma_brain_core::store::StoreUnavailable> {
        self.inner.terminal(scope)
    }

    fn claim_terminal(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, tamma_brain_core::store::StoreUnavailable> {
        self.inner.claim_terminal(scope, record)
    }

    fn claim_terminal_for_seat(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, tamma_brain_core::store::StoreUnavailable> {
        self.inner
            .claim_terminal_for_seat(scope, record, owner, now_ms)
    }

    fn claim_terminal_with_cancel_meta(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        cancel_meta: Option<Arc<[u8]>>,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, tamma_brain_core::store::StoreUnavailable> {
        let maybe = {
            let mut g = self.claim_terminal_pause.lock().expect("lock");
            if g.as_ref().is_some_and(|p| p.scope == *scope) {
                g.take()
            } else {
                None
            }
        };
        if let Some(p) = maybe {
            p.hit();
        }
        let rem = self
            .fail_claim_terminal
            .load(std::sync::atomic::Ordering::SeqCst);
        if rem > 0
            && self
                .fail_claim_terminal
                .compare_exchange(
                    rem,
                    rem - 1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        {
            return Err(tamma_brain_core::store::StoreUnavailable);
        }
        self.inner
            .claim_terminal_with_cancel_meta(scope, record, cancel_meta, owner, now_ms)
    }

    fn head_and_terminal(
        &self,
        scope: &[u8; 16],
    ) -> Result<tamma_brain_core::store::HeadAndTerminal, tamma_brain_core::store::StoreUnavailable>
    {
        self.inner.head_and_terminal(scope)
    }

    fn close_root(
        &self,
        owner: RunOwner<'_>,
        now_ms: u64,
    ) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.close_root(owner, now_ms)
    }

    fn cancel_meta(
        &self,
        scope: &[u8; 16],
    ) -> Result<Option<Arc<[u8]>>, tamma_brain_core::store::StoreUnavailable> {
        let out = self.inner.cancel_meta(scope);
        let maybe = {
            let mut g = self.cancel_meta_pause.lock().expect("lock");
            if g.as_ref().is_some_and(|p| p.scope == *scope) {
                g.take()
            } else {
                None
            }
        };
        if let Some(p) = maybe {
            p.hit();
        }
        out
    }

    fn close_root_with_cancel_meta(
        &self,
        owner: RunOwner<'_>,
        meta: Arc<[u8]>,
        now_ms: u64,
    ) -> Result<(), tamma_brain_core::store::StoreUnavailable> {
        self.inner.close_root_with_cancel_meta(owner, meta, now_ms)
    }

    fn erase_seat_runs(
        &self,
        tenant: &str,
        seat: &str,
    ) -> Result<
        tamma_brain_core::store::SeatRunEraseReport,
        tamma_brain_core::store::StoreUnavailable,
    > {
        self.inner.erase_seat_runs(tenant, seat)
    }

    fn commit_continue(
        &self,
        owner: RunOwner<'_>,
        since_ms: u64,
        position: Option<tamma_brain_core::store::ContinuePosition<'_>>,
        renews: &[tamma_brain_core::store::ContinueHeadRenew<'_>],
        raises: &[tamma_brain_core::store::ContinueHeadRaise],
        now_ms: u64,
    ) -> Result<
        tamma_brain_core::store::ContinueCommitOutcome,
        tamma_brain_core::store::StoreUnavailable,
    > {
        self.inner
            .commit_continue(owner, since_ms, position, renews, raises, now_ms)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_by_id_race_paused_at_run_mark_saves_cancel_meta_in_both_stores() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let inner: Arc<dyn IdempotencyStore> = match mock.as_ref() {
            Some(m) => redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS).idempotency,
            None => Arc::new(InMemoryIdempotencyStore::with_high_water_ttl(1_000, 1_000)),
        };
        let paused = Arc::new(PausedRunMarkStore::new(inner.clone()));
        let pools = cell::Pools::start();
        let h = Arc::new(Harness::with(Options {
            idempotency: Some(paused.clone()),
            pools: Some(pools.clone()),
            ..Options::default()
        }));
        let c = h.client("tenant-race", "seat-race").await;

        // Start a v2 run and advance past step 1 (so step_seq == 2, pos exists).
        let s = c.start_v2("sample-main").await;
        assert_eq!(s.status, StatusCode::OK, "{}", s.body);
        let rid = run_id_of(&s);
        let scope = scope_of(&rid);
        let mut cur = Cursor::from_start(&s);
        let (d, step_resp) = cur.step(&c, receipt(&["plan"])).await;
        assert_eq!(d, "execute", "{}", step_resp.body);
        let step_tok = cur.run_token.as_str().expect("token").to_string();
        let claims = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(&step_tok)
            .expect("open");
        let inst = claims
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();

        // Expire the high-water mark so `run_mark` returns `high_water: None`
        // once the racing terminal claim deletes `pos`.
        if let Some(m) = mock.as_ref() {
            let hwm_key = m
                .key_names()
                .into_iter()
                .find(|k| k.contains(":hwm:"))
                .expect("hwm key");
            m.expire_now(&hwm_key);
        } else {
            h.advance(2_000);
        }

        // Stub the cell for cancel-by-id with action lists.
        pools.desktop.fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": inst,
                "bookmark_token": format!("done-{rid}"),
                "workflow_version": claims.workflow_version,
                "pack_version": claims.pack_version,
                "decision": {
                    "kind": "halt",
                    "body": {
                        "code": "cancelled",
                        "message": "cancelled by user",
                        "open_actions": ["merge_pull_request"]
                    }
                },
                "ended_by_cell": true,
                "done_actions": ["push"]
            }),
        );

        let gate = Arc::new(paused.arm(scope));
        let req_body = json!({"run_id": rid});
        let cancel_task = tokio::spawn({
            let h = h.clone();
            let dev_id = c.device_id.clone();
            let device = c.device.clone();
            let bearer = c.bearer.clone();
            async move {
                let c2 = Client {
                    h: &h,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                c2.post("/v1/workflows/open/cancel", req_body).await
            }
        });

        // Wait until cancel-by-id has read `head_and_terminal` (seeing no term)
        // and paused right inside `run_mark`.
        {
            let gate = gate.clone();
            tokio::task::spawn_blocking(move || gate.wait_enter("run_mark"))
                .await
                .expect("enter");
        }

        // While paused, simulate a racing terminal proof claim that writes `term`
        // and deletes `pos` without writing `cancel_meta`.
        let fake_term = serde_json::to_vec(&json!({
            "protocol_version": "v2",
            "run_id": rid,
            "run_token": step_tok,
            "workflow_version": claims.workflow_version,
            "pack_version": claims.pack_version,
            "decision": {
                "kind": "halt",
                "body": {
                    "code": "cancelled",
                    "message": "cancelled by user",
                    "open_actions": ["merge_pull_request"]
                }
            }
        }))
        .expect("json");
        inner
            .claim_terminal_for_seat(
                &scope,
                Arc::from(fake_term),
                RunOwner {
                    tenant: "tenant-race",
                    seat: "seat-race",
                    root_scope: scope,
                    is_root: true,
                },
                h.now(),
            )
            .expect("racing claim_terminal");
        assert_eq!(inner.cancel_meta(&scope), Ok(None));

        // Release `run_mark` -> returns (None, None) -> !newest -> reads winning
        // proof and MUST save `cancel_meta` before returning.
        gate.release();

        let first = cancel_task.await.expect("cancel_task");
        assert_eq!(
            first.status,
            StatusCode::OK,
            "use_redis={use_redis}: {}",
            first.body
        );
        assert_eq!(first.body["outcome"], "cancelled");
        assert_eq!(first.body["done_actions"], json!(["push"]));
        assert_eq!(first.body["open_actions"], json!(["merge_pull_request"]));

        // Now make the cell unavailable and repeat cancel-by-id: must still
        // return 200 with the exact same outcome and action lists from cancel_meta.
        pools.desktop.fail_next_with(503);
        let repeat = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
            .await;
        assert_eq!(
            repeat.status,
            StatusCode::OK,
            "use_redis={use_redis}: repeat must serve stored cancel_meta: {}",
            repeat.body
        );
        assert_eq!(repeat.body["outcome"], "cancelled");
        assert_eq!(repeat.body["done_actions"], json!(["push"]));
        assert_eq!(repeat.body["open_actions"], json!(["merge_pull_request"]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_v1_token_cancel_and_409_instance_finished_preserve_specific_proof_details() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-q5", "seat-q5").await;

    // 1. v1 cancellation via token `/v1/workflows/cancel` maps the public proof
    // to `policy_violation`, but records the original `cancelled` outcome and
    // actions in `cancel_meta` so cancel-by-id returns `cancelled` even after
    // the cell no longer has the run (404).
    let s1 = c.start("sample-main").await;
    assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
    let rid1 = run_id_of(&s1);
    let tok1 = s1.body["run_token"].as_str().expect("tok").to_string();
    let claims1 = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(&tok1)
        .expect("open v1");
    let inst1 = claims1
        .cell
        .as_ref()
        .expect("cursor")
        .elsa_instance_id
        .clone();
    pools.desktop.fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": inst1,
            "bookmark_token": format!("done-{rid1}"),
            "workflow_version": claims1.workflow_version,
            "pack_version": claims1.pack_version,
            "decision": {
                "kind": "halt",
                "body": {
                    "code": "cancelled",
                    "message": "cancelled by user",
                    "open_actions": ["open_pr"]
                }
            },
            "ended_by_cell": true,
            "done_actions": ["commit"]
        }),
    );
    let tok_can = c
        .post("/v1/workflows/cancel", json!({"run_token": tok1}))
        .await;
    assert_eq!(tok_can.status, StatusCode::OK, "{}", tok_can.body);
    assert_eq!(
        tok_can.body["decision"]["body"]["code"], "policy_violation",
        "v1 public proof keeps policy_violation wire mapping"
    );

    // Even if the cell forgets the run, cancel-by-id returns `cancelled`, not
    // `already_ended / policy_violation`.
    let can_by_id1 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
        .await;
    assert_eq!(can_by_id1.status, StatusCode::OK, "{}", can_by_id1.body);
    assert_eq!(can_by_id1.body["outcome"], "cancelled");
    assert_eq!(can_by_id1.body["done_actions"], json!(["commit"]));
    assert_eq!(can_by_id1.body["open_actions"], json!(["open_pr"]));

    // 2. A run already has a specific stored proof (`completed`, no cancel_meta).
    // When the cell answers `409 instance_finished`, cancel-by-id preserves the
    // stored proof's `ended: "completed"` instead of saving an empty
    // `already_ended` summary.
    let s2 = c.start_v2("sample-main").await;
    assert_eq!(s2.status, StatusCode::OK, "{}", s2.body);
    let rid2 = run_id_of(&s2);
    let scope2 = scope_of(&rid2);
    let mut cur2 = Cursor::from_start(&s2);
    let (d2a, _) = cur2.step(&c, receipt(&["plan"])).await;
    assert_eq!(d2a, "execute");
    let (d2b, _) = cur2.step(&c, receipt(&["patch"])).await;
    assert_eq!(d2b, "complete");
    assert!(h.state.idem.terminal(&scope2).expect("term").is_some());
    assert_eq!(h.state.idem.cancel_meta(&scope2), Ok(None));

    pools.desktop.fail_next_with_body(
        409,
        json!({"code": "instance_finished", "message": "already finished"}),
    );
    let can_by_id2 = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(can_by_id2.status, StatusCode::OK, "{}", can_by_id2.body);
    assert_eq!(can_by_id2.body["outcome"], "already_ended");
    assert_eq!(
        can_by_id2.body["ended"], "complete",
        "409 instance_finished must keep stored proof's ended detail: {}",
        can_by_id2.body
    );

    // Repeat with cell unavailable: served from cancel_meta with `ended: "complete"`.
    pools.desktop.fail_next_with(503);
    let can_by_id2_rep = c
        .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
        .await;
    assert_eq!(
        can_by_id2_rep.status,
        StatusCode::OK,
        "{}",
        can_by_id2_rep.body
    );
    assert_eq!(can_by_id2_rep.body["outcome"], "already_ended");
    assert_eq!(can_by_id2_rep.body["ended"], "complete");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_by_id_first_answer_matches_repeat_when_racing_token_cancel_in_both_stores() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let inner: Arc<dyn IdempotencyStore> = match mock.as_ref() {
            Some(m) => redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS).idempotency,
            None => Arc::new(InMemoryIdempotencyStore::new(60_000)),
        };
        let paused = Arc::new(PausedRunMarkStore::new(inner.clone()));
        let pools = cell::Pools::start();
        let h = Arc::new(Harness::with(Options {
            idempotency: Some(paused.clone()),
            pools: Some(pools.clone()),
            ..Options::default()
        }));
        let c = h.client("tenant-r1", "seat-r1").await;

        // Order 1: token cancel B acquires the per-root lock and pauses right
        // after the cell's answer (before saving); cancel-by-id A starts while
        // B holds the lock and waits; once B saves and releases the lock, A
        // reads B's saved summary without calling the cell again.
        let s1 = c.start_v2("sample-main").await;
        assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
        let rid1 = run_id_of(&s1);
        let scope1 = scope_of(&rid1);
        let tok1 = s1.body["run_token"].as_str().expect("token").to_string();
        let claims1 = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(&tok1)
            .expect("open");
        let inst1 = claims1
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();

        pools.desktop.fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": inst1,
                "bookmark_token": format!("done-{rid1}"),
                "workflow_version": claims1.workflow_version,
                "pack_version": claims1.pack_version,
                "decision": {
                    "kind": "halt",
                    "body": {
                        "code": "cancelled",
                        "message": "cancelled by user",
                        "open_actions": ["merge_pull_request"]
                    }
                },
                "ended_by_cell": true,
                "done_actions": ["push"]
            }),
        );

        let gate = Arc::new(paused.arm_claim_terminal(scope1));
        let task_b = tokio::spawn({
            let h = h.clone();
            let dev_id = c.device_id.clone();
            let device = c.device.clone();
            let bearer = c.bearer.clone();
            let tok1 = tok1.clone();
            async move {
                let c2 = Client {
                    h: &h,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                c2.post("/v1/workflows/cancel", json!({"run_token": tok1}))
                    .await
            }
        });

        {
            let gate = gate.clone();
            tokio::task::spawn_blocking(move || gate.wait_enter("token_cancel_claim"))
                .await
                .expect("enter");
        }

        // Spawn cancel-by-id A while B holds the lock, then release B.
        let task_a = tokio::spawn({
            let h = h.clone();
            let dev_id = c.device_id.clone();
            let device = c.device.clone();
            let bearer = c.bearer.clone();
            let rid1 = rid1.clone();
            async move {
                let c2 = Client {
                    h: &h,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                c2.post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        gate.release();

        let resp_b = task_b.await.expect("task_b");
        assert_eq!(
            resp_b.status,
            StatusCode::OK,
            "use_redis={use_redis}: {}",
            resp_b.body
        );

        let first_a = task_a.await.expect("task_a");
        assert_eq!(
            first_a.status,
            StatusCode::OK,
            "use_redis={use_redis}: {}",
            first_a.body
        );
        let repeat_a = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
            .await;
        assert_eq!(
            repeat_a.status,
            StatusCode::OK,
            "use_redis={use_redis}: {}",
            repeat_a.body
        );
        assert_eq!(first_a.body["outcome"], "cancelled");
        assert_eq!(first_a.body["done_actions"], json!(["push"]));
        assert_eq!(first_a.body["open_actions"], json!(["merge_pull_request"]));
        assert_eq!(first_a.body["outcome"], repeat_a.body["outcome"]);
        assert_eq!(first_a.body["done_actions"], repeat_a.body["done_actions"]);
        assert_eq!(first_a.body["open_actions"], repeat_a.body["open_actions"]);

        // Order 2 (mirrored): cancel-by-id A saves first, then token cancel B runs.
        let s2 = c.start_v2("sample-main").await;
        assert_eq!(s2.status, StatusCode::OK, "{}", s2.body);
        let rid2 = run_id_of(&s2);
        let tok2 = s2.body["run_token"].as_str().expect("token").to_string();
        let claims2 = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(&tok2)
            .expect("open2");
        let inst2 = claims2
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();
        pools.desktop.fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": inst2,
                "bookmark_token": format!("done-{rid2}"),
                "workflow_version": claims2.workflow_version,
                "pack_version": claims2.pack_version,
                "decision": {
                    "kind": "halt",
                    "body": {
                        "code": "cancelled",
                        "message": "cancelled by user",
                        "open_actions": ["merge_pull_request"]
                    }
                },
                "ended_by_cell": true,
                "done_actions": ["push"]
            }),
        );
        let a2_first = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
            .await;
        assert_eq!(a2_first.status, StatusCode::OK, "{}", a2_first.body);
        let b2 = c
            .post("/v1/workflows/cancel", json!({"run_token": tok2}))
            .await;
        assert_eq!(b2.status, StatusCode::OK, "{}", b2.body);
        assert_eq!(b2.body["decision"]["kind"], "halt");
        assert_eq!(b2.body["decision"]["body"]["code"], "cancelled");
        let a2_repeat = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
            .await;
        assert_eq!(a2_repeat.status, StatusCode::OK, "{}", a2_repeat.body);
        assert_eq!(a2_first.body["outcome"], "cancelled");
        assert_eq!(a2_first.body["done_actions"], json!(["push"]));
        assert_eq!(a2_first.body["open_actions"], json!(["merge_pull_request"]));
        assert_eq!(a2_first.body["outcome"], a2_repeat.body["outcome"]);
        assert_eq!(
            a2_first.body["done_actions"],
            a2_repeat.body["done_actions"]
        );
        assert_eq!(
            a2_first.body["open_actions"],
            a2_repeat.body["open_actions"]
        );
        assert_eq!(h.state.backend.cancel_lock_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cancels_by_id_serialize_survive_disconnect_retry_write_and_clean_locks() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let inner: Arc<dyn IdempotencyStore> = match mock.as_ref() {
            Some(m) => redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS).idempotency,
            None => Arc::new(InMemoryIdempotencyStore::new(60_000)),
        };
        let paused = Arc::new(PausedRunMarkStore::new(inner.clone()));
        let pools = cell::Pools::start();
        let h = Arc::new(Harness::with(Options {
            idempotency: Some(paused.clone()),
            pools: Some(pools.clone()),
            ..Options::default()
        }));
        let c = h.client("tenant-ser", "seat-ser").await;

        let make_cancel_body = |rid: &str, inst: &str, wv: &str, pv: &str| {
            json!({
                "elsa_instance_id": inst,
                "bookmark_token": format!("done-{rid}"),
                "workflow_version": wv,
                "pack_version": pv,
                "decision": {
                    "kind": "halt",
                    "body": {
                        "code": "cancelled",
                        "message": "cancelled by user",
                        "open_actions": ["merge_pull_request"]
                    }
                },
                "ended_by_cell": true,
                "done_actions": ["push"]
            })
        };

        // 1. Two cancels by id at once: A1 pauses after cell answer, A2 starts
        //    (with a 409 trap queued on the cell if A2 ever bypassed the lock),
        //    then A1 is released -> A1, A2, and repeat all return cancelled with
        //    both action lists and the cell was asked ONLY ONCE.
        let s1 = c.start_v2("sample-main").await;
        assert_eq!(s1.status, StatusCode::OK, "{}", s1.body);
        let rid1 = run_id_of(&s1);
        let scope1 = scope_of(&rid1);
        let tok1 = s1.body["run_token"].as_str().expect("token");
        let claims1 = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(tok1)
            .expect("open");
        let inst1 = claims1
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();

        let hits_before_1 = pools.desktop.hit_count();
        pools.desktop.fail_next_with_body(
            200,
            make_cancel_body(
                &rid1,
                &inst1,
                &claims1.workflow_version,
                &claims1.pack_version,
            ),
        );
        let gate1 = Arc::new(paused.arm_claim_terminal(scope1));
        let task_a1 = tokio::spawn({
            let h = h.clone();
            let dev_id = c.device_id.clone();
            let device = c.device.clone();
            let bearer = c.bearer.clone();
            let rid1 = rid1.clone();
            async move {
                let c2 = Client {
                    h: &h,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                c2.post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
                    .await
            }
        });
        {
            let gate1 = gate1.clone();
            tokio::task::spawn_blocking(move || gate1.wait_enter("concurrent_cancel_a1"))
                .await
                .expect("enter1");
        }

        // Queue a real 409 instance_finished on the cell: without the per-root
        // lock, A2 would hit the cell, get 409, and save bare already_ended.
        pools.desktop.fail_next_with_body(
            409,
            json!({"code": "instance_finished", "message": "already finished"}),
        );
        let task_a2 = tokio::spawn({
            let h = h.clone();
            let dev_id = c.device_id.clone();
            let device = c.device.clone();
            let bearer = c.bearer.clone();
            let rid1 = rid1.clone();
            async move {
                let c2 = Client {
                    h: &h,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                c2.post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        gate1.release();

        let r1 = task_a1.await.expect("a1");
        let r2 = task_a2.await.expect("a2");
        let r3 = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid1}))
            .await;
        for (label, r) in [("a1", &r1), ("a2", &r2), ("repeat", &r3)] {
            assert_eq!(
                r.status,
                StatusCode::OK,
                "use_redis={use_redis} {label}: {}",
                r.body
            );
            assert_eq!(
                r.body["outcome"], "cancelled",
                "use_redis={use_redis} {label}: {}",
                r.body
            );
            assert_eq!(r.body["done_actions"], json!(["push"]), "{label}");
            assert_eq!(
                r.body["open_actions"],
                json!(["merge_pull_request"]),
                "{label}"
            );
        }
        assert_eq!(
            pools.desktop.hit_count() - hits_before_1,
            1,
            "use_redis={use_redis}: cell must be asked only once"
        );
        drop(pools);

        // 2. A1's caller disconnects while the CELL holds the cancel reply:
        //    A1's detached task still receives the reply, saves the summary,
        //    and waiting A2 + repeat both answer `cancelled` with both lists.
        let pools2 = cell::Pools::start();
        let h2 = Arc::new(Harness::with(Options {
            idempotency: Some(paused.clone()),
            pools: Some(pools2.clone()),
            ..Options::default()
        }));
        let c2 = h2.client("tenant-ser2", "seat-ser2").await;
        let s2 = c2.start_v2("sample-main").await;
        assert_eq!(s2.status, StatusCode::OK, "{}", s2.body);
        let rid2 = run_id_of(&s2);
        let tok2 = s2.body["run_token"].as_str().expect("token");
        let claims2 = h2
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(tok2)
            .expect("open2");
        let inst2 = claims2
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();

        pools2.desktop.fail_next_with_body(
            200,
            make_cancel_body(
                &rid2,
                &inst2,
                &claims2.workflow_version,
                &claims2.pack_version,
            ),
        );
        let cell_gate = pools2.desktop.hold_next_request();
        let task_disc = tokio::spawn({
            let h2 = h2.clone();
            let dev_id = c2.device_id.clone();
            let device = c2.device.clone();
            let bearer = c2.bearer.clone();
            let rid2 = rid2.clone();
            async move {
                let cli = Client {
                    h: &h2,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                cli.post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
                    .await
            }
        });
        // Wait until the cell has executed A1's cancel and is holding the reply.
        cell_gate.held().await;
        let task_waiter = tokio::spawn({
            let h2 = h2.clone();
            let dev_id = c2.device_id.clone();
            let device = c2.device.clone();
            let bearer = c2.bearer.clone();
            let rid2 = rid2.clone();
            async move {
                let cli = Client {
                    h: &h2,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                cli.post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        // Abort A1's caller while the cell is still holding the HTTP reply.
        task_disc.abort();
        let _ = task_disc.await;
        cell_gate.open();

        let waiter_resp = task_waiter.await.expect("waiter");
        assert_eq!(waiter_resp.status, StatusCode::OK, "{}", waiter_resp.body);
        assert_eq!(waiter_resp.body["outcome"], "cancelled");
        assert_eq!(waiter_resp.body["done_actions"], json!(["push"]));
        assert_eq!(
            waiter_resp.body["open_actions"],
            json!(["merge_pull_request"])
        );
        let repeat_after_disc = c2
            .post("/v1/workflows/open/cancel", json!({"run_id": rid2}))
            .await;
        assert_eq!(
            repeat_after_disc.status,
            StatusCode::OK,
            "{}",
            repeat_after_disc.body
        );
        assert_eq!(repeat_after_disc.body["outcome"], "cancelled");
        assert_eq!(repeat_after_disc.body["done_actions"], json!(["push"]));
        assert_eq!(
            repeat_after_disc.body["open_actions"],
            json!(["merge_pull_request"])
        );

        // 3. One failing store write, then success on retry.
        let s3 = c2.start_v2("sample-main").await;
        assert_eq!(s3.status, StatusCode::OK, "{}", s3.body);
        let rid3 = run_id_of(&s3);
        let tok3 = s3.body["run_token"].as_str().expect("token");
        let claims3 = h2
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(tok3)
            .expect("open3");
        let inst3 = claims3
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();
        pools2.desktop.fail_next_with_body(
            200,
            make_cancel_body(
                &rid3,
                &inst3,
                &claims3.workflow_version,
                &claims3.pack_version,
            ),
        );
        paused.fail_next_claim_terminal(1);
        let r_retry = c2
            .post("/v1/workflows/open/cancel", json!({"run_id": rid3}))
            .await;
        assert_eq!(r_retry.status, StatusCode::OK, "{}", r_retry.body);
        assert_eq!(r_retry.body["outcome"], "cancelled");
        assert_eq!(r_retry.body["done_actions"], json!(["push"]));
        assert_eq!(r_retry.body["open_actions"], json!(["merge_pull_request"]));

        // 4. Cancels of two different roots do not wait for each other.
        let s4a = c2.start_v2("sample-main").await;
        let s4b = c2.start_v2("sample-main").await;
        assert_eq!(s4a.status, StatusCode::OK, "{}", s4a.body);
        assert_eq!(s4b.status, StatusCode::OK, "{}", s4b.body);
        let rid4a = run_id_of(&s4a);
        let rid4b = run_id_of(&s4b);
        let scope4a = scope_of(&rid4a);
        let tok4a = s4a.body["run_token"].as_str().expect("token");
        let claims4a = h2
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(tok4a)
            .expect("open4a");
        let inst4a = claims4a
            .cell
            .as_ref()
            .expect("cursor")
            .elsa_instance_id
            .clone();
        pools2.desktop.fail_next_with_body(
            200,
            make_cancel_body(
                &rid4a,
                &inst4a,
                &claims4a.workflow_version,
                &claims4a.pack_version,
            ),
        );
        let gate4 = Arc::new(paused.arm_claim_terminal(scope4a));
        let task_4a = tokio::spawn({
            let h2 = h2.clone();
            let dev_id = c2.device_id.clone();
            let device = c2.device.clone();
            let bearer = c2.bearer.clone();
            let rid4a = rid4a.clone();
            async move {
                let cli = Client {
                    h: &h2,
                    device_id: dev_id,
                    device,
                    bearer,
                };
                cli.post("/v1/workflows/open/cancel", json!({"run_id": rid4a}))
                    .await
            }
        });
        {
            let gate4 = gate4.clone();
            tokio::task::spawn_blocking(move || gate4.wait_enter("distinct_root_a"))
                .await
                .expect("enter4");
        }
        let resp_4b = tokio::time::timeout(
            Duration::from_secs(5),
            c2.post("/v1/workflows/open/cancel", json!({"run_id": rid4b})),
        )
        .await
        .expect("different root must not wait for paused root");
        assert_eq!(resp_4b.status, StatusCode::OK, "{}", resp_4b.body);

        // Another seat's cancel of rid4a must NOT wait on seat-ser2's lock and
        // must not reach rid4a (404 unknown_instance immediately).
        let other_seat = h2.client("tenant-ser2", "seat-other").await;
        let resp_other = tokio::time::timeout(
            Duration::from_secs(2),
            other_seat.post("/v1/workflows/open/cancel", json!({"run_id": rid4a})),
        )
        .await
        .expect("another seat must not wait on owner's cancel lock");
        assert_eq!(
            resp_other.status,
            StatusCode::NOT_FOUND,
            "another seat must not reach rid4a: {}",
            resp_other.body
        );

        gate4.release();
        let resp_4a = task_4a.await.expect("4a");
        assert_eq!(resp_4a.status, StatusCode::OK, "{}", resp_4a.body);

        // 5. Lock map is empty afterwards.
        assert_eq!(h.state.backend.cancel_lock_count(), 0);
        assert_eq!(h2.state.backend.cancel_lock_count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_by_id_409_rereads_terminal_recorded_by_concurrent_receipt() {
    let mock = MockRedis::start().expect("mock");
    let inner: Arc<dyn IdempotencyStore> =
        redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS).idempotency;
    let paused = Arc::new(PausedRunMarkStore::new(inner));
    let pools = cell::Pools::start();
    let h = Arc::new(Harness::with(Options {
        idempotency: Some(paused.clone()),
        pools: Some(pools.clone()),
        ..Options::default()
    }));
    let c = h.client("tenant-reread", "seat-reread").await;

    let s = c.start_v2("sample-main").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let rid = run_id_of(&s);
    let scope = scope_of(&rid);
    let mut cur = Cursor::from_start(&s);
    let (d1, _) = cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(d1, "execute");

    // Pause cancel-by-id after its initial `cancel_meta` read (which sees None
    // and no stored terminal yet).
    let gate = Arc::new(paused.arm_cancel_meta(scope));
    let task_cancel = tokio::spawn({
        let h = h.clone();
        let dev_id = c.device_id.clone();
        let device = c.device.clone();
        let bearer = c.bearer.clone();
        let rid = rid.clone();
        async move {
            let cli = Client {
                h: &h,
                device_id: dev_id,
                device,
                bearer,
            };
            cli.post("/v1/workflows/open/cancel", json!({"run_id": rid}))
                .await
        }
    });
    {
        let gate = gate.clone();
        tokio::task::spawn_blocking(move || gate.wait_enter("receipt_reread_cancel_meta"))
            .await
            .expect("enter");
    }

    // While cancel-by-id is paused, a normal receipt completes the run (writes
    // `term` with `Decision::Complete` and no `cancel_meta`).
    let (d2, _) = cur.step(&c, receipt(&["patch"])).await;
    assert_eq!(d2, "complete");
    assert_eq!(h.state.idem.cancel_meta(&scope), Ok(None));

    // Cell answers 409 instance_finished to cancel-by-id; re-reading terminal
    // must populate `ended: "complete"`.
    pools.desktop.fail_next_with_body(
        409,
        json!({"code": "instance_finished", "message": "already finished"}),
    );
    gate.release();

    let resp = task_cancel.await.expect("cancel");
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    assert_eq!(resp.body["outcome"], "already_ended");
    assert_eq!(
        resp.body["ended"], "complete",
        "409 arm must re-read terminal recorded by concurrent receipt: {}",
        resp.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_policy_violation_stored_proof_without_cancel_meta_omits_ended_fields() {
    let mock = MockRedis::start().expect("mock");
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-r3", "seat-r3").await;

    for (idx, proto, cell_status, cell_body) in [
        (
            1,
            "v1",
            409u16,
            json!({"code": "instance_finished", "message": "already finished"}),
        ),
        (
            2,
            "v1",
            404u16,
            json!({"code": "unknown_instance", "message": "not found"}),
        ),
        (
            3,
            "v2",
            409u16,
            json!({"code": "instance_finished", "message": "already finished"}),
        ),
        (
            4,
            "v2",
            404u16,
            json!({"code": "unknown_instance", "message": "not found"}),
        ),
        (
            5,
            "v3",
            409u16,
            json!({"code": "instance_finished", "message": "already finished"}),
        ),
        (
            6,
            "v3",
            404u16,
            json!({"code": "unknown_instance", "message": "not found"}),
        ),
    ] {
        let s = c.start("sample-main").await;
        assert_eq!(s.status, StatusCode::OK, "case {idx}: {}", s.body);
        let rid = run_id_of(&s);
        let scope = scope_of(&rid);
        let tok = s.body["run_token"].as_str().expect("token").to_string();
        let claims = h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(&tok)
            .expect("open");

        let stored_term = serde_json::to_vec(&json!({
            "protocol_version": proto,
            "run_id": rid,
            "run_token": tok,
            "workflow_version": claims.workflow_version,
            "pack_version": claims.pack_version,
            "decision": {
                "kind": "halt",
                "body": {
                    "code": "policy_violation",
                    "message": "halted"
                }
            }
        }))
        .expect("json");
        h.state
            .idem
            .claim_terminal_for_seat(
                &scope,
                Arc::from(stored_term),
                RunOwner {
                    tenant: "tenant-r3",
                    seat: "seat-r3",
                    root_scope: scope,
                    is_root: true,
                },
                h.now(),
            )
            .expect("claim term");
        assert_eq!(h.state.idem.cancel_meta(&scope), Ok(None));

        pools.desktop.fail_next_with_body(cell_status, cell_body);
        let res = c
            .post("/v1/workflows/open/cancel", json!({"run_id": rid}))
            .await;
        assert_eq!(res.status, StatusCode::OK, "case {idx}: {}", res.body);
        assert_eq!(res.body["outcome"], "already_ended", "case {idx}");
        if proto == "v1" {
            assert!(
                res.body.get("ended").is_none(),
                "case {idx}: v1 policy_violation without cancel_meta must omit ended: {}",
                res.body
            );
            assert!(
                res.body.get("ended_code").is_none(),
                "case {idx}: v1 policy_violation without cancel_meta must omit ended_code: {}",
                res.body
            );
        } else {
            assert_eq!(
                res.body["ended"], "halt",
                "case {idx}: v3 policy_violation must keep ended=halt: {}",
                res.body
            );
            assert_eq!(
                res.body["ended_code"], "policy_violation",
                "case {idx}: v3 policy_violation must keep ended_code: {}",
                res.body
            );
        }
    }
}
