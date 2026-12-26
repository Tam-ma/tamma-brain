//! Atomic Lua scripts. Each runs as a single Redis transaction, so concurrent
//! gateway replicas can never interleave a check with its write.
//!
//! Comparisons of secret-ish values (idempotency fingerprints, device public
//! keys) are **not** done in Lua: the scripts return the stored value and the
//! client compares it in constant time.

/// Idempotency insert-if-absent + atomic high-water claim.
///
/// * `KEYS[1]` entry key, `KEYS[2]` high-water key, `KEYS[3]` position key,
///   `KEYS[4]` terminal-record key (all of one run share a hash slot)
/// * `ARGV[1]` fingerprint (32 bytes), `ARGV[2]` body, `ARGV[3]` entry TTL ms,
///   `ARGV[4]` step_seq, `ARGV[5]` `1` iff step-advancing op (`next`/`respond`/`cancel`
///   with `step_seq > 0`), `ARGV[6]` hwm TTL ms, `ARGV[7]` target hwm (`u32::MAX`
///   for cancel, else `step_seq`), `ARGV[8]` what to do to the run's position:
///   empty to leave it, `-` to delete it (the run ended), anything else is
///   the new position, `ARGV[9]` `1` iff this answer ends the run: its body
///   is then claimed as the run's terminal record (no TTL) with the step
///
/// A run that already has a terminal record answers an ending write, or a
/// step write that sets a position (one that lands late), with
/// `{3, record}` and writes nothing: the run ends once, and stays ended.
/// The step a kept position follows (bytes 2..5, little-endian) bounds the
/// claim like the mark, even after the mark has expired.
///
/// The position changes only when this call wins the step, in the same
/// transaction as the mark. It has no TTL: a cell run can wait on a person
/// for as long as it takes, and its position goes when the run ends.
///
/// Returns `{0}` when claimed and inserted, `{1, stored}` when this exact entry
/// already exists (`stored` = `fingerprint ‖ body`), or `{2}` when another
/// operation already claimed `(run_id, step_seq)` (or a higher step).
pub const IDEM_STORE: &str = r#"
local cur = redis.call('GET', KEYS[1])
if cur then
  return {1, cur}
end
-- An ending, or a step write that lands late, never brings back a position.
if ARGV[9] == '1' or (ARGV[5] == '1' and ARGV[8] ~= '' and ARGV[8] ~= '-') then
  local ended = redis.call('GET', KEYS[4])
  if ended then
    return {3, ended}
  end
end
if ARGV[5] == '1' then
  local seq = tonumber(ARGV[4])
  local hwm = tonumber(redis.call('GET', KEYS[2]) or '-1')
  -- A kept position's step is a floor even once the mark has expired.
  local pos = redis.call('GET', KEYS[3])
  if pos and string.len(pos) >= 5 then
    local answered = string.byte(pos, 2) + string.byte(pos, 3) * 256
      + string.byte(pos, 4) * 65536 + string.byte(pos, 5) * 16777216
    if answered > hwm then hwm = answered end
  end
  if hwm >= seq then
    return {2}
  end
  local next_hwm = tonumber(ARGV[7])
  if next_hwm < seq then next_hwm = seq end
  redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2], 'PX', ARGV[3])
  redis.call('SET', KEYS[2], tostring(next_hwm), 'PX', ARGV[6])
  if ARGV[8] == '-' then
    redis.call('DEL', KEYS[3])
  elseif ARGV[8] ~= '' then
    redis.call('SET', KEYS[3], ARGV[8])
  end
  if ARGV[9] == '1' then
    redis.call('SET', KEYS[4], ARGV[2])
    if KEYS[5] then
      local s = redis.call('GET', KEYS[5])
      if s and string.len(s) >= 2 and string.byte(s, 2) == 0 then
        redis.call('SET', KEYS[5], string.sub(s, 1, 1) .. '\1' .. string.sub(s, 3))
      end
    end
  end
  return {0}
end
redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2], 'PX', ARGV[3])
return {0}
"#;

