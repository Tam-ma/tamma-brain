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
use tamma_brain_protocol::{internal::PATH_START, CellPool};

/// In the body as a value and as a key: neither may reach a log.
const CANARY: &str = "Canary-Cell-Body-5e1d";
/// A plain lowercase key, as a field name is, but one the cell made up: a
/// key of a dynamic map (a child's `inputs`) never reaches the log.
const KEY_CANARY: &str = "private_customer_id_5e1d";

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
        size
    });

    let lines = sink.lines();
    let raw = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf8");
    assert!(!raw.contains(CANARY), "a body byte reached the log: {raw}");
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

    let status = &find(&lines, "elsa cell error status")["fields"];
    assert_eq!(status["cell_id"], "stand-in-desktop", "{status}");
    assert_eq!(status["endpoint"], PATH_START, "{status}");
    assert_eq!(status["status"], 500, "{status}");
}
