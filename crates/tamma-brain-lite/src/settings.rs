//! Lite configuration, read from Worker vars and secrets (or a test map).

use std::collections::HashMap;

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    limits::{AnomalyConfig, RateConfig},
    pack::parse_pubkeys,
    token::TokenCodec,
    util::b64d,
    watermark::Watermarker,
};

/// Lite seals run tokens with key ids 128–255; the Hetzner gateway uses 0–127.
/// The router sends a token to Lite by this one byte.
pub const LITE_MIN_TOKEN_KID: u8 = 128;

/// Lite defaults (free tier). Each can be overridden by a var.
pub const DEFAULT_RATE_PER_SECOND: f64 = 2.0;
pub const DEFAULT_RATE_BURST: u32 = 20;
pub const DEFAULT_MAX_DEVICES: u32 = 2;
/// 0 = no per-seat daily cap on run starts.
pub const DEFAULT_DAILY_RUN_STARTS: u32 = 0;
pub const IDEMPOTENCY_TTL_MS: u64 = 15 * 60_000;
/// Longer than any run token lives, so a stale token stays rejected.
pub const RETENTION_MS: u64 = 48 * 3_600_000;
/// Upper bound on a run, for `respond { resume_state }` (same as the gateway).
pub const RUN_TTL_MS: u64 = 24 * 3_600_000;
pub const DPOP_MAX_SKEW_MS: u64 = 60_000;

#[derive(Clone)]
pub struct LiteSettings {
    pub seat_issuer: String,
    pub seat_audience: String,
    pub seat_keys: HashMap<String, VerifyingKey>,
    pub token_keys: Vec<(u8, Vec<u8>)>,
    pub token_active_kid: u8,
    pub watermark_key: Vec<u8>,
    pub admin_token_sha256: Option<[u8; 32]>,
    pub pack_keys: Vec<VerifyingKey>,
    pub rate: RateConfig,
    pub anomaly: AnomalyConfig,
    pub max_devices: u32,
    pub daily_run_starts: u32,
    /// Lowest channel `seq` any seat accepts. Bumped with each publish so a
    /// seat that has never seen a channel cannot be served an older one.
    pub min_channel_seq: u64,
    /// Act as an older engine: versions that need a newer one wait, as after
    /// a gateway rollback. `None` is this build's engine.
    pub engine_cap: Option<u32>,
}

impl std::fmt::Debug for LiteSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material.
        f.debug_struct("LiteSettings")
            .field("seat_issuer", &self.seat_issuer)
            .field("seat_audience", &self.seat_audience)
            .field("seat_kids", &self.seat_keys.keys().collect::<Vec<_>>())
            .field("token_active_kid", &self.token_active_kid)
            .field("pack_keys", &self.pack_keys.len())
            .finish_non_exhaustive()
    }
}

fn kid_list(name: &str, raw: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|entry| {
            let (kid, b64) = entry
                .split_once(':')
                .ok_or_else(|| format!("{name}: expected kid:base64url"))?;
            let bytes = b64d(b64).ok_or_else(|| format!("{name}: invalid base64url"))?;
            Ok((kid.to_string(), bytes))
        })
        .collect()
}

fn parse_num<T: std::str::FromStr>(
    get: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: T,
) -> Result<T, String> {
    match get(name) {
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("{name} must be a number")),
        None => Ok(default),
    }
}

impl LiteSettings {
    /// Read settings. `get` returns a var or secret by name.
    ///
    /// | Name | Meaning |
    /// |---|---|
    /// | `SEAT_ISSUER`, `SEAT_AUDIENCE` | Expected seat JWT `iss` / `aud` |
    /// | `SEAT_PUBKEYS` | `kid:base64url,...` seat issuer keys |
    /// | `TOKEN_KEYS` (secret) | `kid:base64url,...` 32-byte run-token keys, kid 128–255 |
    /// | `TOKEN_ACTIVE_KID` | kid used to seal new tokens |
    /// | `WATERMARK_KEY` (secret) | base64url, ≥ 32 bytes |
    /// | `ADMIN_TOKEN_SHA256` (secret) | hex SHA-256 of the admin bearer (same as the gateway's) |
    /// | `PACK_PUBKEYS` | base64url Ed25519 keys trusted for packs and the channel |
    /// | `RATE_PER_SECOND`, `RATE_BURST`, `MAX_DEVICES`, `DAILY_RUN_STARTS` | limits |
    /// | `MIN_CHANNEL_SEQ` | lowest channel `seq` accepted (required; ≥ 1) |
    /// | `ENGINE_CAP` | act as this older engine version (optional; never raises it) |
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let req = |n: &str| {
            get(n)
                .filter(|v| !v.trim().is_empty())
                .ok_or(format!("{n} is required"))
        };

