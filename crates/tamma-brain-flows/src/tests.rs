use std::path::PathBuf;

use serde_json::Value;
use tamma_brain_core::sample;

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
fn the_sample_packs_validate() {
    for json in [sample::V1_0_0, sample::V1_1_0, sample::V1_1_1] {
        let issues = validate(&PackText::new("sample", json));
        assert!(issues.is_empty(), "{issues:?}");
    }
}

fn pack_with(stage_patch: &str) -> PackText {
    let base = sample::V1_1_0;
    let mut v: Value = serde_json::from_str(base).expect("json");
    let patch: Value = serde_json::from_str(stage_patch).expect("patch");
    for (k, val) in patch.as_object().expect("object") {
        v["workflows"][0]["stages"][0][k] = val.clone();
    }
    PackText::new("test", v.to_string())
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
    let issues = validate(&PackText::new("x", "{"));
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "parse");
}

#[test]
fn the_schema_rejects_unknown_keys_in_enum_keyed_maps() {
    let base = sample::V1_1_0;
    let mut v: Value = serde_json::from_str(base).expect("json");
    v["orc"]["role_providers"]["astronaut"] = serde_json::json!(["x"]);
    let issues = validate(&PackText::new("t", v.to_string()));
    assert!(
        issues
            .iter()
            .any(|i| i.code == "schema" && i.pointer.starts_with("/orc/role_providers")),
        "{issues:?}"
    );
    let issues = validate(&pack_with(
        r#"{"requires": {"documents": ["plan"], "document_aliases": {"poem": ["plan"]}}}"#,
    ));
    assert!(
        issues.iter().any(|i| i.code == "schema"
            && i.pointer
                .starts_with("/workflows/0/stages/0/requires/document_aliases")),
        "{issues:?}"
    );
}
