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
