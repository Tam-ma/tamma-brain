//! Redis [`GitHubStore`]: GitHub App state shared by every gateway replica.
//!
//! | Key | Type | Purpose |
//! |---|---|---|
//! | `<p>:gh:dlv:<sha256 hex>` | string | webhook delivery id seen (`PX` 7 days) |
//! | `<p>:gh:state:<sha256 hex>` | string | install `state` → JSON `InstallState` (`PX` 10 min) |
//! | `<p>:gh:pending:<sha256 hex>` | string | confirmation ticket → JSON `PendingLink` (`PX` 10 min) |
//! | `<p>:gh:inst:{<id>}:links` | hash | tenant → `seat|github_user_id|linked_at_ms`, then `|own` for the user's own account (no repo list is kept) |
//! | `<p>:gh:inst:{<id>}:seen` | hash | tenant → last binding made or renewed (ms) |
//! | `<p>:gh:inst:{<id>}:allow:<tenant>` | set | repo ids the tenant's link allows |
//! | `<p>:gh:inst:{<id>}:repos` | set | repo ids with bindings |
//! | `<p>:gh:inst:{<id>}:repo:<repo>` | zset | `tenant/seat` scored by binding expiry |
//! | `<p>:gh:seat:{<tenant>/<seat>}:binds` | zset | `<installation>:<repo>` scored by expiry (reverse index) |
//! | `<p>:gh:seat:{<tenant>/<seat>}:links` | set | installations this seat linked (reverse index) |
//! | `<p>:gh:tenant:{<tenant>}:insts` | set | installations linked to the tenant (reverse index) |
//! | `<p>:gh:seat:{<tenant>/<seat>}:q` | list | `<seq> <at_ms> <event json>`, oldest first |
//! | `<p>:gh:seat:{<tenant>/<seat>}:seq` | string | last `seq` |
//! | `<p>:gh:seat:{<tenant>/<seat>}:gap` | string | highest dropped, unacknowledged `seq` |
//!
//! Every operation is safe to retry after an ambiguous failure (the pool
//! retries once on a transport error): a delivery id is claimed with a
//! per-call nonce, a state or ticket is taken by marking it with the
//! caller's nonce, and a push that already landed is recognised by its
//! payload (which names the delivery).
//!
//! Queue, binding, and link updates run as single Lua scripts against the
//! single-node Redis instance so the seat's erased marker and forward/reverse
//! indexes are checked and written atomically.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use redis::{Commands, Script, Value};
use tamma_brain_core::{
    github::{
        GitHubStore, InstallState, InstallationLink, LinkUse, PendingLink, QueueLimits, QueueRead,
        Queued, SeatRef, BINDING_TTL_MS, DELIVERY_TTL_MS, PENDING_TTL_MS, STATE_TTL_MS,
    },
    util::sha256,
    CoreError, CoreResult,
};

use crate::{log_err, RedisShared};

/// Append one event, trim by age and cap, keep the gap marker.
///
/// * `KEYS[1]` list, `KEYS[2]` seq, `KEYS[3]` gap, `KEYS[4]` this payload's
///   push marker (a retry of a push that landed returns its `seq`),
///   `KEYS[5]` optional seat revoked/erased set
/// * `ARGV[1]` payload, `ARGV[2]` now ms, `ARGV[3]` cap, `ARGV[4]` ttl ms,
///   `ARGV[5]` optional erased-seat marker
///
/// Returns the new `seq` (decimal string), or `"0"` if the seat is erased.
pub const QUEUE_PUSH: &str = r#"
if KEYS[5] and ARGV[5] and ARGV[5] ~= '' and redis.call('SISMEMBER', KEYS[5], ARGV[5]) == 1 then
  return '0'
end
local done = redis.call('GET', KEYS[4])
if done then return done end
local now = tonumber(ARGV[2])
local cap = tonumber(ARGV[3])
local ttl = tonumber(ARGV[4])
local prev = tonumber(redis.call('GET', KEYS[2]) or '0')
local seq = math.max(prev + 1, now * 1000)
local seqs = string.format('%.0f', seq)
redis.call('SET', KEYS[2], seqs, 'PX', ttl)
redis.call('RPUSH', KEYS[1], seqs .. ' ' .. string.format('%.0f', now) .. ' ' .. ARGV[1])
local dropped = 0
local cutoff = now - ttl
while true do
  local head = redis.call('LINDEX', KEYS[1], 0)
  if not head then break end
  local s, at = string.match(head, '^(%d+) (%d+) ')
  if not s or tonumber(at) >= cutoff then break end
  redis.call('LPOP', KEYS[1])
  if tonumber(s) > dropped then dropped = tonumber(s) end
end
local n = redis.call('LLEN', KEYS[1])
if n > cap then
  local last = redis.call('LINDEX', KEYS[1], n - cap - 1)
  local s = string.match(last, '^(%d+) ')
  redis.call('LTRIM', KEYS[1], n - cap, -1)
  if s and tonumber(s) > dropped then dropped = tonumber(s) end
end
if dropped > 0 then
  local g = tonumber(redis.call('GET', KEYS[3]) or '0')
  if dropped > g then g = dropped end
  redis.call('SET', KEYS[3], string.format('%.0f', g), 'PX', ttl)
elseif redis.call('EXISTS', KEYS[3]) == 1 then
  redis.call('PEXPIRE', KEYS[3], ttl)
end
redis.call('PEXPIRE', KEYS[1], ttl)
redis.call('SET', KEYS[4], seqs, 'PX', 60000)
return seqs
"#;

/// Take a single-use value, retry-safe.
///
/// * `KEYS[1]` the value's key
/// * `ARGV[1]` the caller's nonce
///
/// The first call marks the value as taken by its nonce (kept a minute) and
/// returns it; a retry with the same nonce gets it again; anyone else gets
/// nil.
pub const TAKE_ONCE: &str = r#"
local v = redis.call('GET', KEYS[1])
if not v then return false end
local n, rest = string.match(v, '^taken|([^|]*)|(.*)$')
if n then
  if n == ARGV[1] then return rest end
  return false
end
redis.call('SET', KEYS[1], 'taken|' .. ARGV[1] .. '|' .. v, 'PX', 60000)
return v
"#;

