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
//! | `TAMMA_BRAIN_PACK_DIR` | Signed pack directory of the `pack` backend (required outside dev mode; `elsa_cells` ignores it: cells have their own flows) |
//! | `TAMMA_BRAIN_PACK_PUBKEYS` | Comma-separated base64url Ed25519 pack signing keys |
//! | `TAMMA_BRAIN_ADMIN_TOKEN_SHA256` | Hex SHA-256 of the admin bearer (enables admin API) |
//! | `TAMMA_BRAIN_DEVICE_BOOTSTRAP` | `cnf` (default outside dev mode: first device must match the seat token's `cnf.jkt`) or `first-device` |
//! | `TAMMA_BRAIN_RATE_BURST` / `TAMMA_BRAIN_RATE_PER_SEC` | Per-seat token bucket |
//! | `TAMMA_BRAIN_TEST_SEAT_RATE_BURST` / `TAMMA_BRAIN_TEST_SEAT_RATE_PER_SEC` | Extra, stricter bucket for owner-made test seats (default 30 / 5) |
//! | `TAMMA_BRAIN_BACKEND` | `pack` (default) or `elsa_cells` |
//! | `TAMMA_BRAIN_CELLS_DESKTOP` / `TAMMA_BRAIN_CELLS_SAAS` | `cell_id=base_url,...` initial cells of each pool |
//! | `TAMMA_BRAIN_CELL_KEY_DESKTOP` / `TAMMA_BRAIN_CELL_KEY_SAAS` | base64url (≥ 32 bytes) HMAC service key per pool (must differ) |
//! | `TAMMA_BRAIN_CELL_TIMEOUT_MS` / `TAMMA_BRAIN_CELL_CONNECT_TIMEOUT_MS` | Cell request / connect timeout (default 5000 / 1000) |
//! | `TAMMA_BRAIN_CELL_H2C` | `1` = HTTP/2 prior knowledge for plaintext cells |
//! | `TAMMA_BRAIN_REDIS_URL` | `redis://` / `rediss://` URL; enables the shared multi-replica stores (never logged) |
//! | `TAMMA_BRAIN_REDIS_PREFIX` | Key prefix (default `tamma:brain:v1`) |
//! | `TAMMA_BRAIN_REDIS_POOL_SIZE` | Max Redis connections per replica (default 16) |
//! | `TAMMA_BRAIN_REDIS_TIMEOUT_MS` | Redis connect / command timeout (default 500) |
//! | `TAMMA_BRAIN_CELL_SYNC_MS` | Cell registry poll interval with Redis (default 1000; one `GET` when unchanged) |
//! | `GH_APP_*` | The Tamma Desktop GitHub App; see [`crate::github`] (each endpoint answers 503 until its secrets are set) |
//!
//! With `TAMMA_BRAIN_REDIS_URL` set, the DPoP replay store, idempotency store,
//! device registry, tenant → cell pins and the cell registry (cell list +
//! `active`/`draining`/`offline` status) all live in Redis, so any number of
//! gateway replicas can run behind a load balancer and an admin cell call on
//! any replica reaches all of them. `TAMMA_BRAIN_CELLS_*` then only *seeds*
//! cells that are not registered yet; it never re-activates a draining or
//! offline cell. Startup fails (closed) if
//! Redis does not answer `PING`, and `/readyz` reports `redis_ok`. Without it
//! the in-memory defaults are used, which are only correct for one replica.

use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    auth::{
        BootstrapPolicy, DeviceRegistry, InMemoryDeviceRegistry, ReplayCache, ReplayStore,
        SeatVerifier,
    },
    cells::{CellDirectory, CellServiceKey},
    limits::{AnomalyConfig, RateConfig},
    pack::{load_signed_pack_dir, parse_pubkeys, CompiledPack},
    store::{IdempotencyStore, InMemoryIdempotencyStore, TracingAuditBackend},
    token::TokenCodec,
    util::b64d,
    watermark::Watermarker,
};

use tamma_brain_protocol::{admin::AdminRegisterCellRequest, CellPool};
use tamma_brain_redis::{RedisConfig, RedisStores, StoreSettings};

use crate::{
    backend::{build_cell_http_client, ElsaCellSettings},
    state::{system_clock, BackendChoice, BrainSettings, ReadinessCheck, ServedPacks},
};

/// Cached idempotent responses live this long.
const IDEMPOTENCY_TTL_MS: u64 = 15 * 60_000;
const MAX_DEVICES_PER_SEAT: u32 = 8;

