#!/usr/bin/env bash
# Rolls the Elsa cells one by one within each pool using
# `docker compose ... up -d -t 60 --wait --wait-timeout <N> <cell>` (without
# `--no-deps`, so Compose < 2.29.3 keeps `depends_on` in the config hash and
# matches containers created by a full-project `up`):
# - Unchanged running cells are left untouched (same container id and start
#   time; gateway-only deploys and single-pool moves never restart them, except the stuck cell below).
# - Changed cells are replaced with `-t 60` (SIGTERM + 60s grace, longer than
#   .NET's 30s default ShutdownTimeout) and waited on until healthy before the
#   next cell in that pool is touched.
# - After a replacement, docker events for the old container are checked to
#   log "<cell>: stopped cleanly", warning "<cell>: was killed", or warning
#   "<cell>: unknown whether it stopped cleanly" if event history is missing
#   or unreadable (warnings never stop the deploy).
# - Distinguishes "no such container" from Docker query errors (`ps`/`inspect`
#   failing): on a Docker error, stops with an error before touching any cell
#   of that pool.
# - Within a pool, any down/unhealthy cell is repaired FIRST before touching a
#   healthy neighbour; before changing a healthy cell, at least one neighbour
#   must be healthy. If a cell cannot be made healthy, remaining cells stay
#   running and this exits non-zero with a clear error.
# - When a pool's database started after its cells (the deploy has just replaced it), those cells
#   end some seconds later and Docker starts them again. Waits for the running ones before it
#   looks at the pool, at most a minute, and then goes on by the rules above.
# - Looks at all cells of a pool once more when the last one is done, and waits for one that isn't
#   healthy any more.
# - A cell that runs on without getting healthy doesn't end, so Docker never starts it again, and
#   `up` leaves an unchanged container alone. It is started again once, in its own container, but
#   only when each look for CELL_STUCK_AFTER seconds found the same start of it without a good
#   answer of its own and its database healthy: Docker's "unhealthy" can be older than the cell's
#   recovery. A look that can't tell begins that time anew.
# - Enforces one overall deadline (CELL_ROLL_BUDGET, default 900s) limiting
#   waiting for health so post-rollout checks always fit inside the job limit.
#
#   roll-cells.sh <compose file> [--profile <p>]... -- <service>=<pool>...
#
# This rolling order is for normal releases with an unchanged database schema.
# Do NOT use it for the later Elsa upgrade (e.g. Elsa 3.5.3 -> 3.11.x): old
# and new cells cannot share the migrated database.
#
# Environment:
#   CELL_FLOWS_ON          Space-separated pool names that read the flow store.
#   CELL_STOP_TIMEOUT      SIGTERM grace period in seconds (default 60).
#   CELL_WAIT_TIMEOUT      Per-cell health wait timeout in seconds (default 240).
#   CELL_ROLL_BUDGET       Overall rollout budget in seconds (default 900).
#   CELL_WAIT_RETRY_SLEEP  Sleep between retries for flow-store pools (default 10).
#   CELL_STUCK_AFTER       Seconds without a good answer before a new start (default 60).
#   CELL_START_RESERVE     Seconds a new start needs besides its stop (default 60).
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: roll-cells.sh <compose file> [--profile <p>]... -- <service>=<pool>..." >&2
  exit 2
fi

# Compose takes a variable from the environment before the one in .env: the image must come from .env.
unset TAMMA_ELSA_DESKTOP_IMAGE TAMMA_ELSA_SAAS_IMAGE TAMMA_ELSA_SERVER_IMAGE COMPOSE_ENV_FILES COMPOSE_DISABLE_ENV_FILE
compose_file="$1"
shift

profiles=()
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
  profiles+=("$1")
  shift
done
if [ "$#" -lt 2 ] || [ "$1" != "--" ]; then
  echo "usage: roll-cells.sh <compose file> [--profile <p>]... -- <service>=<pool>..." >&2
  exit 2
fi
shift

entries=()
for entry in "$@"; do
  if [[ ! "$entry" =~ ^[a-z0-9-]+=[a-z0-9]+$ ]]; then
    echo "invalid cell entry: $entry" >&2
    exit 2
  fi
  entries+=("$entry")
