//! Flows held back from new Full runs: the signed holds document, as relayed
//! by Lite, is verified, never goes back, is kept on disk, and refuses held
//! ids once enforcement is on.

mod common;

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use axum::http::StatusCode;
use common::*;
use ed25519_dalek::SigningKey;
use tamma_brain_core::flow_holds::{sign_holds, FlowHolds as Doc, Hold, HOLDS_SCHEMA};
use tamma_brain_server::holds::{FlowHolds, HoldsSettings, HoldsStatus};

const CHANNEL: &str = "test";
const KEY_ID: &str = "flows-test";

fn signer() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

fn doc(seq: u64, brain: &[&str]) -> Doc {
    let ids: BTreeMap<String, Hold> = brain
        .iter()
        .map(|id| (id.to_string(), Hold::default()))
        .collect();
    let mut held = BTreeMap::new();
    held.insert("brain".to_string(), ids);
    held.insert("lite".to_string(), BTreeMap::new());
    Doc {
        schema: HOLDS_SCHEMA.into(),
        channel: CHANNEL.into(),
        seq,
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        reason: "being rewritten".into(),
        held,
    }
}

fn signed(seq: u64, brain: &[&str]) -> Vec<u8> {
    sign_holds(&doc(seq, brain), KEY_ID, &signer())
}

fn reader(file: &Path, enforce: bool) -> FlowHolds {
    FlowHolds::new(HoldsSettings {
        // Never fetched in these tests.
        url: "https://relay.invalid/v1/lite/flows/holds".into(),
        keys: vec![(KEY_ID.into(), signer().verifying_key())],
        channel: CHANNEL.into(),
        file: file.to_path_buf(),
        enforce,
        every: Duration::from_secs(60),
    })
}

fn harness(holds: FlowHolds) -> Harness {
    Harness::with(Options {
        holds: Arc::new(holds),
        ..Options::default()
    })
}

fn refused_as_held(r: &Resp) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE", "{}", r.body);
    assert_eq!(r.body["message"], "being rewritten", "{}", r.body);
}

#[tokio::test]
async fn a_held_id_is_refused_known_or_not_and_running_runs_go_on() {
    let dir = tempfile::tempdir().expect("dir");
    let holds = reader(&dir.path().join("holds.json"), true);
    holds.accept(&signed(1, &[])).expect("accepted");
    let h = harness(holds);
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("sample-main").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let mut run = Cursor::from_start(&s);

    let fresh = h
        .state
        .holds
        .accept(&signed(2, &["sample-main", "hold-check"]))
        .expect("accepted");
    assert!(fresh);
    refused_as_held(&c.start("sample-main").await);
    // An id no cell knows is refused as held, not as unknown.
    refused_as_held(&c.start("hold-check").await);
    let other = c.start("sample-quick").await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.body);
    // The run that began before the hold carries on.
    assert_eq!(run.step(&c, receipt(&["plan"])).await.0, "execute");

    let r = h.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["flow_holds"]["enforce"], true);
    assert_eq!(r.body["flow_holds"]["seq"], 2);
}

#[tokio::test]
async fn with_enforcement_off_held_ids_still_start() {
    let dir = tempfile::tempdir().expect("dir");
    let holds = reader(&dir.path().join("holds.json"), false);
    holds
        .accept(&signed(1, &["sample-main"]))
        .expect("accepted");
    let h = harness(holds);
    let c = h.client("tenant-a", "seat-1").await;
    assert_eq!(c.start("sample-main").await.status, StatusCode::OK);
}

#[tokio::test]
async fn enforced_and_never_read_refuses_every_full_start() {
    let dir = tempfile::tempdir().expect("dir");
    let h = harness(reader(&dir.path().join("holds.json"), true));
    let c = h.client("tenant-a", "seat-1").await;
    let r = c.start("sample-main").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    // Ready all the same: the gateway serves everything else.
    let r = h.get("/readyz").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body["flow_holds"]["seq"].is_null());
}

