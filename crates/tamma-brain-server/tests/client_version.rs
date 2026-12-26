//! Minimum Tamma Desktop version gate (`TAMMA_BRAIN_MIN_DESKTOP_VERSION`).

mod common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use common::*;
use serde_json::json;
use tamma_brain_core::CoreError;
use tamma_brain_protocol::{
    github as gh, CAPABILITY_OPTIONAL_MAX_TURNS, CLIENT_CAPABILITIES_HEADER, DPOP_HEADER,
    WORKFLOW_CATALOG_PATH,
};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
use tamma_brain_server::client_version::PlainVersion;

fn harness_with_min(min: Option<PlainVersion>) -> Harness {
    Harness::with(Options {
        min_desktop_version: min,
        ..Options::default()
    })
}

fn authed_req(
    c: &Client<'_>,
    method: Method,
    path: &str,
    ua: Option<&str>,
    body: Body,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method.clone())
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", c.bearer))
        .header(DPOP_HEADER, c.proof(method.as_str(), path))
        .header(CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS);
    if method != Method::GET && method != Method::DELETE {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(ua) = ua {
        b = b.header(header::USER_AGENT, ua);
    }
    b.body(body).expect("request")
}

fn plain_req(method: Method, path: &str, ua: Option<&str>, body: Body) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(ua) = ua {
        b = b.header(header::USER_AGENT, ua);
    }
    b.body(body).expect("request")
}

fn assert_version_retired(r: &Resp, label: &str) {
    assert_eq!(
        r.status,
        StatusCode::UPGRADE_REQUIRED,
        "{label}: got {} {}",
        r.status,
        shown(&r.body)
    );
    assert_eq!(
        r.body,
        json!({
            "code": "WORKFLOW.VERSION_RETIRED",
            "message": "Update Tamma Desktop to keep using Tamma AI.",
        }),
        "{label}"
    );
    assert!(
        !r.headers.contains_key(header::RETRY_AFTER),
        "{label}: must not send Retry-After"
    );
}

fn assert_invalid_run_token(r: &Resp, label: &str) {
    let expected_status = StatusCode::from_u16(CoreError::InvalidRunToken.http_status())
        .expect("valid HTTP status code");
    let expected_body = serde_json::to_value(CoreError::InvalidRunToken.to_wire(None))
        .expect("serialize invalid_run_token wire error");
    assert_eq!(
        r.status,
        expected_status,
        "{label}: got {} {}",
        r.status,
        shown(&r.body)
    );
    assert_eq!(r.body, expected_body, "{label}");
    assert!(
        !r.headers.contains_key(header::RETRY_AFTER),
        "{label}: must not send Retry-After"
    );
}

async fn metric_value(h: &Harness, metric_line_prefix: &str) -> u64 {
    let text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    text.lines()
        .find_map(|l| l.strip_prefix(metric_line_prefix))
        .and_then(|rest| rest.trim().parse::<u64>().ok())
        .unwrap_or_else(|| panic!("metric `{metric_line_prefix}` not found in:\n{text}"))
}

#[tokio::test]
async fn below_equal_and_above_versions() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 69)));
    let c = h.client("tenant-v", "seat-v").await;

    let start_body = || {
        Body::from(
            json!({
                "workflow_id": "sample-main",
                "issue": issue(),
                "protocol_version": "v2",
            })
            .to_string(),
        )
    };

    // Below: refused with 426 WORKFLOW.VERSION_RETIRED.
    let below = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.68"),
            start_body(),
        ))
        .await;
    assert_version_retired(&below, "below 0.1.68 < 0.1.69");

    // Equal: passes through and starts a run.
    let equal = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.69"),
            start_body(),
        ))
        .await;
    assert_eq!(
        equal.status,
        StatusCode::OK,
        "equal: {}",
        shown(&equal.body)
    );

    // Above (including dev builds from main, 0.1.78): passes through.
    let above = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.78"),
            start_body(),
        ))
        .await;
    assert_eq!(
        above.status,
        StatusCode::OK,
        "above: {}",
        shown(&above.body)
    );

    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        1
    );
}

