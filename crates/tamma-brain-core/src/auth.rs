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

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use dashmap::DashMap;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use tamma_brain_protocol::{CellPool, RegisterDeviceRequest, RegisterDeviceResponse, SeatTier};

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
    /// Verified client surface (from the seat token), selecting the cell pool.
    pub pool: CellPool,
    /// Verified commercial tier (forwarded to Elsa cells).
    pub seat_tier: SeatTier,
    /// Verified `test_seat` claim: an owner-made test seat (benchmarks). It
    /// gets the stricter test-seat rate limit, its audit events are marked,
    /// and its runs are counted apart from customers' in analytics.
    pub test_seat: bool,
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
    /// Optional key confirmation (RFC 7800 style): when present, the bearer is
    /// only usable with the device key whose thumbprint is `cnf.jkt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cnf: Option<Confirmation>,
    /// Product surface the identity service issued this seat for. Selects
    /// the (strictly disjoint) Elsa cell pool. Missing ⇒ `desktop`.
    #[serde(default)]
    pub surface: CellPool,
    /// `true` only for a test seat the platform owner created (no customer
    /// behind it). Missing ⇒ `false`. It never grants anything: it only adds
    /// the stricter test-seat rate limit and marks events and analytics.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test_seat: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Confirmation {
    /// base64url(SHA-256(raw Ed25519 public key)).
    pub jkt: String,
}

/// Thumbprint used for `cnf.jkt` and `RegisterDeviceResponse::key_thumbprint`.
pub fn key_thumbprint(key: &VerifyingKey) -> String {
    b64e(&sha256(&[key.as_bytes()]))
}

