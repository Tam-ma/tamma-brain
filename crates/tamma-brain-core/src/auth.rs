//! Seat bearer + device-bound DPoP authentication.
//!
//! 1. **Seat token** — an EdDSA (Ed25519) compact JWT minted by the Tamma
//!    identity service: `iss`, `aud`, `sub` (seat), `tid` (tenant), `exp`.
//!    Verified signatures are cached by token digest until expiry, so the
//!    steady-state cost is one hash lookup.
//! 2. **DPoP proof** (`X-Tamma-DPoP`) — `b64url(json).b64url(sig)` signed by the
//!    seat's registered device key, binding HTTP method, path, a timestamp
//!    (±60 s), a single-use `jti` and a hash of the bearer (`ath`). A stolen
//!    bearer is useless without the device private key.
//!
//! All comparisons of attacker-influenced values against expected values use
//! constant-time equality. No token, proof or key material is ever logged.

use std::{collections::HashMap, sync::Arc};

use dashmap::DashMap;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use tamma_brain_protocol::{RegisterDeviceRequest, RegisterDeviceResponse, SeatTier};

use crate::{
    util::{b64d, b64e, ct_eq, is_valid_id, sha256},
    CoreError, CoreResult,
};

/// Maximum accepted size of a bearer or proof (pre-decode).
const MAX_CREDENTIAL_CHARS: usize = 4096;
const NBF_LEEWAY_MS: u64 = 30_000;
const SEAT_CACHE_MAX: usize = 100_000;

/// Authenticated principal for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub tenant_id: String,
    pub seat_id: String,
    pub device_id: String,
}

impl AuthContext {
    /// Stable key for per-seat limits.
    pub fn seat_key(&self) -> String {
        seat_key(&self.tenant_id, &self.seat_id)
    }
}

pub fn seat_key(tenant: &str, seat: &str) -> String {
    let mut k = String::with_capacity(tenant.len() + seat.len() + 1);
    k.push_str(tenant);
    k.push('/');
    k.push_str(seat);
    k
}

// ---------------------------------------------------------------------------
// Seat bearer (EdDSA JWT)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeatClaims {
    pub iss: String,
    pub aud: String,
    /// Seat id.
    pub sub: String,
    /// Tenant id.
    pub tid: String,
    /// Expiry, seconds since epoch.
    pub exp: u64,
    #[serde(default)]
    pub iat: u64,
    #[serde(default)]
    pub nbf: Option<u64>,
    /// Commercial tier. Missing ⇒ `free` (fail closed).
    #[serde(default)]
    pub seat_tier: SeatTier,
    /// Tamma AI add-on flag. Missing ⇒ `false` (fail closed).
    #[serde(default)]
    pub tamma_ai_enabled: bool,
}

impl SeatClaims {
    /// Paid tier *and* Tamma AI enabled.
    pub fn has_tamma_ai(&self) -> bool {
        self.tamma_ai_enabled && self.seat_tier != SeatTier::Free
    }

