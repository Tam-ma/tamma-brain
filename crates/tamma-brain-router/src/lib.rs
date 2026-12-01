//! Edge router for `brain.tamma.dev`.
//!
//! The router holds no keys and verifies nothing: each backend verifies every
//! request itself. It only decides where a request goes, and it diverts only
//! what it positively identifies as Lite. Everything else passes through to
//! the Hetzner gateway untouched, so removing the router's route restores the
//! old behaviour.
//!
//! | Request | Rule |
//! |---|---|
//! | `next-step`, `respond`, `events`, `evaluate`, `orc/decide` | `run_token` key id 128–255 → Lite |
//! | `start`, `devices/register` | seat JWT `seat_tier == "free"` (read, not verified) → Lite |
//! | `devices/revoke` | both at once; an admin revoke must succeed on both, a seat revoke on either |
//! | anything else | Hetzner |
//!
//! Beta accounts are issued `pro`, so they stay on Hetzner (full Elsa) until
//! the beta ends and they are issued their real tier.
#![forbid(unsafe_code)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

#[cfg(target_arch = "wasm32")]
mod worker_main;

/// Lite seals run tokens with key ids 128–255; Hetzner uses 0–127.
pub const LITE_MIN_TOKEN_KID: u8 = 128;
/// The DPoP proof header (`tamma_brain_protocol::DPOP_HEADER`). A revoke
/// without it is the admin bearer.
pub const DPOP_HEADER: &str = "x-tamma-dpop";
/// Bodies above this are refused by the router with 413, as both backends
/// would (they cap at 256 KiB), without reading them.
pub const MAX_ROUTED_BODY: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Lite,
    Hetzner,
    Both,
}

/// What the router needs to read from a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Route on the path alone.
    Nothing,
    /// Read `run_token` from the JSON body.
    RunToken,
    /// Read `seat_tier` from the bearer.
    SeatTier,
    /// Send to both backends.
    Both,
}

pub fn need(method: &str, path: &str) -> Need {
    if method != "POST" {
        return Need::Nothing;
    }
    match path {
        "/v1/workflows/next-step"
        | "/v1/workflows/respond"
        | "/v1/workflows/events"
        | "/v1/workflows/evaluate"
        | "/v1/orc/decide" => Need::RunToken,
        "/v1/workflows/start" | "/v1/devices/register" => Need::SeatTier,
        "/v1/devices/revoke" => Need::Both,
        _ => Need::Nothing,
    }
}

/// Key id of a run token (`v1.` + base64url(kid ‖ nonce ‖ ciphertext)).
pub fn token_kid(token: &str) -> Option<u8> {
    let rest = token.strip_prefix("v1.")?;
    // Decoding 4 characters yields the first 3 bytes.
    let head = rest.get(..4)?;
    URL_SAFE_NO_PAD.decode(head).ok()?.first().copied()
}

/// Route by the body's `run_token`.
pub fn route_by_token(body: &[u8]) -> Target {
    #[derive(serde::Deserialize)]
    struct Body {
        run_token: String,
    }
    match serde_json::from_slice::<Body>(body)
        .ok()
        .and_then(|b| token_kid(&b.run_token))
    {
        Some(kid) if kid >= LITE_MIN_TOKEN_KID => Target::Lite,
        _ => Target::Hetzner,
    }
}

/// `seat_tier` claim of a bearer, read without verifying it.
pub fn bearer_tier(authorization: Option<&str>) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Claims {
        #[serde(default)]
        seat_tier: Option<String>,
    }
    let v = authorization?;
    let (scheme, jwt) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") && !scheme.eq_ignore_ascii_case("dpop") {
        return None;
    }
    let payload = jwt.trim().split('.').nth(1)?;
    if payload.len() > 8 * 1024 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<Claims>(&bytes).ok()?.seat_tier
}

/// Route by the bearer's tier. Only an explicit `free` goes to Lite; a
/// missing or unreadable tier stays on Hetzner.
pub fn route_by_tier(authorization: Option<&str>) -> Target {
    match bearer_tier(authorization).as_deref() {
        Some("free") => Target::Lite,
        _ => Target::Hetzner,
    }
}

