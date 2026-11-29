//! Environment configuration. Secret values are never logged or `Debug`-printed.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `TAMMA_BRAIN_ADDR` | Listen address (default `0.0.0.0:8080`) |
//! | `TAMMA_BRAIN_DEV_MODE` | `1` generates ephemeral token/watermark keys and allows the reference pack |
//! | `TAMMA_BRAIN_SEAT_ISSUER` / `TAMMA_BRAIN_SEAT_AUDIENCE` | Expected seat JWT `iss` / `aud` |
//! | `TAMMA_BRAIN_SEAT_PUBKEYS` | `kid:base64url,...` Ed25519 seat issuer keys (required) |
//! | `TAMMA_BRAIN_TOKEN_KEYS` | `kid:base64url,...` 32-byte run-token keys |
//! | `TAMMA_BRAIN_TOKEN_ACTIVE_KID` | Key id used for sealing |
//! | `TAMMA_BRAIN_WATERMARK_KEY` | base64url, ≥ 32 bytes |
//! | `TAMMA_BRAIN_PACK_DIR` | Signed external pack directory (required outside dev mode) |
//! | `TAMMA_BRAIN_PACK_PUBKEYS` | Comma-separated base64url Ed25519 pack signing keys |
//! | `TAMMA_BRAIN_ADMIN_TOKEN_SHA256` | Hex SHA-256 of the admin bearer (enables admin API) |
//! | `TAMMA_BRAIN_DEVICE_BOOTSTRAP` | `cnf` (default outside dev mode: first device must match the seat token's `cnf.jkt`) or `first-device` |
//! | `TAMMA_BRAIN_RATE_BURST` / `TAMMA_BRAIN_RATE_PER_SEC` | Per-seat token bucket |

use std::{collections::HashMap, env, net::SocketAddr, path::PathBuf, sync::Arc};

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    auth::{BootstrapPolicy, InMemoryDeviceRegistry, ReplayCache, SeatVerifier},
    limits::{AnomalyConfig, RateConfig},
    pack::{load_signed_pack_dir, parse_pubkeys, CompiledPack},
    store::{InMemoryIdempotencyStore, TracingAuditBackend},
    token::TokenCodec,
    util::b64d,
    watermark::Watermarker,
};

use crate::state::{system_clock, BrainSettings};

pub struct ServerConfig {
    pub addr: SocketAddr,
    pub settings: BrainSettings,
}