#[tokio::test]
async fn numeric_comparison_0_1_9_vs_0_1_10() {
    // 0.1.9 < 0.1.10 numerically (lexicographically "0.1.9" > "0.1.10").
    let h_min_10 = harness_with_min(Some(PlainVersion::new(0, 1, 10)));
    let r = h_min_10
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.9"),
            Body::empty(),
        ))
        .await;
    assert_version_retired(&r, "0.1.9 < 0.1.10");

    // 0.1.10 >= 0.1.9 passes through (reaches auth -> 401 unauthorized, not 426).
    let h_min_9 = harness_with_min(Some(PlainVersion::new(0, 1, 9)));
    let r = h_min_9
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.10"),
            Body::empty(),
        ))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "0.1.10 >= 0.1.9");
    assert_eq!(r.body["code"], "unauthorized");
    assert_eq!(
        metric_value(
            &h_min_9,
            "tamma_brain_client_version_total{outcome=\"refused\"}"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn suffix_no_header_other_product_garbage_and_long_header_pass_through() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 69)));

    // Suffixes (-dev, +build): allowed, counted as unreadable.
    for ua in ["tamma-desktop/0.1.68-dev", "tamma-desktop/0.1.68+build.42"] {
        let r = h
            .send(plain_req(
                Method::POST,
                "/v1/workflows/start",
                Some(ua),
                Body::empty(),
            ))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "suffix {ua}");
        assert_eq!(r.body["code"], "unauthorized", "suffix {ua}");
    }

    // No User-Agent header and empty User-Agent: allowed, counted as no_version.
    for ua in [None, Some(""), Some("   ")] {
        let r = h
            .send(plain_req(
                Method::POST,
                "/v1/workflows/start",
                ua,
                Body::empty(),
            ))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "no header {ua:?}");
        assert_eq!(r.body["code"], "unauthorized");
    }

    // Other product: allowed, NOT counted as refused/no_version/unreadable.
    for ua in [
        "curl/8.5.0",
        "tamma-cli/0.1.0",
        "Tamma-Desktop/0.1.0",
        "tamma-desktop-extra/0.1.0",
    ] {
        let r = h
            .send(plain_req(
                Method::POST,
                "/v1/workflows/start",
                Some(ua),
                Body::empty(),
            ))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "other product {ua}");
        assert_eq!(r.body["code"], "unauthorized");
    }

    // Garbage and very long headers: allowed, counted as unreadable, never echoed in metrics.
    let long_ua = format!("tamma-desktop/0.1.0-{}", "x".repeat(4096));
    let very_long_garbage = "g".repeat(8192);
    let garbage_cases = [
        "garbage-token-xyz",
        "tamma-desktop/",
        "tamma-desktop/not-a-version",
        "tamma-desktop/0.1",
        "tamma-desktop/01.1.0",
        "tamma-desktop/0.1.68.1",
        long_ua.as_str(),
        very_long_garbage.as_str(),
    ];
    for ua in garbage_cases {
        let r = h
            .send(plain_req(
                Method::POST,
                "/v1/workflows/start",
                Some(ua),
                Body::empty(),
            ))
            .await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "garbage len={}",
            ua.len()
        );
        assert_eq!(r.body["code"], "unauthorized");
    }

    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        0
    );
    assert_eq!(
        metric_value(
            &h,
            "tamma_brain_client_version_total{outcome=\"no_version\"}"
        )
        .await,
        3
    );
    // 2 suffixes + 8 garbage/long = 10 unreadable.
    assert_eq!(
        metric_value(
            &h,
            "tamma_brain_client_version_total{outcome=\"unreadable\"}"
        )
        .await,
        10
    );

    // Ensure no client-supplied header text ever leaks into /v1/metrics.
    let metrics_text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(!metrics_text.contains("garbage-token-xyz"));
    assert!(!metrics_text.contains("0.1.68"));
    assert!(!metrics_text.contains("tamma-desktop"));
}