/// Acknowledge up to a cursor, drop expired events, read the oldest.
///
/// * `KEYS[1]` list, `KEYS[2]` gap
/// * `ARGV[1]` cursor, `ARGV[2]` limit, `ARGV[3]` now ms, `ARGV[4]` ttl ms
///
/// Returns `{gap, entry...}` (`gap` decimal, `0` = none).
pub const QUEUE_READ: &str = r#"
local cursor = tonumber(ARGV[1])
local limit = tonumber(ARGV[2])
local now = tonumber(ARGV[3])
local ttl = tonumber(ARGV[4])
local cutoff = now - ttl
local g = tonumber(redis.call('GET', KEYS[2]) or '0')
while true do
  local head = redis.call('LINDEX', KEYS[1], 0)
  if not head then break end
  local s, at = string.match(head, '^(%d+) (%d+) ')
  if not s then break end
  if tonumber(s) <= cursor then
    redis.call('LPOP', KEYS[1])
  elseif tonumber(at) < cutoff then
    redis.call('LPOP', KEYS[1])
    if tonumber(s) > g then g = tonumber(s) end
  else
    break
  end
end
if g ~= 0 and g <= cursor then
  redis.call('DEL', KEYS[2])
  g = 0
elseif g ~= 0 then
  redis.call('SET', KEYS[2], string.format('%.0f', g), 'PX', ttl)
end
local out = {string.format('%.0f', g)}
local items = redis.call('LRANGE', KEYS[1], 0, limit - 1)
for i = 1, #items do out[#out + 1] = items[i] end
return out
"#;

/// Bind a repo to a seat, checking the seat's erased marker and updating both
/// forward and reverse indexes atomically in one script.
///
/// * `KEYS[1]` the repo's seats, `KEYS[2]` repos with bindings, `KEYS[3]`
///   links, `KEYS[4]` seen, `KEYS[5]` seat reverse binds zset,
///   `KEYS[6]` seat revoked/erased set
/// * `ARGV[1]` seat key, `ARGV[2]` expiry ms, `ARGV[3]` ttl ms, `ARGV[4]`
///   repo id, `ARGV[5]` tenant, `ARGV[6]` now ms, `ARGV[7]` `<inst>:<repo>`,
///   `ARGV[8]` erased-seat marker
///
/// Returns `1` on success, `0` if the seat is erased.
pub const BIND: &str = r#"
if KEYS[6] and ARGV[8] and ARGV[8] ~= '' and redis.call('SISMEMBER', KEYS[6], ARGV[8]) == 1 then
  return 0
end
redis.call('ZADD', KEYS[5], ARGV[2], ARGV[7])
redis.call('PEXPIRE', KEYS[5], ARGV[3])
redis.call('ZREMRANGEBYSCORE', KEYS[5], '-inf', ARGV[6])
redis.call('SADD', KEYS[2], ARGV[4])
redis.call('PEXPIRE', KEYS[2], ARGV[3])
redis.call('ZADD', KEYS[1], ARGV[2], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[3])
if redis.call('HEXISTS', KEYS[3], ARGV[5]) == 1 then
  redis.call('HSET', KEYS[4], ARGV[5], ARGV[6])
end
return 1
"#;

/// Link a GitHub App installation to a tenant, checking the linking seat's
/// erased marker and updating both forward and reverse indexes atomically.
///
/// * `KEYS[1]` seat revoked/erased set, `KEYS[2]` seat links set,
///   `KEYS[3]` tenant installations set, `KEYS[4]` installation allow set,
///   `KEYS[5]` installation links hash
/// * `ARGV[1]` erased-seat marker, `ARGV[2]` installation id, `ARGV[3]` tenant,
///   `ARGV[4]` link value, `ARGV[5..]` allowed repo ids
///
/// Returns `1` on success, `0` if the seat is erased.
pub const LINK_INSTALLATION: &str = r#"
if KEYS[1] and ARGV[1] and ARGV[1] ~= '' and redis.call('SISMEMBER', KEYS[1], ARGV[1]) == 1 then
  return 0
end
redis.call('SADD', KEYS[2], ARGV[2])
redis.call('SADD', KEYS[3], ARGV[2])
redis.call('DEL', KEYS[4])
for i = 5, #ARGV do
  redis.call('SADD', KEYS[4], ARGV[i])
end
redis.call('HSET', KEYS[5], ARGV[3], ARGV[4])
return 1
"#;

/// Take a seat (or, with an empty one, nobody) and every expired binding off
/// a repo, removing the seat's reverse binding in the same script when given;
/// forget the repo's number once nobody is bound to it.
///
/// * `KEYS[1]` the repo's seats, `KEYS[2]` repos with bindings,
///   optional `KEYS[3]` seat reverse binds zset
/// * `ARGV[1]` seat key or empty, `ARGV[2]` now ms, `ARGV[3]` repo id,
///   optional `ARGV[4]` `<inst>:<repo>`
pub const UNBIND: &str = r#"
local n = 0
if ARGV[1] ~= '' then n = redis.call('ZREM', KEYS[1], ARGV[1]) end
if KEYS[3] and ARGV[4] and ARGV[4] ~= '' then
  redis.call('ZREM', KEYS[3], ARGV[4])
end
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[2])
if redis.call('EXISTS', KEYS[1]) == 0 then redis.call('SREM', KEYS[2], ARGV[3]) end
return n
"#;

/// Remove a seat's reverse link entry only if the installation's forward link
/// for `tenant` no longer points to `prev_seat_id`.
///
/// * `KEYS[1]` installation links hash, `KEYS[2]` previous seat links set
/// * `ARGV[1]` tenant, `ARGV[2]` previous seat id, `ARGV[3]` installation id
pub const CLEAN_PREV_LINK: &str = r#"
local v = redis.call('HGET', KEYS[1], ARGV[1])
if v then
  local cur_seat = string.match(v, '^([^|]*)|')
  if cur_seat == ARGV[2] then
    return 0
  end
end
return redis.call('SREM', KEYS[2], ARGV[3])
"#;

