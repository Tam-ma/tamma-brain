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
//! | `lite/workflows/start`, `lite/devices/register` | Lite, whatever the tier: the caller chose Lite (the DPoP proof binds the path); no fallback |
//! | `GET lite/flows` | Lite: the flow versions it runs |
//! | `devices/revoke` | both at once; see [`pick_revoke`] |
//! | `seats/erase` (admin) | both at once; done only if both erased and the erasure is logged; see [`pick_erase`] and [`erasure_log_entry`] |
//! | `DELETE /v2/github/installations` | Hetzner, then the erasure log; see [`settle_disconnect`] |
//! | other `/v2/github/*`, `/v2/events` (Tamma Desktop GitHub App) | Hetzner, streamed untouched; see [`is_github_app`] |
//! | anything else | Hetzner |
//!
//! **Fail open.** The router must never be the reason a request fails. If its
//! own logic errors, or Lite is unreachable or answers 5xx for a request sent
//! there by seat tier, the request goes to Hetzner as it would without the
//! router, and the failure is logged. The one exception is a request carrying
//! a Lite run token: only Lite can open it, so if Lite is down the caller gets
//! a clear `503 CELL.UNAVAILABLE` (see [`after_lite`]). A seat erase never
//! fails open either: any router error answers `503` (see [`on_router_error`]).
//!
//! **Erasure log.** Every erase both engines confirmed is recorded in the
//! Workers KV namespace bound as [`ERASURE_LOG_BINDING`] (opaque ids and a
//! time, kept 30 days; see `tamma_brain_protocol::erasure_log`) before the
//! router answers `2xx`. A backup restore replays it, so an erased seat stays
//! erased (`docs/BACKUPS.md`). If the write fails, or the binding is missing,
//! the router answers `503` and the caller retries the idempotent erase, which
//! writes the entry again: a `2xx` always means the erasure is logged.
//!
//! Beta accounts are issued `pro`, so they stay on Hetzner (full Elsa) until
//! the beta ends and they are issued their real tier.
#![forbid(unsafe_code)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use tamma_brain_protocol::{
    erasure_log, FLOW_RELAY_PREFIX, LITE_CONTINUE_PATH, LITE_FLOWS_PATH, LITE_REGISTER_DEVICE_PATH,
    LITE_START_PATH, LITE_WORKFLOW_CATALOG_PATH,
};

#[cfg(target_arch = "wasm32")]
mod worker_main;

/// Lite seals run tokens with key ids 128–255; Hetzner uses 0–127.
pub const LITE_MIN_TOKEN_KID: u8 = 128;
/// Admin seat erasure (account deletion). Sent to both backends.
pub const ERASE_PATH: &str = "/v1/seats/erase";
/// The DPoP proof header (`tamma_brain_protocol::DPOP_HEADER`). A revoke
/// without it is the admin bearer.
pub const DPOP_HEADER: &str = "x-tamma-dpop";
/// Bodies above this are refused by the router with 413, as both backends
/// would (they cap at 256 KiB), without reading them. [`max_body`] has the
/// two paths with more.
pub const MAX_ROUTED_BODY: usize = 256 * 1024;

/// The biggest body the router takes for a path: the limit the Full gateway
/// has for it.
pub fn max_body(path: &str) -> usize {
    match path {
        "/v1/runs/start" | "/v1/runs/report" => tamma_brain_protocol::limits::MAX_RUN_MESSAGE_BYTES,
        _ => MAX_ROUTED_BODY,
    }
}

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
    /// The caller chose Lite by path ([`LITE_START_PATH`],
    /// [`LITE_REGISTER_DEVICE_PATH`]): Lite only.
    Lite,
    /// Send to both backends.
    Both,
    /// A GitHub disconnect: Hetzner alone, then the erasure log.
    Disconnect,
}

/// `DELETE` here disconnects GitHub.
pub const DISCONNECT_PATH: &str = tamma_brain_protocol::github::PATH_INSTALLATIONS;

/// The body when a GitHub disconnect could not be recorded.
pub const DISCONNECT_INCOMPLETE_BODY: &str = r#"{"code":"CELL.UNAVAILABLE","message":"the disconnect is not recorded yet; retry","retry_after_ms":5000}"#;

/// Settle a disconnect Hetzner answered with a 2xx and `body`: record it with
/// `write(key, ttl_seconds)`, so a restore can repeat it, and return the
/// answer with `logged` set. `None` means answer `503`
/// ([`DISCONNECT_INCOMPLETE_BODY`]); the caller sends the idempotent
/// disconnect again.
pub async fn settle_disconnect<W, Fut>(body: &[u8], now_ms: u64, write: W) -> Option<String>
where
    W: FnOnce(String, u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), ()>>,
{
    let mut r: tamma_brain_protocol::github::DisconnectResponse =
        serde_json::from_slice(body).ok()?;
    // To the end of the minute, so a client that repeats the call writes one
    // entry a minute. Never earlier: a restore keeps a connection made later.
    let at_ms = now_ms / 60_000 * 60_000 + 59_999;
    let key = erasure_log::entry_key(
        erasure_log::Kind::GitHubDisconnect,
        at_ms,
        &r.tenant_id,
        &r.seat_id,
    )?;
    write(key, erasure_log::RETENTION_S).await.ok()?;
    r.logged = Some(true);
    serde_json::to_string(&r).ok()
}

