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
