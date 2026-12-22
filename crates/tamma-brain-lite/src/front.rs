//! The stateless front: pick the seat whose storage serves a request.
//!
//! The front verifies the seat bearer (so junk never creates storage) and
//! returns the seat key `tenant/seat`, which names the seat's Durable Object.
//! The seat service verifies everything again; the front only routes.

use tamma_brain_core::{
    auth::{bearer_from_header, seat_key, SeatVerifier},
    util::{ct_eq, is_valid_id, sha256},
    CoreError,
};
use tamma_brain_protocol::{limits::MAX_BODY_BYTES, EraseSeatRequest, RevokeDeviceRequest};

use crate::{
    http::{LiteRequest, LiteResponse},
    settings::LiteSettings,
};

/// An admin body as `T`, refused as the seat service refuses it: a key
/// named twice, at any depth, is `duplicate_key`.
fn read_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, LiteResponse> {
    tamma_brain_protocol::refuse_duplicate_keys(body)
        .map_err(|m| LiteResponse::bad_request(format!("invalid JSON body: {m}")))?;
    serde_json::from_slice(body).map_err(|_| LiteResponse::bad_request("invalid JSON body"))
}

pub struct Front {
    seats: SeatVerifier,
    admin_token_sha256: Option<[u8; 32]>,
}

impl Front {
    pub fn new(settings: &LiteSettings) -> Self {
        Self {
            seats: SeatVerifier::new(
                settings.seat_issuer.clone(),
                settings.seat_audience.clone(),
                settings.seat_keys.clone(),
            ),
            admin_token_sha256: settings.admin_token_sha256,
        }
    }

    /// The seat key for `req`, or the response to send instead.
    pub fn seat_for(&self, req: &LiteRequest, now_ms: u64) -> Result<String, LiteResponse> {
        if req.body.len() > MAX_BODY_BYTES {
            return Err(LiteResponse::payload_too_large());
        }
        let bearer = bearer_from_header(req.header("authorization"))?;
        if req.path == crate::seat::ERASE_PATH {
            // Admin only: a seat bearer never reaches a seat's storage here.
            let Some(expected) = self.admin_token_sha256 else {
                return Err(CoreError::NotFound("route".into()).into());
            };
            if !ct_eq(&sha256(&[bearer.as_bytes()]), &expected) {
                return Err(CoreError::Unauthorized("invalid admin credential").into());
            }
            let body: EraseSeatRequest = read_body(&req.body)?;
            if !is_valid_id(&body.tenant_id) || !is_valid_id(&body.seat_id) {
                return Err(LiteResponse::bad_request("invalid tenant_id or seat_id"));
            }
            return Ok(seat_key(&body.tenant_id, &body.seat_id));
        }
        if req.path == "/v1/devices/revoke" {
            if let Some(expected) = self.admin_token_sha256 {
                if ct_eq(&sha256(&[bearer.as_bytes()]), &expected) {
                    let body: RevokeDeviceRequest = read_body(&req.body)?;
                    return match (body.tenant_id, body.seat_id) {
                        (Some(t), Some(s)) if is_valid_id(&t) && is_valid_id(&s) => {
                            Ok(seat_key(&t, &s))
                        }
                        _ => Err(LiteResponse::bad_request(
                            "admin revocation requires tenant_id and seat_id",
                        )),
                    };
                }
            }
        }
        let claims = self.seats.verify(bearer, now_ms)?;
        if !claims.tamma_ai_enabled {
            return Err(CoreError::EntitlementRequired.into());
        }
        if !is_valid_id(&claims.tid) || !is_valid_id(&claims.sub) {
            return Err(CoreError::Unauthorized("invalid bearer").into());
        }
        Ok(seat_key(&claims.tid, &claims.sub))
    }
}
