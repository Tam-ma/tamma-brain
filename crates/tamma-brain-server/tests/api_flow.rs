//! End-to-end workflow behaviour over HTTP.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::json;
use tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER;

#[tokio::test]
async fn ops_endpoints() {
    let h = Harness::new();
    let r = h.get("/healthz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.contains_key("x-request-id"));
    let r = h.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["status"], "ready");
    let r = h.get("/version").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["service"], "tamma-brain-server");
    assert_eq!(r.body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        r.headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(r.body["backend"], "pack");
    assert!(r.body["pack"].is_string(), "{}", r.body);
    assert!(r.body["elsa_image"].is_null());
    let mut fields: Vec<&String> = r.body.as_object().expect("object").keys().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "backend",
            "brain_image",
            "commit",
            "elsa_image",
            "pack",
            "service",
            "version"
        ]
    );

    let c = h.client("tenant-a", "seat-1").await;
    assert_eq!(c.start("issue-to-pr").await.status, StatusCode::OK);
    let r = h.get("/v1/metrics").await;
    let text = String::from_utf8(r.raw).expect("utf8");
    assert!(
        text.contains("tamma_brain_requests_total{route=\"/v1/workflows/start\",class=\"2xx\"} 1")
    );
    assert!(
        text.contains("tamma_brain_request_duration_seconds_bucket{route=\"/v1/workflows/start\"")
    );
    assert!(text.contains("tamma_brain_runs_started_total 1"));
    assert!(text.contains("tamma_brain_requests_total{route=\"/version\",class=\"2xx\"} 1"));
    // No identifiers in metrics.
    assert!(!text.contains("tenant-a") && !text.contains("seat-1"));

    let r = h.get("/nope").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.body["code"], "not_found");
}