/// Which answer to a revoke sent to both backends the caller gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeAnswer {
    Lite,
    Hetzner,
    /// The revoke may not have reached every backend: answer 503 so the
    /// caller retries (a revoke is idempotent).
    Incomplete,
}

/// The body sent with a 413 for an oversized routed request.
pub const PAYLOAD_TOO_LARGE_BODY: &str =
    r#"{"code":"payload_too_large","message":"request body too large"}"#;

/// The body sent with [`RevokeAnswer::Incomplete`].
pub const REVOKE_INCOMPLETE_BODY: &str = r#"{"code":"CELL.UNAVAILABLE","message":"the revocation did not reach every engine; retry","retry_after_ms":5000}"#;

/// Combine the two answers to a revoke sent to both backends. `None` means
/// the backend could not be reached.
///
/// * An **admin** revoke (no DPoP proof) names a seat that may live on
///   either engine, and the sign-in service relies on it, so both must
///   answer 2xx; otherwise the caller is told to retry.
/// * A **seat** revoke is authenticated by a device that exists on one
///   engine only, so the other legitimately refuses it. A `200` that revoked
///   something wins, then any `200`, then Hetzner's answer.
pub fn pick_revoke(
    admin: bool,
    lite: Option<(u16, &[u8])>,
    hetzner: Option<(u16, &[u8])>,
) -> RevokeAnswer {
    let ok = |s: u16| (200..300).contains(&s);
    let revoked = |(status, body): (u16, &[u8])| {
        ok(status)
            && serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .is_some_and(|v| v["revoked"] == true)
    };
    let (l, h) = match (lite, hetzner) {
        (Some(l), Some(h)) => (l, h),
        // One engine unreachable: only a revoke the other one did settles
        // it; anything else may be the engine that holds the device failing.
        (Some(l), None) if !admin && revoked(l) => return RevokeAnswer::Lite,
        (None, Some(h)) if !admin && revoked(h) => return RevokeAnswer::Hetzner,
        _ => return RevokeAnswer::Incomplete,
    };
    if admin && !(ok(l.0) && ok(h.0)) {
        return RevokeAnswer::Incomplete;
    }
    if revoked(h) {
        RevokeAnswer::Hetzner
    } else if revoked(l) || (ok(l.0) && !ok(h.0)) {
        RevokeAnswer::Lite
    } else {
        RevokeAnswer::Hetzner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(kid: u8) -> String {
        let mut raw = vec![kid];
        raw.extend_from_slice(&[0xAB; 40]);
        format!("v1.{}", URL_SAFE_NO_PAD.encode(raw))
    }

    fn bearer(claims: &str) -> String {
        format!(
            "Bearer {}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"EdDSA"}"#),
            URL_SAFE_NO_PAD.encode(claims)
        )
    }

    #[test]
    fn token_kid_decides_lite_or_hetzner() {
        for kid in [0u8, 1, 127] {
            let b = format!(r#"{{"run_token":"{}","step_seq":1}}"#, token(kid));
            assert_eq!(route_by_token(b.as_bytes()), Target::Hetzner, "kid {kid}");
        }
        for kid in [128u8, 200, 255] {
            let b = format!(r#"{{"run_token":"{}"}}"#, token(kid));
            assert_eq!(route_by_token(b.as_bytes()), Target::Lite, "kid {kid}");
        }
        for junk in [
            &b"{}"[..],
            b"not json",
            br#"{"run_token":"v2.AAAA"}"#,
            br#"{"run_token":"v1."}"#,
        ] {
            assert_eq!(route_by_token(junk), Target::Hetzner);
        }
    }

    #[test]
    fn only_free_seats_start_on_lite() {
        assert_eq!(
            route_by_tier(Some(&bearer(
                r#"{"seat_tier":"free","tamma_ai_enabled":true}"#
            ))),
            Target::Lite
        );
        assert_eq!(
            route_by_tier(Some(
                &bearer(r#"{"seat_tier":"free"}"#).replace("Bearer", "DPoP")
            )),
            Target::Lite
        );
        // Beta accounts are issued `pro` and stay on full Elsa.
        for claims in [
            r#"{"seat_tier":"pro"}"#,
            r#"{"seat_tier":"team"}"#,
            r#"{"seat_tier":"enterprise"}"#,
            r#"{}"#,
        ] {
            assert_eq!(
                route_by_tier(Some(&bearer(claims))),
                Target::Hetzner,
                "{claims}"
            );
        }
        for junk in [
            None,
            Some(""),
            Some("Bearer"),
            Some("Basic abc.def.ghi"),
            Some("Bearer a.!!!.c"),
        ] {
            assert_eq!(route_by_tier(junk), Target::Hetzner, "{junk:?}");
        }
    }

    #[test]
    fn paths_choose_what_to_read() {
        assert_eq!(need("POST", "/v1/workflows/next-step"), Need::RunToken);
        assert_eq!(need("POST", "/v1/workflows/events"), Need::RunToken);
        assert_eq!(need("POST", "/v1/orc/decide"), Need::RunToken);
        assert_eq!(need("POST", "/v1/workflows/start"), Need::SeatTier);
        assert_eq!(need("POST", "/v1/devices/register"), Need::SeatTier);
        assert_eq!(need("POST", "/v1/devices/revoke"), Need::Both);
        assert_eq!(need("GET", "/healthz"), Need::Nothing);
        assert_eq!(need("POST", "/v1/admin/packs/publish"), Need::Nothing);
        assert_eq!(need("GET", "/v1/workflows/start"), Need::Nothing);
    }

    #[test]
    fn revoke_reports_revoked_if_either_backend_revoked() {
        let yes = br#"{"revoked":true}"#.as_slice();
        let no = br#"{"revoked":false}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let seat = |l, h| pick_revoke(false, l, h);
        assert_eq!(seat(Some((200, yes)), Some((200, no))), RevokeAnswer::Lite);
        assert_eq!(
            seat(Some((200, no)), Some((200, yes))),
            RevokeAnswer::Hetzner
        );
        assert_eq!(
            seat(Some((401, err)), Some((200, no))),
            RevokeAnswer::Hetzner
        );
        assert_eq!(seat(Some((200, no)), Some((401, err))), RevokeAnswer::Lite);
        assert_eq!(
            seat(Some((401, err)), Some((403, err))),
            RevokeAnswer::Hetzner
        );
        // One engine unreachable: the other one's answer stands.
        assert_eq!(seat(None, Some((200, yes))), RevokeAnswer::Hetzner);
        assert_eq!(seat(Some((200, yes)), None), RevokeAnswer::Lite);
        assert_eq!(seat(None, Some((401, err))), RevokeAnswer::Incomplete);
        assert_eq!(seat(Some((200, no)), None), RevokeAnswer::Incomplete);
        assert_eq!(seat(None, None), RevokeAnswer::Incomplete);
    }

    #[test]
    fn dpop_header_matches_the_protocol() {
        assert_eq!(DPOP_HEADER, tamma_brain_protocol::DPOP_HEADER);
    }

    #[test]
    fn admin_revoke_must_reach_both_engines() {
        let yes = br#"{"revoked":true}"#.as_slice();
        let no = br#"{"revoked":false}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let admin = |l, h| pick_revoke(true, l, h);
        assert_eq!(
            admin(Some((200, no)), Some((200, yes))),
            RevokeAnswer::Hetzner
        );
        assert_eq!(admin(Some((200, yes)), Some((200, no))), RevokeAnswer::Lite);
        // Lite refused the admin (e.g. a missing hash): never a silent success.
        assert_eq!(
            admin(Some((401, err)), Some((200, yes))),
            RevokeAnswer::Incomplete
        );
        assert_eq!(
            admin(Some((200, yes)), Some((500, err))),
            RevokeAnswer::Incomplete
        );
        assert_eq!(admin(None, Some((200, yes))), RevokeAnswer::Incomplete);
        assert_eq!(admin(Some((200, yes)), None), RevokeAnswer::Incomplete);
    }
}