done

stop_timeout="${CELL_STOP_TIMEOUT:-60}"
wait_timeout="${CELL_WAIT_TIMEOUT:-240}"
roll_budget="${CELL_ROLL_BUDGET:-900}"
retry_sleep="${CELL_WAIT_RETRY_SLEEP:-10}"
cmd_timeout="${CELL_CMD_TIMEOUT:-30}"
stuck_after="${CELL_STUCK_AFTER:-60}"
start_reserve="${CELL_START_RESERVE:-60}"
[[ "$stop_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || stop_timeout=60
[[ "$wait_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || wait_timeout=240
[[ "$roll_budget" =~ ^[1-9][0-9]{0,3}$ ]] || roll_budget=900
[[ "$retry_sleep" =~ ^[1-9][0-9]{0,2}$ ]] || retry_sleep=10
[[ "$cmd_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || cmd_timeout=30
[[ "$stuck_after" =~ ^[1-9][0-9]{0,2}$ ]] || stuck_after=60
[[ "$start_reserve" =~ ^[1-9][0-9]{0,2}$ ]] || start_reserve=60
flows_on="${CELL_FLOWS_ON:-}"

# Bounded call helper: ends with SIGTERM after <secs> and SIGKILL 10s later.
# Commands that change cells pass --keep-lock to keep FD 9; read-only calls close FD 9.
run_bounded() {
  local keep_lock=0 do_exec=0 secs
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --keep-lock) keep_lock=1; shift ;;
      --exec) do_exec=1; shift ;;
      *) break ;;
    esac
  done
  secs="$1"; shift
  if [ "$keep_lock" -eq 1 ]; then
    if [ "$do_exec" -eq 1 ]; then exec timeout -k 10 "$secs" "$@"; else timeout -k 10 "$secs" "$@"; fi
  else
    if [ "$do_exec" -eq 1 ]; then exec timeout -k 10 "$secs" "$@" 9>&-; else timeout -k 10 "$secs" "$@" 9>&-; fi
  fi
}

# Require Docker Compose >= 2.24.0 (for `up -t` stop timeout and optional
# `env_file` with `required: false`).
check_compose_version() {
  local raw ver major minor
  if ! raw="$(run_bounded "$cmd_timeout" docker compose version --short </dev/null 2>/dev/null)"; then
    echo "::error title=Docker Compose version::Could not read Docker Compose version (need >= 2.24.0)."
    exit 1
  fi
  ver="${raw#v}"
  if [[ "$ver" =~ ^([0-9]+)\.([0-9]+) ]]; then
    major="${BASH_REMATCH[1]}"
    minor="${BASH_REMATCH[2]}"
    if [ "$major" -gt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -ge 24 ]; }; then
      return 0
    fi
  fi
  echo "::error title=Docker Compose version::Docker Compose $raw is unsupported; need >= 2.24.0 for 'up -t' and optional env_file."
  exit 1
}

check_compose_version

roll_deadline=$((SECONDS + roll_budget))

# Group cells by pool in order of first appearance (portable bash 3.2: no declare -A).
pools=()
for entry in "${entries[@]}"; do
  pool="${entry#*=}"
  seen=0
  for p in "${pools[@]+"${pools[@]}"}"; do
    if [ "$p" = "$pool" ]; then seen=1; break; fi
  done
  if [ "$seen" -eq 0 ]; then
    pools+=("$pool")
  fi
done

pool_reads_store() {
  local want="$1" p
  for p in $flows_on; do
    if [ "$p" = "$want" ]; then return 0; fi
  done
  return 1
}

# Sets CELL_CID to the container id (empty if no container exists), CELL_CIDS to all of them.
# Returns 1 if `docker compose ps` itself failed (Docker unreachable/error).
cell_cid() {
  local out rc=0
  CELL_CID="" CELL_CIDS=""
  out="$(run_bounded "$cmd_timeout" docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" ps -a -q "$1" </dev/null 2>/dev/null)" || rc=$?
  if [ "$rc" -ne 0 ]; then
    return 1
  fi
  CELL_CIDS="$out"
  CELL_CID="$(head -n1 <<<"$out")"
  return 0
}

# Sets CELL_STATE to "<status> <health> <started_at>" (empty if container no longer exists).
# Returns 1 if `docker inspect` failed for any reason other than "No such object/container".
cell_state() {
  local cid="$1" out err_file err_msg rc=0
  CELL_STATE=""
  [ -n "$cid" ] || return 0
  err_file="$(mktemp)"
  out="$(run_bounded "$cmd_timeout" docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.State.StartedAt}}' "$cid" </dev/null 2>"$err_file")" || rc=$?
  err_msg="$(cat "$err_file" 2>/dev/null || true)"
  rm -f "$err_file"
  if [ "$rc" -ne 0 ]; then
    case "$err_msg" in
      *"No such object"*|*"No such container"*) return 0 ;;
    esac
    return 1
  fi
  [ -n "$out" ] || return 1
  CELL_STATE="$out"
  return 0
}

