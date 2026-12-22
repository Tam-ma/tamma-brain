//! Contract pin: the committed `schemas/v1` must match the Rust DTOs.
//! Regenerate with `cargo run -p tamma-brain-protocol --bin export-schemas`.

use std::{fs, path::PathBuf};

use tamma_brain_protocol::{schema, v1::*};

fn schema_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v1")
}

#[test]
fn committed_schemas_match_generated() {
    let dir = schema_dir();
    let mut stale = Vec::new();
    for (name, s) in schema::v1_schemas() {
        let expected = schema::render(&s);
        let actual = fs::read_to_string(dir.join(format!("{name}.json"))).unwrap_or_default();
        if actual != expected {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "stale schemas (run export-schemas): {stale:?}"
    );
}

#[test]
fn decision_wire_shape_is_tagged() {
    let d = Decision::Halt(HaltReason {
        code: HaltCode::RunExpired,
        message: "expired".into(),
    });
    let v = serde_json::to_value(&d).expect("serialize");
    assert_eq!(v["kind"], "halt");
    assert_eq!(v["body"]["code"], "run_expired");
    let back: Decision = serde_json::from_value(v).expect("deserialize");
    assert_eq!(back, d);
}

#[test]
fn receipt_optional_fields_default() {
    let r: StepReceipt = serde_json::from_str(r#"{"status":"succeeded"}"#).expect("parse");
    assert!(r.documents.is_empty());
    assert_eq!(r.tests_passed, None);
}

#[test]
fn cell_pool_wire_and_error_codes() {
    assert_eq!(serde_json::to_value(CellPool::Saas).expect("ser"), "saas");
    assert_eq!(CellPool::default(), CellPool::Desktop);
    for p in [CellPool::Desktop, CellPool::Saas] {
        assert_eq!(CellPool::parse(p.as_str()), Some(p));
    }
    assert_eq!(CellPool::parse("Desktop"), None);
    assert_eq!(
        serde_json::to_value(ErrorCode::CellPoolMismatch).expect("ser"),
        "CELL.POOL_MISMATCH"
    );
    assert_eq!(
        serde_json::to_value(ErrorCode::CellUnavailable).expect("ser"),
        "CELL.UNAVAILABLE"
    );
    assert_eq!(
        serde_json::to_value(ErrorCode::CellUpstreamError).expect("ser"),
        "CELL.UPSTREAM_ERROR"
    );
    let r: RevokeDeviceRequest = serde_json::from_str(r#"{"device_id":"dev-1"}"#).expect("parse");
    assert!(r.tenant_id.is_none());
    assert!(serde_json::from_str::<RevokeDeviceRequest>(r#"{"device_id":"d","x":1}"#).is_err());
    let e: EraseSeatRequest =
        serde_json::from_str(r#"{"tenant_id":"t","seat_id":"s"}"#).expect("parse");
    assert_eq!((e.tenant_id.as_str(), e.seat_id.as_str()), ("t", "s"));
    assert!(serde_json::from_str::<EraseSeatRequest>(r#"{"tenant_id":"t"}"#).is_err());
    assert!(
        serde_json::from_str::<EraseSeatRequest>(r#"{"tenant_id":"t","seat_id":"s","x":1}"#)
            .is_err()
    );
}

#[test]
fn provider_turn_max_turns_is_optional() {
    let omitted: ExactCall = serde_json::from_str(
        r#"{"type":"provider_turn","role":"planner","tier":"balanced","allowed_tools":["read"]}"#,
    )
    .expect("omitted max_turns deserializes");
    assert_eq!(
        omitted,
        ExactCall::ProviderTurn {
            role: Role::Planner,
            tier: ModelTier::Balanced,
            allowed_tools: vec!["read".into()],
            max_turns: None,
            timeout_ms: None,
            skill: None,
        }
    );
    let wire = serde_json::to_value(&omitted).expect("serialize");
    assert!(
        wire.get("max_turns").is_none(),
        "None must be omitted: {wire}"
    );

    let explicit: ExactCall = serde_json::from_str(
        r#"{"type":"provider_turn","role":"planner","tier":"balanced","allowed_tools":["read"],"max_turns":12}"#,
    )
    .expect("explicit max_turns deserializes");
    assert_eq!(
        serde_json::to_value(&explicit).expect("serialize")["max_turns"],
        12
    );
}

#[test]
fn provider_turn_null_max_turns_means_no_limit() {
    let null: ExactCall = serde_json::from_str(
        r#"{"type":"provider_turn","role":"planner","tier":"balanced","allowed_tools":["read"],"max_turns":null}"#,
    )
    .expect("null max_turns deserializes");
    match &null {
        ExactCall::ProviderTurn { max_turns, .. } => assert_eq!(*max_turns, None),
        other => panic!("unexpected call {other:?}"),
    }
    assert!(
        serde_json::to_value(&null)
            .expect("serialize")
            .get("max_turns")
            .is_none(),
        "null max_turns re-serializes as omitted"
    );
}

/// Tamma #805: the committed schemas take a `complete` with and without
/// `next_flow`, and (as before) without a body, on the cell's answer and
/// on the client's. A `next_flow` of another shape is refused.
#[test]
fn schemas_take_complete_with_and_without_next_flow() {
    use serde_json::json;
    let read = |name: &str| -> serde_json::Value {
        let text = fs::read_to_string(schema_dir().join(format!("{name}.json"))).expect("read");
        serde_json::from_str(&text).expect("schema")
    };
    let next = json!({"workflow_id": "sample-release", "version": "1.0.0"});
    let cell = jsonschema::validator_for(&read("internal_cell_directive_response")).expect("cell");
    let envelope = |decision: serde_json::Value| {
        json!({"elsa_instance_id": "i", "bookmark_token": "b", "workflow_version": "1",
               "pack_version": "p", "decision": decision})
    };
    for decision in [
        json!({"kind": "complete"}),
        json!({"kind": "complete", "body": {"stage_id": "a", "assumed": false}}),
        json!({"kind": "complete", "body": {"stage_id": "a", "assumed": false, "next_flow": next}}),
    ] {
        assert!(cell.is_valid(&envelope(decision.clone())), "{decision}");
    }
    assert!(!cell.is_valid(&envelope(json!({"kind": "complete",
        "body": {"stage_id": "a", "next_flow": {"workflow_id": "a"}}}))));

    let public = jsonschema::validator_for(&read("next_step_response")).expect("public");
    let response = |body: serde_json::Value| {
        json!({"protocol_version": "v2", "run_token": "t",
               "decision": {"kind": "complete", "body": body}})
    };
    let summary = json!({"run_id": "r", "steps_executed": 3, "receipt_chain_hash": "h",
                         "outcome": "succeeded", "stage_id": "a"});
    let mut offered = summary.clone();
    offered["next_flow"] = next;
    for body in [summary, offered] {
        assert!(public.is_valid(&response(body.clone())), "{body}");
    }
    let mut bad = response(json!({"run_id": "r", "steps_executed": 3, "receipt_chain_hash": "h"}));
    bad["decision"]["body"]["next_flow"] = json!("sample-release");
    assert!(!public.is_valid(&bad));
}
