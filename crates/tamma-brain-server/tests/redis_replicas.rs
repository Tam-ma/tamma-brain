//! Two gateway replicas sharing one Redis (in-process RESP2 mock): devices,
//! DPoP replay, idempotency, stale-step rejection, revocation, the cell
//! registry (register / drain / offline) and `/readyz` are consistent no
//! matter which replica a request lands on.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use tamma_brain_core::cells::CellDirectory;
use tamma_brain_protocol::{admin::CellStatus, CellPool, IDEMPOTENT_REPLAY_HEADER};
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
    let pools = cell::Pools::start();
    let mk = || {
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis_stores(&m.url())),
            pools: Some(pools.clone()),
            ..Options::default()
        })
    };
    (mk(), mk())
}

/// Two replicas whose cell directories share the Redis cell registry, exactly
/// as `ServerConfig::from_env` wires them with `TAMMA_BRAIN_REDIS_URL`. No
/// cell is registered yet.
fn cell_replicas(m: &MockRedis) -> (Harness, Harness) {
    let id = ReplicaIdentity::generate();
    let pools = cell::Pools::start();
    let mk = || {
        let redis = redis_stores(&m.url());
        let cells = Arc::new(CellDirectory::with_registry(
            redis.pins.clone(),
            redis.cells.clone(),
        ));
        cells.sync_from_registry().expect("startup sync");
        Harness::with(Options {
            replica: Some(id.clone()),
            redis: Some(redis),
            cells,
            cell_settings: Some(pools.settings()),
            ..Options::default()
        })
    };
    (mk(), mk())
}

fn cell_status<'a>(list: &'a Value, cell_id: &str) -> Option<&'a str> {
    list["cells"]
        .as_array()?
        .iter()
        .find(|c| c["cell_id"] == cell_id)?["status"]
        .as_str()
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
    let start = cb.start("sample-main").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);

    // A DPoP proof accepted by A is a replay on B.
    let path = "/v1/workflows/start";
    let proof = ca.proof("POST", path);
    let body = json!({"workflow_id": "sample-main", "issue": issue()});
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
    let r = ca.start("sample-main").await;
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
    let r = c.start("sample-main").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);

    m.set_failing(false);
    let r = ha.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = c.start("sample-main").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seat_erase_on_one_replica_takes_effect_on_all_and_retries_on_outage() {
    let m = MockRedis::start().expect("mock");
    let (ha, hb) = replicas(&m);
    let ca = ha.client("tenant-z", "seat-1").await;
    let body = json!({"tenant_id": "tenant-z", "seat_id": "seat-1"});

    // Redis down: the erase is not confirmed, so the caller retries.
    m.set_failing(true);
    let r = hb
        .admin(Method::POST, "/v1/seats/erase", Some(body.clone()))
        .await;
    assert!(r.status.is_server_error(), "{}: {}", r.status, r.body);
    m.set_failing(false);
    assert_eq!(ca.start("sample-main").await.status, StatusCode::OK);

    let r = hb.admin(Method::POST, "/v1/seats/erase", Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["erased"], true);
    let r = ca.start("sample-main").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    assert!(ca.register().await.status.is_client_error());
    // No active-device hash is left for the seat; its tombstones expire.
    let names = m.key_names();
    assert!(!names
        .iter()
        .any(|k| k.ends_with("{tenant-z/seat-1}:active")));
    let tomb = names
        .iter()
        .find(|k| k.ends_with("{tenant-z/seat-1}:revoked"))
        .expect("tombstones");
    assert!(m.pttl(tomb).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_cell_lifecycle_propagates_across_replicas() {
    let m = MockRedis::start().expect("mock");
    let (ha, hb) = cell_replicas(&m);
    let cell = "desktop-cell-1";

    // Registered on A → listed on B immediately (admin reads re-sync).
    let r = ha
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(json!({
                "cell_id": cell,
                "pool": "desktop",
                "base_url": "http://desktop-cell-1.cells.internal:8080",
                "region": "eu-central"
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(cell_status(&r.body, cell), Some("active"));
    let r = hb.admin(Method::GET, "/v1/admin/cells", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(cell_status(&r.body, cell), Some("active"));
    assert_eq!(r.body["cells"][0]["region"], "eu-central");
    // B places new runs there.
    assert_eq!(
        hb.state
            .cells
            .assign_tenant_for_seat(CellPool::Desktop, "tenant-x", "s")
            .expect("place")
            .cell_id,
        cell
    );

    // Drained on A → B's background sync picks it up without any admin call.
    let sync_b = hb
        .state
        .spawn_cell_sync(Duration::from_millis(20))
        .expect("registry attached");
    let r = ha
        .admin(
            Method::POST,
            "/v1/admin/cells/drain",
            Some(json!({"cell_id": cell})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(cell_status(&r.body, cell), Some("draining"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while hb.state.cells.get(cell).map(|c| c.status) != Some(CellStatus::Draining) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "B never synced the drain"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sync_b.abort();
    let r = hb.admin(Method::GET, "/v1/admin/cells", None).await;
    assert_eq!(cell_status(&r.body, cell), Some("draining"));
    // In-flight runs keep routing; new placements stop.
    assert!(hb.state.cells.route_pinned(CellPool::Desktop, cell).is_ok());
    assert!(hb
        .state
        .cells
        .assign_tenant_for_seat(CellPool::Desktop, "tenant-y", "s")
        .is_err());

    // Offline on B → A sees it after sync.
    let r = hb
        .admin(
            Method::POST,
            "/v1/admin/cells/offline",
            Some(json!({"cell_id": cell})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(cell_status(&r.body, cell), Some("offline"));
    assert!(ha.state.cells.sync_from_registry().expect("sync A"));
    assert_eq!(
        ha.state.cells.get(cell).expect("cell").status,
        CellStatus::Offline
    );
    let r = ha.admin(Method::GET, "/v1/admin/cells", None).await;
    assert_eq!(cell_status(&r.body, cell), Some("offline"));

    // A pool change is rejected on the other replica too.
    let r = hb
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(json!({
                "cell_id": cell,
                "pool": "saas",
                "base_url": "http://desktop-cell-1.cells.internal:8080"
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    // Unknown cells are 404 on any replica.
    let r = ha
        .admin(
            Method::POST,
            "/v1/admin/cells/drain",
            Some(json!({"cell_id": "nope"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);

    // Registry outage: admin reads and writes fail rather than lie.
    m.set_failing(true);
    let r = ha.admin(Method::GET, "/v1/admin/cells", None).await;
    assert!(r.status.is_server_error(), "{}", r.body);
    m.set_failing(false);
}

#[tokio::test]
async fn in_memory_mode_reports_no_redis_probe() {
    let h = Harness::new();
    let r = h.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.get("redis_ok").is_none());
    assert_eq!(r.body["status"], "ready");
    assert!(h.state.spawn_cell_sync(Duration::from_millis(10)).is_none());
}