pub struct ServerConfig {
    pub addr: SocketAddr,
    pub settings: BrainSettings,
    /// `true` when the shared Redis stores are active (multi-replica safe).
    pub shared_stores: bool,
    /// How often to poll the shared cell registry (`None` without Redis).
    pub cell_sync_every: Option<Duration>,
}

/// Build the shared Redis stores from `TAMMA_BRAIN_REDIS_*`, or `None` when
/// `TAMMA_BRAIN_REDIS_URL` is unset. Requires a successful startup `PING`.
pub fn redis_from_env() -> Result<Option<RedisStores>, String> {
    let Some(url) = var("TAMMA_BRAIN_REDIS_URL") else {
        return Ok(None);
    };
    let mut cfg = RedisConfig::new(url).with_timeout(Duration::from_millis(parse_ms(
        "TAMMA_BRAIN_REDIS_TIMEOUT_MS",
        500,
    )?));
    if let Some(prefix) = var("TAMMA_BRAIN_REDIS_PREFIX") {
        cfg = cfg.with_prefix(prefix);
    }
    if let Some(n) = var("TAMMA_BRAIN_REDIS_POOL_SIZE") {
        cfg = cfg.with_pool_size(
            n.parse()
                .map_err(|_| "TAMMA_BRAIN_REDIS_POOL_SIZE must be an integer".to_string())?,
        );
    }
    let tls = cfg.is_tls();
    let stores = RedisStores::connect(
        &cfg,
        StoreSettings {
            idempotency_ttl_ms: IDEMPOTENCY_TTL_MS,
            max_devices_per_seat: MAX_DEVICES_PER_SEAT,
            ..StoreSettings::default()
        },
    )
    .map_err(|e| e.to_string())?;
    tracing::info!(
        tls,
        prefix = stores.shared.keys().prefix(),
        pool_size = cfg.pool_size,
        "shared redis stores enabled"
    );
    Ok(Some(stores))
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

fn parse_ms(name: &str, default: u64) -> Result<u64, String> {
    match var(name) {
        Some(v) => v
            .parse()
            .ok()
            .filter(|ms| *ms > 0)
            .ok_or_else(|| format!("{name} must be a positive integer")),
        None => Ok(default),
    }
}

/// `cell_id=base_url,...` for one pool. Each cell is *seeded*: inserted only
/// if not registered yet, so a restarting or newly autoscaled replica never
/// overrides a drain or offline made through the admin API.
fn load_cells(dir: &CellDirectory, name: &str, pool: CellPool) -> Result<usize, String> {
    let Some(raw) = var(name) else {
        return Ok(0);
    };
    let mut n = 0;
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (id, url) = entry
            .split_once('=')
            .ok_or_else(|| format!("{name}: expected cell_id=base_url"))?;
        dir.seed_cell(&AdminRegisterCellRequest {
            cell_id: id.trim().to_string(),
            pool,
            base_url: url.trim().to_string(),
            region: String::new(),
            weight: 100,
            max_tenants: 0,
        })
        .map_err(|e| format!("{name}: {e}"))?;
        n += 1;
    }
    Ok(n)
}

fn cell_key(name: &str) -> Result<Option<(CellServiceKey, [u8; 32])>, String> {
    match var(name) {
        Some(v) => {
            let material = b64d(&v).ok_or_else(|| format!("{name} must be base64url"))?;
            let key = CellServiceKey::new(&material)
                .ok_or_else(|| format!("{name} must be at least 32 bytes"))?;
            Ok(Some((key, tamma_brain_core::util::sha256(&[&material]))))
        }
        None => Ok(None),
    }
}

/// The packs of the `pack` backend.
///
/// The embedded reference packs run the newest version (v2-only Lite flows)
/// with every older one draining, so v1 clients (on 1.0.0) and runs pinned to
/// older versions keep working. A signed `reference` pack with v2-only
/// workflows gets the same v1 companion. Any other pack id has no public v1
/// counterpart: its v2-only workflows answer v1 clients with "update
/// required", which is logged here.
fn served_packs(
    dev: bool,
    dir: Option<&Path>,
    keys: &[VerifyingKey],
) -> Result<ServedPacks, String> {
    let Some(dir) = dir else {
        if !dev {
            return Err("TAMMA_BRAIN_PACK_DIR is required outside dev mode".into());
        }
        let mut packs = CompiledPack::embedded("reference").map_err(|e| e.to_string())?;
        let active = packs.remove(0);
        return Ok(ServedPacks {
            active,
            draining: packs,
        });
    };
    let active = load_signed_pack_dir(dir, keys)
        .map_err(|e| format!("failed to load signed pack: {e:?}"))?;
    // Published versions stay loadable: every embedded version of the same
    // pack drains beside the signed one, so runs pinned before a restart or
    // upgrade finish on their version.
    let draining = embedded_companions(&active)?;
    if active.needs_v1_companion() && !draining.iter().any(|p| !p.needs_v1_companion()) {
        tracing::warn!(
            pack = %active.version_tag,
            "pack has v2-only workflows and no v1 companion; v1 clients get 'update required' for them"
        );
    }
    Ok(ServedPacks { active, draining })
}