#[tokio::test]
async fn setting_off_allows_old_versions() {
    let h = harness_with_min(None);
    let c = h.client("tenant-off", "seat-off").await;

    let r = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.0.1"),
            Body::from(
                json!({
                    "workflow_id": "sample-main",
                    "issue": issue(),
                    "protocol_version": "v2",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        0
    );
}

#[tokio::test]
async fn next_step_respond_start_and_other_refused_routes() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 69)));
    let old_ua = Some("tamma-desktop/0.1.68");

    // next-step and respond: exact invalid_run_token status + body shape.
    for path in ["/v1/workflows/next-step", "/v1/workflows/respond"] {
        let r = h
            .send(plain_req(
                Method::POST,
                path,
                old_ua,
                Body::from("not json"),
            ))
            .await;
        assert_invalid_run_token(&r, path);
    }

    // start, device register, and all other refused routes: 426 WORKFLOW.VERSION_RETIRED.
    let refused_426: &[(Method, &str)] = &[
        (Method::POST, "/v1/devices/register"),
        (Method::POST, "/v1/workflows/start"),
        (Method::GET, WORKFLOW_CATALOG_PATH),
        (Method::POST, "/v1/workflows/events"),
        (Method::POST, "/v1/workflows/evaluate"),
        (Method::POST, "/v1/workflows/active"),
        (Method::POST, "/v1/workflows/open"),
        (Method::POST, "/v1/workflows/continue"),
        (Method::POST, "/v1/orc/decide"),
        (Method::GET, gh::PATH_INSTALL),
        (Method::GET, gh::PATH_INSTALLATIONS),
        (Method::POST, gh::PATH_INSTALLATIONS),
        (Method::POST, gh::PATH_BINDINGS),
        (Method::GET, gh::PATH_EVENTS),
    ];
    for (method, path) in refused_426 {
        let r = h
            .send(plain_req(
                method.clone(),
                path,
                old_ua,
                Body::from("not json"),
            ))
            .await;
        assert_version_retired(&r, &format!("{method} {path}"));
    }

    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        2 + refused_426.len() as u64
    );
}

#[tokio::test]
async fn head_on_get_refused_routes_is_refused_before_auth() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 69)));
    let old_ua = Some("tamma-desktop/0.1.68");
    let auth_failures_before = metric_value(&h, "tamma_brain_auth_failures_total ").await;

    let head_refused = [
        WORKFLOW_CATALOG_PATH,
        gh::PATH_INSTALL,
        gh::PATH_INSTALLATIONS,
        gh::PATH_EVENTS,
    ];
    for path in head_refused {
        let r = h
            .send(plain_req(Method::HEAD, path, old_ua, Body::empty()))
            .await;
        assert_eq!(
            r.status,
            StatusCode::UPGRADE_REQUIRED,
            "HEAD {path}: got {}",
            r.status
        );
        assert!(
            !r.headers.contains_key(header::RETRY_AFTER),
            "HEAD {path}: must not send Retry-After"
        );
        assert!(r.raw.is_empty(), "HEAD {path}: response body must be empty");
    }

    assert_eq!(
        metric_value(&h, "tamma_brain_auth_failures_total ").await,
        auth_failures_before
    );
    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        head_refused.len() as u64
    );
}

