#!/usr/bin/env bash
# Whole-pool move, backup restore, or empty-state reset for one Elsa cell pool; start_again starts a pool
# without running cells on the image it last ran.
# Every start runs steps 1-8 from the top; every step is safe to repeat.
# Only PHASE=reopening skips backup/DB (and skips close/stop unless target image changed).
# Usage: printf '%s' "$ADMIN_TOKEN" | OP_ID=<id> upgrade-cell-pool.sh \
#          <upgrade|restore|reset_empty|start_again> <compose_file> [--profile <p>]... -- <pool>
set -euo pipefail
umask 077

usage() { echo "usage: upgrade-cell-pool.sh <upgrade|restore|reset_empty|start_again> <compose_file> [--profile <p>]... -- <pool>" >&2; exit 2; }
[ "$#" -ge 4 ] || usage
ACTION="$1"; shift; [[ "$ACTION" =~ ^(upgrade|restore|reset_empty|start_again)$ ]] || usage
COMPOSE_FILE="$1"; shift; [ -f "$COMPOSE_FILE" ] || { echo "compose file not found: $COMPOSE_FILE" >&2; exit 2; }
COMPOSE_DIR="$(cd -P "$(dirname "$COMPOSE_FILE")" && pwd -P)"; ENV_FILE="${COMPOSE_DIR}/.env"

