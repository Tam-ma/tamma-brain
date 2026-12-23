//! Why a cell's answer was a `CELL.UPSTREAM_ERROR` (502) reaches the
//! gateway's log: the cell, the endpoint, the HTTP status, the body size and,
//! for a body that did not decode, the decode error kind and where it failed.
//! Never a byte of the body. Its own test binary: it installs a global trace
//! subscriber.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::{PATH_ACTIVE, PATH_START},
    CellPool,
};

/// In the body as a value and as a key: neither may reach a log.
const CANARY: &str = "Canary-Cell-Body-5e1d";
/// A plain lowercase key, as a field name is, but one the cell made up: a
/// key of a dynamic map (a child's `inputs`) never reaches the log.
const KEY_CANARY: &str = "private_customer_id_5e1d";
/// A `flow_unavailable` reason the gateway does not know: logged as `other`.
const REASON_CANARY: &str = "reason_canary_7f3a";

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Sink {
    fn lines(&self) -> Vec<Value> {
        let raw = self.0.lock().expect("lock").clone();
        String::from_utf8(raw)
            .expect("utf8 log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json log line"))
            .collect()
    }
}

fn find<'a>(lines: &'a [Value], message: &str) -> &'a Value {
    lines
        .iter()
        .find(|l| l["fields"]["message"] == message)
        .unwrap_or_else(|| panic!("no '{message}' line in {lines:#?}"))
}

