//! Authentication, entitlement, token and abuse-resistance behaviour.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::json;
use tamma_brain_core::{
    auth::{client, DpopClaims},
    limits::{AnomalyConfig, RateConfig},
    util::{b64d, b64e, sha256},
};
use tamma_brain_protocol::SeatTier;

#[tokio::test]
async fn free_and_disabled_seats_get_entitlement_error_before_any_work() {
    // Tiny rate limit: if the entitlement gate ran *after* rate limiting,
    // these requests would start returning 429.
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 1,
            per_second: 0.001,
        },
        ..Options::default()
    });
    for (tier, enabled) in [
        (SeatTier::Free, true),
        (SeatTier::Free, false),
        (SeatTier::Pro, false),
    ] {
        let c = h.unregistered("tenant-f", "seat-f", tier, enabled);
        for path in [
            "/v1/workflows/start",
            "/v1/workflows/next-step",
            "/v1/workflows/respond",
            "/v1/workflows/evaluate",
            "/v1/orc/decide",
        ] {
            for _ in 0..3 {
                let r = c.post(path, json!({})).await;
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
                assert_eq!(r.body["code"], "ENTITLEMENT.TAMMA_AI_REQUIRED");
            }
        }
        assert_eq!(c.register().await.status, StatusCode::FORBIDDEN);
    }
    let text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(text.contains("tamma_brain_rate_limited_total 0"));
    assert!(text.contains("tamma_brain_runs_started_total 0"));
    // Paid tiers pass the gate.
    for tier in [SeatTier::Pro, SeatTier::Team, SeatTier::Enterprise] {
        let c = h.unregistered(
            "tenant-p",
            &format!("seat-{tier:?}").to_lowercase(),
            tier,
            true,
        );
        assert_eq!(c.register().await.status, StatusCode::CREATED);
    }
}

