//! Atomic Lua scripts. Each runs as a single Redis transaction, so concurrent
//! gateway replicas can never interleave a check with its write.
//!
//! Comparisons of secret-ish values (idempotency fingerprints, device public
//! keys) are **not** done in Lua: the scripts return the stored value and the
//! client compares it in constant time.

/// Format tag prepended to seat-indexed request-id (`step_seq == 0`) cached
/// idempotency values: `tag (8) || fingerprint (32) || root_hex (32) || body`.
pub const REQUEST_ID_OWNER_TAG: &[u8; 8] = b"tbidem1\0";

/// Shared Lua root-lifecycle policy concatenated into every run-write and
/// root-close script so open vs. closed deadline rules live in one place:
///
/// * Open root (`PTTL(root_keys)` is `-1` or `-2`): writes proceed normally,
///   `root_keys`, `seat_runs`, and `seat_open` stay persistent.
/// * Closed root (`PTTL(root_keys) > 0`): every new/updated entry is clamped
///   to the remaining TTL, indexes are never `PERSIST`ed, and no head or
///   position may be created again.
/// * Closing a root (`close_root_index`): idempotent (never extends an already
///   closed root), drops expired (`PTTL == -2`) cache references, clamps live
///   members to `ttl`, removes the root from `seat_open`, and expires
///   `seat_runs` in O(1) when no open root remains for the seat.
const LUA_ROOT_POLICY: &str = r#"
local function assert_set_type(k)
  if not k or k == '' then return end
  local t = redis.call('TYPE', k).ok
  if t ~= 'none' and t ~= 'set' then
    error('ERR wrong index type for ' .. k)
  end
end

local function check_index_types(seat_runs, seat_open, root_keys)
  assert_set_type(seat_runs)
  assert_set_type(seat_open)
  assert_set_type(root_keys)
end

-- Returns -2 when root_keys is missing or expired (PTTL == -2 or 0),
-- -1 when open (persistent), or > 0 (remaining ms) when closed.
local function root_state(root_keys)
  if not root_keys or root_keys == '' then return -1 end
  local p = redis.call('PTTL', root_keys)
  if p == -2 or p == 0 then return -2 end
  return p
end

local function clamp_ttl(desired_ttl, rem)
  if rem > 0 then
    if desired_ttl == 0 or desired_ttl > rem then
      return rem
    end
  end
  return desired_ttl
end

local function index_root_open_or_closed(seat_runs, seat_open, root_keys, root_hex, rem)
  if not seat_runs or not root_keys or not root_hex or root_hex == '' then return end
  if rem > 0 then
    -- Closed root: never PERSIST indexes or re-open seat_open.
    return
  end
  redis.call('SADD', seat_runs, root_hex)
  redis.call('PERSIST', seat_runs)
  redis.call('PERSIST', root_keys)
  if seat_open and seat_open ~= '' then
    redis.call('SADD', seat_open, root_hex)
    redis.call('PERSIST', seat_open)
  end
end

local function is_hex32(s)
  return s and #s == 32 and string.match(s, '^[0-9a-f]+$') ~= nil
end

local function is_canonical_u32(s)
  if not s or s == '' then return false end
  if s == '0' then return true end
  if string.match(s, '^[1-9][0-9]*$') == nil then return false end
  local n = tonumber(s)
  return n ~= nil and n <= 4294967295
end

