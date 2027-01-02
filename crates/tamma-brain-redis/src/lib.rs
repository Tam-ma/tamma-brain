//! Redis-backed shared stores for multi-replica `tamma-brain` gateways.
//!
//! The per-process defaults in `tamma-brain-core` are only correct for a
//! single replica. Behind a load balancer, every replica must agree on:
//!
//! * which DPoP proof ids were already used ([`RedisReplayStore`]),
//! * which `(run, step)` was already answered and the per-run high-water mark
//!   ([`RedisIdempotencyStore`]),
//! * which devices are registered or revoked ([`RedisDeviceRegistry`]),
//! * where each tenant's new runs are placed ([`RedisTenantCellStore`]), and
//! * which cells exist and whether each is active, draining or offline
//!   ([`RedisCellRegistryStore`]).
//!
//! All multi-step updates are single atomic Lua scripts ([`scripts`]); keys
//! are namespaced under a configurable prefix ([`keys`]).
//!
//! # Failure policy (fail closed)
//!
//! A Redis error never weakens a security decision:
//!
//! | Store | On Redis error |
//! |---|---|
//! | replay | proof treated as replayed (`403 REPLAY`) |
//! | idempotency | `lookup`/`store` → `Conflict` (`409`); `high_water` → `u32::MAX` (stale) |
//! | devices | `get` → unknown device (`401`); `register` → `500`; `revoke` → `false` |
//! | pins | `get` → none; CAS → mismatch; `tenant_count` → `u64::MAX` (most loaded / full) — a new placement fails with `409` or `503` |
//! | cells | writes → `500` (nothing applied); sync → error, the replica keeps its last snapshot |
//!
//! Errors are logged with the operation name and error kind only — never
//! keys, proof ids, fingerprints, device keys or the Redis URL.
#![forbid(unsafe_code)]

pub mod github;
pub mod keys;
#[cfg(feature = "mock")]
pub mod mock;
pub mod pool;
pub mod scripts;

use std::sync::Arc;

use ed25519_dalek::VerifyingKey;
use redis::{RedisError, Script, Value};
use tamma_brain_core::{
    auth::{DeviceRegistry, ReplayStore, ERASED_SEAT_MARKER, SEAT_ERASE_GRACE_MS},
    cells::{CellRegistryStore, PinCasError, TenantCellStore},
    store::{
        ContinueCommitOutcome, ContinueHeadRaise, ContinueHeadRenew, ContinuePosition, IdemKey,
        IdemOutcome, IdempotencyStore, Op, PositionWrite, RunHead, RunMark, RunPosition,
        StoreUnavailable, DEFAULT_HIGH_WATER_TTL_MS,
    },
    util::{ct_eq, is_valid_id},
    CoreError, CoreResult,
};
use tamma_brain_protocol::{
    admin::{CellInfo, CellStatus},
    CellPool,
};

pub use github::RedisGitHubStore;
pub use keys::{KeySpace, DEFAULT_PREFIX};
pub use pool::{ConfigError, RedisConfig, RedisPool};

/// Length of an idempotency fingerprint (SHA-256).
const FP_LEN: usize = 32;

pub(crate) fn log_err(op: &'static str, e: &RedisError) {
    tracing::error!(
        store_op = op,
        error_kind = ?e.kind(),
        "redis store operation failed (failing closed)"
    );
}

/// Shared connection pool + key namespace + prepared scripts.
pub struct RedisShared {
    pool: RedisPool,
    keys: KeySpace,
    idem_store: Script,
    terminal_claim: Script,
    head_write: Script,
    head_and_terminal: Script,
    root_close: Script,
    erase_chunk: Script,
    erase_root: Script,
    continue_commit: Script,
    dev_register: Script,
    dev_revoke: Script,
    dev_erase: Script,
    pin_cas: Script,
    pin_delete: Script,
    cell_upsert: Script,
    cell_seed: Script,
    cell_set_status: Script,
}

impl std::fmt::Debug for RedisShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisShared")
            .field("prefix", &self.keys.prefix())
            .finish_non_exhaustive()
    }
}

impl RedisShared {
    /// Build the pool without contacting Redis.
    pub fn new(cfg: &RedisConfig) -> Result<Arc<Self>, ConfigError> {
        Ok(Arc::new(Self {
            pool: RedisPool::new(cfg)?,
            keys: KeySpace::new(&cfg.prefix)?,
            idem_store: Script::new(&scripts::idem_store_script()),
            terminal_claim: Script::new(&scripts::terminal_claim_script()),
            head_write: Script::new(&scripts::head_write_script()),
            head_and_terminal: Script::new(scripts::HEAD_AND_TERMINAL),
            root_close: Script::new(&scripts::root_close_script()),
            erase_chunk: Script::new(&scripts::erase_chunk_script()),
            erase_root: Script::new(&scripts::erase_root_script()),
            continue_commit: Script::new(&scripts::continue_commit_script()),
            dev_register: Script::new(scripts::DEVICE_REGISTER),
            dev_revoke: Script::new(scripts::DEVICE_REVOKE),
            dev_erase: Script::new(scripts::DEVICE_ERASE),
            pin_cas: Script::new(scripts::PIN_CAS),
            pin_delete: Script::new(scripts::PIN_DELETE),
            cell_upsert: Script::new(scripts::CELL_UPSERT),
            cell_seed: Script::new(scripts::CELL_SEED),
            cell_set_status: Script::new(scripts::CELL_SET_STATUS),
        }))
    }

    /// Build the pool and require a successful `PING` (fail closed at
    /// startup if Redis is unreachable or rejects our credentials).
    pub fn connect(cfg: &RedisConfig) -> Result<Arc<Self>, ConfigError> {
        let shared = Self::new(cfg)?;
        if !shared.ping() {
            return Err(ConfigError("redis is unreachable (startup PING failed)"));
        }
        Ok(shared)
    }

    /// Liveness probe used by `/readyz`.
    pub fn ping(&self) -> bool {
        self.pool.ping()
    }

    pub fn pool(&self) -> &RedisPool {
        &self.pool
    }

    pub fn keys(&self) -> &KeySpace {
        &self.keys
    }

    /// SHA-1 hash of the `terminal_claim` Lua script (for targeted failure injection in tests).
    pub fn terminal_claim_script_hash(&self) -> &str {
        self.terminal_claim.get_hash()
    }

    /// SHA-1 hash of the `root_close` Lua script (for targeted failure injection in tests).
    pub fn root_close_script_hash(&self) -> &str {
        self.root_close.get_hash()
    }

    /// SHA-1 hash of the `erase_root` Lua script (for targeted failure injection in tests).
    pub fn erase_root_script_hash(&self) -> &str {
        self.erase_root.get_hash()
    }
}

/// Decode a `{status, optional bulk}` script reply.
fn status_reply(v: Value) -> Option<(i64, Option<Vec<u8>>)> {
    let Value::Array(items) = v else {
        return None;
    };
    let mut it = items.into_iter();
    let code = match it.next()? {
        Value::Int(n) => n,
        _ => return None,
    };
    let data = match it.next() {
        None | Some(Value::Nil) => None,
        Some(Value::BulkString(b)) => Some(b),
        Some(Value::SimpleString(s)) => Some(s.into_bytes()),
        Some(_) => return None,
    };
    Some((code, data))
}

fn protocol_error() -> RedisError {
    RedisError::from(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "unexpected redis script reply",
    ))
}

// ---------------------------------------------------------------------------
// Replay store
// ---------------------------------------------------------------------------

/// Shared single-use DPoP proof ids: `SET <p>:dpop:<hex> 1 NX PX <ttl>`.
#[derive(Debug, Clone)]
pub struct RedisReplayStore {
    shared: Arc<RedisShared>,
}

impl RedisReplayStore {
    pub fn new(shared: Arc<RedisShared>) -> Self {
        Self { shared }
    }
}

