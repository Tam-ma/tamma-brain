use std::path::{Path, PathBuf};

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
    ShippedPack::source("test", v.to_string())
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
    let issues = validate(&ShippedPack::source("x", "{"));
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "parse");
}

#[test]
fn discovery_fails_when_the_pack_folders_are_missing() {
    let err = shipped_packs(Path::new("/nonexistent-tamma-flows-root")).expect_err("no packs");
    assert!(err.contains("tamma-brain-core/packs"), "{err}");
}

#[test]
fn the_schema_rejects_unknown_keys_in_enum_keyed_maps() {
    let base = tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON;
    let mut v: Value = serde_json::from_str(base).expect("json");
    v["orc"]["role_providers"]["astronaut"] = serde_json::json!(["x"]);
    let issues = validate(&ShippedPack::source("t", v.to_string()));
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

mod bundles {
    use std::collections::BTreeMap;

    use ed25519_dalek::SigningKey;
    use serde_json::Value;
    use tamma_brain_core::{pack::sign_bundle, util::b64d};

    use super::super::*;

    fn bundle(pack: &str, extra: &[(&str, &str)]) -> ShippedPack {
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let mut files = vec![("pack.json".to_string(), pack.as_bytes().to_vec())];
        files.extend(
            extra
                .iter()
                .map(|(p, b)| (p.to_string(), b.as_bytes().to_vec())),
        );
        let b = sign_bundle(&key, "pack.json", &files).expect("bundle");
        let manifest = b64d(&b.manifest).expect("manifest");
        let files: BTreeMap<String, Vec<u8>> = b
            .files
            .iter()
            .map(|(k, v)| (k.clone(), b64d(v).expect("file")))
            .collect();
        ShippedPack {
            origin: "bundle".into(),
            json: pack.into(),
            bundle: Some(BundleParts { manifest, files }),
        }
    }

    fn compile_issue(p: &ShippedPack) -> String {
        validate(p)
            .into_iter()
            .find(|i| i.code == "compile")
            .map(|i| i.message)
            .unwrap_or_default()
    }

    #[test]
    fn a_good_lite_bundle_passes() {
        let p = bundle(tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON, &[]);
        assert!(validate(&p).is_empty(), "{:?}", validate(&p));
    }

    #[test]
    fn a_file_the_manifest_does_not_list_fails() {
        let mut p = bundle(tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON, &[]);
        if let Some(b) = p.bundle.as_mut() {
            b.files.insert("extra.md".into(), b"hi".to_vec());
        }
        assert!(
            compile_issue(&p).contains("not listed"),
            "{:?}",
            validate(&p)
        );
    }

    #[test]
    fn a_manifest_naming_another_version_fails() {
        let mut p = bundle(tamma_brain_core::pack::REFERENCE_PACK_1_1_JSON, &[]);
        if let Some(b) = p.bundle.as_mut() {
            let mut m: Value = serde_json::from_slice(&b.manifest).expect("manifest");
            m["version"] = "9.9.9".into();
            b.manifest = serde_json::to_vec(&m).expect("json");
        }
        assert!(
            compile_issue(&p).contains("does not match"),
            "{:?}",
            validate(&p)
        );
    }

    #[test]
    fn a_workflow_serving_protocol_v1_fails_in_a_lite_bundle() {
        // reference@1.0.0 serves protocol v1; Lite refuses it.
        let p = bundle(tamma_brain_core::pack::REFERENCE_PACK_1_0_JSON, &[]);
        assert!(compile_issue(&p).contains("v2 only"), "{:?}", validate(&p));
        // The same pack as a plain source file is fine.
        let s = ShippedPack::source("src", tamma_brain_core::pack::REFERENCE_PACK_1_0_JSON);
        assert!(validate(&s).is_empty());
    }
}

#[test]
fn a_shipped_bundle_cannot_change_or_go() {
    let base = bundle_files(&repo_root()).expect("bundles");
    assert!(!base.is_empty());
    let (path, bytes) = base.iter().next().expect("one");
    assert!(bundle_changes(&base, &base).is_empty());
    let mut changed = base.clone();
    let mut edited = bytes.clone();
    edited.push(b'\n');
    changed.insert(path.clone(), edited);
    let f = bundle_changes(&base, &changed);
    assert_eq!(
        f.iter().map(|x| x.code).collect::<Vec<_>>(),
        ["bundle-mutated"]
    );
    let mut gone = base.clone();
    gone.remove(path);
    let f = bundle_changes(&base, &gone);
    assert_eq!(
        f.iter().map(|x| x.code).collect::<Vec<_>>(),
        ["bundle-removed"]
    );
    // The record is the base's bundles, by pack version.
    let record = shipped_record(&base).expect("record");
    assert!(record.contains_key("reference@1.1.0"));
}