local function valid_run_member_scope_lua(prefix, key)
  if not prefix or prefix == '' then return '' end
  local pfx = prefix .. ':'
  if string.sub(key, 1, #pfx) ~= pfx then return nil end
  local rest = string.sub(key, #pfx + 1)
  local kind, tail = string.match(rest, '^([^:]+):(.*)$')
  if not kind then return nil end
  if kind == 'head' or kind == 'term' or kind == 'pos' or kind == 'hwm'
     or kind == 'cancel_meta' or kind == 'scope_owner' then
    local inner = string.match(tail, '^{(.*)}$')
    if is_hex32(inner) then return inner end
    return nil
  elseif kind == 'idem' then
    local inner, op, seq = string.match(tail, '^{([^}]+)}:([^:]+):([^:]+)$')
    if not is_hex32(inner) then return nil end
    if op ~= 'start' and op ~= 'next' and op ~= 'respond' and op ~= 'cancel' then
      return nil
    end
    if is_canonical_u32(seq) then return inner end
    return nil
  end
  return nil
end

local function is_request_id_idem_lua(prefix, key)
  if not prefix or prefix == '' then return false end
  local pfx = prefix .. ':idem:'
  if string.sub(key, 1, #pfx) ~= pfx then return false end
  local tail = string.sub(key, #pfx + 1)
  local inner, op, seq = string.match(tail, '^{([^}]+)}:([^:]+):([^:]+)$')
  if not is_hex32(inner) then return false end
  if op ~= 'start' and op ~= 'next' and op ~= 'respond' and op ~= 'cancel' then
    return false
  end
  return seq == '0'
end

-- Returns 'own' (belongs to root_hex), 'skip' (request-id entry expired or
-- reused by another root of the SAME seat), or raises an error (503).
local function classify_member_for_root(seat_runs, prefix, root_hex, key)
  local inner = valid_run_member_scope_lua(prefix, key)
  if not inner then
    error('ERR foreign member in root_keys')
  end
  if is_request_id_idem_lua(prefix, key) then
    local val = redis.call('GET', key)
    if not val then
      return 'skip'
    end
    if string.len(val) < 72 or string.sub(val, 1, 8) ~= 'tbidem1\0' then
      error('ERR unreadable idem entry')
    end
    local entry_root = string.sub(val, 41, 72)
    if not is_hex32(entry_root) then
      error('ERR unreadable idem entry owner')
    end
    if entry_root == root_hex then
      return 'own'
    end
    if seat_runs and seat_runs ~= '' and redis.call('SISMEMBER', seat_runs, entry_root) == 1 then
      return 'skip'
    end
    error('ERR idem entry belongs to another seat')
  end
  if prefix and prefix ~= '' and root_hex and root_hex ~= '' and inner ~= '' and inner ~= root_hex then
    local ow = redis.call('GET', prefix .. ':scope_owner:{' .. inner .. '}')
    if ow ~= root_hex then
      error('ERR member does not belong to this root')
    end
  end
  return 'own'
end

local function check_scope_owner_before_write(prefix, root_hex, key)
  if not prefix or prefix == '' or not root_hex or root_hex == '' then return end
  local inner = valid_run_member_scope_lua(prefix, key)
  if inner and inner ~= '' and inner ~= root_hex then
    local ow = redis.call('GET', prefix .. ':scope_owner:{' .. inner .. '}')
    if ow and ow ~= root_hex then
      error('ERR scope owned by another root')
    end
  end
end

local function record_scope_owner(prefix, root_keys, root_hex, key, rem)
  if not prefix or prefix == '' or not root_hex or root_hex == '' or not root_keys or root_keys == '' then
    return
  end
  local inner = valid_run_member_scope_lua(prefix, key)
  if inner and inner ~= '' and inner ~= root_hex then
    local ow_key = prefix .. ':scope_owner:{' .. inner .. '}'
    if rem > 0 then
      redis.call('SET', ow_key, root_hex, 'PX', rem)
    else
      redis.call('SET', ow_key, root_hex)
    end
    redis.call('SADD', root_keys, ow_key)
  end
end

local function validate_root_members(seat_runs, root_keys, prefix, root_hex)
  if not root_keys or root_keys == '' then return end
  local members = redis.call('SMEMBERS', root_keys)
  for _, mk in ipairs(members) do
    if mk ~= '__closed' then
      classify_member_for_root(seat_runs, prefix, root_hex, mk)
    end
  end
end

local function prune_seat_runs(seat_runs, prefix)
  if not seat_runs or seat_runs == '' or not prefix or prefix == '' then return end
  local rk_pfx = prefix .. ':root_keys:'
  local sample = redis.call('SRANDMEMBER', seat_runs, 20)
  for _, rh in ipairs(sample) do
    local p = redis.call('PTTL', rk_pfx .. rh)
    if p == -2 or p == 0 then
      redis.call('SREM', seat_runs, rh)
    end
  end
end

local function close_root_index(seat_runs, seat_open, root_keys, root_hex, ttl, prefix)
  if not seat_runs or not root_keys or not root_hex or root_hex == '' then return end
  local cur_pttl = redis.call('PTTL', root_keys)
  -- Absent or already expired: do nothing (never create an index on close).
  if cur_pttl == -2 or cur_pttl == 0 then
    return
  end
  -- Already closed: keep the original closing deadline.
  if cur_pttl > 0 then
    return
  end
  local members = redis.call('SMEMBERS', root_keys)
  local actions = {}
  -- Validate every member before changing any expiry.
  for _, mk in ipairs(members) do
    if mk ~= '__closed' then
      actions[mk] = classify_member_for_root(seat_runs, prefix, root_hex, mk)
    end
  end
  for _, mk in ipairs(members) do
    if mk ~= '__closed' then
      if actions[mk] == 'skip' then
        redis.call('SREM', root_keys, mk)
      else
        local p = redis.call('PTTL', mk)
        if p == -2 or p == 0 then
          redis.call('SREM', root_keys, mk)
        elseif p == -1 or p > ttl then
          redis.call('PEXPIRE', mk, ttl)
        end
      end
    end
  end
  if redis.call('SCARD', root_keys) == 0 then
    redis.call('SADD', root_keys, '__closed')
  end
  redis.call('PEXPIRE', root_keys, ttl)
  redis.call('SADD', seat_runs, root_hex)
  local has_open = false
  if seat_open and seat_open ~= '' then
    redis.call('SREM', seat_open, root_hex)
    if redis.call('SCARD', seat_open) > 0 then
      has_open = true
    else
      redis.call('DEL', seat_open)
    end
  end
  prune_seat_runs(seat_runs, prefix)
  if has_open then
    redis.call('PERSIST', seat_runs)
  elseif redis.call('SCARD', seat_runs) > 0 then
    redis.call('PEXPIRE', seat_runs, ttl)
  else
    redis.call('DEL', seat_runs)
  end
end
"#;

/// Atomic read of a run's head and terminal record in one script.
///
/// * `KEYS[1]` head key, `KEYS[2]` terminal-record key
///
/// Returns `{head_or_nil, term_or_nil}`.
pub const HEAD_AND_TERMINAL: &str = r#"
return {redis.call('GET', KEYS[1]), redis.call('GET', KEYS[2])}
"#;

/// Idempotency insert-if-absent + atomic high-water claim + ownership index.
///
/// * `KEYS[1]` entry key, `KEYS[2]` high-water key, `KEYS[3]` position key,
///   `KEYS[4]` terminal-record key
/// * Optional owner keys: `KEYS[5]` seat revoked/erased set, `KEYS[6]`
///   per-seat root index (`seat_runs`), `KEYS[7]` per-root key index (`root_keys`),
///   `KEYS[8]` per-seat open-root set (`seat_open`)
/// * `ARGV[1]` fingerprint (32 bytes), `ARGV[2]` body, `ARGV[3]` entry TTL ms,
///   `ARGV[4]` step_seq, `ARGV[5]` `1` iff step-advancing op (`next`/`respond`/`cancel`
///   with `step_seq > 0`), `ARGV[6]` hwm TTL ms, `ARGV[7]` target hwm (`u32::MAX`
///   for cancel, else `step_seq`), `ARGV[8]` what to do to the run's position:
///   empty to leave it, `-` to delete it (the run ended), anything else is
///   the new position, `ARGV[9]` `1` iff this answer ends the run, `ARGV[10]`
///   terminal TTL ms (applied when a root ends; a finished child keeps its
///   terminal record without TTL until its root ends)
/// * Optional owner args: `ARGV[11]` erased-seat marker, `ARGV[12]` root scope
///   hex, `ARGV[13]` `1` iff this run is a root (`0` for children)
///
/// Returns `{0}` when claimed and inserted, `{1, stored}` when this exact entry
/// already exists. Stored values contain a format tag, the fingerprint, the
/// owning root hex for seat-indexed request IDs, and the response body.
/// Returns `{2}` when another operation already claimed `(run_id, step_seq)`
/// (or a higher step), `{3, record}` when the run already has a terminal
/// record, or `{4}` when the seat is under erasure.
pub fn idem_store_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
if KEYS[5] and ARGV[11] and ARGV[11] ~= '' and redis.call('SISMEMBER', KEYS[5], ARGV[11]) == 1 then
  return {4}
end
check_index_types(KEYS[6], KEYS[8], KEYS[7])
local cur = redis.call('GET', KEYS[1])
if cur then
  return {1, cur}
end
local can_create = (ARGV[14] == '1')
local rem = root_state(KEYS[7])
if KEYS[7] and KEYS[7] ~= '' and rem == -2 and not can_create then
  return {5}
end
-- An ending, or a step write that lands late, never brings back a position.
if ARGV[9] == '1' or (ARGV[5] == '1' and ARGV[8] ~= '' and ARGV[8] ~= '-') then
  local ended = redis.call('GET', KEYS[4])
  if ended then
    return {3, ended}
  end
end
-- Closed root: never create a position again.
if rem > 0 and ARGV[5] == '1' and ARGV[8] ~= '' and ARGV[8] ~= '-' then
  return {5}
end
local entry_ttl = clamp_ttl(tonumber(ARGV[3]), rem)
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
  local hwm_ttl = clamp_ttl(tonumber(ARGV[6]), rem)
  local is_root = not ARGV[13] or ARGV[13] == '' or ARGV[13] == '1'
  -- Validate scope ownership and existing root_keys members BEFORE the first write.
  if KEYS[6] and KEYS[7] and ARGV[12] and ARGV[12] ~= '' then
    check_scope_owner_before_write(ARGV[15], ARGV[12], KEYS[1])
  end
  if ARGV[9] == '1' and is_root and KEYS[6] and KEYS[7] and ARGV[12] and ARGV[12] ~= '' and rem == -1 then
    validate_root_members(KEYS[6], KEYS[7], ARGV[15], ARGV[12])
  end
  redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2], 'PX', entry_ttl)
  redis.call('SET', KEYS[2], tostring(next_hwm), 'PX', hwm_ttl)
  if ARGV[8] == '-' then
    redis.call('DEL', KEYS[3])
  elseif ARGV[8] ~= '' then
    redis.call('SET', KEYS[3], ARGV[8])
  end
  if ARGV[9] == '1' then
    local term_ttl = is_root and clamp_ttl(tonumber(ARGV[10]), rem) or clamp_ttl(0, rem)
    if term_ttl > 0 then
      redis.call('SET', KEYS[4], ARGV[2], 'PX', term_ttl)
    else
      redis.call('SET', KEYS[4], ARGV[2])
    end
  end
  if KEYS[6] and KEYS[7] and ARGV[12] and ARGV[12] ~= '' then
    redis.call('SADD', KEYS[7], KEYS[1], KEYS[2])
    if ARGV[8] ~= '' and ARGV[8] ~= '-' then
      redis.call('SADD', KEYS[7], KEYS[3])
    end
    if ARGV[9] == '1' then
      redis.call('SADD', KEYS[7], KEYS[4])
    end
    record_scope_owner(ARGV[15], KEYS[7], ARGV[12], KEYS[1], rem)
    if ARGV[9] == '1' and is_root then
      close_root_index(KEYS[6], KEYS[8], KEYS[7], ARGV[12], tonumber(ARGV[10]), ARGV[15])
    else
      index_root_open_or_closed(KEYS[6], KEYS[8], KEYS[7], ARGV[12], rem)
    end
  end
  return {0}
end
-- Request-id entry (step_seq == 0): prepend an explicit format tag and embed
-- owning root_hex inside the cached value so ownership expires with the
-- 15-minute entry rather than living in a separate long-lived scope_owner key.
if KEYS[6] and KEYS[7] and ARGV[12] and ARGV[12] ~= '' then
  redis.call('SET', KEYS[1], 'tbidem1\0' .. ARGV[1] .. ARGV[12] .. ARGV[2], 'PX', entry_ttl)
  redis.call('SADD', KEYS[7], KEYS[1])
  index_root_open_or_closed(KEYS[6], KEYS[8], KEYS[7], ARGV[12], rem)
else
  redis.call('SET', KEYS[1], ARGV[1] .. ARGV[2], 'PX', entry_ttl)
end
return {0}
"#
    )
}