impl ReplayStore for RedisReplayStore {
    fn check_and_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        let ttl_ms = expires_at_ms.saturating_sub(now_ms).max(1);
        let rk = self.shared.keys.dpop(&id);
        let res = self.shared.pool.with_conn(|c| {
            redis::cmd("SET")
                .arg(&rk)
                .arg(1)
                .arg("NX")
                .arg("PX")
                .arg(ttl_ms)
                .query::<Option<String>>(c)
        });
        match res {
            Ok(reply) => reply.is_some(),
            Err(e) => {
                log_err("replay.check_and_insert", &e);
                false
            }
        }
    }

    /// Entries expire server-side via `PX`; nothing to purge.
    fn purge(&self, _now_ms: u64) -> usize {
        0
    }
}

// ---------------------------------------------------------------------------
// Idempotency store
// ---------------------------------------------------------------------------

/// Shared idempotency cache + per-run high-water marks.
#[derive(Debug, Clone)]
pub struct RedisIdempotencyStore {
    shared: Arc<RedisShared>,
    ttl_ms: u64,
    hwm_ttl_ms: u64,
    terminal_ttl_ms: u64,
}

impl RedisIdempotencyStore {
    /// `ttl_ms` bounds cached responses; high-water marks are kept for
    /// [`DEFAULT_HIGH_WATER_TTL_MS`].
    pub fn new(shared: Arc<RedisShared>, ttl_ms: u64) -> Self {
        Self::with_high_water_ttl(shared, ttl_ms, DEFAULT_HIGH_WATER_TTL_MS)
    }

    /// `high_water_ttl_ms` must exceed the longest run-token lifetime.
    pub fn with_high_water_ttl(
        shared: Arc<RedisShared>,
        ttl_ms: u64,
        high_water_ttl_ms: u64,
    ) -> Self {
        Self::with_ttls(
            shared,
            ttl_ms,
            high_water_ttl_ms,
            tamma_brain_core::store::DEFAULT_TERMINAL_TTL_MS,
        )
    }

    pub fn with_ttls(
        shared: Arc<RedisShared>,
        ttl_ms: u64,
        high_water_ttl_ms: u64,
        terminal_ttl_ms: u64,
    ) -> Self {
        let terminal_ttl_ms = terminal_ttl_ms.max(1);
        let ttl_ms = ttl_ms.max(1).min(terminal_ttl_ms);
        let hwm_ttl_ms = high_water_ttl_ms.max(ttl_ms).min(terminal_ttl_ms);
        Self {
            shared,
            ttl_ms,
            hwm_ttl_ms,
            terminal_ttl_ms,
        }
    }

    fn head_write(
        &self,
        scope: &[u8; 16],
        how: &str,
        token: &str,
        since_ms: u64,
        owner: Option<tamma_brain_core::store::RunOwner<'_>>,
    ) -> Result<bool, StoreUnavailable> {
        let sh = &self.shared;
        let key = sh.keys.head(scope);
        let owner_keys = match owner {
            Some(o) => {
                let (_, rev) = sh.keys.devices(o.tenant, o.seat).ok_or(StoreUnavailable)?;
                let seat_runs = sh.keys.seat_runs(o.tenant, o.seat);
                let root_keys = sh.keys.root_keys(&o.root_scope);
                let seat_open = sh.keys.seat_open(o.tenant, o.seat);
                let root_hex = hex::encode(o.root_scope);
                Some((rev, seat_runs, root_keys, seat_open, root_hex))
            }
            None => None,
        };
        sh.pool
            .with_conn(|c| {
                let mut inv = sh.head_write.prepare_invoke();
                inv.key(&key);
                if let Some((ref rev, ref sr, ref rk, ref so, _)) = owner_keys {
                    inv.key(rev).key(sr).key(rk).key(so);
                }
                inv.arg(how).arg(token).arg(since_ms);
                if let Some((_, _, _, _, ref root_hex)) = owner_keys {
                    inv.arg(ERASED_SEAT_MARKER)
                        .arg(root_hex)
                        .arg(sh.keys.prefix());
                }
                inv.invoke::<i64>(c)
            })
            .map(|written| written == 1)
            .map_err(|e| {
                log_err("idempotency.head_write", &e);
                StoreUnavailable
            })
    }

