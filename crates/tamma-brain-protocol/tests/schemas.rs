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
        remaining_stages: Vec::new(),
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
