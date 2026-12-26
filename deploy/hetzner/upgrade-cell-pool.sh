#!/usr/bin/env bash
# Whole-pool move, backup restore, or empty-state reset for one Elsa cell pool.
# Called identically by deploy/hetzner/run-pool-move-remote.sh (workflow_dispatch
# only) and the CI rehearsal. Never runs old and new cells of a pool together.
#
# Usage:
#   upgrade-cell-pool.sh <upgrade|restore|reset_empty> <compose_file> [--profile <p>]... -- <pool>
#
# Environment:
#   TARGET_IMAGE         Target image ref for `upgrade` / `reset_empty` (forbidden for `restore`).
#   GATEWAY_URL          Gateway base URL (default: http://127.0.0.1:8080).
#   ADMIN_TOKEN_FILE     0600 file holding the gateway admin bearer token (required).
#   STATE_DIR            0700 dir for move/pin files, lock, backups & private logs.
#   ACCEPT_UNCLEAN_STOP  1 to continue if a cell did not exit cleanly (default: 0).
#   MIN_FREE_MIB         Floor for free disk space in MiB in addition to 3x DB size (default: 512).
#   CLOSED_WARN_SECONDS  Emit ::warning if pool stays closed longer than this (default: 90).
#   COMPOSE_PROJECT      Optional explicit Docker Compose project name (-p).
#   EXTRA_COMPOSE_FILES  Optional colon-separated extra compose files (CI override).
#   STOP_TIMEOUT         Clean stop grace seconds (default: 60).
#   WAIT_TIMEOUT         Per-cell health wait seconds (default: 240).
#   DRAIN_WAIT           Seconds to wait after offline before stopping cells (default: 10).
#   STUCK_RUNS_SCRIPT    Path to stuck-runs.sh (default: <compose_dir>/stuck-runs.sh).
#
# Public-log safety: PostgreSQL and Docker detail logs stay in STATE_DIR/detail-<pool>.log (0600).
# Stdout prints only plain status lines, closed seconds, stuck runs (none|some|unknown), and final
# `POOL_MOVE_DONE action=<action> pool=<pool> tag=<tag>`.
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
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "invalid pool: $POOL" >&2; exit 2; }
POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$POOL")"

: "${ADMIN_TOKEN_FILE:?ADMIN_TOKEN_FILE is required}"
[ -f "$ADMIN_TOKEN_FILE" ] || { echo "ADMIN_TOKEN_FILE not found" >&2; exit 1; }
GATEWAY_URL="${GATEWAY_URL:-http://127.0.0.1:8080}"
STATE_DIR="${STATE_DIR:-${COMPOSE_DIR}/.upgrade-state}"
ACCEPT_UNCLEAN_STOP="${ACCEPT_UNCLEAN_STOP:-0}"
MIN_FREE_MIB="${MIN_FREE_MIB:-512}"
CLOSED_WARN_SECONDS="${CLOSED_WARN_SECONDS:-90}"
STOP_TIMEOUT="${STOP_TIMEOUT:-60}"
WAIT_TIMEOUT="${WAIT_TIMEOUT:-240}"
DRAIN_WAIT="${DRAIN_WAIT:-10}"
STUCK_RUNS_SCRIPT="${STUCK_RUNS_SCRIPT:-${COMPOSE_DIR}/stuck-runs.sh}"

mkdir -p "$STATE_DIR" && chmod 700 "$STATE_DIR"
LOCK_FILE="${STATE_DIR}/lock-${POOL}"
MOVE_FILE="${STATE_DIR}/move-${POOL}.env"
PIN_FILE="${STATE_DIR}/pin-${POOL}.env"
LAST_BACKUP_FILE="${STATE_DIR}/last-backup-${POOL}.env"
CELLS_FILE="${STATE_DIR}/cells-${POOL}.json"
DETAIL_LOG="${STATE_DIR}/detail-${POOL}.log"
: >> "$DETAIL_LOG" && chmod 600 "$DETAIL_LOG"