/// A run's terminal record, claimed once (the cell's own endings), optionally
/// recording `cancel_meta` and closing the root in the same atomic script.
///
/// * `KEYS[1]` terminal-record key, `KEYS[2]` position key
/// * Optional owner keys: `KEYS[3]` revoked set, `KEYS[4]` `seat_runs`,
///   `KEYS[5]` `root_keys`, `KEYS[6]` `seat_open`, optional `KEYS[7]` `cancel_meta`
/// * `ARGV[1]` the record, `ARGV[2]` terminal TTL ms
/// * Optional owner args: `ARGV[3]` erased marker, `ARGV[4]` root scope hex,
///   `ARGV[5]` `1` iff root (`0` for children), `ARGV[6]` prefix,
///   optional `ARGV[7]` `cancel_meta` bytes
///
/// Returns the run's record (or `false` if the seat is under erasure).
pub fn terminal_claim_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
if KEYS[3] and ARGV[3] and ARGV[3] ~= '' and redis.call('SISMEMBER', KEYS[3], ARGV[3]) == 1 then
  return false
end
check_index_types(KEYS[4], KEYS[6], KEYS[5])
local rem = root_state(KEYS[5])
local is_root = not ARGV[5] or ARGV[5] == '' or ARGV[5] == '1'
local cur = redis.call('GET', KEYS[1])
if cur then
  if KEYS[7] and KEYS[7] ~= '' and ARGV[7] and ARGV[7] ~= '' and rem ~= -2 then
    if is_root and KEYS[4] and KEYS[5] and ARGV[4] and ARGV[4] ~= '' and rem == -1 then
      validate_root_members(KEYS[4], KEYS[5], ARGV[6], ARGV[4])
    end
    if not redis.call('GET', KEYS[7]) then
      local meta_ttl = clamp_ttl(tonumber(ARGV[2]), rem)
      if meta_ttl > 0 then
        redis.call('SET', KEYS[7], ARGV[7], 'PX', meta_ttl)
        if KEYS[5] and KEYS[5] ~= '' then
          redis.call('SADD', KEYS[5], KEYS[7])
        end
      end
    end
    if is_root and KEYS[4] and KEYS[5] and ARGV[4] and ARGV[4] ~= '' then
      close_root_index(KEYS[4], KEYS[6], KEYS[5], ARGV[4], tonumber(ARGV[2]), ARGV[6])
    end
  end
  return cur