/// Atomically remove a tenant's installation link and the seat's reverse entry
/// when the forward link still belongs to `seat_id` (and `linked_at <= at_ms`
/// when `at_ms > 0`). If the forward link is absent or belongs to another seat,
/// only the stale reverse entry is removed.
///
/// * `KEYS[1]` inst links hash, `KEYS[2]` inst seen hash, `KEYS[3]` inst allow
///   set, `KEYS[4]` tenant insts set, `KEYS[5]` seat links set
/// * `ARGV[1]` tenant, `ARGV[2]` seat id, `ARGV[3]` inst id, `ARGV[4]` at_ms
///
/// Returns `1` removed forward+reverse, `0` removed stale reverse only, `-1`
/// kept (re-linked after `at_ms`).
pub const UNLINK_SEAT_LINK: &str = r#"
local v = redis.call('HGET', KEYS[1], ARGV[1])
if not v then
  redis.call('SREM', KEYS[5], ARGV[3])
  return 0
end
local cur_seat, _, at_s = string.match(v, '^([^|]*)|([^|]*)|(%d+)')
if cur_seat ~= ARGV[2] then
  redis.call('SREM', KEYS[5], ARGV[3])
  return 0
end
local at_ms = tonumber(ARGV[4])
if at_ms > 0 and at_s and tonumber(at_s) > at_ms then
  return -1
end
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('HDEL', KEYS[2], ARGV[1])
redis.call('DEL', KEYS[3])
redis.call('SREM', KEYS[4], ARGV[3])
redis.call('SREM', KEYS[5], ARGV[3])
return 1
"#;

/// Atomically remove a binding in both directions ONLY while the installation's
/// forward link for `tenant` still belongs to `link_seat_id` (and `linked_at <= at_ms`
/// when `at_ms > 0`).
///
/// * `KEYS[1]` inst links hash, `KEYS[2]` the repo's seats zset, `KEYS[3]`
///   repos with bindings set, `KEYS[4]` bound seat's reverse binds zset
/// * `ARGV[1]` tenant, `ARGV[2]` link_seat_id, `ARGV[3]` at_ms, `ARGV[4]`
///   member seat key (`tenant/seat`), `ARGV[5]` repo id, `ARGV[6]` `<inst>:<repo>`
pub const UNBIND_IF_LINKED: &str = r#"
local v = redis.call('HGET', KEYS[1], ARGV[1])
if not v then return 0 end
local cur_seat, _, at_s = string.match(v, '^([^|]*)|([^|]*)|(%d+)')
if cur_seat ~= ARGV[2] then return 0 end
local at_ms = tonumber(ARGV[3])
if at_ms > 0 and at_s and tonumber(at_s) > at_ms then return 0 end
local n = redis.call('ZREM', KEYS[2], ARGV[4])
redis.call('ZREM', KEYS[4], ARGV[6])
if redis.call('EXISTS', KEYS[2]) == 0 then
  redis.call('SREM', KEYS[3], ARGV[5])
end
return n
"#;

/// Remove a link unless it was made again or used since it was read.
///
/// * `KEYS[1]` links, `KEYS[2]` seen, `KEYS[3]` the tenant's repo list
/// * `ARGV[1]` tenant, `ARGV[2]` linked at ms, `ARGV[3]` seen ms or empty
///
/// Returns the removed link's value, or nil.
pub const REMOVE_UNUSED: &str = r#"
local v = redis.call('HGET', KEYS[1], ARGV[1])
if not v or string.match(v, '^[^|]*|[^|]*|(%d+)') ~= ARGV[2] then return false end
if (redis.call('HGET', KEYS[2], ARGV[1]) or '') ~= ARGV[3] then return false end
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('HDEL', KEYS[2], ARGV[1])
redis.call('DEL', KEYS[3])
return v
"#;

/// Marks a link on the linking user's own account.
const OWN: &str = "own";

struct SeatKeys {
    q: String,
    seq: String,
    gap: String,
    binds: String,
    links: String,
}

/// Shared GitHub App store.
pub struct RedisGitHubStore {
    shared: Arc<RedisShared>,
    limits: QueueLimits,
    push: Script,
    read: Script,
    take_once: Script,
    bind: Script,
    link_inst: Script,
    unbind: Script,
    remove_unused: Script,
}

impl std::fmt::Debug for RedisGitHubStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisGitHubStore").finish_non_exhaustive()
    }
}

fn unavailable(op: &'static str, e: &redis::RedisError) -> CoreError {
    log_err(op, e);
    CoreError::Internal("github store unavailable".into())
}

impl RedisGitHubStore {
    pub fn new(shared: Arc<RedisShared>, limits: QueueLimits) -> Self {
        Self {
            shared,
            limits,
            push: Script::new(QUEUE_PUSH),
            read: Script::new(QUEUE_READ),
            take_once: Script::new(TAKE_ONCE),
            bind: Script::new(BIND),
            link_inst: Script::new(LINK_INSTALLATION),
            unbind: Script::new(UNBIND),
            remove_unused: Script::new(REMOVE_UNUSED),
        }
    }

    fn p(&self) -> &str {
        self.shared.keys().prefix()
    }

    fn inst_links(&self, inst: u64) -> String {
        format!("{}:gh:inst:{{{inst}}}:links", self.p())
    }

    fn inst_seen(&self, inst: u64) -> String {
        format!("{}:gh:inst:{{{inst}}}:seen", self.p())
    }

    /// Take `seat` off a repo ("" for nobody) and forget the repo's number
    /// when nobody is bound to it any more.
    fn unbind_one(
        &self,
        c: &mut redis::Connection,
        inst: u64,
        repo: u64,
        seat: &str,
        now_ms: u64,
    ) -> redis::RedisResult<i64> {
        self.unbind
            .key(self.inst_repo(inst, repo))
            .key(self.inst_repos(inst))
            .arg(seat)
            .arg(now_ms)
            .arg(repo)
            .invoke(c)
    }

    /// Take every seat of a tenant off every repo of an installation.
    fn unbind_tenant(
        &self,
        c: &mut redis::Connection,
        inst: u64,
        tenant: &str,
    ) -> redis::RedisResult<()> {
        let repos: Vec<u64> = c.smembers(self.inst_repos(inst))?;
        repos
            .into_iter()
            .try_for_each(|r| self.unbind_tenant_from(c, inst, tenant, r))
    }

