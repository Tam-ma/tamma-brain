#!/usr/bin/env bash
# Whole-pool move, backup restore, or empty-state reset for one Elsa cell pool.
# Called identically by .github/workflows/deploy-hetzner.yml (workflow_dispatch
# only) and the CI rehearsal job. Never runs old and new cells of a pool together.
#
# Usage:
#   upgrade-cell-pool.sh <upgrade|restore|reset_empty> <compose_file> [--profile <p>]... -- <pool>
#
# Environment:
#   TARGET_IMAGE         Target tamma-elsa image ref for <pool> (required).
#   GATEWAY_URL          Gateway base URL (default: http://127.0.0.1:8080).
#   ADMIN_TOKEN_FILE     0600 file holding the gateway admin bearer token (required).
#   STATE_DIR            0700 dir for per-pool state & backups (default: <compose_dir>/.upgrade-state).
#   BACKUP_FILE          Optional explicit .pgdump.gz backup path for `restore`.
#   BACKUP_SHA256        Optional explicit .sha256 path for `restore`.
#   RUN_MIGRATE_ONLY     Optional Elsa upgrade hook: 1 runs TAMMA_MIGRATE_ONLY=true before start (default: 0).
#   COMPOSE_PROJECT      Optional explicit Docker Compose project name (-p).
#   EXTRA_COMPOSE_FILES  Optional colon-separated extra compose files (for CI override).
#   STOP_TIMEOUT         Clean stop grace seconds (default: 60).
#   WAIT_TIMEOUT         Per-cell health wait seconds (default: 240).
#   DRAIN_WAIT           Seconds to wait after offline before stopping cells (default: 10).
#   STUCK_RUNS_SCRIPT    Path to stuck-runs.sh (default: <compose_dir>/stuck-runs.sh).
#
# Public-log safety: never prints secrets, bearer tokens, run IDs, or run counts.
set -euo pipefail
umask 077

usage() {
  echo "usage: upgrade-cell-pool.sh <upgrade|restore|reset_empty> <compose_file> [--profile <p>]... -- <pool>" >&2
  exit 2
}

[ "$#" -ge 4 ] || usage
ACTION="$1"; shift
case "$ACTION" in
  upgrade|restore|reset_empty) ;;
  *) echo "invalid action: $ACTION" >&2; usage ;;
esac

COMPOSE_FILE="$1"; shift
[ -f "$COMPOSE_FILE" ] || { echo "compose file not found: $COMPOSE_FILE" >&2; exit 2; }
COMPOSE_DIR="$(cd "$(dirname "$COMPOSE_FILE")" && pwd)"
ENV_FILE="${COMPOSE_DIR}/.env"

PROFILES=()
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
  PROFILES+=("$1"); shift
done
[ "$#" -eq 2 ] && [ "$1" = "--" ] || usage
POOL="$2"
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "invalid pool: $POOL (expected desktop or saas)" >&2; exit 2; }
POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$POOL")"

: "${TARGET_IMAGE:?TARGET_IMAGE is required}"
: "${ADMIN_TOKEN_FILE:?ADMIN_TOKEN_FILE is required}"
[ -f "$ADMIN_TOKEN_FILE" ] || { echo "ADMIN_TOKEN_FILE not found" >&2; exit 1; }
GATEWAY_URL="${GATEWAY_URL:-http://127.0.0.1:8080}"
STATE_DIR="${STATE_DIR:-${COMPOSE_DIR}/.upgrade-state}"
RUN_MIGRATE_ONLY="${RUN_MIGRATE_ONLY:-0}"
STOP_TIMEOUT="${STOP_TIMEOUT:-60}"
WAIT_TIMEOUT="${WAIT_TIMEOUT:-240}"
DRAIN_WAIT="${DRAIN_WAIT:-10}"
STUCK_RUNS_SCRIPT="${STUCK_RUNS_SCRIPT:-${COMPOSE_DIR}/stuck-runs.sh}"

mkdir -p "$STATE_DIR" && chmod 700 "$STATE_DIR"
STATE_FILE="${STATE_DIR}/state-${POOL}.env"
CELLS_FILE="${STATE_DIR}/cells-${POOL}.json"