end
if KEYS[5] and KEYS[5] ~= '' and rem == -2 then
  return false
end
-- Validate scope ownership, existing root_keys members, and cancel_meta type
-- BEFORE the first write.
if KEYS[4] and KEYS[5] and ARGV[4] and ARGV[4] ~= '' then
  check_scope_owner_before_write(ARGV[6], ARGV[4], KEYS[1])
end
if is_root and KEYS[4] and KEYS[5] and ARGV[4] and ARGV[4] ~= '' and rem == -1 then
  validate_root_members(KEYS[4], KEYS[5], ARGV[6], ARGV[4])
end
local has_meta = KEYS[7] and KEYS[7] ~= '' and ARGV[7] and ARGV[7] ~= ''
local cur_meta = has_meta and redis.call('GET', KEYS[7]) or false
local term_ttl = is_root and clamp_ttl(tonumber(ARGV[2]), rem) or clamp_ttl(0, rem)
if term_ttl > 0 then
  redis.call('SET', KEYS[1], ARGV[1], 'PX', term_ttl)
else
  redis.call('SET', KEYS[1], ARGV[1])
end
redis.call('DEL', KEYS[2])
if has_meta and not cur_meta then
  local meta_ttl = clamp_ttl(tonumber(ARGV[2]), rem)
  if meta_ttl > 0 then
    redis.call('SET', KEYS[7], ARGV[7], 'PX', meta_ttl)
    if KEYS[5] and KEYS[5] ~= '' then
      redis.call('SADD', KEYS[5], KEYS[7])
    end
  end
