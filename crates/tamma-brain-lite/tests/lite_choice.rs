//! A paid seat chooses Lite by path (`/v1/lite/...`). The DPoP proof binds
//! the path, so the choice is signed by the device key.

mod common;

use common::*;
use serde_json::json;
use tamma_brain_protocol::{
    limits::MAX_CAPABILITIES, SeatTier, LITE_REGISTER_DEVICE_PATH, LITE_START_PATH,
};

fn register_on_lite(s: &Seat<'_>) -> Resp {
    s.post(
        LITE_REGISTER_DEVICE_PATH,
        json!({"device_id": s.device_id, "public_key": tamma_brain_core::util::b64e(s.device.verifying_key().as_bytes())}),
    )
}

fn start_body() -> serde_json::Value {
    json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2"})
}

#[test]
fn a_paid_seat_that_chooses_lite_runs_on_lite() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    for tier in [
        SeatTier::Free,
        SeatTier::Pro,
        SeatTier::Team,
        SeatTier::Enterprise,
    ] {
        let s = Seat::with_tier(
            &t,
            k,
            "tenant-choice",
            &format!("seat-{tier:?}"),
            tier,
            true,
        );
        let r = register_on_lite(&s);
        assert_eq!(r.status, 201, "{tier:?} register: {}", r.body);
        let r = s.post(LITE_START_PATH, start_body());
        assert_eq!(r.status, 200, "{tier:?} start: {}", r.body);
        // The rest of the run uses the ordinary paths.
        let mut run = Cursor::from_start(&r);
        let (kind, r) = run.step(&s, receipt(&["plan"]));
        assert_eq!(kind, "execute", "{tier:?}: {}", r.body);
    }
}

#[test]
fn the_choice_is_bound_by_the_proof() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-choice", "seat-bound", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&s).status, 201);
    // A proof made for the ordinary start path does not open the Lite path.
    let mut req = s.request("/v1/workflows/start", &start_body());
    req.path = LITE_START_PATH.into();
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 401, "{}", r.body);
    // Nor the other way round.
    let mut req = s.request(LITE_START_PATH, &start_body());
    req.path = "/v1/workflows/start".into();
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 401, "{}", r.body);
}

#[test]
fn a_seat_without_tamma_ai_cannot_choose_lite() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-choice", "seat-off", SeatTier::Pro, false);
    let r = register_on_lite(&s);
    assert_eq!(r.status, 403, "{}", r.body);
}

fn revoke(s: &Seat<'_>, device_id: &str) -> Resp {
    s.post("/v1/devices/revoke", json!({"device_id": device_id}))
}

/// Device `a` exists only on the full Brain (never registered on Lite);
/// device `b` chose Lite. The router sends every revoke to both engines.
#[test]
fn a_revoke_signed_by_a_full_brain_device_reaches_lite() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let b = Seat::with_tier(&t, k, "tenant-rev", "seat-1", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&b).status, 201);
    let a = b.other_device(k, "dev-full-brain-only");

    let r = revoke(&a, &b.device_id);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["revoked"], true, "{}", r.body);
    let r = b.post(LITE_START_PATH, start_body());
    assert_eq!(
        r.status, 401,
        "revoked device still starts on Lite: {}",
        r.body
    );
}

#[test]
fn a_device_revoked_elsewhere_cannot_enrol_on_lite() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let owner = Seat::with_tier(&t, k, "tenant-rev", "seat-2", SeatTier::Pro, true);
    let x = owner.other_device(k, "dev-x");
    // Revoked by another full-Brain device before it ever reached Lite.
    let r = revoke(&owner, &x.device_id);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["revoked"], false, "{}", r.body);
    let r = register_on_lite(&x);
    assert_eq!(r.status, 403, "revoked device enrolled on Lite: {}", r.body);
    // The tombstone does not stop the seat's other devices from enrolling.
    let r = register_on_lite(&owner);
    assert_eq!(r.status, 201, "{}", r.body);
}

#[test]
fn an_unbound_proof_from_an_unknown_device_is_refused() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let b = Seat::with_tier(&t, k, "tenant-rev", "seat-3", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&b).status, 201);
    let a = b.other_device(k, "dev-elsewhere");
    // A proof made for another path does not revoke.
    let mut req = a.request(LITE_START_PATH, &json!({"device_id": b.device_id}));
    req.path = "/v1/devices/revoke".into();
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 401, "{}", r.body);
    // A proof for another bearer does not either.
    let mut req = a.request("/v1/devices/revoke", &json!({"device_id": b.device_id}));
    req.headers[0].1 = format!("Bearer {}", b.bearer);
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(b.post(LITE_START_PATH, start_body()).status, 200);
}