DC=(docker compose)
if [ -n "${COMPOSE_PROJECT:-}" ]; then DC+=(-p "$COMPOSE_PROJECT"); fi
DC+=(-f "$COMPOSE_FILE")
if [ -n "${EXTRA_COMPOSE_FILES:-}" ]; then
  IFS=':' read -r -a _extra <<<"$EXTRA_COMPOSE_FILES"
  for _ef in "${_extra[@]}"; do [ -n "$_ef" ] && DC+=(-f "$_ef"); done
fi
DC+=("${PROFILES[@]+"${PROFILES[@]}"}")

CELL1="${POOL}-cell-1"
CELL2="${POOL}-cell-2"
DB_SVC="elsa-${POOL}-db"
RESUME_VAR="TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_${POOL_UPPER}"
POOL_CLOSED=0

fail_closed() {
  local stage="$1" guidance="$2"
  echo "::error title=Pool ${POOL} ${ACTION} failed (${stage})::${guidance}" >&2
  if [ "$POOL_CLOSED" -eq 1 ]; then
    echo "Pool '${POOL}' remains CLOSED (offline in gateway). The other pool is unaffected." >&2
  fi
  echo "Next action: ${guidance}" >&2
  exit 1
}

save_kv() {
  local key="$1" val="$2"
  [[ "$key" =~ ^[A-Z0-9_]+$ ]] || return 1
  [[ "$val" != *$'\n'* && "$val" != *$'\r'* ]] || return 1
  local tmp="${STATE_FILE}.tmp.$$"
  if [ -f "$STATE_FILE" ]; then
    grep -v "^${key}=" "$STATE_FILE" > "$tmp" || true
  else
    : > "$tmp"
  fi
  printf '%s=%q\n' "$key" "$val" >> "$tmp"
  chmod 600 "$tmp"
  mv "$tmp" "$STATE_FILE"
}

load_state() {
  if [ -f "$STATE_FILE" ]; then
    # shellcheck disable=SC1090
    . "$STATE_FILE"
  fi
}

set_env_kv() {
  local key="$1" val="$2" tmp="${ENV_FILE}.tmp.$$"
  [[ "$key" =~ ^[A-Z0-9_]+$ ]] || return 1
  [[ "$val" != *$'\n'* && "$val" != *$'\r'* ]] || return 1
  if [ -f "$ENV_FILE" ]; then
    grep -v "^${key}=" "$ENV_FILE" > "$tmp" || true
  else
    : > "$tmp"
  fi
  printf '%s=%s\n' "$key" "$val" >> "$tmp"
  chmod 600 "$tmp"
  mv "$tmp" "$ENV_FILE"
}

get_env_kv() {
  local key="$1"
  if [ -f "$ENV_FILE" ]; then
    grep -m1 "^${key}=" "$ENV_FILE" 2>/dev/null | cut -d= -f2- || true
  fi
}

set_pool_image() {
  set_env_kv "TAMMA_ELSA_${POOL_UPPER}_IMAGE" "$1"
}

current_pool_image() {
  local val=""
  val="$(get_env_kv "TAMMA_ELSA_${POOL_UPPER}_IMAGE")"
  [ -n "$val" ] || val="$(get_env_kv "TAMMA_ELSA_SERVER_IMAGE")"
  printf '%s' "$val"
}

admin_req() {
  local method="$1" path="$2" body="${3:-}"
  local token
  token="$(tr -d '\r\n' < "$ADMIN_TOKEN_FILE")"
  [ -n "$token" ] || return 1
  if [ -n "$body" ]; then
    printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | curl -fsS --max-time 15 -K - -X "$method" "${GATEWAY_URL}${path}" \
          -H 'content-type: application/json' --data-binary "$body"
  else
    printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | curl -fsS --max-time 15 -K - -X "$method" "${GATEWAY_URL}${path}"
  fi
}

db_cid() {
  local cid
  cid="$("${DC[@]}" ps -q "$DB_SVC")" || return 1
  cid="$(head -n1 <<<"$cid")"
  [ -n "$cid" ] || return 1
  printf '%s' "$cid"
}

run_psql() {
  local cid="$1" db="$2"
  shift 2
  # shellcheck disable=SC2016
  docker exec -i "$cid" sh -c 'db="$1"; shift; exec psql -X -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$db" "$@"' _ "$db" "$@"
}