# Exclusive per-pool lock keeps out any second invocation (including after a dropped SSH).
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "::error title=Pool ${POOL} locked::Another whole-pool move is already running for ${POOL}. Wait for it to finish before starting another." >&2
  exit 1
fi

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
CLOSED_AT_S=""
STEP_ORDER="init closed stopped backed_up db_ready env_updated started"

step_done() {
  local want="$1" cur="${LAST_STEP:-init}" seen_want=0 s
  for s in $STEP_ORDER; do
    [ "$s" = "$want" ] && seen_want=1
    if [ "$s" = "$cur" ]; then
      [ "$seen_want" -eq 1 ] && return 0 || return 1
    fi
  done
  return 1
}

fail_closed() {
  local stage="$1" guidance="$2"
  echo "::error title=Pool ${POOL} ${ACTION} failed (${stage})::${guidance}" >&2
  if [ "$POOL_CLOSED" -eq 1 ]; then
    local elapsed=""
    [ -n "$CLOSED_AT_S" ] && elapsed=" (closed for $(( SECONDS - CLOSED_AT_S ))s so far)"
    echo "Pool '${POOL}' remains CLOSED${elapsed}. Details were written to the root-only server log." >&2
  else
    echo "Pool '${POOL}' was NOT closed. Details were written to the root-only server log." >&2
  fi
  echo "Next action: ${guidance}" >&2
  exit 1
}

atomic_write() {
  local path="$1" content="$2" tmp="${1}.tmp.$$"
  printf '%s' "$content" > "$tmp" || return 1
  chmod 600 "$tmp" || { rm -f "$tmp"; return 1; }
  mv "$tmp" "$path" || { rm -f "$tmp"; return 1; }
}

write_move_file() {
  local content
  content="$(printf 'MOVE_ACTION=%q\nOLD_IMAGE=%q\nNEW_IMAGE=%q\nOLD_RESUME=%q\nNEW_RESUME=%q\nBACKUP_FILE=%q\nBACKUP_SHA256=%q\nLAST_STEP=%q\n' \
    "$MOVE_ACTION" "$OLD_IMAGE" "$NEW_IMAGE" "$OLD_RESUME" "$NEW_RESUME" "$BACKUP_FILE" "$BACKUP_SHA256" "$LAST_STEP")"
  atomic_write "$MOVE_FILE" "$content" || fail_closed "write_move_file" "Could not write the pool move file on disk."
}

set_step() {
  LAST_STEP="$1"
  write_move_file
  # Optional CI hook so rehearsal can test flock and real SIGKILL at exact step boundaries.
  if [ "${TEST_PAUSE_AFTER_STEP:-}" = "$1" ]; then sleep 60; fi
}

get_env_kv() {
  local key="$1"
  [ -f "$ENV_FILE" ] || return 0
  grep -m1 "^${key}=" "$ENV_FILE" 2>/dev/null | cut -d= -f2- || true
}

set_env_kv() {
  local key="$1" val="$2" tmp="${ENV_FILE}.tmp.$$"
  [[ "$key" =~ ^[A-Z0-9_]+$ ]] || return 1
  [[ "$val" != *$'\n'* && "$val" != *$'\r'* ]] || return 1
  if [ -f "$ENV_FILE" ]; then grep -v "^${key}=" "$ENV_FILE" > "$tmp" || true; else : > "$tmp"; fi
  printf '%s=%s\n' "$key" "$val" >> "$tmp"
  chmod 600 "$tmp"
  mv "$tmp" "$ENV_FILE"
}

current_pool_image() {
  local v
  v="$(get_env_kv "TAMMA_ELSA_${POOL_UPPER}_IMAGE")"
  [ -n "$v" ] || v="$(get_env_kv "TAMMA_ELSA_SERVER_IMAGE")"
  printf '%s' "$v"
}