    fn store_at_inner(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        owner: Option<tamma_brain_core::store::RunOwner<'_>>,
    ) -> IdemOutcome {
        let sh = &self.shared;
        let entry = sh.keys.idem(&key.scope, key.op, key.step_seq);
        let hwm = sh.keys.hwm(&key.scope);
        let pos = sh.keys.pos(&key.scope);
        let term = sh.keys.term(&key.scope);
        let owner_keys = match owner {
            Some(o) => match sh.keys.devices(o.tenant, o.seat) {
                Some((_, rev)) => Some((
                    rev,
                    sh.keys.seat_runs(o.tenant, o.seat),
                    sh.keys.root_keys(&o.root_scope),
                    sh.keys.seat_open(o.tenant, o.seat),
                    hex::encode(o.root_scope),
                    if o.is_root { "1" } else { "0" },
                )),
                None => return IdemOutcome::Unavailable,
            },
            None => None,
        };
        let ends = if matches!(position, PositionWrite::End) {
            "1"
        } else {
            "0"
        };
        let position = match position {
            PositionWrite::Keep => Vec::new(),
            PositionWrite::Clear | PositionWrite::End => b"-".to_vec(),
            PositionWrite::Set(p) => p.encode(),
        };
        let next = if matches!(key.op, Op::NextStep | Op::Respond | Op::Cancel) && key.step_seq > 0
        {
            "1"
        } else {
            "0"
        };
        let target_hwm = if key.op == Op::Cancel {
            u32::MAX
        } else {
            key.step_seq
        };
        let res = sh.pool.with_conn(|c| {
            let mut inv = sh.idem_store.prepare_invoke();
            inv.key(&entry).key(&hwm).key(&pos).key(&term);
            if let Some((ref rev, ref sr, ref rk, ref so, _, _)) = owner_keys {
                inv.key(rev).key(sr).key(rk).key(so);
            }
            inv.arg(&fingerprint[..])
                .arg(&body[..])
                .arg(self.ttl_ms)
                .arg(key.step_seq)
                .arg(next)
                .arg(self.hwm_ttl_ms)
                .arg(target_hwm)
                .arg(&position[..])
                .arg(ends)
                .arg(self.terminal_ttl_ms);
            if let Some((_, _, _, _, ref root_hex, is_root)) = owner_keys {
                let can_create = if is_root == "1" && key.op == Op::Start {
                    "1"
                } else {
                    "0"
                };
                inv.arg(ERASED_SEAT_MARKER)
                    .arg(root_hex)
                    .arg(is_root)
                    .arg(can_create)
                    .arg(sh.keys.prefix());
            }
            inv.invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => IdemOutcome::Miss,
            Ok((1, Some(stored))) => Self::classify(&stored, &fingerprint, key.step_seq == 0),
            Ok((2, _)) => IdemOutcome::Conflict,
            Ok((3, Some(record))) => IdemOutcome::Hit(Arc::from(record)),
            Ok((4, _)) => IdemOutcome::SeatErased,
            Ok((5, _)) => IdemOutcome::RootClosed,
            Ok(_) => {
                log_err("idempotency.store", &protocol_error());
                IdemOutcome::Unavailable
            }
            Err(e) => {
                log_err("idempotency.store", &e);
                IdemOutcome::Unavailable
            }
        }
    }

    fn claim_terminal_inner(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        cancel_meta: Option<&[u8]>,
        owner: Option<tamma_brain_core::store::RunOwner<'_>>,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let sh = &self.shared;
        let (term, pos) = (sh.keys.term(scope), sh.keys.pos(scope));
        let owner_keys = match owner {
            Some(o) => {
                let (_, rev) = sh.keys.devices(o.tenant, o.seat).ok_or(StoreUnavailable)?;
                Some((
                    rev,
                    sh.keys.seat_runs(o.tenant, o.seat),
                    sh.keys.root_keys(&o.root_scope),
                    sh.keys.seat_open(o.tenant, o.seat),
                    cancel_meta.map(|_| sh.keys.cancel_meta(&o.root_scope)),
                    hex::encode(o.root_scope),
                    if o.is_root { "1" } else { "0" },
                ))
            }
            None => None,
        };
        sh.pool
            .with_conn(|c| {
                let mut inv = sh.terminal_claim.prepare_invoke();
                inv.key(&term).key(&pos);
                if let Some((ref rev, ref sr, ref rk, ref so, ref cmk, _, _)) = owner_keys {
                    inv.key(rev).key(sr).key(rk).key(so);
                    if let Some(cmk) = cmk {
                        inv.key(cmk);
                    }
                }
                inv.arg(&record[..]).arg(self.terminal_ttl_ms);
                if let Some((_, _, _, _, _, ref root_hex, is_root)) = owner_keys {
                    inv.arg(ERASED_SEAT_MARKER)
                        .arg(root_hex)
                        .arg(is_root)
                        .arg(sh.keys.prefix());
                    if let Some(cm) = cancel_meta {
                        inv.arg(cm);
                    }
                }
                inv.invoke::<Option<Vec<u8>>>(c)
            })
            .map(|o| o.map(Arc::from))
            .map_err(|e| {
                log_err("idempotency.claim_terminal", &e);
                StoreUnavailable
            })
    }

    fn close_root_inner(
        &self,
        owner: tamma_brain_core::store::RunOwner<'_>,
        cancel_meta: Option<&[u8]>,
    ) -> Result<(), StoreUnavailable> {
        let sh = &self.shared;
        let (_, rev) = sh
            .keys
            .devices(owner.tenant, owner.seat)
            .ok_or(StoreUnavailable)?;
        let head = sh.keys.head(&owner.root_scope);
        let seat_runs = sh.keys.seat_runs(owner.tenant, owner.seat);
        let root_keys = sh.keys.root_keys(&owner.root_scope);
        let seat_open = sh.keys.seat_open(owner.tenant, owner.seat);
        let cancel_meta_key = cancel_meta.map(|_| sh.keys.cancel_meta(&owner.root_scope));
        let root_hex = hex::encode(owner.root_scope);
        sh.pool
            .with_conn(|c| {
                let mut inv = sh.root_close.prepare_invoke();
                inv.key(&head)
                    .key(&rev)
                    .key(&seat_runs)
                    .key(&root_keys)
                    .key(&seat_open);
                if let Some(ref cmk) = cancel_meta_key {
                    inv.key(cmk);
                }
                inv.arg(ERASED_SEAT_MARKER)
                    .arg(&root_hex)
                    .arg(self.terminal_ttl_ms)
                    .arg(sh.keys.prefix());
                if let Some(cm) = cancel_meta {
                    inv.arg(cm);
                }
                inv.invoke::<i64>(c)
            })
            .map(|_| ())
            .map_err(|e| {
                log_err("idempotency.close_root", &e);
                StoreUnavailable
            })
    }

    /// Returns `Ok(true)` if `CLIENT LIST` on the same connection as `CLIENT ID`
    /// returns exactly one well-formed client entry whose numeric `id=` matches
    /// this connection's `CLIENT ID`, `Ok(false)` if another client is connected,
    /// and `Err(StoreUnavailable)` if either command fails, is empty, or contains
    /// unreadable lines.
    pub fn no_other_connected_clients(&self) -> Result<bool, StoreUnavailable> {
        let (own_id, list): (u64, String) = self
            .shared
            .pool
            .with_conn(|c| {
                let id: u64 = redis::cmd("CLIENT").arg("ID").query(c)?;
                let list: String = redis::cmd("CLIENT").arg("LIST").query(c)?;
                Ok((id, list))
            })
            .map_err(|e| {
                log_err("idempotency.client_list", &e);
                StoreUnavailable
            })?;
        let lines: Vec<&str> = list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            log_err("idempotency.client_list.unreadable", &protocol_error());
            return Err(StoreUnavailable);
        }
        let mut parsed_ids = Vec::with_capacity(lines.len());
        for line in &lines {
            let mut line_id: Option<u64> = None;
            let mut has_addr = false;
            for tok in line.split_whitespace() {
                let Some((k, v)) = tok.split_once('=') else {
                    log_err("idempotency.client_list.unreadable", &protocol_error());
                    return Err(StoreUnavailable);
                };
                if k == "id" {
                    if line_id.is_some() {
                        log_err("idempotency.client_list.unreadable", &protocol_error());
                        return Err(StoreUnavailable);
                    }
                    let Some(n) = v.parse::<u64>().ok().filter(|n| n.to_string() == v) else {
                        log_err("idempotency.client_list.unreadable", &protocol_error());
                        return Err(StoreUnavailable);
                    };
                    line_id = Some(n);
                } else if k == "addr" && !v.is_empty() {
                    has_addr = true;
                }
            }
            let Some(id) = line_id else {
                log_err("idempotency.client_list.unreadable", &protocol_error());
                return Err(StoreUnavailable);
            };
            if !has_addr {
                log_err("idempotency.client_list.unreadable", &protocol_error());
                return Err(StoreUnavailable);
            }
            parsed_ids.push(id);
        }
        Ok(parsed_ids.len() == 1 && parsed_ids[0] == own_id)
    }