fn var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_kid_list(name: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let Some(raw) = var(name) else {
        return Ok(Vec::new());
    };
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

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        let dev =
            var("TAMMA_BRAIN_DEV_MODE").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let addr: SocketAddr = var("TAMMA_BRAIN_ADDR")
            .unwrap_or_else(|| "0.0.0.0:8080".into())
            .parse()
            .map_err(|_| "TAMMA_BRAIN_ADDR: invalid socket address".to_string())?;

        // Seat issuer keys.
        let mut seat_keys = HashMap::new();
        for (kid, bytes) in parse_kid_list("TAMMA_BRAIN_SEAT_PUBKEYS")? {
            let raw: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "TAMMA_BRAIN_SEAT_PUBKEYS: keys must be 32 bytes".to_string())?;
            let key = VerifyingKey::from_bytes(&raw)
                .map_err(|_| "TAMMA_BRAIN_SEAT_PUBKEYS: invalid key".to_string())?;
            seat_keys.insert(kid, key);
        }
        if seat_keys.is_empty() {
            return Err("TAMMA_BRAIN_SEAT_PUBKEYS is required".into());
        }
        let seats = SeatVerifier::new(
            var("TAMMA_BRAIN_SEAT_ISSUER").unwrap_or_else(|| "tamma-id".into()),
            var("TAMMA_BRAIN_SEAT_AUDIENCE").unwrap_or_else(|| "tamma-brain".into()),
            seat_keys,
        );

        // Run-token keys.
        let token_material = parse_kid_list("TAMMA_BRAIN_TOKEN_KEYS")?;
        let tokens = if token_material.is_empty() {
            if !dev {
                return Err("TAMMA_BRAIN_TOKEN_KEYS is required outside dev mode".into());
            }
            tracing::warn!(
                "dev mode: using an ephemeral run-token key (tokens will not survive restarts)"
            );
            TokenCodec::generate(1)
        } else {
            let mut material = Vec::new();
            for (kid, bytes) in token_material {
                let kid: u8 = kid
                    .parse()
                    .map_err(|_| "TAMMA_BRAIN_TOKEN_KEYS: kid must be 0-255".to_string())?;
                material.push((kid, bytes));
            }
            let active: u8 = var("TAMMA_BRAIN_TOKEN_ACTIVE_KID")
                .ok_or("TAMMA_BRAIN_TOKEN_ACTIVE_KID is required with TAMMA_BRAIN_TOKEN_KEYS")?
                .parse()
                .map_err(|_| "TAMMA_BRAIN_TOKEN_ACTIVE_KID must be 0-255".to_string())?;
            TokenCodec::new(material, active).map_err(|e| e.to_string())?
        };

        let watermark = match var("TAMMA_BRAIN_WATERMARK_KEY") {
            Some(v) => b64d(&v)
                .and_then(|b| Watermarker::new(&b))
                .ok_or("TAMMA_BRAIN_WATERMARK_KEY must be base64url of at least 32 bytes")?,
            None if dev => {
                tracing::warn!("dev mode: using an ephemeral watermark key");
                Watermarker::generate()
            }
            None => return Err("TAMMA_BRAIN_WATERMARK_KEY is required outside dev mode".into()),
        };

        let pack_keys = match var("TAMMA_BRAIN_PACK_PUBKEYS") {
            Some(list) => parse_pubkeys(&list).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        let pack_dir = var("TAMMA_BRAIN_PACK_DIR").map(PathBuf::from);
        let initial_pack = match &pack_dir {
            Some(dir) => load_signed_pack_dir(dir, &pack_keys)
                .map_err(|e| format!("failed to load signed pack: {e:?}"))?,
            None if dev => CompiledPack::reference().map_err(|e| e.to_string())?,
            None => return Err("TAMMA_BRAIN_PACK_DIR is required outside dev mode".into()),
        };

        let admin_token_sha256 =
            match var("TAMMA_BRAIN_ADMIN_TOKEN_SHA256") {
                Some(h) => {
                    let raw = hex::decode(&h)
                        .map_err(|_| "TAMMA_BRAIN_ADMIN_TOKEN_SHA256 must be hex".to_string())?;
                    Some(raw.try_into().map_err(|_| {
                        "TAMMA_BRAIN_ADMIN_TOKEN_SHA256 must be 32 bytes".to_string()
                    })?)
                }
                None => None,
            };

        let device_bootstrap = match var("TAMMA_BRAIN_DEVICE_BOOTSTRAP").as_deref() {
            Some("cnf") => BootstrapPolicy::RequireCnf,
            Some("first-device") => BootstrapPolicy::AllowFirstDevice,
            Some(_) => {
                return Err("TAMMA_BRAIN_DEVICE_BOOTSTRAP must be `cnf` or `first-device`".into())
            }
            None if dev => BootstrapPolicy::AllowFirstDevice,
            None => BootstrapPolicy::RequireCnf,
        };

        let mut rate = RateConfig::default();
        if let Some(v) = var("TAMMA_BRAIN_RATE_BURST") {
            rate.burst = v
                .parse()
                .map_err(|_| "TAMMA_BRAIN_RATE_BURST must be an integer".to_string())?;
        }
        if let Some(v) = var("TAMMA_BRAIN_RATE_PER_SEC") {
            rate.per_second = v
                .parse()
                .map_err(|_| "TAMMA_BRAIN_RATE_PER_SEC must be a number".to_string())?;
        }

        Ok(Self {
            addr,
            settings: BrainSettings {
                tokens,
                watermark,
                seats,
                devices: Arc::new(InMemoryDeviceRegistry::new(8)),
                device_bootstrap,
                initial_pack,
                rate,
                anomaly: AnomalyConfig::default(),
                dpop_max_skew_ms: 60_000,
                // Per-process defaults: correct for a single replica. Inject
                // shared implementations before scaling out.
                replay_store: Arc::new(ReplayCache::new(500_000)),
                idempotency: Arc::new(InMemoryIdempotencyStore::new(15 * 60_000)),
                audit_backend: Arc::new(TracingAuditBackend),
                admin_token_sha256,
                pack_keys,
                pack_dir,
                clock: system_clock(),
            },
        })
    }
}