    /// Entitlement gate: must run before any engine or rate-limit work.
    pub fn require_tamma_ai(&self) -> CoreResult<()> {
        if self.has_tamma_ai() {
            Ok(())
        } else {
            Err(CoreError::EntitlementRequired)
        }
    }
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

pub struct SeatVerifier {
    issuer: String,
    audience: String,
    keys: HashMap<String, VerifyingKey>,
    cache: DashMap<[u8; 32], SeatClaims>,
}

impl std::fmt::Debug for SeatVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeatVerifier")
            .field("issuer", &self.issuer)
            .field("audience", &self.audience)
            .field("kids", &self.keys.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl SeatVerifier {
    pub fn new(
        issuer: impl Into<String>,
        audience: impl Into<String>,
        keys: HashMap<String, VerifyingKey>,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            audience: audience.into(),
            keys,
            cache: DashMap::new(),
        }
    }

    /// Verify a compact EdDSA JWT and return its claims.
    pub fn verify(&self, jwt: &str, now_ms: u64) -> CoreResult<SeatClaims> {
        if jwt.is_empty() || jwt.len() > MAX_CREDENTIAL_CHARS {
            return Err(CoreError::Unauthorized("invalid bearer"));
        }
        let digest = sha256(&[jwt.as_bytes()]);
        if let Some(hit) = self.cache.get(&digest) {
            if hit.exp.saturating_mul(1000) > now_ms {
                return Ok(hit.clone());
            }
            drop(hit);
            self.cache.remove(&digest);
            return Err(CoreError::Unauthorized("bearer expired"));
        }
        let claims = self.verify_uncached(jwt, now_ms)?;
        if self.cache.len() >= SEAT_CACHE_MAX {
            self.cache
                .retain(|_, c| c.exp.saturating_mul(1000) > now_ms);
            if self.cache.len() >= SEAT_CACHE_MAX {
                self.cache.clear();
            }
        }
        self.cache.insert(digest, claims.clone());
        Ok(claims)
    }

    fn verify_uncached(&self, jwt: &str, now_ms: u64) -> CoreResult<SeatClaims> {
        const BAD: CoreError = CoreError::Unauthorized("invalid bearer");
        let mut parts = jwt.split('.');
        let (h, p, s) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(h), Some(p), Some(s), None) => (h, p, s),
            _ => return Err(BAD),
        };
        let header: JwtHeader = serde_json::from_slice(&b64d(h).ok_or(BAD)?).map_err(|_| BAD)?;
        if !ct_eq(header.alg.as_bytes(), b"EdDSA") {
            return Err(BAD);
        }
        let key = match header.kid.as_deref() {
            Some(kid) => self.keys.get(kid).ok_or(BAD)?,
            None if self.keys.len() == 1 => self.keys.values().next().ok_or(BAD)?,
            None => return Err(BAD),
        };
        let sig_bytes: [u8; 64] = b64d(s).ok_or(BAD)?.try_into().map_err(|_| BAD)?;
        let sig = Signature::from_bytes(&sig_bytes);
        let signed_len = h.len() + 1 + p.len();
        key.verify_strict(&jwt.as_bytes()[..signed_len], &sig)
            .map_err(|_| BAD)?;
        let claims: SeatClaims = serde_json::from_slice(&b64d(p).ok_or(BAD)?).map_err(|_| BAD)?;
        if !ct_eq(claims.iss.as_bytes(), self.issuer.as_bytes())
            || !ct_eq(claims.aud.as_bytes(), self.audience.as_bytes())
        {
            return Err(BAD);
        }
        if claims.exp.saturating_mul(1000) <= now_ms {
            return Err(CoreError::Unauthorized("bearer expired"));
        }
        if let Some(nbf) = claims.nbf {
            if nbf.saturating_mul(1000) > now_ms + NBF_LEEWAY_MS {
                return Err(BAD);
            }
        }
        if !is_valid_id(&claims.sub) || !is_valid_id(&claims.tid) {
            return Err(BAD);
        }
        Ok(claims)
    }
}

// ---------------------------------------------------------------------------
// Device registry
// ---------------------------------------------------------------------------

pub trait DeviceRegistry: Send + Sync {
    fn get(&self, tenant: &str, seat: &str, device_id: &str) -> Option<VerifyingKey>;
    /// Register a key. Re-registering the same key is idempotent; a different
    /// key for an existing device id is a conflict (prevents hijack).
    fn register(
        &self,
        tenant: &str,
        seat: &str,
        device_id: &str,
        key: VerifyingKey,
    ) -> CoreResult<()>;
}

pub struct InMemoryDeviceRegistry {
    devices: DashMap<String, VerifyingKey>,
    per_seat: DashMap<String, u32>,
    max_per_seat: u32,
}

impl InMemoryDeviceRegistry {
    pub fn new(max_per_seat: u32) -> Self {
        Self {
            devices: DashMap::new(),
            per_seat: DashMap::new(),
            max_per_seat,
        }
    }

    fn key(tenant: &str, seat: &str, device: &str) -> String {
        format!("{tenant}\u{0}{seat}\u{0}{device}")
    }
}

