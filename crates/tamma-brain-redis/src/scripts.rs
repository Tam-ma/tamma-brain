//! Atomic Lua scripts. Each runs as a single Redis transaction, so concurrent
//! gateway replicas can never interleave a check with its write.
//!
//! Comparisons of secret-ish values (idempotency fingerprints, device public
//! keys) are **not** done in Lua: the scripts return the stored value and the
//! client compares it in constant time.

/// Idempotency insert-if-absent + high-water update.
///
/// * `KEYS[1]` entry key, `KEYS[2]` high-water key
/// * `ARGV[1]` fingerprint (32 bytes), `ARGV[2]` body, `ARGV[3]` entry TTL ms,
///   `ARGV[4]` step_seq, `ARGV[5]` `1` iff op is next-step, `ARGV[6]` hwm TTL ms
///
/// Returns `{0}` when inserted, `{1, stored}` when an entry already exists
/// (`stored` = `fingerprint ‖ body`).
pub const IDEM_STORE: &str = r#"
local cur = redis.call('GET', KEYS[1])
if cur then
  return {1, cur}
end
redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2], 'PX', ARGV[3])
if ARGV[5] == '1' then
  local seq = tonumber(ARGV[4])
  local hwm = tonumber(redis.call('GET', KEYS[2]) or '-1')
  if seq > hwm then hwm = seq end
  redis.call('SET', KEYS[2], tostring(hwm), 'PX', ARGV[6])
end
return {0}
"#;

/// Device registration.
///
/// * `KEYS[1]` active hash, `KEYS[2]` revoked set
/// * `ARGV[1]` device id, `ARGV[2]` public key (32 bytes),
///   `ARGV[3]` `1` iff bootstrap-only, `ARGV[4]` max devices per seat
///
/// Returns `{0}` inserted, `{1, stored_key}` already registered (client
/// compares keys), `{2}` revoked, `{3}` bootstrap refused, `{4}` seat full.
pub const DEVICE_REGISTER: &str = r#"
if redis.call('SISMEMBER', KEYS[2], ARGV[1]) == 1 then
  return {2}
end
local cur = redis.call('HGET', KEYS[1], ARGV[1])
if cur then
  return {1, cur}
end
local active = redis.call('HLEN', KEYS[1])
if ARGV[3] == '1' and (active > 0 or redis.call('SCARD', KEYS[2]) > 0) then
  return {3}
end
if active >= tonumber(ARGV[4]) then
  return {4}
end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[2])
return {0}
"#;

/// Device revocation: move from active to the tombstone set.
///
/// * `KEYS[1]` active hash, `KEYS[2]` revoked set, `ARGV[1]` device id
///
/// Returns `1` iff the device was active.
pub const DEVICE_REVOKE: &str = r#"
if redis.call('HDEL', KEYS[1], ARGV[1]) == 1 then
  redis.call('SADD', KEYS[2], ARGV[1])
  return 1
end
return 0
"#;

/// Tenant → cell pin compare-and-set with per-cell tenant counts.
///
/// * `KEYS[1]` pin key, `KEYS[2]` per-pool count hash
/// * `ARGV[1]` `1` iff a current pin is expected, `ARGV[2]` expected cell id,
///   `ARGV[3]` new cell id
///
/// Returns `{0}` on success, `{1}` on mismatch with no current pin, or
/// `{1, current}` on mismatch.
pub const PIN_CAS: &str = r#"
local cur = redis.call('GET', KEYS[1])
if ARGV[1] == '1' then
  if (not cur) or cur ~= ARGV[2] then
    if cur then return {1, cur} end
    return {1}
  end
elseif cur then
  return {1, cur}
end
redis.call('SET', KEYS[1], ARGV[3])
if cur then
  local n = tonumber(redis.call('HGET', KEYS[2], cur) or '0')
  if n > 1 then
    redis.call('HINCRBY', KEYS[2], cur, -1)
  else
    redis.call('HDEL', KEYS[2], cur)
  end
end
redis.call('HINCRBY', KEYS[2], ARGV[3], 1)
return {0}
"#;