#[tokio::test]
async fn every_allowed_route_works_with_old_version() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 69)));
    let old_ua = "tamma-desktop/0.1.0";

    // Ops / health / version / metrics: all 200.
    for path in ["/healthz", "/readyz", "/version", "/v1/metrics"] {
        let r = h
            .send(plain_req(Method::GET, path, Some(old_ua), Body::empty()))
            .await;
        assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", shown(&r.body));
    }

    // Admin routes: reach admin auth (401 unauthorized, never 426), and with admin bearer succeed.
    for (method, path) in [
        (Method::GET, "/v1/admin/analytics"),
        (Method::GET, "/v1/admin/packs"),
        (Method::GET, "/v1/admin/cells"),
    ] {
        let req = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::USER_AGENT, old_ua)
            .header(header::AUTHORIZATION, format!("Bearer {}", h.admin_bearer))
            .body(Body::empty())
            .expect("req");
        let r = h.send(req).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{method} {path}: {}",
            shown(&r.body)
        );
    }
    for path in [
        "/v1/admin/cells/register",
        "/v1/admin/cells/drain",
        "/v1/admin/cells/offline",
    ] {
        let r = h
            .send(plain_req(Method::POST, path, Some(old_ua), Body::empty()))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "POST {path}");
        assert_eq!(r.body["code"], "unauthorized");
    }

    // Seat cleanup / cancel / revoke / erase routes: never refused by version gate.
    for path in [
        "/v1/devices/revoke",
        "/v1/workflows/cancel",
        "/v1/workflows/open/cancel",
        "/v1/seats/erase",
    ] {
        let r = h
            .send(plain_req(Method::POST, path, Some(old_ua), Body::empty()))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "POST {path}");
        assert_eq!(r.body["code"], "unauthorized");
    }

    // GitHub webhook, callback, and disconnect/unbind routes: never refused by version gate.
    let webhook = h
        .send(plain_req(
            Method::POST,
            gh::PATH_WEBHOOK,
            Some(old_ua),
            Body::empty(),
        ))
        .await;
    assert_eq!(webhook.status, StatusCode::SERVICE_UNAVAILABLE, "webhook");

    let callback = h
        .send(plain_req(
            Method::GET,
            gh::PATH_CALLBACK,
            Some(old_ua),
            Body::empty(),
        ))
        .await;
    assert_eq!(callback.status, StatusCode::SERVICE_UNAVAILABLE, "callback");

    for path in [gh::PATH_INSTALLATIONS, gh::PATH_BINDINGS] {
        let r = h
            .send(plain_req(Method::DELETE, path, Some(old_ua), Body::empty()))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "DELETE {path}");
        assert_eq!(r.body["code"], "unauthorized");
    }

    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        0
    );
}

#[tokio::test]
async fn refused_call_reaches_neither_auth_nor_database_nor_cell() {
    let mock_redis = MockRedis::start().expect("mock redis");
    let redis_cfg = RedisConfig::new(mock_redis.url())
        .with_pool_size(2)
        .with_timeout(Duration::from_millis(2_000));
    let stores = RedisStores::connect(&redis_cfg, StoreSettings::default()).expect("redis");
    let pools = cell::Pools::start();

    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        redis: Some(stores),
        pools: Some(pools.clone()),
        ..Options::default()
    });

    // Baseline counts after startup PING.
    let redis_cmds_before = mock_redis.command_count();
    let auth_failures_before = metric_value(&h, "tamma_brain_auth_failures_total ").await;
    assert!(pools.desktop.hits().is_empty());
    assert!(pools.saas.hits().is_empty());

    // Send malformed JSON, no auth, no DPoP, and an old Desktop User-Agent.
    let r_start = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.68"),
            Body::from("{not valid json"),
        ))
        .await;
    assert_version_retired(&r_start, "start");

    let r_next = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.68"),
            Body::from("{not valid json"),
        ))
        .await;
    assert_invalid_run_token(&r_next, "next-step");

    let r_respond = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.68"),
            Body::from("{not valid json"),
        ))
        .await;
    assert_invalid_run_token(&r_respond, "respond");

    let r_reg = h
        .send(plain_req(
            Method::POST,
            "/v1/devices/register",
            Some("tamma-desktop/0.1.68"),
            Body::from("{not valid json"),
        ))
        .await;
    assert_version_retired(&r_reg, "register");

    // Auth check was never reached.
    assert_eq!(
        metric_value(&h, "tamma_brain_auth_failures_total ").await,
        auth_failures_before
    );
    // Database (Redis) was never touched.
    assert_eq!(mock_redis.command_count(), redis_cmds_before);
    // Neither cell pool was touched.
    assert!(pools.desktop.hits().is_empty());
    assert!(pools.saas.hits().is_empty());
    assert_eq!(
        metric_value(&h, "tamma_brain_client_version_total{outcome=\"refused\"}").await,
        4
    );
}