/// The Tamma Desktop GitHub App's paths (webhook, install, callback,
/// bindings, event queue). The router never parses or logs them: in
/// production they pass through to Hetzner with the body streamed (on the
/// staging hostname the body is re-sent from memory, as for every
/// pass-through). The router's own log lines name only the path, and
/// invocation logs are off in `wrangler.toml`.
pub fn is_github_app(path: &str) -> bool {
    path.starts_with("/v2/github/") || path == "/v2/events"
}

/// The brain flow-store relay (Elsa cells' flows): Lite alone serves it,
/// for every method (it answers 405 to all but GET itself).
pub fn is_flow_relay(path: &str) -> bool {
    path.starts_with(FLOW_RELAY_PREFIX)
}

pub fn need(method: &str, path: &str) -> Need {
    if is_flow_relay(path) {
        return Need::Lite;
    }
    if method == "GET" && matches!(path, LITE_FLOWS_PATH | LITE_WORKFLOW_CATALOG_PATH) {
        return Need::Lite;
    }
    if method == "DELETE" && path == DISCONNECT_PATH {
        return Need::Disconnect;
    }
    if method != "POST" || is_github_app(path) {
        return Need::Nothing;
    }
    match path {
        "/v1/workflows/next-step"
        | "/v1/workflows/respond"
        | "/v1/workflows/events"
        | "/v1/workflows/evaluate"
        | "/v1/workflows/cancel"
        | "/v1/orc/decide" => Need::RunToken,
        "/v1/workflows/start" | "/v1/devices/register" => Need::SeatTier,
        LITE_START_PATH | LITE_CONTINUE_PATH | LITE_REGISTER_DEVICE_PATH => Need::Lite,
        "/v1/devices/revoke" | ERASE_PATH => Need::Both,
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

/// Why a request was sent to Lite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteReason {
    /// It carries a Lite run token (key id 128–255): only Lite can open it.
    LiteToken,
    /// The bearer says `seat_tier: free`; Hetzner can still answer it.
    FreeTier,
    /// The caller chose Lite by path. Hetzner does not serve the path, and a
    /// silent fallback to the full Brain would defeat the choice.
    Chosen,
    /// The flow-store relay: every status Lite sends is its own answer (a
    /// `502` there means "object too large", which a cell must not retry).
    Relay,
}

/// What to do with Lite's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterLite {
    /// Return Lite's answer.
    Serve,
    /// Lite is broken: send the request to Hetzner instead (and log it).
    Hetzner,
    /// Lite is broken and nothing else can serve this request: answer
    /// [`LITE_UNAVAILABLE_BODY`] with 503.
    Unavailable,
}

/// The body sent when a Lite-only request finds Lite down.
pub const LITE_UNAVAILABLE_BODY: &str = r#"{"code":"CELL.UNAVAILABLE","message":"Tamma AI Lite is unavailable; retry","retry_after_ms":5000}"#;

