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
    let run = laptop.start("issue-to-pr").await;
    assert_eq!(run.status, StatusCode::OK);
    let cur = Cursor::from_start(&run);

    let r = desktop
        .post(REVOKE, json!({"device_id": "dev-laptop"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["revoked"], true);

    // Immediately: no new requests, no resuming its runs, no revoking back.
    let r = laptop.start("issue-to-pr").await;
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
    assert_eq!(desktop.start("issue-to-pr").await.status, StatusCode::OK);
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
        desktop.start("issue-to-pr").await.status,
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
    assert_eq!(bob.start("issue-to-pr").await.status, StatusCode::OK);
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
        victim.start("issue-to-pr").await.status,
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
async fn pack_backend_pins_pool_on_start() {
    let h = Harness::new();
    let desktop = h.client_on("tenant-p", "seat-1", CellPool::Desktop).await;
    let saas = desktop.on_surface(CellPool::Saas);
    let r = desktop.start("issue-to-pr").await;
    assert_eq!(r.status, StatusCode::OK);
    let mut cur = Cursor::from_start(&r);
    let x = saas
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(x.status, StatusCode::FORBIDDEN);
    assert_eq!(x.body["code"], "CELL.POOL_MISMATCH");
    // Children inherit the pool: a SaaS run's children are SaaS-only.
    let sr = saas.start("issue-to-pr").await;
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
