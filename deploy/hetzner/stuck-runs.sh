#!/usr/bin/env bash
# Checks each Elsa cell pool for stuck runs after new cells are healthy.
# Built on the read-only query verified against Elsa 3.5.3 on PostgreSQL in
# Tam-ma/tamma PR #916 (issue #914): a stuck run is a Running/Suspended
# workflow instance ("IsExecuting" = FALSE) whose saved state still waits on
# a Tamma Brain client bookmark (excluding self-healing sub-flow spawns where
# kind = 'spawn_request' and subFlow = true), whose row in Elsa 3.5.3's
# "Elsa"."Bookmarks" table ("Id") is missing, and whose PostgreSQL advisory
# lock (tamma:elsa:lock:workflow-instance:<Id>) is not held.
#
# To rule out transient in-flight windows, when the first look finds candidate
# stuck runs, this pauses briefly (STUCK_RUNS_PAUSE, default 2s) and looks a
# second time, reporting only runs stuck at the same bookmark both times.
#
#   stuck-runs.sh <compose file> <pool>...
#
# This repository's CI logs are PUBLIC: stdout prints ONLY
#
#   stuck runs: <pool> none|some|unknown
#
# never a number, an id, a hash, or error text. The per-pool count is written
# to an administrator-only file (mode 0600) on the server: STUCK_RUNS_REPORT
# (default: <dir of compose file>/stuck-runs.txt).
#
# Follows deploy/hetzner/paused-runs.sh: read-only transaction, bounded
# timeouts (25s SIGTERM, 5s SIGKILL; 15s statement_timeout), local Postgres
# socket without passwords, and always exits 0 so it never stops a deploy.
set -uo pipefail

compose_file="${1:?usage: stuck-runs.sh <compose file> <pool>...}"
shift

limit="${STUCK_RUNS_TIMEOUT:-25s}" kill_after="${STUCK_RUNS_KILL_AFTER:-5s}"
pause_s="${STUCK_RUNS_PAUSE:-2}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=25s
[[ "$kill_after" =~ ^[0-9]{1,3}s$ ]] || kill_after=5s
[[ "$pause_s" =~ ^[0-9]{1,2}$ ]] || pause_s=2
report_file="${STUCK_RUNS_REPORT:-$(dirname "$compose_file")/stuck-runs.txt}"