#[test]
fn an_upstream_error_logs_its_status_size_and_decode_path_but_no_body() {
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("only test in this binary");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let contract = rt.block_on(async {
        let h = Harness::new();
        let cell = &h.pools.as_ref().expect("stand-in cells").desktop;
        let c = h
            .client_on("tenant-logs", "seat-1", CellPool::Desktop)
            .await;

        // A 200 whose body is not the contract: a decision of no known kind,
        // with the canary as the kind and as a key.
        let body = json!({"decision": {"kind": CANARY, "body": {CANARY: CANARY}}});
        let size = serde_json::to_vec(&body).expect("body").len();
        cell.fail_next_with_body(200, body);
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
        assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR");

        // A dynamic map (a child's `inputs`) with a value that does not decode.
        // Serde buffers a struct variant's body, so the path stops at
        // `decision`; wherever it is tracked, a map key is `{key}` (unit tests
        // of decode_path), and the key itself never reaches the log.
        let body = json!({"decision": {"kind": "spawn_sub_workflows", "body": {
            "stage_id": "implement",
            "children": [{"inputs": {KEY_CANARY: 42}}],
        }}});
        cell.fail_next_with_body(200, body);
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);

        // A status the gateway does not map.
        cell.fail_next_with(500);
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);

        // A start refused for a reason the gateway does not know, and for one
        // it maps.
        cell.fail_next_with_body(
            503,
            json!({"error": "flow_unavailable", "reason": REASON_CANARY}),
        );
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
        cell.fail_next_with_body(
            503,
            json!({"error": "flow_unavailable", "reason": "not_in_store"}),
        );
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);

        // An active list with one run of a decision kind the gateway does
        // not know, the canary as its kind, a key and a value: that run
        // alone is dropped.
        let run = |id: &str| {
            json!({
                "run_id": id, "elsa_instance_id": "inst-1", "workflow_id": "desktop-coding",
                "workflow_version": "2.3.0", "stage_id": "red", "stage_label": "Red",
                "waiting_for": "step", "bookmark_token": "bm",
                "started_at_ms": 1, "updated_at_ms": 1,
            })
        };
        let bad_id = uuid::Uuid::new_v4().to_string();
        let mut bad = run(&bad_id);
        bad["waiting_for"] = json!("human");
        bad["stage_label"] = json!(CANARY);
        bad["decision"] = json!({"kind": CANARY, "body": {CANARY: CANARY}});
        let good = run(&uuid::Uuid::new_v4().to_string());
        cell.fail_next_with_body(200, json!({"runs": [bad, good]}));
        let r = c.post("/v1/workflows/active", json!({})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body["runs"].as_array().map(Vec::len),
            Some(1),
            "{}",
            r.body
        );

        // A run past the bounds (a `waiting_for` the gateway does not know,
        // the canary in its label) is dropped, counted and logged too.
        let trigger_id = uuid::Uuid::new_v4().to_string();
        let mut trigger = run(&trigger_id);
        trigger["waiting_for"] = json!("trigger");
        trigger["stage_label"] = json!(CANARY);
        cell.fail_next_with_body(200, json!({"runs": [trigger]}));
        let r = c.post("/v1/workflows/active", json!({})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["runs"], json!([]), "{}", r.body);

        // A faulty cell's many bad entries: a few lines, then one summary.
        let flood: Vec<Value> = (0..10)
            .map(|_| {
                let mut b = run(&uuid::Uuid::new_v4().to_string());
                b["waiting_for"] = json!("trigger");
                b
            })
            .collect();
        cell.fail_next_with_body(200, json!({"runs": flood}));
        let r = c.post("/v1/workflows/active", json!({})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let m = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
        assert!(
            m.lines()
                .any(|l| l == "tamma_brain_active_runs_dropped_total 12"),
            "{m}"
        );
        (size, bad_id, trigger_id)
    });
    let (contract, bad_id, trigger_id) = contract;

    let lines = sink.lines();
    let raw = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf8");
    assert!(!raw.contains(CANARY), "a body byte reached the log: {raw}");
    assert!(
        !raw.contains(REASON_CANARY),
        "a cell's reason reached the log: {raw}"
    );
    let unknown = &find(&lines, "elsa cell unavailable")["fields"];
    assert_eq!(unknown["reason"], "other", "{unknown}");
    assert_eq!(unknown["status"], 503, "{unknown}");
    let mapped = &find(&lines, "elsa cell has no version of the flow")["fields"];
    assert_eq!(mapped["reason"], "not_in_store", "{mapped}");
    assert_eq!(mapped["endpoint"], PATH_START, "{mapped}");
    assert!(
        !raw.contains(KEY_CANARY),
        "a dynamic map key reached the log: {raw}"
    );
    let in_map = lines
        .iter()
        .filter(|l| l["fields"]["message"] == "elsa cell response did not decode")
        .map(|l| &l["fields"]["decode_path"])
        .collect::<Vec<_>>();
    assert_eq!(
        in_map,
        [&json!("decision.kind"), &json!("decision")],
        "{in_map:?}"
    );

    let decode = &find(&lines, "elsa cell response did not decode")["fields"];
    assert_eq!(decode["cell_id"], "stand-in-desktop", "{decode}");
    assert_eq!(decode["endpoint"], PATH_START, "{decode}");
    assert_eq!(decode["status"], 200, "{decode}");
    assert_eq!(decode["body_bytes"], contract as u64, "{decode}");
    assert_eq!(decode["decode_kind"], "data", "{decode}");
    assert_eq!(decode["decode_path"], "decision.kind", "{decode}");

    let dropped = &find(&lines, "elsa cell active run dropped")["fields"];
    assert_eq!(dropped["cell_id"], "stand-in-desktop", "{dropped}");
    assert_eq!(dropped["endpoint"], PATH_ACTIVE, "{dropped}");
    assert_eq!(dropped["entry"], "run", "{dropped}");
    assert_eq!(dropped["reason"], "decode", "{dropped}");
    assert_eq!(dropped["kind"], "data", "{dropped}");
    assert_eq!(dropped["run_id"], json!(bad_id), "{dropped}");
    let keys: Vec<&String> = dropped.as_object().expect("fields").keys().collect();
    assert_eq!(
        keys,
        ["cell_id", "endpoint", "entry", "kind", "message", "reason", "run_id"],
        "{dropped}"
    );
    let drops: Vec<&Value> = lines
        .iter()
        .filter(|l| l["fields"]["message"] == "elsa cell active run dropped")
        .map(|l| &l["fields"])
        .collect();
    let bounds = drops
        .iter()
        .find(|d| d["run_id"] == json!(trigger_id))
        .expect("the bounds drop");
    assert_eq!(bounds["reason"], "bounds", "{bounds}");
    assert_eq!(bounds["kind"], "waiting_for", "{bounds}");
    assert_eq!(bounds["entry"], "run", "{bounds}");
    // 1 decode, 1 bounds, then 4 of the flood of 10; one summary for it.
    assert_eq!(drops.len(), 6, "{drops:?}");
    let summary = &find(&lines, "elsa cell active runs dropped")["fields"];
    assert_eq!(summary["dropped"], 10, "{summary}");
    assert_eq!(summary["unlogged"], 6, "{summary}");

    let status = &find(&lines, "elsa cell error status")["fields"];
    assert_eq!(status["cell_id"], "stand-in-desktop", "{status}");
    assert_eq!(status["endpoint"], PATH_START, "{status}");
    assert_eq!(status["status"], 500, "{status}");
}
