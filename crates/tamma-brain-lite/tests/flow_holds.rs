//! A held flow starts nowhere: Lite refuses it, lists it as held, and relays
//! the signed holds document to the Full gateway unchanged.

mod common;

use std::collections::BTreeMap;

use common::*;
use serde_json::json;
use tamma_brain_core::{
    flow_holds::{sign_holds, FlowHolds, Hold, HOLDS_SCHEMA},
    sample,
};
use tamma_brain_lite::packs::{now_or_never, relay_holds};

const MINUTE: u64 = 60_000;

fn holds(seq: u64, lite: &[(&str, Option<&str>)], brain: &[&str]) -> FlowHolds {
    let tier = |ids: Vec<(&str, Option<&str>)>| -> BTreeMap<String, Hold> {
        ids.into_iter()
            .map(|(id, until)| {
                let hold = Hold {
                    until_version: until.map(str::to_string),
                };
                (id.to_string(), hold)
            })
            .collect()
    };
    let mut held = BTreeMap::new();
    held.insert("lite".to_string(), tier(lite.to_vec()));
    held.insert(
        "brain".to_string(),
        tier(brain.iter().map(|id| (*id, None)).collect()),
    );
    FlowHolds {
        schema: HOLDS_SCHEMA.into(),
        channel: CHANNEL.into(),
        seq,
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        reason: "being rewritten".into(),
        held,
    }
}

fn put_holds(f: &Fixture, h: &FlowHolds) -> Vec<u8> {
    let bytes = sign_holds(h, KEY_ID, &f.flow_signer);
    f.r2.lock()
        .expect("lock")
        .insert(format!("{CHANNEL}/holds.json"), bytes.clone());
    bytes
}

fn started(r: &Resp) -> bool {
    r.status == 200 || r.status == 201
}

fn refused(r: &Resp) {
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE", "{}", r.body);
    assert_eq!(r.body["message"], "being rewritten", "{}", r.body);
}

fn seat_on(f: Fixture) -> InProcess {
    f.publish(1, &[("sample@1.1.0", sample::V1_1_0.into())]);
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    t
}

#[test]
fn a_held_flow_is_refused_and_others_and_running_runs_carry_on() {
    let t = seat_on(Fixture::new());
    let s = Seat::new(&t, &t.fixture.keys, "tenant-h", "seat-1");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));

    put_holds(&t.fixture, &holds(1, &[("sample-main", None)], &[]));
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-main"));
    // An id Lite does not have is refused as held, not as unknown.
    put_holds(
        &t.fixture,
        &holds(2, &[("sample-main", None), ("hold-check", None)], &[]),
    );
    t.advance(2 * MINUTE);
    refused(&s.start_v2("hold-check"));
    // No other flow is chosen in its place, and the refusal is not counted.
    let other = s.start_v2("sample-quick");
    assert!(started(&other), "{}", other.body);
    // The run that began before the hold goes on.
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);

    // Lifting it takes a newer document.
    put_holds(&t.fixture, &holds(3, &[], &[]));
    t.advance(2 * MINUTE);
    assert!(started(&s.start_v2("sample-main")));
}

#[test]
fn a_full_flow_held_under_the_same_id_does_not_hold_lite() {
    let t = seat_on(Fixture::new());
    let s = Seat::new(&t, &t.fixture.keys, "tenant-h", "seat-1");
    assert_eq!(s.register().status, 201);
    put_holds(&t.fixture, &holds(1, &[], &["sample-main"]));
    let r = s.start_v2("sample-main");
    assert!(started(&r), "{}", r.body);
}

#[test]
fn a_hold_until_a_version_lapses_when_that_version_is_live() {
    let t = seat_on(Fixture::new());
    let s = Seat::new(&t, &t.fixture.keys, "tenant-h", "seat-1");
    assert_eq!(s.register().status, 201);
    put_holds(
        &t.fixture,
        &holds(1, &[("sample-main", Some("1.2.0"))], &[]),
    );
    refused(&s.start_v2("sample-main"));

    let mut v: serde_json::Value = serde_json::from_str(sample::V1_1_0).expect("json");
    v["version"] = json!("1.2.0");
    t.fixture.publish(2, &[("sample@1.2.0", v.to_string())]);
    t.advance(2 * MINUTE);
    let r = s.start_v2("sample-main");
    assert!(started(&r), "{}", r.body);
    assert_eq!(r.body["pack_version"], "sample@1.2.0", "{}", r.body);
}