fn cnf_matches(seat: &SeatClaims, key: &VerifyingKey) -> bool {
    match &seat.cnf {
        Some(c) => ct_eq(c.jkt.as_bytes(), key_thumbprint(key).as_bytes()),
        None => true,
    }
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

#[derive(Default)]
struct SeatCache {
    entries: HashMap<[u8; 32], SeatClaims>,
    /// `(tenant, seat) -> until_ms` matching the Redis erased-seat marker
    /// lifetime. During the grace period nothing is cached for that seat.
    erased: HashMap<(String, String), u64>,
}

pub struct SeatVerifier {
    issuer: String,
    audience: String,
    keys: HashMap<String, VerifyingKey>,
    cache: Mutex<SeatCache>,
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
            cache: Mutex::new(SeatCache::default()),
        }
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, SeatCache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Verify a compact EdDSA JWT and return its claims.
    pub fn verify(&self, jwt: &str, now_ms: u64) -> CoreResult<SeatClaims> {
        if jwt.is_empty() || jwt.len() > MAX_CREDENTIAL_CHARS {
            return Err(CoreError::Unauthorized("invalid bearer"));
        }
        let digest = sha256(&[jwt.as_bytes()]);
        {
            let mut st = self.lock_cache();
            if let Some(hit) = st.entries.get(&digest).cloned() {
                if hit.exp.saturating_mul(1000) > now_ms {
                    return Ok(hit);
                }
                st.entries.remove(&digest);
                return Err(CoreError::Unauthorized("bearer expired"));
            }
        }
        let claims = self.verify_uncached(jwt, now_ms)?;
        let mut st = self.lock_cache();
        let seat_key = (claims.tid.clone(), claims.sub.clone());
        if let Some(&until_ms) = st.erased.get(&seat_key) {
            if now_ms < until_ms {
                // During the grace period nothing is cached for an erased seat,
                // whatever the token's issue time.
                return Ok(claims);
            }
            st.erased.remove(&seat_key);
        }
        if st.entries.len() >= SEAT_CACHE_MAX {
            st.entries
                .retain(|_, c| c.exp.saturating_mul(1000) > now_ms);
            if st.entries.len() >= SEAT_CACHE_MAX {
                st.entries.clear();
            }
        }
        st.entries.insert(digest, claims.clone());
        Ok(claims)
    }

    /// Evicts cached claims for `(tenant, seat)` and records the seat as
    /// erased until `until_ms` under the same lock so nothing is cached for it
    /// during the grace period.
    pub fn forget_seat_until(&self, tenant: &str, seat: &str, until_ms: u64) {
        let mut st = self.lock_cache();
        st.entries
            .retain(|_, c| !(c.tid == tenant && c.sub == seat));
        st.erased
            .insert((tenant.to_string(), seat.to_string()), until_ms);
    }

    /// Drops expired cached claims and expired erased-seat markers.
    pub fn purge_expired(&self, now_ms: u64) {
        let mut st = self.lock_cache();
        st.entries
            .retain(|_, c| c.exp.saturating_mul(1000) > now_ms);
        st.erased.retain(|_, until| *until > now_ms);
    }

    /// Number of currently cached JWT claims (for testing).
    pub fn cached_len(&self) -> usize {
        self.lock_cache().entries.len()
    }

    /// Number of tracked erased-seat markers (for testing).
    pub fn erased_len(&self) -> usize {
        self.lock_cache().erased.len()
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
        // A bearer may live at most MAX_SEAT_BEARER_TTL_S. A missing `iat`
        // (0) fails this too. The erased-seat grace period relies on it.
        if claims.exp.saturating_sub(claims.iat) > MAX_SEAT_BEARER_TTL_S {
            return Err(BAD);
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
    /// key for an existing device id is a conflict (prevents hijack). With
    /// `bootstrap_only`, the insert succeeds only if the seat has no devices
    /// yet — checked atomically with the insert.
    fn register(
        &self,
        tenant: &str,
        seat: &str,
        device_id: &str,
        key: VerifyingKey,
        bootstrap_only: bool,
    ) -> CoreResult<()>;
    /// Revoke an active device of a seat. Returns `true` if a device was
    /// revoked by this call. A revoked device id is tombstoned: it can never
    /// authenticate or be re-registered for that seat, and its revocation
    /// counts as "the seat has had devices" for bootstrap purposes (so losing
    /// the last device does not reopen first-device enrolment to a thief).
    fn revoke(&self, tenant: &str, seat: &str, device_id: &str) -> bool;
    /// Erase a seat (account deletion). Every active device is removed and
    /// its key dropped. For [`SEAT_ERASE_GRACE_MS`] the seat keeps its
    /// tombstones and refuses every registration, so a still-valid seat
    /// bearer cannot enrol a device; then the tombstones and every per-seat
    /// record are deleted. Returns the
    /// number of active devices removed. Idempotent. An `Err` means nothing
    /// is known to have been erased: the caller must retry.
    fn erase_seat(&self, tenant: &str, seat: &str, now_ms: u64) -> CoreResult<usize>;
    /// Delete the tombstones of seats erased more than
    /// [`SEAT_ERASE_GRACE_MS`] ago. Stores that expire them natively return 0.
    fn purge_erased(&self, _now_ms: u64) -> usize {
        0
    }
    /// Whether the seat currently has an active erasure marker.
    fn seat_erased(&self, _tenant: &str, _seat: &str) -> bool {
        false
    }
}

/// The longest a seat bearer may live (`exp - iat`), in seconds. The verifier
/// refuses any bearer above it. It matches the issuer's cap (tamma-desktop-web
/// `src/lib/seat.ts`, `ttlFromEnv`: 60–3600 s); raising either requires
/// raising [`SEAT_ERASE_GRACE_MS`] with it.
pub const MAX_SEAT_BEARER_TTL_S: u64 = 3600;

/// Clock skew allowed between the issuer and the gateway when bounding how
/// long a pre-erasure bearer can stay valid.
pub const SEAT_ERASE_CLOCK_SKEW_MS: u64 = 5 * 60_000;

/// How long an erased seat keeps its device tombstones and erased-seat marker
/// before they are deleted too, on every backend (in-memory, Redis, Lite).
/// Strictly longer than any seat bearer's lifetime
/// ([`MAX_SEAT_BEARER_TTL_S`]) plus clock skew, so no bearer issued before the
/// erasure can enrol a device afterwards.
pub const SEAT_ERASE_GRACE_MS: u64 = MAX_SEAT_BEARER_TTL_S * 1000 + SEAT_ERASE_CLOCK_SKEW_MS;

const _: () = assert!(SEAT_ERASE_GRACE_MS > MAX_SEAT_BEARER_TTL_S * 1000);

/// Tombstone id that marks a seat as erased. It is not a valid device id
/// (`!` is outside [`is_valid_id`]), so it cannot collide with one. While it
/// exists, no device can be registered for the seat — not even one with a
/// key-bound (`cnf`) bearer issued before the erasure.
pub const ERASED_SEAT_MARKER: &str = "!erased";

#[derive(Debug, Default, Clone, Copy)]
struct SeatDevices {
    active: u32,
    revoked: u32,
}

pub struct InMemoryDeviceRegistry {
    devices: DashMap<String, VerifyingKey>,
    revoked: DashMap<String, ()>,
    per_seat: DashMap<String, SeatDevices>,
    /// Erased seats → when their tombstones may be deleted.
    erased: DashMap<String, u64>,
    max_per_seat: u32,
}

impl InMemoryDeviceRegistry {
    pub fn new(max_per_seat: u32) -> Self {
        Self {
            devices: DashMap::new(),
            revoked: DashMap::new(),
            per_seat: DashMap::new(),
            erased: DashMap::new(),
            max_per_seat,
        }
    }

    fn key(tenant: &str, seat: &str, device: &str) -> String {
        format!("{tenant}\u{0}{seat}\u{0}{device}")
    }

    /// Prefix shared by every device key of a seat.
    fn seat_prefix(tenant: &str, seat: &str) -> String {
        format!("{tenant}\u{0}{seat}\u{0}")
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
        bootstrap_only: bool,
    ) -> CoreResult<()> {
        use dashmap::mapref::entry::Entry;
        // Lock order: per-seat counter, then device map. Holding the counter
        // entry makes the "seat has no devices" check atomic with the insert.
        let skey = seat_key(tenant, seat);
        let mut count = self.per_seat.entry(skey.clone()).or_default();
        if self.erased.contains_key(&skey) {
            return Err(CoreError::Forbidden("seat has been erased"));
        }
        let dkey = Self::key(tenant, seat, device_id);
        if self.revoked.contains_key(&dkey) {
            return Err(CoreError::Forbidden("device has been revoked"));
        }
        match self.devices.entry(dkey) {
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
                if bootstrap_only && (count.active > 0 || count.revoked > 0) {
                    return Err(CoreError::Unauthorized(
                        "additional devices require authorization from a registered device",
                    ));
                }
                if count.active >= self.max_per_seat {
                    return Err(CoreError::Forbidden("device limit reached for seat"));
                }
                count.active += 1;
                v.insert(key);
                Ok(())
            }
        }
    }

    fn revoke(&self, tenant: &str, seat: &str, device_id: &str) -> bool {
        // Same lock order as `register`: seat counter, then device maps.
        let Some(mut count) = self.per_seat.get_mut(&seat_key(tenant, seat)) else {
            return false;
        };
        let dkey = Self::key(tenant, seat, device_id);
        if self.devices.remove(&dkey).is_none() {
            return false;
        }
        self.revoked.insert(dkey, ());
        count.active = count.active.saturating_sub(1);
        count.revoked = count.revoked.saturating_add(1);
        true
    }

    fn erase_seat(&self, tenant: &str, seat: &str, now_ms: u64) -> CoreResult<usize> {
        // Same lock order as `register`: seat counter, then device maps.
        let skey = seat_key(tenant, seat);
        let mut count = self.per_seat.entry(skey.clone()).or_default();
        let prefix = Self::seat_prefix(tenant, seat);
        let ids: Vec<String> = self
            .devices
            .iter()
            .filter(|e| e.key().starts_with(&prefix))
            .map(|e| e.key().clone())
            .collect();
        for k in &ids {
            if self.devices.remove(k).is_some() {
                self.revoked.insert(k.clone(), ());
            }
        }
        self.revoked
            .insert(Self::key(tenant, seat, ERASED_SEAT_MARKER), ());
        count.active = 0;
        count.revoked = count.revoked.saturating_add(ids.len() as u32).max(1);
        self.erased
            .insert(skey, now_ms.saturating_add(SEAT_ERASE_GRACE_MS));
        drop(count);
        Ok(ids.len())
    }

    fn purge_erased(&self, now_ms: u64) -> usize {
        let due: Vec<String> = self
            .erased
            .iter()
            .filter(|e| *e.value() <= now_ms)
            .map(|e| e.key().clone())
            .collect();
        let mut purged = 0usize;
        for skey in &due {
            let Some((tenant, seat)) = skey.split_once('/') else {
                continue;
            };
            // Hold the counter entry while checking deadline and deleting, as
            // `register` and `erase_seat` do.
            let count = self.per_seat.entry(skey.clone()).or_default();
            let Some(deadline) = self.erased.get(skey).map(|d| *d) else {
                continue;
            };
            if deadline > now_ms {
                continue; // erased again meanwhile
            }
            let prefix = Self::seat_prefix(tenant, seat);
            self.revoked.retain(|k, _| !k.starts_with(&prefix));
            self.devices.retain(|k, _| !k.starts_with(&prefix));
            let removed = self.erased.remove_if(skey, |_, d| *d == deadline).is_some();
            drop(count);
            self.per_seat.remove_if(skey, |_, c| c.active == 0);
            if removed {
                purged += 1;
            }
        }
        purged
    }

    fn seat_erased(&self, tenant: &str, seat: &str) -> bool {
        self.revoked
            .contains_key(&Self::key(tenant, seat, ERASED_SEAT_MARKER))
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
    /// Present only on an *authorizer* proof: the exact device being approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize: Option<AuthorizeClaim>,
}

/// What an authorizer proof approves: one device id with one key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorizeClaim {
    pub device_id: String,
    /// [`key_thumbprint`] of the key being registered.
    pub jkt: String,
}

/// How a seat's *first* device may enrol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapPolicy {
    /// The first device must match `cnf.jkt` in the seat token (production:
    /// a stolen bearer cannot squat the seat before its owner enrols).
    RequireCnf,
    /// Whoever registers first while the seat has no devices (dev / tests).
    AllowFirstDevice,
}

