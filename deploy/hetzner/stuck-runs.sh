#!/usr/bin/env bash
# Checks each Elsa cell pool for stuck runs after new cells are healthy.
# A stuck run is a Running/Suspended workflow instance whose saved state still
# waits on a Tamma Brain client bookmark (tamma-brain-step,
# tamma-brain-human-wait, tamma-brain-fan-in, or tamma-brain-spawn) and is not
# executing (isExecuting is not true and no session holds its PostgreSQL
# advisory lock), while its row in Elsa 3.5.3's "Elsa"."Bookmarks" table is
# missing (Tam-ma/tamma#914).
#
#   stuck-runs.sh <compose file> <pool>...
#
# This repository's CI logs are PUBLIC: stdout prints ONLY
#
#   stuck runs: <pool> none|some|unknown
#
# never a number, an id, or error text. The per-pool count is written to an
# administrator-only file (mode 0600) on the server: STUCK_RUNS_REPORT
# (default: <dir of compose file>/stuck-runs.txt).
#
# Follows deploy/hetzner/paused-runs.sh: read-only transaction, bounded
# timeouts (25s SIGTERM, 5s SIGKILL; 15s statement_timeout), local Postgres
# socket without passwords, and always exits 0 so it never stops a deploy.
set -uo pipefail

compose_file="${1:?usage: stuck-runs.sh <compose file> <pool>...}"
shift

limit="${STUCK_RUNS_TIMEOUT:-25s}" kill_after="${STUCK_RUNS_KILL_AFTER:-5s}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=25s
[[ "$kill_after" =~ ^[0-9]{1,3}s$ ]] || kill_after=5s
report_file="${STUCK_RUNS_REPORT:-$(dirname "$compose_file")/stuck-runs.txt}"

# Two non-negative counts: <stuck_count>|<unreadable_count>.
answer=$'^[ \t\r]*([0-9]{1,9})[ \t\r]*[|][ \t\r]*([0-9]{1,9})[ \t\r]*$'

# Elsa 3.5.3 tables:
# - "Elsa"."WorkflowInstances": "Id", "Status", "SubStatus", "Data" (JSON text;
#   \u0000 stripped after escaped backslashes, as in paused-runs.sh).
#   Bookmarks inside "Data" are serialized as a JSON array or, with
#   ReferenceHandler.Preserve, as {"$id":"...","$values":[...]}.
# - "Elsa"."Bookmarks": primary key is "BookmarkId" (text), with
#   "WorkflowInstanceId" (text).
# - Active execution lock: PostgresAdvisoryDistributedLockProvider hashes
#   "tamma:elsa:lock:workflow-instance:<Id>" with SHA-256 and takes the first
#   8 bytes as a little-endian int64 key for pg_try_advisory_lock(bigint).
#   PostgreSQL stores that 64-bit key in pg_locks (objsubid=1) as
#   classid = high 32 bits (bytes 4..7), objid = low 32 bits (bytes 0..3).
# shellcheck disable=SC1003,SC2016 # SQL literals: backslashes escape no quote, $values is a JSON key
SQL='with candidates as (
  select
    wi."Id" as instance_id,
    replace(replace(wi."Data", '\''\\'\'', '\''//'\''), '\''\u0000'\'', '\'' '\'')::json as state
  from "Elsa"."WorkflowInstances" wi
  where wi."Status" = '\''Running'\''
    and wi."SubStatus" = '\''Suspended'\''
),
parsed as (
  select
    instance_id,
    json_typeof(state) as state_kind,
    state ->> '\''isExecuting'\'' as is_executing,
    case
      when json_typeof(state) <> '\''object'\'' then null
      when state -> '\''bookmarks'\'' is null or json_typeof(state -> '\''bookmarks'\'') = '\''null'\'' then '\''[]'\''::json
      when json_typeof(state -> '\''bookmarks'\'') = '\''array'\'' then state -> '\''bookmarks'\''
      when json_typeof(state -> '\''bookmarks'\'') = '\''object'\''
           and json_typeof(state -> '\''bookmarks'\'' -> '\''$values'\'') = '\''array'\'' then state -> '\''bookmarks'\'' -> '\''$values'\''
      else null
    end as bookmarks
  from candidates
),
held_locks as (
  select l.classid::bigint as hi, l.objid::bigint as lo
  from pg_locks l
  where l.locktype = '\''advisory'\''
    and l.objsubid = 1
    and l.granted
    and l.database = (select oid from pg_database where datname = current_database())
),
stuck as (
  select distinct p.instance_id
  from parsed p
  cross join lateral json_array_elements(p.bookmarks) as bm
  cross join lateral (
    select sha256(convert_to('\''tamma:elsa:lock:workflow-instance:'\'' || p.instance_id, '\''UTF8'\'')) as h
  ) lk
  where p.state_kind = '\''object'\''
    and p.bookmarks is not null
    and p.is_executing is distinct from '\''true'\''
    and json_typeof(bm) = '\''object'\''
    and (bm ->> '\''name'\'') in ('\''tamma-brain-step'\'', '\''tamma-brain-human-wait'\'', '\''tamma-brain-fan-in'\'', '\''tamma-brain-spawn'\'')
    and coalesce(bm ->> '\''id'\'', '\'''\'') <> '\'''\''
    and not exists (
      select 1
      from "Elsa"."Bookmarks" b
      where b."BookmarkId" = (bm ->> '\''id'\'')
        and b."WorkflowInstanceId" = p.instance_id
    )
    and not exists (
      select 1
      from held_locks hl
      where hl.lo = get_byte(lk.h, 0) + (get_byte(lk.h, 1)::bigint << 8) + (get_byte(lk.h, 2)::bigint << 16) + (get_byte(lk.h, 3)::bigint << 24)
        and hl.hi = get_byte(lk.h, 4) + (get_byte(lk.h, 5)::bigint << 8) + (get_byte(lk.h, 6)::bigint << 16) + (get_byte(lk.h, 7)::bigint << 24)
    )
)
select
  (select count(*) from stuck),
  (select count(*) from parsed where state_kind is distinct from '\''object'\'' or bookmarks is null);'

ask() {
  # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
  printf '%s\n' "$SQL" | timeout --kill-after="$kill_after" "$limit" docker compose -f "$compose_file" exec -T \
    -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=15000' \
    "elsa-$1-db" sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
    2>/dev/null
}

report_lines=()
for pool in "$@"; do
  verdict=unknown
  detail=unknown
  if [[ "$pool" =~ ^[a-z0-9]+$ ]]; then
    out="$(ask "$pool")" || out=""
    if [[ "$out" =~ $answer ]]; then
      stuck_n="${BASH_REMATCH[1]}"
      unreadable_n="${BASH_REMATCH[2]}"
      if [ "$stuck_n" -gt 0 ]; then
        verdict=some
        if [ "$unreadable_n" -eq 0 ]; then
          detail="$stuck_n"
        else
          detail="${stuck_n}+"
        fi
      elif [ "$unreadable_n" -eq 0 ]; then
        verdict=none
        detail=0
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