/// A run's terminal record, claimed once (the cell's own endings).
///
/// * `KEYS[1]` terminal-record key, `KEYS[2]` position key (one hash slot)
/// * `ARGV[1]` the record
///
/// Returns the run's record: the one it had, or `ARGV[1]`, written with no
/// TTL while the position (the run has ended) is deleted.
pub const TERMINAL_CLAIM: &str = r#"
local cur = redis.call('GET', KEYS[1])
if KEYS[3] then
  local s = redis.call('GET', KEYS[3])
  if s and string.len(s) >= 2 and string.byte(s, 2) == 0 then
    redis.call('SET', KEYS[3], string.sub(s, 1, 1) .. '\1' .. string.sub(s, 3))
  end
end
if cur then
  return cur
end
redis.call('SET', KEYS[1], ARGV[1])
redis.call('DEL', KEYS[2])
return ARGV[1]
"#;

/// Atomically claims a permanent start record (no TTL).
///
/// * `KEYS[1]` start-record key
/// * `ARGV[1]` encoded `StartRecord`
///
/// Returns `{0}` when newly claimed, or `{1, existing}` when already present.
pub const START_CLAIM: &str = r#"
local cur = redis.call('GET', KEYS[1])
if cur then
  return {1, cur}
end
redis.call('SET', KEYS[1], ARGV[1])
return {0}
"#;

/// Releases a claimed start record after a definite 4xx cell refusal (no run
/// was made). Never removes a record once a head or terminal record exists or
/// if the stored bytes no longer match `ARGV[1]`.
///
/// * `KEYS[1]` start-record key, `KEYS[2]` head key, `KEYS[3]` terminal key
/// * `ARGV[1]` expected encoded `StartRecord`
pub const START_RELEASE: &str = r#"
if redis.call('EXISTS', KEYS[2]) == 1 or redis.call('EXISTS', KEYS[3]) == 1 then
  return 0
end
local cur = redis.call('GET', KEYS[1])
if not cur or cur ~= ARGV[1] then
  return 0
end
redis.call('DEL', KEYS[1])
return 1
"#;

/// Marks an existing start record as ended (`ended = 1`, byte 2).
///
/// * `KEYS[1]` start-record key
pub const START_MARK_ENDED: &str = r#"
local s = redis.call('GET', KEYS[1])
if s and string.len(s) >= 2 and string.byte(s, 2) == 0 then
  redis.call('SET', KEYS[1], string.sub(s, 1, 1) .. '\1' .. string.sub(s, 3))
  return 1
end
return 0
"#;

/// Writes a run's head, `<since ms>|<token>`.
///
/// * `KEYS[1]` head key
/// * `ARGV[1]` `note` (a token the run got; the time stays), `renew` (the
///   run goes on with this token from this time), or `raise` (from this time,
///   with the token it has; nothing without a head)
/// * `ARGV[2]` the token (empty for `raise`), `ARGV[3]` the time it has
///
/// Returns `1` when written, `0` when not: the run went on later than that
/// (`note`), or at that time or later.
pub const HEAD_WRITE: &str = r#"
local cur = redis.call('GET', KEYS[1])
local since = cur and string.match(cur, '^(%d+)|') or '0'
local token = ARGV[2]
if ARGV[1] == 'note' then
  if tonumber(since) > tonumber(ARGV[3]) then
    return 0
  end
else
  if tonumber(since) >= tonumber(ARGV[3]) or (ARGV[1] == 'raise' and not cur) then
    return 0
  end
  since = ARGV[3]
  if ARGV[1] == 'raise' then
    token = string.match(cur, '^%d+|(.*)$')
  end
end
redis.call('SET', KEYS[1], since .. '|' .. token)
return 1
"#;

/// Device registration.
///
/// * `KEYS[1]` active hash, `KEYS[2]` revoked set
/// * `ARGV[1]` device id, `ARGV[2]` public key (32 bytes),
///   `ARGV[3]` `1` iff bootstrap-only, `ARGV[4]` max devices per seat,
///   `ARGV[5]` erased-seat marker
///
/// Returns `{0}` inserted, `{1, stored_key}` already registered (client
/// compares keys), `{2}` revoked, `{3}` bootstrap refused, `{4}` seat full,
/// `{5}` seat erased.
pub const DEVICE_REGISTER: &str = r#"
if redis.call('SISMEMBER', KEYS[2], ARGV[5]) == 1 then
  return {5}