save_registrations() {
  local raw
  raw="$(admin_req GET /v1/admin/cells)" || return 1
  printf '%s' "$raw" | POOL="$POOL" python3 -c '
import json, os, sys
pool = os.environ["POOL"]
cells = json.load(sys.stdin)["cells"]
keep = ["cell_id", "pool", "base_url", "region", "weight", "max_tenants"]
out = [{k: c[k] for k in keep if k in c} for c in cells if c.get("pool") == pool]
assert len(out) >= 1, f"no cells registered for pool {pool}"
json.dump(out, sys.stdout, indent=2)
' > "${CELLS_FILE}.tmp.$$" || return 1
  chmod 600 "${CELLS_FILE}.tmp.$$"
  mv "${CELLS_FILE}.tmp.$$" "$CELLS_FILE"
}

restore_registrations() {
  [ -f "$CELLS_FILE" ] || return 1
  local payload
  while IFS= read -r payload; do
    [ -n "$payload" ] || continue
    admin_req POST /v1/admin/cells/register "$payload" >/dev/null || return 1
  done < <(python3 -c 'import json,sys; [print(json.dumps(c)) for c in json.load(open(sys.argv[1]))]' "$CELLS_FILE")
}

drain_and_offline() {
  echo ">>> [${POOL}] Saving registrations, draining and closing pool in gateway"
  save_registrations || fail_closed "save_registrations" "Could not read gateway /v1/admin/cells; nothing was changed. Check gateway health and admin token, then retry."
  for c in "$CELL1" "$CELL2"; do
    admin_req POST /v1/admin/cells/drain   "{\"cell_id\":\"${c}\"}" >/dev/null || true
    admin_req POST /v1/admin/cells/offline "{\"cell_id\":\"${c}\"}" >/dev/null \
      || fail_closed "offline" "Could not mark ${c} offline in gateway. Re-run ${ACTION} once gateway is reachable."
  done
  POOL_CLOSED=1
  if [ "$DRAIN_WAIT" -gt 0 ]; then sleep "$DRAIN_WAIT"; fi
}

# Verify neither cell of this pool is still running (required before enabling
# TAMMA_BRAIN_CELL_RESUME_UNCLAIMED or starting cells on a new image so old and
# new cells never run side by side against one database).
assert_pool_stopped() {
  local svc cid state img
  for svc in "$CELL1" "$CELL2"; do
    cid="$("${DC[@]}" ps -aq "$svc" | head -n1)"
    [ -n "$cid" ] || continue
    state="$(docker inspect --format '{{.State.Status}} {{.State.Running}} {{.Config.Image}}' "$cid")" \
      || fail_closed "verify_stopped" "Could not inspect ${svc} after stop; refusing to proceed while old cells might still be running."
    read -r st running img <<<"$state"
    if [ "$running" = "true" ] || [ "$st" = "running" ] || [ "$st" = "restarting" ] || [ "$st" = "paused" ]; then
      fail_closed "still_running" "${svc} is still running (${st}, image ${img:-unknown}); refusing to enable TAMMA_BRAIN_CELL_RESUME_UNCLAIMED or start new cells next to an old cell. Stop ${svc} cleanly and re-run ${ACTION}."
    fi
  done
}

stop_pool_cleanly() {
  echo ">>> [${POOL}] Stopping ${CELL1} and ${CELL2} cleanly (-t ${STOP_TIMEOUT})"
  "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" \
    || fail_closed "stop_cells" "Failed stopping ${POOL} cells. Inspect Docker daemon and retry."
  local studio_cids
  studio_cids="$(docker ps -q --filter "name=studio-${POOL}")" || true
  if [ -n "$studio_cids" ]; then
    "${DC[@]}" stop -t 30 "studio-${POOL}" "cloudflared-studio-${POOL}" || true
  fi
  local svc cid st
  for svc in "$CELL1" "$CELL2"; do
    cid="$("${DC[@]}" ps -aq "$svc" | head -n1)"
    [ -n "$cid" ] || continue
    st="$(docker inspect --format '{{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}}' "$cid")" \
      || fail_closed "stop_inspect" "Could not inspect ${svc} stop status."
    if [ "$st" != "exited exit=0 oom=false" ]; then
      echo "::warning title=Cell stop::${svc} stopped with '${st}' (expected clean exit=0)."
    else
      echo "${svc}: stopped cleanly"
    fi
  done
  assert_pool_stopped
}