end
if KEYS[4] and KEYS[5] and ARGV[4] and ARGV[4] ~= '' then
  redis.call('SADD', KEYS[5], KEYS[1])
  record_scope_owner(ARGV[6], KEYS[5], ARGV[4], KEYS[1], rem)
  if is_root then
    close_root_index(KEYS[4], KEYS[6], KEYS[5], ARGV[4], tonumber(ARGV[2]), ARGV[6])
  else
    index_root_open_or_closed(KEYS[4], KEYS[6], KEYS[5], ARGV[4], rem)
  end
end
return ARGV[1]
"#
    )
}

/// Writes a run's head, `<since ms>|<token>`.
///
/// * `KEYS[1]` head key
/// * Optional owner keys: `KEYS[2]` revoked set, `KEYS[3]` `seat_runs`,
///   `KEYS[4]` `root_keys`, `KEYS[5]` `seat_open`
/// * `ARGV[1]` `note` (a token the run got; the time stays), `renew` (the
///   run goes on with this token from this time), or `raise` (from this time,
///   with the token it has; nothing without a head)
/// * `ARGV[2]` the token (empty for `raise`), `ARGV[3]` the time it has
/// * Optional owner args: `ARGV[4]` erased marker, `ARGV[5]` root scope hex
///
/// Returns `1` when written, `0` when not: the seat is erased, the root is
/// closed, or the run went on later than that.
pub fn head_write_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
if KEYS[2] and ARGV[4] and ARGV[4] ~= '' and redis.call('SISMEMBER', KEYS[2], ARGV[4]) == 1 then
  return 0