/// Single-use proof-id store.
///
/// The bundled [`ReplayCache`] is **per process**. A multi-replica deployment
/// must inject a shared, atomic implementation (e.g. Redis `SET NX PX` keyed
/// by the proof id) so a proof replayed against another replica is rejected.
pub trait ReplayStore: Send + Sync {
    /// Atomically record `id`; returns `false` if it was already present and
    /// not yet expired.
    fn check_and_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool;
    /// Drop expired entries; returns how many were removed.
    fn purge(&self, now_ms: u64) -> usize;
}

/// In-process single-use `jti` cache with TTL.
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

impl ReplayStore for ReplayCache {
    fn check_and_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        ReplayCache::check_and_insert(self, id, expires_at_ms, now_ms)
    }
    fn purge(&self, now_ms: u64) -> usize {
        ReplayCache::purge(self, now_ms)
    }
}

pub struct DpopVerifier {
    pub max_skew_ms: u64,
    replay: Arc<dyn ReplayStore>,
}

impl DpopVerifier {
    /// Verifier with the in-process replay cache (single replica / tests).
    pub fn new(max_skew_ms: u64) -> Self {
        Self::with_store(max_skew_ms, Arc::new(ReplayCache::new(500_000)))
    }

    /// Verifier with an injected (typically shared) replay store.
    pub fn with_store(max_skew_ms: u64, replay: Arc<dyn ReplayStore>) -> Self {
        Self {
            max_skew_ms,
            replay,
        }
    }