# Reuses backup.yml's dump format: pg_dump -Fc -Z0 | gzip -6 + sha256sum,
# verified with sha256sum -c, gzip -t, and pg_restore -l WHILE pool is stopped.
backup_pool_db() {
  local cid ts dump sha_file
  cid="$(db_cid)" || fail_closed "backup" "Database container ${DB_SVC} is not running."
  ts="$(date -u +%Y%m%dT%H%M%SZ)"
  dump="${STATE_DIR}/elsa-${POOL}-${ts}.pgdump.gz"
  sha_file="${dump}.sha256"

  echo ">>> [${POOL}] Backing up ${DB_SVC} while pool is stopped and verifying backup"
  docker exec "$cid" pg_dump -U elsa -d elsa -Fc -Z0 | gzip -6 > "$dump" \
    || fail_closed "backup" "pg_dump failed; database was not modified. Fix DB issue and retry ${ACTION}."
  chmod 600 "$dump"
  sha256sum "$dump" > "$sha_file"
  chmod 600 "$sha_file"

  sha256sum -c "$sha_file" >/dev/null \
    || fail_closed "backup_verify" "Backup checksum verification failed; database was not modified."
  gzip -t "$dump" \
    || fail_closed "backup_verify" "Backup gzip integrity check failed; database was not modified."
  gunzip -c "$dump" | docker exec -i "$cid" pg_restore -l >/dev/null \
    || fail_closed "backup_verify" "Backup pg_restore TOC check failed; database was not modified."

  if [ -z "${OLD_RESUME_UNCLAIMED:-}" ]; then
    local cur_resume
    cur_resume="$(get_env_kv "$RESUME_VAR")"
    save_kv "OLD_RESUME_UNCLAIMED" "${cur_resume:-false}"
  fi
  save_kv "OLD_IMAGE"            "$(current_pool_image)"
  save_kv "BACKUP_FILE"          "$dump"
  save_kv "BACKUP_SHA256"        "$sha_file"
  echo ">>> [${POOL}] Backup verified (${dump})"
}

swap_into_elsa() {
  local cid="$1" new_db="$2" prev_db="$3"
  [[ "$new_db"  =~ ^elsa_(restore|empty)_[0-9]{8}T[0-9]{6}Z$ ]] || return 1
  [[ "$prev_db" =~ ^elsa_prev_[0-9]{8}T[0-9]{6}Z$ ]] || return 1

  save_kv "PENDING_SWAP_NEW"  "$new_db"
  save_kv "PENDING_SWAP_PREV" "$prev_db"

  local has_elsa has_new
  has_elsa="$(run_psql "$cid" postgres -t -A <<<"SELECT count(*) FROM pg_database WHERE datname = 'elsa';")" || return 1
  has_new="$(run_psql "$cid" postgres -t -A <<<"SELECT count(*) FROM pg_database WHERE datname = '${new_db}';")" || return 1
  [ "$has_new" = "1" ] || { echo "swap target '${new_db}' does not exist" >&2; return 1; }

  if [ "$has_elsa" = "1" ]; then
    run_psql "$cid" postgres <<SQL || return 1
SELECT pg_terminate_backend(pid) FROM pg_stat_activity
  WHERE datname IN ('elsa', '${new_db}') AND pid <> pg_backend_pid();
ALTER DATABASE elsa RENAME TO "${prev_db}";
ALTER DATABASE "${new_db}" RENAME TO elsa;
SQL
  else
    run_psql "$cid" postgres <<SQL || return 1
SELECT pg_terminate_backend(pid) FROM pg_stat_activity
  WHERE datname = '${new_db}' AND pid <> pg_backend_pid();
ALTER DATABASE "${new_db}" RENAME TO elsa;
SQL
  fi

  save_kv "PENDING_SWAP_NEW"  ""
  save_kv "PENDING_SWAP_PREV" ""
  save_kv "LAST_PREV_DB"      "$prev_db"
}

wait_cell_ready() {
  local svc="$1" deadline=$(( SECONDS + WAIT_TIMEOUT )) body=""
  while [ "$SECONDS" -lt "$deadline" ]; do
    if body="$("${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -sS --max-time 5 \
        http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null)" \
       && printf '%s' "$body" | python3 -c 'import json,sys; h=json.load(sys.stdin); assert h.get("ready") is True and h.get("ambiguous_runs",0)==0' 2>/dev/null; then
      echo "${svc}: healthy"
      return 0
    fi
    sleep 2
  done
  echo "${svc}: failed health check within ${WAIT_TIMEOUT}s" >&2
  return 1
}