PROFILES=()
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do PROFILES+=("$1"); shift; done
if [ "$#" -ne 2 ] || [ "$1" != "--" ]; then usage; fi
POOL="$2"; [[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "invalid pool: $POOL" >&2; exit 2; }
POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$POOL")"
if [ "$POOL" = desktop ]; then OTHER_POOL="saas"; else OTHER_POOL="desktop"; fi

: "${OP_ID:?OP_ID is required}"; [[ "$OP_ID" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "invalid OP_ID" >&2; exit 2; }
IN_OP_ID="$OP_ID"
IS_FRESH_ATTEMPT=0; if [ "${RUN_ATTEMPT:-}" = "1" ]; then IS_FRESH_ATTEMPT=1; fi

# Clean up per-run staging dir (if invoked from one) on exit without touching shared files.
STAGE_DIR="${STAGE_DIR:-}"
cleanup_stage() { if [ -n "$STAGE_DIR" ] && [[ "$STAGE_DIR" == */.stage-* ]]; then rm -rf "$STAGE_DIR"; fi; }
CAN_GO_BACK=0 IN_GO_BACK=0 IN_FINAL_REPORT=0 trial_dump="" LOCK_TAKEN=0 STATE_REPORTED=0 LAST_NEXT_ACTION="" WENT_BACK_OK=0 GO_BACK_UNCONFIRMED=0 STOP_STARTED=0 STOP_BEFORE=0 CELL_START_TRIED=0 stop_pid=""
# However the script ends (an unforeseen error, a signal, a lost connection): a pool this
# move closed and has not changed yet is opened again on its old cells.
# Signals and the normal end run the same function: a second signal that comes before the first
# line has taken effect runs it as well, and ends the script itself.
finish() {
  local rc="$1"
  GROUP_END=""
  trap '' PIPE HUP TERM INT; trap - EXIT
  if [ "$CAN_GO_BACK" = "1" ]; then try_go_back || true; fi
  if [ "$rc" -ne 0 ] && [ "${LOCK_TAKEN:-0}" = "1" ] && [ "${STATE_REPORTED:-0}" = "0" ]; then
    if [ "${WENT_BACK_OK:-0}" != "1" ] && [ "${POOL_STATE:-unknown}" != "reopened" ] && [ "${GO_BACK_FAILED:-0}" != "1" ]; then
      detect_pool_state || true
    fi
    report_final_state "${LAST_NEXT_ACTION:-}"
  fi
  if [ -n "$trial_dump" ]; then rm -f "$trial_dump"; fi
  cleanup_stage
  exit "$rc"
}
trap 'finish $?' EXIT

# Read admin token from stdin (or ADMIN_TOKEN_FD) into memory; never write to disk.
ADMIN_TOKEN_FD="${ADMIN_TOKEN_FD:-0}"
[[ "$ADMIN_TOKEN_FD" =~ ^[0-9]+$ ]] || { echo "invalid ADMIN_TOKEN_FD" >&2; exit 2; }
ADMIN_TOKEN=""
IFS= read -r -d '' ADMIN_TOKEN <&"$ADMIN_TOKEN_FD" || true
ADMIN_TOKEN="${ADMIN_TOKEN//$'\r'/}"; ADMIN_TOKEN="${ADMIN_TOKEN//$'\n'/}"
if [ "$ADMIN_TOKEN_FD" = "0" ]; then exec </dev/null; else exec {ADMIN_TOKEN_FD}<&-; fi
[ -n "$ADMIN_TOKEN" ] || { echo "::error::Admin token was not provided on fd ${ADMIN_TOKEN_FD}." >&2; exit 1; }

GATEWAY_URL="${GATEWAY_URL:-http://127.0.0.1:8080}"; STATE_DIR="${STATE_DIR:-${COMPOSE_DIR}/.upgrade-state}"
ACCEPT_UNCLEAN_STOP="${ACCEPT_UNCLEAN_STOP:-0}"; ACCEPT_UNEXPECTED_RUNS="${ACCEPT_UNEXPECTED_RUNS:-0}"
MIN_FREE_MIB="${MIN_FREE_MIB:-512}"; CLOSED_WARN_SECONDS="${CLOSED_WARN_SECONDS:-90}"
STOP_TIMEOUT="${STOP_TIMEOUT:-60}"; WAIT_TIMEOUT="${WAIT_TIMEOUT:-240}"; DRAIN_WAIT="${DRAIN_WAIT:-10}"; DUMP_TIMEOUT="${DUMP_TIMEOUT:-300}"
CLOSE_RETRY_WAIT="${CLOSE_RETRY_WAIT:-1}"
SCRIPT_DIR="$(cd -P "$(dirname "$0")" && pwd -P)"
STUCK_RUNS_SCRIPT="${STUCK_RUNS_SCRIPT:-${COMPOSE_DIR}/stuck-runs.sh}"
UNEXPECTED_RUNS_SCRIPT="${UNEXPECTED_RUNS_SCRIPT:-${COMPOSE_DIR}/unexpected-runs.sh}"
PAUSED_RUNS_SCRIPT="${SCRIPT_DIR}/paused-runs.sh"

# Validate numeric limits before any arithmetic or timeout invocation (`timeout 0` means no limit).
require_pos_int() {
  local name="$1" val="$2"
  if ! [[ "$val" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::Invalid ${name}='${val}'; must be a positive integer (>= 1)." >&2
    exit 2
  fi
}
require_nonneg_int() {
  local name="$1" val="$2"
  if ! [[ "$val" =~ ^[0-9]+$ ]]; then
    echo "::error::Invalid ${name}='${val}'; must be a non-negative integer (>= 0)." >&2
    exit 2
  fi
}
CMD_TIMEOUT="${CMD_TIMEOUT:-30}"
MANIFEST_TRY_TIMEOUT="${MANIFEST_TRY_TIMEOUT:-30}"
MANIFEST_TIMEOUT="${MANIFEST_TIMEOUT:-120}"
MANIFEST_RETRY_INTERVAL="${MANIFEST_RETRY_INTERVAL:-3}"
GO_BACK_LIST_WAIT="${GO_BACK_LIST_WAIT:-30}"
STUCK_AFTER="${STUCK_AFTER:-60}"
PULL_TIMEOUT="${PULL_TIMEOUT:-900}"
require_pos_int MIN_FREE_MIB "$MIN_FREE_MIB"
require_pos_int STOP_TIMEOUT "$STOP_TIMEOUT"
require_pos_int WAIT_TIMEOUT "$WAIT_TIMEOUT"
require_pos_int DUMP_TIMEOUT "$DUMP_TIMEOUT"
require_pos_int CMD_TIMEOUT "$CMD_TIMEOUT"
require_pos_int MANIFEST_TRY_TIMEOUT "$MANIFEST_TRY_TIMEOUT"
require_pos_int MANIFEST_TIMEOUT "$MANIFEST_TIMEOUT"
require_pos_int MANIFEST_RETRY_INTERVAL "$MANIFEST_RETRY_INTERVAL"
require_pos_int PULL_TIMEOUT "$PULL_TIMEOUT"
require_nonneg_int DRAIN_WAIT "$DRAIN_WAIT"
require_nonneg_int CLOSE_RETRY_WAIT "$CLOSE_RETRY_WAIT"
require_nonneg_int CLOSED_WARN_SECONDS "$CLOSED_WARN_SECONDS"
require_pos_int GO_BACK_LIST_WAIT "$GO_BACK_LIST_WAIT"
require_pos_int STUCK_AFTER "$STUCK_AFTER"

# Bounded call helper: ends with SIGTERM after <secs> and SIGKILL 10s later.
# Commands that change cells, images, dumps, gateway registrations, state files or the
# database pass --keep-lock to keep FD 9; read-only queries close FD 9.
STOP_LIMIT="${STOP_LIMIT:-$((STOP_TIMEOUT + 60))}"
UP_LIMIT="${UP_LIMIT:-$((WAIT_TIMEOUT + 60))}"
DUMP_LIMIT="${DUMP_LIMIT:-$((DUMP_TIMEOUT + 30))}"
PULL_LIMIT="${PULL_LIMIT:-$PULL_TIMEOUT}"
DB_PULL_LIMIT=300
require_pos_int STOP_LIMIT "$STOP_LIMIT"
require_pos_int UP_LIMIT "$UP_LIMIT"
require_pos_int DUMP_LIMIT "$DUMP_LIMIT"
require_pos_int PULL_LIMIT "$PULL_LIMIT"

RUN_START_SECONDS=$SECONDS
KILL_GRACE=10
RUN_DEADLINE_SECONDS="${RUN_DEADLINE_SECONDS:-11470}"

# Time budget of a fresh upgrade that goes back right before its first new cell starts, with every call
# running into its limit (+10s timeout -k grace). Calls that follow each other for one purpose share one
# limit (GROUP_TIMEOUT). Counted are the calls that go through run_bounded, not local ones like grep or mv:
# they and the rounding to whole seconds have what is left below RUN_DEADLINE_SECONDS. Other ways through
# the script are not added up here; on every way run_bounded gives a call no more than what is left, except
# to the final report (below).
# Defaults: B_CMD=40s, B_GROUP=70s, B_MANIFEST=165s (120s budget + 30s per-try + 5s exec margin + 10s grace),
#   B_STOP=130s, B_UP=310s, B_DUMP=340s, B_PULL=910s,
#   B_SESSIONS=564s (4 address lookups + 5 tries x 2 psql + 4s), B_DUMP_OP=1360s (dump + sha + verify sha + restore -f /dev/null),
#   B_UNEXP=70s, FINAL_REPORT_BUDGET=400s (2 pool + 6 cells + 2 move file = 10*B_CMD),
#   B_LIST=230s, GO_BACK_BUDGET=3338s (55.6m), CLOSE_TO_END_BUDGET=7036s (117.3m),
#   TOTAL_WORST_CASE_BUDGET=11381s (189.7m) <= RUN_DEADLINE_SECONDS=11470s (191.2m).
# The final report is the one exception: it always gets its own time, so that a move that ran out of time still says
# what state it left. At most that is RUN_DEADLINE_SECONDS + FINAL_REPORT_BUDGET = 11870s (197.8m) < 203m job timeout.
B_CMD=$((CMD_TIMEOUT + KILL_GRACE))
GROUP_TIMEOUT="${GROUP_TIMEOUT:-60}"
B_GROUP=$((GROUP_TIMEOUT + KILL_GRACE))
B_MANIFEST=$((MANIFEST_TIMEOUT + MANIFEST_TRY_TIMEOUT + 5 + KILL_GRACE))
B_STOP=$((STOP_LIMIT + KILL_GRACE))
B_UP=$((UP_LIMIT + KILL_GRACE))
B_DUMP=$((DUMP_LIMIT + KILL_GRACE))
B_PULL=$((PULL_LIMIT + KILL_GRACE))
B_SESSIONS=$((14 * B_CMD + 4))
B_DUMP_OP=$((4 * B_DUMP))
B_UNEXP=$((2 * CMD_TIMEOUT + KILL_GRACE))
# Final report: detect_pool_state (2*B_CMD) + detect_cells_state (6*B_CMD) + MOVE_FILE disk read (2*B_CMD).
FINAL_REPORT_BUDGET=$((10 * B_CMD))
# old_cells_hold_current_list: its reads end with GO_BACK_LIST_WAIT, but one that has begun may take the
# same time again; + database container lookup + up to 3 move file writes.
B_LIST=$((2 * GO_BACK_LIST_WAIT + KILL_GRACE + 4 * B_CMD))
# Go-back worst case: re-stop (B_STOP) + confirm stopped (B_GROUP) + start times (B_GROUP) +
#   do they answer (STUCK_AFTER + KILL_GRACE) + are the cells stopped (B_GROUP) + is the pool closed (2*B_CMD) and if not close_pool (8*B_CMD + 4) + container checks (B_GROUP) +
#   image/tag checks (4*B_CMD) + database volume before and after the start (2*B_GROUP) + settings and move file writes (3*B_CMD) + up (B_UP) + parallel wait_cell_ready
#   (WAIT_TIMEOUT + B_GROUP) + flow list (B_LIST) + open_pool (5*B_CMD) + check_cell_live x2 (2*B_GROUP) +
#   Studio start (B_CMD) + fallback close_pool (8*B_CMD + 4) + pool state (2*B_CMD) + FINAL_REPORT_BUDGET.
#   Stopping the cells again because their database is on other data takes the place of everything after the start.
GO_BACK_BUDGET=$(( STUCK_AFTER + KILL_GRACE + B_STOP + B_UP + WAIT_TIMEOUT + 33 * B_CMD + 9 * B_GROUP + B_LIST + FINAL_REPORT_BUDGET + 8 ))
# Close-to-end (upgrade): foreign sessions (B_GROUP) + saved flow list, Studio lookup and write_move (3*B_CMD) +
#   close_pool (8*B_CMD+4) + write_move (B_CMD) + drain (B_CMD+DRAIN_WAIT) + stop + studio_stop (2*B_STOP) +
#   Studio stopped (B_CMD) + first assert_stopped (B_GROUP) + unclean (4*B_CMD) + clear_sessions (B_SESSIONS) + open runs (B_CMD) +
#   check_space (B_GROUP) + real dump (B_DUMP_OP) + write_move (B_CMD) + second assert_stopped (B_GROUP) +
#   post-stop checks (5*B_CMD + B_UNEXP) + database volume (B_GROUP) + settings/move writes (2*B_CMD) + GO_BACK_BUDGET.
CLOSE_TO_END_BUDGET=$(( 27 * B_CMD + 5 * B_GROUP + DRAIN_WAIT + 4 + 2 * B_STOP + B_SESSIONS + B_DUMP_OP + B_UNEXP + GO_BACK_BUDGET ))
# Pre-close: done file reads (4*B_CMD) + foreign sessions (B_GROUP) + stage (B_GROUP) + is the tag in use (B_GROUP) + pull (B_PULL) +
#   image, container and settings checks (13*B_CMD + B_GROUP) + flow health/index reads (6*B_CMD) +
#   4 manifest reads with one shared limit (B_MANIFEST) + open runs (B_CMD) + way back and check_space (B_CMD + B_GROUP) +
#   trial dump (B_DUMP_OP) + stuck/unexpected (B_CMD + B_UNEXP) + gateway and check_space (2*B_CMD + B_GROUP) +
#   live checks of the other pool's cells (4*B_CMD) + the database's image and volume (2*B_GROUP).
# A move that has begun may have to pull the database's image (DB_PULL_LIMIT + KILL_GRACE + 3*B_CMD), to close the pool and
#   stop the cells (8*B_CMD + 4 + B_STOP + 2*B_GROUP) and to start the database, with its volume looked at before and after (B_UP + 5*B_CMD + 2*B_GROUP), too: 1674s. It makes no trial
#   dump (B_DUMP_OP = 1360s), and going back after that finds both cells stopped, so it doesn't ask, close and stop once more
#   (STUCK_AFTER + KILL_GRACE + 8*B_CMD + 4 + B_STOP + B_GROUP = 594s): it stays below this sum.
# shellcheck disable=SC2034
TOTAL_WORST_CASE_BUDGET=$(( 32 * B_CMD + 8 * B_GROUP + B_MANIFEST + B_PULL + B_DUMP_OP + B_UNEXP + CLOSE_TO_END_BUDGET ))

# A function that makes several calls for one purpose sets this (local) to when all of them have to be done.
GROUP_END=""
# Cap a step's timeout by the remaining run budget and the limit it shares with others, keeping GO_BACK_BUDGET reserved while armed.
cap_secs() {
  local want="$1" reserve=0 rem
  if [ "${CAN_GO_BACK:-0}" = "1" ] && [ "${IN_GO_BACK:-0}" = "0" ]; then
    reserve="$GO_BACK_BUDGET"
  fi
  rem=$(( RUN_DEADLINE_SECONDS - (SECONDS - RUN_START_SECONDS) - reserve - KILL_GRACE ))
  if [ "${IN_FINAL_REPORT:-0}" = "1" ]; then rem=$(( REPORT_END - SECONDS - KILL_GRACE )); fi
  if [ -n "${GROUP_END:-}" ] && [ $(( GROUP_END - SECONDS )) -lt "$rem" ]; then rem=$(( GROUP_END - SECONDS )); fi
  if [ "$rem" -lt 1 ]; then return 1; fi
  if [ "$want" -gt "$rem" ]; then echo "$rem"; else echo "$want"; fi
}

run_bounded() {
  local keep_lock=0 do_exec=0 secs eff
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --keep-lock) keep_lock=1; shift ;;
      --exec) do_exec=1; shift ;;
      *) break ;;
    esac
  done
  secs="$1"; shift
  eff="$secs"
  if [ "${LOCK_TAKEN:-0}" = "1" ]; then
    eff="$(cap_secs "$secs")" || return 124
  fi
  if ! [[ "$eff" =~ ^[1-9][0-9]*$ ]]; then return 124; fi
  if [ "$keep_lock" -eq 1 ]; then
    if [ "$do_exec" -eq 1 ]; then exec timeout -k 10 "$eff" "$@"; else timeout -k 10 "$eff" "$@"; fi
  else
    if [ "$do_exec" -eq 1 ]; then exec timeout -k 10 "$eff" "$@" 9>&-; else timeout -k 10 "$eff" "$@" 9>&-; fi
  fi
}
require_pos_int RUN_DEADLINE_SECONDS "$RUN_DEADLINE_SECONDS"
require_pos_int GROUP_TIMEOUT "$GROUP_TIMEOUT"

# Test kill hooks are forbidden in the production deployment or state directories.
# Resolve both raw and physical paths (symlinks, relative paths, ..) before checking.
resolve_physical_path() {
  run_bounded "$CMD_TIMEOUT" python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1" 2>/dev/null || printf '%s' "$1"
}
is_prod_path() {
  local raw="$1" phys
  phys="$(resolve_physical_path "$raw")"
  case "$raw" in /opt/tamma-brain|/opt/tamma-brain/*) return 0 ;; esac
  case "$phys" in /opt/tamma-brain|/opt/tamma-brain/*) return 0 ;; esac
  return 1
}
if [ -n "${TEST_KILL_AT:-}" ] || [ -n "${TEST_KILL_MARKER:-}" ]; then
  if is_prod_path "$COMPOSE_DIR" || is_prod_path "$STATE_DIR"; then
    echo "::error::TEST_KILL_AT and TEST_KILL_MARKER are forbidden in the production deployment directory." >&2
    exit 2
  fi
fi

# Rehearsals prove with seeded runs that a move keeps them. In production a move with an open run never goes on.
if [ -n "${TEST_ALLOW_OPEN_RUNS:-}" ] && { is_prod_path "$COMPOSE_DIR" || is_prod_path "$STATE_DIR"; }; then
  echo "::error::TEST_ALLOW_OPEN_RUNS is forbidden in the production deployment directory." >&2
  exit 2
fi

mkdir -p "$STATE_DIR" && chmod 700 "$STATE_DIR"
LOCK_FILE="${STATE_DIR}/deploy.lock"; MOVE_FILE="${STATE_DIR}/move-${POOL}.env"
DONE_FILE="${STATE_DIR}/done-${POOL}.env"; PIN_FILE="${STATE_DIR}/pin-${POOL}.env"
CELLS_FILE="${STATE_DIR}/cells-${POOL}.json"; POOL_ENV_FILE="${COMPOSE_DIR}/pool-${POOL}.env"
DETAIL_LOG="${STATE_DIR}/detail-${POOL}.log"; : >> "$DETAIL_LOG" && chmod 600 "$DETAIL_LOG"

# Compose takes a variable from the environment before the one in .env: the image must come from .env.
unset TAMMA_ELSA_DESKTOP_IMAGE TAMMA_ELSA_SAAS_IMAGE TAMMA_ELSA_SERVER_IMAGE COMPOSE_ENV_FILES COMPOSE_DISABLE_ENV_FILE
# A further compose file could give one cell another image: only rehearsals and tests use them.
refuse_extra_compose_files() {
  if [ -n "${EXTRA_COMPOSE_FILES:-}" ] && is_prod_path "$COMPOSE_DIR"; then
    echo "::error::EXTRA_COMPOSE_FILES is not allowed in production; nothing was changed." >&2; exit 2
  fi
}
refuse_extra_compose_files
DC=(docker compose)
if [ -n "${COMPOSE_PROJECT:-}" ]; then DC+=(-p "$COMPOSE_PROJECT"); fi
DC+=(-f "$COMPOSE_FILE")
if [ -n "${EXTRA_COMPOSE_FILES:-}" ]; then
  IFS=':' read -r -a _extra <<<"$EXTRA_COMPOSE_FILES"
  for _ef in "${_extra[@]}"; do if [ -n "$_ef" ]; then DC+=(-f "$_ef"); fi; done
fi
DC+=("${PROFILES[@]+"${PROFILES[@]}"}")
# The tunnel depends on the Studio, so Compose needs both profiles to stop or start either.
STUDIO_DC=("${DC[@]}" --profile studio --profile studio-tunnel)

CELL1="${POOL}-cell-1"; CELL2="${POOL}-cell-2"; DB_SVC="elsa-${POOL}-db"; DB_APP_NAME="tamma-pool-move-${POOL}"; POOL_STATE="unknown"; GO_BACK_FAILED=0
t_drain=0 t_stop=0 t_backup=0 t_check=0 t_db=0 t_start=0 t_stuck=0 t_reopen=0

# Strict container-ID query helpers: inspect EVERY container ID returned by Docker Compose,
# never using `head -n1` to hide a second container.
service_cids() {
  local mode="$1" svc="$2" flag="-q" out=""
  if [ "$mode" = "all" ]; then flag="-aq"; fi
  out="$(run_bounded "$CMD_TIMEOUT" "${DC[@]}" ps "$flag" "$svc" 2>>"$DETAIL_LOG")" || return 1
  if [ -n "$out" ]; then
    awk 'NF { print }' <<<"$out"
  fi
}

single_running_cid() {
  local svc="$1" out="" cid="" n=0 line=""
  out="$(service_cids running "$svc")" || return 1
  while IFS= read -r line; do
    if [ -z "$line" ]; then continue; fi
    cid="$line"
    n=$((n + 1))
  done <<<"$out"
  if [ "$n" -ne 1 ] || [ -z "$cid" ]; then return 1; fi
  printf '%s\n' "$cid"
}

# Check EVERY container ID of both pool cells is explicitly stopped (Running=false and
# Status in exited/created/dead). Sets STOP_CHECK_SVC / STOP_CHECK_REASON on failure.
inspect_pool_stopped() {
  local svc cid_out cid info st running GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  STOP_CHECK_SVC="" STOP_CHECK_REASON=""
  for svc in "$CELL1" "$CELL2"; do
    cid_out="$(service_cids all "$svc")" || { STOP_CHECK_SVC="$svc"; STOP_CHECK_REASON="query"; return 1; }
    while IFS= read -r cid; do
      if [ -z "$cid" ]; then continue; fi
      info="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.Status}} {{.State.Running}}' "$cid" 2>>"$DETAIL_LOG")" \
        || { STOP_CHECK_SVC="$svc"; STOP_CHECK_REASON="inspect"; return 1; }
      st="" running=""
      read -r st running <<<"$info"
      if [ "$running" != "false" ] || ! [[ "$st" =~ ^(exited|created|dead)$ ]]; then
        STOP_CHECK_SVC="$svc"
        if [ -z "$st" ] || [ -z "$running" ]; then STOP_CHECK_REASON="inspect"; else STOP_CHECK_REASON="running"; fi
        return 1
      fi
    done <<<"$cid_out"
  done
  return 0
}

# Check EVERY container ID of a service (or both pool cells) has image ID == $want_id.
# When require_present=1, at least one container must exist for each checked service.
check_service_containers_image() {
  local svc="$1" want_id="$2" require_present="${3:-0}" cid_out cid got_id n=0
  [ -n "$want_id" ] || return 1
  cid_out="$(service_cids all "$svc")" || return 1
  while IFS= read -r cid; do
    if [ -z "$cid" ]; then continue; fi
    n=$((n + 1))
    got_id="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Image}}' "$cid" 2>>"$DETAIL_LOG")" || return 1
    if [ "$got_id" != "$want_id" ]; then return 1; fi
  done <<<"$cid_out"
  if [ "$require_present" = "1" ] && [ "$n" -eq 0 ]; then return 1; fi
  return 0
}

check_pool_containers_image() {
  local want_id="$1" require_present="${2:-0}" svc GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  IMG_CHECK_SVC=""
  for svc in "$CELL1" "$CELL2"; do
    if ! check_service_containers_image "$svc" "$want_id" "$require_present"; then
      IMG_CHECK_SVC="$svc"
      return 1
    fi
  done
  return 0
}

# Read actual container states across EVERY container ID of both cells; never assume from flags.
detect_cells_state() {
  local svc cid_out cid info st running img svc_n=0
  local total_ctrs=0 running_old=0 running_new=0 paused=0 restarting=0 stopped=0 absent_svcs=0
  if [ "${GO_BACK_UNCONFIRMED:-0}" = "1" ]; then echo "unknown"; return 0; fi
  for svc in "$CELL1" "$CELL2"; do
    cid_out="$(service_cids all "$svc")" || { echo "unknown"; return 0; }
    svc_n=0
    while IFS= read -r cid; do
      if [ -z "$cid" ]; then continue; fi
      svc_n=$((svc_n + 1))
      total_ctrs=$((total_ctrs + 1))
      info="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.Status}} {{.State.Running}}' "$cid" 2>>"$DETAIL_LOG")" || { echo "unknown"; return 0; }
      st="" running=""
      read -r st running <<<"$info"
      if [ -z "$st" ] || [ -z "$running" ]; then echo "unknown"; return 0; fi
      if [ "$st" = "running" ] && [ "$running" = "true" ]; then
        img="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Image}}' "$cid" 2>>"$DETAIL_LOG")" || { echo "unknown"; return 0; }
        if [ -n "${OLD_IMAGE_ID:-}" ] && [ "$img" = "$OLD_IMAGE_ID" ]; then running_old=$((running_old + 1))
        elif [ -n "${NEW_IMAGE_ID:-}" ] && [ "$img" = "$NEW_IMAGE_ID" ]; then running_new=$((running_new + 1))
        else echo "unknown"; return 0; fi
      elif [ "$st" = "paused" ]; then
        paused=$((paused + 1))
      elif [ "$st" = "restarting" ]; then
        restarting=$((restarting + 1))
      elif [ "$running" = "false" ] && [[ "$st" =~ ^(exited|created|dead)$ ]]; then
        stopped=$((stopped + 1))
      else
        echo "unknown"; return 0
      fi
    done <<<"$cid_out"
    if [ "$svc_n" -eq 0 ]; then absent_svcs=$((absent_svcs + 1)); fi
  done
  if [ "$absent_svcs" -eq 2 ]; then echo "absent"
  elif [ "$absent_svcs" -eq 0 ] && [ "$total_ctrs" -gt 0 ] && [ "$running_old" -eq "$total_ctrs" ]; then echo "old_running"
  elif [ "$absent_svcs" -eq 0 ] && [ "$total_ctrs" -gt 0 ] && [ "$running_new" -eq "$total_ctrs" ]; then echo "new_running"
  elif [ "$absent_svcs" -eq 0 ] && [ "$total_ctrs" -gt 0 ] && [ "$paused" -eq "$total_ctrs" ]; then echo "paused"
  elif [ "$absent_svcs" -eq 0 ] && [ "$total_ctrs" -gt 0 ] && [ "$restarting" -eq "$total_ctrs" ]; then echo "restarting"
  elif [ "$absent_svcs" -eq 0 ] && [ "$total_ctrs" -gt 0 ] && [ "$stopped" -eq "$total_ctrs" ]; then echo "stopped"
  elif [ "$absent_svcs" -eq 1 ] && [ "$total_ctrs" -gt 0 ] && [ "$stopped" -eq "$total_ctrs" ]; then echo "stopped_or_absent"
  else echo "mixed"; fi
}

# Single source of truth for final failure/exit state reporting. Re-reads MOVE_FILE from disk
# and inspects container state directly rather than claiming unseen states.
report_final_state() {
  local next_action="${1:-${LAST_NEXT_ACTION:-}}" cells_desc db_desc mf_desc
  local disk_info="" disk_ok=0 disk_phase="" disk_cs="" disk_closed="" disk_db="" disk_action="" disk_step=""
  if [ "$STATE_REPORTED" = "1" ]; then return 0; fi
  STATE_REPORTED=1
  IN_FINAL_REPORT=1 REPORT_END=$((SECONDS + FINAL_REPORT_BUDGET))  # for all of its calls; what they don't answer by then is unknown
  if [ "$WENT_BACK_OK" = "1" ]; then
    echo "Pool '${POOL}' is OPEN again on its old image; nothing was changed. This move has ended: start a new dispatch for another one." >&2 || true
    echo "State: pool=open cells=old_running db=untouched move_file=absent" >&2 || true
    return 0
  fi
  if [ -e "$MOVE_FILE" ] || [ -L "$MOVE_FILE" ]; then
    if disk_info="$(
      if load_state_file "$MOVE_FILE"; then
        set_next_step
        printf '%s|%s|%s|%s|%s\n%s%s\n' "${PHASE:-}" "${CELLS_STARTED:-}" "${CLOSED_AT:-}" "${DB_STATE:-}" "${MOVE_ACTION:-}" "$NEXT_STEP" "${IF_AGAIN:+ | ${IF_AGAIN}}"
      else
        exit 1
      fi
    )"; then
      disk_ok=1
      IFS='|' read -r disk_phase disk_cs disk_closed disk_db disk_action <<<"${disk_info%%$'\n'*}"
      disk_step="${disk_info#*$'\n'}"
      mf_desc="present(phase=${disk_phase:-none},cells_started=${disk_cs:-unset})"
    else
      mf_desc="present(unreadable)"
    fi
  else
    mf_desc="absent"
  fi
  if [ "$GO_BACK_FAILED" = "1" ] && [ "$POOL_STATE" != "closed" ]; then POOL_STATE="unknown"; fi
  if { [ -e "$MOVE_FILE" ] || [ -L "$MOVE_FILE" ]; } && [ "$POOL_STATE" = "open" ]; then
    if [ "$disk_ok" -ne 1 ] || [ -n "$disk_closed" ] || [ "$disk_cs" = "yes" ] || [ -n "$disk_phase" ]; then
      POOL_STATE="unknown"
    fi
  fi
  cells_desc="$(detect_cells_state)"
  local eff_db="${DB_STATE:-}" eff_phase="${PHASE:-}" eff_cs="${CELLS_STARTED:-}" eff_act="${MOVE_ACTION:-}"
  if [ "$disk_ok" -eq 1 ]; then
    eff_db="$disk_db"; eff_phase="$disk_phase"; eff_cs="$disk_cs"; eff_act="$disk_action"
  fi
  if [ -n "$eff_db" ]; then
    db_desc="in_progress(${eff_db})"
  elif [ "$eff_phase" = "db_done" ] || [ "$eff_phase" = "reopening" ] || [ "$eff_phase" = "fix_forward" ]; then
    if [ "$eff_act" = "upgrade" ]; then db_desc="possibly touched by the new engine"
    else db_desc="modified(${eff_act:-unknown})"; fi
  elif [ "${CELL_START_TRIED:-0}" = "1" ] || [ "$eff_cs" = "yes" ]; then
    db_desc="possibly touched by the new engine"
  else
    db_desc="untouched"
  fi
  case "$POOL_STATE" in
    open)     echo "Pool '${POOL}' was not closed. Details are in the root-only server log." >&2 || true ;;
    closed)   echo "Pool '${POOL}' remains CLOSED. Details are in the root-only server log." >&2 || true ;;
    reopened) echo "Pool '${POOL}' was reopened, but finishing failed. Details are in the root-only server log." >&2 || true ;;
    *)        echo "Pool '${POOL}' state is UNKNOWN, check before continuing (operation or read-back did not finish). Details are in the root-only server log." >&2 || true ;;
  esac
  echo "State: pool=${POOL_STATE} cells=${cells_desc} db=\"${db_desc}\" move_file=${mf_desc}" >&2 || true
  # After closing, the move file decides which dispatch is allowed now, not where the script stopped.
  # A failed going back leaves no closing time behind: a closed or unknown pool with a move file counts too.
  if [ "$disk_ok" -eq 1 ] && { [ -n "$disk_closed" ] || [ -n "$disk_phase" ] || [ "$CLOSE_TRIED" = "1" ] || [ "$GO_BACK_FAILED" = "1" ] \
    || [ "$POOL_STATE" = "closed" ] || [ "$POOL_STATE" = "unknown" ]; }; then
    if [ "$BY_HAND" = "1" ] && [ "$disk_cs" = "no" ] && [ -z "$disk_phase$disk_db" ]; then
      next_action="Next step: open the pool again on its old image, with its database as it was: run workflow \"Deploy Hetzner Docker Compose\" (.github/workflows/deploy-hetzner.yml) with pool_upgrade_action=start_again, pool_upgrade_pool=${POOL}"
    elif [ "$BY_HAND" = "1" ]; then
      next_action="Next step: the saved backup, image or flow list of this move can't be used, so no dispatch leads out. Keep the pool closed and follow \"Manual recovery when move state is lost\" in docs/HETZNER-DEPLOYMENT.md"
    elif [ "$NEXT_BY_STATE" = "1" ] || [ "$GO_BACK_FAILED" = "1" ] || [ -z "$next_action" ]; then
      next_action="$disk_step"
    fi
    if [ "$SUMMARY_PRINTED" = "0" ]; then
      printf '%s\n' "POOL_MOVE_SUMMARY_BEGIN" "### Pool move stopped" "" "- Status: pool ${POOL} is ${POOL_STATE} (move ${MOVE_ID:-unknown})." \
        "- ${next_action%% | *}" || true
      if [[ "$next_action" == *" | "* ]]; then printf '%s\n' "- ${next_action#* | }" || true; fi
      printf '%s\n' "POOL_MOVE_SUMMARY_END" || true
      SUMMARY_PRINTED=1
    fi
  fi
  if [ -n "$next_action" ]; then
    # Also on the server: a lost connection shows nothing of this.
    printf '%s pool=%s next action: %s\n' "$(date -u +%FT%TZ)" "$POOL_STATE" "$next_action" >> "$DETAIL_LOG" 2>/dev/null || true
    echo "Next action: ${next_action}" >&2 || true
  fi
}

NEXT_BY_STATE=0 BY_HAND=0 SUMMARY_PRINTED=0 CLOSE_TRIED=0 STOPPED_BY=""
# What this attempt had to accept: an unclean stop until its cells are started again, unexpected runs until a
# check finds none.
UNCLEAN_ACCEPTED=0 UNEXPECTED_ACCEPTED="$ACCEPT_UNEXPECTED_RUNS"
fail_stop() {
  GROUP_END=""  # the way back and the report have their own time
  LAST_NEXT_ACTION="$2" STOPPED_BY="$1"
  # The message says what went wrong; once a move has closed the pool, what to do next depends on how
  # far it came. Only these name their own next step.
  case "$1" in
    preflight_backup|backup_verify|preflight_restore_image_mismatch|restore_flows_missing|post_move_flows_missing) BY_HAND=1 ;;
    legacy_move_file|older_move_file|move_file_unreadable|done_file_unreadable|other_pool_*|restore_flows_stale|post_move_*|pull_db_image|database_volume|database_image|close_before_database|stop_before_database|start_database|start_again_database) ;;
    *) NEXT_BY_STATE=1 ;;
  esac
  echo "::error title=Pool ${POOL} ${ACTION} failed ($1)::$2" >&2
  if [ "$CAN_GO_BACK" = "1" ] && try_go_back; then
    report_final_state ""
    exit 1
  fi
  report_final_state "$2"
  exit 1
}

fail_preflight() { GROUP_END=""; detect_pool_state; fail_stop "$1" "$2"; }

# Nothing that lasts changes until the first new cell starts or a reset_empty begins its database work:
# until then the old cells, their image and their database are as they were, whichever action the
# interrupted move had. CELLS_STARTED in the move file says so for an interrupted move: "yes" is written
# right before starting new cells, and stays.
# Anything but "no" (an older move file has no such line) means: do not go back.
arm_go_back() {
  if [ "$CELLS_STARTED" != "no" ] || [ "$ACTION" = "restore" ] || [ "$ACTION" = "start_again" ] || [ -n "$PHASE" ] || [ -n "$DB_STATE" ] || [ ! -f "$CELLS_FILE" ]; then return 0; fi
  CAN_GO_BACK=1
  trap 'finish 129' HUP; trap 'finish 130' INT; trap 'finish 141' PIPE; trap 'finish 143' TERM
}

write_pool_settings() {
  set_env_kv "TAMMA_ELSA_${POOL_UPPER}_IMAGE" "$1" || return 1
  if [ "${3:-0}" = "1" ]; then test_hook "during_write_settings"; fi
  if [ "$2" = "true" ] || [ "$2" = "false" ]; then
    atomic_write "$POOL_ENV_FILE" "$(printf 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=%s\n' "$2")"
  else rm -f "$POOL_ENV_FILE"; fi
}

# Called once at most: a failure in here leaves the pool closed (or unknown, check), never "was not closed".
# Signals are ignored first, so that none can end the script between here and the open pool.
try_go_back() {
  trap '' HUP INT PIPE TERM
  CAN_GO_BACK=0
  IN_GO_BACK=1
  if go_back; then
    WENT_BACK_OK=1
    POOL_STATE="open"
    return 0
  fi
  GO_BACK_FAILED=1
  detect_pool_state
  if [ "$POOL_STATE" != "closed" ]; then POOL_STATE="unknown"; fi
  echo "Could not open pool '${POOL}' again on its old image." >&2 || true
  return 1
}

confirm_pool_stopped() { inspect_pool_stopped; }

# Points the local tag $1 to the recorded image ID $2 (under the deploy lock) if it names another one by now. Never while the
# other pool has that tag for another image: its cells and the next normal deploy need it as it is.
bind_tag() {
  local in_use=0
  if [ "$(image_id "$1")" = "$2" ]; then return 0; fi
  local GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  tag_in_use "$1" "$OTHER_POOL" || in_use=$?
  if [ "$in_use" -eq 2 ] || { [ "$in_use" -eq 0 ] && [ "$LIVE_ID" != "$2" ]; }; then
    echo "Pool ${OTHER_POOL} has the tag ${1##*:} for another image, or that could not be read; it was left as it is." >&2 || true
    return 1
  fi
  run_bounded --keep-lock "$CMD_TIMEOUT" docker tag "$2" "$1" >>"$DETAIL_LOG" 2>&1 && [ "$(image_id "$1")" = "$2" ]
}

# Compose may replace the database's container when it starts the cells, and what is read afterwards needs the one that
# runs now. So every start goes through here. Returns 1 if they did not start, 2 if there is not exactly one
# running database container then (DB_CID is empty in that case), 3 if that one is not on the pool's volume and data. A start
# that failed may have replaced the database, too, and begun a cell: 3 then also means that this did not end with the pool's own.
# The caller stops the cells on 3. That stop is noted before their start (STOP_GIVEN), so that it never waits for a write that may
# fail by then, and the note goes when the start needs no stop. If it can't be written no cell is started (1).
DB_CID=""
up_services() {
  local flag=() cells=0 rc=0
  if [[ "$1" == --* ]]; then flag=("$1"); shift; fi
  if [[ " $* " == *" $CELL1 "* ]]; then cells=1; fi
  if [ "$cells" = "1" ] && [ "$STOP_GIVEN" != "yes" ]; then note_stop yes || return 1; fi
  if ! run_bounded --keep-lock "$UP_LIMIT" "${DC[@]}" up --pull never -d "${flag[@]}" --wait --wait-timeout "$WAIT_TIMEOUT" "$@" </dev/null >>"$DETAIL_LOG" 2>&1; then
    rc=1; check_db_volume || rc=3
  elif ! find_db; then rc=2
  elif ! check_db_volume running; then rc=3; fi
  if [ "$cells" = "1" ] && [ "$rc" -ne 3 ]; then note_stop "" || true; fi
  return "$rc"
}
find_db() { DB_CID=""; DB_CID="$(single_running_cid "$DB_SVC")"; }

# Before the old cells open again: both hold the list the store has now. If the store can't be read, the
# newest list this move has seen is enough: they would have kept it without this move too.
# FLOW_SEQ in the move file rises with every newer list that is seen, so a later attempt still knows it.
old_cells_hold_current_list() {
  local deadline=$(( SECONDS + GO_BACK_LIST_WAIT )) f1="" f2="" want="" r1="" r2="" store="" n=""
  if [ -z "${FLOW_CHANNEL:-}" ] || [[ ! "${FLOW_SEQ:-}" =~ ^[0-9]+$ ]]; then return 0; fi
  while :; do
    r1="$(within_deadline "$deadline" read_cell_flows "$CELL1" || true)"; r2="$(within_deadline "$deadline" read_cell_flows "$CELL2" || true)"
    store=""
    if within_deadline "$deadline" fetch_flow_index "$FLOW_CHANNEL" "post" >/dev/null; then store="$(within_deadline "$deadline" flow_index_seq || true)"; fi
    for n in "$store" "${r1#"${FLOW_CHANNEL} "}" "${r2#"${FLOW_CHANNEL} "}"; do raise_flow_seq "$n" || return 1; done
    if [ -n "$store" ] && [ "$store" -ge "$FLOW_SEQ" ] && [ "$r1" = "${FLOW_CHANNEL} ${store}" ] && [ "$r2" = "$r1" ]; then return 0; fi
    # The newest answer of each counts. One that gave none, or was cut off by the end of the wait, does not undo it.
    f1="${r1:-$f1}" f2="${r2:-$f2}" want="${store:-$want}"
    if [ "$SECONDS" -ge "$deadline" ]; then break; fi
    sleep 2
  done
  if { [ -z "$want" ] || [ "$want" = "$FLOW_SEQ" ]; } && [ "$f1" = "$f2" ] && [ "$f1" = "${FLOW_CHANNEL} ${FLOW_SEQ}" ]; then
    echo "::warning title=Flow list not checked::The flow store could not be read; ${POOL} opens again with the newest list this move has seen (seq ${FLOW_SEQ})." >&2 || true
    return 0
  fi
  echo "The old ${POOL} cells do not hold the current flow list (${CELL1}: ${f1:-unreadable}, ${CELL2}: ${f2:-unreadable}, store: ${want:-unreadable}, needed: ${FLOW_SEQ}); not opening." >&2 || true
  return 1
}

# Keeps the highest list number this move has seen, from the store or from a cell.
raise_flow_seq() {
  if [[ ! "$1" =~ ^[0-9]+$ ]] || [[ ! "${FLOW_SEQ:-}" =~ ^[0-9]+$ ]] || [ "$1" -le "$FLOW_SEQ" ]; then return 0; fi
  FLOW_SEQ="$1"
  if [ -f "$MOVE_FILE" ]; then write_move_file_raw || return 1; fi
}

go_back() {
  local old_bak w_end gb_touch=1 gb_stop=0 gb_up=0 gb_rc1=0 gb_rc2=0 gb_p1 gb_p2 studio_svcs=()
  echo ">>> [${POOL}] No new cell was started yet: starting the old cells and opening the pool again" || true
  # A signal can arrive while the cells are still being stopped: let that end first (bounded).
  if [ -n "${stop_pid:-}" ]; then
    w_end=$(( SECONDS + STOP_LIMIT + 15 ))
    while kill -0 "$stop_pid" 2>/dev/null; do
      if [ "$SECONDS" -ge "$w_end" ]; then
        kill -9 "$stop_pid" 2>/dev/null || true
        GO_BACK_UNCONFIRMED=1
        return 1
      fi
      sleep 0.2
    done
    wait "$stop_pid" 2>/dev/null || true
    stop_pid=""
  fi
  # Cells that all run, were not stopped by anybody and answer stay as they are. Everything else is a stop or a start,
  # and those only happen in a pool that is closed for sure: the closing may be an earlier attempt's, or not have finished.
  if [ "$STOP_STARTED" = "0" ] && [ "$STOP_BEFORE" = "0" ]; then
    if cell_before_db || cell_does_not_answer; then gb_stop=1
    elif both_cells_run; then gb_touch=0; fi
  fi
  if [ "$gb_touch" = "1" ] && ! gateway_cells "offline" && ! close_pool "$CELL1"; then
    echo "Could not confirm in the gateway that both ${POOL} cells are offline; $([ "$STOP_STARTED" = "1" ] && echo "no cell was started again" || echo "no cell was stopped or started")." >&2 || true
    STEP_FIRST="make sure that the gateway answers and lists both cells of ${POOL}, then "
    return 1
  fi
  # After an interrupted or failed stop of this attempt, stop BOTH cells again under the lock and confirm
  # they are stopped before starting them (Docker may still be finishing an accepted stop).
  if [ "$STOP_STARTED" = "1" ]; then
    if ! run_bounded --keep-lock "$STOP_LIMIT" "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" </dev/null >>"$DETAIL_LOG" 2>&1 \
      || ! confirm_pool_stopped; then
      echo "Could not confirm ${CELL1} and ${CELL2} are stopped before starting old cells." >&2 || true
      GO_BACK_UNCONFIRMED=1
      return 1
    fi
    STOP_STARTED=0
  # An earlier attempt may have given a stop that Docker still finishes. The start below brings back a database that does
  # not run; one that does may have come back by itself. And a running cell that doesn't answer stays as it is with that start.
  elif [ "$STOP_BEFORE" = "1" ] || [ "$gb_stop" = "1" ]; then
    if ! stop_cells_before_db closed; then
      echo "Could not confirm ${CELL1} and ${CELL2} are stopped before starting them again." >&2 || true
      GO_BACK_UNCONFIRMED=1
      return 1
    fi
    STOP_BEFORE=0
  fi
  # Before starting anything: EVERY surviving container of both cells must match OLD_IMAGE_ID,
  # OLD_IMAGE_ID must still exist on the host, and OLD_IMAGE must point to it.
  if ! check_pool_containers_image "$OLD_IMAGE_ID" 0; then
    echo "Surviving container ${IMG_CHECK_SVC:-${POOL}} does not match the saved old image ID; not starting old cells." >&2 || true
    return 1
  fi
  if [ "$(image_id "$OLD_IMAGE_ID")" != "$OLD_IMAGE_ID" ]; then
    echo "Saved old image is gone from the host; not starting old cells." >&2 || true
    return 1
  fi
  if ! bind_tag "$OLD_IMAGE" "$OLD_IMAGE_ID"; then
    echo "Could not point ${OLD_IMAGE} to the saved old image ID; not starting old cells." >&2 || true
    return 1
  fi
  # A database that does not run comes back with the cells: on this volume, and it is asked once it runs.
  if ! check_db_volume; then
    echo "${DB_WHY}; not starting old cells." >&2 || true
    STEP_FIRST="$VOLUME_FIRST"
    return 1
  fi
  write_pool_settings "$OLD_IMAGE" "$OLD_RESUME" || return 1
  # The old cells go on writing from here, so this move's backup is out of date: a later
  # attempt must make its own, and never restore this one.
  old_bak="$BACKUP_FILE"; BACKUP_FILE="" BACKUP_SHA256="" CLOSED_AT="" CELLS_STARTED="no" STOP_GIVEN=""
  if [ "$gb_touch" = "1" ]; then STOP_GIVEN="yes"; fi  # for the start below (up_services)
  write_move_file_raw || return 1
  if [ -n "$old_bak" ]; then rm -f "$old_bak"; fi
  if [ "$gb_touch" = "1" ]; then up_services --no-recreate "$CELL1" "$CELL2" || gb_up=$?; fi
  if [ "$gb_up" -eq 2 ]; then echo "There is not exactly one running container of ${DB_SVC}; not opening." >&2 || true; fi
  if [ "$gb_up" -eq 3 ]; then
    echo "${DB_WHY}; not opening, $(stop_cells_again)." >&2 || true
    STEP_FIRST="$VOLUME_FIRST"
  fi
  if [ "$gb_up" -ne 0 ]; then return 1; fi
  WANT_IMG_ID="$OLD_IMAGE_ID"
  wait_cell_ready "$CELL1" 9>&- & gb_p1=$!
  wait_cell_ready "$CELL2" 9>&- & gb_p2=$!
  wait "$gb_p1" || gb_rc1=$?
  wait "$gb_p2" || gb_rc2=$?
  if [ "$gb_rc1" -ne 0 ] || [ "$gb_rc2" -ne 0 ]; then return 1; fi
  old_cells_hold_current_list || return 1
  if ! open_pool || ! check_cell_live "$CELL1" || ! check_cell_live "$CELL2"; then
    close_pool "${failed_cell:-$CELL1}" || true
    return 1
  fi
  if [ -n "$STUDIO_STOPPED" ]; then
    IFS=',' read -r -a studio_svcs <<<"$STUDIO_STOPPED"
    run_bounded --keep-lock "$CMD_TIMEOUT" "${STUDIO_DC[@]}" start "${studio_svcs[@]}" </dev/null >>"$DETAIL_LOG" 2>&1 \
      || echo "::warning title=Studio not started::This move stopped the Studio of ${POOL} and could not start it again, and no deploy does. Start it on the host: docker compose -f docker-compose.cells.yml --profile studio --profile studio-tunnel start ${studio_svcs[*]}" >&2 || true
  fi
  rm -f "$MOVE_FILE"
}

# Prints the services of this pool's Studio that run, one per line.
running_studio() {
  local out
  out="$(run_bounded "$CMD_TIMEOUT" docker ps --filter "label=com.docker.compose.project=${COMPOSE_PROJECT:-tamma-cells}" --format '{{.Label "com.docker.compose.service"}}' 2>>"$DETAIL_LOG")" || return 1
  grep -E "^(cloudflared-)?studio-${POOL}\$" <<<"$out" || true
}

# Adds the Studio services that run to STUDIO_STOPPED: going back starts them again.
note_studio() {
  local out svc
  out="$(running_studio)" || return 1
  while IFS= read -r svc; do
    if [ -n "$svc" ]; then STUDIO_STOPPED="$(add_prior_id "$STUDIO_STOPPED" "$svc")"; fi
  done <<<"$out"
}

# Everything that uses the cells has to be stopped: what decides is that none runs, not what the command said.
stop_studio() {
  local out studio_svcs=()
  if [ -n "$STUDIO_STOPPED" ]; then
    IFS=',' read -r -a studio_svcs <<<"$STUDIO_STOPPED"
    run_bounded --keep-lock "$STOP_LIMIT" "${STUDIO_DC[@]}" stop -t 30 "${studio_svcs[@]}" >>"$DETAIL_LOG" 2>&1 || true
  fi
  if ! out="$(running_studio)" || [ -n "$out" ]; then
    fail_stop "stop_studio" "The Studio of ${POOL} or its tunnel still runs, or that could not be read; no new cell was started by this attempt."
  fi
}

report_stuck_runs() {
  if [ -f "$STUCK_RUNS_SCRIPT" ]; then
    if [ -n "${COMPOSE_PROJECT:-}" ]; then stuck_out="$(run_bounded "$CMD_TIMEOUT" env COMPOSE_PROJECT_NAME="$COMPOSE_PROJECT" bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>>"$DETAIL_LOG")" || true
    else stuck_out="$(run_bounded "$CMD_TIMEOUT" bash "$STUCK_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>>"$DETAIL_LOG")" || true; fi
    printf '%s\n' "$(grep -m1 -E "^stuck runs: ${POOL} (none|some|unknown)$" <<<"$stuck_out" || echo "stuck runs: ${POOL} unknown")"
  else echo "stuck runs: ${POOL} unknown"; fi
}

# Prints the fixed verdict lines for unfinished runs that are not of the expected kind and
# sets nb_v and db_v (none, some or unknown). Read-only: works on a running and a stopped pool.
check_unexpected_runs() {
  nb_v="unknown" db_v="unknown" unexp_out="" unexp_reason="" nb_defs="" db_defs="" unexp_rc=0
  if [ -f "$UNEXPECTED_RUNS_SCRIPT" ]; then
    unexp_err="${STATE_DIR}/.unexp-err.$$"; : > "$unexp_err"; : > "${unexp_err}.seq"
    export FLOW_SEQ_OUT="${unexp_err}.seq"
    if [ -n "${COMPOSE_PROJECT:-}" ]; then unexp_out="$(run_bounded "$((CMD_TIMEOUT * 2))" env COMPOSE_PROJECT_NAME="$COMPOSE_PROJECT" bash "$UNEXPECTED_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>"$unexp_err")" || unexp_rc=$?
    else unexp_out="$(run_bounded "$((CMD_TIMEOUT * 2))" bash "$UNEXPECTED_RUNS_SCRIPT" "$COMPOSE_FILE" "$POOL" 2>"$unexp_err")" || unexp_rc=$?; fi
    cat "$unexp_err" >> "$DETAIL_LOG" 2>/dev/null || true
    unexp_reason="$(grep -m1 -E '^unexpected runs reason: (relay|database|flow list missing|flow list unreadable|runs query)$' "$unexp_err" || true)"
    # The list it read counts as seen, too.
    raise_flow_seq "$(head -c 20 "${unexp_err}.seq" 2>/dev/null || true)" || fail_stop "write_move_file" "Could not write the pool move file on disk."
    rm -f "$unexp_err" "${unexp_err}.seq"
    nb_v="$(sed -nE "s/^unexpected runs \(non-brain\): ${POOL} (none|some|unknown)$/\1/p" <<<"$unexp_out" | head -n1)"; [ -n "$nb_v" ] || nb_v="unknown"
    db_v="$(sed -nE "s/^unexpected runs \(disabled-brain\): ${POOL} (none|some|unknown)$/\1/p" <<<"$unexp_out" | head -n1)"; [ -n "$db_v" ] || db_v="unknown"
    nb_defs="$(sed -nE "s/^unexpected runs \(non-brain\) definitions: ${POOL} ([a-z0-9._,<>-]+)$/\1/p" <<<"$unexp_out" | head -n1)"
    db_defs="$(sed -nE "s/^unexpected runs \(disabled-brain\) definitions: ${POOL} ([a-z0-9._,<>-]+)$/\1/p" <<<"$unexp_out" | head -n1)"
  fi
  # One verdict of each kind, and names only next to "some": anything else is not an answer.
  if [ "$(grep -cE '^unexpected runs \(non-brain\): ' <<<"$unexp_out")" != "1" ] || [ "$(grep -cE '^unexpected runs \(disabled-brain\): ' <<<"$unexp_out")" != "1" ] \
    || { [ "$nb_v" != "some" ] && grep -q '^unexpected runs (non-brain) definitions: ' <<<"$unexp_out"; } \
    || { [ "$db_v" != "some" ] && grep -q '^unexpected runs (disabled-brain) definitions: ' <<<"$unexp_out"; }; then nb_v="unknown" db_v="unknown"; fi
  # The script ends with 0 for none/none and 1 for anything else; other endings mean it broke off.
  case "${unexp_rc}:${nb_v}/${db_v}" in
    0:none/none) ;;
    1:none/none | 0:* | [!01]*:* | 1?*:*) nb_v="unknown" db_v="unknown" ;;
  esac
  echo "unexpected runs (non-brain): ${POOL} ${nb_v}"
  if [ "$nb_v" = "some" ] && [ -n "$nb_defs" ]; then echo "unexpected runs (non-brain) definitions: ${POOL} ${nb_defs}"; fi
  echo "unexpected runs (disabled-brain): ${POOL} ${db_v}"
  if [ "$db_v" = "some" ] && [ -n "$db_defs" ]; then echo "unexpected runs (disabled-brain) definitions: ${POOL} ${db_defs}"; fi
  if [ -n "$unexp_reason" ] && { [ "$nb_v" = "unknown" ] || [ "$db_v" = "unknown" ]; }; then echo "$unexp_reason"; fi
}

# Moving the engine takes every run with it, and an engine does not go on with a run an earlier one
# started. So a move goes on only when the pool has no open run at all: one that waits for a person and a
# part of another run count, too. What can't be read counts as open. This never ends a run.
# Sets open_v (none, some or unknown). Read-only: works on a running and a stopped pool.
check_open_runs() {
  open_v="$(run_psql "$DB_CID" elsa -t -A <<'SQL'
SELECT to_regclass('"Elsa"."WorkflowInstances"') IS NULL AS missing \gset
\if :missing
\echo missing
\else
SELECT CASE WHEN EXISTS (SELECT 1 FROM "Elsa"."WorkflowInstances" WHERE "Status" IS DISTINCT FROM 'Finished') THEN 'some' ELSE 'none' END;
\endif
SQL
)" || open_v="unknown"  # whatever it printed before it failed
  case "$open_v" in none|some) ;; *) open_v="unknown" ;; esac
  echo "open runs: ${POOL} ${open_v}"
}

# A restore puts back what the check has already seen, and an image whose move has begun to open the pool
# has passed it: that one may start again, with the runs that are its own by now.
open_runs_matter() {
  if [ "$MOVE_ACTION" = "restore" ] || [ "$PHASE" = "reopening" ] || [ -n "$DB_STATE" ]; then return 1; fi
  if [ "$MOVE_ACTION" = "reset_empty" ] && [ -n "$PHASE" ]; then return 1; fi
  if [ "$PHASE" = "fix_forward" ] && recorded_image_again; then return 1; fi
}

# The image the move file names, and it has started here: a cell has it, or no cell is left.
recorded_image_again() {
  if [ "${HELD[2]:-}" != "$NEW_IMAGE_ID" ]; then return 1; fi
  check_pool_containers_image "$NEW_IMAGE_ID" 0 || check_service_containers_image "$CELL1" "$NEW_IMAGE_ID" 1 || check_service_containers_image "$CELL2" "$NEW_IMAGE_ID" 1
}

refuse_open_runs() {
  "$1" "open_runs" "${POOL} has open runs, or they could not be read (open=${open_v}); the engine is moved only when there is none, and this attempt started no new cell. While the pool is open, let the runs finish or have them ended by whoever they belong to, then start the move again."
}

open_runs_accepted() {
  if [ "$open_v" = "none" ]; then return 0; fi
  if [ -z "${TEST_ALLOW_OPEN_RUNS:-}" ]; then return 1; fi
  echo "Open runs go along: this is a rehearsal."
}

test_hook() {
  if [ "${TEST_KILL_AT:-}" != "$1" ]; then return 0; fi
  if is_prod_path "$COMPOSE_DIR" || is_prod_path "$STATE_DIR"; then return 0; fi
  if [ -n "${TEST_KILL_MARKER:-}" ]; then : > "$TEST_KILL_MARKER"; fi
  sleep 60
}

atomic_write() {
  run_bounded --keep-lock "$CMD_TIMEOUT" python3 -c '
import os, sys
path, data = sys.argv[1], sys.argv[2].encode("utf-8")
tmp = f"{path}.tmp.{os.getpid()}"
fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
try:
    view = memoryview(data)
    while view:
        n = os.write(fd, view)
        if n <= 0:
            raise OSError("short write")
        view = view[n:]
    os.fsync(fd)
except BaseException:
    os.close(fd)
    try: os.unlink(tmp)
    except OSError: pass
    raise
os.close(fd)
os.replace(tmp, path)
dfd = os.open(os.path.dirname(path) or ".", os.O_RDONLY)
try: os.fsync(dfd)
finally: os.close(dfd)
' "$1" "$2" 2>>"$DETAIL_LOG"
}

is_legacy_move_file() {
  local f="$1"
  if [ ! -r "$f" ] || ! bash -n "$f" 2>/dev/null; then return 1; fi
  run_bounded "$CMD_TIMEOUT" python3 -c '
import re, sys
sq = chr(39) * 2
flag, word = sq + "|true|false", sq + r"|(?:[\w./:@=+,%~-]|\\.)+"
want = {
    "OP_ID": r"[A-Za-z0-9._-]+", "MOVE_ACTION": "upgrade|restore|reset_empty", "OLD_IMAGE": word, "NEW_IMAGE": word,
    "OLD_RESUME": flag, "NEW_RESUME": flag, "BACKUP_FILE": word, "BACKUP_SHA256": word,
    "PHASE": sq + "|db_done|reopening|fix_forward", "DB_STATE": sq + "|restore|reset_empty", "CLOSED_AT": sq + "|[0-9]+",
}
with open(sys.argv[1], encoding="utf-8") as fh:
    lines = [ln.partition("=") for ln in fh.read().split("\n") if ln]
ok = sorted(k for k, _, _ in lines) == sorted(want) and all(re.fullmatch(want[k], v, re.ASCII) for k, _, v in lines)
sys.exit(0 if ok else 1)
' "$f" 2>>"$DETAIL_LOG"
}

load_state_file() {
  local f="$1" strict_ids=0
  OP_ID="" MOVE_ID="" MOVE_ACTION="" OLD_IMAGE="" OLD_IMAGE_ID="" OLD_IMAGE_DIGEST="" NEW_IMAGE="" NEW_IMAGE_ID="" PRIOR_IMAGE_IDS="" STARTED_IMAGE_IDS="" LAST_UPGRADE_IMAGE_ID="" MAX_STARTED_ENGINE="" CELL_DB_ADDRS="" FLOW_CHANNEL="" FLOW_SEQ="" OLD_RESUME="" NEW_RESUME="" BACKUP_FILE="" BACKUP_SHA256="" PHASE="" DB_STATE="" CLOSED_AT="" CELLS_STARTED="" STUDIO_STOPPED="" DB_VOLUME="" STOP_GIVEN=""
  if [ ! -f "$f" ] || [ -d "$f" ] || [ ! -r "$f" ] || ! bash -n "$f" 2>/dev/null; then return 1; fi
  if is_prod_path "${COMPOSE_DIR:-}" || is_prod_path "${STATE_DIR:-}"; then strict_ids=1; fi
  STRICT_IDS="$strict_ids" run_bounded "$CMD_TIMEOUT" python3 -c '
import ipaddress, os, re, sys
# Exactly what write_move_file writes: nothing else may reach the shell below.
sq = chr(39) * 2
flag, word = sq + "|true|false", sq + r"|(?:[\w./:@=+,%~-]|\\.)+"
if os.environ.get("STRICT_IDS") == "1":
    img_id = r"sha256:[0-9a-f]{64}"
else:
    img_id = r"sha256:(?:[0-9a-f]{64}|stub-[A-Za-z0-9._-]+|published-again)"
opt_img_id = sq + r"|" + img_id
img_list = sq + r"|" + img_id + r"(?:\\?," + img_id + r")*"
want = {
    "OP_ID": r"[A-Za-z0-9._-]+", "MOVE_ID": r"[A-Za-z0-9._-]+", "MOVE_ACTION": "upgrade|restore|reset_empty|start_again",
    "OLD_IMAGE": word, "OLD_IMAGE_ID": img_id, "OLD_IMAGE_DIGEST": word, "NEW_IMAGE": word, "NEW_IMAGE_ID": opt_img_id,
    "PRIOR_IMAGE_IDS": img_list, "STARTED_IMAGE_IDS": img_list, "LAST_UPGRADE_IMAGE_ID": opt_img_id,
    "MAX_STARTED_ENGINE": sq + "|[0-9]+",
    "CELL_DB_ADDRS": sq + r"|[0-9a-fA-F:.,\\]+",
    "FLOW_CHANNEL": sq + r"|[a-z0-9-]+", "FLOW_SEQ": sq + "|[0-9]+",
    "OLD_RESUME": flag, "NEW_RESUME": flag, "BACKUP_FILE": word, "BACKUP_SHA256": word,
    "PHASE": sq + "|db_done|reopening|fix_forward", "DB_STATE": sq + "|restore|reset_empty", "CLOSED_AT": sq + "|[0-9]+",
    "CELLS_STARTED": sq + "|yes|no",
    "STUDIO_STOPPED": sq + r"|(?:cloudflared-)?studio-[a-z]+(?:\\?,(?:cloudflared-)?studio-[a-z]+)*",
    "DB_VOLUME": sq + r"|[A-Za-z0-9][A-Za-z0-9_.-]*/[0-9]+", "STOP_GIVEN": sq + "|yes",
}
with open(sys.argv[1], encoding="utf-8") as fh:
    lines = [ln.partition("=") for ln in fh.read().split("\n") if ln]
keys = [k for k, _, _ in lines]
req = set(want) - {"CELLS_STARTED", "STUDIO_STOPPED", "DB_VOLUME", "STOP_GIVEN", "NEW_IMAGE_ID", "PRIOR_IMAGE_IDS", "STARTED_IMAGE_IDS", "LAST_UPGRADE_IMAGE_ID", "MAX_STARTED_ENGINE", "CELL_DB_ADDRS", "FLOW_CHANNEL", "FLOW_SEQ"}
ok = len(keys) == len(set(keys)) and req <= set(keys) <= set(want) and all(re.fullmatch(want[k], v, re.ASCII) for k, _, v in lines)
if ok:
    for k, _, v in lines:
        if k == "CELL_DB_ADDRS" and v != sq:
            if not re.fullmatch(r"[0-9a-fA-F:.]+(?:\\?,[0-9a-fA-F:.]+)*", v, re.ASCII):
                ok = False
                break
            for tok in re.split(r"\\?,", v):
                try:
                    ipaddress.ip_address(tok)
                except ValueError:
                    ok = False
                    break
sys.exit(0 if ok else 1)
' "$f" 2>>"$DETAIL_LOG" || return 1
  # shellcheck disable=SC1090
  . "$f" 2>/dev/null || return 1
  [ -n "$MOVE_ID" ] && [ -n "$OLD_IMAGE" ] && [ -n "$OLD_IMAGE_ID" ] && [ -n "$NEW_IMAGE" ]
}