#[test]
fn lite_header_optional_max_turns_omits_limit_and_old_clients_must_update() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-cap", "seat-cap", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&s).status, 201);

    // Plain v1 body (no `protocol_version`, no `capabilities`) + headers as sent by Desktop:
    let plain_body = json!({"workflow_id": "sample-main", "issue": issue()});
    let mut req = s.request_as_old_client(LITE_START_PATH, &plain_body);
    req.headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    req.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into(),
    ));
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 200, "{}", r.body);
    let calls = r.body["directive"]["exact_calls"]
        .as_array()
        .expect("calls");
    assert!(
        calls.iter().all(|c| c.get("max_turns").is_none()),
        "header-advertised optional_max_turns on Lite must omit max_turns: {}",
        r.body
    );

    // Without the capability in a header or the body, a client older than
    // Tamma Desktop 0.1.67 is told to update; no limit is filled in for it.
    let mut req_old = s.request_as_old_client(LITE_START_PATH, &plain_body);
    req_old
        .headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    let r_old = to_resp(t.send(req_old));
    assert_eq!(r_old.status, 426, "{}", r_old.body);
    assert_eq!(
        r_old.body["code"], "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        r_old.body
    );
    assert!(
        r_old.body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("optional_max_turns"),
        "{}",
        r_old.body
    );

    // Header tokens Lite does not negotiate (unknown, overlong, body-only) are ignored, not 400.
    for (hdr, omits) in [
        ("unknown_capability_far_over_limit_of_32_characters", false),
        ("file_issue", false),
        ("acceptance", false),
        ("optional_max_turns,acceptance", true),
    ] {
        let mut req = s.request_as_old_client(LITE_START_PATH, &plain_body);
        req.headers
            .push(("x-tamma-protocol-version".into(), "v2".into()));
        req.headers.push((
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
            hdr.into(),
        ));
        let resp = to_resp(t.send(req));
        if !omits {
            // Ignored, so the client is an old one.
            assert_eq!(resp.status, 426, "Lite must ignore `{hdr}`: {}", resp.body);
            continue;
        }
        assert_eq!(resp.status, 200, "`{hdr}`: {}", resp.body);
        assert!(
            resp.body["directive"]["exact_calls"][0]
                .get("max_turns")
                .is_none(),
            "`{hdr}`: {}",
            resp.body
        );
    }

    // More than `MAX_CAPABILITIES` known tokens, in one header or across repeated headers, still return 400.
    let too_many_caps = vec!["optional_max_turns"; MAX_CAPABILITIES + 1].join(",");
    let mut over = s.request_as_old_client(LITE_START_PATH, &plain_body);
    over.headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    over.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        too_many_caps,
    ));
    assert_eq!(to_resp(t.send(over)).status, 400);

    // Each header alone is within the cap; together they are over it.
    let nine_valid = vec!["optional_max_turns"; MAX_CAPABILITIES / 2 + 1].join(",");
    let mut rep_over = s.request_as_old_client(LITE_START_PATH, &plain_body);
    rep_over
        .headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    rep_over.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        nine_valid.clone(),
    ));
    rep_over.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        nine_valid,
    ));
    let rep_over_resp = to_resp(t.send(rep_over));
    assert_eq!(
        rep_over_resp.status, 400,
        "Lite must reject repeated capability headers exceeding total token cap: {}",
        rep_over_resp.body
    );
}

/// A run an older client started (its token says no `optional_max_turns`)
/// is not moved on, but can still be read and cancelled.
#[test]
fn a_run_from_an_old_client_is_refused_but_can_be_cancelled() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-old", "seat-old", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&s).status, 201);
    let r = s.post(LITE_START_PATH, start_body());
    assert_eq!(r.status, 200, "{}", r.body);
    let codec = t.fixture.settings.token_codec().expect("codec");
    let token = r.body["run_token"].as_str().expect("token");
    let mut claims = codec.open(token, t.now()).expect("open");
    assert!(claims.optional_max_turns);
    claims.optional_max_turns = false;
    let old = codec.seal(&claims).expect("seal");
    let next = s.post(
        "/v1/workflows/next-step",
        json!({"run_token": old, "step_seq": r.body["directive"]["step_seq"],
            "stage_id": r.body["directive"]["stage_id"], "receipt": receipt(&["plan"])}),
    );
    assert_eq!(next.status, 426, "{}", next.body);
    assert_eq!(next.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    let events = s.post("/v1/workflows/events", json!({"run_token": old}));
    assert_eq!(events.status, 200, "{}", events.body);
    let cancel = s.post("/v1/workflows/cancel", json!({"run_token": old}));
    assert_eq!(cancel.status, 200, "{}", cancel.body);
}

/// The refusal comes before the start replay cache: an old client retrying
/// a start that was answered is told to update, not handed the answer.
#[test]
fn an_old_client_start_is_refused_before_any_replay() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-old", "seat-replay", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&s).status, 201);
    for path in ["/v1/workflows/start", LITE_START_PATH] {
        let body = json!({"workflow_id": "sample-main", "issue": issue(),
            "protocol_version": "v2", "client_request_id": format!("cid{}", path.len()),
            "capabilities": ["optional_max_turns"]});
        let first = to_resp(t.send(s.request_as_old_client(path, &body)));
        assert_eq!(
            first.status, 200,
            "body-only capability on {path}: {}",
            first.body
        );
        let mut old = body.clone();
        old.as_object_mut().expect("object").remove("capabilities");
        let again = to_resp(t.send(s.request_as_old_client(path, &old)));
        assert_eq!(again.status, 426, "{path}: {}", again.body);
        assert!(!again.replay, "{path}");
    }
}