fn backend_from_env(
    dev: bool,
    cells: &CellDirectory,
    pack_dir: Option<&Path>,
    pack_keys: &[VerifyingKey],
) -> Result<BackendChoice, String> {
    match var("TAMMA_BRAIN_BACKEND").as_deref() {
        None | Some("pack") => Ok(BackendChoice::Pack(Box::new(served_packs(
            dev, pack_dir, pack_keys,
        )?))),
        Some("elsa_cells") => {
            let desktop = cell_key("TAMMA_BRAIN_CELL_KEY_DESKTOP")?;
            let saas = cell_key("TAMMA_BRAIN_CELL_KEY_SAAS")?;
            if let (Some((_, a)), Some((_, b))) = (&desktop, &saas) {
                if tamma_brain_core::util::ct_eq(a, b) {
                    return Err(
                        "Desktop and SaaS cell service keys must differ (pool isolation)".into(),
                    );
                }
            }
            let n_desktop = load_cells(cells, "TAMMA_BRAIN_CELLS_DESKTOP", CellPool::Desktop)?;
            let n_saas = load_cells(cells, "TAMMA_BRAIN_CELLS_SAAS", CellPool::Saas)?;
            if (n_desktop > 0 && desktop.is_none()) || (n_saas > 0 && saas.is_none()) {
                return Err("every pool with cells needs its TAMMA_BRAIN_CELL_KEY_*".into());
            }
            if !dev && desktop.is_none() && saas.is_none() {
                return Err("elsa_cells backend requires at least one cell pool key".into());
            }
            let http = build_cell_http_client(
                Duration::from_millis(parse_ms("TAMMA_BRAIN_CELL_CONNECT_TIMEOUT_MS", 1_000)?),
                Duration::from_millis(parse_ms("TAMMA_BRAIN_CELL_TIMEOUT_MS", 5_000)?),
                var("TAMMA_BRAIN_CELL_H2C").is_some_and(|v| v == "1"),
            )?;
            let mut settings = ElsaCellSettings::new(http);
            settings.desktop_key = desktop.map(|(k, _)| k);
            settings.saas_key = saas.map(|(k, _)| k);
            tracing::info!(
                desktop_cells = n_desktop,
                saas_cells = n_saas,
                "elsa_cells backend enabled"
            );
            Ok(BackendChoice::ElsaCells(Box::new(settings)))
        }
        Some(_) => Err("TAMMA_BRAIN_BACKEND must be `pack` or `elsa_cells`".into()),
    }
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
                // Key ids 128-255 belong to Lite: the brain.tamma.dev router
                // sends any token with such a key id to the Lite Worker.
                let kid: u8 = kid
                    .parse()
                    .ok()
                    .filter(|k| *k < 128)
                    .ok_or_else(|| "TAMMA_BRAIN_TOKEN_KEYS: kid must be 0-127".to_string())?;
                material.push((kid, bytes));
            }
            let active: u8 = var("TAMMA_BRAIN_TOKEN_ACTIVE_KID")
                .ok_or("TAMMA_BRAIN_TOKEN_ACTIVE_KID is required with TAMMA_BRAIN_TOKEN_KEYS")?
                .parse()
                .ok()
                .filter(|k| *k < 128)
                .ok_or_else(|| "TAMMA_BRAIN_TOKEN_ACTIVE_KID must be 0-127".to_string())?;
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

        let mut test_seat_rate = RateConfig::TEST_SEAT;
        if let Some(v) = var("TAMMA_BRAIN_TEST_SEAT_RATE_BURST") {
            test_seat_rate.burst = v
                .parse()
                .map_err(|_| "TAMMA_BRAIN_TEST_SEAT_RATE_BURST must be an integer".to_string())?;
        }
        if let Some(v) = var("TAMMA_BRAIN_TEST_SEAT_RATE_PER_SEC") {
            test_seat_rate.per_second = v
                .parse()
                .map_err(|_| "TAMMA_BRAIN_TEST_SEAT_RATE_PER_SEC must be a number".to_string())?;
        }

        let redis = redis_from_env()?;
        let shared_stores = redis.is_some();
        let cells = Arc::new(match &redis {
            Some(r) => CellDirectory::with_registry(r.pins.clone(), r.cells.clone()),
            None => CellDirectory::default(),
        });
        let cell_sync_every = match &redis {
            Some(_) => {
                // Load what other replicas registered before seeding.
                cells
                    .sync_from_registry()
                    .map_err(|e| format!("cell registry: {e}"))?;
                Some(Duration::from_millis(parse_ms(
                    "TAMMA_BRAIN_CELL_SYNC_MS",
                    1_000,
                )?))
            }
            None => None,
        };
        let backend = backend_from_env(dev, &cells, pack_dir.as_deref(), &pack_keys)?;

        // Shared Redis stores when configured; otherwise per-process
        // defaults, correct only for a single replica.
        let readiness: Vec<ReadinessCheck> = match &redis {
            Some(r) => {
                let shared = r.shared.clone();
                vec![ReadinessCheck::new("redis", move || shared.ping())]
            }
            None => Vec::new(),
        };
        let devices: Arc<dyn DeviceRegistry> = match &redis {
            Some(r) => r.devices.clone(),
            None => Arc::new(InMemoryDeviceRegistry::new(MAX_DEVICES_PER_SEAT)),
        };
        let replay_store: Arc<dyn ReplayStore> = match &redis {
            Some(r) => r.replay.clone(),
            None => Arc::new(ReplayCache::new(500_000)),
        };
        let idempotency: Arc<dyn IdempotencyStore> = match &redis {
            Some(r) => r.idempotency.clone(),
            None => Arc::new(InMemoryIdempotencyStore::new(IDEMPOTENCY_TTL_MS)),
        };

        let github_store: Arc<dyn tamma_brain_core::github::GitHubStore> = match &redis {
            Some(r) => r.github.clone(),
            None => Arc::new(tamma_brain_core::github::InMemoryGitHubStore::default()),
        };
        let github = crate::github::GitHubSettings::from_env(github_store)?;

        Ok(Self {
            addr,
            settings: BrainSettings {
                backend,
                cells,
                tokens,
                watermark,
                seats,
                devices,
                device_bootstrap,
                rate,
                test_seat_rate,
                anomaly: AnomalyConfig::default(),
                dpop_max_skew_ms: 60_000,
                replay_store,
                idempotency,
                audit_backend: Arc::new(TracingAuditBackend),
                admin_token_sha256,
                pack_keys,
                pack_dir,
                clock: system_clock(),
                readiness,
                github,
            },
            shared_stores,
            cell_sync_every,
        })
    }
}

