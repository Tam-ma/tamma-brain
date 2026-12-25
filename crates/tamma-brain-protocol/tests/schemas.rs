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
        reason_code: None,
        open_actions: Vec::new(),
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

/// A catalog's `workflows` is bounded in the committed schemas as the gateway
/// bounds it: [`MAX_CATALOG_WORKFLOWS`] (512) items, public and internal.
#[test]
fn committed_catalog_schemas_bound_the_workflows() {
    use tamma_brain_protocol::MAX_CATALOG_WORKFLOWS;
    assert_eq!(MAX_CATALOG_WORKFLOWS, 512);
    for schema in [
        "workflow_catalog_response.json",
        "internal_cell_catalog_response.json",
    ] {
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(schema_dir().join(schema)).expect("read"),
        )
        .expect("json");
        assert_eq!(
            v["properties"]["workflows"]["maxItems"],
            serde_json::json!(MAX_CATALOG_WORKFLOWS),
            "{schema}"
        );
    }
}

/// The committed schemas take the Full gateway's examples in the shared
/// contract fixture: the cell's catalog request and answer, a start answer
/// with `delivers_changes`, and the public catalog.
#[test]
fn committed_schemas_take_the_full_fixture() {
    let read = |path: PathBuf| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).expect("read")).expect("json")
    };
    let fixture = read(schema_dir().join("../contract/brain-protocol-contract.v1.json"));
    let full = &fixture["full"];
    for (schema, example) in [
        ("internal_cell_catalog_request.json", "cell_catalog_request"),
        (
            "internal_cell_catalog_response.json",
            "cell_catalog_response",
        ),
        (
            "internal_cell_directive_response.json",
            "cell_start_response",
        ),
        (
            "internal_cell_directive_response.json",
            "cell_ended_response",
        ),
        ("workflow_catalog_response.json", "workflow_catalog"),
    ] {
        let v = jsonschema::validator_for(&read(schema_dir().join(schema))).expect(schema);
        let errors: Vec<String> = v
            .iter_errors(&full[example])
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{example}: {errors:?}");
    }
}

/// The committed schemas take every decision of the shared contract
/// fixture, on a directive answer and on an active run, a `not_delivered`
/// or `complete` without a body included (Tamma #803).
#[test]
fn committed_schemas_take_every_fixture_decision() {
    let read = |path: PathBuf| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).expect("read")).expect("json")
    };
    let fixture = read(schema_dir().join("../contract/brain-protocol-contract.v1.json"));
    let directive = jsonschema::validator_for(&read(
        schema_dir().join("internal_cell_directive_response.json"),
    ))
    .expect("directive schema");
    let active = jsonschema::validator_for(&read(
        schema_dir().join("internal_active_runs_response.json"),
    ))
    .expect("active schema");
    let mut decisions: Vec<serde_json::Value> =
        fixture["decisions"].as_array().expect("decisions").clone();
    decisions.push(serde_json::json!({"kind": "complete"}));
    assert!(decisions.contains(&serde_json::json!({"kind": "not_delivered"})));
    let envelope = |d: &serde_json::Value| {
        serde_json::json!({
            "elsa_instance_id": "inst-1",
            "bookmark_token": "bm-1",
            "workflow_version": "1.0.0",
            "pack_version": "sample@1.0.0",
            "decision": d,
        })
    };
    for d in &decisions {
        let errors: Vec<String> = directive
            .iter_errors(&envelope(d))
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{d}: {errors:?}");
        let mut run = fixture["active_runs"][0].clone();
        run["decision"] = d.clone();
        let runs = serde_json::json!({"protocol_version": "v2", "runs": [run]});
        let errors: Vec<String> = active.iter_errors(&runs).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "active {d}: {errors:?}");
    }
    // A body the cell never sends is still refused.
    let bad = serde_json::json!({"kind": "not_delivered", "body": {"reason_code": "declined"}});
    assert!(!directive.is_valid(&envelope(&bad)));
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

/// The schema's bound on a step output's `repair_turns` is the constant the
/// gateway checks (the cell's `MaxRepairTurns`).
#[test]
fn repair_turns_schema_maximum_is_the_constant() {
    let s = serde_json::to_value(schemars::schema_for!(StepOutput)).expect("schema");
    let field = &s["properties"]["repair_turns"];
    assert_eq!(
        field["maximum"],
        serde_json::json!(f64::from(MAX_REPAIR_TURNS))
    );
    assert_eq!(field["minimum"], serde_json::json!(0.0));
}