#[test]
fn an_older_forged_or_missing_document_does_not_lift_a_hold() {
    let t = seat_on(Fixture::new());
    let s = Seat::new(&t, &t.fixture.keys, "tenant-h", "seat-1");
    assert_eq!(s.register().status, 201);
    put_holds(&t.fixture, &holds(5, &[("sample-main", None)], &[]));
    refused(&s.start_v2("sample-main"));

    // An older document, even in a fresh instance: the seat's kept copy.
    put_holds(&t.fixture, &holds(4, &[], &[]));
    t.restart();
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-main"));

    // One signed by another key, in a fresh instance.
    let other = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let bytes = sign_holds(&holds(6, &[], &[]), KEY_ID, &other);
    t.fixture
        .r2
        .lock()
        .expect("lock")
        .insert(format!("{CHANNEL}/holds.json"), bytes);
    t.restart();
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-main"));

    // Gone, in a fresh instance too: the last trusted copy stays.
    t.fixture
        .r2
        .lock()
        .expect("lock")
        .remove(&format!("{CHANNEL}/holds.json"));
    t.restart();
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-main"));
}

#[test]
fn the_relay_passes_the_signed_bytes_on_unchanged() {
    let f = Fixture::new();
    let settings = f.settings();
    let log = |_: &str| {};
    {
        let r2 = f.r2.lock().expect("lock");
        let r = now_or_never(relay_holds(&*r2, &settings, &log)).expect("in memory");
        assert_eq!(r.status, 404);
    }
    let bytes = put_holds(&f, &holds(3, &[("sample-main", None)], &["x-flow"]));
    let r2 = f.r2.lock().expect("lock");
    let r = now_or_never(relay_holds(&*r2, &settings, &log)).expect("in memory");
    assert_eq!(r.status, 200);
    assert_eq!(r.body, bytes);
    assert!(r
        .headers
        .iter()
        .any(|(k, v)| k == "cache-control" && v == "no-store"));
}

/// What one seat's cache holds after reading `f`'s store at `now`.
fn held_by(
    cache: &tamma_brain_lite::PackCache,
    f: &Fixture,
    seen: &tamma_brain_lite::MemSeatStorage,
    now: u64,
) -> Vec<String> {
    let settings = f.settings();
    let r2 = f.r2.lock().expect("lock");
    let log = |_: &str| {};
    let got = cache.get(
        &*r2,
        &settings,
        seen,
        &tamma_brain_lite::packs::Need::NewRun,
        now,
        &log,
    );
    now_or_never(got).expect("in memory").expect("packs");
    let s = cache.status().expect("status");
    s.held
        .get("lite")
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn a_seq_record_that_failed_after_the_copy_lets_no_older_document_in() {
    use tamma_brain_lite::SeatStorage;
    let f = Fixture::new();
    f.publish(1, &[("sample@1.1.0", sample::V1_1_0.into())]);
    let seen = tamma_brain_lite::MemSeatStorage::default();
    let old = put_holds(&f, &holds(5, &[], &[]));
    assert!(held_by(&Default::default(), &f, &seen, 1).is_empty());
    let record = seen
        .meta_get(&format!("flow_holds:{CHANNEL}"))
        .expect("read")
        .expect("seq 5 recorded");
    put_holds(&f, &holds(6, &[("sample-main", None)], &[]));
    assert_eq!(held_by(&Default::default(), &f, &seen, 2), ["sample-main"]);
    // As if recording seq 6 had failed after its copy was kept.
    assert!(seen.meta_put(&format!("flow_holds:{CHANNEL}"), &record));
    f.r2.lock()
        .expect("lock")
        .insert(format!("{CHANNEL}/holds.json"), old);
    assert_eq!(held_by(&Default::default(), &f, &seen, 3), ["sample-main"]);
}

#[test]
fn a_fresh_instance_holds_the_kept_copy_before_it_reads() {
    let f = Fixture::new();
    f.publish(1, &[("sample@1.1.0", sample::V1_1_0.into())]);
    let seen = tamma_brain_lite::MemSeatStorage::default();
    put_holds(&f, &holds(1, &[("sample-main", None)], &[]));
    assert_eq!(held_by(&Default::default(), &f, &seen, 1), ["sample-main"]);
    // The store now has a forged document: a fresh instance still holds.
    let other = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    f.r2.lock().expect("lock").insert(
        format!("{CHANNEL}/holds.json"),
        sign_holds(&holds(2, &[], &[]), KEY_ID, &other),
    );
    assert_eq!(held_by(&Default::default(), &f, &seen, 2), ["sample-main"]);
}
