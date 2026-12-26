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

    // Existing open run (parent + spawned child runs via `fanout-review`) goes
    // all the way to completion on 0.1.75: spawn_sub_workflows, exactly 2
    // children, `child_run_token`, outcome `"completed"`, and parent `"complete"`
    // are all required.
    let fanout_started = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.80"),
            Body::from(
                json!({
                    "workflow_id": "fanout-review",
                    "issue": issue(),
                    "protocol_version": "v2",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(
        fanout_started.status,
        StatusCode::OK,
        "{}",
        shown(&fanout_started.body)
    );
    let mut parent = Cursor::from_start(&fanout_started);
    let spawn = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.75"),
            Body::from(
                json!({
                    "run_token": parent.run_token,
                    "step_seq": parent.step_seq,
                    "stage_id": parent.stage,
                    "receipt": receipt(&["plan"]),
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(spawn.status, StatusCode::OK, "{}", shown(&spawn.body));
    assert_eq!(parent.apply(&spawn), "spawn_sub_workflows");
    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children");
    assert_eq!(children.len(), 2, "expected exactly 2 children");
    let mut summaries = Vec::new();
    for ch in children {
        let mut ccur = Cursor {
            run_token: ch["child_run_token"].clone(),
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
                        "receipt": receipt(&["review"]),
                    })
                    .to_string(),
                ),
            ))
            .await;
        assert_eq!(cr.status, StatusCode::OK, "child step: {}", shown(&cr.body));
        assert_eq!(ccur.apply(&cr), "complete");
        summaries.push(json!({
            "child_run_id": ch["child_run_id"],
            "outcome": "completed",
            "completion_proof": cr.body["run_token"],
        }));
    }
    let mut fan_in = receipt(&[]);
    fan_in["child_summaries"] = json!(summaries);
    let fr = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.75"),
            Body::from(
                json!({
                    "run_token": parent.run_token,
                    "step_seq": parent.step_seq,
                    "stage_id": parent.stage,
                    "receipt": fan_in,
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(fr.status, StatusCode::OK, "fan-in: {}", shown(&fr.body));
    assert_eq!(parent.apply(&fr), "complete");
}

#[tokio::test]
async fn refused_start_is_fresh_after_update_and_then_replays_once() {
    use std::sync::Arc;
    use tamma_brain_core::store::InMemoryIdempotencyStore;
    use tamma_brain_protocol::{internal::PATH_START, IDEMPOTENT_REPLAY_HEADER};

    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 80)),
        idempotency: Some(idem.clone()),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-retry", "seat-retry").await;
    let body = json!({
        "workflow_id": "sample-main",
        "issue": issue(),
        "protocol_version": "v2",
        "client_request_id": "same-start-after-update",
    })
    .to_string();

    let request = |ua: &str| {
        authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some(ua),
            Body::from(body.clone()),
        )
    };

    let refused = h.send(request("tamma-desktop/0.1.75")).await;
    assert_protocol_update_required(&refused, "before update");
    assert!(!refused.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
    assert!(idem.is_empty());
    assert!(pools.desktop.hits_on(PATH_START).is_empty());
    assert_eq!(h.state.metrics.runs_started_total(), 0);

    let fresh = h.send(request("tamma-desktop/0.1.80")).await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", shown(&fresh.body));
    assert!(!fresh.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
    assert!(fresh.body["run_id"].is_string());
    assert!(fresh.body["run_token"].is_string());
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);
    assert_eq!(h.state.metrics.runs_started_total(), 1);

    let replay = h.send(request("tamma-desktop/0.1.80")).await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(replay.raw, fresh.raw);
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);
    assert_eq!(pools.desktop.instances_of("tenant-retry", "seat-retry"), 1);
    assert_eq!(h.state.metrics.runs_started_total(), 1);
    assert!(pools.saas.hits().is_empty());
}

#[tokio::test]
async fn version_retired_refused_start_is_fresh_after_update_and_then_replays_once() {
    use std::sync::Arc;
    use tamma_brain_core::store::InMemoryIdempotencyStore;
    use tamma_brain_protocol::{internal::PATH_START, IDEMPOTENT_REPLAY_HEADER};

    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        idempotency: Some(idem.clone()),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-retired", "seat-retired").await;
    let body = json!({
        "workflow_id": "sample-main",
        "issue": issue(),
        "protocol_version": "v2",
        "client_request_id": "same-start-after-retired",
    })
    .to_string();

    let request = |ua: &str| {
        authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some(ua),
            Body::from(body.clone()),
        )
    };

    let refused = h.send(request("tamma-desktop/0.1.68")).await;
    assert_version_retired(&refused, "before update");
    assert!(!refused.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
    assert!(idem.is_empty());
    assert!(pools.desktop.hits_on(PATH_START).is_empty());
    assert_eq!(h.state.metrics.runs_started_total(), 0);

    let fresh = h.send(request("tamma-desktop/0.1.69")).await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", shown(&fresh.body));
    assert!(!fresh.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);
    assert_eq!(h.state.metrics.runs_started_total(), 1);

    let replay = h.send(request("tamma-desktop/0.1.69")).await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(replay.raw, fresh.raw);
    assert_eq!(pools.desktop.hits_on(PATH_START).len(), 1);
    assert_eq!(
        pools.desktop.instances_of("tenant-retired", "seat-retired"),
        1
    );
}

#[tokio::test]
async fn pause_version_refuses_only_pausable_root_flows_and_replays_stored_answers() {
    use std::sync::Arc;
    use tamma_brain_core::store::InMemoryIdempotencyStore;
    use tamma_brain_protocol::{internal::PATH_NEXT_STEP, IDEMPOTENT_REPLAY_HEADER};

    let pools = cell::Pools::start();
    let idem = Arc::new(InMemoryIdempotencyStore::new(15 * 60_000));
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 85)),
        desktop_pause_version: Some(PlainVersion::new(0, 1, 80)),
        idempotency: Some(idem.clone()),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let c = h.client("tenant-pv", "seat-pv").await;
    let run_ctx = json!({
        "device_id": "dev-pv",
        "thread_id": "thr-1",
        "project_id": "proj-1",
        "origin": "chat",
    });

    // 1. Root run of each of the 3 pausable flows (`desktop-requirements`,
    //    `desktop-coding`, `desktop-debug`): refused on next-step, respond,
    //    and continue for 0.1.80 (== C) and 0.1.82 without touching the cell
    //    or storing anything; 0.1.75 (< C) passes; 0.1.85 continues at the
    //    same step; cancel succeeds on 0.1.82.
    for wf in ["desktop-requirements", "desktop-coding", "desktop-debug"] {
        let start_body = json!({
            "workflow_id": wf,
            "issue": issue(),
            "protocol_version": "v2",
            "run_context": run_ctx,
        });
        let started = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/start",
                Some("tamma-desktop/0.1.85"),
                Body::from(start_body.to_string()),
            ))
            .await;
        assert_eq!(
            started.status,
            StatusCode::OK,
            "start {wf}: {}",
            shown(&started.body)
        );
        let cur = Cursor::from_start(&started);
        let run_id = started.body["run_id"].as_str().expect("run_id").to_string();

        let hits_before = pools.desktop.hits().len();
        for ua in ["tamma-desktop/0.1.80", "tamma-desktop/0.1.82"] {
            let r_next = h
                .send(authed_req(
                    &c,
                    Method::POST,
                    "/v1/workflows/next-step",
                    Some(ua),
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
            assert_protocol_update_required(&r_next, &format!("{ua} next-step {wf}"));

            let r_resp = h
                .send(authed_req(
                    &c,
                    Method::POST,
                    "/v1/workflows/respond",
                    Some(ua),
                    Body::from(
                        json!({
                            "run_token": cur.run_token,
                            "resume_state": "suspended",
                        })
                        .to_string(),
                    ),
                ))
                .await;
            assert_protocol_update_required(&r_resp, &format!("{ua} respond {wf}"));

            let r_cont = h
                .send(authed_req(
                    &c,
                    Method::POST,
                    "/v1/workflows/continue",
                    Some(ua),
                    Body::from(json!({"run_id": run_id}).to_string()),
                ))
                .await;
            assert_protocol_update_required(&r_cont, &format!("{ua} continue {wf}"));
        }
        assert_eq!(pools.desktop.hits().len(), hits_before, "{wf} hit cell");

        // 0.1.75 (< pause 0.1.80) is NOT refused in the middle.
        let r_75 = h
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
            r_75.status,
            StatusCode::OK,
            "0.1.75 respond {wf}: {}",
            shown(&r_75.body)
        );

        // Same run continues at the exact same step with newer version 0.1.85.
        let r_85 = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/respond",
                Some("tamma-desktop/0.1.85"),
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
            r_85.status,
            StatusCode::OK,
            "0.1.85 respond {wf}: {}",
            shown(&r_85.body)
        );
        assert_eq!(r_85.body["decision"]["body"]["step_seq"], cur.step_seq);
        assert_eq!(r_85.body["decision"]["body"]["stage_id"], cur.stage);

        // Cancel stays allowed on 0.1.82.
        let r_cancel = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/cancel",
                Some("tamma-desktop/0.1.82"),
                Body::from(json!({"run_token": cur.run_token}).to_string()),
            ))
            .await;
        assert_eq!(
            r_cancel.status,
            StatusCode::OK,
            "0.1.82 cancel {wf}: {}",
            shown(&r_cancel.body)
        );
    }

    // 2. Stored-answer replay on a paused version (0.1.82): a `next-step`
    //    receipt whose answer was already stored still gets its stored replay
    //    instead of 426, and a `respond` wait answer whose answer was already
    //    stored also gets its stored replay instead of 426.
    let req_started = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "workflow_id": "desktop-requirements",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "run_context": run_ctx,
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(req_started.status, StatusCode::OK);
    let mut rcur = Cursor::from_start(&req_started);
    let mut clarify_receipt = receipt(&["plan"]);
    clarify_receipt["requirements"] = json!({"verdict": "clarify"});
    let step1_body = json!({
        "run_token": rcur.run_token,
        "step_seq": rcur.step_seq,
        "stage_id": rcur.stage,
        "receipt": clarify_receipt,
    })
    .to_string();
    let step1_hits = pools.desktop.hits_on(PATH_NEXT_STEP).len();
    let step1_ans = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.85"),
            Body::from(step1_body.clone()),
        ))
        .await;
    assert_eq!(
        step1_ans.status,
        StatusCode::OK,
        "{}",
        shown(&step1_ans.body)
    );
    assert_eq!(pools.desktop.hits_on(PATH_NEXT_STEP).len(), step1_hits + 1);

    let step1_replay = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.82"),
            Body::from(step1_body),
        ))
        .await;
    assert_eq!(step1_replay.status, StatusCode::OK);
    assert_eq!(step1_replay.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(step1_replay.raw, step1_ans.raw);
    assert_eq!(pools.desktop.hits_on(PATH_NEXT_STEP).len(), step1_hits + 1);

    assert_eq!(rcur.apply(&step1_ans), "await_human");
    let wait_id = step1_ans.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("wait_id");
    let respond_body = json!({
        "run_token": rcur.run_token,
        "wait_id": wait_id,
        "choice": "answer",
        "answer": "macOS",
        "answered_by": "user",
        "client_request_id": "wait-ans-replay-1",
    })
    .to_string();
    let wait_ans = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.85"),
            Body::from(respond_body.clone()),
        ))
        .await;
    assert_eq!(wait_ans.status, StatusCode::OK, "{}", shown(&wait_ans.body));
    let wait_replay = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.82"),
            Body::from(respond_body),
        ))
        .await;
    assert_eq!(wait_replay.status, StatusCode::OK);
    assert_eq!(wait_replay.headers[IDEMPOTENT_REPLAY_HEADER], "true");
    assert_eq!(wait_replay.raw, wait_ans.raw);

    // Authenticated open/cancel also succeeds on 0.1.82 for a pausable root flow.
    let open_cancel = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/open/cancel",
            Some("tamma-desktop/0.1.82"),
            Body::from(json!({"run_id": req_started.body["run_id"]}).to_string()),
        ))
        .await;
    assert_eq!(
        open_cancel.status,
        StatusCode::OK,
        "0.1.82 open/cancel: {}",
        shown(&open_cancel.body)
    );

    // 3. Non-pausable root flows (`desktop-issue-cycle`, `desktop-triage`, and
    //    catalog flow `single-issue-cycle`) each run to the end on 0.1.82.
    for wf in [
        "desktop-issue-cycle",
        "desktop-triage",
        "single-issue-cycle",
    ] {
        let started = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/start",
                Some("tamma-desktop/0.1.85"),
                Body::from(
                    json!({
                        "workflow_id": wf,
                        "issue": issue(),
                        "protocol_version": "v2",
                    })
                    .to_string(),
                ),
            ))
            .await;
        assert_eq!(started.status, StatusCode::OK, "start {wf}");
        let mut cur = Cursor::from_start(&started);
        let run_id = started.body["run_id"].as_str().expect("run_id").to_string();

        let cont = h
            .send(authed_req(
                &c,
                Method::POST,
                "/v1/workflows/continue",
                Some("tamma-desktop/0.1.82"),
                Body::from(json!({"run_id": run_id}).to_string()),
            ))
            .await;
        assert_eq!(
            cont.status,
            StatusCode::OK,
            "0.1.82 continue {wf}: {}",
            shown(&cont.body)
        );
        assert_eq!(cont.body["outcome"], "continued");
        cur.run_token = cont.body["next"]["run_token"].clone();

        let mut ended = false;
        for _ in 0..10 {
            let step_receipt = if wf == "desktop-triage" {
                receipt(&[])
            } else {
                receipt(&["plan", "patch", "summary"])
            };
            let r = h
                .send(authed_req(
                    &c,
                    Method::POST,
                    "/v1/workflows/next-step",
                    Some("tamma-desktop/0.1.82"),
                    Body::from(
                        json!({
                            "run_token": cur.run_token,
                            "step_seq": cur.step_seq,
                            "stage_id": cur.stage,
                            "receipt": step_receipt,
                        })
                        .to_string(),
                    ),
                ))
                .await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "0.1.82 next-step {wf}: {}",
                shown(&r.body)
            );
            let kind = cur.apply(&r);
            if kind == "complete" || kind == "halt" || kind == "escalate" {
                ended = true;
                break;
            }
        }
        assert!(ended, "{wf} did not reach its end on 0.1.82");
    }

    // 4. Child runs of `desktop-coding` (spawned by `coding-fanout`) and
    //    `desktop-debug` (sealed with parent_run_id + depth=1) run on 0.1.82.
    let parent_start = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "workflow_id": "coding-fanout",
                    "issue": issue(),
                    "protocol_version": "v2",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(parent_start.status, StatusCode::OK);
    let pcur = Cursor::from_start(&parent_start);
    let spawned = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.82"),
            Body::from(
                json!({
                    "run_token": pcur.run_token,
                    "step_seq": pcur.step_seq,
                    "stage_id": pcur.stage,
                    "receipt": receipt(&["plan"]),
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(spawned.status, StatusCode::OK, "{}", shown(&spawned.body));
    let ch = &spawned.body["decision"]["body"]["children"][0];
    let child_done = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/next-step",
            Some("tamma-desktop/0.1.82"),
            Body::from(
                json!({
                    "run_token": ch["child_run_token"],
                    "step_seq": ch["directive"]["step_seq"],
                    "stage_id": ch["directive"]["stage_id"],
                    "receipt": receipt(&["test_report"]),
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(
        child_done.status,
        StatusCode::OK,
        "0.1.82 desktop-coding child: {}",
        shown(&child_done.body)
    );
    assert_eq!(child_done.body["decision"]["kind"], "complete");

    let debug_start = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.85"),
            Body::from(
                json!({
                    "workflow_id": "desktop-debug",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "run_context": run_ctx,
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(debug_start.status, StatusCode::OK);
    let mut debug_claims = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(debug_start.body["run_token"].as_str().expect("token"))
        .expect("open");
    debug_claims.parent_run_id = Some(uuid::Uuid::new_v4());
    debug_claims.depth = 1;
    let debug_child_token = h
        .state
        .engine
        .tokens()
        .seal(&debug_claims)
        .expect("seal child");
    let debug_child_resp = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.82"),
            Body::from(
                json!({
                    "run_token": debug_child_token,
                    "resume_state": "suspended",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(
        debug_child_resp.status,
        StatusCode::OK,
        "0.1.82 desktop-debug child: {}",
        shown(&debug_child_resp.body)
    );

    // 5. A run whose kind/flow cannot be told (`continue` with an unknown run_id
    //    that has no head record) is let through (404 unknown_instance, not 426).
    let unknown_cont = h
        .send(authed_req(
            &c,
            Method::POST,
            "/v1/workflows/continue",
            Some("tamma-desktop/0.1.82"),
            Body::from(json!({"run_id": uuid::Uuid::new_v4().to_string()}).to_string()),
        ))
        .await;
    assert_eq!(
        unknown_cont.status,
        StatusCode::NOT_FOUND,
        "unknown continue must pass through: {}",
        shown(&unknown_cont.body)
    );
    assert_eq!(unknown_cont.body["code"], "unknown_instance");
}

#[tokio::test]
async fn version_gate_borders_and_b_only_metrics() {
    // 1. C without B: no pause refusal even for a pausable root flow.
    let h_c_only = Harness::with(Options {
        desktop_pause_version: Some(PlainVersion::new(0, 1, 80)),
        ..Options::default()
    });
    let c_only = h_c_only.client("tenant-co", "seat-co").await;
    let border_ctx = json!({
        "device_id": "dev-border",
        "thread_id": "thr-border",
        "project_id": "proj-border",
        "origin": "chat",
    });
    let s = h_c_only
        .send(authed_req(
            &c_only,
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.80"),
            Body::from(
                json!({
                    "workflow_id": "desktop-coding",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "run_context": border_ctx,
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(s.status, StatusCode::OK);
    let r = h_c_only
        .send(authed_req(
            &c_only,
            Method::POST,
            "/v1/workflows/respond",
            Some("tamma-desktop/0.1.80"),
            Body::from(
                json!({
                    "run_token": s.body["run_token"],
                    "resume_state": "suspended",
                })
                .to_string(),
            ),
        ))
        .await;
    assert_eq!(r.status, StatusCode::OK, "C without B must pass");

    // 2. C == B and C > B: empty pause interval, no pause refusal, and no
    //    spurious no_version / unreadable counter increments on pause routes.
    for (pause, start) in [
        (PlainVersion::new(0, 1, 80), PlainVersion::new(0, 1, 80)),
        (PlainVersion::new(0, 1, 85), PlainVersion::new(0, 1, 80)),
    ] {
        let h_empty = Harness::with(Options {
            min_desktop_version_start: Some(start),
            desktop_pause_version: Some(pause),
            ..Options::default()
        });
        let ce = h_empty.client("tenant-emp", "seat-emp").await;
        let se = h_empty
            .send(authed_req(
                &ce,
                Method::POST,
                "/v1/workflows/start",
                Some("tamma-desktop/0.1.85"),
                Body::from(
                    json!({
                        "workflow_id": "desktop-coding",
                        "issue": issue(),
                        "protocol_version": "v2",
                        "run_context": border_ctx,
                    })
                    .to_string(),
                ),
            ))
            .await;
        assert_eq!(se.status, StatusCode::OK);
        for ua in [None, Some("garbage"), Some("tamma-desktop/0.1.80")] {
            let r = h_empty
                .send(authed_req(
                    &ce,
                    Method::POST,
                    "/v1/workflows/respond",
                    ua,
                    Body::from(
                        json!({
                            "run_token": se.body["run_token"],
                            "resume_state": "suspended",
                        })
                        .to_string(),
                    ),
                ))
                .await;
            assert_eq!(r.status, StatusCode::OK, "empty pause interval");
        }
        assert_eq!(
            metric_value(
                &h_empty,
                "tamma_brain_client_version_total{outcome=\"refused\"}"
            )
            .await,
            0
        );
        assert_eq!(
            metric_value(
                &h_empty,
                "tamma_brain_client_version_total{outcome=\"no_version\"}"
            )
            .await,
            0
        );
        assert_eq!(
            metric_value(
                &h_empty,
                "tamma_brain_client_version_total{outcome=\"unreadable\"}"
            )
            .await,
            0
        );
    }

    // 3. B below A: A takes precedence (0.1.68 -> legacy 426 WORKFLOW.VERSION_RETIRED,
    //    0.1.75 -> 426 PROTOCOL.UPDATE_REQUIRED).
    let h_b_below_a = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 80)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 75)),
        ..Options::default()
    });
    let r68 = h_b_below_a
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.68"),
            Body::empty(),
        ))
        .await;
    assert_version_retired(&r68, "B < A, 0.1.68");
    let r75 = h_b_below_a
        .send(plain_req(
            Method::POST,
            "/v1/workflows/start",
            Some("tamma-desktop/0.1.75"),
            Body::empty(),
        ))
        .await;
    assert_protocol_update_required(&r75, "B < A, 0.1.75");

    // 4. B-only missing/unreadable User-Agent metrics on POST /v1/workflows/start.
    let h_b_only = Harness::with(Options {
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 80)),
        ..Options::default()
    });
    let c = h_b_only.client("tenant-bo", "seat-bo").await;
    let mk_start = |ua: Option<&str>| {
        authed_req(
            &c,
            Method::POST,
            "/v1/workflows/start",
            ua,
            Body::from(
                json!({
                    "workflow_id": "sample-main",
                    "issue": issue(),
                    "protocol_version": "v2",
                })
                .to_string(),
            ),
        )
    };
    assert_eq!(h_b_only.send(mk_start(None)).await.status, StatusCode::OK);
    assert_eq!(
        h_b_only.send(mk_start(Some("garbage"))).await.status,
        StatusCode::OK
    );
    assert_eq!(
        metric_value(
            &h_b_only,
            "tamma_brain_client_version_total{outcome=\"no_version\"}"
        )
        .await,
        1
    );
    assert_eq!(
        metric_value(
            &h_b_only,
            "tamma_brain_client_version_total{outcome=\"unreadable\"}"
        )
        .await,
        1
    );
}

/// A call refused for an update changes nothing: the same `continue` and
/// `next-step`, sent again by the updated client, go through. Once the run has
/// ended, a client in the pause range that lost the ending still gets it, also
/// past the replay window, instead of being told to update.
#[tokio::test]
async fn paused_calls_go_through_after_the_update_and_an_ended_run_gives_its_ending() {
    let pools = cell::Pools::start();
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 69)),
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 85)),
        desktop_pause_version: Some(PlainVersion::new(0, 1, 80)),
        pools: Some(pools.clone()),
        ..Options::default()
    });
    let mut c = h.client("tenant-pe", "seat-pe").await;
    const REFUSED_METRIC: &str = "tamma_brain_client_version_total{outcome=\"refused\"}";
    const PAUSED: &str = "tamma-desktop/0.1.82";
    const UPDATED: &str = "tamma-desktop/0.1.85";
    macro_rules! post {
        ($path:literal, $ua:expr, $body:expr) => {
            h.send(authed_req(
                &c,
                Method::POST,
                concat!("/v1/workflows/", $path),
                Some($ua),
                Body::from($body.to_string()),
            ))
            .await
        };
    }

    let started = post!(
        "start",
        UPDATED,
        json!({
            "workflow_id": "desktop-coding",
            "issue": issue(),
            "protocol_version": "v2",
            "run_context": {
                "device_id": "dev-pe",
                "thread_id": "thr-1",
                "project_id": "proj-1",
                "origin": "chat",
            },
        })
    );
    assert_eq!(started.status, StatusCode::OK, "{}", shown(&started.body));
    let mut cur = Cursor::from_start(&started);
    let run = json!({"run_id": started.body["run_id"]});

    let refused = post!("continue", PAUSED, run);
    assert_protocol_update_required(&refused, "continue before the update");
    let cont = post!("continue", UPDATED, run);
    assert_eq!(cont.status, StatusCode::OK, "{}", shown(&cont.body));
    assert_eq!(cont.body["outcome"], "continued");
    cur.run_token = cont.body["next"]["run_token"].clone();

    // Every step: refused in the pause range, then the same body goes through.
    let mut last = None;
    for _ in 0..10 {
        let step = json!({
            "run_token": cur.run_token,
            "step_seq": cur.step_seq,
            "stage_id": cur.stage,
            "receipt": receipt(&["plan", "patch", "summary"]),
        });
        let resume = json!({"run_token": cur.run_token, "resume_state": "suspended"});
        let hits = pools.desktop.hits().len();
        let refused = post!("next-step", PAUSED, step);
        assert_protocol_update_required(&refused, "next-step before the update");
        assert_eq!(pools.desktop.hits().len(), hits);
        let r = post!("next-step", UPDATED, step);
        assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
        if cur.apply(&r) == "complete" {
            last = Some((step, resume, r));
            break;
        }
    }
    let (step, resume, ending) = last.expect("desktop-coding reached its end");

    h.advance(16 * 60_000);
    c = c.refreshed();
    let hits = pools.desktop.hits().len();
    let refusals = metric_value(&h, REFUSED_METRIC).await;
    let late = post!("next-step", PAUSED, step);
    assert_eq!(late.status, StatusCode::OK, "{}", shown(&late.body));
    assert!(late.raw == ending.raw, "{}", shown(&late.body));
    let resumed = post!("respond", PAUSED, resume);
    assert_eq!(resumed.status, StatusCode::OK, "{}", shown(&resumed.body));
    assert!(resumed.raw == ending.raw, "{}", shown(&resumed.body));
    let cont = post!("continue", PAUSED, run);
    assert_eq!(cont.status, StatusCode::OK, "{}", shown(&cont.body));
    assert_eq!(cont.body["outcome"], "already_ended");
    assert_eq!(
        pools.desktop.hits().len(),
        hits,
        "an ended run hit the cell"
    );
    assert_eq!(metric_value(&h, REFUSED_METRIC).await, refusals);
}