# Elsa 3.5.3 tables (from Elsa.EntityFrameworkCore.PostgreSql 3.5.3):
# - "Elsa"."WorkflowInstances": "Id", "Status", "SubStatus", "IsExecuting",
#   "Data", "DataCompressionAlgorithm".
# - "Elsa"."Bookmarks": primary key column is "Id" (renamed from "BookmarkId").
# - Active execution lock: PostgresAdvisoryDistributedLockProvider hashes
#   "tamma:elsa:lock:workflow-instance:<Id>" with SHA-256 and uses the first
#   8 bytes (little-endian int64) for pg_try_advisory_lock(bigint).
#   PostgreSQL stores that key in pg_locks (objsubid = 1) as
#   classid = high 32 bits (bytes 4..7), objid = low 32 bits (bytes 0..3).
#
# Output format (internal to this script, never printed):
#   H|<sha256(instance_id || ':' || bookmark_id)>   (0 or more, sorted)
#   U|<unreadable_count>                            (exactly 1, last line)
# shellcheck disable=SC1003,SC2016 # SQL literals: backslashes escape no quote, $values is a JSON key
SQL='WITH base AS (
    SELECT
        wi."Id" AS instance_id,
        CASE
            WHEN wi."Data" IS NULL OR COALESCE(wi."DataCompressionAlgorithm", '\''None'\'') <> '\''None'\'' THEN NULL
            ELSE regexp_replace(wi."Data", '\''(^|[^\\])((?:\\\\)*)\\u0000'\'', '\''\1\2 '\'', '\''g'\'')::jsonb
        END AS state_json
    FROM "Elsa"."WorkflowInstances" AS wi
    WHERE wi."Status" = '\''Running'\''
      AND wi."SubStatus" = '\''Suspended'\''
      AND wi."IsExecuting" = FALSE
),
waiting AS (
    SELECT
        b.instance_id,
        b.state_json,
        CASE
            WHEN jsonb_typeof(b.state_json) = '\''object'\''
             AND b.state_json -> '\''properties'\'' ? '\''Tamma:BrainCell:Directive'\''
            THEN regexp_replace(
                     b.state_json -> '\''properties'\'' ->> '\''Tamma:BrainCell:Directive'\'',
                     '\''(^|[^\\])((?:\\\\)*)\\u0000'\'', '\''\1\2 '\'', '\''g'\''
                 )::jsonb
            ELSE NULL
        END AS directive_json
    FROM base AS b
),
candidates AS (
    SELECT
        w.instance_id,
        w.state_json,
        w.directive_json ->> '\''bookmarkId'\'' AS bookmark_id,
        w.directive_json ->> '\''kind'\'' AS directive_kind,
        COALESCE((w.directive_json ->> '\''subFlow'\'')::boolean, FALSE) AS is_sub_flow
    FROM waiting AS w
    WHERE w.directive_json IS NOT NULL
      AND jsonb_typeof(w.directive_json) = '\''object'\''
),
stuck AS (
    SELECT DISTINCT
        encode(sha256(convert_to(c.instance_id || '\'':'\'' || c.bookmark_id, '\''UTF8'\'')), '\''hex'\'') AS run_hash
    FROM candidates AS c
    CROSS JOIN LATERAL (
        SELECT sha256(convert_to('\''tamma:elsa:lock:workflow-instance:'\'' || c.instance_id, '\''UTF8'\'')) AS h
    ) AS k
    WHERE c.bookmark_id IS NOT NULL
      AND c.bookmark_id <> '\'''\''
      AND NOT (c.directive_kind = '\''spawn_request'\'' AND c.is_sub_flow)
      AND EXISTS (
          SELECT 1
          FROM jsonb_array_elements(
              COALESCE(
                  CASE
                      WHEN jsonb_typeof(c.state_json -> '\''bookmarks'\'') = '\''array'\'' THEN c.state_json -> '\''bookmarks'\''
                      WHEN jsonb_typeof(c.state_json -> '\''bookmarks'\'') = '\''object'\''
                       AND jsonb_typeof(c.state_json -> '\''bookmarks'\'' -> '\''$values'\'') = '\''array'\'' THEN c.state_json -> '\''bookmarks'\'' -> '\''$values'\''
                      ELSE '\''[]'\''::jsonb
                  END,
                  '\''[]'\''::jsonb
              )
          ) AS sb
          WHERE jsonb_typeof(sb) = '\''object'\''
            AND sb ->> '\''id'\'' = c.bookmark_id
            AND sb ->> '\''name'\'' IN (
                '\''tamma-brain-step'\'',
                '\''tamma-brain-human-wait'\'',
                '\''tamma-brain-fan-in'\'',
                '\''tamma-brain-spawn'\''
            )
      )
      AND NOT EXISTS (
          SELECT 1
          FROM "Elsa"."Bookmarks" AS b
          WHERE b."Id" = c.bookmark_id
      )
      AND NOT EXISTS (
          SELECT 1
          FROM pg_locks AS l
          WHERE l.locktype = '\''advisory'\''
            AND l.objsubid = 1
            AND l.granted
            AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
            AND l.classid = (
                (get_byte(k.h, 4)::bigint)
                | (get_byte(k.h, 5)::bigint << 8)
                | (get_byte(k.h, 6)::bigint << 16)
                | (get_byte(k.h, 7)::bigint << 24)
            )::oid
            AND l.objid = (
                (get_byte(k.h, 0)::bigint)
                | (get_byte(k.h, 1)::bigint << 8)
                | (get_byte(k.h, 2)::bigint << 16)
                | (get_byte(k.h, 3)::bigint << 24)
            )::oid
      )
),
unreadable AS (
    SELECT count(*) AS n
    FROM base AS b
    WHERE b.state_json IS NULL OR jsonb_typeof(b.state_json) <> '\''object'\''
)
SELECT '\''H|'\'' || run_hash FROM (SELECT run_hash FROM stuck ORDER BY run_hash) AS s
UNION ALL
SELECT '\''U|'\'' || n::text FROM unreadable;'