add_prior_id() {
  local csv="$1" id="$2"
  if [ -z "$id" ]; then printf '%s' "$csv"; return 0; fi
  case ",${csv}," in
    *",${id},"*) printf '%s' "$csv" ;;
    ",,")        printf '%s' "$id" ;;
    *)           printf '%s,%s' "$csv" "$id" ;;
  esac
}

merge_prior_ids_except() {
  local dst="$1" src="$2" skip="$3" item=""
  local old_ifs="$IFS"
  IFS=','
  for item in $src; do
    if [ -n "$item" ] && [ "$item" != "$skip" ]; then
      dst="$(add_prior_id "$dst" "$item")"
    fi
  done
  IFS="$old_ifs"
  printf '%s' "$dst"
}

has_prior_id() {
  local csv="$1" id="$2"
  if [ -z "$id" ] || [ -z "$csv" ]; then return 1; fi
  case ",${csv}," in
    *",${id},"*) return 0 ;;
    *)           return 1 ;;
  esac
}

load_prior_ids_from_done() {
  local f="$1" res=""
  # Only "does not exist" (no entry and no dangling symlink) counts as no record.
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then printf ''; return 0; fi
  if [ ! -f "$f" ] || [ -d "$f" ] || [ ! -r "$f" ]; then return 1; fi
  res="$(
    load_state_file "$f" || exit 1
    out="$PRIOR_IMAGE_IDS"
    if [ "$MOVE_ACTION" = "upgrade" ] && [ -n "$OLD_IMAGE_ID" ]; then
      if { [ -n "$NEW_IMAGE_ID" ] && [ "$OLD_IMAGE_ID" != "$NEW_IMAGE_ID" ]; } || { [ -z "$NEW_IMAGE_ID" ] && [ "$OLD_IMAGE" != "$NEW_IMAGE" ]; }; then
        out="$(add_prior_id "$out" "$OLD_IMAGE_ID")"
      fi
    fi
    printf '%s' "$out"
  )" || return 1
  printf '%s' "$res"
}

# HELD: action, image, image ID, resume switch and phase as the move file has them. Once a move has started
# cells or done its database work, repeating what the file names is what opens the pool again. So another
# image is only a candidate until it has passed every check: the file keeps the old lines until right before
# that image's first cell starts (or, for restore and reset_empty, their database work begins). So unfinished
# database work always has the action that began it next to it.
HELD=()
hold_record() {
  if [ -n "$PHASE" ] || [ -n "$DB_STATE" ] || [ "$CELLS_STARTED" != "no" ]; then HELD=("$MOVE_ACTION" "$NEW_IMAGE" "$NEW_IMAGE_ID" "$NEW_RESUME" "$PHASE"); fi
}

write_move_file_raw() {
  local c
  if [ -n "${HELD[0]:-}" ]; then
    local MOVE_ACTION="${HELD[0]}" NEW_IMAGE="${HELD[1]}" NEW_IMAGE_ID="${HELD[2]}" NEW_RESUME="${HELD[3]}" PHASE="${HELD[4]}"
  fi
  c="$(printf 'OP_ID=%q\nMOVE_ID=%q\nMOVE_ACTION=%q\nOLD_IMAGE=%q\nOLD_IMAGE_ID=%q\nOLD_IMAGE_DIGEST=%q\nNEW_IMAGE=%q\nNEW_IMAGE_ID=%q\nPRIOR_IMAGE_IDS=%q\nSTARTED_IMAGE_IDS=%q\nLAST_UPGRADE_IMAGE_ID=%q\nMAX_STARTED_ENGINE=%q\nCELL_DB_ADDRS=%q\nFLOW_CHANNEL=%q\nFLOW_SEQ=%q\nOLD_RESUME=%q\nNEW_RESUME=%q\nBACKUP_FILE=%q\nBACKUP_SHA256=%q\nPHASE=%q\nDB_STATE=%q\nCLOSED_AT=%q\nCELLS_STARTED=%q\nSTUDIO_STOPPED=%q\nDB_VOLUME=%q\nSTOP_GIVEN=%q\n' \
    "$OP_ID" "$MOVE_ID" "$MOVE_ACTION" "$OLD_IMAGE" "$OLD_IMAGE_ID" "$OLD_IMAGE_DIGEST" "$NEW_IMAGE" "$NEW_IMAGE_ID" "$PRIOR_IMAGE_IDS" "$STARTED_IMAGE_IDS" "$LAST_UPGRADE_IMAGE_ID" "$MAX_STARTED_ENGINE" "$CELL_DB_ADDRS" "$FLOW_CHANNEL" "$FLOW_SEQ" "$OLD_RESUME" "$NEW_RESUME" "$BACKUP_FILE" "$BACKUP_SHA256" "$PHASE" "$DB_STATE" "$CLOSED_AT" "$CELLS_STARTED" "$STUDIO_STOPPED" "$DB_VOLUME" "$STOP_GIVEN")"
  atomic_write "$MOVE_FILE" "$c"
}

# STOP_GIVEN=yes is in the move file before a stop of both cells is given, or before a start of them that may have to be stopped
# again, and goes out of it once the stop is confirmed or that start turned out right. Docker goes on
# with a stop when the script is killed: cells that still run and answer are no sign that they stay. This changes that line only.
note_stop() {
  local rest=""
  if [ -z "$1" ]; then STOP_GIVEN=""; fi
  if [ -f "$MOVE_FILE" ]; then
    rest="$(grep -v '^STOP_GIVEN=' "$MOVE_FILE")" || return 1
    atomic_write "$MOVE_FILE" "${rest}"$'\n'"$(printf 'STOP_GIVEN=%q' "$1")" || return 1
  fi
  STOP_GIVEN="$1"
}

write_move_file() {
  write_move_file_raw || fail_stop "write_move_file" "Could not write the pool move file on disk."
}

get_kv() { if [ -f "$1" ]; then grep -m1 "^${2}=" "$1" 2>/dev/null | cut -d= -f2- || true; fi; }

set_env_kv() {
  local tmp="${ENV_FILE}.tmp.$$" rc=0
  [[ "$1" =~ ^[A-Z0-9_]+$ && "$2" != *$'\n'* && "$2" != *$'\r'* ]] || return 1
  if [ -f "$ENV_FILE" ]; then
    [ -r "$ENV_FILE" ] || return 1
    grep -v "^${1}=" "$ENV_FILE" > "$tmp" 2>>"$DETAIL_LOG" || rc=$?
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 1 ]; then rm -f "$tmp"; return 1; fi
  else : > "$tmp"; fi
  if ! { printf '%s=%s\n' "$1" "$2" >> "$tmp" && chmod 600 "$tmp" && mv "$tmp" "$ENV_FILE"; }; then rm -f "$tmp"; return 1; fi
}

admin_req() {
  local method="$1" path="$2" body="${3:-}"
  local args=(-fsS --max-time 15 -K - -X "$method" "${GATEWAY_URL}${path}")
  if [ -n "$body" ]; then args+=(-H 'content-type: application/json' --data-binary "$body"); fi
  if [ "$method" = "GET" ]; then
    printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOKEN" | run_bounded "$CMD_TIMEOUT" curl "${args[@]}" 2>>"$DETAIL_LOG"
  else
    printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOKEN" | run_bounded --keep-lock "$CMD_TIMEOUT" curl "${args[@]}" 2>>"$DETAIL_LOG"
  fi
}

run_psql() {
  local cid="$1" db="$2"; shift 2
  # shellcheck disable=SC2016
  run_bounded --keep-lock "$CMD_TIMEOUT" docker exec -i "$cid" sh -c 't="$1"; db="$2"; export PGAPPNAME="$3"; shift 3; exec timeout -k 10 "$t" psql -X -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$db" "$@"' _ "$CMD_TIMEOUT" "$db" "$DB_APP_NAME" "$@" 2>>"$DETAIL_LOG"
}

DB_NET_NAMES=""

# Read each running cell container's IP(s) on the database container's Docker network(s)
# (ignoring other networks on multi-network cells) and merge them into CELL_DB_ADDRS.
# Fails closed if the DB container's networks cannot be inspected.
refresh_cell_db_addrs() {
  local db_cid="$1" svc cid_out cid raw parsed nets_line addrs_line addr
  local -a targets=("$db_cid")
  for svc in "$CELL1" "$CELL2"; do
    cid_out="$(service_cids running "$svc")" || return 1
    while IFS= read -r cid; do
      if [ -n "$cid" ]; then targets+=("$cid"); fi
    done <<<"$cid_out"
  done
  raw="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{json .NetworkSettings.Networks}}' "${targets[@]}" 2>>"$DETAIL_LOG")" || return 1
  parsed="$(printf '%s\n' "$raw" | run_bounded "$CMD_TIMEOUT" python3 -c '
import ipaddress, json, sys
lines = [ln.strip() for ln in sys.stdin if ln.strip()]
if not lines:
    sys.exit(1)
db_nets = json.loads(lines[0]) or {}
if not isinstance(db_nets, dict) or not db_nets:
    sys.exit(1)
net_names = sorted(db_nets.keys())
addrs = []
for ln in lines[1:]:
    cnets = json.loads(ln) or {}
    if not isinstance(cnets, dict):
        continue
    for net in net_names:
        meta = cnets.get(net)
        if not isinstance(meta, dict):
            continue
        for key in ("IPAddress", "GlobalIPv6Address"):
            val = (meta.get(key) or "").strip()
            if not val:
                continue
            ip = ipaddress.ip_address(val).compressed
            if ip not in addrs:
                addrs.append(ip)
print(",".join(net_names))
print(",".join(addrs))
' 2>>"$DETAIL_LOG")" || return 1
  nets_line="$(sed -n '1p' <<<"$parsed")"
  addrs_line="$(sed -n '2p' <<<"$parsed")"
  [ -n "$nets_line" ] || return 1
  DB_NET_NAMES="$nets_line"
  local old_ifs="$IFS"
  IFS=','
  for addr in $addrs_line; do
    if [ -n "$addr" ]; then
      CELL_DB_ADDRS="$(add_prior_id "$CELL_DB_ADDRS" "$addr")"
    fi
  done
  IFS="$old_ifs"
  return 0
}

# Remove any saved address in CELL_DB_ADDRS that is currently assigned to a non-cell
# container on the database network (guards against IP reuse after a cell stops).
# Fails closed if the DB network cannot be inspected.
filter_reused_cell_db_addrs() {
  local db_cid="$1" svc cid_out cid net raw
  if [ -z "${CELL_DB_ADDRS:-}" ]; then printf ''; return 0; fi
  if [ -z "${DB_NET_NAMES:-}" ]; then
    refresh_cell_db_addrs "$db_cid" || return 1
  fi
  local -a db_nets=() own_cids=("$db_cid")
  local old_ifs="$IFS"
  IFS=','
  for net in $DB_NET_NAMES; do
    if [ -n "$net" ]; then db_nets+=("$net"); fi
  done
  IFS="$old_ifs"
  [ "${#db_nets[@]}" -gt 0 ] || return 1
  for svc in "$CELL1" "$CELL2"; do
    cid_out="$(service_cids all "$svc")" || return 1
    while IFS= read -r cid; do
      if [ -n "$cid" ]; then own_cids+=("$cid"); fi
    done <<<"$cid_out"
  done
  raw="$(run_bounded "$CMD_TIMEOUT" docker network inspect --format '{{json .Containers}}' "${db_nets[@]}" 2>>"$DETAIL_LOG")" || return 1
  printf '%s\n' "$raw" | CELL_DB_ADDRS="$CELL_DB_ADDRS" OWN_CIDS="$(printf '%s\n' "${own_cids[@]}")" run_bounded "$CMD_TIMEOUT" python3 -c '
import ipaddress, json, os, sys
saved = [a for a in os.environ.get("CELL_DB_ADDRS", "").split(",") if a]
own = [c for c in os.environ.get("OWN_CIDS", "").splitlines() if c]
def is_own(cid: str) -> bool:
    return any(cid == o or cid.startswith(o) or o.startswith(cid) for o in own)
reused = set()
for ln in sys.stdin:
    ln = ln.strip()
    if not ln:
        continue
    ctrs = json.loads(ln) or {}
    if not isinstance(ctrs, dict):
        sys.exit(1)
    for cid, meta in ctrs.items():
        if is_own(cid) or not isinstance(meta, dict):
            continue
        for key in ("IPv4Address", "IPv6Address"):
            val = (meta.get(key) or "").strip()
            if not val:
                continue
            reused.add(ipaddress.ip_interface(val).ip.compressed)
kept = [a for a in saved if ipaddress.ip_address(a).compressed not in reused]
print(",".join(kept), end="")
' 2>>"$DETAIL_LOG"
}

FOREIGN_SESSION_COUNT="0"

# Append foreign session diagnostics (count, application_name, whether address is a cell's)
# ONLY to the root-only detail log (0600), never to public CI output.
log_foreign_db_sessions() {
  local cid="$1" eff_addrs="${2:-}" cnt="${3:-0}" rows=""
  {
    printf '>>> [foreign_db_sessions] pool=%s count=%s known_cell_addrs=%s\n' "$POOL" "$cnt" "${eff_addrs:-none}"
    rows="$(run_psql "$cid" postgres -t -A -F '|' -v app="$DB_APP_NAME" -v cell_addrs="$eff_addrs" <<'SQL'
SELECT
  COALESCE(application_name, ''),
  CASE
    WHEN client_addr IS NOT NULL
      AND NULLIF(:'cell_addrs', '') IS NOT NULL
      AND client_addr = ANY(string_to_array(:'cell_addrs', ',')::inet[])
      AND NOT (client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128')
    THEN 'yes'
    ELSE 'no'
  END,
  CASE
    WHEN client_addr IS NULL THEN 'local'
    WHEN client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128' THEN 'loopback'
    ELSE 'tcp'
  END
FROM pg_stat_activity
WHERE backend_type = 'client backend'
  AND datname = 'elsa'
  AND pid <> pg_backend_pid()
  AND NOT (client_addr IS NULL AND application_name = :'app')
  AND NOT (
    client_addr IS NOT NULL
    AND NULLIF(:'cell_addrs', '') IS NOT NULL
    AND client_addr = ANY(string_to_array(:'cell_addrs', ',')::inet[])
    AND NOT (client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128')
  )
ORDER BY pid;
SQL
)" || true
    if [ -n "$rows" ]; then
      local app_n is_cell tr_kind
      while IFS='|' read -r app_n is_cell tr_kind; do
        printf '  app=%s cell_addr=%s transport=%s\n' "$app_n" "$is_cell" "$tr_kind"
      done <<<"$rows"
    fi
  } >>"$DETAIL_LOG" 2>/dev/null || true
}

# Check whether any foreign client backend (not positively known as this move's own
# local Unix-socket client or a pool cell's non-loopback TCP IP on the DB network)
# is connected to 'elsa'. PostgreSQL internal workers (backend_type <> 'client backend')
# are ignored. Sets FOREIGN_SESSION_COUNT.
has_foreign_db_session() {
  local cid="$1" eff_addrs="${2:-}" cnt=""
  FOREIGN_SESSION_COUNT="0"
  cnt="$(run_psql "$cid" postgres -t -A -v app="$DB_APP_NAME" -v cell_addrs="$eff_addrs" <<'SQL'
SELECT COUNT(*)
FROM pg_stat_activity
WHERE backend_type = 'client backend'
  AND datname = 'elsa'
  AND pid <> pg_backend_pid()
  AND NOT (client_addr IS NULL AND application_name = :'app')
  AND NOT (
    client_addr IS NOT NULL
    AND NULLIF(:'cell_addrs', '') IS NOT NULL
    AND client_addr = ANY(string_to_array(:'cell_addrs', ',')::inet[])
    AND NOT (client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128')
  );
SQL
)" || return 2
  cnt="$(tr -d '[:space:]' <<<"$cnt")"
  [[ "$cnt" =~ ^[0-9]+$ ]] || return 2
  FOREIGN_SESSION_COUNT="$cnt"
  if [ "$cnt" != "0" ]; then return 0; fi
  return 1
}

# Fail closed if a foreign session/backup is active OR if the database/network lookup fails.
# Never triggers go_back (which would restart cells and reopen the pool during a backup).
refuse_if_foreign_session() {
  local db_cid="${1:-}" eff_addrs="" rc=0 GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  if [ -z "$db_cid" ]; then
    db_cid="$(single_running_cid "$DB_SVC")" || {
      CAN_GO_BACK=0
      fail_preflight "backup_check_failed" "Could not check for active database sessions on ${POOL}; refusing without changing the pool."
    }
  fi
  if ! refresh_cell_db_addrs "$db_cid"; then
    CAN_GO_BACK=0
    fail_preflight "backup_check_failed" "Could not inspect database network addresses for ${POOL}; refusing without changing the pool."
  fi
  if ! eff_addrs="$(filter_reused_cell_db_addrs "$db_cid")"; then
    CAN_GO_BACK=0
    fail_preflight "backup_check_failed" "Could not inspect database network containers for ${POOL}; refusing without changing the pool."
  fi
  has_foreign_db_session "$db_cid" "$eff_addrs" || rc=$?
  if [ "$rc" -eq 0 ]; then
    CAN_GO_BACK=0
    log_foreign_db_sessions "$db_cid" "$eff_addrs" "$FOREIGN_SESSION_COUNT"
    if [ -z "$eff_addrs" ]; then
      fail_preflight "backup_in_progress" "Active database session(s) on ${POOL} (count=${FOREIGN_SESSION_COUNT}) cannot be matched to known cell addresses (no cell addresses recorded); refusing without ending any session or changing the pool."
    fi
    fail_preflight "backup_in_progress" "Another database session or backup is active on ${POOL} (count=${FOREIGN_SESSION_COUNT}); refusing without ending any session or changing the pool. Retry after it finishes."
  elif [ "$rc" -eq 2 ]; then
    CAN_GO_BACK=0
    fail_preflight "backup_check_failed" "Could not check for active database sessions on ${POOL}; refusing without changing the pool."
  fi
}

# Conditionally terminate ONLY client sessions positively known as this move's own (local Unix
# socket with PGAPPNAME) or lingering pool-cell non-loopback TCP connections matching recorded
# non-reused DB-network addresses, ONLY when zero foreign sessions exist — checked and executed
# atomically in the SAME SQL statement. If any foreign or unidentified session exists, NOTHING
# is terminated (not even cell sessions) and the call returns immediately.
clear_elsa_sessions() {
  local cid="$1" eff_addrs="" res="" f_cnt="" t_cnt="" cnt="" try
  FOREIGN_SESSION_COUNT="0"
  eff_addrs="$(filter_reused_cell_db_addrs "$cid")" || return 1
  for try in 1 2 3 4 5; do
    res="$(run_psql "$cid" postgres -t -A -F '|' -v app="$DB_APP_NAME" -v cell_addrs="$eff_addrs" <<'SQL'
WITH foreign_sessions AS (
  SELECT pid
  FROM pg_stat_activity
  WHERE backend_type = 'client backend'
    AND datname = 'elsa'
    AND pid <> pg_backend_pid()
    AND NOT (client_addr IS NULL AND application_name = :'app')
    AND NOT (
      client_addr IS NOT NULL
      AND NULLIF(:'cell_addrs', '') IS NOT NULL
      AND client_addr = ANY(string_to_array(:'cell_addrs', ',')::inet[])
      AND NOT (client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128')
    )
)
SELECT
  (SELECT COUNT(*) FROM foreign_sessions) AS foreign_count,
  (
    SELECT COUNT(pg_terminate_backend(pid))
    FROM pg_stat_activity
    WHERE NOT EXISTS (SELECT 1 FROM foreign_sessions)
      AND backend_type = 'client backend'
      AND pid <> pg_backend_pid()
      AND (
        (datname IN ('elsa', 'postgres') AND client_addr IS NULL AND application_name = :'app')
        OR (
          datname = 'elsa'
          AND client_addr IS NOT NULL
          AND NULLIF(:'cell_addrs', '') IS NOT NULL
          AND client_addr = ANY(string_to_array(:'cell_addrs', ',')::inet[])
          AND NOT (client_addr <<= inet '127.0.0.0/8' OR client_addr <<= inet '::1/128')
        )
      )
  ) AS terminated_count;
SQL
)" || return 1
    res="$(tr -d '[:space:]' <<<"$res")"
    IFS='|' read -r f_cnt t_cnt <<<"$res"
    if [[ ! "$f_cnt" =~ ^[0-9]+$ ]] || [[ ! "$t_cnt" =~ ^[0-9]+$ ]]; then return 1; fi
    if [ "$f_cnt" != "0" ]; then
      FOREIGN_SESSION_COUNT="$f_cnt"
      log_foreign_db_sessions "$cid" "$eff_addrs" "$f_cnt"
      return 2
    fi
    cnt="$(run_psql "$cid" postgres -t -A -v app="$DB_APP_NAME" <<'SQL'
SELECT COUNT(*)
FROM pg_stat_activity
WHERE backend_type = 'client backend'
  AND pid <> pg_backend_pid()
  AND (
    datname = 'elsa'
    OR (datname = 'postgres' AND client_addr IS NULL AND application_name = :'app')
  );
SQL
)" || return 1
    cnt="$(tr -d '[:space:]' <<<"$cnt")"
    if [ "$cnt" = "0" ]; then return 0; fi
    if [ "$try" -lt 5 ]; then sleep 1; fi
  done
  return 1
}