    fn unbind_tenant_from(
        &self,
        c: &mut redis::Connection,
        inst: u64,
        tenant: &str,
        repo: u64,
    ) -> redis::RedisResult<()> {
        let members: Vec<String> = c.zrange(self.inst_repo(inst, repo), 0, -1)?;
        for m in members {
            let Some(seat) = SeatRef::parse(&m) else {
                return Err(redis::RedisError::from((
                    redis::ErrorKind::Parse,
                    "malformed github repo binding member",
                )));
            };
            if seat.tenant_id != tenant {
                continue;
            }
            let _: i64 = Script::new(UNBIND)
                .key(self.inst_repo(inst, repo))
                .key(self.inst_repos(inst))
                .key(self.seat(&seat).binds)
                .arg(&m)
                .arg(0u64)
                .arg(repo)
                .arg(format!("{inst}:{repo}"))
                .invoke(c)?;
        }
        Ok(())
    }

    fn unbind_tenant_if_linked(
        &self,
        c: &mut redis::Connection,
        inst: u64,
        tenant: &str,
        link_seat: &SeatRef,
        at_ms: u64,
    ) -> redis::RedisResult<()> {
        let repos: Vec<u64> = c.smembers(self.inst_repos(inst))?;
        let links = self.inst_links(inst);
        for repo in repos {
            let members: Vec<String> = c.zrange(self.inst_repo(inst, repo), 0, -1)?;
            for m in members {
                let Some(seat) = SeatRef::parse(&m) else {
                    return Err(redis::RedisError::from((
                        redis::ErrorKind::Parse,
                        "malformed github repo binding member",
                    )));
                };
                if seat.tenant_id != tenant {
                    continue;
                }
                let _: i64 = Script::new(UNBIND_IF_LINKED)
                    .key(&links)
                    .key(self.inst_repo(inst, repo))
                    .key(self.inst_repos(inst))
                    .key(self.seat(&seat).binds)
                    .arg(tenant)
                    .arg(&link_seat.seat_id)
                    .arg(at_ms)
                    .arg(&m)
                    .arg(repo)
                    .arg(format!("{inst}:{repo}"))
                    .invoke(c)?;
            }
        }
        Ok(())
    }

    /// Every key matching `<prefix>*<suffix>`, as the text in between.
    /// `SCAN`, so it never blocks Redis.
    fn scan(&self, op: &'static str, prefix: &str, suffix: &str) -> CoreResult<Vec<String>> {
        let glob: String = prefix
            .chars()
            .flat_map(|c| {
                let esc = matches!(c, '*' | '?' | '[' | ']' | '\\');
                esc.then_some('\\').into_iter().chain([c])
            })
            .collect();
        let pattern = format!("{glob}*{suffix}");
        let mut keys: Vec<String> = self.run(op, |c| {
            let mut out = Vec::new();
            let mut cursor = 0u64;
            loop {
                let (next, page): (u64, Vec<String>) = redis::cmd("SCAN")
                    .arg(cursor)
                    .arg("MATCH")
                    .arg(&pattern)
                    .arg("COUNT")
                    .arg(500)
                    .query(c)?;
                out.extend(page);
                cursor = next;
                if cursor == 0 {
                    return Ok(out);
                }
            }
        })?;
        keys.sort();
        keys.dedup();
        Ok(keys
            .iter()
            .filter_map(|k| k.strip_prefix(prefix)?.strip_suffix(suffix))
            .map(str::to_string)
            .collect())
    }

    /// Installations with a `links`, `repos` or `seen` key.
    fn scan_installations(&self, op: &'static str, suffix: &str) -> CoreResult<Vec<u64>> {
        let prefix = format!("{}:gh:inst:{{", self.p());
        Ok(self
            .scan(op, &prefix, &format!("}}:{suffix}"))?
            .iter()
            .filter_map(|i| i.parse().ok())
            .collect())
    }

    fn inst_allow(&self, inst: u64, tenant: &str) -> String {
        format!("{}:gh:inst:{{{inst}}}:allow:{tenant}", self.p())
    }

    fn take<T: serde::de::DeserializeOwned>(
        &self,
        op: &'static str,
        key: &str,
    ) -> CoreResult<Option<T>> {
        let nonce = hex::encode(rand_nonce());
        let raw = self.run(op, |c| {
            self.take_once
                .key(key)
                .arg(&nonce)
                .invoke::<Option<String>>(c)
        })?;
        Ok(raw.and_then(|v| serde_json::from_str(&v).ok()))
    }

    fn inst_repos(&self, inst: u64) -> String {
        format!("{}:gh:inst:{{{inst}}}:repos", self.p())
    }

    fn inst_repo(&self, inst: u64, repo: u64) -> String {
        format!("{}:gh:inst:{{{inst}}}:repo:{repo}", self.p())
    }

    fn tenant_insts(&self, tenant: &str) -> String {
        format!("{}:gh:tenant:{{{tenant}}}:insts", self.p())
    }

    fn seat(&self, seat: &SeatRef) -> SeatKeys {
        let base = format!("{}:gh:seat:{{{}}}", self.p(), seat.key());
        SeatKeys {
            q: format!("{base}:q"),
            seq: format!("{base}:seq"),
            gap: format!("{base}:gap"),
            binds: format!("{base}:binds"),
            links: format!("{base}:links"),
        }
    }

    fn run<T>(
        &self,
        op: &'static str,
        f: impl FnMut(&mut redis::Connection) -> redis::RedisResult<T>,
    ) -> CoreResult<T> {
        self.shared
            .pool()
            .with_conn(f)
            .map_err(|e| unavailable(op, &e))
    }

    fn live_seats(
        &self,
        c: &mut redis::Connection,
        key: &str,
        now_ms: u64,
    ) -> redis::RedisResult<Vec<SeatRef>> {
        let members: Vec<String> = redis::cmd("ZRANGEBYSCORE")
            .arg(key)
            .arg(format!("({now_ms}"))
            .arg("+inf")
            .query(c)?;
        Ok(members.iter().filter_map(|m| SeatRef::parse(m)).collect())
    }