start_and_verify_pool() {
  local guidance="$1"
  echo ">>> [${POOL}] Starting ${CELL1} and ${CELL2} and checking health + stuck runs"
  "${DC[@]}" up -d --wait --wait-timeout "$WAIT_TIMEOUT" "$CELL1" "$CELL2" </dev/null \
    || fail_closed "start_cells" "$guidance"
  wait_cell_ready "$CELL1" || fail_closed "health_check" "$guidance"
  wait_cell_ready "$CELL2" || fail_closed "health_check" "$guidance"

  if [ -f "$STUCK_RUNS_SCRIPT" ]; then
    local stuck_out stuck_line
    if [ -n "${COMPOSE_PROJECT:-}" ]; then
      stuck_out="$(COMPOSE_PROJECT_NAME="$COMPOSE_PROJECT" bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL")" || true
    else
      stuck_out="$(bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL")" || true
    fi
    stuck_line="$(grep -m1 -E "^stuck runs: ${POOL} (none|some|unknown)$" <<<"$stuck_out" || echo "stuck runs: ${POOL} unknown")"
    printf '%s\n' "$stuck_line"
    if [ "$stuck_line" != "stuck runs: ${POOL} none" ]; then
      fail_closed "stuck_runs" "Post-start check reported '${stuck_line}'. ${guidance}"
    fi
  fi
}

reopen_pool() {
  echo ">>> [${POOL}] Reopening pool in gateway"
  restore_registrations \
    || fail_closed "reopen" "Cells are healthy but gateway re-registration failed. Re-run ${ACTION} once gateway is reachable."
  POOL_CLOSED=0
  echo ">>> [${POOL}] ${ACTION} complete — pool is active on ${TARGET_IMAGE}"
}

CALLER_BACKUP_FILE="${BACKUP_FILE:-}"
CALLER_BACKUP_SHA256="${BACKUP_SHA256:-}"
load_state
[ -n "$CALLER_BACKUP_FILE" ] && BACKUP_FILE="$CALLER_BACKUP_FILE"
[ -n "$CALLER_BACKUP_SHA256" ] && BACKUP_SHA256="$CALLER_BACKUP_SHA256"