admin_req() {
  local method="$1" path="$2" body="${3:-}" token
  token="$(tr -d '\r\n' < "$ADMIN_TOKEN_FILE")"
  [ -n "$token" ] || return 1
  if [ -n "$body" ]; then
    printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | curl -fsS --max-time 15 -K - -X "$method" "${GATEWAY_URL}${path}" \
          -H 'content-type: application/json' --data-binary "$body" 2>>"$DETAIL_LOG"
  else
    printf 'header = "Authorization: Bearer %s"\n' "$token" \
      | curl -fsS --max-time 15 -K - -X "$method" "${GATEWAY_URL}${path}" 2>>"$DETAIL_LOG"
  fi
}

db_cid() {
  local cid
  cid="$("${DC[@]}" ps -q "$DB_SVC" 2>>"$DETAIL_LOG" | head -n1)" || return 1
  [ -n "$cid" ] || return 1
  printf '%s' "$cid"
}

run_psql() {
  local cid="$1" db="$2"; shift 2
  # shellcheck disable=SC2016
  docker exec -i "$cid" sh -c 'db="$1"; shift; exec psql -X -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$db" "$@"' _ "$db" "$@" 2>>"$DETAIL_LOG"
}

# Read gateway registrations for this pool; require BOTH cells present (empty list is an error).
save_registrations() {
  local raw
  raw="$(admin_req GET /v1/admin/cells)" || return 1
  printf '%s' "$raw" | POOL="$POOL" C1="$CELL1" C2="$CELL2" python3 -c '
import json, os, sys
pool, c1, c2 = os.environ["POOL"], os.environ["C1"], os.environ["C2"]
cells = [c for c in json.load(sys.stdin).get("cells", []) if c.get("pool") == pool]
ids = {c.get("cell_id") for c in cells}
assert ids == {c1, c2}, f"expected both {c1} and {c2} in {pool}, got {sorted(ids)}"
keep = ["cell_id", "pool", "base_url", "region", "weight", "max_tenants"]
out = [{k: c[k] for k in keep if k in c} for c in sorted(cells, key=lambda x: x["cell_id"])]
json.dump(out, sys.stdout, indent=2)
' > "${CELLS_FILE}.tmp.$$" 2>>"$DETAIL_LOG" || { rm -f "${CELLS_FILE}.tmp.$$"; return 1; }
  chmod 600 "${CELLS_FILE}.tmp.$$"
  mv "${CELLS_FILE}.tmp.$$" "$CELLS_FILE"
}

verify_pool_status() {
  local want="$1" raw
  raw="$(admin_req GET /v1/admin/cells)" || return 1
  printf '%s' "$raw" | POOL="$POOL" WANT="$want" CELLS_FILE="$CELLS_FILE" C1="$CELL1" C2="$CELL2" python3 -c '
import json, os, sys
pool, want, c1, c2 = os.environ["POOL"], os.environ["WANT"], os.environ["C1"], os.environ["C2"]
expected = {c["cell_id"]: c for c in json.load(open(os.environ["CELLS_FILE"]))}
actual = {c["cell_id"]: c for c in json.load(sys.stdin).get("cells", []) if c.get("pool") == pool}
assert set(actual.keys()) == {c1, c2}, f"missing cells: {sorted(actual.keys())}"
for cid, exp in expected.items():
    got = actual[cid]
    assert got.get("status") == want, f"{cid} status={got.get(\"status\")}, want {want}"
    for k in ("pool", "base_url", "weight", "max_tenants"):
        assert got.get(k) == exp.get(k), f"{cid} {k} mismatch"
' 2>>"$DETAIL_LOG"
}

close_pool_direct() {
  # Set both cells offline directly; never call /drain (draining an offline cell re-opens it).
  echo ">>> [${POOL}] Closing pool in gateway"
  for c in "$CELL1" "$CELL2"; do
    admin_req POST /v1/admin/cells/offline "{\"cell_id\":\"${c}\"}" >/dev/null \
      || fail_closed "close_pool" "Could not mark ${c} offline in gateway. Re-run ${ACTION} once gateway answers."
  done
  verify_pool_status "offline" \
    || fail_closed "verify_closed" "Gateway readback did not confirm both ${POOL} cells are offline."
  POOL_CLOSED=1
  CLOSED_AT_S=$SECONDS
  set_step "closed"
  if [ "$DRAIN_WAIT" -gt 0 ]; then sleep "$DRAIN_WAIT"; fi
}

