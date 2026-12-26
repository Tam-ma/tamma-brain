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
    cells::{CellRegistryStore, TenantCellStore},
    store::{
        IdemKey, IdemOutcome, IdempotencyStore, Op, PositionWrite, RunHead, RunMark, RunPosition,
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
    dev_register: Script,
    dev_revoke: Script,
    head_write: Script,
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
            idem_store: Script::new(scripts::IDEM_STORE),
            terminal_claim: Script::new(scripts::TERMINAL_CLAIM),
            head_write: Script::new(scripts::HEAD_WRITE),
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
        let ttl_ms = ttl_ms.max(1);
        Self {
            shared,
            ttl_ms,
            hwm_ttl_ms: high_water_ttl_ms.max(ttl_ms),
            terminal_ttl_ms: terminal_ttl_ms.max(1),
        }
    }

    fn head_write(
        &self,
        scope: &[u8; 16],
        how: &str,
        token: &str,
        since_ms: u64,
        seat: Option<(&str, &str)>,
    ) -> Result<bool, StoreUnavailable> {
        let sh = &self.shared;
        let key = sh.keys.head(scope);
        let revoked = match seat {
            Some((t, s)) => Some(sh.keys.devices(t, s).ok_or(StoreUnavailable)?.1),
            None => None,
        };
        sh.pool
            .with_conn(|c| {
                let mut inv = sh.head_write.prepare_invoke();
                inv.key(&key);
                if let Some(ref rev) = revoked {
                    inv.key(rev);
                }
                inv.arg(how).arg(token).arg(since_ms);
                if revoked.is_some() {
                    inv.arg(ERASED_SEAT_MARKER);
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
        seat: Option<(&str, &str)>,
    ) -> IdemOutcome {
        let sh = &self.shared;
        let entry = sh.keys.idem(&key.scope, key.op, key.step_seq);
        let hwm = sh.keys.hwm(&key.scope);
        let pos = sh.keys.pos(&key.scope);
        let term = sh.keys.term(&key.scope);
        let revoked = match seat {
            Some((t, s)) => match sh.keys.devices(t, s) {
                Some((_, rev)) => Some(rev),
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
            if let Some(ref rev) = revoked {
                inv.key(rev);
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
            if revoked.is_some() {
                inv.arg(ERASED_SEAT_MARKER);
            }
            inv.invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => IdemOutcome::Miss,
            Ok((1, Some(stored))) => Self::classify(&stored, &fingerprint),
            Ok((2, _)) => IdemOutcome::Conflict,
            Ok((3, Some(record))) => IdemOutcome::Hit(Arc::from(record)),
            Ok((4, _)) => IdemOutcome::SeatErased,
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
        seat: Option<(&str, &str)>,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        let sh = &self.shared;
        let (term, pos) = (sh.keys.term(scope), sh.keys.pos(scope));
        let revoked = match seat {
            Some((t, s)) => Some(sh.keys.devices(t, s).ok_or(StoreUnavailable)?.1),
            None => None,
        };
        sh.pool
            .with_conn(|c| {
                let mut inv = sh.terminal_claim.prepare_invoke();
                inv.key(&term).key(&pos);
                if let Some(ref rev) = revoked {
                    inv.key(rev);
                }
                inv.arg(&record[..]).arg(self.terminal_ttl_ms);
                if revoked.is_some() {
                    inv.arg(ERASED_SEAT_MARKER);
                }
                inv.invoke::<Option<Vec<u8>>>(c)
            })
            .map(|o| o.map(Arc::from))
            .map_err(|e| {
                log_err("idempotency.claim_terminal", &e);
                StoreUnavailable
            })
    }

    /// Compare a stored `fingerprint ‖ body` against `fingerprint`.
    fn classify(stored: &[u8], fingerprint: &[u8; 32]) -> IdemOutcome {
        if stored.len() < FP_LEN {
            return IdemOutcome::Conflict;
        }
        let (fp, body) = stored.split_at(FP_LEN);
        if ct_eq(fp, fingerprint) {
            IdemOutcome::Hit(Arc::from(body))
        } else {
            IdemOutcome::Conflict
        }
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
            Ok(Some(stored)) => Self::classify(&stored, fingerprint),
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
        seat: (&str, &str),
        _now_ms: u64,
    ) -> IdemOutcome {
        self.store_at_inner(key, fingerprint, body, position, Some(seat))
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

    fn head_note_for_seat(
        &self,
        scope: &[u8; 16],
        token: &str,
        since_ms: u64,
        seat: (&str, &str),
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "note", token, since_ms, Some(seat))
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
        seat: (&str, &str),
    ) -> Result<bool, StoreUnavailable> {
        self.head_write(scope, "renew", token, since_ms, Some(seat))
    }

    fn head_raise(&self, scope: &[u8; 16], since_ms: u64) -> Result<(), StoreUnavailable> {
        self.head_write(scope, "raise", "", since_ms, None)
            .map(|_| ())
    }

    fn head_raise_for_seat(
        &self,
        scope: &[u8; 16],
        since_ms: u64,
        seat: (&str, &str),
    ) -> Result<(), StoreUnavailable> {
        self.head_write(scope, "raise", "", since_ms, Some(seat))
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
        self.claim_terminal_inner(scope, record, None)?
            .ok_or(StoreUnavailable)
    }

    fn claim_terminal_for_seat(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
        seat: (&str, &str),
        _now_ms: u64,
    ) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        self.claim_terminal_inner(scope, record, Some(seat))
    }

    fn erase_seat_runs(
        &self,
        tenant: &str,
        seat: &str,
        _now_ms: u64,
        classify: tamma_brain_core::store::RunTokenClassifier<'_>,
    ) -> Result<tamma_brain_core::store::SeatRunEraseReport, StoreUnavailable> {
        const SCAN_COUNT: u64 = 500;
        let sh = &self.shared;
        let mut report = tamma_brain_core::store::SeatRunEraseReport::default();

        // Pass 1: SCAN all `head` keys in batches.
        let head_pat = sh.keys.head_pattern();
        let mut cursor: u64 = 0;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = sh
                .pool
                .with_conn(|c| {
                    redis::cmd("SCAN")
                        .arg(cursor)
                        .arg("MATCH")
                        .arg(&head_pat)
                        .arg("COUNT")
                        .arg(SCAN_COUNT)
                        .query(c)
                })
                .map_err(|e| {
                    log_err("idempotency.erase_seat_runs.scan_head", &e);
                    StoreUnavailable
                })?;
            if !keys.is_empty() {
                let vals: Vec<Option<String>> = sh
                    .pool
                    .with_conn(|c| redis::cmd("MGET").arg(&keys).query(c))
                    .map_err(|e| {
                        log_err("idempotency.erase_seat_runs.mget_head", &e);
                        StoreUnavailable
                    })?;
                let mut del_keys: Vec<String> = Vec::new();
                for (k, val) in keys.iter().zip(vals.iter()) {
                    let Some(raw) = val else {
                        continue; // vanished concurrently
                    };
                    let Some((_, tok)) = raw.split_once('|') else {
                        tracing::warn!(store_op = "erase_seat_runs", "unreadable head key value");
                        return Err(StoreUnavailable);
                    };
                    let Ok((t, s)) = classify(tok) else {
                        tracing::warn!(store_op = "erase_seat_runs", "cannot classify head token");
                        return Err(StoreUnavailable);
                    };
                    if t == tenant && s == seat {
                        let Some(scope) = KeySpace::parse_run_scope(k) else {
                            tracing::warn!(store_op = "erase_seat_runs", "unparseable head scope");
                            return Err(StoreUnavailable);
                        };
                        del_keys.push(sh.keys.head(&scope));
                        del_keys.push(sh.keys.term(&scope));
                        del_keys.push(sh.keys.pos(&scope));
                        del_keys.push(sh.keys.hwm(&scope));
                        report.heads_deleted += 1;
                    }
                }
                if !del_keys.is_empty() {
                    sh.pool
                        .with_conn(|c| redis::cmd("DEL").arg(&del_keys).query::<i64>(c))
                        .map_err(|e| {
                            log_err("idempotency.erase_seat_runs.del_head", &e);
                            StoreUnavailable
                        })?;
                }
            }
            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }

        // Pass 2: SCAN all `term` keys in batches. Also backfill TTL on
        // pre-TTL `term` keys belonging to other seats.
        let term_pat = sh.keys.term_pattern();
        let mut cursor: u64 = 0;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = sh
                .pool
                .with_conn(|c| {
                    redis::cmd("SCAN")
                        .arg(cursor)
                        .arg("MATCH")
                        .arg(&term_pat)
                        .arg("COUNT")
                        .arg(SCAN_COUNT)
                        .query(c)
                })
                .map_err(|e| {
                    log_err("idempotency.erase_seat_runs.scan_term", &e);
                    StoreUnavailable
                })?;
            if !keys.is_empty() {
                let vals: Vec<Option<Vec<u8>>> = sh
                    .pool
                    .with_conn(|c| redis::cmd("MGET").arg(&keys).query(c))
                    .map_err(|e| {
                        log_err("idempotency.erase_seat_runs.mget_term", &e);
                        StoreUnavailable
                    })?;
                let mut del_keys: Vec<String> = Vec::new();
                let mut other_keys: Vec<&String> = Vec::new();
                for (k, val) in keys.iter().zip(vals.iter()) {
                    let Some(raw) = val else {
                        continue; // expired or deleted concurrently
                    };
                    let Some(tok) = tamma_brain_core::store::terminal_run_token(raw) else {
                        tracing::warn!(store_op = "erase_seat_runs", "unreadable term key value");
                        return Err(StoreUnavailable);
                    };
                    let Ok((t, s)) = classify(&tok) else {
                        tracing::warn!(store_op = "erase_seat_runs", "cannot classify term token");
                        return Err(StoreUnavailable);
                    };
                    if t == tenant && s == seat {
                        let Some(scope) = KeySpace::parse_run_scope(k) else {
                            tracing::warn!(store_op = "erase_seat_runs", "unparseable term scope");
                            return Err(StoreUnavailable);
                        };
                        del_keys.push(sh.keys.head(&scope));
                        del_keys.push(sh.keys.term(&scope));
                        del_keys.push(sh.keys.pos(&scope));
                        del_keys.push(sh.keys.hwm(&scope));
                        report.terminals_deleted += 1;
                    } else {
                        other_keys.push(k);
                    }
                }
                if !del_keys.is_empty() {
                    sh.pool
                        .with_conn(|c| redis::cmd("DEL").arg(&del_keys).query::<i64>(c))
                        .map_err(|e| {
                            log_err("idempotency.erase_seat_runs.del_term", &e);
                            StoreUnavailable
                        })?;
                }
                if !other_keys.is_empty() {
                    let ttls: Vec<i64> = sh
                        .pool
                        .with_conn(|c| {
                            let mut pipe = redis::pipe();
                            for k in &other_keys {
                                pipe.cmd("PTTL").arg(*k);
                            }
                            pipe.query(c)
                        })
                        .map_err(|e| {
                            log_err("idempotency.erase_seat_runs.pttl_term", &e);
                            StoreUnavailable
                        })?;
                    let needs_ttl: Vec<&String> = other_keys
                        .iter()
                        .zip(ttls.iter())
                        .filter_map(|(k, &ttl)| (ttl == -1).then_some(*k))
                        .collect();
                    if !needs_ttl.is_empty() {
                        sh.pool
                            .with_conn(|c| {
                                let mut pipe = redis::pipe();
                                for k in &needs_ttl {
                                    pipe.cmd("PEXPIRE").arg(*k).arg(self.terminal_ttl_ms);
                                }
                                pipe.query::<Vec<i64>>(c)
                            })
                            .map_err(|e| {
                                log_err("idempotency.erase_seat_runs.pexpire_term", &e);
                                StoreUnavailable
                            })?;
                        report.terminals_ttl_set += needs_ttl.len();
                    }
                }
            }
            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }

        Ok(report)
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
        let Some((pin, counts)) = self.shared.keys.pin(pool, tenant) else {
            return Err(None);
        };
        if !is_valid_id(cell_id) {
            return Err(None);
        }
        let sh = &self.shared;
        let res = sh.pool.with_conn(|c| {
            sh.pin_cas
                .key(&pin)
                .key(&counts)
                .arg(if expected.is_some() { "1" } else { "0" })
                .arg(expected.unwrap_or(""))
                .arg(cell_id)
                .invoke::<Value>(c)
                .and_then(|v| status_reply(v).ok_or_else(protocol_error))
        });
        match res {
            Ok((0, _)) => Ok(()),
            Ok((1, current)) => Err(current.and_then(|b| String::from_utf8(b).ok())),
            Ok(_) => {
                log_err("pins.compare_and_set", &protocol_error());
                Err(None)
            }
            Err(e) => {
                log_err("pins.compare_and_set", &e);
                Err(None)
            }
        }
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