require_clear_elsa_sessions() {
  local cid="$1" what="$2" rc=0
  clear_elsa_sessions "$cid" || rc=$?
  if [ "$rc" -eq 2 ]; then
    fail_stop "db_sessions_active" "Foreign or unidentified database session(s) on 'elsa' active (count=${FOREIGN_SESSION_COUNT}); terminated nothing and refusing to ${what}."
  elif [ "$rc" -ne 0 ]; then
    fail_stop "db_sessions_active" "Previous database sessions on 'elsa' are still active; refusing to ${what}."
  fi
}

# check_own: both cells of the pool are registered, whatever their status and the other pool; saves them the same way.
# check_open with 1: for a new move, which saves both registrations and needs both cells active. Going back
# registers both, so a cell that was offline before would come back with it.
gateway_cells() {
  local mode="$1" save_flag="${2:-0}" raw
  raw="$(admin_req GET /v1/admin/cells)" || return 1
  printf '%s' "$raw" | MODE="$mode" NEW_MOVE="$save_flag" POOL="$POOL" OTHER="$OTHER_POOL" C1="$CELL1" C2="$CELL2" CELLS_FILE="$CELLS_FILE" run_bounded "$CMD_TIMEOUT" python3 -c '
import json, os, sys
mode, pool, other, c1, c2 = (os.environ[k] for k in ("MODE", "POOL", "OTHER", "C1", "C2"))
all_cells = json.load(sys.stdin).get("cells", [])
actual = {c["cell_id"]: c for c in all_cells if c.get("pool") == pool}
assert set(actual.keys()) == {c1, c2}, "cell list mismatch"
keep = ("cell_id", "pool", "base_url", "region", "weight", "max_tenants")
if mode == "check_own":
    json.dump([{k: actual[cid][k] for k in keep if k in actual[cid]} for cid in (c1, c2)], sys.stdout, indent=2)
elif mode == "check_open":
    other_cells = {c["cell_id"]: c for c in all_cells if c.get("pool") == other}
    assert set(other_cells.keys()) == {f"{other}-cell-1", f"{other}-cell-2"}, "other pool incomplete"
    assert all(other_cells[cid].get("status") == "active" for cid in other_cells), "other pool not fully active"
    assert os.environ["NEW_MOVE"] != "1" or all(c.get("status") == "active" for c in actual.values()), "pool not fully active"
    json.dump([{k: actual[cid][k] for k in keep if k in actual[cid]} for cid in (c1, c2)], sys.stdout, indent=2)
else:
    saved = json.load(open(os.environ["CELLS_FILE"]))
    assert sorted(c["cell_id"] for c in saved) == sorted((c1, c2)), "saved registrations are not both cells, each once"
    expected = {c["cell_id"]: c for c in saved}
    for cid, exp in expected.items():
        got = actual[cid]; st = got.get("status")
        assert st == mode, f"{cid} status={st}, want {mode}"
        for k in ("pool", "base_url", "weight", "max_tenants"):
            assert got.get(k) == exp.get(k), f"{cid} {k} mismatch"
' > "${CELLS_FILE}.tmp.$$" 2>>"$DETAIL_LOG" || { rm -f "${CELLS_FILE}.tmp.$$"; return 1; }
  if [[ "$mode" =~ ^check_(open|own)$ ]] && { [ "$save_flag" = "1" ] || [ ! -f "$CELLS_FILE" ]; }; then
    chmod 600 "${CELLS_FILE}.tmp.$$" && mv "${CELLS_FILE}.tmp.$$" "$CELLS_FILE"
  else rm -f "${CELLS_FILE}.tmp.$$"; fi
}

detect_pool_state() {
  local raw st
  raw="$(admin_req GET /v1/admin/cells)" || { POOL_STATE="unknown"; return 0; }
  st="$(printf '%s' "$raw" | POOL="$POOL" C1="$CELL1" C2="$CELL2" run_bounded "$CMD_TIMEOUT" python3 -c '
import json, os, sys
pool, c1, c2 = os.environ["POOL"], os.environ["C1"], os.environ["C2"]
cs = {c["cell_id"]: c.get("status") for c in json.load(sys.stdin).get("cells", []) if c.get("pool") == pool}
if set(cs) == {c1, c2} and all(v == "active" for v in cs.values()): print("open")
elif set(cs) == {c1, c2} and all(v == "offline" for v in cs.values()): print("closed")
else: print("unknown")
' 2>>"$DETAIL_LOG" || echo unknown)"
  POOL_STATE="${st:-unknown}"
}

close_pool() {
  local first="${1:-$CELL1}" second c try
  if [ "$first" = "$CELL1" ]; then second="$CELL2"; else second="$CELL1"; fi
  POOL_STATE="unknown" CLOSE_TRIED=1
  for c in "$first" "$second"; do
    for try in 1 2 3; do
      if admin_req POST /v1/admin/cells/offline "{\"cell_id\":\"${c}\"}" >/dev/null; then break; fi
      if [ "$try" -lt 3 ] && [ "$CLOSE_RETRY_WAIT" -gt 0 ]; then sleep "$CLOSE_RETRY_WAIT"; fi
    done
    if [ "$c" = "$first" ]; then test_hook "after_one_offline"; fi
  done
  if gateway_cells "offline"; then POOL_STATE="closed"; return 0; fi
  POOL_STATE="unknown"; return 1
}

verify_backup() {
  [ -n "$2" ] && [ -f "$2" ] && [ -n "$3" ] && [ "$(run_bounded "$DUMP_LIMIT" sha256sum "$2" 2>>"$DETAIL_LOG" | cut -d' ' -f1)" = "$3" ] \
    && run_bounded "$DUMP_LIMIT" gunzip -c "$2" 2>>"$DETAIL_LOG" | run_bounded "$DUMP_LIMIT" docker exec -i "$1" timeout -k 10 "$DUMP_TIMEOUT" pg_restore -f /dev/null >/dev/null 2>>"$DETAIL_LOG"
}

# Writes a checked dump of the pool's database to $1 and its checksum to DUMP_SHA. Both sides
# of the dump pipeline keep FD 9 so a dump never writes after the deploy lock is free.
dump_database() {
  DUMP_SHA=""
  if run_bounded --keep-lock "$DUMP_LIMIT" docker exec "$DB_CID" env PGAPPNAME="$DB_APP_NAME" timeout -k 10 "$DUMP_TIMEOUT" pg_dump --lock-wait-timeout=10000 -U elsa -d elsa -Fc -Z0 2>>"$DETAIL_LOG" \
      | run_bounded --keep-lock "$DUMP_LIMIT" gzip -6 > "$1" 2>>"$DETAIL_LOG" \
    && chmod 600 "$1" && DUMP_SHA="$(run_bounded "$DUMP_LIMIT" sha256sum "$1" 2>>"$DETAIL_LOG" | cut -d' ' -f1)" && verify_backup "$DB_CID" "$1" "$DUMP_SHA"; then return 0; fi
  rm -f "$1"; return 1
}

check_space() {
  local db_bytes bak_bytes=0 need_kib min_kib avail_bak avail_db GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  db_bytes="$(run_psql "$1" postgres -t -A <<<"SELECT COALESCE((SELECT pg_database_size('elsa') FROM pg_database WHERE datname = 'elsa'), 0);")" || return 1
  if [ -n "${BACKUP_FILE:-}" ] && [ -f "${BACKUP_FILE:-}" ]; then bak_bytes="$(wc -c < "$BACKUP_FILE" | tr -d ' ')"; fi
  [[ "$db_bytes" =~ ^[0-9]+$ && "$bak_bytes" =~ ^[0-9]+$ ]] || return 1
  if [ "$bak_bytes" -gt "$db_bytes" ]; then db_bytes="$bak_bytes"; fi
  need_kib=$(( (db_bytes * 3 + 1023) / 1024 )); min_kib=$(( MIN_FREE_MIB * 1024 ))
  if [ "$need_kib" -lt "$min_kib" ]; then need_kib="$min_kib"; fi
  avail_bak="$(run_bounded "$CMD_TIMEOUT" df -Pk "$STATE_DIR" 2>>"$DETAIL_LOG" | awk 'NR==2 {print $4}')"
  avail_db="$(run_bounded "$CMD_TIMEOUT" docker exec "$1" df -Pk /var/lib/postgresql/data 2>>"$DETAIL_LOG" | awk 'NR==2 {print $4}')"
  [[ "$avail_bak" =~ ^[0-9]+$ && "$avail_db" =~ ^[0-9]+$ ]] && [ "$avail_bak" -ge "$need_kib" ] && [ "$avail_db" -ge "$need_kib" ]
}

assert_pool_stopped() {
  if ! inspect_pool_stopped; then
    if [ "$STOP_CHECK_REASON" = "query" ]; then
      fail_stop "verify_stopped" "Could not query ${STOP_CHECK_SVC}."
    elif [ "$STOP_CHECK_REASON" = "inspect" ]; then
      fail_stop "verify_stopped" "Could not inspect ${STOP_CHECK_SVC}."
    else
      fail_stop "still_running" "${STOP_CHECK_SVC} is still running; refusing to run old and new cells together."
    fi
  fi
}

check_cell_healthy() {
  local svc="$1" body=""
  body="$(run_bounded "$CMD_TIMEOUT" "${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>>"$DETAIL_LOG")" || return 1
  printf '%s' "$body" | run_bounded "$CMD_TIMEOUT" python3 -c 'import json,sys; h=json.load(sys.stdin); assert h.get("ready") is True' 2>/dev/null
}

# Reads flows.channel and flows.seq from a cell's /internal/brain/v1/health. Prints "<channel> <seq>".
read_cell_flows() {
  local svc="$1" body=""
  body="$(run_bounded "$CMD_TIMEOUT" "${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>>"$DETAIL_LOG")" || return 1
  printf '%s' "$body" | run_bounded "$CMD_TIMEOUT" python3 -c '
import json, re, sys
h = json.load(sys.stdin)
f = h.get("flows")
if not isinstance(f, dict): sys.exit(1)
ch, seq = f.get("channel"), f.get("seq")
if not isinstance(ch, str) or not re.fullmatch(r"[a-z0-9-]+", ch): sys.exit(1)
if not isinstance(seq, int) or isinstance(seq, bool) or seq < 0: sys.exit(1)
print(f"{ch} {seq}")
' 2>/dev/null
}

# After restore, wait within $deadline until BOTH cells show a fresh flow-store check
# after their own container start (host clock), no last_failure, same channel, seq >= FLOW_SEQ.
RESTORE_FLOW_REASON=""
check_cell_flows_fresh() {
  local svc="$1" cid="" started="" body="" res=""
  cid="$(single_running_cid "$svc")" || { RESTORE_FLOW_REASON="${svc}: not running"; return 1; }
  started="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.StartedAt}}' "$cid" </dev/null 2>>"$DETAIL_LOG")" || { RESTORE_FLOW_REASON="${svc}: unreadable StartedAt"; return 1; }
  body="$(run_bounded "$CMD_TIMEOUT" "${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>>"$DETAIL_LOG")" || { RESTORE_FLOW_REASON="${svc}: health unreadable"; return 1; }
  res="$(printf '%s' "$body" | STARTED_AT="$started" WANT_CH="$FLOW_CHANNEL" WANT_SEQ="$FLOW_SEQ" run_bounded "$CMD_TIMEOUT" python3 -c '
import datetime, json, os, re, sys
def parse_ts(s):
    if not isinstance(s, str) or not s: return None
    m = re.fullmatch(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:\d{2})", s.strip())
    if not m: return None
    frac = (m.group(2) or "0")[:6].ljust(6, "0")
    tz = "+00:00" if m.group(3) == "Z" else m.group(3)
    return datetime.datetime.fromisoformat(f"{m.group(1)}.{frac}{tz}").astimezone(datetime.timezone.utc)
st = parse_ts(os.environ["STARTED_AT"])
if st is None: print("invalid container StartedAt"); sys.exit(1)
h = json.load(sys.stdin)
f = h.get("flows")
if not isinstance(f, dict): print("health has no flows object"); sys.exit(1)
chk = parse_ts(f.get("checked_at"))
if chk is None: print("checked_at is null/missing (flow store not checked yet)"); sys.exit(1)
if chk <= st: print("checked_at is not later than container start"); sys.exit(1)
lf = f.get("last_failure")
if lf is not None: print(f"last_failure={lf}"); sys.exit(1)
got_ch = f.get("channel")
want_ch = os.environ["WANT_CH"]
if got_ch != want_ch: print(f"channel={got_ch} != {want_ch}"); sys.exit(1)
seq = f.get("seq")
want_seq = int(os.environ["WANT_SEQ"])
if not isinstance(seq, int) or isinstance(seq, bool) or seq < want_seq: print(f"seq={seq} < {want_seq}"); sys.exit(1)
print("ok")
' 2>/dev/null)" || { RESTORE_FLOW_REASON="${svc}: ${res:-invalid health JSON}"; return 1; }
  return 0
}

wait_restore_flows_fresh() {
  local svc1="$1" svc2="$2" deadline="$3"
  while :; do
    if check_cell_flows_fresh "$svc1" && check_cell_flows_fresh "$svc2"; then return 0; fi
    if [ "$SECONDS" -ge "$deadline" ]; then return 1; fi
    sleep 2
  done
}

# Fetches the current signed flow index for $POOL into FLOW_INDEX_RAW and prints which source was used.
# Production/loopback relay URLs read the signed relay; ONLY the rehearsal's exact internal address
# (http://flow-relay-<pool>:8080/v1/lite/flow-store) may read the database copy. Any empty or
# malformed URL refuses (C-3).
FLOW_INDEX_RAW=""
fetch_flow_index() {
  local ch="$1" mode="${2:-preflight}"
  local relay_url relay_kid relay_key rehearsal_url="http://flow-relay-${POOL}:8080/v1/lite/flow-store"
  FLOW_INDEX_RAW=""
  relay_url="$(get_kv "$ENV_FILE" "FLOWS_${POOL_UPPER}_RELAY_URL")"
  relay_kid="$(get_kv "$ENV_FILE" "FLOWS_${POOL_UPPER}_RELAY_KEY_ID")"
  relay_key="$(get_kv "$ENV_FILE" "FLOWS_${POOL_UPPER}_RELAY_KEY")"
  if [[ "$relay_url" =~ ^https://[a-z0-9.-]+(:[0-9]+)?/v1/lite/flow-store$ ]] \
     || [[ "$relay_url" =~ ^http://127\.0\.0\.1:[0-9]+/v1/lite/flow-store$ ]]; then
    if [ -z "$relay_kid" ] || [ -z "$relay_key" ]; then
      if [ "$mode" = "preflight" ]; then
        fail_preflight "flow_manifest_mismatch" "Flow relay credentials missing for ${POOL}; refusing before closing."
      fi
      return 1
    fi
    echo ">>> [${POOL}] Flow index source: relay (${relay_url})"
    FLOW_INDEX_RAW="$(printf '%s:%s' "$relay_kid" "$relay_key" | RELAY_URL="$relay_url" CHANNEL="$ch" run_bounded "$CMD_TIMEOUT" python3 -c '
import base64, hmac, os, re, sys, time, urllib.request
m = re.match(r"^([a-z0-9-]{1,32}):([A-Za-z0-9_-]{43})$", sys.stdin.read().strip())
if not m: sys.exit(1)
kid, raw = m.group(1), base64.urlsafe_b64decode(m.group(2) + "=")
ch = os.environ["CHANNEL"]
path = f"/v1/lite/flow-store/{ch}/index.json"
url = os.environ["RELAY_URL"].rstrip("/").removesuffix("/v1/lite/flow-store") + path
ts = str(int(time.time() * 1000))
sig = hmac.new(raw, f"tamma-flow-relay:v1\nGET\n{path}\n{ts}\n{kid}\n".encode(), "sha256").hexdigest()
class NoRedir(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a): return None
req = urllib.request.Request(url, headers={"x-tamma-flow-relay-kid": kid, "x-tamma-flow-relay-ts": ts, "x-tamma-flow-relay-sig": sig, "user-agent": "tamma-brain-deploy"})
with urllib.request.build_opener(NoRedir).open(req, timeout=10) as r:
    data = r.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024: sys.exit(1)
    sys.stdout.write(data.decode("utf-8"))
' 2>>"$DETAIL_LOG")" || {
      if [ "$mode" = "preflight" ]; then
        fail_preflight "flow_manifest_mismatch" "Could not read current flow index from relay for ${POOL}; refusing before closing."
      fi
      return 1
    }
  elif [ "$relay_url" = "$rehearsal_url" ]; then
    echo ">>> [${POOL}] Flow index source: database (rehearsal relay ${rehearsal_url})"
    FLOW_INDEX_RAW="$(printf 'SELECT "SerializedValue" FROM "Elsa"."KeyValuePairs" WHERE "Id" IN (\x27tamma:brain-flows:%s:index\x27, \x27tamma:brain-flows:test-store:%s:index\x27) ORDER BY CASE WHEN "Id" = \x27tamma:brain-flows:%s:index\x27 THEN 0 ELSE 1 END LIMIT 1;\n' "$ch" "$ch" "$ch" \
      | run_psql "$DB_CID" elsa -t -A)" || {
      if [ "$mode" = "preflight" ]; then
        fail_preflight "flow_manifest_mismatch" "Could not read current flow index from database for ${POOL}; refusing before closing."
      fi
      return 1
    }
  else
    if [ "$mode" = "preflight" ]; then
      fail_preflight "flow_relay_url_invalid" "FLOWS_${POOL_UPPER}_RELAY_URL is empty or invalid for ${POOL}; refusing before closing."
    fi
    return 1
  fi
  if [ -z "$FLOW_INDEX_RAW" ]; then
    if [ "$mode" = "preflight" ]; then
      fail_preflight "flow_manifest_mismatch" "Current flow index is missing for ${POOL}; refusing before closing."
    fi
    return 1
  fi
  return 0
}

# The list number in FLOW_INDEX_RAW; nothing for a list that is not this channel's list for the cells.
flow_index_seq() {
  printf '%s' "$FLOW_INDEX_RAW" | WANT_CH="${FLOW_CHANNEL:-}" run_bounded "$CMD_TIMEOUT" python3 -c '
import base64, json, os, sys
env = json.load(sys.stdin)
b64 = env["payload"]
doc = json.loads(base64.urlsafe_b64decode(b64 + "=" * (-len(b64) % 4)).decode("utf-8"))
want = os.environ["WANT_CH"]
if env.get("schema") != "tamma.signed-flow-index.v1" or doc.get("schema") != "tamma.flow-index.v1": sys.exit(1)
if doc.get("target") != "brain" or (want and doc.get("channel") != want): sys.exit(1)
seq = doc["seq"]
if not isinstance(seq, int) or isinstance(seq, bool) or seq < 0: sys.exit(1)
print(seq)
' 2>/dev/null
}

# Runs a function whose commands may take no longer than what is left until the deadline (in SECONDS).
within_deadline() {
  local rem=$(( $1 - SECONDS )); shift
  if [ "$rem" -lt 1 ]; then return 1; fi
  local CMD_TIMEOUT="$CMD_TIMEOUT"
  if [ "$rem" -lt "$CMD_TIMEOUT" ]; then CMD_TIMEOUT="$rem"; fi
  "$@"
}

# Reads /internal/brain/v1/manifest from a running cell with bounded retries within
# MANIFEST_TIMEOUT. Each try has per-try limit MANIFEST_TRY_TIMEOUT (default 30s), tries
# run strictly sequentially, and failed tries wait at least MANIFEST_RETRY_INTERVAL (default 3s).
# Accepts only HTTP 200 (curl -f) with a valid JSON object containing flows and flow_store,
# verifies the container ID did not change mid-read, and prints elapsed seconds. Sets CELL_MANIFEST_RAW.
# An optional second argument is the deadline (in SECONDS) that several reads share.
is_manifest() {
  run_bounded "$CMD_TIMEOUT" python3 -c 'import json,sys; d=json.load(sys.stdin); assert isinstance(d,dict) and isinstance(d.get("flows"),list) and isinstance(d.get("flow_store"),dict)' 2>/dev/null
}
CELL_MANIFEST_RAW=""
read_cell_manifest() {
  local svc="$1" read_start=$SECONDS deadline="${2:-$(( SECONDS + MANIFEST_TIMEOUT ))}" cid1="" cid2="" body="" rem=0 try_secs=0 exec_limit=0 elapsed=0
  CELL_MANIFEST_RAW=""
  while :; do
    rem=$((deadline - SECONDS))
    if [ "$rem" -lt 1 ]; then
      elapsed=$((SECONDS - read_start))
      echo "manifest_read_secs cell=${svc} secs=${elapsed}"
      return 1
    fi
    try_secs="$MANIFEST_TRY_TIMEOUT"
    if [ "$try_secs" -gt "$rem" ]; then try_secs="$rem"; fi
    exec_limit=$((try_secs + 5))
    cid1="$(within_deadline "$deadline" single_running_cid "$svc" || true)"
    rem=$((deadline - SECONDS))
    if [ -n "$cid1" ] && [ "$rem" -ge 1 ]; then
      if [ "$try_secs" -gt "$rem" ]; then try_secs="$rem"; exec_limit=$((try_secs + 5)); fi
      # A read that ended with an error does not count, even if what came looks complete.
      if ! body="$(run_bounded "$exec_limit" "${DC[@]}" exec -T "$svc" curl --http2-prior-knowledge -fsS --max-time "$try_secs" http://localhost:8080/internal/brain/v1/manifest </dev/null 2>>"$DETAIL_LOG")"; then body=""; fi
      if [ -n "$body" ] && printf '%s' "$body" | within_deadline "$deadline" is_manifest; then
        cid2="$(within_deadline "$deadline" single_running_cid "$svc" || true)"
        if [ -n "$cid2" ] && [ "$cid2" = "$cid1" ] && [ "$SECONDS" -le "$deadline" ]; then
          CELL_MANIFEST_RAW="$body"
          elapsed=$((SECONDS - read_start))
          echo "manifest_read_secs cell=${svc} secs=${elapsed}"
          return 0
        fi
      fi
    fi
    rem=$((deadline - SECONDS))
    if [ "$rem" -le "$MANIFEST_RETRY_INTERVAL" ]; then
      elapsed=$((SECONDS - read_start))
      echo "manifest_read_secs cell=${svc} secs=${elapsed}"
      return 1
    fi
    sleep "$MANIFEST_RETRY_INTERVAL"
  done
}

# Preflight check C (C-1, C-2, C-3, C-4): compares both cells' loaded manifests (and the other
# pool's manifests) against the current flow index: every enabled version <= active must be
# loaded on this pool or proven loaded on the other pool with pools excluding this pool; unknown
# requires refuse; prints newly startable versions and writes the pre-move loaded snapshot.
FLOW_SNAPSHOT_JSON=""
check_startable_flows() {
  local cur_eng="$1" tgt_eng="$2" ch="$3"
  local m1_raw="" m2_raw="" o1_raw="" o2_raw="" out="" snap_tmp="" rc=0 read_end=0
  fetch_flow_index "$ch" "preflight"
  read_end=$(( SECONDS + MANIFEST_TIMEOUT ))  # shared by all four reads
  read_cell_manifest "$CELL1" "$read_end" || fail_preflight "flow_manifest_mismatch" "Could not read manifest from ${CELL1}; pool ${POOL} was not touched and remains open."
  m1_raw="$CELL_MANIFEST_RAW"
  read_cell_manifest "$CELL2" "$read_end" || fail_preflight "flow_manifest_mismatch" "Could not read manifest from ${CELL2}; pool ${POOL} was not touched and remains open."
  m2_raw="$CELL_MANIFEST_RAW"
  read_cell_manifest "${OTHER_POOL}-cell-1" "$read_end" || fail_preflight "flow_manifest_mismatch" "Could not read manifest from ${OTHER_POOL}-cell-1; pool ${POOL} was not touched and remains open."
  o1_raw="$CELL_MANIFEST_RAW"
  read_cell_manifest "${OTHER_POOL}-cell-2" "$read_end" || fail_preflight "flow_manifest_mismatch" "Could not read manifest from ${OTHER_POOL}-cell-2; pool ${POOL} was not touched and remains open."
  o2_raw="$CELL_MANIFEST_RAW"
  snap_tmp="${STATE_DIR}/.flows-${POOL}.tmp.$$"
  out="$(printf '%s\0%s\0%s\0%s\0%s' "$FLOW_INDEX_RAW" "$m1_raw" "$m2_raw" "$o1_raw" "$o2_raw" \
    | POOL="$POOL" OTHER_POOL="$OTHER_POOL" CUR_ENG="$cur_eng" TGT_ENG="$tgt_eng" CHANNEL="$ch" UNEXP_SCRIPT="$UNEXPECTED_RUNS_SCRIPT" SNAP_OUT="$snap_tmp" \
    run_bounded "$CMD_TIMEOUT" python3 -c '
import base64, hashlib, json, os, re, sys
pool, other_pool = os.environ["POOL"], os.environ["OTHER_POOL"]
cur_e, tgt_e, ch = int(os.environ["CUR_ENG"]), int(os.environ["TGT_ENG"]), os.environ["CHANNEL"]
pub = set()
unexp = os.environ.get("UNEXP_SCRIPT", "")
if unexp and os.path.isfile(unexp):
    txt = open(unexp, encoding="utf-8").read()
    m = re.search(r"# BEGIN PUBLIC_DEFINITION_IDS(.*?)# END PUBLIC_DEFINITION_IDS", txt, re.S)
    if m: pub = set(re.findall(r"\"([^\"]+)\"", m.group(1)))
def clean(fid): return fid if (not pub or fid in pub) else "<other>"
def sv(s):
    parts = s.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts): raise ValueError("semver")
    return tuple(int(p) for p in parts)
def req_engine(reqs):
    if not isinstance(reqs, dict) or any(k != "engine" for k in reqs): return None
    need = reqs.get("engine")
    if need is None: return 1
    if not isinstance(need, str) or not need.startswith(">="): return None
    parts = need[2:].split(".")
    if not all(p.isdigit() for p in parts): return None
    nums = [int(p) for p in parts]
    return (nums[0] + 1) if any(x > 0 for x in nums[1:]) else nums[0]
raw_idx, raw_m1, raw_m2, raw_o1, raw_o2 = sys.stdin.buffer.read().decode("utf-8", "replace").split("\0")
try:
    env = json.loads(raw_idx)
    if env.get("schema") != "tamma.signed-flow-index.v1": raise ValueError("envelope")
    b64 = env["payload"]
    doc = json.loads(base64.urlsafe_b64decode(b64 + "=" * (-len(b64) % 4)).decode("utf-8"))
    if doc.get("schema") != "tamma.flow-index.v1" or doc.get("target") != "brain" or doc.get("channel") != ch:
        raise ValueError("index header")
    seq = doc["seq"]
    flows = doc["flows"]
    m1, m2, o1, o2 = json.loads(raw_m1), json.loads(raw_m2), json.loads(raw_o1), json.loads(raw_o2)
except Exception as e:
    print(f"mismatch: unreadable index or manifest ({type(e).__name__})"); sys.exit(11)
def loaded_map(m, label, want_pool, check_seq=True):
    fs = m.get("flow_store") or {}
    fs_ch, fs_seq = fs.get("channel"), fs.get("seq")
    if fs_ch != ch or (check_seq and fs_seq != seq):
        print(f"mismatch: {label} flow_store ({fs_ch}, seq={fs_seq}) != index ({ch}, seq={seq})"); sys.exit(11)
    out = {}
    for item in m.get("flows") or []:
        pools = item.get("pools")
        if pools and want_pool not in pools: continue
        out[(item["flow_id"], item["version"])] = (item["sha256"], list(pools) if isinstance(pools, list) else [])
    return out
l1, l2 = loaded_map(m1, "cell-1", pool), loaded_map(m2, "cell-2", pool)
if l1 != l2:
    print("mismatch: pool cells disagree on loaded flows/hashes"); sys.exit(11)
ol1, ol2 = loaded_map(o1, f"{other_pool}-cell-1", other_pool, check_seq=False), loaded_map(o2, f"{other_pool}-cell-2", other_pool, check_seq=False)
left_out = {}
for m_obj in (m1, m2):
    for lo in (m_obj.get("flow_store") or {}).get("left_out") or []:
        key = (lo.get("flow_id"), lo.get("version"))
        if key not in left_out and lo.get("reason"):
            left_out[key] = lo.get("reason")
idx_allowed = {}
enabled_map = {}
problems = []
for fid, meta in sorted(flows.items()):
    enabled = meta.get("enabled", True)
    enabled_map[fid] = bool(enabled)
    act_str = meta.get("active")
    act = sv(act_str)
    for ver_str, vmeta in sorted((meta.get("versions") or {}).items(), key=lambda kv: sv(kv[0])):
        v = sv(ver_str)
        if v > act: continue
        vsha = vmeta["sha256"]
        idx_allowed[(fid, ver_str)] = vsha
        if not enabled: continue
        re_n = req_engine(vmeta.get("requires") or {})
        tag = "active" if v == act else "below-active"
        if re_n is None:
            problems.append(f"{clean(fid)}@{ver_str}({tag},unknown-requires,{vsha[:12]})")
            continue
        if (fid, ver_str) in l1:
            if l1[(fid, ver_str)][0] != vsha:
                print(f"mismatch: loaded {clean(fid)}@{ver_str} sha256 differs from index"); sys.exit(11)
            continue
        if cur_e < re_n <= tgt_e:
            problems.append(f"{clean(fid)}@{ver_str}({tag},e>={re_n},{vsha[:12]})")
            continue
        # Only accepted reason for an enabled version <= active not loaded here: proven for the other pool.
        in_o1, in_o2 = ol1.get((fid, ver_str)), ol2.get((fid, ver_str))
        if in_o1 and in_o2 and in_o1[0] == vsha and in_o2[0] == vsha and in_o1[1] and pool not in in_o1[1] and in_o2[1] and pool not in in_o2[1]:
            continue
        lo_reason = left_out.get((fid, ver_str))
        reason_part = f"not-loaded,left_out={lo_reason}" if lo_reason else "not-loaded"
        problems.append(f"{clean(fid)}@{ver_str}({tag},{reason_part},{vsha[:12]})")
for key, (sha, _pools) in sorted(l1.items()):
    if key not in idx_allowed:
        print(f"mismatch: loaded {clean(key[0])}@{key[1]} is not at or below active in index"); sys.exit(11)
    if idx_allowed[key] != sha:
        print(f"mismatch: loaded {clean(key[0])}@{key[1]} sha256 differs from index"); sys.exit(11)
if problems:
    print(f"newly startable flows ({pool}, engine {cur_e}->{tgt_e}, channel={ch}, seq={seq}): " + ", ".join(problems))
    sys.exit(10)
snap = {
    "channel": ch,
    "seq": seq,
    "pool": pool,
    "enabled": enabled_map,
    "loaded": [{"flow_id": k[0], "version": k[1], "sha256": v[0], "enabled": enabled_map.get(k[0], True)} for k, v in sorted(l1.items())],
}
snap["checksum"] = hashlib.new("sha256", json.dumps(snap, sort_keys=True).encode()).hexdigest()  # read by flow_snapshot_ok
with open(os.environ["SNAP_OUT"], "w", encoding="utf-8") as sf:
    json.dump(snap, sf, sort_keys=True)
print(f"newly startable flows ({pool}, engine {cur_e}->{tgt_e}, channel={ch}, seq={seq}): none")
' 2>>"$DETAIL_LOG")" || rc=$?
  if [ -n "$out" ]; then echo ">>> [${POOL}] ${out}"; fi
  if [ "$rc" -eq 10 ]; then
    rm -f "$snap_tmp"
    fail_preflight "newly_startable_flows" "Refusing ${ACTION} of ${POOL}: ${out}. Nothing was changed."
  elif [ "$rc" -ne 0 ]; then
    rm -f "$snap_tmp"
    fail_preflight "flow_manifest_mismatch" "Refusing ${ACTION} of ${POOL}: ${out:-flow manifest comparison failed}. Nothing was changed."
  fi
  FLOW_SNAPSHOT_JSON="$(cat "$snap_tmp" 2>/dev/null || true)"
  rm -f "$snap_tmp"
  if [ -z "$FLOW_SNAPSHOT_JSON" ]; then
    fail_preflight "flow_manifest_mismatch" "Pre-move loaded flow snapshot is empty for ${POOL}; refusing before closing."
  fi
  # The list may have become newer since the cells' health was read.
  raise_flow_seq "$(sed -nE 's/.*"seq": ([0-9]+).*/\1/p' <<<"$FLOW_SNAPSHOT_JSON")" || fail_stop "write_move_file" "Could not write the pool move file on disk."
}

tag_of_image() {
  local s="$1"
  if [[ "$s" == *:*@sha256:* ]]; then s="${s%%@*}"; fi
  printf '%s' "${s##*:}"
}

# A stopped move that has left image and database of the old cells alone: they can simply start again.
nothing_changed_yet() { [ "$CELLS_STARTED" = "no" ] && [ -z "$PHASE" ] && [ -z "$DB_STATE" ]; }

# The dispatch that the move's state allows now, in NEXT_STEP, and what to do if it stops at the same
# place again, in IF_AGAIN. An unfinished move goes on with its own action. Before reopening has begun restore is
# possible, too, once there is a backup; until anything has changed, start_again.
# A reset is named only together with the backup that was made before it.
# STEP_FIRST is what has to be done before that, as "<do this>, then ".
# SAVED_STEP is the step of the move file as this attempt found it, for when it can't be read again: another image or action may be
# asked for by then.
NEXT_STEP="" IF_AGAIN="" SAVED_STEP_STOPS=0 STEP_FIRST="" SAVED_STEP=""
set_next_step() {
  local wf="run workflow \"Deploy Hetzner Docker Compose\" (.github/workflows/deploy-hetzner.yml) with"
  local restore_args="" same_args="" again_args="pool_upgrade_action=start_again, pool_upgrade_pool=${POOL}" bak="" tell=""
  restore_args="pool_upgrade_action=restore, pool_upgrade_pool=${POOL}, pool_upgrade_image_tag= (empty; restores saved tag $(tag_of_image "${OLD_IMAGE:-}")), pool_upgrade_restore_move_id=${MOVE_ID}"
  same_args="pool_upgrade_action=${MOVE_ACTION}, pool_upgrade_pool=${POOL}, pool_upgrade_image_tag=$(tag_of_image "${NEW_IMAGE:-}")"
  if [ -n "$BACKUP_FILE" ] && [ -n "$BACKUP_SHA256" ]; then bak="$(basename "$BACKUP_FILE")"; fi
  tell="tell the coordinator. The pool stays closed and nothing is lost: ${MOVE_ACTION}, phase ${PHASE:-none}, database work ${DB_STATE:-none}, image ${NEW_IMAGE_ID:-unknown} ($(tag_of_image "${NEW_IMAGE:-}"))"
  IF_AGAIN=""
  case "$MOVE_ACTION" in
    start_again)
      NEXT_STEP="Next step: repeat start_again: ${wf} ${again_args}"
      IF_AGAIN="If it stops here again: ${tell}" ;;
    restore)
      case "${DB_STATE}${PHASE}" in
        "")        NEXT_STEP="Next step: repeat the restore: ${wf} ${restore_args}" ;;
        restore)   NEXT_STEP="Next step: repeat the restore (its database work did not finish and begins again): ${wf} ${restore_args}" ;;
        db_done)   NEXT_STEP="Next step: repeat the restore (the backup is loaded already and is not loaded again; both cells are started again): ${wf} ${restore_args}" ;;
        *)         NEXT_STEP="Next step: repeat the restore (the backup is loaded already and is not loaded again): ${wf} ${restore_args}" ;;
      esac
      if [ -n "$DB_STATE" ] || [ -n "$PHASE" ]; then IF_AGAIN="If it stops here again: do not repeat it a third time, and ${tell}"; fi ;;
    reset_empty)
      if nothing_changed_yet; then
        NEXT_STEP="Next step: open the pool again on its old image, with its database as it was: ${wf} ${again_args}"
        IF_AGAIN="If it stops here again: ${tell}"
      elif [ -z "$bak" ]; then NEXT_STEP="Next step: ${tell}"
      elif [ "$PHASE" = "reopening" ]; then
        NEXT_STEP="Next step: continue the reset (the database is not emptied again; backup ${bak}): ${wf} ${same_args}"
        IF_AGAIN="If it stops here again: ${tell}"
      else
        NEXT_STEP="Next step: continue the reset ($([ -n "$DB_STATE" ] && echo "its database work begins again" || echo "the database is not emptied again"); backup ${bak}): ${wf} ${same_args}"
        IF_AGAIN="If it stops here again, or the database is to be as before: ${wf} ${restore_args}"
      fi ;;
    *)
      if [ -z "$PHASE" ] && [ "$CELLS_STARTED" != "no" ]; then
        NEXT_STEP="Next step: ${wf} ${restore_args}"
        IF_AGAIN="If it stops with unclean_stop: look at the log of the named cell, then repeat it with pool_upgrade_accept_unclean_stop=true"
      elif [ -z "$PHASE" ]; then
        NEXT_STEP="Next step: repeat the upgrade: ${wf} ${same_args}"
        IF_AGAIN="If it stops here again, open the pool on its old image: ${wf} ${again_args}"
      else
        NEXT_STEP="Next step: ${wf} ${same_args}"
        IF_AGAIN="If it stops here again: look at the log of the named cell, then run upgrade with a fixed newer image tag (restore is refused by now)"
      fi ;;
  esac
  # What stopped this attempt, or had to be accepted to come this far, is still there when the step comes to
  # the same check again. Finishing a reopening does not come to these checks, unless the saved tag has just shown
  # that it is not enough for that (SAVED_STEP_STOPS). Neither does start_again.
  if [[ "$NEXT_STEP" != *"${again_args}"* ]] && { [ "$PHASE" != "reopening" ] || [ "$SAVED_STEP_STOPS" = "1" ]; }; then
    if [ "$STOPPED_BY" = "unclean_stop" ] || [ "$UNCLEAN_ACCEPTED" = "1" ]; then
      NEXT_STEP="Next step: look at the log of the named cell first, then ${NEXT_STEP#Next step: }, pool_upgrade_accept_unclean_stop=true"
    fi
    if [ -n "$PHASE" ] && [ "$MOVE_ACTION" = "upgrade" ] && { [ "$STOPPED_BY" = "unexpected_runs" ] || [ "$UNEXPECTED_ACCEPTED" = "1" ]; }; then
      NEXT_STEP="${NEXT_STEP}, pool_upgrade_accept_unexpected_runs=true"
    fi
  fi
  NEXT_STEP="Next step: ${STEP_FIRST}${NEXT_STEP#Next step: }"
}

