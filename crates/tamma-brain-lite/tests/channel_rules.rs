//! What a published channel may and may not load.

mod common;

use common::Fixture;
use tamma_brain_core::pack::{sign_bundle, REFERENCE_PACK_1_0_JSON, REFERENCE_PACK_1_1_JSON};
use tamma_brain_lite::{
    channel::{bundle_digest, bundle_key, sign_channel, Channel},
    LitePacks,
};

fn bundle(f: &Fixture, pack_json: &str) -> Vec<u8> {
    let b = sign_bundle(
        &f.pack_signer,
        "pack.json",
        &[("pack.json".into(), pack_json.as_bytes().to_vec())],
    )
    .expect("bundle");
    serde_json::to_vec(&b).expect("json")
}

fn load(f: &Fixture, active: &str, pinned: &[u8], served: Vec<u8>) -> Result<(), String> {
    let ch = sign_channel(
        &f.pack_signer,
        &Channel {
            format: 1,
            channel: "lite".into(),
            seq: 1,
            active: active.into(),
            draining: vec![],
            retired: vec![],
            bundles: [(active.to_string(), bundle_digest(pinned))].into(),
        },
    )
    .expect("channel");
    let file = serde_json::to_vec(&ch).expect("json");
    let key = bundle_key(active).expect("key");
    LitePacks::from_bytes(
        &file,
        "lite",
        &|k| (k == key).then(|| served.clone()),
        &f.settings,
        1,
    )
    .map(drop)
    .map_err(|e| e.to_string())
}

#[test]
fn the_pinned_bundle_loads() {
    let f = Fixture::new();
    let b = bundle(&f, REFERENCE_PACK_1_1_JSON);
    assert!(load(&f, "reference@1.1.0", &b, b.clone()).is_ok());
}

#[test]
fn a_swapped_bundle_is_refused_even_when_signed() {
    let f = Fixture::new();
    let pinned = bundle(&f, REFERENCE_PACK_1_1_JSON);
    // Same pack, signed again: valid signature, different bytes.
    let mut other = serde_json::from_slice::<serde_json::Value>(&pinned).expect("json");
    other["extra"] = serde_json::json!(1);
    let other = serde_json::to_vec(&other).expect("json");
    let e = load(&f, "reference@1.1.0", &pinned, other).expect_err("swapped");
    assert!(e.contains("digest"), "{e}");
}

#[test]
fn a_pack_that_serves_protocol_v1_is_refused() {
    let f = Fixture::new();
    let b = bundle(&f, REFERENCE_PACK_1_0_JSON);
    let e = load(&f, "reference@1.0.0", &b, b.clone()).expect_err("v1 pack");
    assert!(e.contains("v2 only"), "{e}");
}

#[test]
#[should_panic(expected = "ADMIN_TOKEN_SHA256")]
fn the_admin_hash_is_required() {
    Fixture::with(|v| {
        v.remove("ADMIN_TOKEN_SHA256");
    });
}