    /// One-time offline maintenance pass over all gateway run entries under this
    /// prefix (`head`, `term`, `pos`, `hwm`, `idem`, `seat_runs`, `seat_open`,
    /// `root_keys`). Escapes Redis glob characters in the prefix and validates
    /// exact key shapes before counting or deleting.
    pub fn clear_run_keys(&self, delete: bool) -> Result<RunKeyClearReport, StoreUnavailable> {
        const SCAN_COUNT: u64 = 500;
        let sh = &self.shared;
        let prefix = sh.keys.prefix();
        let pattern = format!("{}:*", escape_redis_glob(prefix));
        let p_head = format!("{prefix}:head:");
        let p_term = format!("{prefix}:term:");
        let p_pos = format!("{prefix}:pos:");
        let p_hwm = format!("{prefix}:hwm:");
        let p_idem = format!("{prefix}:idem:");
        let p_cancel_meta = format!("{prefix}:cancel_meta:");
        let p_scope_owner = format!("{prefix}:scope_owner:");
        let p_seat_runs = format!("{prefix}:seat_runs:");
        let p_seat_open = format!("{prefix}:seat_open:");
        let p_root_keys = format!("{prefix}:root_keys:");

        let mut report = RunKeyClearReport {
            dry_run: !delete,
            ..RunKeyClearReport::default()
        };
        let mut seen = std::collections::HashSet::new();
        let mut cursor: u64 = 0;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = sh
                .pool
                .with_conn(|c| {
                    redis::cmd("SCAN")
                        .arg(cursor)
                        .arg("MATCH")
                        .arg(&pattern)
                        .arg("COUNT")
                        .arg(SCAN_COUNT)
                        .query(c)
                })
                .map_err(|e| {
                    log_err("idempotency.clear_run_keys.scan", &e);
                    StoreUnavailable
                })?;
            let mut batch: Vec<String> = Vec::new();
            for k in keys {
                if !seen.insert(k.clone()) {
                    continue;
                }
                let matched = if let Some(rest) = k.strip_prefix(&p_head) {
                    if is_braced_hex(rest, 32) {
                        report.head += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_term) {
                    if is_braced_hex(rest, 32) {
                        report.term += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_pos) {
                    if is_braced_hex(rest, 32) {
                        report.pos += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_hwm) {
                    if is_braced_hex(rest, 32) {
                        report.hwm += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_idem) {
                    if is_exact_idem_suffix(rest) {
                        report.idem += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_cancel_meta) {
                    if is_braced_hex(rest, 32) {
                        report.cancel_meta += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_scope_owner) {
                    if is_braced_hex(rest, 32) {
                        report.scope_owner += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_seat_runs) {
                    if is_hex_len(rest, 64) {
                        report.seat_runs += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_seat_open) {
                    if is_hex_len(rest, 64) {
                        report.seat_open += 1;
                        true
                    } else {
                        false
                    }
                } else if let Some(rest) = k.strip_prefix(&p_root_keys) {
                    if is_hex_len(rest, 32) {
                        report.root_keys += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if matched && delete {
                    batch.push(k);
                }
            }
            if delete && !batch.is_empty() {
                let n: i64 = sh
                    .pool
                    .with_conn(|c| redis::cmd("DEL").arg(&batch).query(c))
                    .map_err(|e| {
                        log_err("idempotency.clear_run_keys.del", &e);
                        StoreUnavailable
                    })?;
                report.deleted += usize::try_from(n).unwrap_or(0);
            }
            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }
        Ok(report)
    }

    /// Compare a stored idempotency value against `fingerprint`.
    ///
    /// Seat-indexed request-id entries (`step_seq == 0`) are prefixed with
    /// [`scripts::REQUEST_ID_OWNER_TAG`] followed by `fingerprint || root_hex || body`.
    /// Untagged entries (step-advancing keys and older request-id entries) hold
    /// `fingerprint || body` and are returned unchanged.
    fn classify(stored: &[u8], fingerprint: &[u8; 32], is_request_id: bool) -> IdemOutcome {
        let tag = scripts::REQUEST_ID_OWNER_TAG;
        if is_request_id && stored.len() >= tag.len() + FP_LEN + 32 && stored.starts_with(tag) {
            let after_tag = &stored[tag.len()..];
            let (fp, rest) = after_tag.split_at(FP_LEN);
            if !ct_eq(fp, fingerprint) {
                return IdemOutcome::Conflict;
            }
            return IdemOutcome::Hit(Arc::from(&rest[32..]));
        }
        if stored.len() < FP_LEN {
            return IdemOutcome::Conflict;
        }
        let (fp, body) = stored.split_at(FP_LEN);
        if !ct_eq(fp, fingerprint) {
            return IdemOutcome::Conflict;
        }
        IdemOutcome::Hit(Arc::from(body))
    }
}

impl IdempotencyStore for RedisIdempotencyStore {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], _now_ms: u64) -> IdemOutcome {
        let rk = self.shared.keys.idem(&key.scope, key.op, key.step_seq);
        match self
            .shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&rk).query::<Option<Vec<u8>>>(c))
        {
            Ok(None) => IdemOutcome::Miss,
            Ok(Some(stored)) => Self::classify(&stored, fingerprint, key.step_seq == 0),
            Err(e) => {
                log_err("idempotency.lookup", &e);
                IdemOutcome::Unavailable
            }
        }
    }

    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        _now_ms: u64,
    ) -> IdemOutcome {
        self.store_at_inner(key, fingerprint, body, position, None)
    }

    fn store_at_for_seat(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        owner: tamma_brain_core::store::RunOwner<'_>,
        _now_ms: u64,
    ) -> IdemOutcome {
        self.store_at_inner(key, fingerprint, body, position, Some(owner))
    }

    fn high_water(&self, scope: &[u8; 16], now_ms: u64) -> Result<Option<u32>, StoreUnavailable> {
        // The mark, never below the step a kept position follows (as the
        // claim script reads it). An unreadable store is not a stale step.
        let mark = self.run_mark(scope, now_ms)?;
        Ok(mark
            .high_water
            .max(mark.position.as_ref().map(|p| p.answered)))
    }

    fn run_mark(&self, scope: &[u8; 16], _now_ms: u64) -> Result<RunMark, StoreUnavailable> {
        let sh = &self.shared;
        let (hwm, pos) = (sh.keys.hwm(scope), sh.keys.pos(scope));
        // One command (both keys share a hash slot): the two as one
        // write left them, never half of a later write.
        let read = sh.pool.with_conn(|c| {
            redis::cmd("MGET")
                .arg(&hwm)
                .arg(&pos)
                .query::<(Option<String>, Option<Vec<u8>>)>(c)
        });
        let (hwm, pos) = read.map_err(|e| {
            log_err("idempotency.run_mark", &e);
            StoreUnavailable
        })?;
        // Unreadable values are never guessed at.
        let high_water = match hwm {
            None => None,
            Some(s) => Some(s.parse().map_err(|_| StoreUnavailable)?),
        };
        let position = match pos {
            None => None,
            Some(b) => Some(RunPosition::decode(&b).ok_or(StoreUnavailable)?),
        };
        Ok(RunMark {
            high_water,
            position,
        })
    }

    fn clear_positions(&self, scopes: &[[u8; 16]]) -> Result<(), StoreUnavailable> {
        let sh = &self.shared;
        // One key per command: the keys are in different hash slots.
        for scope in scopes {
            let key = sh.keys.pos(scope);
            sh.pool
                .with_conn(|c| redis::cmd("DEL").arg(&key).query::<i64>(c))
                .map_err(|e| {
                    log_err("idempotency.clear_positions", &e);
                    StoreUnavailable
                })?;
        }
        Ok(())
    }

    fn head(&self, scope: &[u8; 16]) -> Result<Option<RunHead>, StoreUnavailable> {
        let key = self.shared.keys.head(scope);
        let stored = self
            .shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&key).query::<Option<String>>(c))
            .map_err(|e| {
                log_err("idempotency.head", &e);
                StoreUnavailable
            })?;
        // An unreadable value is never guessed at.
        stored
            .map(|v| {
                let (since, token) = v.split_once('|').ok_or(StoreUnavailable)?;
                Ok(RunHead {
                    token: token.to_string(),
                    since_ms: since.parse().map_err(|_| StoreUnavailable)?,
                })
            })
            .transpose()
    }

    fn head_note(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "note", token, since_ms, None)
    }

    fn head_start_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: tamma_brain_core::store::RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        if !owner.is_root {
            return Ok(false);
        }
        self.head_write(scope, "create", token, since_ms, Some(owner))
    }