is_healthy_state() {
  local status="$1" health="$2"
  [ "$status" = "running" ] && { [ "$health" = "healthy" ] || [ "$health" = "none" ]; }
}

# Returns 0 if healthy, 1 if not healthy, 2 if Docker could not be queried.
check_cell_healthy() {
  local st hl _rest
  if ! cell_cid "$1"; then return 2; fi
  [ -n "$CELL_CID" ] || return 1
  if ! cell_state "$CELL_CID"; then return 2; fi
  [ -n "$CELL_STATE" ] || return 1
  read -r st hl _rest <<<"$CELL_STATE"
  is_healthy_state "$st" "$hl"
}

# Asks this very container, now, what Docker's health check asks. Returns 0 for a good answer, 1 for
# none or a bad one, 2 if the question itself didn't work. ANSWER_START is when the container's process
# 1 started (field 22 of its stat, in ticks since the host's boot), read in there right before the
# question; empty if it couldn't be read.
cell_answers() {
  local rc=0 out fields=()
  ANSWER_START=""
  out="$(run_bounded 15 docker exec "$1" sh -c 'cat /proc/1/stat; exec curl --http2-prior-knowledge -fsS -o /dev/null --max-time 5 http://localhost:8080/internal/brain/v1/health' </dev/null 2>/dev/null)" || rc=$?
  # Counted from behind the process's name, which can hold spaces and brackets: that is field 2.
  read -r -a fields <<<"${out##*) }" || true
  if [[ "${fields[19]:-}" =~ ^[0-9]+$ ]]; then ANSWER_START="${fields[19]}"; fi
  case "$rc" in
    0) return 0 ;;
    7|22|28|52|56) return 1 ;; # curl: refused, an error status, too slow, empty, broken off
    *) return 2 ;;
  esac
}

# One look at a cell that may be stuck: is it the one container from before, running and unhealthy
# in the same start as at the last look, with a healthy database, and without a good answer? The
# question to the cell comes last, so that nothing slow lies between its answer and what follows.
# Returns 0 if it answers, 1 if all of that is so, 2 if it isn't or can't be told. LOOK_ASKED is when
# it was asked. LOOK_STATE is the start its answer came from and Docker's word with the start time:
# Docker can start the container by itself between the two.
look_at_stuck() {
  local cell="$1" cid="$2" db="$3" db_ok=0 rc=0
  LOOK_STATE=""
  if check_cell_healthy "$db"; then db_ok=1; fi
  [ -n "$cid" ] && cell_cid "$cell" && [ "$CELL_CIDS" = "$cid" ] || return 2
  cell_state "$cid" && [[ "$CELL_STATE" == "running unhealthy "* ]] || return 2
  LOOK_ASKED=$SECONDS
  cell_answers "$cid" || rc=$?
  LOOK_STATE="$ANSWER_START $CELL_STATE"
  if [ "$rc" -eq 1 ] && { [ "$db_ok" -ne 1 ] || [ -z "$ANSWER_START" ]; }; then rc=2; fi
  return "$rc"
}

# Limits a question to Docker to the time that is left until $until, at most $asked_for; fails if none is left.
# For functions that have $until, $asked_for and $cmd_timeout as local variables.
limit_question() {
  local left=$((until - SECONDS))
  [ "$left" -gt 0 ] || return 1
  cmd_timeout="$asked_for"
  [ "$cmd_timeout" -le "$left" ] || cmd_timeout="$left"
}

