//! Tamma engine 22: a receipt's `refusal`, `dispute` and `verification`,
//! its free text, a step's or a wait's refusal fields and the inputs of a
//! refusal's flow are work content (engine 23: a missing tool's hash too):
//! they never reach the gateway's log, on a path that takes them or one
//! that refuses them, and a refusal never echoes them. Its own test binary:
//! it installs a global trace subscriber. Made-up values only.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::{InternalAwaitHuman, InternalCellDecision, InternalStep},
    CellPool, CLIENT_CAPABILITIES_HEADER,
};

/// In every code and free text: it may reach neither a log nor an answer.
/// Lower case letters and underscores, so it is a well-formed code.
const CANARY: &str = "canary_refusal_text_cxq";
/// The same canary, out of the code's shape (a refused field).
const BAD_CANARY: &str = "Canary Refusal Text Cxq";

/// A missing tool's hash as a client might wrongly send it: its name.
const TOOL_CANARY: &str = "canary-tool-name-cxq";

const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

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

fn with_fields(code: &str) -> Value {
    let mut r = receipt(&["plan"]);
    r["notes"] = json!(format!("{CANARY} in the notes"));
    r["refusal"] = json!({"code": code, "subject_sha256": B, "measured_seq": 10});
    r["dispute"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                          "claim_code": code, "evidence_sha256": E, "evidence_count": 1});
    r["verification"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
        "verdict": "upheld", "facts": [{"code": code}, {"code": "command_not_found", "tool_state": "absent",
                                         "tool_sha256": TOOL_CANARY}], "measured_seq": 11, "evidence_sha256": E,
        "allowed_outcomes": [code]});
    r["settle"] = json!({"decision": CANARY, "reason": CANARY});
    r[BAD_CANARY] = json!(CANARY);
    r
}

#[test]
fn refusal_fields_never_reach_the_log() {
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
        let c = h.client_on("tenant-rl", "seat-1", CellPool::Desktop).await;
        let next = |cur: &Cursor, r: Value, caps: &'static str| {
            let body = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                              "stage_id": cur.stage, "receipt": r});
            let c = &c;
            async move {
                c.post_with_headers(
                    "/v1/workflows/next-step",
                    body,
                    &[(CLIENT_CAPABILITIES_HEADER, caps)],
                )
                .await
            }
        };
        let with = "optional_max_turns, refusal_dispute";
        let no_echo = |r: &Resp| {
            let raw = String::from_utf8_lossy(&r.raw).into_owned();
            assert!(!raw.contains(CANARY), "echoed: {raw}");
            assert!(!raw.contains(BAD_CANARY), "echoed: {raw}");
            assert!(!raw.contains(TOOL_CANARY), "echoed: {raw}");
        };

        let coding = || async {
            let start = c
                .post(
                    "/v1/workflows/start",
                    json!({"workflow_id": "desktop-coding", "issue": issue(),
                           "protocol_version": "v2",
                           "run_context": {"device_id": "dev-1", "thread_id": "thread-1",
                                           "origin": "chat"}}),
                )
                .await;
            assert_eq!(start.status, StatusCode::OK, "{}", start.body);
            Cursor::from_start(&start)
        };
        // Passed on without the capability; the cell's to judge.
        let cur = coding().await;
        let r = next(&cur, with_fields(CANARY), "optional_max_turns").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        // Refused by the cell.
        let cur = coding().await;
        cell.fail_next_with_error(400, "unexpected_dispute");
        let r = next(&cur, with_fields(CANARY), with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        no_echo(&r);
        // Refused: out of bounds.
        let r = next(&cur, with_fields(BAD_CANARY), with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        no_echo(&r);
        // Refused: a tool's hash that is no string.
        let mut listed = with_fields(CANARY);
        listed["verification"]["facts"][1]["tool_sha256"] = json!([TOOL_CANARY]);
        let r = next(&cur, listed, with).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        no_echo(&r);
        // Taken, and passed to the cell.
        let r = next(&cur, with_fields(CANARY), with).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);

        // From the cell: a step's refusal and a wait's code, taken and
        // held back, and out of bounds (the cell's fault).
        let InternalCellDecision::Execute(s) = common::cell::execute("green") else {
            unreachable!()
        };
        let mut v = serde_json::to_value(s).expect("step");
        v["refusal"] = json!({"refusal_id": "rf-0123456789abcdef", "code": CANARY,
            "stage": "green", "step_seq": 4, "subject_sha256": B, "dispute_allowed": true});
        let refusing: InternalStep = serde_json::from_value(v.clone()).expect("step");
        v["refusal"]["code"] = json!(BAD_CANARY);
        let bad: InternalStep = serde_json::from_value(v).expect("step");
        let wait: InternalAwaitHuman = serde_json::from_value(json!({
            "wait_id": "wait-made-up", "stage_id": "green", "kind": "escalation",
            "reason_code": "refusal_disputed", "question": "Sample question?",
            "options": [{"id": CANARY, "label": "Sample label", "orchestrator": true}],
            "expires_at_ms": 0,
        }))
        .expect("wait");
        // A refusal's flow with free text in a code's place.
        let InternalCellDecision::Execute(s) = common::cell::execute("ask") else {
            unreachable!()
        };
        let flow: InternalCellDecision = serde_json::from_value(json!({
            "kind": "spawn_sub_workflows", "body": {
                "stage_id": "refusal_flow", "await_all": true,
                "children": [{"elsa_instance_id": "flow-made-up-1",
                              "bookmark_token": "flow-bookmark-1",
                              "workflow_id": "requirement-question", "role": "orchestrator",
                              "step": s, "inputs": {"question_code": BAD_CANARY}}]}}))
        .expect("spawn");
        for (decision, caps, status) in [
            (
                InternalCellDecision::Execute(refusing.clone()),
                with,
                StatusCode::OK,
            ),
            (
                InternalCellDecision::Execute(refusing),
                "optional_max_turns",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                InternalCellDecision::Execute(bad),
                with,
                StatusCode::BAD_GATEWAY,
            ),
            (
                InternalCellDecision::AwaitHuman(wait),
                "optional_max_turns",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                flow,
                "optional_max_turns, refusal_dispute, refusal_flows",
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            let cur = coding().await;
            cell.next_step_with(decision);
            let r = next(&cur, receipt(&["plan"]), caps).await;
            assert_eq!(r.status, status, "{}", r.body);
            if status != StatusCode::OK {
                no_echo(&r);
            }
        }

        // Engine 23: a list of stages that is none is left out, by name only.
        let start = c.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        cell.fail_next_with_body(
            200,
            json!({"elsa_instance_id": "inst-made-up", "bookmark_token": "bm-made-up",
                   "workflow_version": start.body["workflow_version"],
                   "pack_version": start.body["pack_version"],
                   "decision": {"kind": "not_delivered"},
                   "accepted_open_findings": [BAD_CANARY]}),
        );
        let r = next(&cur, receipt(&["plan"]), with).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        no_echo(&r);
    });

    let raw = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf8");
    assert!(!raw.is_empty(), "the gateway logged nothing");
    assert!(!raw.contains(CANARY), "refusal text reached the log: {raw}");
    assert!(!raw.contains(TOOL_CANARY), "a tool reached the log: {raw}");
    assert!(
        raw.contains("accepted_open_findings"),
        "a list left out is logged"
    );
    assert!(
        raw.contains("(other),settle"),
        "fields left out are logged by name"
    );
    assert!(
        !raw.contains(BAD_CANARY),
        "refusal text reached the log: {raw}"
    );
}