    fn head_note_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: tamma_brain_core::store::RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "note", token, since_ms, Some(owner))
    }

    fn head_renew(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "renew", token, since_ms, None)
    }

    fn head_renew_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        owner: tamma_brain_core::store::RunOwner<'_>,
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "renew", token, since_ms, Some(owner))
    }

    fn head_raise(&self, scope: &[u8; 16], since_ms: u64) -> Result<(), StoreUnavailable> {
        self.head_write(scope, "raise", "", since_ms, None)
            .map(|_| ())
    }

    fn head_raise_for_seat(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
        owner: tamma_brain_core::store::RunOwner<'_>,
    ) -> Result<(), StoreUnavailable> {
        self.head_write(scope, "raise", "", since_ms, Some(owner))
            .map(|_| ())
    }

    fn head_drop(&self, scope: &[u8; 16]) -> Result<(), StoreUnavailable> {
        let key = self.shared.keys.head(scope);
        self.shared
            .pool
            .with_conn(|c| redis::cmd("DEL").arg(&key).query::<i64>(c))
            .map(|_| ())
            .map_err(|e| {
                log_err("idempotency.head_drop", &e);
                StoreUnavailable
            })
    }

    /// Entries expire server-side via `PX`; nothing to purge.
    fn purge_expired(&self, _now_ms: u64) -> usize {
        0
    }

    fn terminal(&self, scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let key = self.shared.keys.term(scope);
        self.shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&key).query::<Option<Vec<u8>>>(c))
            .map(|r| r.map(Arc::from))
            .map_err(|e| {
                log_err("idempotency.terminal", &e);
                StoreUnavailable
            })
    }

    fn claim_terminal(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, StoreUnavailable> {
        self.claim_terminal_inner(scope, record, None, None)?
            .ok_or(StoreUnavailable)
    }

    fn claim_terminal_for_seat(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        owner: tamma_brain_core::store::RunOwner<'_>,
        _now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.claim_terminal_inner(scope, record, None, Some(owner))
    }

    fn claim_terminal_with_cancel_meta(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        cancel_meta: Option<Arc<[u8]>>,
        owner: tamma_brain_core::store::RunOwner<'_>,
        _now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.claim_terminal_inner(scope, record, cancel_meta.as_deref(), Some(owner))
    }

    fn head_and_terminal(
        &self,
        scope: &[u8; 16],
    ) -> Result<tamma_brain_core::store::HeadAndTerminal, StoreUnavailable> {
        let sh = &self.shared;
        let (head_key, term_key) = (sh.keys.head(scope), sh.keys.term(scope));
        let (raw_head, raw_term): (Option<String>, Option<Vec<u8>>) = sh
            .pool
            .with_conn(|c| sh.head_and_terminal.key(&head_key).key(&term_key).invoke(c))
            .map_err(|e| {
                log_err("idempotency.head_and_terminal", &e);
                StoreUnavailable
            })?;
        let head = raw_head
            .map(|v| {
                let (since, token) = v.split_once('|').ok_or(StoreUnavailable)?;
                Ok(RunHead {
                    token: token.to_string(),
                    since_ms: since.parse().map_err(|_| StoreUnavailable)?,
                })
            })
            .transpose()?;
        Ok((head, raw_term.map(Arc::from)))
    }

    fn close_root(
        &self,
        owner: tamma_brain_core::store::RunOwner<'_>,
        _now_ms: u64,
    ) -> Result<(), StoreUnavailable> {
        self.close_root_inner(owner, None)
    }

    fn cancel_meta(&self, scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let key = self.shared.keys.cancel_meta(scope);
        self.shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&key).query::<Option<Vec<u8>>>(c))
            .map(|r| r.map(Arc::from))
            .map_err(|e| {
                log_err("idempotency.cancel_meta", &e);
                StoreUnavailable
            })
    }

    fn close_root_with_cancel_meta(
        &self,
        owner: tamma_brain_core::store::RunOwner<'_>,
        meta: Arc<[u8]>,
        _now_ms: u64,
    ) -> Result<(), StoreUnavailable> {
        self.close_root_inner(owner, Some(&meta))
    }

    fn erase_seat_runs(
        &self,
        tenant: &str,
        seat: &str,
    ) -> Result<tamma_brain_core::store::SeatRunEraseReport, StoreUnavailable> {
        const ROOT_BATCH: usize = 100;
        const DEL_BATCH: usize = 500;
        let sh = &self.shared;
        let prefix = sh.keys.prefix();
        let seat_runs_key = sh.keys.seat_runs(tenant, seat);
        let seat_open_key = sh.keys.seat_open(tenant, seat);
        let (runs_members, open_members): (Vec<String>, Vec<String>) = sh
            .pool
            .with_conn(|c| {
                redis::pipe()
                    .cmd("SMEMBERS")
                    .arg(&seat_runs_key)
                    .cmd("SMEMBERS")
                    .arg(&seat_open_key)
                    .query(c)
            })
            .map_err(|e| {
                log_err("idempotency.erase_seat_runs.smembers_seat", &e);
                StoreUnavailable
            })?;
        let open_set: std::collections::HashSet<String> = open_members.iter().cloned().collect();
        let roots: Vec<String> = runs_members
            .into_iter()
            .chain(open_members)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for r in &roots {
            if !is_hex_len(r, 32) {
                log_err(
                    "idempotency.erase_seat_runs.invalid_root_id",
                    &protocol_error(),
                );
                return Err(StoreUnavailable);
            }
        }
        if roots.is_empty() {
            sh.pool
                .with_conn(|c| {
                    redis::cmd("DEL")
                        .arg(&seat_runs_key)
                        .arg(&seat_open_key)
                        .query::<i64>(c)
                })
                .map_err(|e| {
                    log_err("idempotency.erase_seat_runs.del_empty_seat", &e);
                    StoreUnavailable
                })?;
            return Ok(tamma_brain_core::store::SeatRunEraseReport::default());
        }
        let rk_prefix = sh.keys.root_keys_prefix();
        let mut report = tamma_brain_core::store::SeatRunEraseReport::default();
        for chunk in roots.chunks(ROOT_BATCH) {
            let root_keys_names: Vec<String> =
                chunk.iter().map(|r| format!("{rk_prefix}{r}")).collect();
            let member_lists: Vec<Vec<String>> = sh
                .pool
                .with_conn(|c| {
                    let mut pipe = redis::pipe();
                    for rk in &root_keys_names {
                        pipe.cmd("SMEMBERS").arg(rk);
                    }
                    pipe.query(c)
                })
                .map_err(|e| {
                    log_err("idempotency.erase_seat_runs.smembers_roots", &e);
                    StoreUnavailable
                })?;
            for ((root_hex, rk), members) in chunk.iter().zip(root_keys_names).zip(member_lists) {
                if open_set.contains(root_hex) && members.is_empty() {
                    // An open root in `seat_open` with missing `root_keys` cannot
                    // prove its child heads, proofs, or cached responses are gone:
                    // keep it in the seat index and fail closed on every attempt
                    // until repaired.
                    log_err(
                        "idempotency.erase_seat_runs.missing_open_root_keys",
                        &protocol_error(),
                    );
                    return Err(StoreUnavailable);
                }
                let ow_prefix = format!("{prefix}:scope_owner:");
                let mut non_owner_members: Vec<String> = Vec::with_capacity(members.len());
                let mut owner_members: Vec<String> = Vec::new();
                for m in members {
                    if m == "__closed" {
                        continue;
                    }
                    if valid_run_member_scope(prefix, &m).is_none() {
                        log_err(
                            "idempotency.erase_seat_runs.invalid_member",
                            &protocol_error(),
                        );
                        return Err(StoreUnavailable);
                    }
                    if m.starts_with(&ow_prefix) {
                        owner_members.push(m);
                    } else {
                        non_owner_members.push(m);
                    }
                }
                let final_members: Vec<String> =
                    if non_owner_members.len() + owner_members.len() <= DEL_BATCH {
                        non_owner_members.extend(owner_members);
                        non_owner_members
                    } else {
                        // When there are no scope_owner keys, keep the final <= DEL_BATCH
                        // non-owner batch for `erase_root` so Phase 1 never empties
                        // `root_keys` while the root is still listed in `seat_open`.
                        let reserved_non_owners = if owner_members.is_empty() {
                            let keep = non_owner_members.len().min(DEL_BATCH);
                            non_owner_members.split_off(non_owner_members.len() - keep)
                        } else {
                            Vec::new()
                        };
                        // Phase 1: delete non-owner members in chunks, removing
                        // each deleted member from `root_keys` in the same script
                        // while every `scope_owner` key (or reserved final batch)
                        // stays intact for retries.
                        for part in non_owner_members.chunks(DEL_BATCH) {
                            let n: i64 = sh
                                .pool
                                .with_conn(|c| {
                                    let mut inv = sh.erase_chunk.prepare_invoke();
                                    inv.key(&seat_runs_key).key(&rk);
                                    for m in part {
                                        inv.key(m);
                                    }
                                    inv.arg(root_hex).arg(prefix).arg("members").invoke(c)
                                })
                                .map_err(|e| {
                                    log_err("idempotency.erase_seat_runs.erase_chunk_members", &e);
                                    StoreUnavailable
                                })?;
                            report.keys_deleted += usize::try_from(n).unwrap_or(0);
                        }
                        // Phase 2: zero non-owner members remain outside `final_members`.
                        // Delete excess `scope_owner` keys in chunks (also removing
                        // them from `root_keys`), keeping the final <= DEL_BATCH
                        // chunk for `erase_root`.
                        if !owner_members.is_empty() {
                            while owner_members.len() > DEL_BATCH {
                                let tail = owner_members.split_off(DEL_BATCH);
                                for part in tail.chunks(DEL_BATCH) {
                                    let n: i64 = sh
                                        .pool
                                        .with_conn(|c| {
                                            let mut inv = sh.erase_chunk.prepare_invoke();
                                            inv.key(&seat_runs_key).key(&rk);
                                            for m in part {
                                                inv.key(m);
                                            }
                                            inv.arg(root_hex).arg(prefix).arg("owners").invoke(c)
                                        })
                                        .map_err(|e| {
                                            log_err(
                                                "idempotency.erase_seat_runs.erase_chunk_owners",
                                                &e,
                                            );
                                            StoreUnavailable
                                        })?;
                                    report.keys_deleted += usize::try_from(n).unwrap_or(0);
                                }
                            }
                            owner_members
                        } else {
                            reserved_non_owners
                        }
                    };
                let n: i64 = sh
                    .pool
                    .with_conn(|c| {
                        let mut inv = sh.erase_root.prepare_invoke();
                        inv.key(&seat_runs_key).key(&seat_open_key).key(&rk);
                        for m in &final_members {
                            inv.key(m);
                        }
                        inv.arg(root_hex).arg(prefix).invoke(c)
                    })
                    .map_err(|e| {
                        log_err("idempotency.erase_seat_runs.erase_root", &e);
                        StoreUnavailable
                    })?;
                report.keys_deleted += usize::try_from(n).unwrap_or(0);
                report.roots_deleted += 1;
            }
        }
        Ok(report)
    }

    fn commit_continue(
        &self,
        owner: tamma_brain_core::store::RunOwner<'_>,
        since_ms: u64,
        position: Option<ContinuePosition<'_>>,
        renews: &[ContinueHeadRenew<'_>],
        raises: &[ContinueHeadRaise],
        _now_ms: u64,
    ) -> Result<ContinueCommitOutcome, StoreUnavailable> {
        let sh = &self.shared;
        let (_, rev) = sh
            .keys
            .devices(owner.tenant, owner.seat)
            .ok_or(StoreUnavailable)?;
        let seat_runs = sh.keys.seat_runs(owner.tenant, owner.seat);
        let root_keys = sh.keys.root_keys(&owner.root_scope);
        let seat_open = sh.keys.seat_open(owner.tenant, owner.seat);
        let root_hex = hex::encode(owner.root_scope);
        let renew_keys: Vec<String> = renews.iter().map(|r| sh.keys.head(&r.scope)).collect();
        let raise_keys: Vec<String> = raises.iter().map(|r| sh.keys.head(&r.scope)).collect();
        let pos_payload = position.as_ref().map(|p| {
            let mut val = Vec::with_capacity(FP_LEN + p.body.len());
            val.extend_from_slice(&p.fingerprint);
            val.extend_from_slice(&p.body);
            (
                sh.keys.idem(&p.key.scope, p.key.op, p.key.step_seq),
                sh.keys.hwm(&p.key.scope),
                sh.keys.pos(&p.key.scope),
                sh.keys.term(&p.key.scope),
                val,
                p.key.step_seq,
                p.position.encode(),
            )
        });
        let res = sh.pool.with_conn(|c| {
            let mut inv = sh.continue_commit.prepare_invoke();
            inv.key(&rev)
                .key(&seat_runs)
                .key(&root_keys)
                .key(&seat_open);
            if let Some((ref ik, ref hk, ref pk, ref tk, _, _, _)) = pos_payload {
                inv.key(ik).key(hk).key(pk).key(tk);
            }
            for k in &renew_keys {
                inv.key(k);
            }
            for k in &raise_keys {
                inv.key(k);
            }
            inv.arg(ERASED_SEAT_MARKER)
                .arg(&root_hex)
                .arg(since_ms)
                .arg(if pos_payload.is_some() { "1" } else { "0" })
                .arg(renews.len())
                .arg(raises.len())
                .arg(sh.keys.prefix());
            if let Some((_, _, _, _, ref val, step_seq, ref pos_bytes)) = pos_payload {
                inv.arg(&val[..])
                    .arg(self.ttl_ms)
                    .arg(step_seq)
                    .arg(self.hwm_ttl_ms)
                    .arg(&pos_bytes[..]);
            }
            for r in renews {
                inv.arg(r.token);
            }
            for r in raises {
                inv.arg(r.since_ms);
            }
            inv.invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => Ok(ContinueCommitOutcome::Committed),
            Ok((1, _)) => Ok(ContinueCommitOutcome::SeatErased),
            Ok((2, _)) => Ok(ContinueCommitOutcome::RootClosed),
            Ok((3, _)) => Ok(ContinueCommitOutcome::TokenReplaced),
            Ok((4, _)) => Ok(ContinueCommitOutcome::PositionConflict),
            Ok(_) => {
                log_err("idempotency.commit_continue", &protocol_error());
                Err(StoreUnavailable)
            }
            Err(e) => {
                log_err("idempotency.commit_continue", &e);
                Err(StoreUnavailable)
            }
        }
    }
}

fn escape_redis_glob(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn is_hex_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn braced_hex_inner(s: &str, hex_len: usize) -> Option<&str> {
    s.strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .filter(|inner| is_hex_len(inner, hex_len))
}

fn is_braced_hex(s: &str, hex_len: usize) -> bool {
    braced_hex_inner(s, hex_len).is_some()
}

fn is_canonical_u32(s: &str) -> bool {
    s.parse::<u32>().ok().is_some_and(|n| n.to_string() == s)
}

fn exact_idem_scope(s: &str) -> Option<&str> {
    let (scope_part, rest) = s.split_once(':')?;
    let inner = braced_hex_inner(scope_part, 32)?;
    let (op, seq) = rest.split_once(':')?;
    (matches!(op, "start" | "next" | "respond" | "cancel") && is_canonical_u32(seq))
        .then_some(inner)
}

fn is_exact_idem_suffix(s: &str) -> bool {
    exact_idem_scope(s).is_some()
}

pub(crate) fn valid_run_member_scope<'a>(prefix: &str, key: &'a str) -> Option<&'a str> {
    let rest = key.strip_prefix(prefix)?.strip_prefix(':')?;
    if let Some(s) = rest.strip_prefix("head:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("term:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("pos:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("hwm:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("cancel_meta:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("scope_owner:") {
        return braced_hex_inner(s, 32);
    }
    if let Some(s) = rest.strip_prefix("idem:") {
        return exact_idem_scope(s);
    }
    None
}

/// Counts returned by [`RedisIdempotencyStore::clear_run_keys`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct RunKeyClearReport {
    pub dry_run: bool,
    pub head: usize,
    pub term: usize,
    pub pos: usize,
    pub hwm: usize,
    pub idem: usize,
    pub cancel_meta: usize,
    pub scope_owner: usize,
    pub seat_runs: usize,
    pub seat_open: usize,
    pub root_keys: usize,
    pub deleted: usize,
}

impl RunKeyClearReport {
    pub fn total(&self) -> usize {
        self.head
            + self.term
            + self.pos
            + self.hwm
            + self.idem
            + self.cancel_meta
            + self.scope_owner
            + self.seat_runs
            + self.seat_open
            + self.root_keys
    }
}

// ---------------------------------------------------------------------------
// Device registry
// ---------------------------------------------------------------------------

/// Shared device registry. Every `get` reads Redis, so a revocation on one
/// replica takes effect on all replicas for the very next request.
#[derive(Debug, Clone)]
pub struct RedisDeviceRegistry {
    shared: Arc<RedisShared>,
    max_per_seat: u32,
}

impl RedisDeviceRegistry {
    pub fn new(shared: Arc<RedisShared>, max_per_seat: u32) -> Self {
        Self {
            shared,
            max_per_seat,
        }
    }
}

impl DeviceRegistry for RedisDeviceRegistry {
    fn seat_erased(&self, tenant: &str, seat: &str) -> bool {
        let Some((_, revoked)) = self.shared.keys.devices(tenant, seat) else {
            return false;
        };
        self.shared
            .pool
            .with_conn(|c| {
                redis::cmd("SISMEMBER")
                    .arg(&revoked)
                    .arg(ERASED_SEAT_MARKER)
                    .query::<i64>(c)
            })
            .is_ok_and(|v| v == 1)
    }

    fn get(&self, tenant: &str, seat: &str, device_id: &str) -> Option<VerifyingKey> {
        if !is_valid_id(device_id) {
            return None;
        }
        let (active, _) = self.shared.keys.devices(tenant, seat)?;
        let res = self.shared.pool.with_conn(|c| {
            redis::cmd("HGET")
                .arg(&active)
                .arg(device_id)
                .query::<Option<Vec<u8>>>(c)
        });
        match res {
            Ok(Some(raw)) => {
                let bytes: [u8; 32] = raw.try_into().ok()?;
                VerifyingKey::from_bytes(&bytes).ok()
            }
            Ok(None) => None,
            Err(e) => {
                log_err("devices.get", &e);
                None
            }
        }
    }

    fn register(
        &self,
        tenant: &str,
        seat: &str,
        device_id: &str,
        key: VerifyingKey,
        bootstrap_only: bool,
    ) -> CoreResult<()> {
        let (active, revoked) = self
            .shared
            .keys
            .devices(tenant, seat)
            .filter(|_| is_valid_id(device_id))
            .ok_or_else(|| CoreError::BadRequest("invalid device_id".into()))?;
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            sh.dev_register
                .key(&active)
                .key(&revoked)
                .arg(device_id)
                .arg(&key.as_bytes()[..])
                .arg(if bootstrap_only { "1" } else { "0" })
                .arg(self.max_per_seat)
                .arg(ERASED_SEAT_MARKER)
                .invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => Ok(()),
            Ok((1, Some(stored))) => {
                if ct_eq(&stored, key.as_bytes()) {
                    Ok(())
                } else {
                    Err(CoreError::Conflict(
                        "device already registered with a different key",
                    ))
                }
            }
            Ok((2, _)) => Err(CoreError::Forbidden("device has been revoked")),
            Ok((3, _)) => Err(CoreError::Unauthorized(
                "additional devices require authorization from a registered device",
            )),
            Ok((4, _)) => Err(CoreError::Forbidden("device limit reached for seat")),
            Ok((5, _)) => Err(CoreError::Forbidden("seat has been erased")),
            Ok(_) => {
                log_err("devices.register", &protocol_error());
                Err(CoreError::Internal("device registry unavailable".into()))
            }
            Err(e) => {
                log_err("devices.register", &e);
                Err(CoreError::Internal("device registry unavailable".into()))
            }
        }
    }

    fn revoke(&self, tenant: &str, seat: &str, device_id: &str) -> bool {
        if !is_valid_id(device_id) {
            return false;
        }
        let Some((active, revoked)) = self.shared.keys.devices(tenant, seat) else {
            return false;
        };
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            sh.dev_revoke
                .key(&active)
                .key(&revoked)
                .arg(device_id)
                .invoke::<i64>(c)
        });
        match res {
            Ok(n) => n == 1,
            Err(e) => {
                log_err("devices.revoke", &e);
                false
            }
        }
    }

    fn erase_seat(&self, tenant: &str, seat: &str, _now_ms: u64) -> CoreResult<usize> {
        let (active, revoked) = self
            .shared
            .keys
            .devices(tenant, seat)
            .ok_or_else(|| CoreError::BadRequest("invalid tenant_id or seat_id".into()))?;
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            sh.dev_erase
                .key(&active)
                .key(&revoked)
                .arg(ERASED_SEAT_MARKER)
                .arg(SEAT_ERASE_GRACE_MS)
                .invoke::<i64>(c)
        });
        match res {
            Ok(n) => Ok(usize::try_from(n).unwrap_or(0)),
            Err(e) => {
                log_err("devices.erase", &e);
                Err(CoreError::Internal("device registry unavailable".into()))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tenant → cell pins
// ---------------------------------------------------------------------------

/// Shared tenant → cell placement. All replicas read the same pins and
/// counts, so they converge on identical least-loaded placement.
#[derive(Debug, Clone)]
pub struct RedisTenantCellStore {
    shared: Arc<RedisShared>,
}

impl RedisTenantCellStore {
    pub fn new(shared: Arc<RedisShared>) -> Self {
        Self { shared }
    }

    fn cas_inner(
        &self,
        pool: CellPool,
        tenant: &str,
        seat: Option<&str>,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), PinCasError> {
        let Some((pin, counts)) = self.shared.keys.pin(pool, tenant) else {
            return Err(PinCasError::Unavailable);
        };
        if !is_valid_id(cell_id) {
            return Err(PinCasError::Unavailable);
        }
        let rev = match seat {
            Some(s) => match self.shared.keys.devices(tenant, s) {
                Some((_, r)) => Some(r),
                None => return Err(PinCasError::Unavailable),
            },
            None => None,
        };
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            let mut inv = sh.pin_cas.prepare_invoke();
            inv.key(&pin).key(&counts);
            if let Some(ref r) = rev {
                inv.key(r);
            }
            inv.arg(if expected.is_some() { "1" } else { "0" })
                .arg(expected.unwrap_or(""))
                .arg(cell_id);
            if rev.is_some() {
                inv.arg(ERASED_SEAT_MARKER);
            }
            inv.invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => Ok(()),
            Ok((1, current)) => Err(PinCasError::Mismatch(
                current.and_then(|b| String::from_utf8(b).ok()),
            )),
            Ok((2, _)) => Err(PinCasError::SeatErased),
            Ok(_) => {
                log_err("pins.compare_and_set", &protocol_error());
                Err(PinCasError::Unavailable)
            }
            Err(e) => {
                log_err("pins.compare_and_set", &e);
                Err(PinCasError::Unavailable)
            }
        }
    }
}

impl TenantCellStore for RedisTenantCellStore {
    fn get(&self, pool: CellPool, tenant: &str) -> Option<String> {
        let (pin, _) = self.shared.keys.pin(pool, tenant)?;
        match self
            .shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&pin).query::<Option<String>>(c))
        {
            Ok(v) => v,
            Err(e) => {
                log_err("pins.get", &e);
                None
            }
        }
    }

    fn compare_and_set(
        &self,
        pool: CellPool,
        tenant: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), Option<String>> {
        match self.cas_inner(pool, tenant, None, expected, cell_id) {
            Ok(()) => Ok(()),
            Err(PinCasError::Mismatch(cur)) => Err(cur),
            Err(PinCasError::SeatErased | PinCasError::Unavailable) => Err(None),
        }
    }

    fn compare_and_set_for_seat(
        &self,
        pool: CellPool,
        tenant: &str,
        seat: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), PinCasError> {
        self.cas_inner(pool, tenant, Some(seat), expected, cell_id)
    }

    fn tenant_count(&self, pool: CellPool, cell_id: &str) -> u64 {
        let counts = self.shared.keys.cell_count(pool);
        let res = self.shared.pool.with_conn(|c| {
            redis::cmd("HGET")
                .arg(&counts)
                .arg(cell_id)
                .query::<Option<i64>>(c)
        });
        match res {
            Ok(n) => n.map_or(0, |n| u64::try_from(n).unwrap_or(0)),
            Err(e) => {
                log_err("pins.tenant_count", &e);
                u64::MAX
            }
        }
    }

    fn forget(&self, pool: CellPool, tenant: &str) -> CoreResult<bool> {
        let (pin, counts) = self
            .shared
            .keys
            .pin(pool, tenant)
            .ok_or_else(|| CoreError::BadRequest("invalid tenant_id".into()))?;
        let sh = &self.shared;
        match sh
            .pool
            .with_conn(|c| sh.pin_delete.key(&pin).key(&counts).invoke::<i64>(c))
        {
            Ok(n) => Ok(n == 1),
            Err(e) => {
                log_err("pins.forget", &e);
                Err(CoreError::Internal("tenant pin store unavailable".into()))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cell registry
// ---------------------------------------------------------------------------

/// Shared cell list + lifecycle status. Every write is one Lua script that
/// also `INCR`s the registry version, so replicas detect changes with a single
/// `GET` and reload the hash only when it moved.
#[derive(Debug, Clone)]
pub struct RedisCellRegistryStore {
    shared: Arc<RedisShared>,
}

/// Script reply: leading status code followed by raw items.
fn script_items(v: Value) -> Option<(i64, Vec<Value>)> {
    let Value::Array(items) = v else {
        return None;
    };
    let mut it = items.into_iter();
    let Value::Int(code) = it.next()? else {
        return None;
    };
    Some((code, it.collect()))
}

fn value_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::BulkString(b) => std::str::from_utf8(b).ok()?.parse().ok(),
        Value::SimpleString(s) => s.parse().ok(),
        _ => None,
    }
}

fn value_bytes(v: Value) -> Option<Vec<u8>> {
    match v {
        Value::BulkString(b) => Some(b),
        Value::SimpleString(s) => Some(s.into_bytes()),
        _ => None,
    }
}

fn status_str(status: CellStatus) -> &'static str {
    match status {
        CellStatus::Active => "active",
        CellStatus::Draining => "draining",
        CellStatus::Offline => "offline",
    }
}

