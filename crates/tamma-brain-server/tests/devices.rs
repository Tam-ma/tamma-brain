//! Device revocation and pool pinning on the default (pack) backend.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::json;
use tamma_brain_core::{auth::client, store::AuditKind, util::b64e};
use tamma_brain_protocol::{CellPool, SeatTier};

const REVOKE: &str = "/v1/devices/revoke";

/// Enrol a second device for `c`'s seat, approved by `c`'s device.
async fn second_device<'a>(c: &Client<'a>, device_id: &str) -> Client<'a> {
    let path = "/v1/devices/register";
    let laptop = SigningKey::generate(&mut OsRng);
    let proof = client::dpop_proof(&laptop, device_id, "POST", path, &c.bearer, c.h.now());
    let approval = client::dpop_authorizer_proof(
        &c.device,
        &c.device_id,
        "POST",
        path,
        &c.bearer,
        c.h.now(),
        device_id,
        &laptop.verifying_key(),
    );
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header("content-type", "application/json")
        .header(tamma_brain_protocol::DPOP_HEADER, proof)
        .header(tamma_brain_protocol::DPOP_AUTHORIZER_HEADER, approval)
        .body(axum::body::Body::from(
            json!({
                "device_id": device_id,
                "public_key": b64e(laptop.verifying_key().as_bytes()),
            })
            .to_string(),
        ))
        .expect("req");
    let r = c.h.send(req).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    Client {
        h: c.h,
        bearer: c.bearer.clone(),
        device: laptop,
        device_id: device_id.to_string(),
    }
}