impl DeviceRegistry for InMemoryDeviceRegistry {
    fn get(&self, tenant: &str, seat: &str, device_id: &str) -> Option<VerifyingKey> {
        self.devices
            .get(&Self::key(tenant, seat, device_id))
            .map(|k| *k)
    }

    fn register(
        &self,
        tenant: &str,
        seat: &str,
        device_id: &str,
        key: VerifyingKey,
    ) -> CoreResult<()> {
        use dashmap::mapref::entry::Entry;
        match self.devices.entry(Self::key(tenant, seat, device_id)) {
            Entry::Occupied(e) => {
                if ct_eq(e.get().as_bytes(), key.as_bytes()) {
                    Ok(())
                } else {
                    Err(CoreError::Conflict(
                        "device already registered with a different key",
                    ))
                }
            }
            Entry::Vacant(v) => {
                let mut count = self.per_seat.entry(seat_key(tenant, seat)).or_insert(0);
                if *count >= self.max_per_seat {
                    return Err(CoreError::Forbidden("device limit reached for seat"));
                }
                *count += 1;
                v.insert(key);
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DPoP
// ---------------------------------------------------------------------------

/// DPoP proof payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DpopClaims {
    /// HTTP method, uppercase.
    pub htm: String,
    /// Request path, e.g. `/v1/workflows/start`.
    pub htu: String,
    /// Issued-at, milliseconds since epoch.
    pub iat_ms: u64,
    /// Unique proof id (16..=128 chars).
    pub jti: String,
    pub device_id: String,
    /// base64url(SHA-256(bearer)).
    pub ath: String,
}

/// Single-use `jti` cache with TTL.
pub struct ReplayCache {
    seen: DashMap<[u8; 32], u64>,
    soft_cap: usize,
}

impl ReplayCache {
    pub fn new(soft_cap: usize) -> Self {
        Self {
            seen: DashMap::new(),
            soft_cap,
        }
    }

    /// Returns `false` if `id` was already seen and has not expired.
    pub fn check_and_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        use dashmap::mapref::entry::Entry;
        if self.seen.len() >= self.soft_cap {
            self.purge(now_ms);
        }
        match self.seen.entry(id) {
            Entry::Occupied(mut e) => {
                if *e.get() > now_ms {
                    false
                } else {
                    e.insert(expires_at_ms);
                    true
                }
            }
            Entry::Vacant(v) => {
                v.insert(expires_at_ms);
                true
            }
        }
    }

    pub fn purge(&self, now_ms: u64) -> usize {
        let before = self.seen.len();
        self.seen.retain(|_, exp| *exp > now_ms);
        before - self.seen.len()
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

pub struct DpopVerifier {
    pub max_skew_ms: u64,
    replay: ReplayCache,
}

impl DpopVerifier {
    pub fn new(max_skew_ms: u64) -> Self {
        Self {
            max_skew_ms,
            replay: ReplayCache::new(500_000),
        }
    }

    pub fn replay_cache(&self) -> &ReplayCache {
        &self.replay
    }

    /// Parse a proof without verifying it (to learn which device key to use).
    pub fn parse(proof: &str) -> CoreResult<(DpopClaims, &str, [u8; 64])> {
        const BAD: CoreError = CoreError::Unauthorized("invalid dpop proof");
        if proof.is_empty() || proof.len() > MAX_CREDENTIAL_CHARS {
            return Err(BAD);
        }
        let (payload_b64, sig_b64) = proof.split_once('.').ok_or(BAD)?;
        let claims: DpopClaims =
            serde_json::from_slice(&b64d(payload_b64).ok_or(BAD)?).map_err(|_| BAD)?;
        let sig: [u8; 64] = b64d(sig_b64).ok_or(BAD)?.try_into().map_err(|_| BAD)?;
        Ok((claims, payload_b64, sig))
    }

    /// Fully verify a proof against the request and the device key.
    pub fn verify(
        &self,
        proof: &str,
        method: &str,
        path: &str,
        bearer: &str,
        key: &VerifyingKey,
        now_ms: u64,
    ) -> CoreResult<DpopClaims> {
        const BAD: CoreError = CoreError::Unauthorized("invalid dpop proof");
        let (claims, payload_b64, sig) = Self::parse(proof)?;
        if !(16..=128).contains(&claims.jti.len()) {
            return Err(BAD);
        }
        // Accumulate binding checks without early exit to avoid leaking which
        // field mismatched through timing.
        let expected_ath = b64e(&sha256(&[bearer.as_bytes()]));
        let mut ok = ct_eq(claims.htm.as_bytes(), method.as_bytes());
        ok &= ct_eq(claims.htu.as_bytes(), path.as_bytes());
        ok &= ct_eq(claims.ath.as_bytes(), expected_ath.as_bytes());
        if !ok {
            return Err(BAD);
        }
        if now_ms.abs_diff(claims.iat_ms) > self.max_skew_ms {
            return Err(CoreError::Unauthorized("dpop proof outside time window"));
        }
        key.verify_strict(payload_b64.as_bytes(), &Signature::from_bytes(&sig))
            .map_err(|_| BAD)?;
        // Only signed proofs reach the replay cache, so it cannot be poisoned.
        let id = sha256(&[claims.device_id.as_bytes(), b"\0", claims.jti.as_bytes()]);
        if !self
            .replay
            .check_and_insert(id, claims.iat_ms + self.max_skew_ms + 1, now_ms)
        {
            return Err(CoreError::Replay);
        }
        Ok(claims)
    }
}

// ---------------------------------------------------------------------------
// Facade
// ---------------------------------------------------------------------------

pub struct Authenticator {
    pub seats: SeatVerifier,
    pub devices: Arc<dyn DeviceRegistry>,
    pub dpop: DpopVerifier,
}

/// Extract the bearer credential from an `Authorization` header value.
pub fn bearer_from_header(value: Option<&str>) -> CoreResult<&str> {
    let v = value.ok_or(CoreError::Unauthorized("missing bearer"))?;
    let (scheme, cred) = v
        .split_once(' ')
        .ok_or(CoreError::Unauthorized("missing bearer"))?;
    if !scheme.eq_ignore_ascii_case("bearer") && !scheme.eq_ignore_ascii_case("dpop") {
        return Err(CoreError::Unauthorized("missing bearer"));
    }
    Ok(cred.trim())
}

impl Authenticator {
    /// Phase 1: verify the seat bearer (cheap after first use).
    pub fn verify_seat(&self, bearer: &str, now_ms: u64) -> CoreResult<SeatClaims> {
        self.seats.verify(bearer, now_ms)
    }

    /// Phase 2: verify the device-bound DPoP proof for an authenticated seat.
    pub fn verify_device(
        &self,
        seat: &SeatClaims,
        bearer: &str,
        proof: Option<&str>,
        method: &str,
        path: &str,
        now_ms: u64,
    ) -> CoreResult<AuthContext> {
        let proof = proof.ok_or(CoreError::Unauthorized("missing dpop proof"))?;
        let (claims, _, _) = DpopVerifier::parse(proof)?;
        let key = self
            .devices
            .get(&seat.tid, &seat.sub, &claims.device_id)
            .ok_or(CoreError::Unauthorized("unknown device"))?;
        let verified = self
            .dpop
            .verify(proof, method, path, bearer, &key, now_ms)?;
        Ok(AuthContext {
            tenant_id: seat.tid.clone(),
            seat_id: seat.sub.clone(),
            device_id: verified.device_id,
        })
    }

    /// Register a device. The DPoP proof must be signed by the key being
    /// registered, proving possession of the private half.
    #[allow(clippy::too_many_arguments)]
    pub fn register_device(
        &self,
        seat: &SeatClaims,
        bearer: &str,
        proof: Option<&str>,
        method: &str,
        path: &str,
        req: &RegisterDeviceRequest,
        now_ms: u64,
    ) -> CoreResult<RegisterDeviceResponse> {
        if !is_valid_id(&req.device_id) {
            return Err(CoreError::BadRequest("invalid device_id".into()));
        }
        let raw: [u8; 32] = b64d(&req.public_key)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| CoreError::BadRequest("public_key must be 32 bytes base64url".into()))?;
        let key = VerifyingKey::from_bytes(&raw)
            .map_err(|_| CoreError::BadRequest("invalid public key".into()))?;
        if key.is_weak() {
            return Err(CoreError::BadRequest("invalid public key".into()));
        }
        let proof = proof.ok_or(CoreError::Unauthorized("missing dpop proof"))?;
        let claims = self
            .dpop
            .verify(proof, method, path, bearer, &key, now_ms)?;
        if !ct_eq(claims.device_id.as_bytes(), req.device_id.as_bytes()) {
            return Err(CoreError::Unauthorized("invalid dpop proof"));
        }
        self.devices
            .register(&seat.tid, &seat.sub, &req.device_id, key)?;
        Ok(RegisterDeviceResponse {
            device_id: req.device_id.clone(),
            key_thumbprint: b64e(&sha256(&[key.as_bytes()])),
            registered_at_ms: now_ms,
        })
    }
}

// ---------------------------------------------------------------------------
// Client-side helpers (used by desktop clients, tooling and tests).
// ---------------------------------------------------------------------------

pub mod client {
    use super::*;

    /// Mint a compact EdDSA JWT. Identity-service / test tooling only.
    pub fn mint_seat_jwt(signer: &SigningKey, kid: &str, claims: &SeatClaims) -> String {
        let header = serde_json::json!({"alg": "EdDSA", "typ": "JWT", "kid": kid});
        let h = b64e(header.to_string().as_bytes());
        let p = b64e(&serde_json::to_vec(claims).unwrap_or_default());
        let signing_input = format!("{h}.{p}");
        let sig = signer.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", b64e(&sig.to_bytes()))
    }

    /// Build a DPoP proof for one request.
    pub fn dpop_proof(
        device: &SigningKey,
        device_id: &str,
        method: &str,
        path: &str,
        bearer: &str,
        iat_ms: u64,
    ) -> String {
        let claims = DpopClaims {
            htm: method.to_string(),
            htu: path.to_string(),
            iat_ms,
            jti: uuid::Uuid::new_v4().simple().to_string(),
            device_id: device_id.to_string(),
            ath: b64e(&sha256(&[bearer.as_bytes()])),
        };
        dpop_proof_with(device, &claims)
    }

    /// Build a DPoP proof from explicit claims.
    pub fn dpop_proof_with(device: &SigningKey, claims: &DpopClaims) -> String {
        let payload = b64e(&serde_json::to_vec(claims).unwrap_or_default());
        let sig = device.sign(payload.as_bytes());
        format!("{payload}.{}", b64e(&sig.to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::{client::*, *};
    use rand::rngs::OsRng;

    struct Fixture {
        issuer: SigningKey,
        device: SigningKey,
        auth: Authenticator,
    }

    fn fixture() -> Fixture {
        let issuer = SigningKey::generate(&mut OsRng);
        let device = SigningKey::generate(&mut OsRng);
        let mut keys = HashMap::new();
        keys.insert("k1".to_string(), issuer.verifying_key());
        Fixture {
            issuer,
            device,
            auth: Authenticator {
                seats: SeatVerifier::new("tamma-id", "tamma-brain", keys),
                devices: Arc::new(InMemoryDeviceRegistry::new(2)),
                dpop: DpopVerifier::new(60_000),
            },
        }
    }

    fn seat(exp_s: u64) -> SeatClaims {
        SeatClaims {
            iss: "tamma-id".into(),
            aud: "tamma-brain".into(),
            sub: "seat-1".into(),
            tid: "tenant-1".into(),
            exp: exp_s,
            iat: 0,
            nbf: None,
            seat_tier: SeatTier::Pro,
            tamma_ai_enabled: true,
        }
    }

    #[test]
    fn entitlement_gate_fails_closed() {
        let mut s = seat(1);
        assert!(s.require_tamma_ai().is_ok());
        s.tamma_ai_enabled = false;
        assert!(s.require_tamma_ai() == Err(CoreError::EntitlementRequired));
        s.tamma_ai_enabled = true;
        s.seat_tier = SeatTier::Free;
        assert!(s.require_tamma_ai().is_err());
        let parsed: SeatClaims =
            serde_json::from_str(r#"{"iss":"i","aud":"a","sub":"s","tid":"t","exp":1}"#)
                .expect("parse");
        assert!(!parsed.has_tamma_ai(), "missing claims default to free");
    }

    const NOW: u64 = 1_700_000_000_000;

    #[test]
    fn jwt_verifies_and_rejects_tamper_and_expiry() {
        let f = fixture();
        let bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 600));
        assert!(f.auth.verify_seat(&bearer, NOW).is_ok());
        // cached path
        assert!(f.auth.verify_seat(&bearer, NOW).is_ok());
        let mut forged = bearer.clone();
        forged.pop();
        forged.push(if bearer.ends_with('A') { 'B' } else { 'A' });
        assert!(f.auth.verify_seat(&forged, NOW).is_err());
        let expired = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 - 1));
        assert!(f.auth.verify_seat(&expired, NOW).is_err());
        let rogue = SigningKey::generate(&mut OsRng);
        let rogue_bearer = mint_seat_jwt(&rogue, "k1", &seat(NOW / 1000 + 600));
        assert!(f.auth.verify_seat(&rogue_bearer, NOW).is_err());
        let mut wrong_aud = seat(NOW / 1000 + 600);
        wrong_aud.aud = "other".into();
        assert!(f
            .auth
            .verify_seat(&mint_seat_jwt(&f.issuer, "k1", &wrong_aud), NOW)
            .is_err());
    }

    #[test]
    fn dpop_full_flow_with_replay_protection() {
        let f = fixture();
        let bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 600));
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let path = "/v1/devices/register";
        let reg = RegisterDeviceRequest {
            device_id: "dev-1".into(),
            public_key: b64e(f.device.verifying_key().as_bytes()),
            label: None,
        };
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        f.auth
            .register_device(&sc, &bearer, Some(&p), "POST", path, &reg, NOW)
            .expect("register");

        let path = "/v1/workflows/start";
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        let ctx = f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .expect("auth");
        assert_eq!(ctx.device_id, "dev-1");
        // replay of the same proof
        assert!(
            f.auth
                .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW + 10)
                == Err(CoreError::Replay)
        );
        // wrong method / path
        let p = dpop_proof(&f.device, "dev-1", "GET", path, &bearer, NOW);
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .is_err());
        let p = dpop_proof(&f.device, "dev-1", "POST", "/v1/orc/decide", &bearer, NOW);
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .is_err());
        // skew
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW - 61_000);
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .is_err());
        // signed by a different key
        let other = SigningKey::generate(&mut OsRng);
        let p = dpop_proof(&other, "dev-1", "POST", path, &bearer, NOW);
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .is_err());
        // bound to a different bearer
        let other_bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 601));
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &other_bearer, NOW);
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .is_err());
        // missing
        assert!(f
            .auth
            .verify_device(&sc, &bearer, None, "POST", path, NOW)
            .is_err());
    }

    #[test]
    fn device_hijack_and_limits() {
        let f = fixture();
        let reg = &f.auth.devices;
        let a = SigningKey::generate(&mut OsRng).verifying_key();
        let b = SigningKey::generate(&mut OsRng).verifying_key();
        reg.register("t", "s", "d1", a).expect("first");
        reg.register("t", "s", "d1", a).expect("idempotent");
        assert!(reg.register("t", "s", "d1", b).is_err());
        reg.register("t", "s", "d2", b).expect("second");
        assert!(reg.register("t", "s", "d3", b).is_err(), "limit of 2");
    }

    #[test]
    fn register_requires_possession() {
        let f = fixture();
        let bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 600));
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let path = "/v1/devices/register";
        let reg = RegisterDeviceRequest {
            device_id: "dev-1".into(),
            public_key: b64e(f.device.verifying_key().as_bytes()),
            label: None,
        };
        let impostor = SigningKey::generate(&mut OsRng);
        let p = dpop_proof(&impostor, "dev-1", "POST", path, &bearer, NOW);
        assert!(f
            .auth
            .register_device(&sc, &bearer, Some(&p), "POST", path, &reg, NOW)
            .is_err());
    }
}
