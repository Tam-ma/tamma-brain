//! `x-tamma-gateway-capabilities`: what the gateway answering now takes from
//! a client beyond the protocol's versions, on every answer under
//! `/v1/workflows/`. The names are contract with Tamma Desktop: it sends a
//! field only while the last answer listed it (docs/DESKTOP-CLIENT.md).
//!
//! `Harness::send` checks the header on every answer of every test, real
//! cells included; the tests here cover the list, each route, and the
//! answers made outside the handlers.

mod common;

use std::{collections::BTreeSet, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{Method, Request, StatusCode},
};
use common::*;
use futures_util::stream;
use serde_json::json;
use tamma_brain_core::limits::RateConfig;
use tamma_brain_protocol::{
    github as gh, limits::MAX_BODY_BYTES, DPOP_HEADER, GATEWAY_CAPABILITIES,
    GATEWAY_CAPABILITIES_HEADER, IDEMPOTENT_REPLAY_HEADER, WORKFLOW_CATALOG_PATH,
};

/// The header of `r`: there once, with exactly the agreed list.
fn listed(r: &Resp, what: &str) {
    let all: Vec<_> = r
        .headers
        .get_all(GATEWAY_CAPABILITIES_HEADER)
        .iter()
        .collect();
    assert_eq!(
        all,
        ["refusal_tool_hash,requirements_settled_by,open_runs,step_waits_for_person,continue_run,approval_changes"],
        "{what}: {}",
        r.status
    );
}

#[test]
fn the_name_and_the_entries_are_contract() {
    assert_eq!(GATEWAY_CAPABILITIES_HEADER, "x-tamma-gateway-capabilities");
    assert!(GATEWAY_CAPABILITIES.contains(&"refusal_tool_hash"));
    assert!(GATEWAY_CAPABILITIES.contains(&"requirements_settled_by"));
    assert!(GATEWAY_CAPABILITIES.contains(&"open_runs"));
    // The rules every later entry keeps too.
    let mut seen = BTreeSet::new();
    for entry in GATEWAY_CAPABILITIES {
        assert!(!entry.is_empty());
        assert!(
            entry
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{entry}"
        );
        assert!(seen.insert(entry), "{entry} twice");
    }
    assert!(GATEWAY_CAPABILITIES.len() <= 32);
    assert!(GATEWAY_CAPABILITIES.join(",").len() <= 1024);
}

/// The routes under `/v1/workflows/`, from the router's own source: a new
/// one is checked without being added here.
fn workflow_routes() -> Vec<(Method, String)> {
    let source = include_str!("../src/routes.rs");
    let mut routes = Vec::new();
    for call in source.split(".route(").skip(1) {
        let (path, rest) = call.split_once(',').expect("a path and a handler");
        let path = match path.trim() {
            "WORKFLOW_CATALOG_PATH" => WORKFLOW_CATALOG_PATH.to_string(),
            // The GitHub routes, by name; none may be under this path.
            "gh::PATH_WEBHOOK" => gh::PATH_WEBHOOK.to_string(),
            "gh::PATH_INSTALL" => gh::PATH_INSTALL.to_string(),
            "gh::PATH_CALLBACK" => gh::PATH_CALLBACK.to_string(),
            "gh::PATH_INSTALLATIONS" => gh::PATH_INSTALLATIONS.to_string(),
            "gh::PATH_BINDINGS" => gh::PATH_BINDINGS.to_string(),
            "gh::PATH_EVENTS" => gh::PATH_EVENTS.to_string(),
            p => p
                .strip_prefix('"')
                .and_then(|p| p.strip_suffix('"'))
                .unwrap_or_else(|| panic!("a route this test cannot read: {p}"))
                .to_string(),
        };
        if path.starts_with("/v1/workflows/") {
            let method = match rest.trim_start() {
                h if h.starts_with("post(") => Method::POST,
                h if h.starts_with("get(") => Method::GET,
                h => panic!("{path}: a handler this test cannot read: {h:.20}"),
            };
            routes.push((method, path));
        }
    }
    routes
}

fn request(method: Method, path: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body)
        .expect("request")
}

