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
//! | `devices/revoke` | both; revoked if either revoked |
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
/// Bodies above this are never buffered for routing (both backends cap at 256 KiB).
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

/// Combine the two answers to a revoke sent to both backends: a `200` that
/// revoked something wins, then any `200`, then Hetzner's answer.
pub fn pick_revoke(lite: (u16, &[u8]), hetzner: (u16, &[u8])) -> Target {
    let revoked = |(status, body): (u16, &[u8])| {
        status == 200
            && serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .is_some_and(|v| v["revoked"] == true)
    };
    if revoked(hetzner) {
        Target::Hetzner
    } else if revoked(lite) || (lite.0 == 200 && hetzner.0 != 200) {
        Target::Lite
    } else {
        Target::Hetzner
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
        assert_eq!(pick_revoke((200, yes), (200, no)), Target::Lite);
        assert_eq!(pick_revoke((200, no), (200, yes)), Target::Hetzner);
        assert_eq!(pick_revoke((401, err), (200, no)), Target::Hetzner);
        assert_eq!(pick_revoke((200, no), (401, err)), Target::Lite);
        assert_eq!(pick_revoke((401, err), (403, err)), Target::Hetzner);
    }
}