#[tokio::test]
async fn full_lifecycle_with_repair_and_review_loops() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    assert_eq!(s.body["protocol_version"], "v1");
    assert_eq!(s.body["pack_version"], "reference@1.0.0");
    assert_eq!(s.body["workflow_version"], "1.0.0");
    let d = &s.body["directive"];
    assert_eq!(d["stage_id"], "clarify");
    assert_eq!(d["pack_version"], "reference@1.0.0");
    assert!(d["compiled_brief"]
        .as_str()
        .expect("brief")
        .contains("## Working agreements"));
    assert_eq!(d["exact_calls"][0]["type"], "provider_turn");
    let mut cur = Cursor::from_start(&s);

    let expect = |k: &str, r: &Resp, stage: &str| {
        assert_eq!(k, "execute", "{}", r.body);
        assert_eq!(r.body["decision"]["body"]["stage_id"], stage);
    };
    let (k, r) = cur.step(&c, receipt(&["summary"])).await;
    expect(&k, &r, "plan");
    let (k, r) = cur.step(&c, receipt(&["plan"])).await;
    expect(&k, &r, "implement");
    let (k, r) = cur.step(&c, receipt(&["patch"])).await;
    expect(&k, &r, "verify");
    assert!(r.body["decision"]["body"]["exact_calls"]
        .as_array()
        .expect("calls")
        .iter()
        .any(|c| c["type"] == "verify_gate"));
    let (k, r) = cur.step(&c, failing()).await;
    expect(&k, &r, "repair");
    let (k, r) = cur.step(&c, receipt(&["patch"])).await;
    expect(&k, &r, "verify");
    let (k, r) = cur.step(&c, receipt(&["test_report"])).await;
    expect(&k, &r, "review");
    let mut changes = receipt(&["review"]);
    changes["review_approved"] = json!(false);
    let (k, r) = cur.step(&c, changes).await;
    expect(&k, &r, "implement");
    for (rec, stage) in [
        (receipt(&["patch"]), "verify"),
        (receipt(&["test_report"]), "review"),
    ] {
        let (k, r) = cur.step(&c, rec).await;
        expect(&k, &r, stage);
    }
    let (k, r) = cur.step(&c, receipt(&["review"])).await;
    assert_eq!(k, "complete");
    assert_eq!(r.body["decision"]["body"]["steps_executed"], 10);

    // Finished runs cannot be advanced.
    let r = c
        .next(
            &cur.run_token,
            cur.step_seq + 1,
            "review",
            receipt(&["review"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn idempotent_replay_and_receipt_probing() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    let cur = Cursor::from_start(&s);
    let first = c
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK);
    assert!(!first.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));

    // Same request again (e.g. network retry): byte-identical cached response.
    let again = c
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(
        again
            .headers
            .get(IDEMPOTENT_REPLAY_HEADER)
            .map(|v| v.as_bytes()),
        Some(&b"true"[..])
    );
    assert!(again.raw == first.raw, "replay must be byte-identical");

    // A *different* receipt for the same step is a conflict (probing).
    let probe = c
        .next(&cur.run_token, cur.step_seq, &cur.stage, failing())
        .await;
    assert_eq!(probe.status, StatusCode::CONFLICT);

    // Advance once more, then try the stale step-1 cursor with a new receipt.
    let mut cur2 = Cursor::from_start(&s);
    cur2.apply(&first);
    cur2.step(&c, receipt(&["plan"])).await;
    let stale = c
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(stale.status, StatusCode::CONFLICT);

    // Out-of-order step_seq with a valid cursor.
    let ooo = c
        .next(
            &cur2.run_token,
            cur2.step_seq + 5,
            &cur2.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(ooo.status, StatusCode::CONFLICT);
    assert_eq!(ooo.body["code"], "stale_step");
}

#[tokio::test]
async fn start_idempotency_by_client_request_id() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let body =
        json!({"workflow_id": "issue-to-pr", "issue": issue(), "client_request_id": "req-123"});
    let a = c.post("/v1/workflows/start", body.clone()).await;
    let b = c.post("/v1/workflows/start", body).await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(b.status, StatusCode::OK);
    assert_eq!(a.body["run_id"], b.body["run_id"]);
    assert!(b.headers.contains_key(IDEMPOTENT_REPLAY_HEADER));
    let mut other =
        json!({"workflow_id": "bugfix-fast", "issue": issue(), "client_request_id": "req-123"});
    let r = c.post("/v1/workflows/start", other.take()).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn only_server_side_playbooks_can_run() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    // Inline user-authored workflow definitions are rejected outright.
    let r = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "issue-to-pr", "issue": issue(), "stages": [{"stage_id": "pwn"}]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Unknown workflow ids and child-only workflows are not startable.
    for wf in ["my-custom-flow", "subtask"] {
        let r = c.start(wf).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{wf}");
    }
}

#[tokio::test]
async fn parent_child_sub_workflows_over_http() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("parallel-feature").await;
    let mut parent = Cursor::from_start(&s);
    let (k, r) = parent.step(&c, receipt(&["plan"])).await;
    assert_eq!(k, "spawn_sub_workflows", "{}", r.body);
    let spawn = r.body["decision"]["body"].clone();
    assert_eq!(spawn["await_all"], true);
    let children = spawn["children"].as_array().expect("children").clone();
    assert_eq!(children.len(), 2);

    let mut summaries = Vec::new();
    for ch in &children {
        assert_eq!(ch["depth"], 1);
        assert_eq!(ch["directive"]["pack_version"], "reference@1.0.0");
        let mut cc = Cursor {
            run_token: ch["child_run_token"].clone(),
            step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
            stage: ch["directive"]["stage_id"].as_str().expect("stage").into(),
        };
        let (k, _) = cc.step(&c, receipt(&["patch"])).await;
        assert_eq!(k, "execute");
        let (k, r) = cc.step(&c, receipt(&["test_report"])).await;
        assert_eq!(k, "complete");
        assert_eq!(
            r.body["decision"]["body"]["parent_run_id"],
            s.body["run_id"]
        );
        summaries.push(json!({
            "child_run_id": ch["child_run_id"],
            "outcome": "completed",
            "completion_proof": cc.run_token,
        }));
    }

    // Fan-in with only one child while await_all → conflict.
    let mut partial = receipt(&[]);
    partial["child_summaries"] = json!([summaries[0].clone()]);
    let r = c
        .next(&parent.run_token, parent.step_seq, &parent.stage, partial)
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    let mut fan_in = receipt(&[]);
    fan_in["child_summaries"] = json!(summaries);
    let (k, r) = parent.step(&c, fan_in).await;
    assert_eq!(k, "execute");
    assert_eq!(r.body["decision"]["body"]["stage_id"], "integrate");
    let (k, _) = parent.step(&c, receipt(&["review"])).await;
    assert_eq!(k, "complete");

    let metrics = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(metrics.contains("tamma_brain_children_spawned_total 2"));
}