/// Every route: refused by the auth layer (`401`), by the router (`405`),
/// and by its handler or the parser.
#[tokio::test]
async fn every_workflow_route_has_it() {
    let h = Harness::new();
    let c = h.client("tenant-gc", "seat-gc").await;
    let routes = workflow_routes();
    let paths: Vec<&str> = routes.iter().map(|(_, p)| p.as_str()).collect();
    for known in [
        "start",
        "catalog",
        "next-step",
        "respond",
        "events",
        "evaluate",
        "active",
        "cancel",
        "open",
        "open/cancel",
    ] {
        let path = format!("/v1/workflows/{known}");
        assert!(paths.contains(&path.as_str()), "{path} not in {paths:?}");
    }
    for (method, path) in &routes {
        let r = h.send(request(method.clone(), path, Body::empty())).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
        listed(&r, path);
        let r = h.send(request(Method::DELETE, path, Body::empty())).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        listed(&r, path);
        if method == Method::POST {
            for body in ["{", r#"{"made_up": 1}"#] {
                let r = c.post_text(path, body).await;
                assert!(r.status.is_client_error(), "{path}: {}", r.status);
                listed(&r, path);
            }
        }
    }
}

/// Success, an error and a replay, for each call of a run; and the stored
/// answer is the same bytes, with the header added when it is answered.
#[tokio::test]
async fn success_error_and_replay_have_it() {
    let h = Harness::new();
    let c = h.client("tenant-gc", "seat-run").await;
    let start = json!({"workflow_id": "sample-main", "issue": issue(),
                       "protocol_version": "v2", "client_request_id": "gc-start"});
    let first = c.post("/v1/workflows/start", start.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", shown(&first.body));
    let cur = Cursor::from_start(&first);
    let next = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                      "stage_id": cur.stage, "receipt": receipt(&["plan"])});
    let resume = json!({"run_token": cur.run_token, "resume_state": "interrupted"});
    let resumed = c.post("/v1/workflows/respond", resume).await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", shown(&resumed.body));
    listed(&resumed, "a resume");
    let active = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", shown(&active.body));
    listed(&active, "active");
    let stepped = c.post("/v1/workflows/next-step", next.clone()).await;
    assert_eq!(stepped.status, StatusCode::OK, "{}", shown(&stepped.body));
    for (path, body, original) in [
        ("/v1/workflows/start", start, &first),
        ("/v1/workflows/next-step", next, &stepped),
    ] {
        listed(original, path);
        let again = c.post(path, body).await;
        assert!(again.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
        listed(&again, path);
        assert!(again.raw == original.raw, "{path}: another answer");
        // Never part of an answer's body, which is what is stored.
        let text = String::from_utf8_lossy(&again.raw);
        assert!(!text.contains("refusal_tool_hash"), "{path}");
    }
    let token = json!({"run_token": stepped.body["run_token"]});
    let ended = c.post("/v1/workflows/cancel", token.clone()).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", shown(&ended.body));
    listed(&ended, "a cancel");
    let again = c.post("/v1/workflows/cancel", token).await;
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    listed(&again, "the cancel again");
    for path in ["next-step", "respond", "cancel", "events"] {
        let path = format!("/v1/workflows/{path}");
        let r = c.post(&path, json!({"run_token": "not-a-token"})).await;
        assert!(r.status.is_client_error(), "{path}: {}", r.status);
        listed(&r, &path);
    }
}

/// The answers of the layers around the handlers: no route, a body over the
/// limit, the rate limit and the timeout.
#[tokio::test]
async fn the_layers_answers_have_it() {
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 3,
            per_second: 0.000_1,
        },
        ..Options::default()
    });
    let c = h.client("tenant-gc", "seat-layers").await;
    let r = h.get("/v1/workflows/made-up").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    listed(&r, "no such route");
    let big = " ".repeat(MAX_BODY_BYTES + 1);
    let r = c.post_text("/v1/workflows/next-step", &big).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    listed(&r, "too large");

    // A body that never comes.
    let path = "/v1/workflows/next-step";
    let never = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header("content-type", "application/json")
        .header(DPOP_HEADER, c.proof("POST", path))
        .body(never)
        .expect("request");
    tokio::time::pause();
    let r = tokio::time::timeout(Duration::from_secs(60), h.send(req))
        .await
        .expect("the gateway's own timeout");
    tokio::time::resume();
    assert_eq!(r.status, StatusCode::REQUEST_TIMEOUT);
    listed(&r, "timed out");

    let r = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    listed(&r, "rate limited");
}

/// Only under that path: Lite answers no other path either, and a client
/// reads it nowhere else.
#[tokio::test]
async fn no_other_path_has_it() {
    let h = Harness::new();
    let c = h.client("tenant-gc", "seat-other").await;
    let mut answers = Vec::new();
    for path in [
        "/healthz",
        "/version",
        "/v1/metrics",
        "/v1/workflows",
        "/nope",
    ] {
        answers.push((path, h.get(path).await));
    }
    answers.push(("register", c.register().await));
    answers.push(("decide", c.post("/v1/orc/decide", json!({})).await));
    for (path, r) in answers {
        assert!(
            !r.headers.contains_key(GATEWAY_CAPABILITIES_HEADER),
            "{path}"
        );
    }
}