    fn drop_repo(&self, c: &mut redis::Connection, inst: u64, repo: u64) -> redis::RedisResult<()> {
        let key = self.inst_repo(inst, repo);
        let members: Vec<String> = c.zrange(&key, 0, -1)?;
        for m in members.iter().filter_map(|m| SeatRef::parse(m)) {
            let _: i64 = c.zrem(self.seat(&m).binds, format!("{inst}:{repo}"))?;
        }
        let _: i64 = c.del(&key)?;
        let _: i64 = c.srem(self.inst_repos(inst), repo)?;
        Ok(())
    }
}

/// 16 random bytes from the OS (no `rand` dependency in this crate).
fn rand_nonce() -> [u8; 16] {
    let mut b = [0u8; 16];
    let id = uuid::Uuid::new_v4();
    b.copy_from_slice(id.as_bytes());
    b
}

fn parse_link(raw: &str, tenant: &str) -> Option<SeatRef> {
    SeatRef::new(tenant, raw.split('|').next()?).ok()
}

fn linked_at(raw: &str) -> Option<u64> {
    raw.split('|').nth(2)?.parse().ok()
}

fn is_own(raw: &str) -> bool {
    raw.split('|').nth(3) == Some(OWN)
}

impl GitHubStore for RedisGitHubStore {
    fn first_delivery(&self, delivery_id: &str, _now_ms: u64) -> CoreResult<bool> {
        let key = format!(
            "{}:gh:dlv:{}",
            self.p(),
            hex::encode(sha256(&[delivery_id.as_bytes()]))
        );
        let nonce = hex::encode(rand_nonce());
        self.run("github.first_delivery", |c| {
            let set: Option<String> = redis::cmd("SET")
                .arg(&key)
                .arg(&nonce)
                .arg("NX")
                .arg("PX")
                .arg(DELIVERY_TTL_MS)
                .query(c)?;
            if set.is_some() {
                return Ok(true);
            }
            // A retry after our own SET landed still counts as first.
            let cur: Option<String> = c.get(&key)?;
            Ok(cur.as_deref() == Some(nonce.as_str()))
        })
    }

    fn forget_delivery(&self, delivery_id: &str) -> CoreResult<()> {
        let key = format!(
            "{}:gh:dlv:{}",
            self.p(),
            hex::encode(sha256(&[delivery_id.as_bytes()]))
        );
        self.run("github.forget_delivery", |c| c.del::<_, i64>(&key))
            .map(|_| ())
    }

    fn put_state(
        &self,
        state_sha256: &[u8; 32],
        state: &InstallState,
        _now_ms: u64,
    ) -> CoreResult<()> {
        let key = format!("{}:gh:state:{}", self.p(), hex::encode(state_sha256));
        let value = serde_json::to_string(state).map_err(|e| CoreError::Internal(e.to_string()))?;
        self.run("github.put_state", |c| {
            redis::cmd("SET")
                .arg(&key)
                .arg(&value)
                .arg("PX")
                .arg(STATE_TTL_MS)
                .query::<()>(c)
        })
    }

    fn take_state(
        &self,
        state_sha256: &[u8; 32],
        _now_ms: u64,
    ) -> CoreResult<Option<InstallState>> {
        let key = format!("{}:gh:state:{}", self.p(), hex::encode(state_sha256));
        self.take("github.take_state", &key)
    }

    fn put_pending(
        &self,
        ticket_sha256: &[u8; 32],
        pending: &PendingLink,
        _now_ms: u64,
    ) -> CoreResult<()> {
        let key = format!("{}:gh:pending:{}", self.p(), hex::encode(ticket_sha256));
        let value =
            serde_json::to_string(pending).map_err(|e| CoreError::Internal(e.to_string()))?;
        self.run("github.put_pending", |c| {
            redis::cmd("SET")
                .arg(&key)
                .arg(&value)
                .arg("PX")
                .arg(PENDING_TTL_MS)
                .query::<()>(c)
        })
    }

    fn take_pending(
        &self,
        ticket_sha256: &[u8; 32],
        _now_ms: u64,
    ) -> CoreResult<Option<PendingLink>> {
        let key = format!("{}:gh:pending:{}", self.p(), hex::encode(ticket_sha256));
        self.take("github.take_pending", &key)
    }

    fn has_links(&self, installation_id: u64) -> CoreResult<bool> {
        let links = self.inst_links(installation_id);
        self.run("github.has_links", |c| c.hlen::<_, u64>(&links))
            .map(|n| n > 0)
    }

    fn link_installation(&self, installation_id: u64, link: &InstallationLink) -> CoreResult<()> {
        let tenant = &link.seat.tenant_id;
        let mut repo_ids = link.repo_ids.clone();
        repo_ids.sort_unstable();
        repo_ids.dedup();
        let mut value = format!(
            "{}|{}|{}",
            link.seat.seat_id, link.github_user_id, link.linked_at_ms
        );
        if link.own_account {
            value = format!("{value}|{OWN}");
            repo_ids.clear();
        }
        let links = self.inst_links(installation_id);
        let seat_links = self.seat(&link.seat).links;
        let allow = self.inst_allow(installation_id, tenant);
        let repos = self.inst_repos(installation_id);
        // Read the previous link and the bound repos once, outside the
        // retried writes, so a retry cannot mistake our own write for the
        // old one.
        let (prev, bound): (Option<String>, Vec<u64>) = self
            .run("github.link_installation", |c| {
                Ok((c.hget(&links, tenant)?, c.smembers(&repos)?))
            })?;
        let (_, rev_key) = self
            .shared
            .keys()
            .devices(&link.seat.tenant_id, &link.seat.seat_id)
            .ok_or_else(|| CoreError::BadRequest("invalid seat".into()))?;
        let written: i64 = self.run("github.link_installation", |c| {
            let mut inv = self.link_inst.prepare_invoke();
            inv.key(&rev_key)
                .key(&seat_links)
                .key(self.tenant_insts(tenant))
                .key(&allow)
                .key(&links)
                .arg(tamma_brain_core::auth::ERASED_SEAT_MARKER)
                .arg(installation_id)
                .arg(tenant)
                .arg(&value);
            for r in &repo_ids {
                inv.arg(*r);
            }
            inv.invoke(c)
        })?;
        if written == 0 {
            return Err(CoreError::Unauthorized("device has been revoked"));
        }
        let dropped: Vec<u64> = bound
            .into_iter()
            .filter(|r| !link.own_account && repo_ids.binary_search(r).is_err())
            .collect();
        self.run("github.link_installation", |c| {
            // The tenant's earlier link by another seat no longer exists: remove
            // its reverse entry only if the forward link still doesn't point to it.
            if let Some(prev) = prev.as_deref().and_then(|p| parse_link(p, tenant)) {
                if prev != link.seat {
                    let _: i64 = Script::new(CLEAN_PREV_LINK)
                        .key(self.inst_links(installation_id))
                        .key(self.seat(&prev).links)
                        .arg(tenant)
                        .arg(&prev.seat_id)
                        .arg(installation_id)
                        .invoke(c)?;
                }
            }
            // Repos the new link does not allow: unbind the tenant's seats.
            for repo in &dropped {
                self.unbind_tenant_from(c, installation_id, tenant, *repo)?;
            }
            Ok(())
        })
    }