#[tokio::test]
async fn revoked_device_is_rejected_on_its_very_next_request() {
    let h = Harness::new();
    let desktop = h.client("tenant-r", "seat-1").await;
    let laptop = second_device(&desktop, "dev-laptop").await;
    // Laptop works and has an in-flight run.
    let run = laptop.start("sample-main").await;
    assert_eq!(run.status, StatusCode::OK);
    let cur = Cursor::from_start(&run);

    let r = desktop
        .post(REVOKE, json!({"device_id": "dev-laptop"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["revoked"], true);

    // Immediately: no new requests, no resuming its runs, no revoking back.
    let r = laptop.start("sample-main").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = laptop
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = laptop
        .post(REVOKE, json!({"device_id": desktop.device_id}))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // A revoked device id can never be re-enrolled.
    assert_ne!(laptop.register().await.status, StatusCode::CREATED);

    // The remaining device is unaffected; repeat revocation is a no-op.
    assert_eq!(desktop.start("sample-main").await.status, StatusCode::OK);
    let r = desktop
        .post(REVOKE, json!({"device_id": "dev-laptop"}))
        .await;
    assert_eq!(r.body["revoked"], false);
    // Self-revocation (sign-out) works and is immediate too.
    let r = desktop
        .post(REVOKE, json!({"device_id": desktop.device_id}))
        .await;
    assert_eq!(r.body["revoked"], true);
    assert_eq!(
        desktop.start("sample-main").await.status,
        StatusCode::UNAUTHORIZED
    );

    let text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(text.contains("tamma_brain_devices_revoked_total 2"));
    // Write-behind audit flushes every 250 ms.
    let mut revocations = 0;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        revocations = h
            .audit
            .events()
            .iter()
            .filter(|e| e.kind == AuditKind::DeviceRevoked)
            .count();
        if revocations >= 2 {
            break;
        }
    }
    assert_eq!(revocations, 2);
}

#[tokio::test]
async fn cross_seat_revocation_is_rejected() {
    let h = Harness::new();
    let alice = h.client("tenant-a", "seat-alice").await;
    let bob = h.client("tenant-a", "seat-bob").await;
    let mallory = h.client("tenant-m", "seat-mallory").await;

    // Naming another seat explicitly: forbidden.
    for (tenant, seat) in [("tenant-a", "seat-bob"), ("tenant-m", "seat-alice")] {
        let r = alice
            .post(
                REVOKE,
                json!({"device_id": bob.device_id, "tenant_id": tenant, "seat_id": seat}),
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{tenant}/{seat}");
    }
    // Naming only the device id: scoped to the caller's seat, so nothing
    // happens to the other seat's device.
    for attacker in [&alice, &mallory] {
        let r = attacker
            .post(REVOKE, json!({"device_id": bob.device_id}))
            .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.body["revoked"], false);
    }
    assert_eq!(bob.start("sample-main").await.status, StatusCode::OK);
    // Explicitly naming one's own seat is fine.
    let r = alice
        .post(
            REVOKE,
            json!({"device_id": "dev-none", "tenant_id": "tenant-a", "seat_id": "seat-alice"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn revocation_requires_paid_seat_with_dpop_or_admin() {
    let h = Harness::new();
    let victim = h.client("tenant-v", "seat-1").await;

    // Bearer alone (no DPoP) is not enough.
    let r = victim
        .raw_post(REVOKE, json!({"device_id": victim.device_id}), None)
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Free seats are refused by the entitlement gate.
    let free = h.unregistered("tenant-v", "seat-1", SeatTier::Free, true);
    let r = free
        .post(REVOKE, json!({"device_id": victim.device_id}))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["code"], "ENTITLEMENT.TAMMA_AI_REQUIRED");

    // Admin (lost-only-device recovery) must name the seat.
    let r = h
        .admin(
            Method::POST,
            REVOKE,
            Some(json!({"device_id": victim.device_id})),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = h
        .admin(
            Method::POST,
            REVOKE,
            Some(json!({"device_id": victim.device_id, "tenant_id": "tenant-v", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["revoked"], true);
    assert_eq!(
        victim.start("sample-main").await.status,
        StatusCode::UNAUTHORIZED
    );
    // Losing the only device does not let a bearer thief bootstrap a new one.
    let thief = h.unregistered("tenant-v", "seat-1", SeatTier::Pro, true);
    let mut thief = thief;
    thief.device_id = "dev-thief".into();
    assert_eq!(thief.register().await.status, StatusCode::UNAUTHORIZED);
    // Malformed ids are rejected.
    let r = h
        .admin(
            Method::POST,
            REVOKE,
            Some(json!({"device_id": "../x", "tenant_id": "tenant-v", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_run_is_pinned_to_its_pool_on_start() {
    let h = Harness::new();
    let desktop = h.client_on("tenant-p", "seat-1", CellPool::Desktop).await;
    let saas = desktop.on_surface(CellPool::Saas);
    let r = desktop.start("sample-main").await;
    assert_eq!(r.status, StatusCode::OK);
    let mut cur = Cursor::from_start(&r);
    let x = saas
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(x.status, StatusCode::FORBIDDEN);
    assert_eq!(x.body["code"], "CELL.POOL_MISMATCH");
    // Children inherit the pool: a SaaS run's children are SaaS-only.
    let sr = saas.start("sample-main").await;
    assert_eq!(sr.status, StatusCode::OK);
    let sx = desktop
        .next(
            &sr.body["run_token"],
            1,
            sr.body["directive"]["stage_id"].as_str().expect("stage"),
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(sx.body["code"], "CELL.POOL_MISMATCH");
    // Owner surface continues normally.
    assert_eq!(cur.step(&desktop, receipt(&["plan"])).await.0, "execute");
}

const ERASE: &str = "/v1/seats/erase";

#[tokio::test]
async fn admin_erase_removes_every_device_and_none_can_come_back() {
    let h = Harness::new();
    let desktop = h.client("tenant-e", "seat-1").await;
    let laptop = second_device(&desktop, "dev-laptop").await;
    let neighbour = h.client("tenant-e", "seat-2").await;
    let run = laptop.start("sample-main").await;
    assert_eq!(run.status, StatusCode::OK);
    let cur = Cursor::from_start(&run);

    let r = h
        .admin(
            Method::POST,
            ERASE,
            Some(json!({"tenant_id": "tenant-e", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Exactly this: the gateway never claims `logged` (only the router can).
    assert_eq!(r.body, json!({"erased": true}));
    assert!(r.body.get("logged").is_none());

    // Both devices are gone at once, and their runs cannot be resumed.
    for c in [&desktop, &laptop] {
        assert_eq!(
            c.start("sample-main").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let r = laptop
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // A still-valid bearer cannot re-enrol an erased device or enrol a new
    // one.
    assert_eq!(desktop.register().await.status, StatusCode::FORBIDDEN);
    let mut fresh = h.unregistered("tenant-e", "seat-1", SeatTier::Pro, true);
    fresh.device_id = "dev-new".into();
    let r = fresh.register().await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    // Another seat of the same tenant is untouched.
    assert_eq!(neighbour.start("sample-main").await.status, StatusCode::OK);

    // Repeating, or erasing a seat never seen, is a success.
    for seat in ["seat-1", "seat-never"] {
        let r = h
            .admin(
                Method::POST,
                ERASE,
                Some(json!({"tenant_id": "tenant-e", "seat_id": seat})),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{seat}: {}", r.body);
        assert_eq!(r.body["erased"], true);
    }

    let text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(text.contains("tamma_brain_seats_erased_total 3"), "{text}");
    let mut erased = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        erased = h
            .audit
            .events()
            .into_iter()
            .filter(|e| e.kind == AuditKind::SeatErased)
            .collect();
        if erased.len() >= 3 {
            break;
        }
    }
    assert_eq!(erased.len(), 3);
    // The erasure event records that an erase happened, not whose.
    for e in &erased {
        assert_eq!((e.tenant_id.as_str(), e.seat_id.as_str()), ("", ""));
    }
    assert_eq!(erased[0].detail, "seat_erased");
}

#[tokio::test]
async fn erased_seat_state_is_purged_after_the_grace_period() {
    let h = Harness::new();
    let c = h.client("tenant-g", "seat-1").await;
    let r = h
        .admin(
            Method::POST,
            ERASE,
            Some(json!({"tenant_id": "tenant-g", "seat_id": "seat-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    h.advance(tamma_brain_core::auth::SEAT_ERASE_GRACE_MS);
    assert_eq!(h.state.auth.devices.purge_erased(h.now()), 1);
    // The seat is unknown now: a new account with a fresh bearer may enrol.
    let mut again = h.unregistered("tenant-g", "seat-1", SeatTier::Pro, true);
    again.device_id = c.device_id.clone();
    assert_eq!(again.register().await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn seat_erase_is_admin_only_and_validates_ids() {
    let h = Harness::new();
    let victim = h.client("tenant-x", "seat-1").await;
    let body = json!({"tenant_id": "tenant-x", "seat_id": "seat-1"});

    // A seat bearer, even with its device's DPoP proof, is refused.
    let r = victim.post(ERASE, body.clone()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    let r = victim.raw_post(ERASE, body.clone(), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(victim.start("sample-main").await.status, StatusCode::OK);

    // Malformed ids are a 400; missing ids and unknown fields are refused
    // by the JSON extractor.
    for bad in [
        json!({"tenant_id": "tenant-x", "seat_id": "../seat-1"}),
        json!({"tenant_id": "a b", "seat_id": "seat-1"}),
        json!({"tenant_id": "", "seat_id": "seat-1"}),
    ] {
        let r = h.admin(Method::POST, ERASE, Some(bad.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    for bad in [
        json!({"tenant_id": "tenant-x"}),
        json!({"tenant_id": "tenant-x", "seat_id": "seat-1", "device_id": "d"}),
    ] {
        let r = h.admin(Method::POST, ERASE, Some(bad.clone())).await;
        assert!(r.status.is_client_error(), "{bad}: {}", r.status);
    }
    assert_eq!(victim.start("sample-main").await.status, StatusCode::OK);
}