        let mut seat_keys = HashMap::new();
        for (kid, bytes) in kid_list("SEAT_PUBKEYS", &req("SEAT_PUBKEYS")?)? {
            let raw: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "SEAT_PUBKEYS: keys must be 32 bytes".to_string())?;
            let key = VerifyingKey::from_bytes(&raw)
                .map_err(|_| "SEAT_PUBKEYS: invalid key".to_string())?;
            seat_keys.insert(kid, key);
        }

        let mut token_keys = Vec::new();
        for (kid, bytes) in kid_list("TOKEN_KEYS", &req("TOKEN_KEYS")?)? {
            let kid: u8 = kid
                .parse()
                .map_err(|_| "TOKEN_KEYS: kid must be 128-255".to_string())?;
            if kid < LITE_MIN_TOKEN_KID {
                return Err("TOKEN_KEYS: Lite key ids must be 128-255".into());
            }
            token_keys.push((kid, bytes));
        }
        let token_active_kid: u8 = req("TOKEN_ACTIVE_KID")?
            .trim()
            .parse()
            .map_err(|_| "TOKEN_ACTIVE_KID must be 128-255".to_string())?;
        if token_active_kid < LITE_MIN_TOKEN_KID {
            return Err("TOKEN_ACTIVE_KID must be 128-255".into());
        }

        let watermark_key = b64d(req("WATERMARK_KEY")?.trim())
            .filter(|b| b.len() >= 32)
            .ok_or("WATERMARK_KEY must be base64url of at least 32 bytes")?;

        // Required: the sign-in service revokes devices on both engines with
        // the same admin credential, and a revoke Lite cannot authorize would
        // leave a stolen device working here.
        let admin_token_sha256 = {
            let h = req("ADMIN_TOKEN_SHA256")?;
            let b =
                hex::decode(h.trim()).map_err(|_| "ADMIN_TOKEN_SHA256 must be hex".to_string())?;
            Some(
                b.try_into()
                    .map_err(|_| "ADMIN_TOKEN_SHA256 must be 32 bytes".to_string())?,
            )
        };

        let pack_keys = parse_pubkeys(&req("PACK_PUBKEYS")?).map_err(|e| e.to_string())?;
        if pack_keys.is_empty() {
            return Err("PACK_PUBKEYS is required".into());
        }

        let s = Self {
            seat_issuer: get("SEAT_ISSUER").unwrap_or_else(|| "tamma-desktop-id".into()),
            seat_audience: get("SEAT_AUDIENCE").unwrap_or_else(|| "tamma-brain".into()),
            seat_keys,
            token_keys,
            token_active_kid,
            watermark_key,
            admin_token_sha256,
            pack_keys,
            rate: RateConfig {
                burst: parse_num(get, "RATE_BURST", DEFAULT_RATE_BURST)?,
                per_second: parse_num(get, "RATE_PER_SECOND", DEFAULT_RATE_PER_SECOND)?,
            },
            anomaly: AnomalyConfig::default(),
            max_devices: parse_num(get, "MAX_DEVICES", DEFAULT_MAX_DEVICES)?,
            daily_run_starts: parse_num(get, "DAILY_RUN_STARTS", DEFAULT_DAILY_RUN_STARTS)?,
            min_channel_seq: req("MIN_CHANNEL_SEQ")?
                .trim()
                .parse()
                .ok()
                .filter(|n: &u64| *n >= 1)
                .ok_or("MIN_CHANNEL_SEQ must be a positive integer")?,
            engine_cap: get("ENGINE_CAP")
                .map(|v| v.trim().parse().ok().filter(|n: &u32| *n >= 1))
                .map(|v| v.ok_or("ENGINE_CAP must be a positive integer"))
                .transpose()?,
        };
        // Fail at startup, not on the first request.
        s.token_codec()?;
        s.watermarker()?;
        Ok(s)
    }

    pub fn token_codec(&self) -> Result<TokenCodec, String> {
        TokenCodec::new(self.token_keys.clone(), self.token_active_kid).map_err(|e| e.to_string())
    }

    pub fn watermarker(&self) -> Result<Watermarker, String> {
        Watermarker::new(&self.watermark_key).ok_or_else(|| "invalid WATERMARK_KEY".to_string())
    }
}
