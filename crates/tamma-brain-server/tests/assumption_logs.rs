//! `assumptions` text is work content: it never reaches the gateway's log.
//! A client's list over the size cap is trimmed and logged with counts and
//! sizes only; a cell's list over the caps is the cell's fault (`502`), and
//! neither the answer nor the log carries its text. Its own test binary: it
//! installs a global trace subscriber. Made-up text only.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::{InternalAwaitHuman, InternalCellDecision},
    limits::MAX_CLIENT_ASSUMPTIONS_BYTES,
    CellPool,
};

/// In every assumption text: it may reach neither a log nor an answer.
const CANARY: &str = "Canary-Assumption-Text-3c9a";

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

#[test]
fn assumption_text_never_reaches_the_log() {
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
    rt.block_on(async {
        let h = Harness::new();
        let cell = &h.pools.as_ref().expect("stand-in cells").desktop;
        let c = h
            .client_on("tenant-al", "seat-1", CellPool::Desktop)
            .await;

        // A client's list over the size cap: trimmed, never refused.
        let items: Vec<Value> = (0..16)
            .map(|n| json!({"description": format!("{CANARY} {n}"), "why": "w".repeat(MAX_CLIENT_ASSUMPTIONS_BYTES / 12)}))
            .collect();
        let mut i = issue();
        i["assumptions"] = Value::Array(items);
        let r = c
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "single-issue-cycle", "issue": i, "protocol_version": "v2"}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);

        // A non-list over the size cap: dropped, and logged with sizes only.
        let mut i = issue();
        i["assumptions"] = json!(format!("{CANARY} {}", "n".repeat(MAX_CLIENT_ASSUMPTIONS_BYTES)));
        let dropped = c
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "single-issue-cycle", "issue": i, "protocol_version": "v2"}),
            )
            .await;
        assert_eq!(dropped.status, StatusCode::OK, "{}", dropped.body);

        // A cell's list over the caps on a wait: the cell's fault.
        let cur = Cursor::from_start(&r);
        let wait: InternalAwaitHuman = serde_json::from_value(json!({
            "wait_id": "wait-made-up", "stage_id": "approve", "kind": "plan_decision",
            "question": "Approve the made-up plan?",
            "options": [{"id": "approve", "label": "Approve"}], "expires_at_ms": 0,
            "assumptions": [{"description": CANARY, "about": format!("{CANARY}{}", "a".repeat(200))}],
        }))
        .expect("wait");
        cell.next_step_with(InternalCellDecision::AwaitHuman(wait));
        let r = c
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
        let raw = String::from_utf8_lossy(&r.raw).into_owned();
        assert!(!raw.contains(CANARY), "the text is not echoed: {raw}");
    });

    let raw = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf8");
    assert!(
        !raw.contains(CANARY),
        "assumption text reached the log: {raw}"
    );
    let line: Value = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("json log line"))
        .find(|l| l["fields"]["message"] == "client assumptions over the size cap")
        .unwrap_or_else(|| panic!("no trim line in {raw}"));
    let f = &line["fields"];
    assert_eq!(f["on"], "start", "{f}");
    assert_eq!(f["sent_items"], 16, "{f}");
    let kept = f["kept_items"].as_u64().expect("kept_items");
    assert!(kept > 0 && kept < 16, "{f}");
    assert_eq!(f["cap"], MAX_CLIENT_ASSUMPTIONS_BYTES, "{f}");
    assert!(f["kept_bytes"].as_u64().expect("kept_bytes") <= MAX_CLIENT_ASSUMPTIONS_BYTES as u64);
    assert_eq!(f["too_large_items"], 0, "{f}");

    let line: Value = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("json log line"))
        .find(|l| {
            l["fields"]["message"] == "client assumptions over the size cap, not a list: dropped"
        })
        .unwrap_or_else(|| panic!("no drop line in {raw}"));
    let f = &line["fields"];
    assert_eq!(f["on"], "start", "{f}");
    assert!(
        f["sent_bytes"].as_u64().expect("sent_bytes") > MAX_CLIENT_ASSUMPTIONS_BYTES as u64,
        "{f}"
    );
    assert_eq!(f["cap"], MAX_CLIENT_ASSUMPTIONS_BYTES, "{f}");
}
