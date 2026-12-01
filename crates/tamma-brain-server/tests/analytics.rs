//! Brainalytics JSON endpoint (`GET /v1/admin/analytics`).

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use common::*;
use serde_json::json;
use tamma_brain_protocol::admin::AdminAnalyticsResponse;

#[tokio::test]
async fn analytics_requires_admin_bearer() {
    let h = Harness::new();

    // Missing Authorization header -> 401.
    let unauth = h
        .send(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/admin/analytics")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);

    // Wrong bearer -> 401.
    let wrong = h
        .send(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/admin/analytics")
                .header("authorization", "Bearer wrong-token")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn analytics_reports_live_counters_routes_packs_and_cells() {
    let h = Harness::new();

    // Register one desktop cell and one saas cell, then drain the saas cell.
    let reg_d = h
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(json!({
                "cell_id": "cell-desktop-1",
                "pool": "desktop",
                "base_url": "http://127.0.0.1:19101",
                "region": "eu-central",
                "weight": 100
            })),
        )
        .await;
    assert_eq!(reg_d.status, StatusCode::CREATED, "{}", reg_d.body);

    let reg_s = h
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(json!({
                "cell_id": "cell-saas-1",
                "pool": "saas",
                "base_url": "http://127.0.0.1:19102",
                "region": "eu-central",
                "weight": 100
            })),
        )
        .await;
    assert_eq!(reg_s.status, StatusCode::CREATED, "{}", reg_s.body);

    let drain_s = h
        .admin(
            Method::POST,
            "/v1/admin/cells/drain",
            Some(json!({ "cell_id": "cell-saas-1" })),
        )
        .await;
    assert_eq!(drain_s.status, StatusCode::OK, "{}", drain_s.body);

    // Drive real traffic: register a device, start a workflow, advance a step, and trigger a 401.
    let c = h.client("tenant-alpha", "seat-1").await;
    let start = c.start("issue-to-pr").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let (kind, _) = cur.step(&c, receipt(&["summary"])).await;
    assert_eq!(kind, "execute");

    // Revoke the device via admin bearer.
    let rev = h
        .admin(
            Method::POST,
            "/v1/devices/revoke",
            Some(json!({
                "tenant_id": "tenant-alpha",
                "seat_id": "seat-1",
                "device_id": c.device_id
            })),
        )
        .await;
    assert_eq!(rev.status, StatusCode::OK, "{}", rev.body);

    // Trigger one unauthenticated request to bump 4xx.
    let _ = h
        .send(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/admin/analytics")
                .body(Body::empty())
                .expect("request"),
        )
        .await;

    let resp = h.admin(Method::GET, "/v1/admin/analytics", None).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);

    let snap: AdminAnalyticsResponse =
        serde_json::from_value(resp.body.clone()).expect("valid AdminAnalyticsResponse");
    assert_eq!(snap.backend, "pack");
    assert!(snap.audit_healthy);
    assert!(snap.generated_at_ms >= BASE_MS);

    // Workload & security totals.
    assert_eq!(snap.totals.runs_started, 1);
    assert_eq!(snap.totals.devices_revoked, 1);
    assert!(snap.totals.requests_total >= 7);
    assert!(snap.totals.status_2xx >= 6);
    assert!(snap.totals.status_4xx >= 1);
    assert_eq!(snap.totals.status_5xx, 0);

    // Pack summary (`reference@1.1.0` active, `reference@1.0.0` draining).
    assert_eq!(snap.packs.total, 2);
    assert_eq!(snap.packs.active, 1);
    assert_eq!(snap.packs.draining, 1);
    assert_eq!(
        snap.packs.active_version.as_deref(),
        Some("reference@1.1.0")
    );

    // Cell pool isolation summary.
    assert_eq!(snap.cells.total, 2);
    assert_eq!(snap.cells.active, 1);
    assert_eq!(snap.cells.draining, 1);
    assert_eq!(snap.cells.offline, 0);
    assert_eq!(snap.cells.desktop_total, 1);
    assert_eq!(snap.cells.desktop_active, 1);
    assert_eq!(snap.cells.saas_total, 1);
    assert_eq!(snap.cells.saas_active, 0);

    // Per-route latency & monotonic quantiles.
    let start_route = snap
        .routes
        .iter()
        .find(|r| r.route == "/v1/workflows/start")
        .expect("/v1/workflows/start route");
    assert_eq!(start_route.total, 1);
    assert_eq!(start_route.status_2xx, 1);
    assert!(start_route.p50_ms <= start_route.p95_ms);
    assert!(start_route.p95_ms <= start_route.p99_ms);

    // Ensure no tenant, seat or device identifiers leak into analytics JSON.
    let raw = serde_json::to_string(&snap).expect("serialize");
    assert!(!raw.contains("tenant-alpha"));
    assert!(!raw.contains("seat-1"));
    assert!(!raw.contains(&c.device_id));
}