/// Decide on Lite's answer: its status, or `None` if it could not be reached.
///
/// Any answer below 500 is Lite's to give. A 5xx or no answer means Lite is
/// broken: a free-tier request falls back to Hetzner, as without the router.
/// A request with a Lite token cannot, so it gets Lite's own `503` (which
/// carries a retry hint) or the router's.
pub fn after_lite(reason: LiteReason, lite_status: Option<u16>) -> AfterLite {
    match (lite_status, reason) {
        (Some(s), _) if s < 500 => AfterLite::Serve,
        (Some(_), LiteReason::Relay) => AfterLite::Serve,
        (None, LiteReason::Relay) => AfterLite::Unavailable,
        (_, LiteReason::FreeTier) => AfterLite::Hetzner,
        (Some(503), LiteReason::LiteToken) => AfterLite::Serve,
        (_, LiteReason::LiteToken) => AfterLite::Unavailable,
        (Some(503), LiteReason::Chosen) => AfterLite::Serve,
        (_, LiteReason::Chosen) => AfterLite::Unavailable,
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
/// A revoke is a security action, so it is the one place the router does not
/// simply fail open: it never reports a revoke as settled while the engine
/// that may hold the device could not answer. It does not fail one either
/// when Hetzner revoked the device, whatever state Lite is in.
///
/// 1. Hetzner revoked → Hetzner's answer.
/// 2. Hetzner unreachable or 5xx → Lite's answer if Lite revoked, else `503`
///    (retry; revokes are idempotent).
/// 3. Lite unreachable or 5xx → `503`: the device may be on Lite.
/// 4. **Admin** revoke (no DPoP proof): Lite must accept it (2xx), else `503`
///    (an admin key mismatch is logged by the worker). Then a Lite revoke wins,
///    else Hetzner's answer.
/// 5. **Seat** revoke: authenticated by a device that exists on one engine
///    only, so the other legitimately refuses it. A Lite revoke wins, then a
///    Lite 2xx over a Hetzner refusal, then Hetzner's answer.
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
    // A 5xx is no answer: the engine may hold the device and did not act.
    let lite = lite.filter(|l| l.0 < 500);
    let hetzner = hetzner.filter(|h| h.0 < 500);
    let h = match hetzner {
        Some(h) if revoked(h) => return RevokeAnswer::Hetzner,
        Some(h) => h,
        None => {
            return match lite {
                // Lite revoked it, so the device was on Lite.
                Some(l) if revoked(l) => RevokeAnswer::Lite,
                _ => RevokeAnswer::Incomplete,
            };
        }
    };
    let Some(l) = lite else {
        return RevokeAnswer::Incomplete;
    };
    if admin && !ok(l.0) {
        return RevokeAnswer::Incomplete;
    }
    if revoked(l) || (!admin && ok(l.0) && !ok(h.0)) {
        RevokeAnswer::Lite
    } else {
        RevokeAnswer::Hetzner
    }
}

/// Which answer to a seat erase sent to both backends the caller gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseAnswer {
    Hetzner,
    /// At least one engine did not confirm the erase: answer 503 so the
    /// caller retries (an erase is idempotent).
    Incomplete,
}

/// The body sent with [`EraseAnswer::Incomplete`].
pub const ERASE_INCOMPLETE_BODY: &str = r#"{"code":"CELL.UNAVAILABLE","message":"the erasure did not reach every engine; retry","retry_after_ms":5000}"#;

/// Combine the two answers to a seat erase. `None` means the backend could
/// not be reached.
///
/// An erase is reported done only when **both** engines answered 2xx; the
/// caller then gets Hetzner's answer. Hetzner's own 4xx refusal (a bad id or
/// admin credential) stands, as it would without the router, except a
/// timeout (`408`) or rate limit (`429`), which mean "not done yet". Anything
/// else — an engine unreachable, a 5xx, or Lite refusing while Hetzner
/// erased — is `503`, so the caller retries.
pub fn pick_erase(lite: Option<(u16, &[u8])>, hetzner: Option<(u16, &[u8])>) -> EraseAnswer {
    let ok = |s: u16| (200..300).contains(&s);
    let refusal = |s: u16| (400..500).contains(&s) && s != 408 && s != 429;
    match (lite.map(|l| l.0), hetzner.map(|h| h.0)) {
        (_, Some(h)) if refusal(h) => EraseAnswer::Hetzner,
        (Some(l), Some(h)) if ok(l) && ok(h) => EraseAnswer::Hetzner,
        _ => EraseAnswer::Incomplete,
    }
}

/// The Workers KV binding that holds the seat-erasure log.
pub const ERASURE_LOG_BINDING: &str = "ERASURE_LOG";

/// What the erasure log needs for a seat erase the router is about to answer
/// with Hetzner's status (that is, [`EraseAnswer::Hetzner`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EraseLog {
    /// Not an erase: Hetzner refused it (4xx), so there is nothing to log.
    NotNeeded,
    /// Write this key (value `1`, TTL [`erasure_log::RETENTION_S`]) before
    /// answering.
    Write(String),
    /// Both engines erased, but the router cannot name the entry (it could
    /// not read the ids back). Answer `503`: a `2xx` must never leave a gap
    /// in the log.
    Unloggable,
}

/// Decide the erasure-log entry for an erase Hetzner answered with
/// `hetzner_status` (both engines confirmed a `2xx`, see [`pick_erase`]).
/// `body` is the request body (`{tenant_id, seat_id}`); `now_ms` the time of
/// the answer.
pub fn erasure_log_entry(hetzner_status: u16, body: &[u8], now_ms: u64) -> EraseLog {
    if !(200..300).contains(&hetzner_status) {
        return EraseLog::NotNeeded;
    }
    match serde_json::from_slice::<tamma_brain_protocol::EraseSeatRequest>(body) {
        Ok(r) => erasure_log::key(now_ms, &r.tenant_id, &r.seat_id)
            .map_or(EraseLog::Unloggable, EraseLog::Write),
        Err(_) => EraseLog::Unloggable,
    }
}