fn assert_protocol_update_required(r: &Resp, label: &str) {
    assert_eq!(
        r.status,
        StatusCode::UPGRADE_REQUIRED,
        "{label}: got {} {}",
        r.status,
        shown(&r.body)
    );
    assert_eq!(
        r.body,
        json!({
            "code": "PROTOCOL.UPDATE_REQUIRED",
            "message": "Update Tamma Desktop to keep using Tamma AI.",
        }),
        "{label}"
    );
    assert!(
        !r.headers.contains_key(header::RETRY_AFTER),
        "{label}: must not send Retry-After"
    );
}

#[tokio::test]
async fn hard_floor_above_0_1_70_uses_protocol_update_required_for_0_1_70_and_newer() {
    let h = harness_with_min(Some(PlainVersion::new(0, 1, 80)));

    // 0.1.69 (below 0.1.70): keeps legacy answers (426 WORKFLOW.VERSION_RETIRED,
    // and 401 invalid_run_token on next-step/respond).
    for (method, path) in [
        (Method::POST, "/v1/workflows/start"),
        (Method::GET, WORKFLOW_CATALOG_PATH),
    ] {
        let r = h
            .send(plain_req(
                method,
                path,
                Some("tamma-desktop/0.1.69"),
                Body::empty(),
            ))
            .await;
        assert_version_retired(&r, &format!("0.1.69 {path}"));
    }
    for path in ["/v1/workflows/next-step", "/v1/workflows/respond"] {
        let r = h
            .send(plain_req(
                Method::POST,
                path,
                Some("tamma-desktop/0.1.69"),
                Body::empty(),
            ))
            .await;
        assert_invalid_run_token(&r, &format!("0.1.69 {path}"));
    }

    // 0.1.70 and 0.1.78: 426 PROTOCOL.UPDATE_REQUIRED on EVERY refused route,
    // including next-step, respond, start, and GET catalog.
    for ua in ["tamma-desktop/0.1.70", "tamma-desktop/0.1.78"] {
        for (method, path) in [
            (Method::POST, "/v1/workflows/start"),
            (Method::POST, "/v1/workflows/next-step"),
            (Method::POST, "/v1/workflows/respond"),
            (Method::GET, WORKFLOW_CATALOG_PATH),
        ] {
            let r = h
                .send(plain_req(method, path, Some(ua), Body::empty()))
                .await;
            assert_protocol_update_required(&r, &format!("{ua} {path}"));
        }
    }

    // 0.1.80: passes through to auth (401 unauthorized, not 426).
    for (method, path) in [
        (Method::POST, "/v1/workflows/start"),
        (Method::POST, "/v1/workflows/next-step"),
        (Method::POST, "/v1/workflows/respond"),
        (Method::GET, WORKFLOW_CATALOG_PATH),
    ] {
        let r = h
            .send(plain_req(
                method,
                path,
                Some("tamma-desktop/0.1.80"),
                Body::empty(),
            ))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "0.1.80 {path}");
        assert_eq!(r.body["code"], "unauthorized", "0.1.80 {path}");
    }
}