verify_backup_archive() {
  local cid="$1" dump="$2" want_sha="$3" got_sha
  [ -n "$dump" ] && [ -f "$dump" ] && [ -n "$want_sha" ] || return 1
  got_sha="$(sha256sum "$dump" | cut -d' ' -f1)" || return 1
  [ "$got_sha" = "$want_sha" ] || return 1
  # Read and validate the entire gzip + pg_dump archive in one pass.
  gunzip -c "$dump" 2>>"$DETAIL_LOG" | docker exec -i "$cid" pg_restore -f /dev/null >/dev/null 2>>"$DETAIL_LOG"
}

check_backup_space() {
  local cid="$1" db_bytes need_kib min_kib avail_kib
  db_bytes="$(run_psql "$cid" postgres -t -A <<<"SELECT COALESCE((SELECT pg_database_size('elsa') FROM pg_database WHERE datname = 'elsa'), 0);")" || return 1
  [[ "$db_bytes" =~ ^[0-9]+$ ]] || return 1
  need_kib=$(( (db_bytes * 3 + 1023) / 1024 ))
  min_kib=$(( MIN_FREE_MIB * 1024 ))
  [ "$need_kib" -ge "$min_kib" ] || need_kib="$min_kib"
  avail_kib="$(df -Pk "$STATE_DIR" | awk 'NR==2 {print $4}')"
  [[ "$avail_kib" =~ ^[0-9]+$ ]] || return 1
  [ "$avail_kib" -ge "$need_kib" ] || return 1
}

# Resolve or resume the single per-pool move file BEFORE changing anything.
init_or_resume_move() {
  if [ "$ACTION" = "restore" ] && [ -n "${TARGET_IMAGE:-}" ]; then
    echo "::error title=Invalid restore input::Do not pass an image tag for restore; restore always uses the saved backup and old image." >&2
    exit 2
  fi
  if [ "$ACTION" != "restore" ] && [ -z "${TARGET_IMAGE:-}" ]; then
    echo "::error title=Missing image::TARGET_IMAGE is required for ${ACTION}." >&2
    exit 2
  fi

  if [ -f "$MOVE_FILE" ]; then
    # shellcheck disable=SC1090
    . "$MOVE_FILE"
    if [ "$ACTION" = "$MOVE_ACTION" ]; then
      if [ "$ACTION" != "restore" ] && [ "$TARGET_IMAGE" != "$NEW_IMAGE" ]; then
        fail_closed "move_conflict" "An unfinished ${MOVE_ACTION} for ${POOL} targets a different image (${NEW_IMAGE}). Re-run with that tag or run restore."
      fi
      echo ">>> [${POOL}] Resuming unfinished ${MOVE_ACTION} from step '${LAST_STEP}'"
      if step_done "closed"; then POOL_CLOSED=1; CLOSED_AT_S=$SECONDS; fi
    elif [ "$ACTION" = "restore" ]; then
      [ -n "${BACKUP_FILE:-}" ] && [ -n "${BACKUP_SHA256:-}" ] && [ -n "${OLD_IMAGE:-}" ] \
        || fail_closed "restore_no_backup" "Unfinished move for ${POOL} has no checked backup yet; cannot restore. Re-run ${MOVE_ACTION} or reset_empty."
      echo ">>> [${POOL}] Switching unfinished ${MOVE_ACTION} to restore of saved backup and old image"
      MOVE_ACTION="restore"
      NEW_IMAGE="$OLD_IMAGE"
      NEW_RESUME="${OLD_RESUME:-false}"
      if step_done "closed"; then POOL_CLOSED=1; CLOSED_AT_S=$SECONDS; fi
      if step_done "backed_up"; then LAST_STEP="backed_up"; else LAST_STEP="init"; fi
      write_move_file
    else
      fail_closed "move_conflict" "Pool ${POOL} has an unfinished '${MOVE_ACTION}' move. Re-run '${MOVE_ACTION}' to finish it, or run 'restore'."
    fi
    return 0
  fi

  # Starting a brand-new move.
  if [ "$ACTION" = "restore" ]; then
    [ -f "$LAST_BACKUP_FILE" ] \
      || fail_closed "restore_no_backup" "No saved backup metadata found for ${POOL}. Cannot restore."
    # shellcheck disable=SC1090
    . "$LAST_BACKUP_FILE"
    [ -n "${BACKUP_FILE:-}" ] && [ -n "${BACKUP_SHA256:-}" ] && [ -n "${OLD_IMAGE:-}" ] \
      || fail_closed "restore_no_backup" "Saved backup metadata for ${POOL} is incomplete."
    MOVE_ACTION="restore"
    NEW_IMAGE="$OLD_IMAGE"
    OLD_RESUME="${OLD_RESUME:-false}"
    NEW_RESUME="$OLD_RESUME"
    LAST_STEP="init"
  else
    MOVE_ACTION="$ACTION"
    OLD_IMAGE="$(current_pool_image)"
    [ -n "$OLD_IMAGE" ] || fail_closed "preflight_env" "Could not read current image for ${POOL} from ${ENV_FILE}."
    NEW_IMAGE="$TARGET_IMAGE"
    OLD_RESUME="$(get_env_kv "$RESUME_VAR")"
    [ -n "$OLD_RESUME" ] || OLD_RESUME="false"
    if [ "$ACTION" = "upgrade" ]; then NEW_RESUME="true"; else NEW_RESUME="$OLD_RESUME"; fi
    BACKUP_FILE=""
    BACKUP_SHA256=""
    LAST_STEP="init"
  fi
}