# Stops with the pool closed, and the same text for the run's summary page.
fail_post_move() {
  local step="$1" what="$2" cell_line="${3:-}"
  SUMMARY_PRINTED=1
  cat <<EOF
POOL_MOVE_SUMMARY_BEGIN
### Pool move stopped: \`${step}\`

${cell_line:+- Cell: \`${cell_line}\`
}- Status: pool \`${POOL}\` is still closed; nothing was lost (move \`${MOVE_ID}\`).
- ${NEXT_STEP}
${IF_AGAIN:+- ${IF_AGAIN}
}POOL_MOVE_SUMMARY_END
EOF
  fail_stop "$step" "${what} Pool ${POOL} is still CLOSED and nothing was lost. ${NEXT_STEP}${IF_AGAIN:+ | ${IF_AGAIN}}"
}

# Stops before this attempt has touched the pool. The next step is that of the saved move, whatever was asked for now.
# $3 is what has to be done before that.
fail_same_action() {
  local step="$1" what="$2" state="" saved=""
  STEP_FIRST="${3:-}"
  CAN_GO_BACK=0 GROUP_END=""
  detect_pool_state
  if [ "$POOL_STATE" = "closed" ]; then state="still CLOSED"; else state="not opened by this attempt (the gateway has it as ${POOL_STATE})"; fi
  if saved="$(load_state_file "$MOVE_FILE" && set_next_step && printf '%s' "$NEXT_STEP")"; then NEXT_STEP="$saved"
  elif [ -n "$SAVED_STEP" ]; then NEXT_STEP="Next step: ${STEP_FIRST}${SAVED_STEP#Next step: }"
  else set_next_step; fi
  IF_AGAIN="If it stops here again: do nothing by hand and tell the coordinator"
  SUMMARY_PRINTED=1
  printf '%s\n' "POOL_MOVE_SUMMARY_BEGIN" "### Pool move stopped: \`${step}\`" "" "- Status: pool \`${POOL}\` is ${state} (move \`${MOVE_ID:-unknown}\`)." "- ${NEXT_STEP}" "- ${IF_AGAIN}" "POOL_MOVE_SUMMARY_END"
  fail_stop "$step" "${what} Pool ${POOL} is ${state}. ${NEXT_STEP} | ${IF_AGAIN}"
}

fail_post_move_manifest_unreadable() {
  set_next_step
  fail_post_move "post_move_manifest_unreadable" "Could not read post-move manifest from $1 within ${MANIFEST_TIMEOUT}s." "$1"
}

# The step while the store or the cells' reading of it is the problem: starting the cells again makes them read it.
set_store_step() {
  set_next_step
  if [ "$MOVE_ACTION" = "upgrade" ] && [ -z "$PHASE" ]; then
    IF_AGAIN="If it stops here again: go back. ${NEXT_STEP#Next step: }"
    NEXT_STEP="Next step: make sure the flow store can be reached, then repeat the upgrade (both cells are started again): run workflow \"Deploy Hetzner Docker Compose\" (.github/workflows/deploy-hetzner.yml) with pool_upgrade_action=upgrade, pool_upgrade_pool=${POOL}, pool_upgrade_image_tag=$(tag_of_image "${NEW_IMAGE:-}")"
  fi
}

fail_post_move_index_unreadable() {
  set_store_step
  fail_post_move "post_move_index_unreadable" "Could not read the current flow list after ${MOVE_ACTION} for ${POOL}${1:+ ($1)}."
}

# The loaded flows differ from before the move. If a list was published meanwhile, it must be corrected
# first: the old cells would be refused with it as well.
fail_post_move_flows_changed() {
  local snap_seq="" now_seq=""
  set_next_step
  snap_seq="$(run_bounded "$CMD_TIMEOUT" python3 -c 'import json,sys; print(json.load(open(sys.argv[1],encoding="utf-8"))["seq"])' "$1" 2>/dev/null || true)"
  now_seq="$(flow_index_seq || true)"
  if [ -z "$snap_seq" ] || [ "$snap_seq" != "$now_seq" ]; then
    NEXT_STEP="Next step: publish a flow list with a higher number that has the same active versions, files and switched-on flows as list ${snap_seq:-unknown}, then ${NEXT_STEP#Next step: }"
  fi
  fail_post_move "post_move_flows_changed" "Loaded flows on ${POOL} after ${MOVE_ACTION} differ from the pre-move snapshot ($2)."
}

fail_post_move_flows_behind() {
  local now_seq=""
  set_store_step
  now_seq="$(flow_index_seq || true)"
  if [[ "$now_seq" =~ ^[0-9]+$ ]] && [ "$now_seq" -lt "${FLOW_SEQ:-0}" ]; then
    NEXT_STEP="Next step: publish a flow list with a number above ${FLOW_SEQ}, then ${NEXT_STEP#Next step: }"
  fi
  fail_post_move "post_move_flows_behind" "The ${POOL} cells did not take over the current flow list within ${MANIFEST_TIMEOUT}s ($1)."
}

# Compares two raw manifests with the pre-move snapshot and FLOW_INDEX_RAW; the finding is in
# POST_FLOWS_OUT. Returns 0 (as before the move), 10 (loaded flows differ), 11 (unreadable or cells
# disagree), 12 (index unreadable), 13 (a cell does not hold the current list).
POST_FLOWS_OUT=""
compare_post_move_flows() {
  local snap_file="$1" m1_raw="$2" m2_raw="$3" ch="$4" rc=0
  POST_FLOWS_OUT="$(printf '%s\0%s\0%s\0%s' "$(cat "$snap_file")" "$m1_raw" "$m2_raw" "$FLOW_INDEX_RAW" \
    | POOL="$POOL" ACTION="$MOVE_ACTION" CHANNEL="$ch" UNEXP_SCRIPT="$UNEXPECTED_RUNS_SCRIPT" \
    run_bounded "$CMD_TIMEOUT" python3 -c '
import base64, json, os, re, sys
pool, action, ch = os.environ["POOL"], os.environ["ACTION"], os.environ["CHANNEL"]
pub = set()
unexp = os.environ.get("UNEXP_SCRIPT", "")
if unexp and os.path.isfile(unexp):
    txt = open(unexp, encoding="utf-8").read()
    m = re.search(r"# BEGIN PUBLIC_DEFINITION_IDS(.*?)# END PUBLIC_DEFINITION_IDS", txt, re.S)
    if m: pub = set(re.findall(r"\"([^\"]+)\"", m.group(1)))
def clean(fid): return fid if (not pub or fid in pub) else "<other>"
raw_snap, raw_m1, raw_m2, raw_idx = sys.stdin.buffer.read().decode("utf-8", "replace").split("\0")
try:
    snap = json.loads(raw_snap)
    m1, m2 = json.loads(raw_m1), json.loads(raw_m2)
except Exception as e:
    print(f"post-move flow check unreadable ({type(e).__name__})"); sys.exit(11)
try:
    if not raw_idx.strip(): raise ValueError("empty index")
    env = json.loads(raw_idx)
    if not isinstance(env, dict) or env.get("schema") != "tamma.signed-flow-index.v1": raise ValueError("envelope")
    b64 = env.get("payload")
    if not isinstance(b64, str) or not b64: raise ValueError("payload")
    doc = json.loads(base64.urlsafe_b64decode(b64 + "=" * (-len(b64) % 4)).decode("utf-8"))
    if not isinstance(doc, dict) or doc.get("schema") != "tamma.flow-index.v1" or doc.get("target") != "brain" or doc.get("channel") != ch:
        raise ValueError("index header")
    idx_seq = doc.get("seq")
    if not isinstance(idx_seq, int) or isinstance(idx_seq, bool): raise ValueError("seq")
    idx_flows = doc.get("flows")
    if not isinstance(idx_flows, dict) or not idx_flows: raise ValueError("empty flows")
    idx_enabled = {fid: bool(meta.get("enabled", True)) for fid, meta in idx_flows.items()}
except Exception as e:
    print(f"post-move flow index unreadable ({type(e).__name__})"); sys.exit(12)
def loaded_map(m, label):
    fs = m.get("flow_store") or {}
    fs_ch = fs.get("channel")
    if fs_ch != ch:
        print(f"{label} channel={fs_ch} != {ch}"); sys.exit(11)
    out = {}
    for item in m.get("flows") or []:
        pools = item.get("pools")
        if pools and pool not in pools: continue
        out[(item["flow_id"], item["version"])] = item["sha256"]
    return out
l1, l2 = loaded_map(m1, "cell-1"), loaded_map(m2, "cell-2")
seqs = [(m.get("flow_store") or {}).get("seq") for m in (m1, m2)]
if seqs != [idx_seq, idx_seq]:
    print(f"cell-1 seq={seqs[0]}, cell-2 seq={seqs[1]}, current list seq={idx_seq}"); sys.exit(13)
if l1 != l2:
    print("post-move cells disagree on loaded flows/hashes"); sys.exit(11)
pre_all = {(x["flow_id"], x["version"]): x["sha256"] for x in snap.get("loaded") or []}
pre_en = dict(snap.get("enabled") or {})
added, changed, missing, newly_en, disabled_added = [], [], [], [], []
if action == "restore":
    for k, sha in sorted(l1.items()):
        if k not in pre_all: added.append(f"{clean(k[0])}@{k[1]}")
        elif pre_all[k] != sha: changed.append(f"{clean(k[0])}@{k[1]}")
    for k in sorted(pre_all):
        if k not in l1: missing.append(f"{clean(k[0])}@{k[1]}")
    for fid, was_en in sorted(pre_en.items()):
        if not was_en and idx_enabled.get(fid, False):
            newly_en.append(clean(fid))
else:
    for k, sha in sorted(l1.items()):
        if not idx_enabled.get(k[0], True):
            if k not in pre_all:
                disabled_added.append(f"{clean(k[0])}@{k[1]}")
            continue
        if k not in pre_all: added.append(f"{clean(k[0])}@{k[1]}")
        elif pre_all[k] != sha: changed.append(f"{clean(k[0])}@{k[1]}")
    for k in sorted(pre_all):
        if not idx_enabled.get(k[0], True): continue
        if k not in l1: missing.append(f"{clean(k[0])}@{k[1]}")
    for fid, was_en in sorted(pre_en.items()):
        if not was_en and idx_enabled.get(fid, False):
            newly_en.append(clean(fid))
a_s = ",".join(added) if added else "none"
c_s = ",".join(changed) if changed else "none"
m_s = ",".join(missing) if missing else "none"
e_s = ",".join(newly_en) if newly_en else "none"
off = [clean(fid) for fid, was_en in sorted(pre_en.items()) if was_en and not idx_enabled.get(fid, False)]
o_s = ",".join(off) if off else "none"
d_s = ",".join(disabled_added) if disabled_added else "none"
print(f"Post-move loaded flows ({action}): {len(l1)} loaded, added={a_s} changed={c_s} missing={m_s} newly_enabled={e_s} disabled_added={d_s} switched_off={o_s}")
if added or changed or missing or newly_en:
    sys.exit(10)
' 2>>"$DETAIL_LOG")" || rc=$?
  return "$rc"
}

# Post-start check (C-4): compares what the newly started cells ACTUALLY loaded against the
# pre-move snapshot saved before closing. On any missing snapshot (whatever the action),
# unreadable/unparseable current index, unexpected addition, hash change, missing version,
# newly enabled flow, or cell disagreement, refuses before opening the pool (pool stays closed).
# Both cells must also hold exactly the list the store has now, not one they kept from before.
# Both reads and the wait for the current list share MANIFEST_TIMEOUT.
LIST_END=""  # one limit for every comparison of this run, also a repeated one
VERIFIED_LIST=""  # "<channel> <number>" of the list that was compared
# A saved flow list that is damaged is as good as a missing one: the checksum it was written with must match.
flow_snapshot_ok() {
  run_bounded "$CMD_TIMEOUT" python3 -c '
import hashlib, json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
want = d.pop("checksum")
sys.exit(0 if hashlib.new("sha256", json.dumps(d, sort_keys=True).encode()).hexdigest() == want else 1)
' "$1" 2>/dev/null
}

# Prints the list number a manifest names, if it is one of channel $2.
manifest_seq() {
  run_bounded "$CMD_TIMEOUT" python3 -c '
import json, sys
s = json.load(sys.stdin).get("flow_store") or {}
if s.get("channel") == sys.argv[1] and type(s.get("seq")) is int: print(s["seq"])' "$2" <<<"$1" 2>/dev/null || true
}

verify_post_move_flows() {
  local snap_file="${STATE_DIR}/flows-${POOL}-${MOVE_ID}.json"
  local m1_raw="" m2_raw="" out="" eff_ch="" rc=0 deadline=0 behind="" svc="" h1="" h2="" seq=""
  if [ ! -f "$snap_file" ]; then
    fail_stop "post_move_flows_missing" "Pre-move loaded flow snapshot (${snap_file}) is missing; refusing to open ${POOL} after ${MOVE_ACTION}. See \"Whole-pool cell moves and recovery\" in docs/HETZNER-DEPLOYMENT.md."
  fi
  if ! flow_snapshot_ok "$snap_file"; then
    fail_stop "post_move_flows_missing" "Pre-move loaded flow snapshot (${snap_file}) is damaged; refusing to open ${POOL} after ${MOVE_ACTION}. See \"Whole-pool cell moves and recovery\" in docs/HETZNER-DEPLOYMENT.md."
  fi
  eff_ch="${FLOW_CHANNEL:-}"
  if [ -z "$eff_ch" ]; then
    eff_ch="$(run_bounded "$CMD_TIMEOUT" python3 -c 'import json,sys; d=json.load(open(sys.argv[1],encoding="utf-8")); c=d.get("channel"); assert isinstance(c,str) and c; print(c)' "$snap_file" 2>/dev/null || true)"
  fi
  if [ -z "$eff_ch" ]; then
    fail_stop "post_move_flows_missing" "Pre-move flow channel is missing for ${POOL}; refusing to open ${POOL} after ${MOVE_ACTION}."
  fi
  if [ -z "$LIST_END" ]; then LIST_END=$(( SECONDS + MANIFEST_TIMEOUT )); fi
  deadline="$LIST_END"
  while :; do
    # Read before the manifests: a cell that takes over a new list during its manifest shows here.
    h1="$(within_deadline "$deadline" read_cell_flows "$CELL1" || true)"
    h2="$(within_deadline "$deadline" read_cell_flows "$CELL2" || true)"
    { raise_flow_seq "${h1#"${eff_ch} "}" && raise_flow_seq "${h2#"${eff_ch} "}"; } || fail_stop "write_move_file" "Could not write the pool move file on disk."
    for svc in "$CELL1" "$CELL2"; do
      if ! read_cell_manifest "$svc" "$deadline"; then
        if [ -n "$behind" ]; then fail_post_move_flows_behind "$behind"; fi
        fail_post_move_manifest_unreadable "$svc"
      fi
      if [ "$svc" = "$CELL1" ]; then m1_raw="$CELL_MANIFEST_RAW"; else m2_raw="$CELL_MANIFEST_RAW"; fi
      raise_flow_seq "$(manifest_seq "$CELL_MANIFEST_RAW" "$eff_ch")" || fail_stop "write_move_file" "Could not write the pool move file on disk."
    done
    FLOW_INDEX_RAW=""
    if ! within_deadline "$deadline" fetch_flow_index "$eff_ch" "post"; then
      # Out of time during a repeated round: the cause is the one already seen, not the store.
      if [ -n "$behind" ] && [ "$SECONDS" -ge "$deadline" ]; then fail_post_move_flows_behind "$behind"; fi
      fail_post_move_index_unreadable
    fi
    seq="$(flow_index_seq || true)"
    raise_flow_seq "$seq" || fail_stop "write_move_file" "Could not write the pool move file on disk."
    rc=0
    compare_post_move_flows "$snap_file" "$m1_raw" "$m2_raw" "$eff_ch" || rc=$?
    out="$POST_FLOWS_OUT"
    if [ "$rc" -eq 0 ]; then
      if [ -z "$seq" ] || [ "$h1" != "${eff_ch} ${seq}" ] || [ "$h2" != "${eff_ch} ${seq}" ]; then
        rc=13; out="cell-1 health=${h1:-unreadable}, cell-2 health=${h2:-unreadable}, current list seq=${seq:-unreadable}"
      elif [ "$seq" -lt "${FLOW_SEQ:-0}" ]; then
        rc=13; out="the store has list ${seq}, but list ${FLOW_SEQ} was seen before"
      fi
    fi
    if [ -n "$out" ]; then echo ">>> [${POOL}] ${out}"; fi
    if [ "$rc" -ne 13 ]; then break; fi
    behind="$out"
    if [ $((deadline - SECONDS)) -le "$MANIFEST_RETRY_INTERVAL" ]; then fail_post_move_flows_behind "$behind"; fi
    # The cells' short health answer shows when they have the list; only then the long manifests again.
    seq="${FLOW_SEQ:-${seq:-0}}"
    while :; do
      sleep "$MANIFEST_RETRY_INTERVAL"
      if [ $((deadline - SECONDS)) -le "$MANIFEST_RETRY_INTERVAL" ]; then fail_post_move_flows_behind "$behind"; fi
      h1="$(within_deadline "$deadline" read_cell_flows "$CELL1" || true)"
      h2="$(within_deadline "$deadline" read_cell_flows "$CELL2" || true)"
      { raise_flow_seq "${h1#"${eff_ch} "}" && raise_flow_seq "${h2#"${eff_ch} "}"; } || fail_stop "write_move_file" "Could not write the pool move file on disk."
      if [ -n "$h1" ] && [ "$h1" = "$h2" ] && [[ "${h1##* }" =~ ^[0-9]+$ ]] && [ "${h1##* }" -ge "$seq" ]; then break; fi
    done
  done
  VERIFIED_LIST="${eff_ch} ${seq}"
  if [ "$rc" -eq 12 ]; then
    fail_post_move_index_unreadable "$out"
  elif [ "$rc" -ne 0 ]; then
    fail_post_move_flows_changed "$snap_file" "$out"
  fi
}

# Right before opening: the store still has the list that was compared, and both cells hold it.
list_still_current() {
  local seq="" h1="" h2="" ch="${VERIFIED_LIST% *}"
  within_deadline "$LIST_END" fetch_flow_index "${VERIFIED_LIST% *}" "post" >/dev/null || return 1
  seq="$(flow_index_seq)" || return 1
  raise_flow_seq "$seq" || return 1
  h1="$(within_deadline "$LIST_END" read_cell_flows "$CELL1" || true)"
  h2="$(within_deadline "$LIST_END" read_cell_flows "$CELL2" || true)"
  { raise_flow_seq "${h1#"${ch} "}" && raise_flow_seq "${h2#"${ch} "}"; } || return 1
  [ "${VERIFIED_LIST##* }" = "$seq" ] && [ "$seq" -ge "${FLOW_SEQ:-0}" ] && [ "$h1" = "$VERIFIED_LIST" ] && [ "$h2" = "$VERIFIED_LIST" ]
}

image_id() { run_bounded "$CMD_TIMEOUT" docker image inspect --format '{{.Id}}' "$1" 2>>"$DETAIL_LOG" || true; }

# What the compose file names for the pool's database: its image, or the volume with its data.
compose_db() {
  run_bounded "$CMD_TIMEOUT" "${DC[@]}" config --format json 2>>"$DETAIL_LOG" | python3 -c '
import json, sys
c = json.load(sys.stdin); s = c["services"][sys.argv[1]]
if sys.argv[2] == "image": print(s["image"])
else: print(*[c["volumes"][v["source"]]["name"] for v in s["volumes"] if v["type"] == "volume" and v["target"] == "/var/lib/postgresql/data"])' "$DB_SVC" "$1" 2>/dev/null
}

# Compose starts the database again together with the cells if the compose file names another image for it, and
# without that image on the host the cells would not start in a pool that is closed by then.
check_db_image() {
  local ref="" want="" have="" why="" GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  ref="$(compose_db image)" || ref=""
  have="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Image}}' "$DB_CID" 2>>"$DETAIL_LOG")" || have=""
  if [ -n "$ref" ]; then want="$(image_id "$ref")"; fi
  if [ -z "$ref" ] || [ -z "$have" ]; then why="Could not read which image ${DB_SVC} runs, or which one the Compose file names"
  elif [ -z "$want" ]; then why="The Compose file names ${ref} for ${DB_SVC}, which is not on the host or could not be read"
  elif [ "$want" != "$have" ]; then why="The Compose file names another image (${ref}) for ${DB_SVC} than the one it runs"
  else return 0; fi
  fail_preflight "preflight_db_image" "${why}. The pool was not closed and no container was changed. Finish one normal deploy first (\"Deploy Hetzner Docker Compose\" without a pool action), then start the move again."
}

# A move that has begun, and start_again, can't be refused for that: the compose file may have become newer since the pool
# was closed. They bring a missing image themselves, before they touch a container. If that fails the pool stays as it is.
fetch_db_image() {
  local ref=""
  ref="$(compose_db image)" || ref=""
  # A compose file that can't be read is refused by the checks that follow.
  if [ -z "$ref" ] || [ -n "$(image_id "$ref")" ]; then return 0; fi
  echo ">>> [${POOL}] Pulling ${ref}, the image of ${DB_SVC}, which is not on the host"
  if run_bounded --keep-lock "$DB_PULL_LIMIT" docker pull "$ref" >/dev/null 2>>"$DETAIL_LOG" && [ -n "$(image_id "$ref")" ]; then return 0; fi
  fail_same_action "pull_db_image" "Could not pull ${ref}, the image that the Compose file names for ${DB_SVC}. No container, setting or database was touched by this attempt." "make sure the image can be pulled, then "
}

# The pool's data is on the one volume that the Compose file names, and every container of its database has that volume,
# and nothing else, where its data is. DB_VOLUME keeps the volume's name and PostgreSQL's own number for the data on it, so
# that another volume, or other data under the same name, shows. A database that runs is asked for that number, and DB_CID is
# then the container that was looked at. With $1 = running it has to run; without it, it may be down. With $1 = before-start it is
# about to be started, which waits until it answers: the number is compared after that.
# What can't be read does not fit. DB_WHY says what doesn't.
DB_WHY="" VOLUME_FIRST="do nothing by hand and tell the coordinator; once the database has its own volume and data again, "
check_db_volume() {
  local vol="" cids="" cid="" info="" run="" n=0 up=0 up_cid="" id="" GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  vol="$(compose_db volume)" || vol=""
  DB_WHY="The Compose file could not be read, or does not name exactly one volume for the data of ${DB_SVC}"
  [[ "$vol" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || return 1
  DB_WHY="The Compose file names the volume ${vol} for ${DB_SVC}, but the data of ${POOL} is on ${DB_VOLUME%/*}"
  if [ -n "$DB_VOLUME" ] && [ "${DB_VOLUME%/*}" != "$vol" ]; then return 1; fi
  DB_WHY="The volume with the data of ${DB_SVC} (${vol}) is not there, or that could not be read"
  info="$(run_bounded "$CMD_TIMEOUT" docker volume inspect --format '{{.Name}}' "$vol" 2>>"$DETAIL_LOG")" || return 1
  [ "$info" = "$vol" ] || return 1
  DB_WHY="The data of ${DB_SVC} is not on the volume that the Compose file names (${vol}) and on that alone, or that could not be read"
  cids="$(service_cids all "$DB_SVC")" || return 1
  while IFS= read -r cid; do
    if [ -z "$cid" ]; then continue; fi
    info="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.Running}} {{json .Mounts}}' "$cid" 2>>"$DETAIL_LOG")" || return 1
    run="$(printf '%s' "$info" | run_bounded "$CMD_TIMEOUT" python3 -c '
import json, sys
run, mounts = sys.stdin.read().split(" ", 1)
data = "/var/lib/postgresql/data/"
at = [m for m in json.loads(mounts) if (m["Destination"].rstrip("/") + "/").startswith(data) or data.startswith(m["Destination"].rstrip("/") + "/")]
assert run in ("true", "false") and len(at) == 1 and (at[0]["Type"], at[0]["Name"], at[0]["Destination"] + "/") == ("volume", sys.argv[1], data)
print(run)' "$vol" 2>>"$DETAIL_LOG")" || return 1
    n=$((n + 1))
    if [ "$run" = "true" ]; then up=$((up + 1)) up_cid="$cid"; fi
  done <<<"$cids"
  if [ "${1:-}" = "before-start" ] || { [ "${1:-}" != "running" ] && [ "$up" -eq 0 ]; }; then
    DB_WHY="Nothing shows which volume the data of ${POOL} is on: no saved move names it, and ${DB_SVC} has no container"
    [ -n "$DB_VOLUME" ] || [ "$n" -gt 0 ] || return 1
    DB_WHY=""; return 0
  fi
  DB_WHY="There is not exactly one running container of ${DB_SVC}"
  [ "$up" -eq 1 ] || return 1
  DB_WHY="${DB_SVC} did not say which data it has"
  id="$(run_psql "$up_cid" postgres -t -A <<<"SELECT system_identifier || ' ' || current_setting('data_directory') FROM pg_control_system();")" || return 1
  [[ "$id" =~ ^([0-9]+)\ /var/lib/postgresql/data$ ]] || return 1
  id="${BASH_REMATCH[1]}"
  DB_WHY="The volume of ${DB_SVC} (${vol}) has other data than this move began with"
  if [ -n "$DB_VOLUME" ] && [ "${DB_VOLUME##*/}" != "$id" ]; then return 1; fi
  DB_VOLUME="${vol}/${id}" DB_CID="$up_cid" DB_WHY=""
}

# The same once the pool is closed. Until something has changed the old cells open again, if the database is right for them.
require_db_volume() {
  if check_db_volume running; then return 0; fi
  STEP_FIRST="$VOLUME_FIRST" NEXT_BY_STATE=1
  fail_stop "database_volume" "${DB_WHY}. $1"
}

# Cells that came up with another database: nothing opens, and they don't go on working on it. up_services has noted this stop
# before their start. Prints how that ended.
stop_cells_again() {
  if run_bounded --keep-lock "$STOP_LIMIT" "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" </dev/null >>"$DETAIL_LOG" 2>&1 && inspect_pool_stopped; then
    note_stop "" || true
    echo "both cells were stopped again"
  else echo "and it could not be confirmed that both cells were stopped again"; fi
}

# No container of the pool's database runs. An answer that can't be read is not that.
db_is_down() {
  local out=""
  out="$(service_cids running "$DB_SVC")" && [ -z "$out" ]
}

# Sets START_TIME to this start time with nine digits after the second. Fails if it isn't one that the calendar has;
# the year 1 is Docker's word for "never".
start_time() {
  local frac year month day last=31
  START_TIME=""
  # Docker leaves out zeros at the end of the fraction.
  [[ "$1" =~ ^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(\.([0-9]{1,9}))?Z$ ]] && [[ "$1" != 0001-* ]] || return 1
  frac="${BASH_REMATCH[3]:-}000000000"
  year=$((10#${1:0:4})) month=$((10#${1:5:2})) day=$((10#${1:8:2}))
  case "$month" in
    4|6|9|11) last=30 ;;
    2) last=28; if [ $((year % 4)) -eq 0 ] && { [ $((year % 100)) -ne 0 ] || [ $((year % 400)) -eq 0 ]; }; then last=29; fi ;;
  esac
  [ "$month" -ge 1 ] && [ "$month" -le 12 ] && [ "$day" -ge 1 ] && [ "$day" -le "$last" ] || return 1
  [ $((10#${1:11:2})) -le 23 ] && [ $((10#${1:14:2})) -le 59 ] && [ $((10#${1:17:2})) -le 59 ] || return 1
  START_TIME="${1:0:19}.${frac:0:9}"
}

# When the only running container of service $1 was started, in a form that can be compared as text.
started_at() {
  local cid="" at=""
  cid="$(single_running_cid "$1")" || return 1
  at="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.StartedAt}}' "$cid" 2>>"$DETAIL_LOG")" || return 1
  start_time "$at" && printf '%s\n' "$START_TIME"
}

# Every container of both cells runs, on the old image.
both_cells_run() {
  local GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  [ "$(detect_cells_state)" = "old_running" ]
}

# A cell runs that was started before the pool's database, also if the database came back without this script or does not
# run at all. A time that can't be read counts as before.
cell_before_db() {
  local svc="" cids="" cell="" db="" GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  db="$(started_at "$DB_SVC")" || db=""
  for svc in "$CELL1" "$CELL2"; do
    if cids="$(service_cids running "$svc")" && [ -z "$cids" ]; then continue; fi
    cell="$(started_at "$svc")" || cell=""
    if [ -z "$db" ] || [ -z "$cell" ] || [[ "$cell" < "$db" ]]; then return 0; fi
  done
  return 1
}

# A running cell gave no good answer for STUCK_AFTER seconds. Docker starts nothing that hasn't ended, and Compose leaves
# it alone. The cell itself is asked: what Docker says of it can be older than its recovery.
cell_does_not_answer() {
  local svc="" cids="" ask=("$CELL1" "$CELL2") silent=() GROUP_END=$((SECONDS + STUCK_AFTER))
  while :; do
    silent=()
    for svc in "${ask[@]}"; do
      if cids="$(service_cids running "$svc")" && [ -z "$cids" ]; then continue; fi
      if ! check_cell_healthy "$svc"; then silent+=("$svc"); fi
    done
    if [ "${#silent[@]}" -eq 0 ]; then return 1; fi
    if [ "$SECONDS" -ge "$GROUP_END" ]; then break; fi
    ask=("${silent[@]}")
    sleep 2
  done
  echo ">>> [${POOL}] ${silent[*]}: runs, but gave no good answer for ${STUCK_AFTER}s"
}

# Cells that run while their database is started or replaced end by themselves some seconds later: after the checks, or
# after the pool was opened. Or they stay without ever answering. So they are stopped cleanly first, and before that
# the pool is closed for sure: it may be half open if an attempt was killed while opening it. Does nothing if no cell runs.
# With $1 = closed the caller has just confirmed that the pool is. Returns 1 if the pool is not surely closed (no cell was touched then), 2 if the cells are not surely stopped.
stop_cells_before_db() {
  if inspect_pool_stopped; then
    if [ -n "$STOP_GIVEN" ]; then note_stop "" || true; fi
    return 0
  fi
  if [ "${1:-}" != "closed" ]; then close_pool "$CELL1" || return 1; fi
  note_stop yes || return 2
  echo ">>> [${POOL}] Stopping ${CELL1} and ${CELL2} cleanly, so that both start again with ${DB_SVC} running (-t ${STOP_TIMEOUT})"
  run_bounded --keep-lock "$STOP_LIMIT" "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" </dev/null >>"$DETAIL_LOG" 2>&1 || return 2
  inspect_pool_stopped || return 2
  note_stop "" || true
  test_hook "after_stop_for_database"
}

# The next start of the cells leaves the database's container as it is: it has the image, and the name of it, that the
# Compose file has. Returns 1 if Compose would replace it, 2 if that can't be read.
db_stays() {
  local ref="" want="" have="" GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  ref="$(compose_db image)" || return 2
  want="$(image_id "$ref")"
  have="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Config.Image}} {{.Image}}' "$DB_CID" 2>>"$DETAIL_LOG")" || return 2
  if [ -z "$ref" ] || [ -z "$want" ] || [ -z "${have#* }" ]; then return 2; fi
  [ "$have" = "${ref} ${want}" ]
}

# Starts the pool's database, and the services named in "$@", waits until they are healthy and sets DB_CID. Its volume
# has to be there and the right one: Compose would make a new, empty one. If the database does not run, cells that do are stopped first.
start_pool_db() {
  local stop_rc=0 up_rc=0
  check_db_volume before-start || fail_same_action "database_volume" "${DB_WHY}. Nothing was started, and no new volume was made." "$VOLUME_FIRST"
  if ! single_running_cid "$DB_SVC" >/dev/null; then
    stop_cells_before_db || stop_rc=$?
    case "$stop_rc" in
      1) fail_same_action "close_before_database" "${DB_SVC} does not run, but a cell of ${POOL} does, and it could not be confirmed in the gateway that both cells are offline. No cell and no database was stopped or started." "make sure that the gateway answers, then " ;;
      2) fail_same_action "stop_before_database" "${DB_SVC} does not run, and it could not be confirmed that ${CELL1} and ${CELL2} are stopped. The database was not started." ;;
    esac
  fi
  up_services --no-recreate "$DB_SVC" "$@" || up_rc=$?
  if [ "$up_rc" -eq 3 ]; then fail_same_action "database_volume" "${DB_WHY}. No cell was started." "$VOLUME_FIRST"; fi
  return "$up_rc"
}

# A tag that a cell of the pools "$2"... was made with, or that .env names for one of them while it is on the host, is not pulled
# again: with another image behind it no check of that pool would fit any more. Sets LIVE_ID to the image of those cells.
# Returns 1 if the tag is not in use, 2 if that can't be read.
tag_in_use() {
  local tag="$1" pool="" svc="" cids="" cid="" info="" ref="" used=1 GROUP_END="${GROUP_END:-$((SECONDS + GROUP_TIMEOUT))}"; shift
  LIVE_ID=""
  for pool in "$@"; do
    for svc in "${pool}-cell-1" "${pool}-cell-2"; do
      cids="$(service_cids all "$svc")" || return 2
      while IFS= read -r cid; do
        if [ -z "$cid" ]; then continue; fi
        info="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Config.Image}} {{.Image}}' "$cid" 2>>"$DETAIL_LOG")" || return 2
        if [ "${info% *}" != "$tag" ]; then continue; fi
        if [ -n "$LIVE_ID" ] && [ "$LIVE_ID" != "${info##* }" ]; then return 2; fi
        LIVE_ID="${info##* }" used=0
      done <<<"$cids"
    done
    ref="$(get_kv "$ENV_FILE" "TAMMA_ELSA_$(tr '[:lower:]' '[:upper:]' <<<"$pool")_IMAGE")"
    if [ "${ref:-$(get_kv "$ENV_FILE" TAMMA_ELSA_SERVER_IMAGE)}" = "$tag" ] && [ -n "$(image_id "$tag")" ]; then used=0; fi
  done
  return "$used"
}

# The compose file with the image this move is about to start.
target_config_ok() { run_bounded "$CMD_TIMEOUT" env "TAMMA_ELSA_${POOL_UPPER}_IMAGE=$START_IMAGE" "${DC[@]}" config -q >/dev/null 2>>"$DETAIL_LOG"; }

check_cell_live() {
  local svc="$1" GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  single_running_cid "$svc" >/dev/null || return 1
  check_service_containers_image "$svc" "$WANT_IMG_ID" 1 && check_cell_healthy "$svc"
}

wait_cell_ready() {
  local svc="$1" deadline=$(( SECONDS + WAIT_TIMEOUT ))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if check_cell_live "$svc"; then echo "${svc}: healthy"; return 0; fi
    sleep 2
  done
  return 1
}

# Registers both cells again as saved before closing and reads it back. Sets failed_cell. A saved list that is not both cells,
# each once, registers nothing.
open_pool() {
  local payload payloads reg_idx=0 cur_cell
  failed_cell="$CELL1"
  payloads="$(run_bounded "$CMD_TIMEOUT" python3 -c '
import json, sys
saved = json.load(open(sys.argv[1]))
assert sorted(c["cell_id"] for c in saved) == sorted(sys.argv[2:])
for c in saved: print(json.dumps(c))' "$CELLS_FILE" "$CELL1" "$CELL2" 2>>"$DETAIL_LOG")" || return 1
  while IFS= read -r payload; do
    if [ -z "$payload" ]; then continue; fi
    reg_idx=$((reg_idx + 1))
    if [ "$reg_idx" -eq 1 ]; then cur_cell="$CELL1"; else cur_cell="$CELL2"; fi
    if ! admin_req POST /v1/admin/cells/register "$payload" >/dev/null; then failed_cell="$cur_cell"; return 1; fi
    if [ "$reg_idx" -eq 1 ]; then test_hook "after_one_registered"; fi
  done <<<"$payloads"
  gateway_cells "active"
}

# Step 1: take single server-wide deploy lock, validate args & retry rule, install staged files.
RESTORE_MOVE_ID="${RESTORE_MOVE_ID:-}"
if [[ "$ACTION" =~ ^(restore|start_again)$ ]] && [ -n "${TARGET_IMAGE:-}" ]; then echo "::error::Do not pass an image tag for ${ACTION}." >&2; exit 2; fi
if [ "$ACTION" = "restore" ] && [[ ! "$RESTORE_MOVE_ID" =~ ^[A-Za-z0-9._-]+$ ]]; then echo "::error::RESTORE_MOVE_ID is required for restore." >&2; exit 2; fi
if [ "$ACTION" != "restore" ] && [ -n "$RESTORE_MOVE_ID" ]; then echo "::error::Do not pass RESTORE_MOVE_ID except for restore." >&2; exit 2; fi
if [[ ! "$ACTION" =~ ^(restore|start_again)$ ]] && [ -z "${TARGET_IMAGE:-}" ]; then echo "::error::TARGET_IMAGE is required for ${ACTION}." >&2; exit 2; fi
exec 9>"$LOCK_FILE"
flock -n 9 || { echo "::error title=Deploy locked::Another deploy or cell move is already running; try again afterwards." >&2; exit 1; }
LOCK_TAKEN=1

refuse_other_action() {
  set_next_step
  fail_preflight "$1" "$2; ${ACTION} is not possible. Nothing was changed by this attempt. ${NEXT_STEP}${IF_AGAIN:+ | ${IF_AGAIN}}"
}

# start_again: a pool without running cells gets them back on the image it last ran, with its database as it is.
# That image is known only from a record with its ID: the unfinished move's, or that of the last finished one, if
# the server's settings still name the same tag. All of it is checked before anything is touched.
refuse_start_again() {
  fail_preflight "$1" "$2 No container, setting or database was touched. Do nothing by hand and tell the coordinator."
}

check_start_again() {
  local env_image="" want_ch="" have="" in_use=""
  if [ "$FRESH_MOVE" = "1" ]; then
    if [ ! -f "$DONE_FILE" ] || ! load_state_file "$DONE_FILE" || [ -z "$NEW_IMAGE_ID" ]; then
      refuse_start_again "start_again_no_record" "There is no record with the ID of the image that ${POOL} last ran (${DONE_FILE})."
    fi
    env_image="$(get_kv "$ENV_FILE" "TAMMA_ELSA_${POOL_UPPER}_IMAGE")"
    if [ "$env_image" != "$NEW_IMAGE" ]; then
      refuse_start_again "start_again_other_tag" "The last finished move of ${POOL} ended on $(tag_of_image "$NEW_IMAGE"), but ${ENV_FILE} names $(tag_of_image "${env_image:-nothing}")."
    fi
    want_ch="$(get_kv "$ENV_FILE" FLOWS_CHANNEL)"; [ -n "$want_ch" ] || want_ch="production"
    if [ -n "$FLOW_CHANNEL" ] && [ "$FLOW_CHANNEL" != "$want_ch" ]; then
      refuse_start_again "flow_channel_changed" "${POOL} last used flow channel '${FLOW_CHANNEL}', ${ENV_FILE} has '${want_ch}'."
    fi
    if [ "$MOVE_ACTION" != "restore" ]; then OLD_IMAGE_DIGEST=""; fi
    OP_ID="$IN_OP_ID" MOVE_ID="$IN_OP_ID" MOVE_ACTION="start_again" OLD_IMAGE="$NEW_IMAGE" OLD_IMAGE_ID="$NEW_IMAGE_ID" CELLS_STARTED="no" PHASE="" DB_STATE="" CLOSED_AT=""
    BACKUP_FILE="" BACKUP_SHA256="" PRIOR_IMAGE_IDS="" STARTED_IMAGE_IDS="" LAST_UPGRADE_IMAGE_ID="" MAX_STARTED_ENGINE="" CELL_DB_ADDRS="" STUDIO_STOPPED=""
    FLOW_CHANNEL="$want_ch" FLOW_SEQ="${FLOW_SEQ:-0}"
    OLD_RESUME="$(get_kv "$POOL_ENV_FILE" "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED" | tr -d "\"'")"
    [[ "$OLD_RESUME" =~ ^(true|false)?$ ]] || refuse_start_again "preflight_env" "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED in ${POOL_ENV_FILE} must be true or false."
    # In an unfinished move they may run: a stop or a start of its own that was broken off.
    if ! inspect_pool_stopped; then
      refuse_start_again "start_again_cell_runs" "${STOP_CHECK_SVC} runs, or that could not be read; start_again is only for a pool without running cells."
    fi
  fi
  if ! check_pool_containers_image "$OLD_IMAGE_ID" 0; then
    refuse_start_again "start_again_other_image" "A container of ${IMG_CHECK_SVC:-${POOL}} has another image than the recorded one (${OLD_IMAGE_ID}), or that could not be read."
  fi
  if [ "$(image_id "$OLD_IMAGE_ID")" != "$OLD_IMAGE_ID" ]; then
    in_use=1; if [ -z "$OLD_IMAGE_DIGEST" ]; then in_use=0; tag_in_use "$OLD_IMAGE" "$OTHER_POOL" || in_use=$?; fi
    if [ "${PULL_TARGET:-0}" = "1" ] && [ "$in_use" -eq 1 ]; then run_bounded --keep-lock "$PULL_LIMIT" docker pull "${OLD_IMAGE_DIGEST:-$OLD_IMAGE}" >/dev/null 2>>"$DETAIL_LOG" || true; fi
    have="$(image_id "$OLD_IMAGE_ID")"
    if [ "$have" != "$OLD_IMAGE_ID" ]; then
      refuse_start_again "start_again_image_gone" "The recorded image (${OLD_IMAGE_ID}) is not on the host, and ${OLD_IMAGE##*/} does not bring it back."
    fi
  fi
  gateway_cells "check_own" "$FRESH_MOVE" || refuse_start_again "preflight_gateway" "The gateway did not answer, or does not have both cells of ${POOL}."
}

start_again() {
  local svcs=()
  # Only the pool's own database and way to the flow store, and only if they do not run: the cells need both.
  if [ -n "$(get_kv "$ENV_FILE" "FLOWS_${POOL_UPPER}_RELAY_HOST")" ]; then svcs+=("flow-store-${POOL}"); fi
  start_pool_db "${svcs[@]+"${svcs[@]}"}" \
    || fail_same_action "start_again_database" "The database of ${POOL}, or its way to the flow store, did not start healthy. No cell was started."
  # Any number of open runs is right. A database without the table of runs is not the one the pool had.
  check_open_runs
  if [ "$open_v" = "unknown" ]; then
    fail_same_action "start_again_database" "The database of ${POOL} did not say which runs it has. No cell was started." "do nothing by hand and tell the coordinator; once the cause is found, "
  fi
  MOVE_ACTION="start_again" NEW_IMAGE="$OLD_IMAGE" NEW_IMAGE_ID="$OLD_IMAGE_ID" NEW_RESUME="$OLD_RESUME"
  write_move_file
  echo ">>> [${POOL}] Move ID: ${MOVE_ID}"
  close_pool "$CELL1" || fail_stop "close_pool" "Could not confirm both ${POOL} cells are offline."
  test_hook "after_stop"
  if ! try_go_back; then fail_stop "start_again" "The cells of ${POOL} did not start again on $(tag_of_image "$OLD_IMAGE"), or could not be opened."; fi
  printf 'POOL_MOVE_DONE action=start_again pool=%s tag=%s\n' "$POOL" "$(tag_of_image "$OLD_IMAGE")"; exit 0
}

refuse_retry() {
  detect_pool_state
  fail_stop "retry_refused" "This job can't continue: start a new dispatch. Pool '${POOL}' is ${POOL_STATE}."
}

refuse_legacy_move() {
  detect_pool_state
  fail_stop "legacy_move_file" "Unfinished move file for ${POOL} was written by an older script version (missing MOVE_ID and image identity); finish that move with the script version that started it (restore is refused by this version). Nothing was changed. Pool '${POOL}' is ${POOL_STATE}."
}

# Refuse legacy move files BEFORE touching staged files, gateway, containers, or DB.
if { [ -e "$MOVE_FILE" ] || [ -L "$MOVE_FILE" ]; } && ! load_state_file "$MOVE_FILE" && is_legacy_move_file "$MOVE_FILE"; then
  refuse_legacy_move
fi

if [ "$IS_FRESH_ATTEMPT" -eq 0 ]; then
  if [ -e "$MOVE_FILE" ] || [ -L "$MOVE_FILE" ]; then
    if ! load_state_file "$MOVE_FILE" || [ "$OP_ID" != "$IN_OP_ID" ]; then refuse_retry; fi
  elif [ -e "$DONE_FILE" ] || [ -L "$DONE_FILE" ]; then
    if ! load_state_file "$DONE_FILE" || [ "$OP_ID" != "$IN_OP_ID" ]; then refuse_retry; fi
    [ "$MOVE_ACTION" = "$ACTION" ] || fail_stop "op_id_conflict" "Operation id already finished for ${MOVE_ACTION}."
    if [ "$ACTION" = "restore" ] && [ "$MOVE_ID" != "$RESTORE_MOVE_ID" ]; then refuse_retry; fi
    printf 'POOL_MOVE_DONE action=%s pool=%s tag=%s\n' "$MOVE_ACTION" "$POOL" "$(tag_of_image "$NEW_IMAGE")"; exit 0
  else
    refuse_retry
  fi
elif [ ! -e "$MOVE_FILE" ] && [ ! -L "$MOVE_FILE" ] && [ -f "$DONE_FILE" ] && load_state_file "$DONE_FILE" && [ "$OP_ID" = "$IN_OP_ID" ]; then
  [ "$MOVE_ACTION" = "$ACTION" ] || fail_stop "op_id_conflict" "Operation id already finished for ${MOVE_ACTION}."
  if [ "$ACTION" = "restore" ] && [ "$MOVE_ID" != "$RESTORE_MOVE_ID" ]; then
    fail_preflight "restore_move_id_mismatch" "Restore move id '${RESTORE_MOVE_ID}' does not match finished restore '${MOVE_ID}'."
  fi
  printf 'POOL_MOVE_DONE action=%s pool=%s tag=%s\n' "$MOVE_ACTION" "$POOL" "$(tag_of_image "$NEW_IMAGE")"; exit 0
fi

# Validate DONE_FILE whenever any entry exists at its path (directory, dangling symlink,
# unreadable file, or malformed image ID / ID list), also on reset_empty, BEFORE staging/pull.
DONE_PRIOR_IDS=""
if [ -e "$DONE_FILE" ] || [ -L "$DONE_FILE" ]; then
  if ! DONE_PRIOR_IDS="$(load_prior_ids_from_done "$DONE_FILE")"; then
    fail_preflight "done_file_unreadable" "Done file for ${POOL} could not be read or validated; nothing was changed."
  fi
fi

# Load and check an existing move file, check for foreign DB sessions/backups BEFORE arming
# go_back (so a backup refusal never restarts cells or reopens the pool), then arm go_back
# BEFORE staging files or pulling the target image.
FRESH_MOVE=0 DB_DOWN=0
OP_ID="$IN_OP_ID" MOVE_ID="" MOVE_ACTION="" OLD_IMAGE="" OLD_IMAGE_ID="" OLD_IMAGE_DIGEST="" NEW_IMAGE="" NEW_IMAGE_ID="" PRIOR_IMAGE_IDS="" STARTED_IMAGE_IDS="" LAST_UPGRADE_IMAGE_ID="" MAX_STARTED_ENGINE="" CELL_DB_ADDRS="" FLOW_CHANNEL="" FLOW_SEQ="" OLD_RESUME="" NEW_RESUME="" BACKUP_FILE="" BACKUP_SHA256="" PHASE="" DB_STATE="" CLOSED_AT="" CELLS_STARTED="" STUDIO_STOPPED="" DB_VOLUME="" STOP_GIVEN=""
if [ -e "$MOVE_FILE" ] || [ -L "$MOVE_FILE" ]; then
  POOL_STATE="unknown"
  if ! load_state_file "$MOVE_FILE"; then
    if is_legacy_move_file "$MOVE_FILE"; then refuse_legacy_move; fi
    detect_pool_state
    fail_stop "move_file_unreadable" "Move file for ${POOL} is unreadable; inspect host state before dispatching again. Pool '${POOL}' is ${POOL_STATE}."
  fi
  OP_ID="$IN_OP_ID"
  if [ "$CELLS_STARTED" = "yes" ]; then
    CELL_START_TRIED=1
    # Fallback only for older move files written before LAST_UPGRADE_IMAGE_ID existed;
    # the only place that marks a new target as started is Step 6 right before compose up.
    if [ -z "$LAST_UPGRADE_IMAGE_ID" ] && [ "$MOVE_ACTION" = "upgrade" ] && [ -n "$NEW_IMAGE_ID" ]; then
      STARTED_IMAGE_IDS="$(add_prior_id "$STARTED_IMAGE_IDS" "$NEW_IMAGE_ID")"
      LAST_UPGRADE_IMAGE_ID="$NEW_IMAGE_ID"
    fi
  fi
  SAVED_STEP="$(set_next_step; printf '%s' "$NEXT_STEP")"
  if [ "$STOP_GIVEN" = "yes" ] || { [ -n "$CLOSED_AT" ] && [ "$CELLS_STARTED" = "no" ]; }; then STOP_BEFORE=1; fi
  if [ "$ACTION" = "restore" ]; then
    if [ "$MOVE_ID" != "$RESTORE_MOVE_ID" ]; then
      fail_preflight "restore_move_id_mismatch" "Restore move id '${RESTORE_MOVE_ID}' does not match current unfinished ${POOL} move '${MOVE_ID}'; refusing without touching the database."
    fi
    want_bak="${STATE_DIR}/elsa-${POOL}-${RESTORE_MOVE_ID}.pgdump.gz"
    if [ "$BACKUP_FILE" != "$want_bak" ] || [ -z "$BACKUP_SHA256" ] || [ -z "$OLD_IMAGE" ] || [ -z "$OLD_IMAGE_ID" ]; then
      fail_preflight "restore_no_backup" "Unfinished ${POOL} move '${MOVE_ID}' has no verified backup or image identity matching this move; refusing without touching the database."
    fi
  fi
  # An unfinished move goes on only with its own action or with restore. Until something has changed, start_again
  # ends it. Nothing has been touched here yet.
  case "$ACTION" in
    "$MOVE_ACTION") ;;
    restore)
      if [ "$PHASE" = "reopening" ] || [ "$PHASE" = "fix_forward" ]; then refuse_other_action "reopening_locked" "Pool ${POOL} already started reopening, so runs may have begun since the backup"; fi ;;
    start_again) if ! nothing_changed_yet; then refuse_other_action "other_action" "This move may have changed the database already"; fi ;;
    *) refuse_other_action "other_action" "The unfinished ${POOL} move '${MOVE_ID}' is a ${MOVE_ACTION}" ;;
  esac
  # Without the volume that the move began with, nothing shows whether the database that is there now is its own.
  if [ -z "$DB_VOLUME" ]; then
    fail_preflight "older_move_file" "The unfinished ${POOL} move '${MOVE_ID}' was begun by an older script version and does not say which volume its database is on; nothing was changed. Follow \"Manual recovery when move state is lost\" in docs/HETZNER-DEPLOYMENT.md."
  fi
  # A move that an older script version began has no flow list to compare with: it could be closed
  # here but never opened again.
  if [[ ! "$ACTION" =~ ^(restore|start_again)$ ]] && [ -z "$FLOW_CHANNEL" ] && [ ! -f "${STATE_DIR}/flows-${POOL}-${MOVE_ID}.json" ]; then
    fail_preflight "older_move_file" "The unfinished ${POOL} move '${MOVE_ID}' was begun by an older script version and has no saved flow list; nothing was changed. Follow \"Manual recovery when move state is lost\" in docs/HETZNER-DEPLOYMENT.md."
  fi
  # Check for foreign DB sessions / backups BEFORE arming go_back so refusing does not
  # restart old cells or reopen the pool while a backup is running.
  # A database that does not run has no session. It may have been about to be replaced when the move was killed: it is
  # started below, and only then looked at. Until then nothing goes back, because that would start it, too.
  if [ "$ACTION" != "start_again" ] && db_is_down; then DB_DOWN=1
  else
    if [ "$ACTION" != "start_again" ]; then refuse_if_foreign_session; fi
    arm_go_back
  fi
else
  FRESH_MOVE=1
  if [ "$ACTION" = "restore" ]; then
    fail_preflight "restore_no_unfinished_move" "No unfinished move file found for ${POOL}; restore is only allowed for an unfinished move before reopening (a finished move cannot be restored by workflow dispatch; run a new upgrade with a fixed newer image tag instead)."
  fi
  if [ "$ACTION" != "reset_empty" ]; then
    PRIOR_IMAGE_IDS="$DONE_PRIOR_IDS"
  fi
  if [ "$ACTION" != "start_again" ]; then refuse_if_foreign_session; fi
fi
if [ "$ACTION" = "start_again" ]; then check_start_again; fi

if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
  GROUP_END=$((SECONDS + GROUP_TIMEOUT))
  for sf in docker-compose.cells.yml stuck-runs.sh unexpected-runs.sh paused-runs.sh; do
    if [ -f "${STAGE_DIR}/${sf}" ]; then
      if ! run_bounded "$CMD_TIMEOUT" cp "${STAGE_DIR}/${sf}" "${COMPOSE_DIR}/${sf}.tmp.$$" 2>>"$DETAIL_LOG" \
        || ! mv "${COMPOSE_DIR}/${sf}.tmp.$$" "${COMPOSE_DIR}/${sf}" 2>>"$DETAIL_LOG"; then
        rm -f "${COMPOSE_DIR}/${sf}.tmp.$$"
        fail_preflight "stage_file" "Could not install staged file ${sf}; the pool was not changed."
      fi
    fi
  done
  GROUP_END=""
fi
if [ "$FRESH_MOVE" = "0" ] || [ "$ACTION" = "start_again" ]; then fetch_db_image; fi
if [ "$ACTION" = "start_again" ]; then start_again; fi
if [ "$DB_DOWN" = "1" ]; then
  echo ">>> [${POOL}] ${DB_SVC} does not run; starting it with its data"
  start_pool_db || fail_same_action "start_database" "${DB_SVC} did not start healthy. No cell was started by this attempt."
  refuse_if_foreign_session "$DB_CID"
  arm_go_back
fi
TARGET_ENGINE=""
if [ "$ACTION" != "restore" ]; then
  # The approved list knows commits, not where an image comes from.
  if is_prod_path "$COMPOSE_DIR" && [[ "$TARGET_IMAGE" != ghcr.io/tam-ma/tamma-elsa:* ]]; then
    fail_preflight "unknown_target_engine" "Target image ${TARGET_IMAGE} is not from ghcr.io/tam-ma/tamma-elsa; refusing move before closing ${POOL}."
  fi
  [ -r "$PAUSED_RUNS_SCRIPT" ] \
    || fail_preflight "unknown_target_engine" "Approved cell engine list (${PAUSED_RUNS_SCRIPT}) is missing; refusing move before closing ${POOL}."
  TARGET_ENGINE="$(bash "$PAUSED_RUNS_SCRIPT" --engine-of "$TARGET_IMAGE" 2>/dev/null || true)"
  [[ "$TARGET_ENGINE" =~ ^[1-9][0-9]*$ ]] \
    || fail_preflight "unknown_target_engine" "Target image ${TARGET_IMAGE} is not in the approved cell engine list; refusing move before closing ${POOL}."
  cur_ref=""
  if [ "$FRESH_MOVE" = "1" ]; then
    cur_ref="$(get_kv "$ENV_FILE" "TAMMA_ELSA_${POOL_UPPER}_IMAGE")"
    if [ -z "$cur_ref" ]; then cur_ref="$(get_kv "$ENV_FILE" "TAMMA_ELSA_SERVER_IMAGE")"; fi
  else
    cur_ref="$OLD_IMAGE"
  fi
  floor_engine=0
  if [ -n "$cur_ref" ]; then
    cur_engine="$(bash "$PAUSED_RUNS_SCRIPT" --engine-of "$cur_ref" 2>/dev/null || true)"
    [[ "$cur_engine" =~ ^[1-9][0-9]*$ ]] \
      || fail_preflight "unknown_current_engine" "Current pool image ${cur_ref} is not in the approved cell engine list; refusing move before closing ${POOL}."
    floor_engine="$cur_engine"
  fi
  if [ "$FRESH_MOVE" = "0" ]; then
    if [[ "${MAX_STARTED_ENGINE:-}" =~ ^[1-9][0-9]*$ ]] && [ "$MAX_STARTED_ENGINE" -gt "$floor_engine" ]; then
      floor_engine="$MAX_STARTED_ENGINE"
    fi
    if { [ "$CELLS_STARTED" = "yes" ] || [ "$PHASE" = "reopening" ] || [ "$PHASE" = "fix_forward" ]; } && [ -n "$NEW_IMAGE" ]; then
      started_new_eng="$(bash "$PAUSED_RUNS_SCRIPT" --engine-of "$NEW_IMAGE" 2>/dev/null || true)"
      if [[ "$started_new_eng" =~ ^[1-9][0-9]*$ ]] && [ "$started_new_eng" -gt "$floor_engine" ]; then
        floor_engine="$started_new_eng"
      fi
    fi
  fi
  if [ "$FRESH_MOVE" = "1" ] && [ "$floor_engine" -gt 0 ] && [ "$TARGET_ENGINE" -lt "$floor_engine" ]; then
    fail_preflight "downgrade_engine_refused" "Refusing ${ACTION} of ${POOL} from engine ${floor_engine} to lower engine ${TARGET_ENGINE} (${TARGET_IMAGE}); move to engine ${floor_engine} or newer."
  fi
fi
# Once the database work is done or reopening has begun, the saved action with the saved tag means the recorded
# image: it is what opens the pool again, also when the tag names another one by now. While it is on the host,
# nothing is pulled. Another image needs another tag, and passes the check for open runs like any other.
# Else pull under the lock, so that no other deploy inspects what this tag names concurrently.
if [ "$ACTION" != "restore" ] && [ "$FRESH_MOVE" = "0" ] && [ -n "$PHASE" ] && [ "$ACTION" = "$MOVE_ACTION" ] && [ "$TARGET_IMAGE" = "$NEW_IMAGE" ] \
  && [ -n "$NEW_IMAGE_ID" ] && [ "$(image_id "$NEW_IMAGE_ID")" = "$NEW_IMAGE_ID" ]; then
  bind_tag "$NEW_IMAGE" "$NEW_IMAGE_ID" \
    || fail_preflight "preflight_image" "Local tag ${NEW_IMAGE} could not be pointed to the recorded image ID; no cell was touched by this attempt."
elif [ "$ACTION" != "restore" ] && [ "${PULL_TARGET:-0}" = "1" ]; then
  in_use=0; tag_in_use "$TARGET_IMAGE" "$POOL" "$OTHER_POOL" || in_use=$?
  if [ "$in_use" -eq 2 ]; then
    fail_preflight "pull_image" "Could not read which image the cells of both pools have, or cells of the same tag have different ones; ${TARGET_IMAGE} was not pulled, and nothing was changed by this attempt."
  elif [ "$in_use" -eq 0 ] && [ -n "$LIVE_ID" ] && [ "$(image_id "$TARGET_IMAGE")" != "$LIVE_ID" ]; then
    fail_preflight "pull_image" "Cells have ${TARGET_IMAGE}, but on this host that tag does not name their image. It was not pulled, and nothing was changed by this attempt. A different build needs another tag."
  elif [ "$in_use" -eq 0 ]; then
    echo "::warning title=Image not pulled::${TARGET_IMAGE##*/} is in use on this host, so the image that is here is taken. A different build needs another tag."
  else run_bounded --keep-lock "$PULL_LIMIT" docker pull "$TARGET_IMAGE" >/dev/null 2>>"$DETAIL_LOG" \
    || fail_preflight "pull_image" "Could not pull ${TARGET_IMAGE}; nothing was changed by this attempt."
  fi
elif [ "$ACTION" = "restore" ] && [ "${PULL_TARGET:-0}" = "1" ]; then
  if [ "$(image_id "$OLD_IMAGE_ID")" != "$OLD_IMAGE_ID" ] && [ -n "$OLD_IMAGE_DIGEST" ]; then
    run_bounded --keep-lock "$PULL_LIMIT" docker pull "$OLD_IMAGE_DIGEST" >/dev/null 2>>"$DETAIL_LOG" \
      || fail_preflight "pull_image" "Could not pull saved restore digest ${OLD_IMAGE_DIGEST}; nothing was changed by this attempt."
  fi
fi

RESOLVED_TARGET_ID=""
if [ "$ACTION" != "restore" ]; then
  RESOLVED_TARGET_ID="$(image_id "$TARGET_IMAGE")"
  [ -n "$RESOLVED_TARGET_ID" ] || fail_preflight "preflight_image" "Target image ${TARGET_IMAGE} is not present on the host."
else
  RESOLVED_TARGET_ID="$OLD_IMAGE_ID"
fi

# Refuse upgrading back to any earlier superseded engine image of this pool (recorded in done/move state).
if [ "$ACTION" = "upgrade" ] && has_prior_id "$PRIOR_IMAGE_IDS" "$RESOLVED_TARGET_ID"; then
  fail_preflight "upgrade_to_prior_image" "Target image for ${POOL} matches an earlier engine image already superseded on this pool; nothing was changed. Run upgrade with a current or newer image tag."
fi

if [ "$FRESH_MOVE" = "0" ]; then
  # Once CELLS_STARTED=yes, refuse upgrading to the move's OLD image (by immutable ID) before
  # closing or stopping anything, across every phase including reopening and fix_forward.
  # A same-image upgrade (OLD_IMAGE_ID == NEW_IMAGE_ID) may still resume its own target.
  if [ "$ACTION" = "upgrade" ] && [ "$CELLS_STARTED" = "yes" ] && [ -n "$OLD_IMAGE_ID" ] && [ "$RESOLVED_TARGET_ID" = "$OLD_IMAGE_ID" ] \
    && [ "$OLD_IMAGE_ID" != "$NEW_IMAGE_ID" ]; then
    if [ -z "$PHASE" ] && [ -z "$DB_STATE" ] && [ -n "$BACKUP_FILE" ] && [ -n "$BACKUP_SHA256" ]; then
      fail_preflight "upgrade_to_old_image" "New cells already started for ${POOL}; upgrading to the move's old image is refused. Use restore (pool_upgrade_restore_move_id=${MOVE_ID}) to roll back to the checked backup, or upgrade with a fixed newer image tag."
    else
      fail_preflight "upgrade_to_old_image" "New cells already started for ${POOL}; upgrading to the move's old image is refused. Run upgrade with a fixed newer image tag."
    fi
  fi

  # During an unfinished move with CELLS_STARTED=yes, refuse reverting to any upgrade image
  # started earlier than the last started upgrade image (LAST_UPGRADE_IMAGE_ID), even after an
  # aborted restore overwrote MOVE_ACTION=restore, until a restore has really completed.
  eff_last_upg="$LAST_UPGRADE_IMAGE_ID"
  if [ -z "$eff_last_upg" ] && [ "$MOVE_ACTION" = "upgrade" ]; then eff_last_upg="$NEW_IMAGE_ID"; fi
  if [ "$ACTION" = "upgrade" ] && [ "$CELLS_STARTED" = "yes" ] && [ -n "$STARTED_IMAGE_IDS" ] \
    && has_prior_id "$STARTED_IMAGE_IDS" "$RESOLVED_TARGET_ID" \
    && [ "$RESOLVED_TARGET_ID" != "$eff_last_upg" ]; then
    fail_preflight "upgrade_to_prior_image" "Target image for ${POOL} matches an earlier interrupted engine image superseded during this move; nothing was changed. Run upgrade with a current or newer image tag."
  fi

  # After the prior/old-image refusals keep their exact codes/messages, also refuse any
  # other target whose engine is lower than the highest engine started in this move.
  if [ "$ACTION" != "restore" ] && [ "${floor_engine:-0}" -gt 0 ] && [ "${TARGET_ENGINE:-0}" -lt "$floor_engine" ]; then
    if [ "$CAN_GO_BACK" = "1" ]; then
      fail_preflight "downgrade_engine_refused" "Refusing ${ACTION} of ${POOL} from engine ${floor_engine} to lower engine ${TARGET_ENGINE} (${TARGET_IMAGE}); no new cell was started yet, so the pool opens again on its old image."
    elif [ -z "$PHASE" ] && [ -z "$DB_STATE" ] && [ -n "$BACKUP_FILE" ] && [ -n "$BACKUP_SHA256" ]; then
      fail_preflight "downgrade_engine_refused" "Refusing ${ACTION} of ${POOL} from engine ${floor_engine} to lower engine ${TARGET_ENGINE} (${TARGET_IMAGE}); use restore (pool_upgrade_restore_move_id=${MOVE_ID}) while this move is still closed, or move to engine ${floor_engine} or newer."
    else
      fail_preflight "downgrade_engine_refused" "Refusing ${ACTION} of ${POOL} from engine ${floor_engine} to lower engine ${TARGET_ENGINE} (${TARGET_IMAGE}); use a target at engine ${floor_engine} or newer."
    fi
  fi

  # Keep interrupted target image IDs in STARTED_IMAGE_IDS and LAST_UPGRADE_IMAGE_ID across
  # fix-forward and aborted restores; Step 6 right before compose up is the only place that
  # marks a newly started target as started.

  # Only the recorded image itself opens a pool without another look at its open runs. A missing cell is started on it.
  if [ "$PHASE" = "reopening" ] && { [ "$ACTION" = "restore" ] \
    || { [ "$TARGET_IMAGE" = "$NEW_IMAGE" ] && [ -n "$NEW_IMAGE_ID" ] && [ "$RESOLVED_TARGET_ID" = "$NEW_IMAGE_ID" ] && check_pool_containers_image "$RESOLVED_TARGET_ID" 0; }; }; then
    echo ">>> [${POOL}] Finishing ${MOVE_ACTION} from phase=reopening (move_id=${MOVE_ID})"
  elif [ "$PHASE" = "db_done" ] && [ "$ACTION" = "$MOVE_ACTION" ] \
    && { [ "$ACTION" = "restore" ] || { [ "$TARGET_IMAGE" = "$NEW_IMAGE" ] && { [ -z "$NEW_IMAGE_ID" ] || [ "$RESOLVED_TARGET_ID" = "$NEW_IMAGE_ID" ]; }; }; }; then
    echo ">>> [${POOL}] Resuming ${MOVE_ACTION} from phase=db_done (DB untouched; move_id=${MOVE_ID})"
    NEW_IMAGE_ID="$RESOLVED_TARGET_ID"
  elif [ "$ACTION" = "reset_empty" ] && [ -n "$PHASE" ]; then
    refuse_other_action "other_image" "The database was emptied for image ${NEW_IMAGE_ID:-unknown} ($(tag_of_image "$NEW_IMAGE")), and only that one goes on"
  elif [ "$ACTION" = "upgrade" ] && [ -n "$PHASE" ]; then
    echo ">>> [${POOL}] Going forward to ${TARGET_IMAGE##*:} after reopening (re-closing & stopping; DB untouched; move_id=${MOVE_ID})"
    if [ "$TARGET_IMAGE" = "$NEW_IMAGE" ]; then SAVED_STEP_STOPS=1; fi
    hold_record
    NEW_IMAGE="$TARGET_IMAGE"; NEW_IMAGE_ID="$RESOLVED_TARGET_ID"; NEW_RESUME="true"; PHASE="fix_forward"
  elif [ "$ACTION" = "restore" ]; then
    echo ">>> [${POOL}] Restore taking over unfinished ${MOVE_ACTION} (move_id=${MOVE_ID})"
    if [ -n "$DB_STATE" ] || [ -n "$PHASE" ]; then hold_record; fi
    # Also after a reset_empty has done its database work: the pool was not opened since, and the backup is there.
    MOVE_ACTION="restore"; NEW_IMAGE="$OLD_IMAGE"; NEW_IMAGE_ID="$OLD_IMAGE_ID"; NEW_RESUME="$OLD_RESUME"; PHASE=""
  else
    echo ">>> [${POOL}] Going on with the unfinished ${MOVE_ACTION} (${TARGET_IMAGE##*:}; move_id=${MOVE_ID})"
    hold_record
    NEW_IMAGE="$TARGET_IMAGE"; NEW_IMAGE_ID="$RESOLVED_TARGET_ID"; NEW_RESUME="true"
  fi
fi

if [ "$FRESH_MOVE" = "1" ]; then
  MOVE_ID="$IN_OP_ID"; CELLS_STARTED="no"
  MOVE_ACTION="$ACTION"; NEW_IMAGE="$TARGET_IMAGE"; NEW_IMAGE_ID="$RESOLVED_TARGET_ID"; NEW_RESUME="true"
  OLD_IMAGE="$(get_kv "$ENV_FILE" "TAMMA_ELSA_${POOL_UPPER}_IMAGE")"
  if [ -z "$OLD_IMAGE" ]; then OLD_IMAGE="$(get_kv "$ENV_FILE" "TAMMA_ELSA_SERVER_IMAGE")"; fi
  [ -n "$OLD_IMAGE" ] || fail_preflight "preflight_env" "Could not read current image for ${POOL} from ${ENV_FILE}."
  OLD_RESUME="$(get_kv "$POOL_ENV_FILE" "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED" | tr -d "\"'")"
  [[ "$OLD_RESUME" =~ ^(true|false)?$ ]] || fail_preflight "preflight_env" "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED in ${POOL_ENV_FILE} must be true or false."

  # Before closing the pool: inspect BOTH running cell containers (ref and immutable image ID)
  # and require exact 1 running container per cell, no extra containers with another image,
  # matching each other AND equal to the saved image in .env.
  env_img_id="$(image_id "$OLD_IMAGE")"
  [ -n "$env_img_id" ] || fail_preflight "preflight_old_image" "Saved image ${OLD_IMAGE} in ${ENV_FILE} is not present on the host."
  cid1="$(single_running_cid "$CELL1")" || cid1=""
  cid2="$(single_running_cid "$CELL2")" || cid2=""
  if [ -z "$cid1" ] || [ -z "$cid2" ]; then
    fail_preflight "preflight_old_image" "Both ${CELL1} and ${CELL2} must have one running container before starting a fresh ${POOL} move."
  fi
  info1="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Config.Image}} {{.Image}}' "$cid1" 2>>"$DETAIL_LOG" || true)"
  info2="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.Config.Image}} {{.Image}}' "$cid2" 2>>"$DETAIL_LOG" || true)"
  read -r ref1 id1 <<<"$info1"; read -r ref2 id2 <<<"$info2"
  if [ -z "$ref1" ] || [ -z "$id1" ] || [ -z "$ref2" ] || [ -z "$id2" ]; then
    fail_preflight "preflight_old_image" "Could not inspect running image identity of ${CELL1} and ${CELL2}."
  fi
  if [ "$ref1" != "$ref2" ] || [ "$id1" != "$id2" ]; then
    fail_preflight "preflight_old_image_mismatch" "Running ${CELL1} and ${CELL2} do not share the same image ref and immutable ID; refusing with nothing changed."
  fi
  if [ "$ref1" != "$OLD_IMAGE" ] || [ "$id1" != "$env_img_id" ]; then
    fail_preflight "preflight_old_image_mismatch" "Saved image in ${ENV_FILE} differs from the running ${POOL} cell containers; refusing with nothing changed."
  fi
  if ! check_pool_containers_image "$id1" 1; then
    fail_preflight "preflight_old_image_mismatch" "An existing ${IMG_CHECK_SVC:-${POOL}} container does not match the running image ID; refusing with nothing changed."
  fi
  OLD_IMAGE_ID="$id1"
  old_repo="${OLD_IMAGE%@*}"
  if [[ "${old_repo##*/}" == *:* ]]; then old_repo="${old_repo%:*}"; fi
  OLD_IMAGE_DIGEST=""
  while IFS= read -r rd; do
    if [[ "$rd" == "${old_repo}@sha256:"* ]] && [[ "$rd" =~ ^[^[:space:]@]+@sha256:[0-9a-f]{64}$ ]]; then
      OLD_IMAGE_DIGEST="$rd"; break
    fi
  done < <(run_bounded "$CMD_TIMEOUT" docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' "$OLD_IMAGE_ID" 2>>"$DETAIL_LOG" || true)

  f1="$(read_cell_flows "$CELL1" || true)"
  f2="$(read_cell_flows "$CELL2" || true)"
  read -r c1_ch c1_seq <<<"$f1"
  read -r c2_ch c2_seq <<<"$f2"
  if [ -z "$c1_ch" ] || [ -z "$c1_seq" ] || [ -z "$c2_ch" ] || [ -z "$c2_seq" ] || [ "$c1_ch" != "$c2_ch" ]; then
    fail_preflight "flows_unreadable" "Could not read flow channel and list number from both ${POOL} cells; refusing before closing."
  fi
  want_ch="${FLOWS_CHANNEL:-$(get_kv "$ENV_FILE" FLOWS_CHANNEL)}"; [ -n "$want_ch" ] || want_ch="production"
  if [ "$c1_ch" != "$want_ch" ]; then
    fail_preflight "flow_channel_changed" "Refusing ${ACTION} of ${POOL}: running cells use flow channel '${c1_ch}', deploy has '${want_ch}'. No container or file was changed."
  fi
  FLOW_CHANNEL="$c1_ch"
  FLOW_SEQ=$(( c1_seq > c2_seq ? c1_seq : c2_seq ))
  echo ">>> [${POOL}] Pre-move flow list: channel=${FLOW_CHANNEL} seq=${FLOW_SEQ}"
fi

# Always keep the release tag (repo:sha-<tag>) in .env and pins as everywhere else;
# record ID and digest in the move state. On restore, require the exact recorded
# OLD_IMAGE_ID locally before touching the pool or DB (read-only at preflight);
# Step 6 binds the local release tag to OLD_IMAGE_ID before starting cells.
START_IMAGE="$NEW_IMAGE"
if [ "$MOVE_ACTION" = "restore" ]; then
  if [ -z "${FLOW_CHANNEL:-}" ] || [[ ! "${FLOW_SEQ:-}" =~ ^[0-9]+$ ]]; then
    fail_preflight "restore_flows_missing" "Move file for ${POOL} does not record pre-move flow channel and list number; refusing restore to keep the pool closed."
  fi
  have_old_id="$(image_id "$OLD_IMAGE_ID")"
  if [ -z "$have_old_id" ] || [ "$have_old_id" != "$OLD_IMAGE_ID" ]; then
    fail_preflight "preflight_restore_image_mismatch" "Recorded immutable image ID for restore is not present on the host; refusing without touching the database."
  fi
fi

if [ -e "${STATE_DIR}/move-${OTHER_POOL}.env" ] || [ -L "${STATE_DIR}/move-${OTHER_POOL}.env" ]; then
  fail_preflight "other_pool_unfinished" "Pool ${OTHER_POOL} has an unfinished move; finish ${OTHER_POOL} before starting ${POOL}."
fi
# Either pool may go first. The other one serves alone meanwhile, so a new move starts
# only while both of its cells are healthy. One that has begun may always be finished.
if [ "$FRESH_MOVE" = "1" ]; then
  if ! check_cell_healthy "${OTHER_POOL}-cell-1" || ! check_cell_healthy "${OTHER_POOL}-cell-2"; then
    fail_preflight "other_pool_unhealthy" "Both ${OTHER_POOL} cells must pass live health checks before starting ${POOL}."
  fi
fi

DB_CID="$(single_running_cid "$DB_SVC")" || fail_preflight "preflight_db" "Database container ${DB_SVC} is not running."
if [ "$FRESH_MOVE" = "1" ]; then check_db_image; fi
if [ "$MOVE_ACTION" != "restore" ]; then
  WANT_IMG_ID="$(image_id "$START_IMAGE")"
  [ -n "$WANT_IMG_ID" ] || fail_preflight "preflight_image" "Target image ${START_IMAGE} is not present on the host."
else WANT_IMG_ID="$OLD_IMAGE_ID"; fi
target_config_ok || fail_preflight "preflight_config" "Docker Compose config check failed."
run_psql "$DB_CID" postgres -c 'SELECT 1' >/dev/null || fail_preflight "preflight_db" "Database ${DB_SVC} did not answer SELECT 1."
if [ "$MOVE_ACTION" = "upgrade" ]; then
  run_psql "$DB_CID" elsa -c 'SELECT 1' >/dev/null || fail_preflight "preflight_db" "Database 'elsa' on ${DB_SVC} did not answer SELECT 1."
fi
if ! check_db_volume running; then
  if [ "$FRESH_MOVE" = "1" ]; then fail_preflight "preflight_db_volume" "${DB_WHY}. The pool was not closed and no container was changed. Do nothing by hand and tell the coordinator."; fi
  fail_same_action "database_volume" "${DB_WHY}. No cell and no database was touched by this attempt." "$VOLUME_FIRST"
fi
# Also for reset_empty: an upgrade that goes forward from it compares with this snapshot.
if [ "$MOVE_ACTION" != "restore" ] && [ "$FRESH_MOVE" = "1" ] && [ -n "${cur_engine:-}" ] && [ -n "${TARGET_ENGINE:-}" ]; then
  check_startable_flows "$cur_engine" "$TARGET_ENGINE" "$FLOW_CHANNEL"
fi

# First look, while nothing has changed. The one that decides comes after the pool is closed and stopped:
# only then can no new run start.
if open_runs_matter; then
  check_open_runs
  if ! open_runs_accepted; then refuse_open_runs fail_preflight; fi
fi

# Everything read-only that can fail later runs once now, while the pool is open and serving:
# a failure here changes nothing. The checks run again below once the pool is stopped.
if [ "$MOVE_ACTION" = "upgrade" ] && [ "$FRESH_MOVE" = "1" ]; then
  [ "$(image_id "$OLD_IMAGE_ID")" = "$OLD_IMAGE_ID" ] \
    || fail_preflight "preflight_old_image" "The image the ${POOL} cells run on is not present on the host, so there would be no way back."
  # What a killed run left behind (this script holds the lock) must not take up the space.
  trial_dump="${STATE_DIR}/.trial-${POOL}.pgdump.gz"
  rm -f "$trial_dump" "${STATE_DIR}/elsa-${POOL}-"*.pgdump.gz.tmp.*
  check_space "$DB_CID" || fail_preflight "preflight_disk" "Not enough free space (need >= 3x DB size and >= ${MIN_FREE_MIB} MiB at backup dir and DB volume)."
  dump_database "$trial_dump" || fail_preflight "preflight_backup" "A trial backup of ${DB_SVC} failed or could not be verified."
  rm -f "$trial_dump"
  echo ">>> [${POOL}] Trial backup verified; before closing:"
  report_stuck_runs
  check_unexpected_runs
  if { [ "$nb_v" != "none" ] || [ "$db_v" != "none" ]; } && [ "$ACCEPT_UNEXPECTED_RUNS" != "1" ]; then
    fail_preflight "unexpected_runs" "Unexpected unfinished runs in ${POOL}, or they could not be read (non-brain=${nb_v}, disabled-brain=${db_v}). Nothing was changed. Clear them up, or run upgrade with pool_upgrade_accept_unexpected_runs=true."
  fi
fi

if [ "$PHASE" != "reopening" ]; then
  gateway_cells "check_open" "$FRESH_MOVE" || fail_preflight "preflight_gateway" "Gateway check failed: both ${POOL} cells must be registered and both ${OTHER_POOL} cells active; a new move also needs both ${POOL} cells active. Register an offline cell again first (\"Manual recovery when move state is lost\" in docs/HETZNER-DEPLOYMENT.md)."
  if [ -z "$PHASE" ]; then
    check_space "$DB_CID" || fail_preflight "preflight_disk" "Not enough free space (need >= 3x DB size and >= ${MIN_FREE_MIB} MiB at backup dir and DB volume)."
    if [ -n "$BACKUP_FILE" ]; then verify_backup "$DB_CID" "$BACKUP_FILE" "$BACKUP_SHA256" || fail_preflight "preflight_backup" "Saved backup failed verification."; fi
  fi
  if [ "$FRESH_MOVE" = "1" ] && [ -z "$PHASE" ]; then
    rem_budget=$(( RUN_DEADLINE_SECONDS - (SECONDS - RUN_START_SECONDS) ))
    if [ "$rem_budget" -lt "$CLOSE_TO_END_BUDGET" ]; then
      fail_preflight "insufficient_time" "Only ${rem_budget}s left in the ${RUN_DEADLINE_SECONDS}s run budget (need ${CLOSE_TO_END_BUDGET}s to finish or go back safely); nothing was changed."
    fi
  fi
  # Re-check for a foreign DB session / backup right before closing the pool.
  refuse_if_foreign_session "$DB_CID"

  if [ "$MOVE_ACTION" != "restore" ] && [ "$FRESH_MOVE" = "1" ]; then
    if [ -z "$FLOW_SNAPSHOT_JSON" ]; then
      fail_preflight "flow_manifest_mismatch" "Pre-move loaded flow snapshot is empty for ${POOL}; refusing before closing."
    fi
    atomic_write "${STATE_DIR}/flows-${POOL}-${MOVE_ID}.json" "$FLOW_SNAPSHOT_JSON" \
      || fail_stop "write_move_file" "Could not write pre-move loaded flow snapshot."
  fi
  # The optional Studio services that will be stopped with the cells: going back starts them again.
  note_studio || fail_preflight "preflight_studio" "Could not list the running Studio services of ${POOL}; no cell was touched by this attempt."
  write_move_file
  echo ">>> [${POOL}] Move ID: ${MOVE_ID}"

  # Step 2: set both cells offline directly (retrying up to 3x each) and read back.
  arm_go_back
  echo ">>> [${POOL}] Closing pool in gateway"
  close_pool "$CELL1" || fail_stop "close_pool" "Could not confirm both ${POOL} cells are offline."
  if [ -z "$CLOSED_AT" ] || [ "$PHASE" = "fix_forward" ]; then CLOSED_AT="$(date +%s)"; fi
  STOP_GIVEN="yes"; write_move_file
  t0=$SECONDS
  if [ "$DRAIN_WAIT" -gt 0 ] && [ -n "$(run_bounded "$CMD_TIMEOUT" "${DC[@]}" ps -q --status running "$CELL1" "$CELL2" 2>/dev/null)" ]; then sleep "$DRAIN_WAIT"; fi
  t_drain=$((SECONDS - t0))

  # Step 3: stop both cells cleanly (half-started or already stopped is fine). The command keeps
  # the lock (FD 9): if only this script is killed, nobody else starts cells while it still runs.
  t0=$SECONDS
  echo ">>> [${POOL}] Stopping ${CELL1} and ${CELL2} cleanly (-t ${STOP_TIMEOUT})"
  STOP_STARTED=1
  ( run_bounded --keep-lock --exec "$STOP_LIMIT" "${DC[@]}" stop -t "$STOP_TIMEOUT" "$CELL1" "$CELL2" ) >>"$DETAIL_LOG" 2>&1 &
  stop_pid=$!; test_hook "during_stop"
  wait "$stop_pid" || { stop_pid=""; fail_stop "stop_cells" "Failed stopping ${POOL} cells."; }
  stop_pid=""
  stop_studio
  assert_pool_stopped
  STOP_STARTED=0 STOP_BEFORE=0 STOP_GIVEN=""
  test_hook "after_stop"
  for svc in "$CELL1" "$CELL2"; do
    cid_out="$(service_cids all "$svc")" || fail_stop "stop_inspect" "Could not query ${svc}."
    svc_seen=0
    while IFS= read -r cid; do
      if [ -z "$cid" ]; then continue; fi
      svc_seen=$((svc_seen + 1))
      info="$(run_bounded "$CMD_TIMEOUT" docker inspect --format '{{.State.Status}} {{.State.ExitCode}} {{.State.OOMKilled}}' "$cid" 2>>"$DETAIL_LOG")" || fail_stop "stop_inspect" "Could not inspect ${svc}."
      st="" ec="" oom=""
      read -r st ec oom <<<"$info"
      if [ "$st" = "created" ] || { [ "$st" = "exited" ] && [ "$ec" = "0" ] && [ "$oom" = "false" ]; }; then echo "${svc}: stopped cleanly"
      elif [ "$ACCEPT_UNCLEAN_STOP" = "1" ]; then UNCLEAN_ACCEPTED=1; echo "::warning title=Unclean cell stop accepted::${svc} exited with status=${st} exit=${ec} oom=${oom}."
      elif [ "$PHASE" = "fix_forward" ]; then fail_stop "unclean_stop" "${svc} did not stop cleanly (status=${st}, exit=${ec}, oom=${oom}). Look at its log, then repeat with pool_upgrade_accept_unclean_stop=true."
      elif [ "$PHASE" = "db_done" ]; then fail_stop "unclean_stop" "${svc} did not stop cleanly (status=${st}, exit=${ec}, oom=${oom}). Re-run ${MOVE_ACTION} with pool_upgrade_accept_unclean_stop=true (database will not be touched again)."
      elif [ -n "$BACKUP_FILE" ] && [ -n "$BACKUP_SHA256" ]; then fail_stop "unclean_stop" "${svc} did not stop cleanly (status=${st}, exit=${ec}, oom=${oom}). After investigating the unclean stop, start a new dispatch with pool_upgrade_accept_unclean_stop=true. You may also choose restore with an empty tag, pool_upgrade_restore_move_id=${MOVE_ID}, and the same acceptance flag if you intend to roll back to the checked backup."
      else fail_stop "unclean_stop" "${svc} did not stop cleanly (status=${st}, exit=${ec}, oom=${oom}). Start a new dispatch with pool_upgrade_accept_unclean_stop=true (no checked backup exists yet, so restore is not available)."; fi
    done <<<"$cid_out"
    if [ "$svc_seen" -eq 0 ]; then echo "${svc}: not present"; fi
  done
  t_stop=$((SECONDS - t0))

  # The gateway takes no new run and both cells are stopped. Once their last database sessions have ended,
  # too, nothing they still had to write is missing: what is open now is all there is.
  if open_runs_matter; then
    require_clear_elsa_sessions "$DB_CID" "count the open runs"
    check_open_runs
    if ! open_runs_accepted; then refuse_open_runs fail_stop; fi
  fi
else
  [ -f "$CELLS_FILE" ] || fail_stop "preflight_gateway" "Saved registrations missing during reopening."
  # Re-check for a foreign DB session / backup right before closing the pool.
  refuse_if_foreign_session "$DB_CID"

  # It may run again since the last attempt.
  note_studio || fail_preflight "preflight_studio" "Could not list the running Studio services of ${POOL}; no cell was touched by this attempt."
  write_move_file
  echo ">>> [${POOL}] Move ID: ${MOVE_ID}"
  echo ">>> [${POOL}] Ensuring pool is closed before retrying reopening"
  close_pool "$CELL1" || fail_stop "close_pool" "Could not confirm both ${POOL} cells are offline before retrying reopening."
  stop_studio
  # The start below replaces the database's container if the Compose file names another image for it by now,
  # and leaves cells alone that ran before the database came back without this script, or that don't answer.
  if inspect_pool_stopped; then
    if [ -n "$STOP_GIVEN" ]; then note_stop "" || true; fi
  else
    db_rc=0; db_stays || db_rc=$?
    if [ "$db_rc" -eq 2 ]; then
      fail_same_action "database_image" "Could not read which image ${DB_SVC} runs, or which one the Compose file names. No cell and no database was stopped or started."
    elif [ "$db_rc" -eq 1 ] || [ "$STOP_BEFORE" = "1" ] || cell_before_db || cell_does_not_answer; then
      stop_cells_before_db || fail_stop "stop_cells" "Could not confirm that both ${POOL} cells are offline in the gateway and stopped; no cell and no database was started."
    fi
  fi
fi

if [ -z "$PHASE" ]; then
  # Step 4: backup only if move file has no checked backup yet.
  t0=$SECONDS
  # Once the database work has begun, a new backup would no longer hold what was there before.
  if [ -n "$DB_STATE" ] && { [ "$BACKUP_FILE" != "${STATE_DIR}/elsa-${POOL}-${MOVE_ID}.pgdump.gz" ] || [ -z "$BACKUP_SHA256" ]; }; then
    fail_stop "backup_verify" "The move file names no backup of this move, and its database work has begun; the database was not touched by this attempt."
  fi
  if [ -z "$BACKUP_FILE" ] || [ -z "$BACKUP_SHA256" ]; then
    echo ">>> [${POOL}] Backing up ${DB_SVC} and verifying full archive (move_id=${MOVE_ID})"
    dump="${STATE_DIR}/elsa-${POOL}-${MOVE_ID}.pgdump.gz"; tmp_dump="${dump}.tmp.$$"
    check_space "$DB_CID" || fail_stop "backup_space" "Not enough free space for the backup; database was not modified."
    dump_database "$tmp_dump" || fail_stop "backup" "Database backup failed or could not be verified; database was not modified."
    sha="$DUMP_SHA"
    mv "$tmp_dump" "$dump" || { rm -f "$tmp_dump"; fail_stop "backup" "Could not finalize backup file."; }
    BACKUP_FILE="$dump"; BACKUP_SHA256="$sha"; write_move_file
    echo ">>> [${POOL}] Backup verified"
  else
    verify_backup "$DB_CID" "$BACKUP_FILE" "$BACKUP_SHA256" || fail_stop "backup_verify" "Existing backup in move file failed verification."
  fi
  t_backup=$((SECONDS - t0))

  # Step 5: for restore / reset_empty: record DB_STATE before drop, clear after load/create finishes.
  if [ "$MOVE_ACTION" = "restore" ] || [ "$MOVE_ACTION" = "reset_empty" ]; then
    t0=$SECONDS
    require_db_volume "The database was not changed by this attempt."
    # From here on the database changes: the old cells can't simply start again.
    CAN_GO_BACK=0
    DB_STATE="$MOVE_ACTION" HELD=(); write_move_file
    echo ">>> [${POOL}] Recreating database 'elsa' (${MOVE_ACTION})"
    require_clear_elsa_sessions "$DB_CID" "drop database 'elsa'"
    run_psql "$DB_CID" postgres <<<"DROP DATABASE IF EXISTS elsa;" || fail_stop "db_drop" "Failed dropping database 'elsa'."
    test_hook "between_drop_and_create"
    require_clear_elsa_sessions "$DB_CID" "create database 'elsa'"
    run_psql "$DB_CID" postgres <<<"CREATE DATABASE elsa OWNER elsa;" || fail_stop "db_create" "Failed creating database 'elsa'."
    if [ "$MOVE_ACTION" = "restore" ]; then
      require_db_volume "The backup was not loaded."
      echo ">>> [${POOL}] Loading verified backup into 'elsa'"
      require_clear_elsa_sessions "$DB_CID" "load backup into 'elsa'"
      # pg_restore keeps FD 9 so a load never keeps writing after the deploy lock is free.
      # shellcheck disable=SC2016
      run_bounded "$DUMP_LIMIT" gunzip -c "$BACKUP_FILE" 2>>"$DETAIL_LOG" \
        | ( if [ "${TEST_KILL_AT:-}" = "during_load" ] && ! is_prod_path "$COMPOSE_DIR" && ! is_prod_path "$STATE_DIR"; then dd bs=4096 count=1 2>/dev/null; if [ -n "${TEST_KILL_MARKER:-}" ]; then : > "$TEST_KILL_MARKER"; fi; sleep 60; else cat; fi ) 9>&- \
        | run_bounded --keep-lock "$DUMP_LIMIT" docker exec -i "$DB_CID" sh -c 't="$1"; export PGAPPNAME="$2"; exec timeout -k 10 "$t" pg_restore -U "$POSTGRES_USER" -d elsa --no-owner --exit-on-error' _ "$DUMP_TIMEOUT" "$DB_APP_NAME" >/dev/null 2>>"$DETAIL_LOG" \
        || fail_stop "restore_load" "Failed loading backup into 'elsa'."
    fi
    run_psql "$DB_CID" elsa -c 'SELECT 1' >/dev/null || fail_stop "db_verify" "Database 'elsa' did not answer SELECT 1 after ${MOVE_ACTION}."
    DB_STATE=""; PHASE="db_done"
    write_move_file
    t_db=$((SECONDS - t0))
  fi
  assert_pool_stopped
fi

# Before starting new cells on upgrade (pool stopped, backup kept): the way back is still there,
# and nothing has turned up since the checks on the open pool.
if [ "$MOVE_ACTION" = "upgrade" ] && [ "$PHASE" != "reopening" ]; then
  t0=$SECONDS
  if [ -z "$PHASE" ] && [ "$(image_id "$OLD_IMAGE_ID")" != "$OLD_IMAGE_ID" ]; then
    fail_stop "old_image_gone" "The image the ${POOL} cells ran on is no longer present on the host; no new cell was started by this attempt."
  fi
  if [ "$(image_id "$START_IMAGE")" != "$WANT_IMG_ID" ]; then
    fail_stop "target_image_changed" "Target image ${START_IMAGE} is gone or names another image than when this attempt began; no new cell was started by this attempt."
  fi
  target_config_ok || fail_stop "target_config" "Docker Compose config check failed on the stopped pool; no new cell was started by this attempt."
  report_stuck_runs
  check_unexpected_runs
  t_check=$((SECONDS - t0))
  if [ "$nb_v" = "none" ] && [ "$db_v" = "none" ]; then
    UNEXPECTED_ACCEPTED=0
  else
    if [ "$ACCEPT_UNEXPECTED_RUNS" = "1" ]; then
      echo "::warning title=Unexpected unfinished runs accepted::Continuing ${POOL} upgrade with non-brain=${nb_v}, disabled-brain=${db_v} (accepted via pool_upgrade_accept_unexpected_runs)."
    elif [ "$PHASE" = "fix_forward" ]; then
      fail_stop "unexpected_runs" "Unexpected unfinished runs found while ${POOL} is stopped (non-brain=${nb_v}, disabled-brain=${db_v}). Re-run upgrade with pool_upgrade_accept_unexpected_runs=true (restore and reset_empty are refused after reopening)."
    else
      fail_stop "unexpected_runs" "Unexpected unfinished runs found while ${POOL} is stopped (non-brain=${nb_v}, disabled-brain=${db_v}). Decide whether to continue (re-run upgrade with pool_upgrade_accept_unexpected_runs=true) or roll back (run restore with pool_upgrade_restore_move_id=${MOVE_ID})."
    fi
  fi
fi

# Step 6: set image & switch, start both cells, check health & stuck runs (always, also during reopening).
t0=$SECONDS
# Compose may replace the database's container with this start, and then takes the volume that its file names. So that one has
# to be the pool's now, and the container that runs afterwards is looked at again before anything opens.
require_db_volume "No new cell was started by this attempt."
if [ "$MOVE_ACTION" = "restore" ] && ! bind_tag "$START_IMAGE" "$OLD_IMAGE_ID"; then
  fail_stop "start_cells" "Local tag ${START_IMAGE} does not point to recorded immutable image ID."
fi
write_pool_settings "$START_IMAGE" "$NEW_RESUME" 1 || fail_stop "update_env" "Could not write the pool's image and resume switch."
echo ">>> [${POOL}] Starting ${CELL1} and ${CELL2} together"
# Go-back stays armed until CELLS_STARTED=yes is durably saved on disk; a failed write goes back.
# Also record NEW_IMAGE_ID in STARTED_IMAGE_IDS and LAST_UPGRADE_IMAGE_ID before starting
# upgrade cells so an interrupted target is remembered across fix-forward and aborted restores.
prev_cs="$CELLS_STARTED"
prev_started="$STARTED_IMAGE_IDS"
prev_last_upg="$LAST_UPGRADE_IMAGE_ID"
prev_max_eng="$MAX_STARTED_ENGINE"
if [ "$CELLS_STARTED" != "yes" ] || [ -n "${HELD[0]:-}" ]; then
  CELLS_STARTED="yes" HELD=()
fi
if [ "$MOVE_ACTION" != "restore" ] && [[ "${TARGET_ENGINE:-}" =~ ^[1-9][0-9]*$ ]]; then
  if [ "$TARGET_ENGINE" -gt "${MAX_STARTED_ENGINE:-0}" ]; then
    MAX_STARTED_ENGINE="$TARGET_ENGINE"
  fi
fi
if [ "$MOVE_ACTION" = "upgrade" ] && [ -n "$NEW_IMAGE_ID" ]; then
  if ! has_prior_id "$STARTED_IMAGE_IDS" "$NEW_IMAGE_ID"; then
    STARTED_IMAGE_IDS="$(add_prior_id "$STARTED_IMAGE_IDS" "$NEW_IMAGE_ID")"
  fi
  LAST_UPGRADE_IMAGE_ID="$NEW_IMAGE_ID"
fi
STOP_GIVEN="yes"  # for the start below (up_services)
if ! write_move_file_raw; then
  CELLS_STARTED="$prev_cs"
  STARTED_IMAGE_IDS="$prev_started"
  LAST_UPGRADE_IMAGE_ID="$prev_last_upg"
  MAX_STARTED_ENGINE="$prev_max_eng"
  STOP_GIVEN=""
  fail_stop "write_move_file" "Could not record in the move file that the cells are about to be started; none was started."
fi
# From here on the new cells may start and write to the database: the way back is restore.
CAN_GO_BACK=0
CELL_START_TRIED=1 UNCLEAN_ACCEPTED=0
# The cells that this start began don't go on working on a database that is not the pool's, or that can't be read.
fail_other_data() {
  local what=""
  STEP_FIRST="$VOLUME_FIRST"; what="${DB_WHY}: $(stop_cells_again)."
  set_next_step
  fail_post_move "database_after_start" "$what"
}
if [ "$PHASE" != "reopening" ] && [ "${TEST_KILL_AT:-}" = "after_one_started" ] && ! is_prod_path "$COMPOSE_DIR" && ! is_prod_path "$STATE_DIR"; then
  up_rc=0; up_services "$CELL1" || up_rc=$?
  if [ "$up_rc" -eq 3 ]; then fail_other_data; fi
  [ "$up_rc" -eq 0 ] || fail_stop "start_cells" "Failed starting ${CELL1}."
  test_hook "after_one_started"
fi
up_extra=()
if [ "$MOVE_ACTION" = "restore" ] && [ "$prev_cs" = "yes" ] && [ "$PHASE" != "reopening" ]; then
  up_extra+=(--force-recreate)
fi
up_rc=0; up_services "${up_extra[@]}" "$CELL1" "$CELL2" || up_rc=$?
if [ "$up_rc" -eq 2 ]; then
  set_next_step
  fail_post_move "database_after_start" "After the start of the ${POOL} cells there is not exactly one running container of ${DB_SVC}, or that could not be read."
fi
if [ "$up_rc" -eq 3 ]; then fail_other_data; fi
[ "$up_rc" -eq 0 ] \
  || { if [ "$PHASE" = "fix_forward" ] || [ "$PHASE" = "reopening" ]; then fail_stop "start_cells" "The ${POOL} cells did not start healthy (${MOVE_ACTION}, reopening had begun)."
       elif [ "$PHASE" = "db_done" ]; then fail_stop "start_cells" "Cells did not start healthy after database step (database will not be touched again)."
       else fail_stop "start_cells" "New cells did not start healthy. Run restore (pool_upgrade_restore_move_id=${MOVE_ID}) or upgrade with a fixed tag."; fi; }

restore_deadline=$(( SECONDS + WAIT_TIMEOUT ))
rc1=0 rc2=0; wait_cell_ready "$CELL1" 9>&- & p1=$!; wait_cell_ready "$CELL2" 9>&- & p2=$!
wait "$p1" || rc1=$?; wait "$p2" || rc2=$?
if [ "$rc1" -ne 0 ] || [ "$rc2" -ne 0 ]; then
  fail_stop "health_check" "One or both ${POOL} cells failed health checks or image verification."
fi
if [ "$MOVE_ACTION" = "restore" ]; then
  if [ -z "${FLOW_CHANNEL:-}" ] || [[ ! "${FLOW_SEQ:-}" =~ ^[0-9]+$ ]]; then
    fail_stop "restore_flows_missing" "Move file for ${POOL} does not record pre-move flow channel and list number; refusing to open the pool."
  fi
  wait_restore_flows_fresh "$CELL1" "$CELL2" "$restore_deadline" \
    || fail_stop "restore_flows_stale" "Restored ${POOL} cells did not confirm a fresh flow list check (need channel=${FLOW_CHANNEL}, seq>=${FLOW_SEQ}, checked_at>container_start, no last_failure; ${RESTORE_FLOW_REASON}); pool remains CLOSED. Fix the flow store and repeat restore (pool_upgrade_restore_move_id=${MOVE_ID})."
fi
verify_post_move_flows
echo ">>> [${POOL}] Post-move flow list: channel=${VERIFIED_LIST% *} seq=${VERIFIED_LIST##* }"
t_start=$((SECONDS - t0))

t0=$SECONDS
report_stuck_runs
t_stuck=$((SECONDS - t0))

# Step 7: write pin, re-check live health right before registering, reopen & read back, re-check live health right after reopening.
TAG="$(tag_of_image "$NEW_IMAGE")"
atomic_write "$PIN_FILE" "$(printf 'PIN_IMAGE=%q\nPIN_TAG=%q\n' "$START_IMAGE" "$TAG")" || fail_stop "write_pin" "Could not write pin file on disk."
test_hook "after_pin"
if ! check_cell_live "$CELL1" || ! check_cell_live "$CELL2"; then
  fail_stop "pre_reopen_health" "One or both ${POOL} cells failed the live health check right before reopening; opened nothing."
fi
# A list published since the comparison: compare again, so that what opens is what was checked.
for recheck in 1 2 3 last; do
  if list_still_current; then break; fi
  if [ "$recheck" = "last" ]; then fail_post_move_flows_behind "the list changed again and again"; fi
  echo ">>> [${POOL}] The flow list changed since the comparison, or could not be read; comparing again"
  verify_post_move_flows
done
if [ "$PHASE" != "reopening" ]; then PHASE="reopening"; write_move_file; fi

t0=$SECONDS
echo ">>> [${POOL}] Reopening pool in gateway"; POOL_STATE="unknown"
if ! open_pool; then
  if close_pool "$failed_cell"; then fail_stop "reopen" "Reopening ${POOL} failed; closed both cells again."; fi
  fail_stop "reopen" "Reopening ${POOL} failed and closing back could not be confirmed. Look at the gateway first."
fi
sick_cell=""
if ! check_cell_live "$CELL1"; then sick_cell="$CELL1"; elif ! check_cell_live "$CELL2"; then sick_cell="$CELL2"; fi
if [ -n "$sick_cell" ]; then
  if close_pool "$sick_cell"; then fail_stop "post_reopen_health" "One or both ${POOL} cells failed the live health check right after reopening; closed both cells again."; fi
  fail_stop "post_reopen_health" "One or both ${POOL} cells failed the live health check right after reopening and closing back could not be confirmed. Look at the gateway first."
fi
t_reopen=$((SECONDS - t0))
POOL_STATE="reopened"; closed_s=$(( $(date +%s) - ${CLOSED_AT:-$(date +%s)} )); if [ "$closed_s" -lt 0 ]; then closed_s=0; fi
echo ">>> [${POOL}] pool closed duration (${MOVE_ACTION}): ${closed_s}s (drain=${t_drain}s stop=${t_stop}s backup=${t_backup}s check=${t_check}s db=${t_db}s start_health=${t_start}s stuck=${t_stuck}s reopen=${t_reopen}s); the gateway holds requests up to 45s while closed unless waiter limits are reached"
if [ "$closed_s" -gt "$CLOSED_WARN_SECONDS" ]; then echo "::warning title=Pool ${POOL} closed duration::Pool ${POOL} was closed for ${closed_s}s (threshold ${CLOSED_WARN_SECONDS}s)."; fi

# Step 8: record superseded prior image IDs (including any interrupted targets recorded in
# STARTED_IMAGE_IDS across fix-forward or aborted restores), clear transient move fields once
# the move or restore has really finished, rename move file to done file in one step,
# remove saved flow lists without a backup, print final line.
if [ "$MOVE_ACTION" = "upgrade" ]; then
  next_prior="$PRIOR_IMAGE_IDS"
  if [ -n "$OLD_IMAGE_ID" ] && [ -n "$NEW_IMAGE_ID" ] && [ "$OLD_IMAGE_ID" != "$NEW_IMAGE_ID" ]; then
    next_prior="$(add_prior_id "$next_prior" "$OLD_IMAGE_ID")"
  fi
  if [ -n "$STARTED_IMAGE_IDS" ]; then
    next_prior="$(merge_prior_ids_except "$next_prior" "$STARTED_IMAGE_IDS" "$NEW_IMAGE_ID")"
  fi
  if [ "$next_prior" != "$PRIOR_IMAGE_IDS" ] || [ -n "$STARTED_IMAGE_IDS" ] || [ -n "$LAST_UPGRADE_IMAGE_ID" ] || [ -n "$CELL_DB_ADDRS" ]; then
    PRIOR_IMAGE_IDS="$next_prior"
    STARTED_IMAGE_IDS=""
    LAST_UPGRADE_IMAGE_ID=""
    CELL_DB_ADDRS=""
    write_move_file
  fi
elif [ "$MOVE_ACTION" = "restore" ] && { [ -n "$STARTED_IMAGE_IDS" ] || [ -n "$LAST_UPGRADE_IMAGE_ID" ] || [ -n "$CELL_DB_ADDRS" ]; }; then
  STARTED_IMAGE_IDS=""
  LAST_UPGRADE_IMAGE_ID=""
  CELL_DB_ADDRS=""
  write_move_file
elif [ "$MOVE_ACTION" = "reset_empty" ] && { [ -n "$PRIOR_IMAGE_IDS" ] || [ -n "$STARTED_IMAGE_IDS" ] || [ -n "$LAST_UPGRADE_IMAGE_ID" ] || [ -n "$CELL_DB_ADDRS" ]; }; then
  PRIOR_IMAGE_IDS=""
  STARTED_IMAGE_IDS=""
  LAST_UPGRADE_IMAGE_ID=""
  CELL_DB_ADDRS=""
  write_move_file
fi
mv "$MOVE_FILE" "$DONE_FILE" || fail_stop "finish_move" "Could not rename move file to done file."
# Backups stay: move-backups.sh removes them once checked encrypted copies exist
# (docs/BACKUPS.md). A saved flow list goes when its backup and the copy are gone.
while IFS= read -r f; do
  if [ -z "$f" ]; then continue; fi
  sbase="$(basename "$f" .json)"
  smid="${sbase#flows-"${POOL}"-}"
  sdump="${STATE_DIR}/elsa-${POOL}-${smid}.pgdump.gz"
  if [ "$smid" != "$MOVE_ID" ] && [ ! -e "$sdump" ] && [ ! -e "$sdump.age" ]; then
    rm -f "$f"
  fi
done < <(ls -1t "${STATE_DIR}/flows-${POOL}-"*.json 2>/dev/null || true)
test_hook "before_final_line"; printf 'POOL_MOVE_DONE action=%s pool=%s tag=%s\n' "$MOVE_ACTION" "$POOL" "$TAG"