case "$ACTION" in
  upgrade)
    drain_and_offline
    stop_pool_cleanly
    backup_pool_db
    assert_pool_stopped
    set_pool_image "$TARGET_IMAGE"
    set_env_kv "$RESUME_VAR" "true"
    save_kv "NEW_IMAGE" "$TARGET_IMAGE"

    if [ "$RUN_MIGRATE_ONLY" = "1" ]; then
      echo ">>> [${POOL}] Running ${CELL1} with TAMMA_MIGRATE_ONLY=true"
      "${DC[@]}" run --rm --no-deps -T -e TAMMA_MIGRATE_ONLY=true "$CELL1" </dev/null \
        || fail_closed "migrate_only" "Migration or offline flow seeding failed. Run workflow_dispatch with pool_upgrade_action=restore (old image) or pool_upgrade_action=reset_empty."
    fi

    start_and_verify_pool "New cells failed health or stuck-run checks. Run workflow_dispatch with pool_upgrade_action=restore (old image) or pool_upgrade_action=reset_empty."
    reopen_pool
    ;;

  restore)
    drain_and_offline
    stop_pool_cleanly
    cid="$(db_cid)" || fail_closed "restore" "Database container ${DB_SVC} is not running."

    resumed_swap=0
    if [ -n "${PENDING_SWAP_NEW:-}" ] && [ -n "${PENDING_SWAP_PREV:-}" ]; then
      has_elsa="$(run_psql "$cid" postgres -t -A <<<"SELECT count(*) FROM pg_database WHERE datname = 'elsa';")" || has_elsa=0
      has_pending="$(run_psql "$cid" postgres -t -A <<<"SELECT count(*) FROM pg_database WHERE datname = '${PENDING_SWAP_NEW}';")" || has_pending=0
      if [ "$has_elsa" = "0" ] && [ "$has_pending" = "1" ]; then
        echo ">>> [${POOL}] Resuming interrupted database swap (${PENDING_SWAP_NEW} -> elsa)"
        swap_into_elsa "$cid" "$PENDING_SWAP_NEW" "$PENDING_SWAP_PREV" \
          || fail_closed "resume_swap" "Could not finish interrupted swap. Re-run pool_upgrade_action=restore or reset_empty."
        resumed_swap=1
      else
        save_kv "PENDING_SWAP_NEW" ""
        save_kv "PENDING_SWAP_PREV" ""
      fi
    fi

    if [ "$resumed_swap" -eq 0 ]; then
      dump="${BACKUP_FILE:-}"
      [ -n "$dump" ] && [ -f "$dump" ] \
        || fail_closed "restore" "No verified backup file found for ${POOL}. Provide BACKUP_FILE or run pool_upgrade_action=reset_empty."
      sha_file="${BACKUP_SHA256:-${dump}.sha256}"
      [ -f "$sha_file" ] || fail_closed "restore" "Backup checksum file missing for ${POOL}; refusing unverified restore."
      sha256sum -c "$sha_file" >/dev/null \
        || fail_closed "restore_verify" "Backup checksum mismatch; refusing restore. Use a good backup or pool_upgrade_action=reset_empty."
      gzip -t "$dump" \
        || fail_closed "restore_verify" "Backup gzip corrupt; refusing restore. Use a good backup or pool_upgrade_action=reset_empty."

      ts="$(date -u +%Y%m%dT%H%M%SZ)"
      rb_db="elsa_restore_${ts}"
      prev_db="elsa_prev_${ts}"
      echo ">>> [${POOL}] Restoring verified backup into fresh database ${rb_db}"
      run_psql "$cid" postgres <<<"CREATE DATABASE \"${rb_db}\" OWNER elsa;" \
        || fail_closed "restore_create" "Could not create ${rb_db}."
      # shellcheck disable=SC2016
      gunzip -c "$dump" | docker exec -i "$cid" sh -c 'exec pg_restore -U "$POSTGRES_USER" -d "$1" --no-owner --exit-on-error' _ "$rb_db" \
        || fail_closed "restore_load" "pg_restore failed into ${rb_db}; existing 'elsa' database was NOT changed."

      run_psql "$cid" "$rb_db" -t -A <<<'SELECT 1 FROM "Elsa"."WorkflowDefinitions" LIMIT 1;' >/dev/null \
        || fail_closed "restore_check" "Restored DB ${rb_db} failed sanity check; existing 'elsa' database was NOT changed."

      swap_into_elsa "$cid" "$rb_db" "$prev_db" \
        || fail_closed "restore_swap" "Database swap failed. Re-run pool_upgrade_action=restore to resume the swap, or pool_upgrade_action=reset_empty."
    fi

    assert_pool_stopped
    set_pool_image "$TARGET_IMAGE"
    set_env_kv "$RESUME_VAR" "${OLD_RESUME_UNCLAIMED:-false}"
    start_and_verify_pool "Restored cells failed health or stuck-run checks. Retry pool_upgrade_action=restore or run pool_upgrade_action=reset_empty."
    reopen_pool
    ;;

  reset_empty)
    drain_and_offline
    stop_pool_cleanly
    cid="$(db_cid)" || fail_closed "reset_empty" "Database container ${DB_SVC} is not running."

    ts="$(date -u +%Y%m%dT%H%M%SZ)"
    empty_db="elsa_empty_${ts}"
    prev_db="elsa_prev_${ts}"
    echo ">>> [${POOL}] Creating fresh empty database ${empty_db} and swapping into elsa"
    run_psql "$cid" postgres <<<"CREATE DATABASE \"${empty_db}\" OWNER elsa;" \
      || fail_closed "reset_create" "Could not create ${empty_db}."
    swap_into_elsa "$cid" "$empty_db" "$prev_db" \
      || fail_closed "reset_swap" "Database swap failed. Re-run pool_upgrade_action=reset_empty."

    assert_pool_stopped
    set_pool_image "$TARGET_IMAGE"
    start_and_verify_pool "Cells on empty database failed health or stuck-run checks. Check image tag and flow relay, then retry pool_upgrade_action=reset_empty."
    reopen_pool
    ;;
esac