preflight_before_close() {
  echo ">>> [${POOL}] Preflight before closing (image, settings, disk, DB, gateway)"
  docker image inspect "$NEW_IMAGE" >/dev/null 2>>"$DETAIL_LOG" \
    || fail_closed "preflight_image" "Target image ${NEW_IMAGE} is not present on the host; pull it and retry."
  "${DC[@]}" config -q >/dev/null 2>>"$DETAIL_LOG" \
    || fail_closed "preflight_config" "Docker Compose config check failed; verify .env and retry."
  local cid
  cid="$(db_cid)" || fail_closed "preflight_db" "Database container ${DB_SVC} is not running."
  docker exec "$cid" pg_isready -h 127.0.0.1 -U elsa -d postgres >/dev/null 2>>"$DETAIL_LOG" \
    || fail_closed "preflight_db" "Database ${DB_SVC} is not ready."

  if ! step_done "backed_up"; then
    if [ "$MOVE_ACTION" = "restore" ]; then
      verify_backup_archive "$cid" "$BACKUP_FILE" "$BACKUP_SHA256" \
        || fail_closed "preflight_backup" "Saved backup failed checksum or archive verification; refusing restore."
    else
      check_backup_space "$cid" \
        || fail_closed "preflight_disk" "Not enough free disk space for backup (need at least 3x DB size and >= ${MIN_FREE_MIB} MiB)."
    fi
  fi

  if [ ! -f "$CELLS_FILE" ] || ! step_done "closed"; then
    save_registrations \
      || fail_closed "preflight_gateway" "Could not read both ${POOL} cell registrations from gateway."
  fi

  # Write the move file BEFORE changing anything on the host or gateway.
  write_move_file
}

assert_pool_stopped() {
  local svc cid info st running img
  for svc in "$CELL1" "$CELL2"; do
    cid="$("${DC[@]}" ps -aq "$svc" 2>>"$DETAIL_LOG" | head -n1)"
    [ -n "$cid" ] || continue
    info="$(docker inspect --format '{{.State.Status}} {{.State.Running}} {{.Config.Image}}' "$cid" 2>>"$DETAIL_LOG")" \
      || fail_closed "verify_stopped" "Could not inspect ${svc} after stop."
    read -r st running img <<<"$info"
    if [ "$running" = "true" ] || [ "$st" = "running" ] || [ "$st" = "restarting" ] || [ "$st" = "paused" ]; then
      fail_closed "still_running" "${svc} is still running (${img:-unknown}); refusing to start new cells next to an old cell."
    fi
  done
}