    fn tenant_installations(&self, tenant_id: &str) -> CoreResult<Vec<u64>> {
        let key = self.tenant_insts(tenant_id);
        let mut v = self.run("github.tenant_installations", |c| {
            let ids: Vec<u64> = c.smembers(&key)?;
            // The index is advisory: keep only installations still linked.
            let mut live = Vec::with_capacity(ids.len());
            for id in ids {
                if c.hexists(self.inst_links(id), tenant_id)? {
                    live.push(id);
                } else {
                    let _: i64 = c.srem(&key, id)?;
                }
            }
            Ok(live)
        })?;
        v.sort_unstable();
        Ok(v)
    }

    fn installation_links(&self, installation_id: u64) -> CoreResult<Vec<InstallationLink>> {
        let links = self.inst_links(installation_id);
        let mut v: Vec<InstallationLink> = self.run("github.installation_links", |c| {
            let raw: Vec<(String, String)> = c.hgetall(&links)?;
            let mut out = Vec::new();
            for (tenant, value) in raw {
                let mut parts = value.split('|');
                let parsed = (|| {
                    let seat = SeatRef::new(&tenant, parts.next()?).ok()?;
                    Some((
                        seat,
                        parts.next()?.parse().ok()?,
                        parts.next()?.parse().ok()?,
                        parts.next() == Some(OWN),
                    ))
                })();
                let Some((seat, github_user_id, linked_at_ms, own_account)) = parsed else {
                    continue;
                };
                let mut repo_ids: Vec<u64> =
                    c.smembers(self.inst_allow(installation_id, &tenant))?;
                repo_ids.sort_unstable();
                out.push(InstallationLink {
                    seat,
                    github_user_id,
                    linked_at_ms,
                    repo_ids,
                    own_account,
                });
            }
            Ok(out)
        })?;
        v.sort_by(|a, b| a.seat.cmp(&b.seat));
        Ok(v)
    }

    fn link_allows(&self, installation_id: u64, tenant_id: &str, repo_id: u64) -> CoreResult<bool> {
        let links = self.inst_links(installation_id);
        let allow = self.inst_allow(installation_id, tenant_id);
        self.run("github.link_allows", |c| {
            let link: Option<String> = c.hget(&links, tenant_id)?;
            Ok(match link {
                Some(v) if is_own(&v) => true,
                Some(_) => c.sismember(&allow, repo_id)?,
                None => false,
            })
        })
    }

    fn is_linked(&self, installation_id: u64, tenant_id: &str) -> CoreResult<bool> {
        let links = self.inst_links(installation_id);
        self.run("github.is_linked", |c| c.hexists(&links, tenant_id))
    }

    fn bind_repo(
        &self,
        installation_id: u64,
        repo_id: u64,
        seat: &SeatRef,
        now_ms: u64,
    ) -> CoreResult<()> {
        let exp = now_ms + BINDING_TTL_MS;
        let repo_key = self.inst_repo(installation_id, repo_id);
        let repos = self.inst_repos(installation_id);
        let binds = self.seat(seat).binds;
        let (_, rev_key) = self
            .shared
            .keys()
            .devices(&seat.tenant_id, &seat.seat_id)
            .ok_or_else(|| CoreError::BadRequest("invalid seat".into()))?;
        let written: i64 = self.run("github.bind_repo", |c| {
            self.bind
                .key(&repo_key)
                .key(&repos)
                .key(self.inst_links(installation_id))
                .key(self.inst_seen(installation_id))
                .key(&binds)
                .key(&rev_key)
                .arg(seat.key())
                .arg(exp)
                .arg(BINDING_TTL_MS)
                .arg(repo_id)
                .arg(&seat.tenant_id)
                .arg(now_ms)
                .arg(format!("{installation_id}:{repo_id}"))
                .arg(tamma_brain_core::auth::ERASED_SEAT_MARKER)
                .invoke(c)
        })?;
        if written == 0 {
            return Err(CoreError::Unauthorized("device has been revoked"));
        }
        Ok(())
    }

    fn unbind_repo(&self, installation_id: u64, repo_id: u64, seat: &SeatRef) -> CoreResult<bool> {
        let binds = self.seat(seat).binds;
        self.run("github.unbind_repo", |c| {
            let n: i64 = Script::new(UNBIND)
                .key(self.inst_repo(installation_id, repo_id))
                .key(self.inst_repos(installation_id))
                .key(&binds)
                .arg(seat.key())
                .arg(0u64)
                .arg(repo_id)
                .arg(format!("{installation_id}:{repo_id}"))
                .invoke(c)?;
            Ok(n > 0)
        })
    }

    fn repo_seats(
        &self,
        installation_id: u64,
        repo_id: u64,
        now_ms: u64,
    ) -> CoreResult<Vec<SeatRef>> {
        let key = self.inst_repo(installation_id, repo_id);
        self.run("github.repo_seats", |c| self.live_seats(c, &key, now_ms))
    }

