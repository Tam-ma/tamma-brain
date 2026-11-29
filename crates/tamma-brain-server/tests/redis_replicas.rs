//! Two gateway replicas sharing one Redis (in-process RESP2 mock): devices,
//! DPoP replay, idempotency, stale-step rejection, revocation and `/readyz`
//! are consistent no matter which replica a request lands on.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::json;
use tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER;
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};

fn redis_stores(url: &str) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    RedisStores::connect(&cfg, StoreSettings::default()).expect("redis")
}

/// Two replicas of one deployment: same keys, separate Redis pools.
fn replicas(m: &MockRedis) -> (Harness, Harness) {
    let id = ReplicaIdentity::generate();
    let mk = || {
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis_stores(&m.url())),
            ..Options::default()
        })
    };
    (mk(), mk())
}

/// The same seat + device, talking to another replica.
fn via<'a>(c: &Client<'_>, h: &'a Harness) -> Client<'a> {
    Client {
        h,
        bearer: c.bearer.clone(),
        device: c.device.clone(),
        device_id: c.device_id.clone(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replicas_share_devices_replay_and_idempotency() {
    let m = MockRedis::start().expect("mock");
    let (ha, hb) = replicas(&m);

    for h in [&ha, &hb] {
        let r = h.get("/readyz").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["redis_ok"], true);
    }

    // Registered on A, usable on B.
    let ca = ha.client("tenant-r", "seat-1").await;
    let cb = via(&ca, &hb);
    let start = cb.start("issue-to-pr").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);

    // A DPoP proof accepted by A is a replay on B.
    let path = "/v1/workflows/start";
    let proof = ca.proof("POST", path);
    let body = json!({"workflow_id": "issue-to-pr", "issue": issue()});
    let first = ca.raw_post(path, body.clone(), Some(proof.clone())).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let replayed = cb.raw_post(path, body, Some(proof)).await;
    assert_eq!(replayed.status, StatusCode::FORBIDDEN, "{}", replayed.body);

    // Step answered by A; the identical retry on B replays A's exact bytes.
    let (seq, stage, token) = (cur.step_seq, cur.stage.clone(), cur.run_token.clone());
    let (_, on_a) = cur.step(&ca, receipt(&["plan"])).await;
    let retry = cb.next(&token, seq, &stage, receipt(&["plan"])).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.body);
    assert_eq!(retry.raw, on_a.raw);
    assert_eq!(
        retry
            .headers
            .get(IDEMPOTENT_REPLAY_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    // A different receipt for the answered step conflicts on either replica.
    let conflict = cb.next(&token, seq, &stage, failing()).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.body);

    // Revoked on B → rejected on A on the very next request.
    let r = cb
        .post("/v1/devices/revoke", json!({"device_id": ca.device_id}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["revoked"], true);
    let r = ca.start("issue-to-pr").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    // And it cannot be re-enrolled on either replica.
    let r = ca.register().await;
    assert!(r.status.is_client_error(), "{}", r.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redis_outage_fails_closed_and_flips_readiness() {
    let m = MockRedis::start().expect("mock");
    let (ha, _hb) = replicas(&m);
    let c = ha.client("tenant-o", "seat-1").await;

    m.set_failing(true);
    let r = ha.get("/readyz").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.body["redis_ok"], false);
    // Device lookups fail closed: no request is served without Redis.
    let r = c.start("issue-to-pr").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);

    m.set_failing(false);
    let r = ha.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = c.start("issue-to-pr").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn in_memory_mode_reports_no_redis_probe() {
    let h = Harness::new();
    let r = h.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.get("redis_ok").is_none());
    assert_eq!(r.body["status"], "ready");
}