stop_pool_cleanly() {
  echo ">>> [${POOL}] Stopping ${CELL1} and ${CELL2} cleanly (-t ${STOP_TIMEOUT})"
  local since_ts=$(( $(date +%s) - 1 ))
  "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" >>"$DETAIL_LOG" 2>&1 \
    || fail_closed "stop_cells" "Failed stopping ${POOL} cells. Inspect host Docker daemon and retry."
  local studio_cids
  studio_cids="$(docker ps -q --filter "name=studio-${POOL}" 2>>"$DETAIL_LOG" || true)"
  if [ -n "$studio_cids" ]; then
    "${DC[@]}" stop -t 30 "studio-${POOL}" "cloudflared-studio-${POOL}" >>"$DETAIL_LOG" 2>&1 || true
  fi

  assert_pool_stopped
  local svc cid info st exit_code oom until_ts ev
  until_ts=$(( $(date +%s) + 1 ))
  for svc in "$CELL1" "$CELL2"; do
    cid="$("${DC[@]}" ps -aq "$svc" 2>>"$DETAIL_LOG" | head -n1)"
    [ -n "$cid" ] || continue
    info="$(docker inspect --format '{{.State.Status}} {{.State.ExitCode}} {{.State.OOMKilled}}' "$cid" 2>>"$DETAIL_LOG")" \
      || fail_closed "stop_inspect" "Could not inspect ${svc} exit state."
    read -r st exit_code oom <<<"$info"
    ev="$(docker events --since "$since_ts" --until "$until_ts" --filter "type=container" --filter "container=$cid" \
      --format '{{.Action}} {{index .Actor.Attributes "signal"}}' 2>>"$DETAIL_LOG" || true)"
    if [ "$st" != "exited" ] || [ "$exit_code" != "0" ] || [ "$oom" != "false" ] || grep -qE '^kill 9$|^oom ' <<<"$ev"; then
      if [ "$ACCEPT_UNCLEAN_STOP" = "1" ]; then
        echo "::warning title=Unclean cell stop accepted::${svc} stopped with status=${st} exit=${exit_code} oom=${oom}; continuing because accept_unclean_stop was set."
      else
        fail_closed "unclean_stop" "${svc} did not stop cleanly (status=${st}, exit=${exit_code}, oom=${oom}). Re-run with pool_upgrade_accept_unclean_stop=true to continue, or run restore."
      fi
    else
      echo "${svc}: stopped cleanly"
    fi
  done
  set_step "stopped"
}

backup_pool_db() {
  local cid ts dump sha
  cid="$(db_cid)" || fail_closed "backup" "Database container ${DB_SVC} is not running."
  ts="$(date -u +%Y%m%dT%H%M%SZ)"
  dump="${STATE_DIR}/elsa-${POOL}-${ts}.pgdump.gz"

  echo ">>> [${POOL}] Backing up ${DB_SVC} while pool is stopped and verifying full archive"
  docker exec "$cid" pg_dump -U elsa -d elsa -Fc -Z0 2>>"$DETAIL_LOG" | gzip -6 > "$dump" 2>>"$DETAIL_LOG" \
    || { rm -f "$dump"; fail_closed "backup" "Database backup failed; database was not modified. Retry ${ACTION}."; }
  chmod 600 "$dump"
  sha="$(sha256sum "$dump" | cut -d' ' -f1)" || { rm -f "$dump"; fail_closed "backup" "Could not compute backup checksum."; }
  printf '%s  %s\n' "$sha" "$dump" > "${dump}.sha256" && chmod 600 "${dump}.sha256"

  verify_backup_archive "$cid" "$dump" "$sha" \
    || { rm -f "$dump" "${dump}.sha256"; fail_closed "backup_verify" "Backup verification failed; database was not modified. Retry ${ACTION}."; }

  BACKUP_FILE="$dump"
  BACKUP_SHA256="$sha"
  set_step "backed_up"
  echo ">>> [${POOL}] Backup verified"
}