    fn bound_repos(&self, installation_id: u64) -> CoreResult<Vec<u64>> {
        let repos = self.inst_repos(installation_id);
        let mut v: Vec<u64> = self.run("github.bound_repos", |c| c.smembers(&repos))?;
        v.sort_unstable();
        Ok(v)
    }

    fn installation_seats(&self, installation_id: u64, now_ms: u64) -> CoreResult<Vec<SeatRef>> {
        let repos = self.inst_repos(installation_id);
        let links = self.inst_links(installation_id);
        let mut all = self.run("github.installation_seats", |c| {
            let mut all = Vec::new();
            let ids: Vec<u64> = c.smembers(&repos)?;
            for r in ids {
                all.extend(self.live_seats(c, &self.inst_repo(installation_id, r), now_ms)?);
            }
            let l: Vec<(String, String)> = c.hgetall(&links)?;
            all.extend(l.iter().filter_map(|(t, v)| parse_link(v, t)));
            Ok(all)
        })?;
        all.sort();
        all.dedup();
        Ok(all)
    }

    fn remove_repos(&self, installation_id: u64, repo_ids: &[u64]) -> CoreResult<()> {
        let links = self.inst_links(installation_id);
        self.run("github.remove_repos", |c| {
            for r in repo_ids {
                self.drop_repo(c, installation_id, *r)?;
            }
            let tenants: Vec<String> = c.hkeys(&links)?;
            for t in tenants {
                for chunk in repo_ids.chunks(500) {
                    let _: i64 = c.srem(self.inst_allow(installation_id, &t), chunk)?;
                }
            }
            Ok(())
        })
    }

    fn remove_installation(&self, installation_id: u64) -> CoreResult<()> {
        let repos = self.inst_repos(installation_id);
        let links = self.inst_links(installation_id);
        self.run("github.remove_installation", |c| {
            let ids: Vec<u64> = c.smembers(&repos)?;
            for r in ids {
                self.drop_repo(c, installation_id, r)?;
            }
            let l: Vec<(String, String)> = c.hgetall(&links)?;
            for (t, _) in &l {
                let _: i64 = c.del(self.inst_allow(installation_id, t))?;
            }
            for seat in l.iter().filter_map(|(t, v)| parse_link(v, t)) {
                let _: i64 = c.srem(self.seat(&seat).links, installation_id)?;
                let _: i64 = c.srem(self.tenant_insts(&seat.tenant_id), installation_id)?;
            }
            let _: i64 = c.del(&[&links, &repos, &self.inst_seen(installation_id)])?;
            Ok(())
        })
    }

    fn push(&self, seat: &SeatRef, payload: &str, now_ms: u64) -> CoreResult<u64> {
        let k = self.seat(seat);
        let marker = format!(
            "{}:gh:seat:{{{}}}:pushed:{}",
            self.p(),
            seat.key(),
            hex::encode(sha256(&[payload.as_bytes()]))
        );
        let revoked = self
            .shared
            .keys
            .devices(&seat.tenant_id, &seat.seat_id)
            .map(|(_, rev)| rev);
        let seq = self.run("github.push", |c| {
            let mut inv = self.push.prepare_invoke();
            inv.key(&k.q).key(&k.seq).key(&k.gap).key(&marker);
            if let Some(ref rev) = revoked {
                inv.key(rev);
            }
            inv.arg(payload)
                .arg(now_ms)
                .arg(self.limits.cap)
                .arg(self.limits.ttl_ms);
            if revoked.is_some() {
                inv.arg(tamma_brain_core::auth::ERASED_SEAT_MARKER);
            }
            inv.invoke::<String>(c)
        })?;
        seq.parse()
            .map_err(|_| CoreError::Internal("github store returned a bad seq".into()))
    }

    fn read(
        &self,
        seat: &SeatRef,
        cursor: u64,
        limit: usize,
        now_ms: u64,
    ) -> CoreResult<QueueRead> {
        let k = self.seat(seat);
        let reply = self.run("github.read", |c| {
            self.read
                .key(&k.q)
                .key(&k.gap)
                .arg(cursor)
                .arg(limit.max(1))
                .arg(now_ms)
                .arg(self.limits.ttl_ms)
                .invoke::<Value>(c)
        })?;
        let bad = || CoreError::Internal("github store returned a bad queue reply".into());
        let Value::Array(items) = reply else {
            return Err(bad());
        };
        let text = |v: Value| match v {
            Value::BulkString(b) => String::from_utf8(b).ok(),
            Value::SimpleString(s) => Some(s),
            _ => None,
        };
        let mut it = items.into_iter();
        let gap_seq = it
            .next()
            .and_then(text)
            .and_then(|g| g.parse().ok())
            .ok_or_else(bad)?;
        let mut events = Vec::new();
        for v in it {
            let line = text(v).ok_or_else(bad)?;
            let mut parts = line.splitn(3, ' ');
            let (Some(seq), Some(_at), Some(payload)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(bad());
            };
            events.push(Queued {
                seq: seq.parse().map_err(|_| bad())?,
                payload: payload.to_string(),
            });
        }
        Ok(QueueRead { events, gap_seq })
    }