ask() {
  # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
  printf '%s\n' "$SQL" | timeout --kill-after="$kill_after" "$limit" docker compose -f "$compose_file" exec -T \
    -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=15000' \
    "elsa-$1-db" sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
    2>/dev/null
}

# parse_snapshot <raw output> <hashes out file>:
# Validates every line strictly (H|<64-hex> or exactly one U|<digits>), writes
# sorted hashes to <hashes out file>, and sets PARSED_UNREADABLE. Returns 1 on
# any malformed output.
h_re=$'^[ \t\r]*H[ \t\r]*[|][ \t\r]*([0-9a-f]{64})[ \t\r]*$'
u_re=$'^[ \t\r]*U[ \t\r]*[|][ \t\r]*([0-9]{1,9})[ \t\r]*$'

parse_snapshot() {
  local raw="$1" out_file="$2" line seen_u=0
  PARSED_UNREADABLE=0
  : > "$out_file"
  [ -n "$raw" ] || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    if [[ "$line" =~ $h_re ]]; then
      printf '%s\n' "${BASH_REMATCH[1]}" >> "$out_file"
    elif [[ "$line" =~ $u_re ]]; then
      seen_u=$((seen_u + 1))
      [ "$seen_u" -eq 1 ] || return 1
      PARSED_UNREADABLE="${BASH_REMATCH[1]}"
    else
      return 1
    fi
  done <<<"$raw"
  [ "$seen_u" -eq 1 ] || return 1
  LC_ALL=C sort -u -o "$out_file" "$out_file"
  return 0
}

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

report_lines=()
for pool in "$@"; do
  verdict=unknown
  detail=unknown
  if [[ "$pool" =~ ^[a-z0-9]+$ ]]; then
    out1="$(ask "$pool")" || out1=""
    if parse_snapshot "$out1" "$work_dir/s1"; then
      u1="$PARSED_UNREADABLE"
      c1="$(wc -l < "$work_dir/s1" | tr -d ' ')"
      if [ "$c1" -eq 0 ]; then
        if [ "$u1" -eq 0 ]; then
          verdict=none
          detail=0
        fi
      else
        if [ "$pause_s" -gt 0 ]; then sleep "$pause_s"; fi
        out2="$(ask "$pool")" || out2=""
        if parse_snapshot "$out2" "$work_dir/s2"; then
          u2="$PARSED_UNREADABLE"
          both="$(LC_ALL=C comm -12 "$work_dir/s1" "$work_dir/s2" | wc -l | tr -d ' ')"
          if [ "$both" -gt 0 ]; then
            verdict=some
            if [ "$u1" -eq 0 ] && [ "$u2" -eq 0 ]; then
              detail="$both"
            else
              detail="${both}+"
            fi
          elif [ "$u1" -eq 0 ] && [ "$u2" -eq 0 ]; then
            verdict=none
            detail=0
          fi
        fi
      fi
    fi
    report_lines+=("$pool $detail")
  else
    pool="<invalid>"
  fi
  echo "stuck runs: $pool $verdict"
done

# Write exact counts only to an admin-only (0600) file on the server; never fail on write error.
if [ "${#report_lines[@]}" -gt 0 ] && [ -n "$report_file" ]; then
  (
    umask 077
    tmp="${report_file}.tmp.$$"
    printf '%s\n' "${report_lines[@]}" > "$tmp" && chmod 600 "$tmp" && mv "$tmp" "$report_file"
  ) 2>/dev/null || rm -f "${report_file}.tmp.$$" 2>/dev/null || true
fi

exit 0