recreate_db_from_state() {
  local cid
  cid="$(db_cid)" || fail_closed "db_recreate" "Database container ${DB_SVC} is not running."
  verify_backup_archive "$cid" "$BACKUP_FILE" "$BACKUP_SHA256" \
    || fail_closed "db_recreate" "Refusing to drop database 'elsa' without a verified backup in the move file."

  echo ">>> [${POOL}] Recreating database 'elsa' (${MOVE_ACTION})"
  run_psql "$cid" postgres <<'SQL' || fail_closed "db_recreate" "Failed dropping/creating database 'elsa'. Re-run ${ACTION}."
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'elsa' AND pid <> pg_backend_pid();
DROP DATABASE IF EXISTS elsa;
CREATE DATABASE elsa OWNER elsa;
SQL

  if [ "$MOVE_ACTION" = "restore" ]; then
    echo ">>> [${POOL}] Loading verified backup into 'elsa'"
    # shellcheck disable=SC2016
    gunzip -c "$BACKUP_FILE" 2>>"$DETAIL_LOG" | docker exec -i "$cid" sh -c 'exec pg_restore -U "$POSTGRES_USER" -d elsa --no-owner --exit-on-error' >/dev/null 2>>"$DETAIL_LOG" \
      || fail_closed "restore_load" "Failed loading backup into 'elsa'. Re-run restore with the same backup."
  fi
  set_step "db_ready"
}