/// What the router answers to a seat erase sent to both engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseOutcome {
    /// Both engines erased and the erasure is logged: answer `200` with
    /// [`logged_erase_body`] (`{"erased":true,"logged":true}`).
    Logged,
    /// Hetzner refused the request (a 4xx; nothing was erased): pass its
    /// answer on, as without the router.
    Refused,
    /// Answer `503` with [`ERASE_INCOMPLETE_BODY`]: an engine did not confirm
    /// the erase, or the erasure log was not written. The caller retries the
    /// idempotent erase, which writes the log entry again.
    Retry,
}

/// Settle a seat erase: combine the engines' answers ([`pick_erase`]) and,
/// for a completed erase, write the erasure-log entry with `write(key,
/// ttl_seconds)` before reporting it done. `write` is the Workers KV put in
/// the Worker; any `Err` (a failed put, a missing binding) means
/// [`EraseOutcome::Retry`]. `body` is the request body, `now_ms` the time.
pub async fn settle_erase<W, Fut>(
    lite: Option<(u16, &[u8])>,
    hetzner: Option<(u16, &[u8])>,
    body: &[u8],
    now_ms: u64,
    write: W,
) -> EraseOutcome
where
    W: FnOnce(String, u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), ()>>,
{
    let status = match (pick_erase(lite, hetzner), hetzner) {
        (EraseAnswer::Hetzner, Some((s, _))) => s,
        _ => return EraseOutcome::Retry,
    };
    match erasure_log_entry(status, body, now_ms) {
        EraseLog::NotNeeded => EraseOutcome::Refused,
        EraseLog::Unloggable => EraseOutcome::Retry,
        EraseLog::Write(key) => match write(key, erasure_log::RETENTION_S).await {
            Ok(()) => EraseOutcome::Logged,
            Err(()) => EraseOutcome::Retry,
        },
    }
}

/// The router's `200` body for [`EraseOutcome::Logged`]:
/// `{"erased":true,"logged":true}`. Only the router sets `logged`; callers
/// treat an erase as complete only when it is `true`.
pub fn logged_erase_body() -> String {
    serde_json::to_string(&tamma_brain_protocol::EraseSeatResponse {
        erased: true,
        logged: Some(true),
    })
    .unwrap_or_else(|_| r#"{"erased":true,"logged":true}"#.to_string())
}

/// What the router does when its own logic fails (an `Err` while routing,
/// a bad request URL, an unreadable body).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnRouterError {
    /// Fail open: send the request to Hetzner, as without the router.
    Hetzner,
    /// Answer `503` with [`ERASE_INCOMPLETE_BODY`]. A seat erase must reach
    /// both engines; sending it to Hetzner alone could report it done while
    /// Lite still holds the seat.
    RetryErase,
    /// Answer `503` with [`LITE_UNAVAILABLE_BODY`]: the caller chose Lite,
    /// and Hetzner does not serve the path.
    RetryLite,
}