#[tokio::test]
async fn not_configured_holds_nothing() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    assert_eq!(c.start("sample-main").await.status, StatusCode::OK);
    assert!(h.get("/readyz").await.body.get("flow_holds").is_none());
}

#[test]
fn older_forged_or_other_channel_documents_are_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("holds.json");
    let holds = reader(&file, true);
    assert!(holds.accept(&signed(5, &["a-flow"])).expect("new"));
    assert!(!holds.accept(&signed(5, &["a-flow"])).expect("same"));
    // Lower seq, or the same seq with other content.
    assert!(holds.accept(&signed(4, &[])).is_err());
    assert!(holds.accept(&signed(5, &[])).is_err());
    // Another key.
    let other = SigningKey::from_bytes(&[7; 32]);
    assert!(holds
        .accept(&sign_holds(&doc(6, &[]), KEY_ID, &other))
        .is_err());
    // Another channel.
    let mut d = doc(6, &[]);
    d.channel = "elsewhere".into();
    assert!(holds.accept(&sign_holds(&d, KEY_ID, &signer())).is_err());
    assert!(holds.check_start("a-flow").is_err());
    assert_eq!(
        holds.status(),
        Some(HoldsStatus {
            enforce: true,
            seq: Some(5)
        })
    );
}

#[test]
fn the_last_verified_copy_survives_a_restart() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("holds.json");
    let bytes = signed(3, &["a-flow"]);
    reader(&file, true).accept(&bytes).expect("accepted");
    assert_eq!(std::fs::read(&file).expect("kept"), bytes);

    let again = reader(&file, true);
    assert_eq!(again.status().and_then(|s| s.seq), Some(3));
    assert!(again.check_start("a-flow").is_err());
    assert!(again.check_start("b-flow").is_ok());
    // It still cannot go back.
    assert!(again.accept(&signed(2, &[])).is_err());

    // A kept copy that no longer verifies is not used.
    let mut bad = bytes.clone();
    let n = bad.len();
    bad[n / 2] ^= 1;
    std::fs::write(&file, &bad).expect("write");
    assert_eq!(reader(&file, true).status().and_then(|s| s.seq), None);
}

#[test]
fn the_same_holds_signed_again_are_kept_for_the_new_key() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("holds.json");
    let next = SigningKey::from_bytes(&[43; 32]);
    let both = |enforce| {
        FlowHolds::new(HoldsSettings {
            url: "https://relay.invalid/v1/lite/flows/holds".into(),
            keys: vec![
                (KEY_ID.into(), signer().verifying_key()),
                ("flows-next".into(), next.verifying_key()),
            ],
            channel: CHANNEL.into(),
            file: file.clone(),
            enforce,
            every: Duration::from_secs(60),
        })
    };
    let holds = both(true);
    assert!(holds.accept(&signed(3, &["a-flow"])).expect("new"));
    let again = sign_holds(&doc(3, &["a-flow"]), "flows-next", &next);
    assert!(!holds.accept(&again).expect("same payload"));
    assert_eq!(std::fs::read(&file).expect("kept"), again);
    // With the first key retired, the kept copy still verifies.
    let only_next = FlowHolds::new(HoldsSettings {
        url: "https://relay.invalid/v1/lite/flows/holds".into(),
        keys: vec![("flows-next".into(), next.verifying_key())],
        channel: CHANNEL.into(),
        file: file.clone(),
        enforce: true,
        every: Duration::from_secs(60),
    });
    assert!(only_next.check_start("a-flow").is_err());
}

#[test]
fn a_reason_outside_the_neutral_phrases_is_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let holds = reader(&dir.path().join("holds.json"), true);
    let mut d = doc(1, &["a-flow"]);
    d.reason = "crashes on large repos".into();
    assert!(holds.accept(&sign_holds(&d, KEY_ID, &signer())).is_err());
}
