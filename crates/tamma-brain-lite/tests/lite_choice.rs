//! A paid seat chooses Lite by path (`/v1/lite/...`). The DPoP proof binds
//! the path, so the choice is signed by the device key.

mod common;

use common::*;
use serde_json::json;
use tamma_brain_protocol::{SeatTier, LITE_REGISTER_DEVICE_PATH, LITE_START_PATH};

fn register_on_lite(s: &Seat<'_>) -> Resp {
    s.post(
        LITE_REGISTER_DEVICE_PATH,
        json!({"device_id": s.device_id, "public_key": tamma_brain_core::util::b64e(s.device.verifying_key().as_bytes())}),
    )
}

fn start_body() -> serde_json::Value {
    json!({"workflow_id": "issue-to-pr", "issue": issue(), "protocol_version": "v2"})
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
fn lite_header_optional_max_turns_omits_limit_on_plain_v1_body() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::with_tier(&t, k, "tenant-cap", "seat-cap", SeatTier::Pro, true);
    assert_eq!(register_on_lite(&s).status, 201);

    // Plain v1 body (no `protocol_version`, no `capabilities`) + headers as sent by Desktop:
    let plain_body = json!({"workflow_id": "issue-to-pr", "issue": issue()});
    let mut req = s.request(LITE_START_PATH, &plain_body);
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

    // Without the capability header or body capability, old Lite client (sending only v2 header)
    // still gets exact pre-change Lite pack budget (issue-to-pr/clarify -> 40):
    let mut req_old = s.request(LITE_START_PATH, &plain_body);
    req_old
        .headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    let r_old = to_resp(t.send(req_old));
    assert_eq!(r_old.status, 200, "{}", r_old.body);
    assert_eq!(r_old.body["directive"]["stage_id"], "clarify");
    assert_eq!(
        r_old.body["directive"]["exact_calls"][0]["max_turns"].as_u64(),
        Some(40),
        "old Lite client on issue-to-pr/clarify must receive pre-change budget (40): {}",
        r_old.body
    );

    // P2: Capability header must be bounded and restricted to header-negotiable capabilities
    // on Lite too (overlong, >16 items, or non-header-negotiable tokens return 400).
    let too_many_caps = vec!["optional_max_turns"; 17].join(",");
    for bad_hdr in [
        "unknown_capability_far_over_limit_of_32_characters",
        "file_issue",
        "acceptance",
        "optional_max_turns,acceptance",
        too_many_caps.as_str(),
    ] {
        let mut bad_req = s.request(LITE_START_PATH, &plain_body);
        bad_req
            .headers
            .push(("x-tamma-protocol-version".into(), "v2".into()));
        bad_req.headers.push((
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
            bad_hdr.into(),
        ));
        let bad_resp = to_resp(t.send(bad_req));
        assert_eq!(
            bad_resp.status, 400,
            "Lite must reject bad capability header `{bad_hdr}` with 400: {}",
            bad_resp.body
        );
    }

    // R5-P2: Repeated `x-tamma-client-capabilities` headers on Lite must ALL be validated
    // together (e.g. valid `optional_max_turns` then `acceptance`, or >16 tokens split across
    // multiple headers, must return 400).
    let mut rep_bad = s.request(LITE_START_PATH, &plain_body);
    rep_bad
        .headers
        .push(("x-tamma-protocol-version".into(), "v2".into()));
    rep_bad.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        "optional_max_turns".into(),
    ));
    rep_bad.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        "acceptance".into(),
    ));
    let rep_bad_resp = to_resp(t.send(rep_bad));
    assert_eq!(
        rep_bad_resp.status, 400,
        "Lite must reject repeated capability headers with disallowed 2nd header: {}",
        rep_bad_resp.body
    );

    let nine_valid = ["optional_max_turns"; 9].join(",");
    let mut rep_over = s.request(LITE_START_PATH, &plain_body);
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
