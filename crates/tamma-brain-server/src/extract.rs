//! Request extractors: JSON with envelope errors, seat + device authentication
//! and admin authentication.
//!
//! Seat authentication order is deliberate and cheapest-first:
//! 1. bearer signature (cached after first sight),
//! 2. **entitlement gate** — Free / non-Tamma-AI seats are rejected here,
//!    before any rate-limit, anomaly or engine work (only the messages of
//!    [`crate::blocks`] refuse them later, see [`RunAuthed`]),
//! 3. anomaly block + token-bucket rate limit (plus the stricter test-seat
//!    bucket for an owner-made test seat),
//! 4. device-bound DPoP proof (one Ed25519 verify + replay cache insert).

use axum::{
    body::Bytes,
    extract::{FromRequest, FromRequestParts, Request},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        request::Parts,
        StatusCode,
    },
    Json,
};
use serde::de::DeserializeOwned;
use tamma_brain_core::{
    auth::{bearer_from_header, seat_key, AuthContext, SeatClaims},
    limits::Signal,
    util::{ct_eq, sha256},
    CoreError,
};
use tamma_brain_protocol::{refuse_duplicate_keys, CellPool, ErrorCode, DPOP_HEADER};

use crate::{error::ApiError, state::AppState};

/// `Json<T>` whose rejections use the `BrainError` envelope. A body that
/// names an object key twice, at any depth, is refused (`400`,
/// `duplicate_key`): a map or `Value` would keep the last one silently.
pub struct WireJson<T>(pub T);

/// `Content-Type: application/json` or `application/*+json`, as `Json` takes.
pub(crate) fn is_json(req: &Request) -> bool {
    let Some(ct) = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = ct.split(';').next().unwrap_or_default().trim();
    let Some((ty, sub)) = essence.split_once('/') else {
        return false;
    };
    ty.eq_ignore_ascii_case("application")
        && (sub.eq_ignore_ascii_case("json") || sub.to_ascii_lowercase().ends_with("+json"))
}

impl<S, T> FromRequest<S> for WireJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = wire_bytes(req, state).await?;
        decode_wire(&bytes).map(WireJson)
    }
}

/// The body of a [`WireJson`], unread.
pub(crate) async fn wire_bytes<S: Send + Sync>(req: Request, state: &S) -> Result<Bytes, ApiError> {
    if !is_json(&req) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "Expected request with `Content-Type: application/json`",
        ));
    }
    Bytes::from_request(req, state).await.map_err(|r| {
        if r.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::PayloadTooLarge,
                "request body too large",
            )
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                r.body_text(),
            )
        }
    })
}

/// A body as a [`WireJson`] reads it.
pub(crate) fn decode_wire<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    refuse_duplicate_keys(bytes)
        .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, m))?;
    // A receipt value outside a closed set gets the cell's code, as the
    // cell's own refusal reaches the client; anything else keeps the
    // parser's message.
    let Json(v) =
        Json::<T>::from_bytes(bytes).map_err(
            |r| match tamma_brain_protocol::malformed_receipt_code(bytes) {
                Some(code) => ApiError::from(CoreError::BadRequest(code.into())),
                None => ApiError::from(r),
            },
        )?;
    let unread = tamma_brain_protocol::unread_receipt_fields(bytes);
    if !unread.is_empty() {
        tracing::warn!(
            fields = unread.join(","),
            "receipt contains unrecognized fields"
        );
    }
    Ok(v)
}

fn header_str<'a>(parts: &'a Parts, name: &str) -> Option<&'a str> {
    parts.headers.get(name).and_then(|v| v.to_str().ok())
}

/// Seat bearer verified + entitlement + rate limit (no device proof yet).
pub struct SeatGate {
    pub claims: SeatClaims,
    pub bearer: String,
}

impl SeatGate {
    fn run(st: &AppState, parts: &Parts) -> Result<Self, ApiError> {
        Self::check(st, parts, true)
    }

    /// `paid_only`: a seat without the entitlement is refused here.
    fn check(st: &AppState, parts: &Parts, paid_only: bool) -> Result<Self, ApiError> {
        let now = st.now();
        let bearer = bearer_from_header(header_str(parts, AUTHORIZATION.as_str()))
            .inspect_err(|_| st.metrics.auth_failure())?;
        let claims = st
            .auth
            .verify_seat(bearer, now)
            .inspect_err(|_| st.metrics.auth_failure())?;
        // Entitlement before any further compute.
        if paid_only {
            claims
                .require_tamma_ai()
                .inspect_err(|_| st.metrics.entitlement_denied())?;
        }
        let key = seat_key(&claims.tid, &claims.sub);
        if let Err(ms) = st.anomaly.check(&key, now) {
            st.metrics.anomaly_blocked();
            return Err(ApiError::rate_limited(ms));
        }
        if let Err(ms) = st.limiter.check(&key, now) {
            st.metrics.rate_limited();
            return Err(ApiError::rate_limited(ms));
        }
        // An owner-made test seat (benchmarks) also draws from its own,
        // much smaller bucket.
        if claims.test_seat {
            if let Err(ms) = st.test_seat_limiter.check(&key, now) {
                st.metrics.test_seat_rate_limited();
                return Err(ApiError::rate_limited(ms));
            }
        }
        Ok(Self {
            claims,
            bearer: bearer.to_string(),
        })
    }
}