#[tokio::test]
async fn bearer_and_dpop_are_required_and_bound() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let path = "/v1/workflows/start";
    let body = json!({"workflow_id": "sample-main", "issue": issue()});

    // No bearer.
    let r = h
        .send(
            axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("req"),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.body["code"], "unauthorized");

    // Forged bearer (signed by an unknown issuer).
    let rogue = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    let mut forged = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    forged.bearer = client::mint_seat_jwt(
        &rogue,
        "test-kid",
        &tamma_brain_core::auth::SeatClaims {
            iss: "tamma-id".into(),
            aud: "tamma-brain".into(),
            sub: "seat-1".into(),
            tid: "tenant-a".into(),
            exp: h.now() / 1000 + 600,
            iat: h.now() / 1000,
            nbf: None,
            seat_tier: SeatTier::Enterprise,
            tamma_ai_enabled: true,
            cnf: None,
            surface: Default::default(),
            test_seat: false,
        },
    );
    assert_eq!(
        forged.post(path, body.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Missing DPoP proof.
    assert_eq!(
        c.raw_post(path, body.clone(), None).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Proof for another path / method.
    let wrong = c.proof("POST", "/v1/orc/decide");
    assert_eq!(
        c.raw_post(path, body.clone(), Some(wrong)).await.status,
        StatusCode::UNAUTHORIZED
    );
    let wrong = c.proof("GET", path);
    assert_eq!(
        c.raw_post(path, body.clone(), Some(wrong)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Stale proof (> 60 s skew).
    let old = client::dpop_proof(
        &c.device,
        &c.device_id,
        "POST",
        path,
        &c.bearer,
        h.now() - 61_000,
    );
    assert_eq!(
        c.raw_post(path, body.clone(), Some(old)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Proof signed by an unregistered key for a registered device id.
    let imposter = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    let p = client::dpop_proof(&imposter, &c.device_id, "POST", path, &c.bearer, h.now());
    assert_eq!(
        c.raw_post(path, body.clone(), Some(p)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Valid proof works once; replaying the same jti is rejected.
    let p = c.proof("POST", path);
    assert_eq!(
        c.raw_post(path, body.clone(), Some(p.clone())).await.status,
        StatusCode::OK
    );
    let r = c.raw_post(path, body.clone(), Some(p)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["code"], "replay_detected");

    // Tampered proof payload (jti swapped, signature kept).
    let p = c.proof("POST", path);
    let (payload, sig) = p.split_once('.').expect("proof");
    let mut claims: DpopClaims =
        serde_json::from_slice(&b64d(payload).expect("b64")).expect("json");
    claims.jti = "f".repeat(32);
    let tampered = format!(
        "{}.{sig}",
        b64e(&serde_json::to_vec(&claims).expect("json"))
    );
    assert_eq!(
        c.raw_post(path, body, Some(tampered)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn device_registration_hijack_is_rejected() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    // Same seat, same device id, different key.
    let mut attacker = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    attacker.device_id = c.device_id.clone();
    let r = attacker.register().await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // Re-registering the same key is idempotent.
    assert_eq!(c.register().await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn stolen_bearer_cannot_enrol_a_new_device_without_authorization() {
    let h = Harness::new();
    let owner = h.client("tenant-a", "seat-1").await;
    // Attacker has the bearer but not the owner's device key.
    let mut attacker = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    attacker.bearer = owner.bearer.clone();
    attacker.device_id = "evil".into();
    let r = attacker.register().await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // So the stolen bearer is useless for workflow calls.
    assert_eq!(
        attacker.start("sample-main").await.status,
        StatusCode::UNAUTHORIZED
    );

    // The owner can approve a second device of their own.
    let mut laptop = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    laptop.bearer = owner.bearer.clone();
    laptop.device_id = "laptop".into();
    let path = "/v1/devices/register";
    let body = json!({
        "device_id": "laptop",
        "public_key": b64e(laptop.device.verifying_key().as_bytes()),
    });
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {}", owner.bearer))
        .header(
            tamma_brain_protocol::DPOP_HEADER,
            laptop.proof("POST", path),
        )
        .header(
            tamma_brain_protocol::DPOP_AUTHORIZER_HEADER,
            client::dpop_authorizer_proof(
                &owner.device,
                &owner.device_id,
                "POST",
                path,
                &owner.bearer,
                h.now(),
                "laptop",
                &laptop.device.verifying_key(),
            ),
        )
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .expect("req");
    assert_eq!(h.send(req).await.status, StatusCode::CREATED);
    assert_eq!(laptop.start("sample-main").await.status, StatusCode::OK);
}

#[tokio::test]
async fn run_tokens_reject_tamper_cross_seat_and_expiry() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("sample-main").await;
    let cur = Cursor::from_start(&s);
    let sealed = cur.run_token.as_str().expect("token").to_string();

    // Bit-flipped token.
    let mut raw = b64d(&sealed[3..]).expect("b64");
    let mid = raw.len() / 2;
    raw[mid] ^= 0x40;
    let tampered = json!(format!("v1.{}", b64e(&raw)));
    let r = c
        .next(&tampered, cur.step_seq, &cur.stage, receipt(&["summary"]))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.body["code"], "invalid_run_token");

    // The token is opaque: no internal state is visible.
    let bytes = b64d(&sealed[3..]).expect("b64");
    for inner in [cur.stage.as_bytes(), b"sample-main"] {
        assert!(!bytes.windows(inner.len()).any(|w| w == inner));
    }

    // Another seat (even in the same tenant) cannot use it.
    let other = h.client("tenant-a", "seat-2").await;
    let r = other
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // After an hour, an expired login is still refused (`401 unauthorized`),
    // while a refreshed bearer on the same registered device may still advance
    // the open cell step.
    h.advance(3600 * 1000 + 1);
    let r = c
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.body["code"], "unauthorized");

    let fresh = h.bearer_for("tenant-a", "seat-1", SeatTier::Pro, true);
    let mut c2 = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    c2.bearer = fresh;
    c2.device = c.device.clone();
    c2.device_id = c.device_id.clone();
    let r = c2
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn body_limit_is_enforced() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let huge = "x".repeat(300 * 1024);
    let r = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "sample-main", "issue": {"title": huge}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.body["code"], "payload_too_large");
    // Oversized fields inside the limit are rejected by validation.
    let r = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "sample-main", "issue": {"title": "x".repeat(300)}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn rate_limit_returns_429_with_retry_after() {
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 5,
            per_second: 1.0,
        },
        ..Options::default()
    });
    let c = h.client("tenant-a", "seat-1").await; // consumes 1
    let mut limited = None;
    for _ in 0..10 {
        let r = c.start("sample-main").await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r);
            break;
        }
    }
    let r = limited.expect("rate limited");
    assert_eq!(r.body["code"], "rate_limited");
    assert!(r.body["retry_after_ms"].as_u64().expect("ms") > 0);
    assert!(r.headers.contains_key("retry-after"));
    // Other seats are unaffected.
    let other = h.client("tenant-a", "seat-2").await;
    assert_eq!(other.start("sample-main").await.status, StatusCode::OK);
    // Refill.
    h.advance(5_000);
    let fresh = h.bearer_for("tenant-a", "seat-1", SeatTier::Pro, true);
    let mut c2 = h.unregistered("tenant-a", "seat-1", SeatTier::Pro, true);
    c2.bearer = fresh;
    c2.device = c.device.clone();
    c2.device_id = c.device_id.clone();
    assert_eq!(c2.start("sample-main").await.status, StatusCode::OK);
}

#[tokio::test]
async fn anomaly_detector_blocks_token_fuzzing_and_dummy_runs() {
    let h = Harness::with(Options {
        anomaly: AnomalyConfig {
            max_invalid_tokens: 3,
            max_run_starts: 4,
            ..AnomalyConfig::default()
        },
        ..Options::default()
    });
    // Token fuzzing.
    let c = h.client("tenant-a", "seat-1").await;
    let mut codes = Vec::new();
    for i in 0..6 {
        let bogus = json!(format!("v1.{}", b64e(&sha256(&[&[i as u8]]))));
        let r = c.next(&bogus, 1, "outline", receipt(&[])).await;
        codes.push(r.status);
    }
    assert_eq!(codes[0], StatusCode::UNAUTHORIZED);
    assert!(codes.contains(&StatusCode::TOO_MANY_REQUESTS));
    // While blocked, even valid requests are refused.
    let r = c.start("sample-main").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers.contains_key("retry-after"));

    // Dummy-run harvesting on a different seat.
    let d = h.client("tenant-a", "seat-2").await;
    let mut statuses = Vec::new();
    for _ in 0..6 {
        statuses.push(d.start("sample-main").await.status);
    }
    assert_eq!(statuses[..4], [StatusCode::OK; 4]);
    assert_eq!(statuses[4], StatusCode::TOO_MANY_REQUESTS);

    let text = String::from_utf8(h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(!text.contains("tamma_brain_anomaly_blocked_total 0"));
}

#[tokio::test]
async fn admin_api_requires_admin_credential() {
    let h = Harness::new();
    // No credential.
    let r = h.get("/v1/admin/packs").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // A valid *seat* bearer is not an admin credential.
    let seat = h.bearer_for("tenant-a", "seat-1", SeatTier::Enterprise, true);
    let r = h
        .send(
            axum::http::Request::builder()
                .uri("/v1/admin/packs")
                .header("authorization", format!("Bearer {seat}"))
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = h
        .admin(axum::http::Method::GET, "/v1/admin/packs", None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    // The cells have the flows. The admin site still asks for this list.
    assert_eq!(r.body["packs"], json!([]));
}