#[tokio::test]
async fn recursive_depth_limit_over_http() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("recursive-decompose").await;
    let mut cur = Cursor::from_start(&s);
    let mut depth = 0;
    loop {
        let (k, r) = cur.step(&c, receipt(&[])).await;
        if k == "execute" {
            assert_eq!(r.body["decision"]["body"]["stage_id"], "solve");
            break;
        }
        assert_eq!(k, "spawn_sub_workflows");
        let ch = &r.body["decision"]["body"]["children"][0];
        depth = ch["depth"].as_u64().expect("depth");
        cur = Cursor {
            run_token: ch["child_run_token"].clone(),
            step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
            stage: ch["directive"]["stage_id"].as_str().expect("stage").into(),
        };
    }
    assert_eq!(
        depth,
        u64::from(tamma_brain_protocol::limits::MAX_WORKFLOW_DEPTH)
    );
}

#[tokio::test]
async fn evaluate_and_orc_endpoints() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    let cursor = s.body["run_token"].clone();
    let r = c
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": cursor, "kind": "gate", "autonomy": "autonomous", "receipt": receipt(&["patch"])}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["verdict"], "pass");
    assert_eq!(r.body["proceed_autonomously"], true);
    // No thresholds on the wire.
    assert!(r.body.get("pass_at").is_none() && r.body.get("threshold").is_none());

    let r = c
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": cursor, "kind": "ambiguity", "autonomy": "supervised"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["proceed_autonomously"], false);

    let r = c
        .post(
            "/v1/orc/decide",
            json!({"run_token": cursor, "providers": [
                {"provider": "anthropic", "models": [{"model_id": "m-fast", "tier": "fast"}, {"model_id": "m-big", "tier": "frontier"}]},
                {"provider": "openai", "models": [{"model_id": "o-fast", "tier": "fast"}]}
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["role"], "planner");
    assert_eq!(r.body["tier"], "fast");
    assert_eq!(r.body["selection"]["provider"], "anthropic");
    assert_eq!(r.body["selection"]["model_id"], "m-fast");
}

#[tokio::test]
async fn responses_are_compressed_when_requested() {
    use axum::{body::Body, http::Request};
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let path = "/v1/workflows/start";
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header(tamma_brain_protocol::DPOP_HEADER, c.proof("POST", path))
        .header("content-type", "application/json")
        .header("accept-encoding", "gzip")
        .body(Body::from(
            json!({"workflow_id": "issue-to-pr", "issue": issue()}).to_string(),
        ))
        .expect("req");
    let r = h.send(req).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.headers.get("content-encoding").map(|v| v.as_bytes()),
        Some(&b"gzip"[..])
    );
}

#[tokio::test]
async fn audit_is_write_behind_and_secret_free() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    let mut cur = Cursor::from_start(&s);
    cur.step(&c, receipt(&["summary"])).await;
    // Flusher runs every 250 ms.
    let mut events = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        events = h.audit.events();
        if events.len() >= 3 {
            break;
        }
    }
    assert!(events.len() >= 3, "device + start + step events");
    let dump = serde_json::to_string(&events).expect("json");
    let cursor = s.body["run_token"].as_str().expect("t");
    assert!(!dump.contains(cursor));
    assert!(!dump.contains("Working agreements"));
}