fn registry_unavailable() -> CoreError {
    CoreError::Internal("cell registry unavailable".into())
}

const POOL_CHANGE: CoreError =
    CoreError::Conflict("cell_id is registered in the other pool; a cell cannot change pool");

/// Decode a stored entry; the hash field must match the embedded id.
fn decode_cell(field: &[u8], raw: &[u8]) -> Option<CellInfo> {
    let info: CellInfo = serde_json::from_slice(raw).ok()?;
    (info.cell_id.as_bytes() == field && is_valid_id(&info.cell_id)).then_some(info)
}

impl RedisCellRegistryStore {
    pub fn new(shared: Arc<RedisShared>) -> Self {
        Self { shared }
    }

    /// Run the upsert or seed script; `{0, ver}` / `{1}` / `{2}`.
    fn write(&self, op: &'static str, script: &Script, info: &CellInfo) -> CoreResult<Option<u64>> {
        if !is_valid_id(&info.cell_id) {
            return Err(CoreError::BadRequest("invalid cell_id".into()));
        }
        let json = serde_json::to_vec(info)
            .map_err(|_| CoreError::Internal("cell encoding failed".into()))?;
        let (map, ver) = self.shared.keys.cell_registry();
        let res = self.shared.pool.with_conn(|c| {
            script
                .key(&map)
                .key(&ver)
                .arg(&info.cell_id)
                .arg(info.pool.as_str())
                .arg(&json[..])
                .invoke::<Value>(c)
                .and_then(|v| script_items(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, items)) => match items.first().and_then(value_u64) {
                Some(v) => Ok(Some(v)),
                None => {
                    log_err(op, &protocol_error());
                    Err(registry_unavailable())
                }
            },
            Ok((1, _)) => Err(POOL_CHANGE),
            Ok((2, _)) => Ok(None),
            Ok(_) => {
                log_err(op, &protocol_error());
                Err(registry_unavailable())
            }
            Err(e) => {
                log_err(op, &e);
                Err(registry_unavailable())
            }
        }
    }
}

impl CellRegistryStore for RedisCellRegistryStore {
    fn upsert(&self, info: &CellInfo) -> CoreResult<u64> {
        self.write("cells.upsert", &self.shared.cell_upsert, info)?
            .ok_or_else(|| {
                log_err("cells.upsert", &protocol_error());
                registry_unavailable()
            })
    }