impl FromRequestParts<AppState> for SeatGate {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        Self::run(st, parts)
    }
}

/// Fully authenticated seat + registered device, together with the seat
/// bearer's expiry (`bearer_exp_ms`) so routes that may wait for a closed pool
/// can re-check authorization after an actual wait without consuming a second
/// rate-limit token or DPoP proof.
pub struct WaitAuthed {
    pub ctx: AuthContext,
    pub bearer_exp_ms: u64,
}

impl FromRequestParts<AppState> for WaitAuthed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        Self::run(st, parts)
    }
}

impl WaitAuthed {
    fn run(st: &AppState, parts: &Parts) -> Result<Self, ApiError> {
        Self::with(st, parts, &SeatGate::run(st, parts)?)
    }

    /// For a Desktop seat that is signed in: whether it has the entitlement.
    /// It proves nothing else and counts nothing.
    pub(crate) fn desktop_paid(st: &AppState, parts: &Parts) -> Option<bool> {
        bearer_from_header(header_str(parts, AUTHORIZATION.as_str()))
            .and_then(|bearer| st.auth.verify_seat(bearer, st.now()))
            .ok()
            .filter(|c| c.surface == CellPool::Desktop)
            .map(|c| c.has_tamma_ai())
    }

    /// `paid_only`: as every [`WaitAuthed`]. Without it a seat passes that
    /// has no entitlement.
    pub(crate) fn check(st: &AppState, parts: &Parts, paid_only: bool) -> Result<Self, ApiError> {
        Self::with(st, parts, &SeatGate::check(st, parts, paid_only)?)
    }

    fn with(st: &AppState, parts: &Parts, gate: &SeatGate) -> Result<Self, ApiError> {
        let now = st.now();
        let proof = header_str(parts, DPOP_HEADER);
        match st.auth.verify_device(
            &gate.claims,
            &gate.bearer,
            proof,
            parts.method.as_str(),
            parts.uri.path(),
            now,
        ) {
            Ok(ctx) => Ok(WaitAuthed {
                ctx,
                bearer_exp_ms: gate.claims.exp.saturating_mul(1000),
            }),
            Err(e) => {
                st.metrics.auth_failure();
                let key = seat_key(&gate.claims.tid, &gate.claims.sub);
                if let Err(ms) = st.anomaly.record(&key, Signal::AuthFailure, now) {
                    st.metrics.anomaly_blocked();
                    return Err(ApiError::rate_limited(ms));
                }
                Err(e.into())
            }
        }
    }
}

/// A [`WaitAuthed`] for the messages of [`crate::blocks`], also without the
/// entitlement: a run can be looked at and ended after the subscription has
/// ended. `paid` says whether there is one; the handler refuses what needs it.
pub struct RunAuthed {
    pub auth: WaitAuthed,
    pub paid: bool,
}

impl FromRequestParts<AppState> for RunAuthed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let gate = SeatGate::check(st, parts, false)?;
        Ok(Self {
            auth: WaitAuthed::with(st, parts, &gate)?,
            paid: gate.claims.has_tamma_ai(),
        })
    }
}

/// Fully authenticated seat + registered device.
pub struct Authed(pub AuthContext);

impl FromRequestParts<AppState> for Authed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        Self::run(st, parts)
    }
}

impl Authed {
    fn run(st: &AppState, parts: &Parts) -> Result<Self, ApiError> {
        WaitAuthed::run(st, parts).map(|a| Authed(a.ctx))
    }
}

/// Caller of `POST /v1/devices/revoke`: the admin bearer, or a fully
/// authenticated seat (bearer + DPoP from one of its *active* devices).
pub enum RevokeCaller {
    Admin,
    Seat(AuthContext),
}

impl FromRequestParts<AppState> for RevokeCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        if let (Some(expected), Ok(presented)) = (
            st.admin_token_sha256,
            bearer_from_header(header_str(parts, AUTHORIZATION.as_str())),
        ) {
            if ct_eq(&sha256(&[presented.as_bytes()]), &expected) {
                return Ok(RevokeCaller::Admin);
            }
        }
        Authed::run(st, parts).map(|Authed(ctx)| RevokeCaller::Seat(ctx))
    }
}

/// Admin bearer (separate credential from seats; compared by SHA-256 digest
/// in constant time).
pub struct Admin;

impl FromRequestParts<AppState> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let Some(expected) = st.admin_token_sha256 else {
            return Err(CoreError::NotFound("route".into()).into());
        };
        let presented = bearer_from_header(header_str(parts, AUTHORIZATION.as_str()))
            .inspect_err(|_| st.metrics.auth_failure())?;
        if !ct_eq(&sha256(&[presented.as_bytes()]), &expected) {
            st.metrics.auth_failure();
            return Err(CoreError::Unauthorized("invalid admin credential").into());
        }
        Ok(Admin)
    }
}