# Starts a stuck cell again. A client that was cut off proves nothing: Docker goes on by itself. So
# without a clean end only a new start time counts, looked for a little longer, within the time of the
# rollout. Returns 1 without one, 2 if that time is over before.
start_again() {
  local cell="$1" cid="$2" before="${3##* }" look left
  local until="$roll_deadline" asked_for="$cmd_timeout" cmd_timeout="$cmd_timeout"
  if run_bounded --keep-lock "$((stop_timeout + 10))" docker restart -t "$stop_timeout" "$cid" </dev/null >/dev/null; then return 0; fi
  for look in 1 2 3; do
    limit_question || return 2
    if cell_state "$cid" && [[ "$CELL_STATE" == "running "* ]] && [ "${CELL_STATE##* }" != "$before" ]; then return 0; fi
    left=$((until - SECONDS))
    [ "$left" -gt 0 ] || return 2
    [ "$look" -eq 3 ] || sleep "$((left < retry_sleep ? left : retry_sleep))"
  done
  return 1
}

# Sets RUNNING_SINCE to the start time of a service's container, with nine digits after the second; empty if none is
# running. Asks a second time if there is no clear answer, then fails.
running_since() {
  local status _health at frac
  for _ in 1 2; do
    RUNNING_SINCE=""
    if ! limit_question || ! cell_cid "$1"; then continue; fi
    [ -n "$CELL_CID" ] || return 0
    if ! limit_question || ! cell_state "$CELL_CID"; then continue; fi
    [ -n "$CELL_STATE" ] || return 0
    read -r status _health at <<<"$CELL_STATE"
    [ "$status" = "running" ] || return 0
    # Docker leaves out zeros at the end of the fraction.
    if [[ "$at" =~ ^([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(\.([0-9]{1,9}))?Z$ ]]; then
      frac="${BASH_REMATCH[3]:-}000000000"
      RUNNING_SINCE="${BASH_REMATCH[1]}.${frac:0:9}"
      return 0
    fi
  done
  return 1
}

earlier() {
  local LC_ALL=C
  [[ "$1" < "$2" ]]
}

# Returns when no cell of the pool still runs from before its database's start, or after a minute: a cell may also go on
# without a new start. Ends early enough to leave a cell its whole time to get healthy. If Docker doesn't say when
# something started, there is no wait, and the checks of the pool decide.
wait_after_new_database() {
  local pool="$1" db_started cell older left waited=0
  local until=$((SECONDS + 60)) latest=$((roll_deadline - wait_timeout)) asked_for="$cmd_timeout" cmd_timeout="$cmd_timeout"
  shift
  [ "$until" -le "$latest" ] || until="$latest"
  if ! running_since "elsa-${pool}-db" || [ -z "$RUNNING_SINCE" ]; then return 0; fi
  db_started="$RUNNING_SINCE"
  while :; do
    older=""
    for cell in "$@"; do
      running_since "$cell" || break 2
      if [ -n "$RUNNING_SINCE" ] && earlier "$RUNNING_SINCE" "$db_started"; then older="$cell"; break; fi
    done
    [ -n "$older" ] || return 0
    left=$((until - SECONDS))
    [ "$left" -gt 0 ] || break
    if [ "$waited" -eq 0 ]; then echo "pool $pool: its database started after $older; waiting for the cells to start again"; fi
    waited=1
    sleep "$((left < 2 ? left : 2))"
  done
  if [ "$waited" -eq 1 ]; then echo "pool $pool: not every cell is known to have started again; going on"; fi
}

# The last look at a pool: a cell can start once more while another one is rolled. Waits until all are healthy, as long as
# for one cell and within the rollout's budget, and touches none.
check_pool_again() {
  local cell bad rc left waited=0
  local until=$((SECONDS + wait_timeout)) asked_for="$cmd_timeout" cmd_timeout="$cmd_timeout"
  [ "$until" -le "$roll_deadline" ] || until="$roll_deadline"
  while :; do
    bad="" rc=0
    for cell in "$@"; do
      # The first look also comes when the last cell has used up the budget.
      limit_question || cmd_timeout=$((asked_for < 5 ? asked_for : 5))
      check_cell_healthy "$cell" || rc=$?
      if [ "$rc" -ne 0 ]; then bad="$cell"; break; fi
    done
    [ -n "$bad" ] || return 0
    left=$((until - SECONDS))
    [ "$left" -gt 0 ] || break
    if [ "$waited" -eq 0 ]; then echo "$bad: not healthy any more after the rollout of its pool; waiting for it"; fi
    waited=1
    sleep "$((left < 2 ? left : 2))"
  done
  if [ "$rc" -eq 2 ]; then
    echo "::error title=Elsa cell rollout::$bad could not be checked after its start (Docker didn't answer); remaining cells were left running."
  else
    echo "::error title=Elsa cell rollout::$bad did not become healthy; remaining cells were left running. To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
  fi
  exit 1
}

stop_event_format='{{.Action}} {{index .Actor.Attributes "exitCode"}} {{index .Actor.Attributes "signal"}}'
events_file=""
events_pid=""

# Follow the old container's events while it is replaced. Docker keeps only its last
# 256 events and every health probe makes three, so the stop can be gone from the
# history by the time the new cell is healthy.
watch_events() {
  events_file="$(mktemp)"
  ( run_bounded --exec "$((stop_timeout + wait_timeout + 120))" docker events --since "$2" --filter "type=container" --filter "container=$1" \
    --format "$stop_event_format" ) </dev/null >"$events_file" 2>/dev/null 9>&- &
  events_pid=$!
}

# Sets WATCHED_EVENTS to what was seen since watch_events.
end_watch_events() {
  WATCHED_EVENTS=""
  if [ -n "$events_pid" ]; then
    kill "$events_pid" 2>/dev/null || true
    wait "$events_pid" 2>/dev/null || true
    events_pid=""
  fi
  if [ -n "$events_file" ]; then
    WATCHED_EVENTS="$(cat "$events_file" 2>/dev/null || true)"
    rm -f "$events_file"
    events_file=""
  fi
}
trap end_watch_events EXIT

check_stopped_cleanly() {
  local cell="$1" old_cid="$2" since_ts="$3" until_ts ev_out="$WATCHED_EVENTS" ev_rc=0
  if ! grep -qE '^die( |$)' <<<"$ev_out"; then
    until_ts=$(( $(date +%s) + 1 ))
    ev_out="$(run_bounded "$cmd_timeout" docker events --since "$since_ts" --until "$until_ts" \
      --filter "type=container" --filter "container=$old_cid" \
      --format "$stop_event_format" </dev/null 2>/dev/null)" || ev_rc=$?
  fi
  if [ "$ev_rc" -ne 0 ] || ! grep -qE '^(die|oom)( |$)' <<<"$ev_out"; then
    echo "::warning title=Elsa cell stop::$cell: unknown whether it stopped cleanly"
  elif grep -qE '^die 0( |$)' <<<"$ev_out" && ! grep -qE '^oom( |$)|^kill [^ ]* 9$' <<<"$ev_out"; then
    echo "$cell: stopped cleanly"
  else
    echo "::warning title=Elsa cell stop::$cell: was killed"
  fi
}

roll_one_cell() {
  local cell="$1" pool="$2"
  local old_cid="" old_st="" old_sa="" was_running=0
  local since_ts reads_store=0 cell_start cell_deadline rem wt healthy=0 health_rc=0
  local new_cid="" new_sa="" started_again=0 stuck_since="" stuck_state="" look_rc again_rc said=""

  if ! cell_cid "$cell"; then
    echo "::error title=Elsa cell rollout::Could not query Docker for $cell in pool $pool; stopping before touching $cell."
    exit 1
  fi
  old_cid="$CELL_CID"
  if [ -n "$old_cid" ]; then
    if ! cell_state "$old_cid"; then
      echo "::error title=Elsa cell rollout::Could not inspect $cell in pool $pool; stopping before touching $cell."
      exit 1
    fi
    if [ -n "$CELL_STATE" ]; then
      read -r old_st _ old_sa <<<"$CELL_STATE"
      case "$old_st" in
        running|restarting|paused) was_running=1 ;;
      esac
    fi
  fi

  rem=$((roll_deadline - SECONDS))
  if [ "$rem" -le 0 ]; then
    echo "::error title=Elsa cell rollout::Overall rollout budget (${roll_budget}s) exhausted before $cell; remaining cells were left running. To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
    exit 1
  fi

  since_ts=$(( $(date +%s) - 1 ))
  if pool_reads_store "$pool"; then reads_store=1; fi
  cell_start=$SECONDS
  cell_deadline=$((cell_start + wait_timeout))
  if [ "$cell_deadline" -gt "$roll_deadline" ]; then
    cell_deadline=$roll_deadline
  fi

  WATCHED_EVENTS=""
  if [ "$was_running" -eq 1 ]; then watch_events "$old_cid" "$since_ts"; fi

  # Omit `--no-deps` so Compose < 2.29.3 keeps `depends_on` in the config hash
  # (matching containers created by a full-project `up`). The DBs are already
  # running and healthy from the step before `roll-cells.sh`.
  while :; do
    rem=$((cell_deadline - SECONDS))
    [ "$rem" -gt 0 ] || break
    wt="$rem"
    [ "$wt" -le "$wait_timeout" ] || wt="$wait_timeout"
    if run_bounded --keep-lock "$((stop_timeout + wt + 60))" docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" \
         up --pull never -d -t "$stop_timeout" --wait --wait-timeout "$wt" "$cell" </dev/null; then
      # Exit 0 isn't proof: Compose 2.29.2 also returns it on one timeout path.
      health_rc=0
      check_cell_healthy "$cell" || health_rc=$?
      if [ "$health_rc" -eq 0 ]; then
        healthy=1
        break
      fi
      [ "$health_rc" -ne 2 ] || break
    fi
    look_rc=0
    look_at_stuck "$cell" "$old_cid" "elsa-${pool}-db" || look_rc=$?
    if [ "$look_rc" -eq 0 ]; then
      stuck_since=""
      [ "$said" = answers ] || echo "$cell answers; waiting for Docker to see it"
      said=answers
      sleep "$retry_sleep"
      continue
    fi
    if [ "$look_rc" -ne 1 ]; then
      stuck_since=""
    elif [ "$started_again" -eq 0 ]; then
      if [ -z "$stuck_since" ] || [ "$LOOK_STATE" != "$stuck_state" ]; then
        stuck_since=$SECONDS stuck_state="$LOOK_STATE"
      elif [ $((LOOK_ASKED - stuck_since)) -ge "$stuck_after" ]; then
        # The stop and the start have to fit into what is left.
        if [ "$SECONDS" -lt "$cell_deadline" ] \
           && [ $((roll_deadline - SECONDS)) -ge $((stop_timeout + 20 + start_reserve)) ]; then
          started_again=1
          echo "::warning title=Elsa cell rollout::$cell runs but does not answer; starting it again once"
          again_rc=0
          start_again "$cell" "$old_cid" "$stuck_state" || again_rc=$?
          if [ "$again_rc" -ne 0 ]; then
            end_watch_events
            if [ "$again_rc" -eq 2 ]; then
              echo "::error title=Elsa cell rollout::$cell was told to start again, but the time of the rollout is over before Docker showed a new start; it is not known whether it started again. Remaining cells were left running. Look at $cell before the next deploy."
            else
              echo "::error title=Elsa cell rollout::$cell was told to start again, but Docker does not show that it did; it can still happen. Remaining cells were left running. Look at $cell before the next deploy."
            fi
            exit 1
          fi
          # The new start gets the time any cell gets, inside the overall budget.
          cell_deadline=$((SECONDS + wait_timeout))
          if [ "$cell_deadline" -gt "$roll_deadline" ]; then cell_deadline=$roll_deadline; fi
          continue
        fi
        [ "$said" = late ] || echo "$cell does not answer, but the time left is too short to start it again"
        said=late
      fi
      if [ "$SECONDS" -lt "$cell_deadline" ]; then
        sleep "$retry_sleep"
        continue
      fi
    fi
    if [ "$reads_store" -eq 1 ] && [ "$SECONDS" -lt "$cell_deadline" ]; then
      sleep "$retry_sleep"
      continue
    fi
    break
  done

  end_watch_events

  if cell_cid "$cell"; then
    new_cid="$CELL_CID"
    if [ -n "$new_cid" ] && cell_state "$new_cid" && [ -n "$CELL_STATE" ]; then
      read -r _ _ new_sa <<<"$CELL_STATE"
    fi
  fi

  if [ "$was_running" -eq 1 ]; then
    if [ "$new_cid" != "$old_cid" ] || [ "$new_sa" != "$old_sa" ]; then
      check_stopped_cleanly "$cell" "$old_cid" "$since_ts"
    elif [ "$healthy" -eq 1 ]; then
      echo "$cell: unchanged"
    fi
  fi

  if [ "$health_rc" -eq 2 ]; then
    echo "::error title=Elsa cell rollout::$cell could not be checked after its start (Docker didn't answer); remaining cells were left running."
    exit 1
  fi
  if [ "$healthy" -ne 1 ]; then
    echo "::error title=Elsa cell rollout::$cell did not become healthy; remaining cells were left running. To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
    exit 1
  fi
}

for pool in "${pools[@]}"; do
  pool_cells=()
  for entry in "${entries[@]}"; do
    if [ "${entry#*=}" = "$pool" ]; then
      pool_cells+=("${entry%%=*}")
    fi
  done

  wait_after_new_database "$pool" "${pool_cells[@]}"

  # Inspect EVERY cell in the pool before touching any of them. A Docker error
  # stops immediately instead of misclassifying a cell as down.
  down_cells=()
  healthy_cells=()
  existing_count=0
  for cell in "${pool_cells[@]}"; do
    if ! cell_cid "$cell"; then
      echo "::error title=Elsa cell rollout::Could not query Docker for $cell in pool $pool; stopping before touching any cell in this pool."
      exit 1
    fi
    if [ -n "$CELL_CID" ]; then
      if ! cell_state "$CELL_CID"; then
        echo "::error title=Elsa cell rollout::Could not inspect $cell in pool $pool; stopping before touching any cell in this pool."
        exit 1
      fi
      if [ -n "$CELL_STATE" ]; then
        existing_count=$((existing_count + 1))
        st="" hl="" _rest=""
        read -r st hl _rest <<<"$CELL_STATE"
        if is_healthy_state "$st" "$hl"; then
          healthy_cells+=("$cell")
        else
          down_cells+=("$cell")
        fi
      else
        # Container vanished ("No such object"): treat as missing.
        down_cells+=("$cell")
      fi
    else
      down_cells+=("$cell")
    fi
  done

  if [ "$existing_count" -eq 0 ]; then
    for cell in "${pool_cells[@]}"; do
      roll_one_cell "$cell" "$pool"
    done
    check_pool_again "${pool_cells[@]}"
    continue
  fi

  # Phase A: repair any down/unhealthy cell FIRST, before touching a healthy neighbour.
  for cell in "${down_cells[@]+"${down_cells[@]}"}"; do
    roll_one_cell "$cell" "$pool"
  done

  # Phase B: roll each originally healthy cell one by one, requiring a healthy neighbour first.
  for cell in "${healthy_cells[@]+"${healthy_cells[@]}"}"; do
    if [ "${#pool_cells[@]}" -gt 1 ]; then
      neighbour_ok=0
      for other in "${pool_cells[@]}"; do
        [ "$other" = "$cell" ] && continue
        nb_rc=0
        check_cell_healthy "$other" || nb_rc=$?
        if [ "$nb_rc" -eq 0 ]; then
          neighbour_ok=1
          break
        elif [ "$nb_rc" -eq 2 ]; then
          echo "::error title=Elsa cell rollout::Could not query Docker for neighbour $other in pool $pool; stopping before touching $cell."
          exit 1
        fi
      done
      if [ "$neighbour_ok" -ne 1 ]; then
        echo "::error title=Elsa cell rollout::Refusing to roll $cell because no neighbour in pool $pool is healthy. To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
        exit 1
      fi
    fi
    roll_one_cell "$cell" "$pool"
  done
  check_pool_again "${pool_cells[@]}"
done