    fn seed_if_absent(&self, info: &CellInfo) -> CoreResult<Option<u64>> {
        self.write("cells.seed", &self.shared.cell_seed, info)
    }

    fn set_status(&self, cell_id: &str, status: CellStatus) -> CoreResult<(CellInfo, u64)> {
        if !is_valid_id(cell_id) {
            return Err(CoreError::NotFound("cell".into()));
        }
        let (map, ver) = self.shared.keys.cell_registry();
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            sh.cell_set_status
                .key(&map)
                .key(&ver)
                .arg(cell_id)
                .arg(status_str(status))
                .invoke::<Value>(c)
                .and_then(|v| script_items(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, items)) => {
                let mut it = items.into_iter();
                let version = it.next().as_ref().and_then(value_u64);
                let info = it
                    .next()
                    .and_then(value_bytes)
                    .and_then(|raw| decode_cell(cell_id.as_bytes(), &raw));
                match (info, version) {
                    (Some(info), Some(version)) => Ok((info, version)),
                    _ => {
                        log_err("cells.set_status", &protocol_error());
                        Err(registry_unavailable())
                    }
                }
            }
            Ok((1, _)) => Err(CoreError::NotFound("cell".into())),
            Ok(_) => {
                log_err("cells.set_status", &protocol_error());
                Err(registry_unavailable())
            }
            Err(e) => {
                log_err("cells.set_status", &e);
                Err(registry_unavailable())
            }
        }
    }

