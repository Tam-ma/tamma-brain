use std::path::PathBuf;

use serde_json::Value;

use super::*;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn checked_in_schema_and_catalog_are_current() {
    let stale = stale_exports(&repo_root());
    assert!(
        stale.is_empty(),
        "stale: {stale:?}; run `cargo run -p tamma-brain-flows -- export`"
    );
}

#[test]
fn every_shipped_pack_validates() {
    let packs = shipped_packs(&repo_root()).expect("packs");
    let origins: Vec<&str> = packs.iter().map(|p| p.origin.as_str()).collect();
    assert!(
        origins.iter().any(|o| o.ends_with("pack-1.1.0.json")),
        "{origins:?}"
    );
    assert!(
        origins.iter().any(|o| o.contains("bundle.json#")),
        "{origins:?}"
    );
    for p in &packs {
        let issues = validate(p);
        assert!(issues.is_empty(), "{}: {issues:?}", p.origin);
    }
}

fn pack_with(stage_patch: &str) -> ShippedPack {
    let base = tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON;
    let mut v: Value = serde_json::from_str(base).expect("json");
    let patch: Value = serde_json::from_str(stage_patch).expect("patch");
    for (k, val) in patch.as_object().expect("object") {
        v["workflows"][0]["stages"][0][k] = val.clone();
    }
    ShippedPack {
        origin: "test".into(),
        json: v.to_string(),
        files: Default::default(),
    }
}

#[test]
fn schema_errors_point_at_the_field() {
    let issues = validate(&pack_with(r#"{"kind": "sing"}"#));
    let schema: Vec<_> = issues.iter().filter(|i| i.code == "schema").collect();
    assert!(!schema.is_empty(), "{issues:?}");
    assert!(
        schema
            .iter()
            .any(|i| i.pointer == "/workflows/0/stages/0/kind"),
        "{schema:?}"
    );
    let issues = validate(&pack_with(r#"{"surprise": 1}"#));
    assert!(issues.iter().any(|i| i.code == "schema"), "{issues:?}");
}

#[test]
fn compile_errors_the_schema_cannot_see_are_reported() {
    // Valid shape, but the route names no stage.
    let issues = validate(&pack_with(r#"{"on_pass": {"goto": "nowhere"}}"#));
    assert!(issues.iter().all(|i| i.code != "schema"), "{issues:?}");
    assert!(
        issues
            .iter()
            .any(|i| i.code == "compile" && i.message.contains("nowhere")),
        "{issues:?}"
    );
    // A floor: too many retries.
    let issues = validate(&pack_with(r#"{"max_retries": 11}"#));
    assert!(issues.iter().any(|i| i.code == "compile"), "{issues:?}");
}

#[test]
fn unparseable_text_is_one_parse_issue() {
    let issues = validate(&ShippedPack {
        origin: "x".into(),
        json: "{".into(),
        files: Default::default(),
    });
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "parse");
}