wait_cell_ready() {
  local svc="$1" deadline=$(( SECONDS + WAIT_TIMEOUT )) body=""
  while [ "$SECONDS" -lt "$deadline" ]; do
    if body="$("${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -sS --max-time 5 \
        http://localhost:8080/internal/brain/v1/health </dev/null 2>>"$DETAIL_LOG")" \
       && printf '%s' "$body" | python3 -c 'import json,sys; h=json.load(sys.stdin); assert h.get("ready") is True and h.get("ambiguous_runs",0)==0' 2>/dev/null; then
      echo "${svc}: healthy"
      return 0
    fi
    sleep 2
  done
  return 1
}

start_and_check_pool() {
  assert_pool_stopped
  echo ">>> [${POOL}] Starting ${CELL1} and ${CELL2} together"
  "${DC[@]}" up -d --wait --wait-timeout "$WAIT_TIMEOUT" "$CELL1" "$CELL2" </dev/null >>"$DETAIL_LOG" 2>&1 \
    || fail_closed "start_cells" "New cells did not start healthy. Run restore (no image tag needed) or reset_empty."

  local p1 p2 rc1=0 rc2=0
  wait_cell_ready "$CELL1" & p1=$!
  wait_cell_ready "$CELL2" & p2=$!
  wait "$p1" || rc1=$?
  wait "$p2" || rc2=$?
  if [ "$rc1" -ne 0 ] || [ "$rc2" -ne 0 ]; then
    fail_closed "health_check" "One or both ${POOL} cells failed health checks. Pool remains closed; run restore or reset_empty."
  fi
  set_step "started"

  # Stuck runs: report ONLY none|some|unknown (no counts, no IDs) and STILL reopen
  # because clients can only recover runs once the pool is open.
  if [ -f "$STUCK_RUNS_SCRIPT" ]; then
    local stuck_out stuck_line
    if [ -n "${COMPOSE_PROJECT:-}" ]; then
      stuck_out="$(COMPOSE_PROJECT_NAME="$COMPOSE_PROJECT" bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>>"$DETAIL_LOG")" || true
    else
      stuck_out="$(bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>>"$DETAIL_LOG")" || true
    fi
    stuck_line="$(grep -m1 -E "^stuck runs: ${POOL} (none|some|unknown)$" <<<"$stuck_out" || echo "stuck runs: ${POOL} unknown")"
    printf '%s\n' "$stuck_line"
  fi
}

reopen_pool() {
  echo ">>> [${POOL}] Reopening pool in gateway"
  local failed=0 payload
  while IFS= read -r payload; do
    [ -n "$payload" ] || continue
    if ! admin_req POST /v1/admin/cells/register "$payload" >/dev/null; then
      failed=1; break
    fi
  done < <(python3 -c 'import json,sys; [print(json.dumps(c)) for c in json.load(open(sys.argv[1]))]' "$CELLS_FILE")

  if [ "$failed" -eq 0 ] && ! verify_pool_status "active"; then
    failed=1
  fi
  if [ "$failed" -ne 0 ]; then
    # Never leave the pool half-open: close both cells again.
    for c in "$CELL1" "$CELL2"; do
      admin_req POST /v1/admin/cells/offline "{\"cell_id\":\"${c}\"}" >/dev/null || true
    done
    fail_closed "reopen" "Reopening ${POOL} failed or readback did not match; closed both cells again. Re-run ${ACTION}."
  fi

  local closed_s=$(( SECONDS - CLOSED_AT_S ))
  POOL_CLOSED=0
  echo ">>> [${POOL}] pool closed duration: ${closed_s}s"
  if [ "$closed_s" -gt "$CLOSED_WARN_SECONDS" ]; then
    echo "::warning title=Pool ${POOL} closed duration::Pool ${POOL} was closed for ${closed_s}s (threshold ${CLOSED_WARN_SECONDS}s)."
  fi
}

prune_old_backups() {
  # Keep the 2 newest backups for this pool; never remove the active move's backup.
  local files=() kept=0 f
  while IFS= read -r f; do
    [ -n "$f" ] && files+=("$f")
  done < <(ls -1t "${STATE_DIR}/elsa-${POOL}-"*.pgdump.gz 2>/dev/null || true)
  for f in "${files[@]+"${files[@]}"}"; do
    if [ "$f" = "$BACKUP_FILE" ] || [ "$kept" -lt 2 ]; then
      kept=$((kept + 1))
    else
      rm -f "$f" "${f}.sha256"
    fi
  done
}

finish_move() {
  local tag="${NEW_IMAGE##*:}"
  local pin_content last_content
  pin_content="$(printf 'PIN_IMAGE=%q\nPIN_TAG=%q\nPIN_RESUME=%q\n' "$NEW_IMAGE" "$tag" "$NEW_RESUME")"
  atomic_write "$PIN_FILE" "$pin_content" || fail_closed "write_pin" "Pool reopened, but writing pin file failed."
  last_content="$(printf 'OLD_IMAGE=%q\nOLD_RESUME=%q\nBACKUP_FILE=%q\nBACKUP_SHA256=%q\n' "$OLD_IMAGE" "$OLD_RESUME" "$BACKUP_FILE" "$BACKUP_SHA256")"
  atomic_write "$LAST_BACKUP_FILE" "$last_content" || true
  rm -f "$MOVE_FILE"
  prune_old_backups
  printf 'POOL_MOVE_DONE action=%s pool=%s tag=%s\n' "$MOVE_ACTION" "$POOL" "$tag"
}

init_or_resume_move
preflight_before_close

step_done "closed"  || close_pool_direct
step_done "stopped" || stop_pool_cleanly

if [ "$MOVE_ACTION" != "restore" ]; then
  step_done "backed_up" || backup_pool_db
else
  step_done "backed_up" || set_step "backed_up"
fi

if [ "$MOVE_ACTION" = "restore" ] || [ "$MOVE_ACTION" = "reset_empty" ]; then
  step_done "db_ready" || recreate_db_from_state
else
  step_done "db_ready" || set_step "db_ready"
fi

if ! step_done "env_updated"; then
  assert_pool_stopped
  set_pool_image "$NEW_IMAGE" || fail_closed "update_env" "Could not update pool image in .env."
  set_env_kv "$RESUME_VAR" "$NEW_RESUME" || fail_closed "update_env" "Could not update ${RESUME_VAR} in .env."
  set_step "env_updated"
fi

step_done "started" || start_and_check_pool
reopen_pool
finish_move