    fn version(&self) -> CoreResult<u64> {
        let (_, ver) = self.shared.keys.cell_registry();
        match self
            .shared
            .pool
            .with_conn(|c| redis::cmd("GET").arg(&ver).query::<Option<u64>>(c))
        {
            Ok(v) => Ok(v.unwrap_or(0)),
            Err(e) => {
                log_err("cells.version", &e);
                Err(registry_unavailable())
            }
        }
    }

    /// Reads the version *before* the hash: the returned list is never older
    /// than the returned version, so a write racing this call at worst causes
    /// one extra reload on the next sync.
    fn load_all(&self) -> CoreResult<(Vec<CellInfo>, u64)> {
        let version = self.version()?;
        let (map, _) = self.shared.keys.cell_registry();
        let res = self.shared.pool.with_conn(|c| {
            redis::cmd("HGETALL")
                .arg(&map)
                .query::<Vec<(Vec<u8>, Vec<u8>)>>(c)
        });
        let entries = match res {
            Ok(e) => e,
            Err(e) => {
                log_err("cells.load_all", &e);
                return Err(registry_unavailable());
            }
        };
        let mut cells = Vec::with_capacity(entries.len());
        for (field, raw) in entries {
            match decode_cell(&field, &raw) {
                Some(info) => cells.push(info),
                None => {
                    tracing::error!(
                        store_op = "cells.load_all",
                        "cell registry holds an unreadable entry (keeping last snapshot)"
                    );
                    return Err(CoreError::Internal(
                        "cell registry holds an invalid entry".into(),
                    ));
                }
            }
        }
        Ok((cells, version))
    }
}

// ---------------------------------------------------------------------------
// Bundle
// ---------------------------------------------------------------------------

/// All shared stores over one pool.
#[derive(Debug, Clone)]
pub struct RedisStores {
    pub shared: Arc<RedisShared>,
    pub replay: Arc<RedisReplayStore>,
    pub idempotency: Arc<RedisIdempotencyStore>,
    pub devices: Arc<RedisDeviceRegistry>,
    pub pins: Arc<RedisTenantCellStore>,
    pub cells: Arc<RedisCellRegistryStore>,
    pub github: Arc<RedisGitHubStore>,
}

/// Store tuning shared by every replica.
#[derive(Debug, Clone, Copy)]
pub struct StoreSettings {
    pub idempotency_ttl_ms: u64,
    pub high_water_ttl_ms: u64,
    pub terminal_ttl_ms: u64,
    pub max_devices_per_seat: u32,
}

impl Default for StoreSettings {
    fn default() -> Self {
        Self {
            idempotency_ttl_ms: 15 * 60_000,
            high_water_ttl_ms: DEFAULT_HIGH_WATER_TTL_MS,
            terminal_ttl_ms: tamma_brain_core::store::DEFAULT_TERMINAL_TTL_MS,
            max_devices_per_seat: 8,
        }
    }
}

impl RedisStores {
    /// Build every store over an existing shared pool.
    pub fn from_shared(shared: Arc<RedisShared>, s: StoreSettings) -> Self {
        Self {
            replay: Arc::new(RedisReplayStore::new(shared.clone())),
            idempotency: Arc::new(RedisIdempotencyStore::with_ttls(
                shared.clone(),
                s.idempotency_ttl_ms,
                s.high_water_ttl_ms,
                s.terminal_ttl_ms,
            )),
            devices: Arc::new(RedisDeviceRegistry::new(
                shared.clone(),
                s.max_devices_per_seat,
            )),
            pins: Arc::new(RedisTenantCellStore::new(shared.clone())),
            cells: Arc::new(RedisCellRegistryStore::new(shared.clone())),
            github: Arc::new(RedisGitHubStore::new(
                shared.clone(),
                tamma_brain_core::github::QueueLimits::default(),
            )),
            shared,
        }
    }

    /// Connect (startup `PING`, fail closed) and build every store.
    pub fn connect(cfg: &RedisConfig, s: StoreSettings) -> Result<Self, ConfigError> {
        Ok(Self::from_shared(RedisShared::connect(cfg)?, s))
    }
}