    pub fn replay_store(&self) -> &dyn ReplayStore {
        &*self.replay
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

    /// Check a proof's binding to the request (method, path, bearer hash,
    /// time window) **without** its signature, for a signer whose key this
    /// engine does not hold. Grants nothing on its own: Lite uses it only to
    /// apply a revoke signed by a device registered on the other engine. The
    /// proof id is not recorded, so an unsigned proof can never poison the
    /// replay store.
    pub fn check_binding_unsigned(
        &self,
        proof: &str,
        method: &str,
        path: &str,
        bearer: &str,
        now_ms: u64,
    ) -> CoreResult<DpopClaims> {
        const BAD: CoreError = CoreError::Unauthorized("invalid dpop proof");
        let (claims, _, _) = Self::parse(proof)?;
        if !(16..=128).contains(&claims.jti.len()) || !is_valid_id(&claims.device_id) {
            return Err(BAD);
        }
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
        Ok(claims)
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
    pub bootstrap: BootstrapPolicy,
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
        if !cnf_matches(seat, &key) {
            return Err(CoreError::Unauthorized(
                "device key not bound to this bearer",
            ));
        }
        let verified = self
            .dpop
            .verify(proof, method, path, bearer, &key, now_ms)?;
        Ok(AuthContext {
            tenant_id: seat.tid.clone(),
            seat_id: seat.sub.clone(),
            device_id: verified.device_id,
            pool: seat.surface,
            seat_tier: seat.seat_tier,
            test_seat: seat.test_seat,
        })
    }

    /// Register a device.
    ///
    /// The `proof` must be signed by the key being registered (possession).
    /// Because a stolen bearer could otherwise enrol an attacker's key, the
    /// registration must also be *authorized* by one of:
    /// 1. `cnf.jkt` in the seat token matching the new key (identity-service
    ///    binding), or
    /// 2. an `authorizer` DPoP proof signed by a device already registered to
    ///    this seat, or
    /// 3. bootstrap: the seat has no devices yet (enforced atomically).
    ///
    /// Re-registering an identical `(device_id, key)` is idempotent.
    #[allow(clippy::too_many_arguments)]
    pub fn register_device(
        &self,
        seat: &SeatClaims,
        bearer: &str,
        proof: Option<&str>,
        authorizer: Option<&str>,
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
        if !cnf_matches(seat, &key) {
            return Err(CoreError::Unauthorized(
                "device key not bound to this bearer",
            ));
        }
        let already = self
            .devices
            .get(&seat.tid, &seat.sub, &req.device_id)
            .is_some_and(|k| ct_eq(k.as_bytes(), key.as_bytes()));
        let bootstrap_only = if already || seat.cnf.is_some() {
            false
        } else if let Some(auth_proof) = authorizer {
            let (auth_claims, _, _) = DpopVerifier::parse(auth_proof)?;
            if ct_eq(auth_claims.device_id.as_bytes(), req.device_id.as_bytes()) {
                return Err(CoreError::Unauthorized("a device cannot authorize itself"));
            }
            // The approval must name exactly this device id and key; an
            // ordinary request proof (no `authorize` claim) never qualifies.
            let approved = auth_claims.authorize.as_ref().is_some_and(|a| {
                ct_eq(a.device_id.as_bytes(), req.device_id.as_bytes())
                    & ct_eq(a.jkt.as_bytes(), key_thumbprint(&key).as_bytes())
            });
            if !approved {
                return Err(CoreError::Unauthorized(
                    "authorizer proof does not approve this device",
                ));
            }
            let auth_key = self
                .devices
                .get(&seat.tid, &seat.sub, &auth_claims.device_id)
                .ok_or(CoreError::Unauthorized("unknown authorizing device"))?;
            self.dpop
                .verify(auth_proof, method, path, bearer, &auth_key, now_ms)?;
            false
        } else if self.bootstrap == BootstrapPolicy::RequireCnf {
            return Err(CoreError::Unauthorized(
                "device enrolment requires a key-bound seat token or an authorizing device",
            ));
        } else {
            true
        };
        self.devices
            .register(&seat.tid, &seat.sub, &req.device_id, key, bootstrap_only)?;
        Ok(RegisterDeviceResponse {
            device_id: req.device_id.clone(),
            key_thumbprint: key_thumbprint(&key),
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
            authorize: None,
        };
        dpop_proof_with(device, &claims)
    }

    /// Authorizer proof: an already-registered device approves enrolling
    /// `new_device_id` with `new_key` (sent as `X-Tamma-DPoP-Authorizer`).
    #[allow(clippy::too_many_arguments)]
    pub fn dpop_authorizer_proof(
        device: &SigningKey,
        device_id: &str,
        method: &str,
        path: &str,
        bearer: &str,
        iat_ms: u64,
        new_device_id: &str,
        new_key: &VerifyingKey,
    ) -> String {
        let claims = DpopClaims {
            htm: method.to_string(),
            htu: path.to_string(),
            iat_ms,
            jti: uuid::Uuid::new_v4().simple().to_string(),
            device_id: device_id.to_string(),
            ath: b64e(&sha256(&[bearer.as_bytes()])),
            authorize: Some(AuthorizeClaim {
                device_id: new_device_id.to_string(),
                jkt: key_thumbprint(new_key),
            }),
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
                bootstrap: BootstrapPolicy::AllowFirstDevice,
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
            iat: exp_s.saturating_sub(900),
            nbf: None,
            seat_tier: SeatTier::Pro,
            tamma_ai_enabled: true,
            cnf: None,
            surface: CellPool::Desktop,
            test_seat: false,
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
    fn jwt_lifetime_is_capped_for_the_erase_grace_period() {
        let f = fixture();
        let mut c = seat(NOW / 1000 + 600);
        c.iat = c.exp - MAX_SEAT_BEARER_TTL_S;
        assert!(f
            .auth
            .verify_seat(&mint_seat_jwt(&f.issuer, "k1", &c), NOW)
            .is_ok());
        c.iat -= 1;
        assert_eq!(
            f.auth.verify_seat(&mint_seat_jwt(&f.issuer, "k1", &c), NOW),
            Err(CoreError::Unauthorized("invalid bearer"))
        );
        // A missing `iat` is an unbounded lifetime.
        c.iat = 0;
        assert!(f
            .auth
            .verify_seat(&mint_seat_jwt(&f.issuer, "k1", &c), NOW)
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
            .register_device(&sc, &bearer, Some(&p), None, "POST", path, &reg, NOW)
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
        reg.register("t", "s", "d1", a, true)
            .expect("first (bootstrap)");
        reg.register("t", "s", "d1", a, true).expect("idempotent");
        assert!(reg.register("t", "s", "d1", b, false).is_err());
        assert!(
            reg.register("t", "s", "d2", b, true).is_err(),
            "bootstrap only on empty seat"
        );
        reg.register("t", "s", "d2", b, false)
            .expect("second (authorized)");
        assert!(
            reg.register("t", "s", "d3", b, false).is_err(),
            "limit of 2"
        );
    }

    #[test]
    fn revoked_device_is_tombstoned() {
        let f = fixture();
        let reg = &f.auth.devices;
        let a = SigningKey::generate(&mut OsRng).verifying_key();
        let b = SigningKey::generate(&mut OsRng).verifying_key();
        assert!(!reg.revoke("t", "s", "d1"), "unknown seat");
        reg.register("t", "s", "d1", a, true).expect("bootstrap");
        assert!(!reg.revoke("t", "s", "nope"), "unknown device");
        assert!(!reg.revoke("t", "other", "d1"), "other seat");
        assert!(reg.get("t", "s", "d1").is_some());
        assert!(reg.revoke("t", "s", "d1"));
        assert!(!reg.revoke("t", "s", "d1"), "already revoked");
        assert!(reg.get("t", "s", "d1").is_none());
        // Cannot come back, even with the same key.
        assert!(reg.register("t", "s", "d1", a, false).is_err());
        // Losing the last device does not reopen bootstrap enrolment.
        assert!(reg.register("t", "s", "d2", b, true).is_err());
        // An authorized replacement still fits under the active limit.
        reg.register("t", "s", "d2", b, false).expect("replacement");
    }

    #[test]
    fn erased_seat_keeps_tombstones_for_the_grace_period_then_forgets() {
        let reg = InMemoryDeviceRegistry::new(4);
        let a = SigningKey::generate(&mut OsRng).verifying_key();
        let b = SigningKey::generate(&mut OsRng).verifying_key();
        reg.register("t", "s", "d1", a, true).expect("bootstrap");
        reg.register("t", "s", "d2", b, false).expect("second");
        reg.register("t", "other", "d1", a, true)
            .expect("other seat");
        assert_eq!(reg.erase_seat("t", "s", 1_000).expect("erase"), 2);
        assert!(reg.get("t", "s", "d1").is_none());
        assert!(reg.get("t", "s", "d2").is_none());
        assert!(
            reg.get("t", "other", "d1").is_some(),
            "other seat untouched"
        );
        // Nothing can be registered during the grace period.
        for (id, bootstrap) in [("d1", false), ("d3", true), ("d3", false)] {
            assert!(matches!(
                reg.register("t", "s", id, b, bootstrap),
                Err(CoreError::Forbidden(_))
            ));
        }
        assert_eq!(reg.erase_seat("t", "s", 2_000).expect("again"), 0);
        // Not yet due.
        assert_eq!(reg.purge_erased(2_000 + SEAT_ERASE_GRACE_MS - 1), 0);
        assert!(reg.register("t", "s", "d3", b, false).is_err());
        // Due: everything about the seat is gone.
        assert_eq!(reg.purge_erased(2_000 + SEAT_ERASE_GRACE_MS), 1);
        assert!(reg
            .revoked
            .iter()
            .all(|e| !e.key().starts_with("t\u{0}s\u{0}")));
        assert!(reg.per_seat.get("t/s").is_none());
        assert!(reg.get("t", "other", "d1").is_some());
        // A fresh account on the same ids may enrol again.
        reg.register("t", "s", "d1", a, true).expect("after purge");
        // An erased seat with no devices also refuses enrolment in the window.
        reg.erase_seat("t", "empty", 0).expect("erase empty");
        assert!(reg.register("t", "empty", "d1", a, false).is_err());
    }

    #[test]
    fn surface_claim_defaults_to_desktop_and_reaches_context() {
        let parsed: SeatClaims =
            serde_json::from_str(r#"{"iss":"i","aud":"a","sub":"s","tid":"t","exp":1}"#)
                .expect("parse");
        assert_eq!(parsed.surface, CellPool::Desktop);
        let f = fixture();
        let mut claims = seat(NOW / 1000 + 600);
        claims.surface = CellPool::Saas;
        let bearer = mint_seat_jwt(&f.issuer, "k1", &claims);
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let path = "/v1/devices/register";
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        f.auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW,
            )
            .expect("register");
        let path = "/v1/workflows/start";
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        let ctx = f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", path, NOW)
            .expect("auth");
        assert_eq!(ctx.pool, CellPool::Saas);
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
            .register_device(&sc, &bearer, Some(&p), None, "POST", path, &reg, NOW)
            .is_err());
    }

    fn reg_req(id: &str, k: &SigningKey) -> RegisterDeviceRequest {
        RegisterDeviceRequest {
            device_id: id.into(),
            public_key: b64e(k.verifying_key().as_bytes()),
            label: None,
        }
    }

    #[test]
    fn stolen_bearer_cannot_enrol_attacker_device() {
        let f = fixture();
        let bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 600));
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let path = "/v1/devices/register";
        // Legitimate first device bootstraps.
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        f.auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW,
            )
            .expect("bootstrap");

        // Attacker holding only the bearer tries to add their own key.
        let attacker = SigningKey::generate(&mut OsRng);
        let p = dpop_proof(&attacker, "evil", "POST", path, &bearer, NOW);
        let r = f.auth.register_device(
            &sc,
            &bearer,
            Some(&p),
            None,
            "POST",
            path,
            &reg_req("evil", &attacker),
            NOW,
        );
        assert!(matches!(r, Err(CoreError::Unauthorized(_))));
        // ...and cannot authorize itself.
        let p = dpop_proof(&attacker, "evil", "POST", path, &bearer, NOW);
        let a = dpop_proof(&attacker, "evil", "POST", path, &bearer, NOW);
        let r = f.auth.register_device(
            &sc,
            &bearer,
            Some(&p),
            Some(&a),
            "POST",
            path,
            &reg_req("evil", &attacker),
            NOW,
        );
        assert!(r.is_err());

        // A plain request proof from the registered device is not an approval.
        let laptop = SigningKey::generate(&mut OsRng);
        let p = dpop_proof(&laptop, "dev-2", "POST", path, &bearer, NOW);
        let a = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        assert!(f
            .auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                Some(&a),
                "POST",
                path,
                &reg_req("dev-2", &laptop),
                NOW
            )
            .is_err());
        // An approval for a *different* key cannot be redirected to the attacker.
        let p = dpop_proof(&attacker, "dev-2", "POST", path, &bearer, NOW);
        let a = dpop_authorizer_proof(
            &f.device,
            "dev-1",
            "POST",
            path,
            &bearer,
            NOW,
            "dev-2",
            &laptop.verifying_key(),
        );
        assert!(f
            .auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                Some(&a),
                "POST",
                path,
                &reg_req("dev-2", &attacker),
                NOW
            )
            .is_err());
        // A second device explicitly approved by the registered one succeeds.
        let p = dpop_proof(&laptop, "dev-2", "POST", path, &bearer, NOW);
        let a = dpop_authorizer_proof(
            &f.device,
            "dev-1",
            "POST",
            path,
            &bearer,
            NOW,
            "dev-2",
            &laptop.verifying_key(),
        );
        f.auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                Some(&a),
                "POST",
                path,
                &reg_req("dev-2", &laptop),
                NOW,
            )
            .expect("authorized second device");

        // Idempotent re-registration of an existing device needs no authorizer.
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW + 1);
        assert!(f
            .auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW + 1
            )
            .is_ok());
    }

    #[test]
    fn cnf_binds_bearer_to_one_device_key() {
        let f = fixture();
        let mut claims = seat(NOW / 1000 + 600);
        claims.sub = "seat-cnf".into();
        claims.cnf = Some(Confirmation {
            jkt: key_thumbprint(&f.device.verifying_key()),
        });
        let bearer = mint_seat_jwt(&f.issuer, "k1", &claims);
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let path = "/v1/devices/register";
        let other = SigningKey::generate(&mut OsRng);
        let p = dpop_proof(&other, "dev-x", "POST", path, &bearer, NOW);
        assert!(f
            .auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-x", &other),
                NOW
            )
            .is_err());
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        f.auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW,
            )
            .expect("bound key registers");
        let p = dpop_proof(
            &f.device,
            "dev-1",
            "POST",
            "/v1/workflows/start",
            &bearer,
            NOW,
        );
        assert!(f
            .auth
            .verify_device(&sc, &bearer, Some(&p), "POST", "/v1/workflows/start", NOW)
            .is_ok());
    }

    #[test]
    fn require_cnf_policy_blocks_first_device_squatting() {
        let mut f = fixture();
        f.auth.bootstrap = BootstrapPolicy::RequireCnf;
        let path = "/v1/devices/register";
        // Bearer without cnf: nobody can bootstrap, so a thief cannot squat.
        let bearer = mint_seat_jwt(&f.issuer, "k1", &seat(NOW / 1000 + 600));
        let sc = f.auth.verify_seat(&bearer, NOW).expect("seat");
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bearer, NOW);
        assert!(f
            .auth
            .register_device(
                &sc,
                &bearer,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW
            )
            .is_err());
        // Key-bound bearer from the identity service: the owner's key enrols.
        let mut claims = seat(NOW / 1000 + 600);
        claims.cnf = Some(Confirmation {
            jkt: key_thumbprint(&f.device.verifying_key()),
        });
        let bound = mint_seat_jwt(&f.issuer, "k1", &claims);
        let sc = f.auth.verify_seat(&bound, NOW).expect("seat");
        let p = dpop_proof(&f.device, "dev-1", "POST", path, &bound, NOW);
        f.auth
            .register_device(
                &sc,
                &bound,
                Some(&p),
                None,
                "POST",
                path,
                &reg_req("dev-1", &f.device),
                NOW,
            )
            .expect("bound bootstrap");
    }
}