/// The fail-open rule, with two exceptions: a seat erase never falls back
/// to a single backend, so a `2xx` from the router always means both engines
/// erased; and a request that chose Lite by path never falls back to Hetzner.
pub fn on_router_error(path: &str) -> OnRouterError {
    if is_flow_relay(path) {
        return OnRouterError::RetryLite;
    }
    match path {
        ERASE_PATH => OnRouterError::RetryErase,
        LITE_START_PATH
        | LITE_CONTINUE_PATH
        | LITE_REGISTER_DEVICE_PATH
        | LITE_FLOWS_PATH
        | LITE_WORKFLOW_CATALOG_PATH => OnRouterError::RetryLite,
        _ => OnRouterError::Hetzner,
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
    fn a_github_disconnect_is_logged_before_it_is_reported() {
        assert_eq!(need("DELETE", DISCONNECT_PATH), Need::Disconnect);
        assert_eq!(need("GET", DISCONNECT_PATH), Need::Nothing);
        assert_eq!(need("POST", DISCONNECT_PATH), Need::Nothing);
        let body = br#"{"disconnected":true,"tenant_id":"t-1","seat_id":"s:1"}"#;
        let mut wrote = Vec::new();
        let out = block_on(settle_disconnect(body, 42, |k, ttl| {
            wrote.push((k, ttl));
            async { Ok(()) }
        }))
        .expect("logged");
        assert_eq!(
            wrote,
            vec![(
                "github-disconnect/0000000059999/t-1/s:1".to_string(),
                30 * 24 * 3600
            )]
        );
        assert!(out.contains(r#""logged":true"#), "{out}");
        let failed = block_on(settle_disconnect(body, 42, |_, _| async { Err(()) }));
        assert_eq!(failed, None);
        // An answer without usable ids cannot be logged, so it is not done.
        for bad in [
            &b"{}"[..],
            br#"{"disconnected":true,"tenant_id":"a/b","seat_id":"s"}"#,
        ] {
            let r = block_on(settle_disconnect(bad, 42, |_, _| async {
                panic!("nothing to write")
            }));
            assert_eq!(r, None);
        }
        serde_json::from_str::<serde_json::Value>(DISCONNECT_INCOMPLETE_BODY).expect("json");
    }

    #[test]
    fn github_app_paths_pass_through_unread() {
        for (m, p) in [
            ("POST", "/v2/github/webhook"),
            ("GET", "/v2/github/install"),
            ("GET", "/v2/github/callback"),
            ("POST", "/v2/github/bindings"),
            ("DELETE", "/v2/github/bindings"),
            ("GET", "/v2/events"),
        ] {
            assert!(is_github_app(p));
            assert_eq!(need(m, p), Need::Nothing, "{m} {p}");
        }
        assert!(!is_github_app("/v1/workflows/events"));
        assert!(!is_github_app("/v2/eventsx"));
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
    fn only_two_paths_take_more() {
        use tamma_brain_protocol::limits::{MAX_BODY_BYTES, MAX_RUN_MESSAGE_BYTES};
        assert_eq!(MAX_ROUTED_BODY, MAX_BODY_BYTES);
        for path in ["/v1/runs/start", "/v1/runs/report"] {
            assert_eq!(max_body(path), MAX_RUN_MESSAGE_BYTES);
        }
        for path in [
            "/v1/runs/where",
            "/v1/runs/end",
            "/v1/runs/copy",
            "/v1/runs/start/",
            "/v1/workflows/start",
            "/",
        ] {
            assert_eq!(max_body(path), MAX_BODY_BYTES, "{path}");
        }
    }

    #[test]
    fn paths_choose_what_to_read() {
        assert_eq!(need("POST", "/v1/workflows/next-step"), Need::RunToken);
        assert_eq!(need("POST", "/v1/workflows/events"), Need::RunToken);
        assert_eq!(need("POST", "/v1/orc/decide"), Need::RunToken);
        assert_eq!(need("POST", "/v1/workflows/cancel"), Need::RunToken);
        // Active runs live only on the full Brain's cells.
        assert_eq!(need("POST", "/v1/workflows/active"), Need::Nothing);
        assert_eq!(need("POST", "/v1/workflows/open"), Need::Nothing);
        assert_eq!(need("POST", "/v1/workflows/open/cancel"), Need::Nothing);
        assert_eq!(need("POST", "/v1/workflows/start"), Need::SeatTier);
        assert_eq!(need("POST", "/v1/devices/register"), Need::SeatTier);
        assert_eq!(need("POST", LITE_START_PATH), Need::Lite);
        assert_eq!(need("POST", LITE_CONTINUE_PATH), Need::Lite);
        // The full Brain's: no token says where such a run is.
        assert_eq!(need("POST", "/v1/workflows/continue"), Need::Nothing);
        // Runs of `blocks.v1` are only the full Brain's.
        for m in ["start", "report", "where", "end", "copy"] {
            assert_eq!(need("POST", &format!("/v1/runs/{m}")), Need::Nothing, "{m}");
        }
        assert_eq!(need("POST", LITE_REGISTER_DEVICE_PATH), Need::Lite);
        assert_eq!(need("GET", LITE_START_PATH), Need::Nothing);
        assert_eq!(need("GET", LITE_FLOWS_PATH), Need::Lite);
        assert_eq!(need("POST", LITE_FLOWS_PATH), Need::Nothing);
        // The holds relay is gone: Lite serves nothing there.
        assert_eq!(need("GET", "/v1/lite/flows/holds"), Need::Nothing);
        assert_eq!(
            on_router_error("/v1/lite/flows/holds"),
            OnRouterError::Hetzner
        );
        assert_eq!(need("GET", LITE_WORKFLOW_CATALOG_PATH), Need::Lite);
        assert_eq!(need("POST", LITE_WORKFLOW_CATALOG_PATH), Need::Nothing);
        let relay = format!("{FLOW_RELAY_PREFIX}production/index.json");
        for m in ["GET", "PUT", "DELETE", "POST", "HEAD"] {
            assert_eq!(need(m, &relay), Need::Lite, "{m}");
        }
        assert_eq!(need("GET", FLOW_RELAY_PREFIX), Need::Lite);
        assert_eq!(need("GET", "/v1/lite/flow-storeX/a"), Need::Nothing);
        assert_eq!(need("POST", "/v1/lite/workflows/next-step"), Need::Nothing);
        assert_eq!(need("POST", "/v1/devices/revoke"), Need::Both);
        assert_eq!(need("POST", "/v1/seats/erase"), Need::Both);
        assert_eq!(need("GET", "/v1/seats/erase"), Need::Nothing);
        assert_eq!(need("GET", "/healthz"), Need::Nothing);
        assert_eq!(need("POST", "/v1/admin/cells/register"), Need::Nothing);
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
        assert_eq!(seat(Some((200, yes)), None), RevokeAnswer::Lite);
        assert_eq!(seat(Some((200, no)), None), RevokeAnswer::Incomplete);
        // Hetzner 5xx is no answer either.
        assert_eq!(
            seat(Some((200, no)), Some((500, err))),
            RevokeAnswer::Incomplete
        );
        assert_eq!(seat(Some((200, yes)), Some((502, err))), RevokeAnswer::Lite);
        assert_eq!(seat(None, None), RevokeAnswer::Incomplete);
    }

    #[test]
    fn erase_is_done_only_when_both_backends_erased() {
        let yes = br#"{"erased":true}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let boom = br#"internal error"#.as_slice();
        assert_eq!(
            pick_erase(Some((200, yes)), Some((200, yes))),
            EraseAnswer::Hetzner
        );
        // Hetzner's refusal stands whatever Lite said.
        for lite in [None, Some((200, yes)), Some((401, err)), Some((500, boom))] {
            for h in [400, 401, 403, 404] {
                assert_eq!(
                    pick_erase(lite, Some((h, err))),
                    EraseAnswer::Hetzner,
                    "lite={lite:?} hetzner={h}"
                );
            }
        }
        // Anything short of both 2xx must be retried.
        for (lite, het) in [
            (None, Some((200, yes))),
            (Some((500, boom)), Some((200, yes))),
            (Some((503, boom)), Some((200, yes))),
            (Some((401, err)), Some((200, yes))),
            (Some((403, err)), Some((200, yes))),
            (Some((200, yes)), None),
            (Some((200, yes)), Some((500, boom))),
            (Some((200, yes)), Some((503, boom))),
            // A gateway timeout or rate limit is "not done yet", not a refusal.
            (Some((200, yes)), Some((408, boom))),
            (Some((200, yes)), Some((429, boom))),
            (None, None),
        ] {
            assert_eq!(
                pick_erase(lite, het),
                EraseAnswer::Incomplete,
                "lite={lite:?} hetzner={het:?}"
            );
        }
    }

    #[test]
    fn dpop_header_matches_the_protocol() {
        assert_eq!(DPOP_HEADER, tamma_brain_protocol::DPOP_HEADER);
    }

    #[test]
    fn admin_revoke_answers_as_hetzner_would() {
        let yes = br#"{"revoked":true}"#.as_slice();
        let no = br#"{"revoked":false}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let admin = |l, h| pick_revoke(true, l, h);
        let inc = RevokeAnswer::Incomplete;
        assert_eq!(
            admin(Some((200, no)), Some((200, yes))),
            RevokeAnswer::Hetzner
        );
        assert_eq!(admin(Some((200, yes)), Some((200, no))), RevokeAnswer::Lite);
        assert_eq!(
            admin(Some((200, no)), Some((200, no))),
            RevokeAnswer::Hetzner
        );
        // Lite refused the admin (a key mismatch): not settled.
        assert_eq!(admin(Some((401, err)), Some((200, no))), inc);
        // ...unless Hetzner revoked it.
        assert_eq!(
            admin(Some((401, err)), Some((200, yes))),
            RevokeAnswer::Hetzner
        );
        // Hetzner's own refusal stands, as without the router.
        assert_eq!(
            admin(Some((200, no)), Some((401, err))),
            RevokeAnswer::Hetzner
        );
        assert_eq!(
            admin(Some((200, yes)), Some((500, err))),
            RevokeAnswer::Lite
        );
        assert_eq!(admin(Some((200, yes)), None), RevokeAnswer::Lite);
        assert_eq!(admin(Some((200, no)), None), inc);
        assert_eq!(admin(Some((200, no)), Some((500, err))), inc);
    }

    #[test]
    fn broken_lite_never_fails_a_revoke_hetzner_did() {
        let yes = br#"{"revoked":true}"#.as_slice();
        let no = br#"{"revoked":false}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let boom = br#"internal error"#.as_slice();
        for admin in [false, true] {
            for lite in [
                None,
                Some((500, boom)),
                Some((502, boom)),
                Some((503, boom)),
            ] {
                assert_eq!(
                    pick_revoke(admin, lite, Some((200, yes))),
                    RevokeAnswer::Hetzner,
                    "admin={admin} lite={lite:?}"
                );
                // Hetzner did not revoke: the device may be on the broken
                // Lite, so the caller must retry rather than be told "done".
                for h in [(200, no), (401, err)] {
                    assert_eq!(
                        pick_revoke(admin, lite, Some(h)),
                        RevokeAnswer::Incomplete,
                        "admin={admin} lite={lite:?} hetzner={}",
                        h.0
                    );
                }
            }
        }
    }

    #[test]
    fn broken_lite_falls_back_to_hetzner_unless_lite_only() {
        use AfterLite::*;
        use LiteReason::*;
        for s in [200, 201, 400, 401, 403, 409, 410, 426, 429] {
            assert_eq!(after_lite(FreeTier, Some(s)), Serve);
            assert_eq!(after_lite(LiteToken, Some(s)), Serve);
        }
        for s in [None, Some(500), Some(502), Some(503), Some(504)] {
            assert_eq!(after_lite(FreeTier, s), Hetzner, "{s:?}");
        }
        assert_eq!(after_lite(LiteToken, Some(503)), Serve);
        for s in [None, Some(500), Some(502), Some(504)] {
            assert_eq!(after_lite(LiteToken, s), Unavailable, "{s:?}");
        }
    }

    #[test]
    fn completed_erases_are_logged_and_refusals_are_not() {
        let body = br#"{"tenant_id":"t-1","seat_id":"s:1"}"#;
        assert_eq!(
            erasure_log_entry(200, body, 1_700_000_000_123),
            EraseLog::Write("erase/1700000000123/t-1/s:1".into())
        );
        assert_eq!(
            erasure_log_entry(204, body, 5),
            EraseLog::Write("erase/0000000000005/t-1/s:1".into())
        );
        // Hetzner's refusal is passed through: nothing was erased.
        for s in [400, 401, 403, 404, 413] {
            assert_eq!(erasure_log_entry(s, body, 1), EraseLog::NotNeeded, "{s}");
        }
    }

    #[test]
    fn an_erase_the_router_cannot_log_is_never_reported_done() {
        // Both engines said 2xx, but the ids cannot be read back or would
        // not make a key: the caller must retry, never get a 2xx.
        for body in [
            &b""[..],
            b"not json",
            b"{}",
            br#"{"tenant_id":"t"}"#,
            br#"{"tenant_id":"t/x","seat_id":"s"}"#,
            br#"{"tenant_id":"","seat_id":"s"}"#,
        ] {
            assert_eq!(
                erasure_log_entry(200, body, 1),
                EraseLog::Unloggable,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        assert_eq!(
            erasure_log_entry(200, br#"{"tenant_id":"t","seat_id":"s"}"#, 10u64.pow(13)),
            EraseLog::Unloggable
        );
    }

    /// Run a future that never waits (the fake log writers below).
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        use std::{
            sync::Arc,
            task::{Context, Poll, Wake, Waker},
        };
        struct Noop;
        impl Wake for Noop {
            fn wake(self: Arc<Self>) {}
        }
        let waker = Waker::from(Arc::new(Noop));
        let mut cx = Context::from_waker(&waker);
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the fake writer never waits"),
        }
    }

    const ERASE_BODY: &[u8] = br#"{"tenant_id":"t-1","seat_id":"s-1"}"#;

    /// Settle an erase with a fake log; returns the outcome and every write.
    fn settle(
        lite: Option<(u16, &[u8])>,
        hetzner: Option<(u16, &[u8])>,
        log_ok: bool,
    ) -> (EraseOutcome, Vec<(String, u64)>) {
        settle_body(lite, hetzner, ERASE_BODY, log_ok)
    }

    fn settle_body(
        lite: Option<(u16, &[u8])>,
        hetzner: Option<(u16, &[u8])>,
        body: &[u8],
        log_ok: bool,
    ) -> (EraseOutcome, Vec<(String, u64)>) {
        let writes = std::cell::RefCell::new(Vec::new());
        let out = block_on(settle_erase(lite, hetzner, body, 42, |k, ttl| {
            writes.borrow_mut().push((k, ttl));
            async move {
                if log_ok {
                    Ok(())
                } else {
                    Err(())
                }
            }
        }));
        (out, writes.into_inner())
    }

    #[test]
    fn a_completed_erase_is_answered_only_after_it_is_logged() {
        let yes = br#"{"erased":true}"#.as_slice();
        let (out, writes) = settle(Some((200, yes)), Some((200, yes)), true);
        assert_eq!(out, EraseOutcome::Logged);
        assert_eq!(
            writes,
            vec![("erase/0000000000042/t-1/s-1".to_string(), 30 * 24 * 3600)]
        );
    }

    #[test]
    fn a_logged_erase_says_so_and_the_engines_never_do() {
        let v: serde_json::Value = serde_json::from_str(&logged_erase_body()).expect("json body");
        assert_eq!(v, serde_json::json!({"erased": true, "logged": true}));
        // The engines' answer (no `logged`) serializes without the field.
        let engine = tamma_brain_protocol::EraseSeatResponse {
            erased: true,
            logged: None,
        };
        assert_eq!(
            serde_json::to_value(&engine).expect("json"),
            serde_json::json!({"erased": true})
        );
        // And an engine answer still parses (the field is optional).
        let parsed: tamma_brain_protocol::EraseSeatResponse =
            serde_json::from_str(r#"{"erased":true}"#).expect("parse");
        assert_eq!(parsed.logged, None);
    }

    #[test]
    fn an_erase_that_cannot_be_logged_is_retried_without_a_write() {
        let yes = br#"{"erased":true}"#.as_slice();
        // Both engines said 2xx, but the router cannot name the entry.
        for body in [
            &b"not json"[..],
            b"{}",
            br#"{"tenant_id":"t/x","seat_id":"s"}"#,
            br#"{"tenant_id":"t","seat_id":""}"#,
        ] {
            let (out, writes) = settle_body(Some((200, yes)), Some((200, yes)), body, true);
            assert_eq!(
                (out, writes.len()),
                (EraseOutcome::Retry, 0),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn a_failed_log_write_turns_a_completed_erase_into_a_retry() {
        let yes = br#"{"erased":true}"#.as_slice();
        let (out, writes) = settle(Some((200, yes)), Some((200, yes)), false);
        assert_eq!(out, EraseOutcome::Retry);
        assert_eq!(writes.len(), 1, "the write was attempted");
        // The retry erases again (idempotent) and writes the same entry.
        let (again, writes) = settle(Some((200, yes)), Some((200, yes)), true);
        assert_eq!(again, EraseOutcome::Logged);
        assert_eq!(writes.len(), 1);
    }

    #[test]
    fn nothing_is_logged_unless_both_engines_erased() {
        let yes = br#"{"erased":true}"#.as_slice();
        let err = br#"{"code":"unauthorized"}"#.as_slice();
        let boom = br#"internal error"#.as_slice();
        // Hetzner refused: its answer stands, nothing was erased or logged.
        let (out, writes) = settle(Some((200, yes)), Some((401, err)), false);
        assert_eq!((out, writes.len()), (EraseOutcome::Refused, 0));
        // An engine did not confirm: retry, and no entry for a partial erase.
        for (l, h) in [
            (None, Some((200, yes))),
            (Some((500, boom)), Some((200, yes))),
            (Some((200, yes)), None),
            (Some((200, yes)), Some((503, boom))),
        ] {
            let (out, writes) = settle(l, h, true);
            assert_eq!((out, writes.len()), (EraseOutcome::Retry, 0), "{l:?} {h:?}");
        }
    }

    #[test]
    fn the_log_binding_is_configured_in_every_environment() {
        let toml = include_str!("../wrangler.toml");
        let n = toml.matches(r#"binding = "ERASURE_LOG""#).count();
        assert_eq!(ERASURE_LOG_BINDING, "ERASURE_LOG");
        // Production and staging (KV bindings are not inherited by envs).
        assert_eq!(n, 2, "ERASURE_LOG bindings in wrangler.toml");
    }

    #[test]
    fn router_errors_never_send_an_erase_to_one_backend() {
        assert_eq!(on_router_error(ERASE_PATH), OnRouterError::RetryErase);
        for p in [
            "/v1/devices/revoke",
            "/v1/workflows/start",
            "/v1/workflows/next-step",
            "/v1/seats/erase/",
            "/health",
        ] {
            assert_eq!(on_router_error(p), OnRouterError::Hetzner, "{p}");
        }
    }

    #[test]
    fn a_chosen_lite_request_never_falls_back_to_hetzner() {
        assert_eq!(after_lite(LiteReason::Chosen, Some(200)), AfterLite::Serve);
        assert_eq!(after_lite(LiteReason::Chosen, Some(401)), AfterLite::Serve);
        assert_eq!(after_lite(LiteReason::Chosen, Some(429)), AfterLite::Serve);
        assert_eq!(after_lite(LiteReason::Chosen, Some(503)), AfterLite::Serve);
        assert_eq!(
            after_lite(LiteReason::Chosen, Some(500)),
            AfterLite::Unavailable
        );
        assert_eq!(after_lite(LiteReason::Chosen, None), AfterLite::Unavailable);
        assert_eq!(on_router_error(LITE_START_PATH), OnRouterError::RetryLite);
        assert_eq!(
            on_router_error(LITE_CONTINUE_PATH),
            OnRouterError::RetryLite
        );
        assert_eq!(on_router_error(LITE_FLOWS_PATH), OnRouterError::RetryLite);
        assert_eq!(
            on_router_error(LITE_WORKFLOW_CATALOG_PATH),
            OnRouterError::RetryLite
        );
        assert_eq!(
            on_router_error(&format!("{FLOW_RELAY_PREFIX}production/index.json")),
            OnRouterError::RetryLite
        );
        // The relay's answers are all Lite's own; only no answer is the router's.
        for s in [200, 401, 404, 502, 503] {
            assert_eq!(
                after_lite(LiteReason::Relay, Some(s)),
                AfterLite::Serve,
                "{s}"
            );
        }
        assert_eq!(after_lite(LiteReason::Relay, None), AfterLite::Unavailable);
        assert_eq!(
            on_router_error(LITE_REGISTER_DEVICE_PATH),
            OnRouterError::RetryLite
        );
        assert_eq!(
            on_router_error("/v1/workflows/start"),
            OnRouterError::Hetzner
        );
    }
}