end
check_index_types(KEYS[3], KEYS[5], KEYS[4])
local rem = root_state(KEYS[4])
if rem > 0 then
  return 0
end
if KEYS[4] and KEYS[4] ~= '' and rem == -2 and ARGV[1] ~= 'create' then
  return 0
end
local cur = redis.call('GET', KEYS[1])
local since = cur and string.match(cur, '^(%d+)|') or '0'
local token = ARGV[2]
if ARGV[1] == 'create' or ARGV[1] == 'note' then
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
if KEYS[3] and KEYS[4] and ARGV[5] and ARGV[5] ~= '' then
  check_scope_owner_before_write(ARGV[6], ARGV[5], KEYS[1])
end
redis.call('SET', KEYS[1], since .. '|' .. token)
if KEYS[3] and KEYS[4] and ARGV[5] and ARGV[5] ~= '' then
  redis.call('SADD', KEYS[4], KEYS[1])
  record_scope_owner(ARGV[6], KEYS[4], ARGV[5], KEYS[1], rem)
  index_root_open_or_closed(KEYS[3], KEYS[5], KEYS[4], ARGV[5], rem)
  if ARGV[1] == 'create' then
    prune_seat_runs(KEYS[3], ARGV[6])
  end
end
return 1
"#
    )
}

/// Closes a root run and optionally writes its cancel-by-id metadata in one
/// atomic script (with all validation before the first write).
///
/// * `KEYS[1]` head key, `KEYS[2]` revoked set, `KEYS[3]` `seat_runs`,
///   `KEYS[4]` `root_keys`, `KEYS[5]` `seat_open`, optional `KEYS[6]` `cancel_meta`
/// * `ARGV[1]` erased marker, `ARGV[2]` root hex, `ARGV[3]` ttl ms,
///   `ARGV[4]` prefix, optional `ARGV[5]` cancel_meta bytes
pub fn root_close_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
if KEYS[2] and ARGV[1] and ARGV[1] ~= '' and redis.call('SISMEMBER', KEYS[2], ARGV[1]) == 1 then
  return 0
end
check_index_types(KEYS[3], KEYS[5], KEYS[4])
local rem = root_state(KEYS[4])
if rem == -2 then
  return 1
end
-- Validate existing root_keys members BEFORE any write (including cancel_meta).
if rem == -1 then
  validate_root_members(KEYS[3], KEYS[4], ARGV[4], ARGV[2])
end
if KEYS[6] and KEYS[6] ~= '' and ARGV[5] and ARGV[5] ~= '' then
  local existing = redis.call('GET', KEYS[6])
  if not existing then
    local meta_ttl = clamp_ttl(tonumber(ARGV[3]), rem)
    if meta_ttl > 0 then
      redis.call('SET', KEYS[6], ARGV[5], 'PX', meta_ttl)
      redis.call('SADD', KEYS[4], KEYS[6])
    end
  end
end
close_root_index(KEYS[3], KEYS[5], KEYS[4], ARGV[2], tonumber(ARGV[3]), ARGV[4])
return 1
"#
    )
}