#[tokio::test]
async fn start_floor_refuses_new_start_but_allows_existing_run_children_and_start_replay() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 80)),
        desktop_pause_version: None,
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-sf", "seat-sf").await;

    // 0.1.68 still gets today's legacy answers.
    let r68_start = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.68"),
            Body::empty(),
        ))
        .await;
    assert_version_retired(&r68_start, "0.1.68 start");
    let r68_next = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.68"),
            Body::empty(),
        ))
        .await;
    assert_invalid_run_token(&r68_next, "0.1.68 next-step");

    // 0.1.75 (below start floor 0.1.80): a new start is refused with 426 PROTOCOL.UPDATE_REQUIRED,
    // without touching the cell.
    let hits_before = pools.desktop.hits().len();
    let new_start = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.75"),
            Body::from(
                json!({
                    "workflow_id": "sample-main",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "client_request_id": "new-start-75",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_protocol_update_required(&new_start, "0.1.75 new start");
    assert_eq!(pools.desktop.hits().len(), hits_before);

    // A start that already succeeded (e.g. before the floor was raised) can be
    // replayed with the same client_request_id even by 0.1.75.
    let shared_start_body = json!({
        "workflow_id": "sample-main",
        "issue": issue(),
        "protocol_version": "v2",
        "client_request_id": "already-started-run",
    });
    let started = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.80"),
            Body::from(shared_start_body.to_string()),
        ))
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", shown(&started.body));

    let replayed = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.75"),
            Body::from(shared_start_body.to_string()),
        ))
        .await;
    assert_eq!(replayed.status, StatusCode::OK, "{}", shown(&replayed.body));
    assert!(replayed
        .headers
        .contains_key(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER));
    assert_eq!(replayed.raw, started.raw);

    // Device registration, catalog, active, open, events, evaluate, orc/decide,
    // respond, continue, cancel all stay allowed for 0.1.75.
    let cat = h
        .send(authed_req(
            &c,
            Method::GET,
            WORKFLOW_CATALOG_PATH,
            Some("tamma-desktop/0.1.75"),
            Body::empty(),
        ))
        .await;
    assert_ne!(cat.status, StatusCode::UPGRADE_REQUIRED, "catalog");
    let reg = h
        .send(plain_req(
            Method::POST,
            "/v1/devices/register",
            Some("tamma-desktop/0.1.75"),
            Body::empty(),
        ))
        .await;
    assert_eq!(reg.status, StatusCode::UNAUTHORIZED, "register allowed");

    // Existing open run (parent + spawned child runs) goes all the way to completion on 0.1.75.
    let mut cur = Cursor::from_start(&started);
    let mut safety = 0;
    loop {
        safety += 1;
        assert!(safety < 20, "run did not finish");
        let r = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/next-step",
                Some("tamma-desktop/0.1.75"),
                Body::from(
                    json!({
                        "run_token": cur.run_token,
                        "step_seq": cur.step_seq,
                        "stage_id": cur.stage,
                        "receipt": receipt(&["plan", "patch", "review", "test_report", "summary"]),
                    })
                    .to_string(),
                ),
            ))
            .await;
        assert_eq!(r.status, StatusCode::OK, "parent step: {}", shown(&r.body));
        let kind = cur.apply(&r);
        if kind == "complete" || kind == "halt" || kind == "escalate" {
            break;
        }
        if kind == "spawn_sub_workflows" {
            let children = r.body["decision"]["body"]["children"]
                .as_array()
                .expect("children");
            let mut summaries = Vec::new();
            for ch in children {
                let mut ccur = Cursor {
                    run_token: ch["run_token"].clone(),
                    step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
                    stage: ch["directive"]["stage_id"]
                        .as_str()
                        .expect("stage")
                        .to_string(),
                };
                let cr = h
                    .send(authed_req(
                        &c,
                        Method::POST,
                        "/v1/workflows/next-step",
                        Some("tamma-desktop/0.1.75"),
                        Body::from(
                            json!({
                                "run_token": ccur.run_token,
                                "step_seq": ccur.step_seq,
                                "stage_id": ccur.stage,
                                "receipt": receipt(&["test_report"]),
                            })
                            .to_string(),
                        ),
                    ))
                    .await;
                assert_eq!(cr.status, StatusCode::OK, "child step: {}", shown(&cr.body));
                let ckind = ccur.apply(&cr);
                assert_eq!(ckind, "complete");
                summaries.push(json!({
                    "child_run_id": ch["child_run_id"],
                    "outcome": "succeeded",
                    "completion_proof": cr.body["run_token"],
                }));
            }
            let mut fan = receipt(&[]);
            fan["child_summaries"] = json!(summaries);
            let fr = h
                .send(authed_req(
                    &c,
                    Method::POST,
                    "/v1/workflows/next-step",
                    Some("tamma-desktop/0.1.75"),
                    Body::from(
                        json!({
                            "run_token": cur.run_token,
                            "step_seq": cur.step_seq,
                            "stage_id": cur.stage,
                            "receipt": fan,
                        })
                        .to_string(),
                    ),
                ))
                .await;
            assert_eq!(fr.status, StatusCode::OK, "fan-in: {}", shown(&fr.body));
            let fkind = cur.apply(&fr);
            if fkind == "complete" || fkind == "halt" || fkind == "escalate" {
                break;
            }
        }
    }
}

