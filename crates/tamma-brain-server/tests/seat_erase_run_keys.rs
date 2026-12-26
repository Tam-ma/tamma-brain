//! End-to-end tests for per-run key cleanup on `POST /v1/seats/erase`,
//! late-write refusal after erasure, fail-closed behaviour on unreadable or
//! unavailable store state, and the 7-day TTL on terminal records.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::store::{IdemKey, IdemOutcome, Op, PositionWrite, DEFAULT_TERMINAL_TTL_MS};
use tamma_brain_protocol::SeatTier;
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
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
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
async fn erase_seat_deletes_open_finished_and_child_runs_but_keeps_other_seat() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let h = Harness::with(Options {
            redis: mock
                .as_ref()
                .map(|m| redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS)),
            ..Options::default()
        });

        let alice = h.client("tenant-erase", "seat-alice").await;
        let bob = h.client("tenant-erase", "seat-bob").await;

        // 1. Alice: finished run (creates `term`).
        let (alice_finished_id, _, _) = finish_sample_main(&alice).await;
        let alice_finished = scope_of(&alice_finished_id);
        assert!(
            h.state
                .idem
                .terminal(&alice_finished)
                .expect("store read")
                .is_some(),
            "finished run must have a terminal record (redis={use_redis})"
        );

        // 2. Alice: open run (creates `head` + `pos`/`hwm`).
        let open_start = alice.start("sample-main").await;
        assert_eq!(open_start.status, StatusCode::OK, "{}", open_start.body);
        let alice_open_scope = scope_of(&run_id_of(&open_start));
        let mut alice_open = Cursor::from_start(&open_start);
        let (d, _) = alice_open.step(&alice, receipt(&["plan"])).await;
        assert_eq!(d, "execute");
        assert!(h
            .state
            .idem
            .head(&alice_open_scope)
            .expect("store read")
            .is_some());
        assert!(h
            .state
            .idem
            .high_water(&alice_open_scope, h.now())
            .expect("store read")
            .is_some());

        // 3. Alice: run with children (`fanout-review` spawns child runs).
        let fan_start = alice.start_v2("fanout-review").await;
        assert_eq!(fan_start.status, StatusCode::OK, "{}", fan_start.body);
        let parent_scope = scope_of(&run_id_of(&fan_start));
        let mut fan = Cursor::from_start(&fan_start);
        let (d, spawned) = fan.step(&alice, receipt(&["plan"])).await;
        assert_eq!(d, "spawn_sub_workflows");
        let children = spawned.body["decision"]["body"]["children"]
            .as_array()
            .expect("children array");
        assert!(!children.is_empty());
        let child_scopes: Vec<[u8; 16]> = children
            .iter()
            .map(|ch| {
                let tok = ch["child_run_token"].as_str().expect("child_run_token");
                let claims = h
                    .state
                    .engine
                    .tokens()
                    .open_unchecked_expiry(tok)
                    .expect("open child token");
                *claims.run_id.as_bytes()
            })
            .collect();
        assert!(h
            .state
            .idem
            .head(&parent_scope)
            .expect("store read")
            .is_some());
        for cs in &child_scopes {
            assert!(h.state.idem.head(cs).expect("store read").is_some());
        }

        // 4. Bob (same tenant, different seat): one open run and one finished run.
        let (bob_finished_id, _, _) = finish_sample_main(&bob).await;
        let bob_finished = scope_of(&bob_finished_id);
        let bob_open_start = bob.start("sample-main").await;
        assert_eq!(
            bob_open_start.status,
            StatusCode::OK,
            "{}",
            bob_open_start.body
        );
        let bob_open_scope = scope_of(&run_id_of(&bob_open_start));
        let mut bob_open = Cursor::from_start(&bob_open_start);
        assert!(h
            .state
            .idem
            .head(&bob_open_scope)
            .expect("store read")
            .is_some());
        assert!(h
            .state
            .idem
            .terminal(&bob_finished)
            .expect("store read")
            .is_some());

        // Erase Alice.
        let erased = h
            .admin(
                Method::POST,
                "/v1/seats/erase",
                Some(json!({"tenant_id": "tenant-erase", "seat_id": "seat-alice"})),
            )
            .await;
        assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
        assert_eq!(erased.body["erased"], true);

        // All of Alice's run keys are gone.
        assert_eq!(h.state.idem.terminal(&alice_finished), Ok(None));
        assert_eq!(h.state.idem.head(&alice_open_scope), Ok(None));
        assert_eq!(
            h.state.idem.high_water(&alice_open_scope, h.now()),
            Ok(None)
        );
        assert_eq!(h.state.idem.head(&parent_scope), Ok(None));
        for cs in &child_scopes {
            assert_eq!(h.state.idem.head(cs), Ok(None));
        }

        // Bob's runs in the same tenant are untouched and can finish normally.
        assert!(h
            .state
            .idem
            .terminal(&bob_finished)
            .expect("store read")
            .is_some());
        assert!(h
            .state
            .idem
            .head(&bob_open_scope)
            .expect("store read")
            .is_some());
        let (d, _) = bob_open.step(&bob, receipt(&["plan"])).await;
        assert_eq!(d, "execute");
        let (d, _) = bob_open.step(&bob, receipt(&["patch"])).await;
        assert_eq!(d, "complete");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_writes_after_erase_create_no_keys_in_memory_or_redis() {
    for use_redis in [false, true] {
        let mock = use_redis.then(|| MockRedis::start().expect("mock"));
        let h = Harness::with(Options {
            redis: mock
                .as_ref()
                .map(|m| redis_stores(&m.url(), DEFAULT_TERMINAL_TTL_MS)),
            ..Options::default()
        });

        let alice = h.client("tenant-late", "seat-alice").await;
        let start = alice.start("sample-main").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let scope = scope_of(&run_id_of(&start));
        let cur = Cursor::from_start(&start);
        let tok = cur.run_token.as_str().expect("token string");

        let erased = h
            .admin(
                Method::POST,
                "/v1/seats/erase",
                Some(json!({"tenant_id": "tenant-late", "seat_id": "seat-alice"})),
            )
            .await;
        assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);

        // Simulate an in-flight request that passed auth before erase and now tries to write.
        assert_eq!(
            h.state
                .idem
                .head_note_for_seat(&scope, tok, 0, ("tenant-late", "seat-alice")),
            Ok(false),
            "late head_note must be refused (redis={use_redis})"
        );
        assert_eq!(h.state.idem.head(&scope), Ok(None));

        assert_eq!(
            h.state
                .idem
                .head_renew_for_seat(&scope, tok, h.now(), ("tenant-late", "seat-alice"),),
            Ok(false),
            "late head_renew must be refused (redis={use_redis})"
        );
        assert_eq!(h.state.idem.head(&scope), Ok(None));

        let fake_term: Arc<[u8]> = Arc::from(format!(r#"{{"run_token":"{tok}"}}"#).into_bytes());
        assert_eq!(
            h.state.idem.claim_terminal_for_seat(
                &scope,
                fake_term.clone(),
                ("tenant-late", "seat-alice"),
                h.now(),
            ),
            Ok(None),
            "late claim_terminal must be refused (redis={use_redis})"
        );
        assert_eq!(h.state.idem.terminal(&scope), Ok(None));

        assert_eq!(
            h.state.idem.store_at_for_seat(
                IdemKey {
                    scope,
                    step_seq: 1,
                    op: Op::NextStep,
                },
                [7u8; 32],
                fake_term,
                PositionWrite::Keep,
                ("tenant-late", "seat-alice"),
                h.now(),
            ),
            IdemOutcome::SeatErased,
            "late store_at must return SeatErased (redis={use_redis})"
        );
        assert_eq!(h.state.idem.high_water(&scope, h.now()), Ok(None));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erase_seat_fails_closed_on_unreadable_key_and_mid_erase_redis_failure() {
    let mock = MockRedis::start().expect("mock");
    let h = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        ..Options::default()
    });

    let alice = h.client("tenant-fail", "seat-alice").await;
    let start = alice.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let alice_scope = scope_of(&run_id_of(&start));
    let cur = Cursor::from_start(&start);
    let tok = cur.run_token.as_str().expect("token string");

    // Inject an unreadable/retired-key head directly into Redis.
    let keys = tamma_brain_redis::KeySpace::new(tamma_brain_redis::DEFAULT_PREFIX).expect("keys");
    let bad_scope = [0xAAu8; 16];
    let bad_key = keys.head(&bad_scope);
    mock.set_raw_no_ttl(&bad_key, b"0|not-a-valid-sealed-token".to_vec());

    // Erase must fail closed with 503 and must NOT delete the unreadable key.
    let fail = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-fail", "seat_id": "seat-alice"})),
        )
        .await;
    assert_eq!(
        fail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "unreadable key must fail closed: {}",
        fail.body
    );
    assert!(
        h.state.idem.head(&bad_scope).expect("store read").is_some(),
        "unreadable key must never be deleted"
    );

    // Remove the corrupt key, then simulate Redis failing halfway through the erase.
    h.state.idem.head_drop(&bad_scope).expect("drop bad");
    h.state
        .idem
        .head_note(&alice_scope, tok, 0)
        .expect("re-seed");
    mock.fail_after_commands(4);

    let mid_fail = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-fail", "seat_id": "seat-alice"})),
        )
        .await;
    assert_eq!(
        mid_fail.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "mid-erase Redis failure must return 503: {}",
        mid_fail.body
    );

    // Recover Redis and retry: succeeds with 200 and deletes Alice's remaining keys.
    mock.set_failing(false);
    let ok = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-fail", "seat_id": "seat-alice"})),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(h.state.idem.head(&alice_scope), Ok(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn term_ttl_expires_cleanly_and_late_continue_or_receipt_never_starts_second_run() {
    // 1. Redis: verify `term` gets a positive TTL while open `head` keeps no TTL.
    let mock = MockRedis::start().expect("mock");
    let h_redis = Harness::with(Options {
        redis: Some(redis_stores(&mock.url(), DEFAULT_TERMINAL_TTL_MS)),
        ..Options::default()
    });
    let c = h_redis.client("tenant-ttl", "seat-1").await;
    let (finished_id, _, _) = finish_sample_main(&c).await;
    let open = c.start("sample-main").await;
    assert_eq!(open.status, StatusCode::OK, "{}", open.body);
    let open_id = run_id_of(&open);

    let keys = tamma_brain_redis::KeySpace::new(tamma_brain_redis::DEFAULT_PREFIX).expect("keys");
    let term_pttl = mock
        .pttl(&keys.term(&scope_of(&finished_id)))
        .expect("term must have a 7-day TTL");
    assert!(
        term_pttl > 0 && term_pttl <= DEFAULT_TERMINAL_TTL_MS,
        "term must have a 7-day TTL, got {term_pttl}"
    );
    assert_eq!(
        mock.pttl(&keys.head(&scope_of(&open_id))),
        None,
        "open run head must have no TTL"
    );

    // 2. In-memory: advance past 7 days so `term` expires and is purged;
    //    a late `continue` and a late repeated receipt get a sensible answer
    //    (404 / 409) and never start a second run.
    let h = Harness::new();
    let c = h.client("tenant-ttl2", "seat-1").await;
    let (finished_id, last_token, last_seq) = finish_sample_main(&c).await;
    let finished_scope = scope_of(&finished_id);
    assert!(h
        .state
        .idem
        .terminal(&finished_scope)
        .expect("store read")
        .is_some());

    // Advance past the 7-day terminal TTL and purge.
    h.advance(DEFAULT_TERMINAL_TTL_MS + 60_000);
    h.state.idem.purge_expired(h.now());
    assert_eq!(h.state.idem.terminal(&finished_scope), Ok(None));

    // Refresh bearer after clock jump so auth succeeds.
    let c = Client {
        bearer: h.bearer_for("tenant-ttl2", "seat-1", SeatTier::Pro, true),
        ..c
    };

    // Late `continue` after `term` expired: cell/gateway answers 404 or 409, never 200.
    let cont = c
        .post("/v1/workflows/continue", json!({"run_id": finished_id}))
        .await;
    assert!(
        cont.status == StatusCode::NOT_FOUND || cont.status == StatusCode::CONFLICT,
        "expected 404 or 409 on late continue after term expiry, got {} {}",
        cont.status,
        cont.body
    );

    // Late repeated receipt after `term` expired: answers 409 (instance_finished / stale_step), never 200.
    let late = c
        .next(&last_token, last_seq, "implement", receipt(&["patch"]))
        .await;
    assert!(
        late.status == StatusCode::CONFLICT || late.status == StatusCode::NOT_FOUND,
        "expected 409 or 404 on late receipt after term expiry, got {} {}",
        late.status,
        late.body
    );
}