/// Atomically validate and delete one chunk of a large root's keys AND remove
/// them from `root_keys` in the same script, so any retry after a partial erase
/// can always finish cleanly.
///
/// * `KEYS[1]` `seat_runs`, `KEYS[2]` `root_keys`, `KEYS[3..]` keys in this chunk
/// * `ARGV[1]` root hex id, `ARGV[2]` keyspace prefix, `ARGV[3]` `'members'` or `'owners'`
///
/// Returns the number of keys deleted.
pub fn erase_chunk_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
local root_hex = ARGV[1]
local prefix = ARGV[2]
local mode = ARGV[3]
local actions = {}
if mode == 'owners' then
  local ow_pfx = prefix .. ':scope_owner:'
  for i = 3, #KEYS do
    local k = KEYS[i]
    if string.sub(k, 1, #ow_pfx) ~= ow_pfx or not valid_run_member_scope_lua(prefix, k) then
      error('ERR invalid scope_owner key in owners chunk')
    end
    local ow = redis.call('GET', k)
    if ow and ow ~= root_hex then
      error('ERR scope_owner belongs to another root')
    end
    actions[i] = ow and 'own' or 'skip'
  end
else
  for i = 3, #KEYS do
    actions[i] = classify_member_for_root(KEYS[1], prefix, root_hex, KEYS[i])
  end
end
local deleted = 0
for i = 3, #KEYS do
  if actions[i] == 'own' then
    deleted = deleted + redis.call('DEL', KEYS[i])
  end
  redis.call('SREM', KEYS[2], KEYS[i])
end
return deleted
"#
    )
}

/// Atomically validate and delete one root's keys and remove its id from the
/// seat's `seat_runs` and `seat_open` sets in one script.
///
/// * `KEYS[1]` `seat_runs`, `KEYS[2]` `seat_open`, `KEYS[3]` `root_keys`,
///   `KEYS[4..]` member keys to delete
/// * `ARGV[1]` root hex id, `ARGV[2]` keyspace prefix
///
/// Validates every member key BEFORE deleting anything. Skips request-id
/// entries that expired or were reused by another root of the same seat.
/// Returns the number of keys deleted.
pub fn erase_root_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
local root_hex = ARGV[1]
local prefix = ARGV[2]
local actions = {}
for i = 4, #KEYS do
  actions[i] = classify_member_for_root(KEYS[1], prefix, root_hex, KEYS[i])
end
local deleted = redis.call('DEL', KEYS[3])
for i = 4, #KEYS do
  if actions[i] == 'own' then
    deleted = deleted + redis.call('DEL', KEYS[i])
  end
end
redis.call('SREM', KEYS[1], root_hex)
redis.call('SREM', KEYS[2], root_hex)
return deleted
"#
    )
}