#[tokio::test]
async fn pause_version_refuses_mid_run_without_mutating_and_newer_version_continues() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 85)),
        desktop_pause_version: Some(PlainVersion::new(0, 1, 80)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-pv", "seat-pv").await;

    // Start a run with 0.1.85 and advance to step 2.
    let started = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "workflow_id": "single-issue-cycle",
                    "issue": issue(),
                    "protocol_version": "v2",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", shown(&started.body));
    let mut cur = Cursor::from_start(&started);
    let step1 = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "run_token": cur.run_token,
                    "step_seq": cur.step_seq,
                    "stage_id": cur.stage,
                    "receipt": receipt(&["plan"]),
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(step1.status, StatusCode::OK, "{}", shown(&step1.body));
    assert_eq!(cur.apply(&step1), "execute");
    let step2_seq = cur.step_seq;
    let step2_stage = cur.stage.clone();

    // 0.1.82 (>= pause 0.1.80 AND < start floor 0.1.85): refused on next-step,
    // respond, and continue with 426 PROTOCOL.UPDATE_REQUIRED, without touching the cell.
    let hits_before = pools.desktop.hits().len();
    for path in [
        "/v1/workflows/next-step",
        "/v1/workflows/respond",
        "/v1/workflows/continue",
    ] {
        let r = h
            .send(plain_req(
                Method::POST,
                path,
                Some("tamma-desktop/0.1.82"),
                Body::from("{not json"),
            ))
            .await;
        assert_protocol_update_required(&r, &format!("0.1.82 {path}"));
    }
    assert_eq!(pools.desktop.hits().len(), hits_before);

    // Cancel stays allowed for 0.1.82.
    let cancel_probe = h
        .send(plain_req(
            Method::POST,
            "/v1/workflows/cancel",
            Some("tamma-desktop/0.1.82"),
            Body::empty(),
        ))
        .await;
    assert_eq!(cancel_probe.status, StatusCode::UNAUTHORIZED);
    assert_eq!(cancel_probe.body["code"], "unauthorized");

    // 0.1.75 (< pause 0.1.80): NOT refused in the middle of a run.
    let resumed_75 = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.75"),
            Body::from(
                json!({
                    "run_token": cur.run_token,
                    "resume_state": "suspended",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(
        resumed_75.status,
        StatusCode::OK,
        "0.1.75 mid-run respond must pass: {}",
        shown(&resumed_75.body)
    );
    assert_eq!(resumed_75.body["decision"]["body"]["step_seq"], step2_seq);
    assert_eq!(resumed_75.body["decision"]["body"]["stage_id"], step2_stage);

    // Same run continues at the exact same step with newer version 0.1.85 and finishes.
    let done = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "run_token": cur.run_token,
                    "step_seq": cur.step_seq,
                    "stage_id": cur.stage,
                    "receipt": receipt(&["patch"]),
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", shown(&done.body));
    assert_eq!(done.body["decision"]["kind"], "complete");
}