/// Every embedded version of `pack`'s pack id except `pack` itself (none for
/// a pack id this binary does not embed), newest first.
pub(crate) fn embedded_companions(pack: &CompiledPack) -> Result<Vec<CompiledPack>, String> {
    Ok(CompiledPack::embedded_all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|p| p.pack_id == pack.pack_id && p.version_tag != pack.version_tag)
        .collect())
}

#[cfg(test)]
mod companion_tests {
    use super::*;

    #[test]
    fn a_signed_pack_keeps_every_other_embedded_version_loadable() {
        // A restart on a signed reference pack keeps runs pinned to any
        // other published (embedded) version resolvable.
        let signed = CompiledPack::reference().expect("reference");
        let tags: Vec<String> = embedded_companions(&signed)
            .expect("companions")
            .into_iter()
            .map(|p| p.version_tag)
            .collect();
        let all: Vec<String> = CompiledPack::embedded("reference")
            .expect("embedded")
            .into_iter()
            .map(|p| p.version_tag)
            .filter(|t| *t != signed.version_tag)
            .collect();
        assert_eq!(tags, all);
        assert!(tags.contains(&"reference@1.1.0".to_string()));
        assert!(tags.contains(&"reference@1.0.0".to_string()));
        // A pack id this binary does not embed has none.
        let mut v: serde_json::Value =
            serde_json::from_str(tamma_brain_core::pack::REFERENCE_PACK_JSON).expect("json");
        v["pack_id"] = "acme-private".into();
        let acme = CompiledPack::compile(&v.to_string(), &|_| None).expect("compile");
        assert!(embedded_companions(&acme).expect("none").is_empty());
    }
}