    fn erase_seat_until(&self, seat: &SeatRef, at_ms: u64) -> CoreResult<()> {
        let k = self.seat(seat);
        let tenant = &seat.tenant_id;
        self.run("github.erase_seat", |c| {
            let mut kept = HashSet::new();
            let raw_binds: Vec<String> = c.zrange(&k.binds, 0, -1)?;
            let mut binds: Vec<(u64, u64)> = Vec::with_capacity(raw_binds.len());
            for b in &raw_binds {
                let Some((i, r)) = b.split_once(':') else {
                    return Err(redis::RedisError::from((
                        redis::ErrorKind::Parse,
                        "malformed github seat binding member",
                    )));
                };
                let (Ok(inst), Ok(repo)) = (i.parse::<u64>(), r.parse::<u64>()) else {
                    return Err(redis::RedisError::from((
                        redis::ErrorKind::Parse,
                        "malformed github seat binding member",
                    )));
                };
                binds.push((inst, repo));
            }
            let linked: Vec<u64> = c.smembers(&k.links)?;
            let insts: BTreeSet<u64> = binds.iter().map(|b| b.0).chain(linked).collect();
            for inst in insts {
                let links = self.inst_links(inst);
                let cur: Option<String> = c.hget(&links, tenant)?;
                if let Some(v) = cur.as_deref() {
                    if linked_at(v).is_some_and(|at| at > at_ms) {
                        kept.insert(inst);
                        continue;
                    }
                    if parse_link(v, tenant).as_ref() == Some(seat) {
                        // Conditional atomic unbind: only removes bindings
                        // while the link still belongs to this seat.
                        self.unbind_tenant_if_linked(c, inst, tenant, seat, at_ms)?;
                    }
                }
                let res: i64 = Script::new(UNLINK_SEAT_LINK)
                    .key(&links)
                    .key(self.inst_seen(inst))
                    .key(self.inst_allow(inst, tenant))
                    .key(self.tenant_insts(tenant))
                    .key(&k.links)
                    .arg(tenant)
                    .arg(&seat.seat_id)
                    .arg(inst)
                    .arg(at_ms)
                    .invoke(c)?;
                if res < 0 {
                    kept.insert(inst);
                }
            }
            for (inst, repo) in binds.iter().filter(|b| !kept.contains(&b.0)) {
                let _: i64 = Script::new(UNBIND)
                    .key(self.inst_repo(*inst, *repo))
                    .key(self.inst_repos(*inst))
                    .key(&k.binds)
                    .arg(seat.key())
                    .arg(0u64)
                    .arg(*repo)
                    .arg(format!("{inst}:{repo}"))
                    .invoke(c)?;
            }
            if kept.is_empty() {
                let _: i64 = c.del(&[&k.q, &k.seq, &k.gap, &k.binds, &k.links])?;
            }
            Ok(())
        })
    }

    fn link_uses(&self, now_ms: u64) -> CoreResult<Vec<LinkUse>> {
        const OP: &str = "github.link_uses";
        let mut out = Vec::new();
        for inst in self.scan_installations(OP, "links")? {
            out.extend(self.run(OP, |c| {
                let links: Vec<(String, String)> = c.hgetall(self.inst_links(inst))?;
                let seen: HashMap<String, u64> = c.hgetall(self.inst_seen(inst))?;
                // A binding still live says when it was last renewed: links
                // older than `seen` have no other trace of use.
                let mut renewed: HashMap<String, u64> = HashMap::new();
                let repos: Vec<u64> = c.smembers(self.inst_repos(inst))?;
                for r in repos {
                    let members: Vec<(String, u64)> = redis::cmd("ZRANGEBYSCORE")
                        .arg(self.inst_repo(inst, r))
                        .arg(format!("({now_ms}"))
                        .arg("+inf")
                        .arg("WITHSCORES")
                        .query(c)?;
                    for (m, exp) in members {
                        if let Some(s) = SeatRef::parse(&m) {
                            let at = exp.saturating_sub(BINDING_TTL_MS);
                            let e = renewed.entry(s.tenant_id).or_default();
                            *e = at.max(*e);
                        }
                    }
                }
                Ok(links
                    .into_iter()
                    .filter_map(|(tenant_id, v)| {
                        let linked_at_ms = linked_at(&v)?;
                        let seat = parse_link(&v, &tenant_id)?;
                        let seen_ms = seen.get(&tenant_id).copied();
                        let renewed = renewed.get(&tenant_id).copied();
                        Some(LinkUse {
                            installation_id: inst,
                            seat,
                            linked_at_ms,
                            seen_ms,
                            last_used_ms: linked_at_ms
                                .max(seen_ms.unwrap_or(0))
                                .max(renewed.unwrap_or(0)),
                        })
                    })
                    .collect::<Vec<_>>())
            })?);
        }
        out.sort_by(|a, b| (a.installation_id, &a.seat).cmp(&(b.installation_id, &b.seat)));
        Ok(out)
    }

    fn remove_unused_link(&self, link: &LinkUse) -> CoreResult<bool> {
        const OP: &str = "github.remove_unused_link";
        let inst = link.installation_id;
        let tenant = &link.seat.tenant_id;
        let removed: Option<String> = self.run(OP, |c| {
            self.remove_unused
                .key(self.inst_links(inst))
                .key(self.inst_seen(inst))
                .key(self.inst_allow(inst, tenant))
                .arg(tenant)
                .arg(link.linked_at_ms)
                .arg(link.seen_ms.map(|s| s.to_string()).unwrap_or_default())
                .invoke(c)
        })?;
        // Also when nothing was removed: the script may have run with its
        // answer lost. Without a link, these are leftovers.
        self.run(OP, |c| {
            if c.hexists(self.inst_links(inst), tenant)? {
                return Ok(());
            }
            self.unbind_tenant(c, inst, tenant)?;
            let _: i64 = c.srem(self.seat(&link.seat).links, inst)?;
            let _: i64 = c.srem(self.tenant_insts(tenant), inst)?;
            Ok(())
        })?;
        Ok(removed.is_some())
    }

    fn sweep(&self, now_ms: u64) -> CoreResult<()> {
        const OP: &str = "github.sweep";
        let prefix = format!("{}:gh:seat:{{", self.p());
        for key in self.scan(OP, &prefix, "}:q")? {
            if let Some(seat) = SeatRef::parse(&key) {
                // Reading from the start acknowledges nothing; it only drops
                // what is past its time.
                self.read(&seat, 0, 1, now_ms)?;
            }
        }
        for inst in self.scan_installations(OP, "repos")? {
            self.run(OP, |c| {
                let repos: Vec<u64> = c.smembers(self.inst_repos(inst))?;
                for r in repos {
                    self.unbind_one(c, inst, r, "", now_ms)?;
                }
                Ok(())
            })?;
        }
        // A gateway from before `seen` leaves it behind when it deletes a link.
        for inst in self.scan_installations(OP, "seen")? {
            self.run(OP, |c| {
                let tenants: Vec<String> = c.hkeys(self.inst_seen(inst))?;
                for t in tenants {
                    if !c.hexists(self.inst_links(inst), &t)? {
                        let _: i64 = c.hdel(self.inst_seen(inst), &t)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}