end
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

/// Seat erasure: tombstone every active device, drop the active hash, add
/// the erased-seat marker and expire the tombstones after the grace period.
///
/// * `KEYS[1]` active hash, `KEYS[2]` revoked set
/// * `ARGV[1]` erased-seat marker, `ARGV[2]` grace period (ms)
///
/// Returns the number of active devices removed.
pub const DEVICE_ERASE: &str = r#"
local ids = redis.call('HKEYS', KEYS[1])
for _, id in ipairs(ids) do
  redis.call('SADD', KEYS[2], id)
end
redis.call('DEL', KEYS[1])
redis.call('SADD', KEYS[2], ARGV[1])
redis.call('PEXPIRE', KEYS[2], ARGV[2])
return #ids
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

/// Tenant pin delete (account deletion).
///
/// * `KEYS[1]` pin key, `KEYS[2]` per-cell counts hash
///
/// Returns `1` when a pin was deleted (and its cell's count decremented),
/// `0` when there was none.
pub const PIN_DELETE: &str = r#"
local cur = redis.call('GET', KEYS[1])
if not cur then
  return 0
end
redis.call('DEL', KEYS[1])
local n = tonumber(redis.call('HGET', KEYS[2], cur)) or 0
if n > 1 then
  redis.call('HINCRBY', KEYS[2], cur, -1)
else
  redis.call('HDEL', KEYS[2], cur)
end
return 1
"#;

/// Cell registry upsert (register / update).
///
/// * `KEYS[1]` registry hash, `KEYS[2]` version key
/// * `ARGV[1]` cell id, `ARGV[2]` pool, `ARGV[3]` JSON `CellInfo`
///
/// Returns `{0, version}` on success or `{1}` if the id is registered in
/// another pool (or the stored entry is unreadable — fail closed).
pub const CELL_UPSERT: &str = r#"
local cur = redis.call('HGET', KEYS[1], ARGV[1])
if cur then
  local ok, c = pcall(cjson.decode, cur)
  if (not ok) or type(c) ~= 'table' or c.pool ~= ARGV[2] then
    return {1}
  end
end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[3])
return {0, redis.call('INCR', KEYS[2])}
"#;

/// Cell registry insert-if-absent (seeding from static configuration). An
/// existing entry — in particular a `draining` or `offline` one — is never
/// overwritten.
///
/// * `KEYS[1]` registry hash, `KEYS[2]` version key
/// * `ARGV[1]` cell id, `ARGV[2]` pool, `ARGV[3]` JSON `CellInfo`
///
/// Returns `{0, version}` if inserted, `{1}` on a pool conflict, `{2}` if the
/// cell already exists in the same pool (untouched).
pub const CELL_SEED: &str = r#"
local cur = redis.call('HGET', KEYS[1], ARGV[1])
if cur then
  local ok, c = pcall(cjson.decode, cur)
  if (not ok) or type(c) ~= 'table' or c.pool ~= ARGV[2] then
    return {1}
  end
  return {2}
end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[3])
return {0, redis.call('INCR', KEYS[2])}
"#;

/// Cell registry status update (drain / offline).
///
/// * `KEYS[1]` registry hash, `KEYS[2]` version key
/// * `ARGV[1]` cell id, `ARGV[2]` new status (`active`/`draining`/`offline`)
///
/// Returns `{0, version, updated JSON}`, `{1}` if the cell is unknown, or
/// `{2}` if the stored entry is unreadable.
pub const CELL_SET_STATUS: &str = r#"
local cur = redis.call('HGET', KEYS[1], ARGV[1])
if not cur then
  return {1}
end
local ok, c = pcall(cjson.decode, cur)
if (not ok) or type(c) ~= 'table' then
  return {2}
end
c.status = ARGV[2]
local updated = cjson.encode(c)
redis.call('HSET', KEYS[1], ARGV[1], updated)
return {0, redis.call('INCR', KEYS[2]), updated}
"#;