/// Atomically commits a `/v1/workflows/continue` ownership transfer: optional
/// unrecorded position claim, parent and spawned child head renewals, and
/// descendant head raises — all validated BEFORE the first write.
///
/// * `KEYS[1]` revoked set, `KEYS[2]` `seat_runs`, `KEYS[3]` `root_keys`,
///   `KEYS[4]` `seat_open`
/// * If `ARGV[4] == '1'`: `KEYS[5]` idem, `KEYS[6]` hwm, `KEYS[7]` pos, `KEYS[8]` term,
///   then `KEYS[9..9+n_renews-1]` renew heads, then `KEYS[9+n_renews..]` raise heads
/// * If `ARGV[4] == '0'`: `KEYS[5..5+n_renews-1]` renew heads, then `KEYS[5+n_renews..]` raise heads
/// * `ARGV[1]` erased marker, `ARGV[2]` root_hex, `ARGV[3]` since_ms,
///   `ARGV[4]` `has_pos` (`0` or `1`), `ARGV[5]` `n_renews`, `ARGV[6]` `n_raises`,
///   `ARGV[7]` prefix
/// * If `has_pos == '1'`: `ARGV[8]` fp..body, `ARGV[9]` entry_ttl, `ARGV[10]` step_seq,
///   `ARGV[11]` hwm_ttl, `ARGV[12]` pos_bytes, then `ARGV[13..13+n_renews-1]` renew tokens,
///   then `ARGV[13+n_renews..]` per-raise target `since_ms`
/// * If `has_pos == '0'`: `ARGV[8..8+n_renews-1]` renew tokens,
///   then `ARGV[8+n_renews..]` per-raise target `since_ms`
///
/// Returns `{0}` committed, `{1}` seat erased, `{2}` root closed/ended,
/// `{3}` token replaced (head since_ms >= target), `{4}` position conflict.
pub fn continue_commit_script() -> String {
    format!(
        "{LUA_ROOT_POLICY}{}",
        r#"
if KEYS[1] and ARGV[1] and ARGV[1] ~= '' and redis.call('SISMEMBER', KEYS[1], ARGV[1]) == 1 then
  return {1}
end
check_index_types(KEYS[2], KEYS[4], KEYS[3])
local rem = root_state(KEYS[3])
if rem ~= -1 then
  return {2}
end
local since_ms = tonumber(ARGV[3])
local has_pos = (ARGV[4] == '1')
local n_renews = tonumber(ARGV[5])
local n_raises = tonumber(ARGV[6])
local prefix = ARGV[7]
local renew_key_start = has_pos and 9 or 5
local raise_key_start = renew_key_start + n_renews
local renew_tok_start = has_pos and 13 or 8
local raise_since_start = renew_tok_start + n_renews

-- 1. Validate position claim (if present) before any write.
local pos_next_hwm = nil
if has_pos then
  check_scope_owner_before_write(prefix, ARGV[2], KEYS[5])
  if redis.call('GET', KEYS[5]) then
    return {4}
  end
  if redis.call('GET', KEYS[8]) then
    return {2}
  end
  local seq = tonumber(ARGV[10])
  local hwm = tonumber(redis.call('GET', KEYS[6]) or '-1')
  local pos = redis.call('GET', KEYS[7])
  if pos and string.len(pos) >= 5 then
    local answered = string.byte(pos, 2) + string.byte(pos, 3) * 256
      + string.byte(pos, 4) * 65536 + string.byte(pos, 5) * 16777216
    if answered > hwm then hwm = answered end
  end
  if hwm >= seq then
    return {4}
  end
  pos_next_hwm = seq
end

-- 2. Validate every head renew before any write.
for i = 0, n_renews - 1 do
  local k = KEYS[renew_key_start + i]
  check_scope_owner_before_write(prefix, ARGV[2], k)
  local cur = redis.call('GET', k)
  local since = cur and tonumber(string.match(cur, '^(%d+)|')) or 0
  if since >= since_ms then
    return {3}
  end
end

-- 3. Read and type-check every raised head before the first write.
local raise_updates = {}
for i = 0, n_raises - 1 do
  local k = KEYS[raise_key_start + i]
  local target_str = ARGV[raise_since_start + i]
  local target_num = tonumber(target_str)
  local cur = redis.call('GET', k)
  if cur then
    local s, tok = string.match(cur, '^(%d+)|(.*)$')
    if s and tonumber(s) < target_num then
      raise_updates[#raise_updates + 1] = {k, target_str .. '|' .. tok}
    end
  end
end

-- 4. All checks passed: perform every write atomically.
if has_pos then
  redis.call('SET', KEYS[5], ARGV[8], 'PX', tonumber(ARGV[9]))
  redis.call('SET', KEYS[6], tostring(pos_next_hwm), 'PX', tonumber(ARGV[11]))
  redis.call('SET', KEYS[7], ARGV[12])
  redis.call('SADD', KEYS[3], KEYS[5], KEYS[6], KEYS[7])
  record_scope_owner(prefix, KEYS[3], ARGV[2], KEYS[5], rem)
end
for i = 0, n_renews - 1 do
  local k = KEYS[renew_key_start + i]
  redis.call('SET', k, ARGV[3] .. '|' .. ARGV[renew_tok_start + i])
  redis.call('SADD', KEYS[3], k)
  record_scope_owner(prefix, KEYS[3], ARGV[2], k, rem)
end
for _, upd in ipairs(raise_updates) do
  redis.call('SET', upd[1], upd[2])
end
index_root_open_or_closed(KEYS[2], KEYS[4], KEYS[3], ARGV[2], rem)
return {0}
"#
    )
}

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
/// * `KEYS[1]` pin key, `KEYS[2]` per-pool count hash, optional `KEYS[3]` seat
///   revoked/erased set
/// * `ARGV[1]` `1` iff a current pin is expected, `ARGV[2]` expected cell id,
///   `ARGV[3]` new cell id, optional `ARGV[4]` erased-seat marker
///
/// Returns `{0}` on success, `{1}` on mismatch with no current pin,
/// `{1, current}` on mismatch, or `{2}` when the seat is under erasure.
pub const PIN_CAS: &str = r#"
if KEYS[3] and ARGV[4] and ARGV[4] ~= '' and redis.call('SISMEMBER', KEYS[3], ARGV[4]) == 1 then
  return {2}
end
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
