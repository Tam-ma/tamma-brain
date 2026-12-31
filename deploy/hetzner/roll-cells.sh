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
# - Runs only as a part of the deploy (.github/workflows/deploy-hetzner.yml): it needs the deploy's lock,
#   held and passed on as FD 9, from its first check to its last start. Without it nothing is touched.
# - The pool of a cell and the other cells of that pool are what the resolved compose file says. An argument
#   that says something else, or a pool with an unfinished move, stops the rollout before the first cell of any
#   pool is touched. A pool without cell containers is refused (apply-pool-pins.sh says how it starts again).
# - Never changes a cell's image: asks apply-pool-pins.sh (next to this script),
#   as the normal deploy does, for every cell of the pool, named here or not, and
#   stops before any cell of the pool is touched if one would get another image
#   or that can't be told. Only a pool move (upgrade-cell-pool.sh) changes the
#   engine, and only while no run is open.
# - When a pool's database started after its cells (the deploy has just replaced it), those cells
#   end some seconds later and Docker starts them again. Waits for the running ones before it
#   looks at the pool, at most a minute, and then goes on by the rules above. A cell that doesn't
#   run adds no wait, but its repair comes after the wait for one that does.
# - Looks at all cells of a pool once more when the last one is done, and waits for one that isn't
#   healthy any more.
# - All of this is a look at moments, not a guarantee: between the last look at a cell and what
#   follows from it, the cell can start, recover or end by itself.
# - Exactly one container of each cell counts, without those of a `compose run`; a cell with two is
#   refused.
# - A cell that runs on without getting healthy doesn't end, so Docker never starts it again, and
#   `up` leaves an unchanged container alone. It is started again once, in its own container, but
#   only when each look for CELL_STUCK_AFTER seconds found the same start of it without a good
#   answer of its own and its database healthy: Docker's "unhealthy" can be older than the cell's
#   recovery. A look that can't tell begins that time anew. This also happens when no other cell of
#   the pool is healthy.
# - Before an `up` is repeated for a cell, Docker has to say how many containers it has. With two of
#   them, or without an answer to a second question, the rollout stops.
# - Enforces one overall deadline (CELL_ROLL_BUDGET, default 900s) limiting
#   waiting for health so post-rollout checks always fit inside the job limit. The questions after a
#   start and the last look at the pool have their time set aside, by what Docker's answers took so
#   far. Compose itself is not cut off at the deadline: it can go on for the stop and a minute more.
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
# apply-pool-pins.sh takes the project's name from COMPOSE_PROJECT first. So does Compose here.
if [ -n "${COMPOSE_PROJECT:-}" ]; then export COMPOSE_PROJECT_NAME="$COMPOSE_PROJECT"; fi
compose_file="$1"
shift

# True only if FD 9 is the lock file and this very FD holds the lock already. The kernel lists the locks of an open
# file with it, so nothing is taken here, and a lock that comes free meanwhile proves nothing.
state_dir=/opt/tamma-brain/upgrade-state
fd_info=/proc/self/fdinfo/9
holds_deploy_lock() {
  python3 -c '
import os, re, sys
same = os.path.samestat(os.fstat(9), os.stat(sys.argv[1]))
held = re.search(r"^lock:\s+\d+:\s+FLOCK\s+\S+\s+WRITE\s", open(sys.argv[2]).read(), re.M)
sys.exit(not (same and held))' "$state_dir/deploy.lock" "$fd_info"
}
if ! holds_deploy_lock 2>/dev/null; then
  echo '::error title=Elsa cell rollout::Cells are rolled only by a deploy, which holds the deploy lock; use the workflow "Deploy Hetzner Docker Compose". No cell was touched.'
  exit 1
fi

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

# A question to Docker that changes nothing: at most $cmd_timeout seconds, and where $until is set, only until then,
# with the second its client gets to end. Without time left it isn't asked, and fails.
ask_docker() {
  local secs="$cmd_timeout" grace=10 left
  if [ -n "${until:-}" ]; then
    left=$((until - SECONDS))
    [ "$left" -gt 0 ] || return 1
    if [ "$left" -lt $((secs + grace)) ]; then
      grace=1
      if [ "$secs" -ge "$left" ]; then secs=$((left > 1 ? left - 1 : 1)); fi
    fi
  fi
  timeout -k "$grace" "$secs" docker "$@" </dev/null 9>&-
}

# Sleeps $1 seconds, but not beyond $2.
pause() {
  local left=$(($2 - SECONDS))
  [ "$left" -gt 0 ] || return 0
  sleep "$((left < $1 ? left : $1))"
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

# The project's name, then a line "<service> <pool> <image>" for each cell.
compose_cells="$(run_bounded "$cmd_timeout" docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" config --format json </dev/null 2>/dev/null \
  | run_bounded "$cmd_timeout" python3 -c '
import json, sys
conf = json.load(sys.stdin)
print(conf["name"])
for name, service in conf["services"].items():
    pool = (service.get("environment") or {}).get("CELL_POOL")
    if pool is not None:
        print(name, pool, service["image"])' 2>/dev/null)" || compose_cells=""
if [ -z "$compose_cells" ]; then
  echo "::error title=Elsa cell rollout::Could not read the cells and their pools from the compose file; no cell was touched."
  exit 1
fi
compose_project="$(head -n1 <<<"$compose_cells")"
compose_cells="$(tail -n +2 <<<"$compose_cells")"
for entry in "${entries[@]}"; do
  cell="${entry%%=*}" pool="${entry#*=}"
  if ! grep -q "^${cell} ${pool} " <<<"$compose_cells"; then
    echo "::error title=Elsa cell rollout::${cell} is not a cell of pool ${pool} in the compose file; no cell was touched."
    exit 1
  fi
  if [ -e "$state_dir/move-${pool}.env" ] || [ -L "$state_dir/move-${pool}.env" ]; then
    echo "::error title=Elsa cell rollout::Pool ${pool} has an unfinished move; no cell was touched. Finish that move first."
    exit 1
  fi
done

roll_deadline=$((SECONDS + roll_budget))
until="$roll_deadline" # for every question to Docker, where a function doesn't have a time of its own
read_count=0 read_time=0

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

# One more question to Docker is over, which was asked at $1. Without time left it wasn't asked, and doesn't count.
count_read() {
  [ "$1" -lt "$until" ] || return 0
  read_count=$((read_count + 1)) read_time=$((read_time + SECONDS - $1))
}

# Prints the seconds that $1 questions take if Docker answers them as fast as the ones so far, rounded up.
reads_take() {
  local count=$((read_count > 0 ? read_count : 1))
  echo $((($1 * (read_time + 1) + count - 1) / count))
}

# Prints the seconds to set aside for what follows an `up`: two looks at the cell, two questions each, and one at every
# cell of the pool.
time_after_start() { reads_take $((4 + 2 * ${#pool_cells[@]})); }

# Prints until when a cell that is started now may take to get healthy.
start_deadline() {
  local own=$((SECONDS + wait_timeout)) all=$((roll_deadline - $(time_after_start)))
  echo $((own < all ? own : all))
}

budget_over() {
  echo "::error title=Elsa cell rollout::Overall rollout budget (${roll_budget}s) exhausted before $1; remaining cells were left running."
  exit 1
}

# Sets CELL_CID to the container id (empty if no container exists), CELL_CIDS to all of them. One-off containers of a
# `compose run` don't count, as in apply-pool-pins.sh.
# Returns 1 if Docker didn't answer (CELL_CIDS is empty then) or named more than one.
cell_cid() {
  local out rc=0 asked=$SECONDS
  CELL_CID="" CELL_CIDS=""
  out="$(ask_docker ps -aq --no-trunc --filter "label=com.docker.compose.project=$compose_project" \
    --filter "label=com.docker.compose.service=$1" --filter "label=com.docker.compose.oneoff=False" 2>/dev/null)" || rc=1
  count_read "$asked"
  [ "$rc" -eq 0 ] || return 1
  CELL_CIDS="$out"
  [ "$(wc -l <<<"$out")" -le 1 ] || return 1
  CELL_CID="$out"
}

# Why cell_cid failed for this service.
cid_trouble() {
  if [ "$(wc -l <<<"$CELL_CIDS")" -gt 1 ]; then echo "$1 has more than one container"; else no_answer "Could not query Docker for" "$1"; fi
}

# "<what failed> <service>", or that there was no time left to ask about it.
no_answer() {
  if [ "$SECONDS" -ge "$roll_deadline" ]; then echo "The time of the rollout is over without an answer about $2"; else echo "$1 $2"; fi
}

# Sets CELL_STATE to "<status> <health> <started_at>" (empty if container no longer exists).
# Returns 1 if `docker inspect` failed for any reason other than "No such object/container".
cell_state() {
  local cid="$1" out err_file err_msg rc=0 asked=$SECONDS
  CELL_STATE=""
  [ -n "$cid" ] || return 0
  err_file="$(mktemp)"
  out="$(ask_docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.State.StartedAt}}' "$cid" 2>"$err_file")" || rc=$?
  err_msg="$(cat "$err_file" 2>/dev/null || true)"
  rm -f "$err_file"
  count_read "$asked"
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

# Every cell the compose file has for pool $1 keeps its image. The answer is apply-pool-pins.sh's.
pool_keeps_image() {
  local image cells left=$((roll_deadline - SECONDS)) secs="$cmd_timeout"
  [ "$left" -gt 0 ] || return 1
  [ "$secs" -le "$left" ] || secs="$left"
  image="$(awk -v p="$1" '$2 == p { print $3 }' <<<"$compose_cells" | sort -u)"
  cells="$(awk -v p="$1" '$2 == p { print $1 "=" $2 }' <<<"$compose_cells" | tr '\n' ' ')"
  [ -n "$image" ] && [ "$(wc -l <<<"$image")" -eq 1 ] || return 1
  COMPOSE_PROJECT="$compose_project" PIN_CMD_TIMEOUT="$secs" PIN_BUDGET="$left" bash "$(dirname "$0")/apply-pool-pins.sh" --check-image "$1" "$image" "$cells" </dev/null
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
  local rc=0 out fields=() cmd_timeout=15
  ANSWER_START=""
  out="$(ask_docker exec "$1" sh -c 'cat /proc/1/stat; exec curl --http2-prior-knowledge -fsS -o /dev/null --max-time 5 http://localhost:8080/internal/brain/v1/health' 2>/dev/null)" || rc=$?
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
  local cell="$1" cid="$2" db="$3" db_ok=0 rc=0 until="$roll_deadline"
  LOOK_STATE=""
  if check_cell_healthy "$db"; then db_ok=1; fi
  [ -n "$cid" ] && cell_cid "$cell" && [ "$CELL_CIDS" = "$cid" ] || return 2
  cell_state "$cid" && [[ "$CELL_STATE" == "running unhealthy "* ]] && start_time "${CELL_STATE##* }" || return 2
  LOOK_ASKED=$SECONDS
  cell_answers "$cid" || rc=$?
  LOOK_STATE="$ANSWER_START $CELL_STATE"
  if [ "$rc" -eq 1 ] && { [ "$db_ok" -ne 1 ] || [ -z "$ANSWER_START" ]; }; then rc=2; fi
  return "$rc"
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

# Starts a stuck cell again. A client that was cut off proves nothing: Docker goes on by itself. So
# without a clean end only a new start time counts, looked for a little longer, within the time of the
# rollout. Returns 1 without one, 2 if that time is over before, 3 if it is over with the new start.
start_again() {
  local cell="$1" cid="$2" before look until="$roll_deadline"
  start_time "${3##* }" || return 1
  before="$START_TIME"
  if run_bounded --keep-lock "$((stop_timeout + 10))" docker restart -t "$stop_timeout" "$cid" </dev/null >/dev/null; then
    [ "$SECONDS" -lt "$until" ] || return 3
    return 0
  fi
  for look in 1 2 3; do
    if cell_state "$cid" && [[ "$CELL_STATE" == "running "* ]] && start_time "${CELL_STATE##* }" && [ "$START_TIME" != "$before" ]; then
      [ "$SECONDS" -lt "$until" ] || return 3
      return 0
    fi
    [ "$look" -eq 3 ] || pause "$retry_sleep" "$until"
    [ "$SECONDS" -lt "$until" ] || return 2
  done
  return 1
}

# Sets RUNNING_SINCE to the start time of a service's container, as start_time has it; empty if none is
# running. Asks a second time if there is no clear answer, then fails.
running_since() {
  local status _health at
  for _ in 1 2; do
    RUNNING_SINCE=""
    cell_cid "$1" || continue
    [ -n "$CELL_CID" ] || return 0
    cell_state "$CELL_CID" || continue
    [ -n "$CELL_STATE" ] || return 0
    read -r status _health at <<<"$CELL_STATE"
    [ "$status" = "running" ] || return 0
    if start_time "$at"; then RUNNING_SINCE="$START_TIME"; return 0; fi
  done
  return 1
}

earlier() {
  local LC_ALL=C
  [[ "$1" < "$2" ]]
}

# Returns when no cell of the pool still runs from before its database's start, or after a minute: a cell may also go on
# without a new start. Ends early enough to leave the first cell its whole time to get healthy: the questions that come
# between are given the time they need if Docker answers them as fast as the first ones here. If Docker doesn't say when
# something started, there is no wait, and the checks of the pool decide.
wait_after_new_database() {
  local pool="$1" db_started cell older waited=0
  local until=$((SECONDS + 60)) latest=$((roll_deadline - wait_timeout))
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
    if [ "$waited" -eq 0 ]; then
      # Before the first start come two for each cell, as many and one more for the images, and two each for a neighbour
      # and the cell itself; then those that time_after_start sets aside.
      latest=$((latest - $(reads_take $((4 * $# + 5))) - $(time_after_start)))
      [ "$until" -le "$latest" ] || until="$latest"
    fi
    [ "$SECONDS" -lt "$until" ] || break
    if [ "$waited" -eq 0 ]; then echo "pool $pool: its database started after $older; waiting for the cells to start again"; fi
    waited=1
    pause 2 "$until"
  done
  if [ "$waited" -eq 1 ]; then echo "pool $pool: not every cell is known to have started again; going on"; fi
}

# The last look at a pool: a cell can start once more while another one is rolled. Waits until all are healthy, as long as
# for one cell and within the rollout's budget, and touches none. What Docker says after that time doesn't count. It
# shows this moment only: a cell can still end later. An answer counts for the cell it is about and until the next question
# about it; without one the cell's health is unknown, and what was seen before is said apart from that.
check_pool_again() {
  local pool="$1" cell bad="" last_bad="" rc=2 waited=0 until=$((SECONDS + wait_timeout))
  shift
  [ "$until" -le "$roll_deadline" ] || until="$roll_deadline"
  while [ "$SECONDS" -lt "$until" ]; do
    bad="" rc=0
    for cell in "$@"; do
      check_cell_healthy "$cell" || rc=$?
      [ "$SECONDS" -lt "$until" ] || rc=2
      if [ "$rc" -ne 0 ]; then bad="$cell"; break; fi
      if [ "$last_bad" = "$cell" ]; then last_bad=""; fi
    done
    [ -n "$bad" ] || return 0
    if [ "$rc" -eq 1 ]; then last_bad="$bad"; fi
    if [ "$waited" -eq 0 ] && [ "$SECONDS" -lt "$until" ]; then
      if [ "$rc" -eq 1 ]; then echo "$bad: not healthy any more after the rollout of its pool; waiting for it"
      else echo "$bad: no answer from Docker about it after the rollout of its pool; asking again"; fi
    fi
    waited=1
    pause 2 "$until"
  done
  if [ "$rc" -eq 1 ]; then
    echo "::error title=Elsa cell rollout::$bad did not become healthy again after the rollout of pool $pool; remaining cells were left running."
  elif [ -n "$bad" ]; then
    echo "::error title=Elsa cell rollout::The time for the last look at pool $pool was over without an answer about $bad; it is not known whether it is healthy.${last_bad:+ $last_bad was last seen unhealthy.} Remaining cells were left running."
  else
    echo "::error title=Elsa cell rollout::The time of the rollout was over before the last look at pool $pool; it is not known whether its cells are healthy. Remaining cells were left running."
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
  local since_ts reads_store=0 cell_deadline wt healthy=0 health_rc=0 ups=0 up_rc=0 asked_ok st="" hl=""
  local new_cid="" new_sa="" started_again=0 stuck_since="" stuck_state="" look_rc again_rc said="" seen=1

  [ "$SECONDS" -lt "$roll_deadline" ] || budget_over "$cell"
  if ! cell_cid "$cell"; then
    echo "::error title=Elsa cell rollout::$(cid_trouble "$cell") in pool $pool; stopping before touching $cell."
    exit 1
  fi
  old_cid="$CELL_CID"
  if [ -n "$old_cid" ]; then
    if ! cell_state "$old_cid"; then
      echo "::error title=Elsa cell rollout::$(no_answer "Could not inspect" "$cell") in pool $pool; stopping before touching $cell."
      exit 1
    fi
    if [ -n "$CELL_STATE" ]; then
      read -r old_st _ old_sa <<<"$CELL_STATE"
      case "$old_st" in
        running|restarting|paused) was_running=1 ;;
      esac
    fi
  fi

  cell_deadline="$(start_deadline)"
  [ "$SECONDS" -lt "$cell_deadline" ] || budget_over "$cell"

  since_ts=$(( $(date +%s) - 1 ))
  if pool_reads_store "$pool"; then reads_store=1; fi

  WATCHED_EVENTS=""
  if [ "$was_running" -eq 1 ]; then watch_events "$old_cid" "$since_ts"; fi

  # Omit `--no-deps` so Compose < 2.29.3 keeps `depends_on` in the config hash
  # (matching containers created by a full-project `up`). The DBs are already
  # running and healthy from the step before `roll-cells.sh`.
  while [ "$SECONDS" -lt "$cell_deadline" ]; do
    # Before another `up` Docker has to name one container at most. Without an answer it is asked once more.
    # None is no reason to stop: a start can't make two of none, and without one the cell would stay down.
    asked_ok=1
    if [ "$ups" -gt 0 ] && ! cell_cid "$cell"; then
      asked_ok=0 stuck_since=""
      if [ -z "$CELL_CIDS" ]; then
        pause "$retry_sleep" "$cell_deadline"
        if cell_cid "$cell"; then asked_ok=1; fi
      fi
    fi
    if [ "$asked_ok" -eq 0 ]; then
      end_watch_events
      echo "::error title=Elsa cell rollout::$(cid_trouble "$cell"); it was not started again. Remaining cells were left running. Look at $cell before the next deploy."
      exit 1
    fi
    wt=$((cell_deadline - SECONDS))
    [ "$wt" -gt 0 ] || break
    ups=$((ups + 1)) up_rc=0
    run_bounded --keep-lock "$((stop_timeout + wt + 60))" docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" \
         up --pull never -d -t "$stop_timeout" --wait --wait-timeout "$wt" "$cell" </dev/null || up_rc=$?
    if [ "$up_rc" -eq 0 ]; then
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
      pause "$retry_sleep" "$cell_deadline"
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
           && [ $((roll_deadline - SECONDS)) -ge $((stop_timeout + 20 + start_reserve + $(time_after_start))) ]; then
          started_again=1
          echo "::warning title=Elsa cell rollout::$cell runs but does not answer; starting it again once"
          again_rc=0
          start_again "$cell" "$old_cid" "$stuck_state" || again_rc=$?
          if [ "$again_rc" -ne 0 ]; then
            end_watch_events
            if [ "$again_rc" -eq 2 ]; then
              echo "::error title=Elsa cell rollout::$cell was told to start again, but the time of the rollout is over before Docker showed a new start; it is not known whether it started again. Remaining cells were left running. Look at $cell before the next deploy."
            elif [ "$again_rc" -eq 3 ]; then
              echo "::error title=Elsa cell rollout::$cell started again, but the time of the rollout is over before it could be checked; it is not known whether it gets healthy. Remaining cells were left running. Look at $cell before the next deploy."
            else
              echo "::error title=Elsa cell rollout::$cell was told to start again, but Docker does not show that it did; it can still happen. Remaining cells were left running. Look at $cell before the next deploy."
            fi
            exit 1
          fi
          # The new start gets the time any cell gets, inside the overall budget.
          cell_deadline="$(start_deadline)"
          continue
        fi
        [ "$said" = late ] || echo "$cell does not answer, but the time left is too short to start it again"
        said=late
      fi
      if [ "$SECONDS" -lt "$cell_deadline" ]; then
        pause "$retry_sleep" "$cell_deadline"
        continue
      fi
    fi
    if [ "$reads_store" -eq 1 ] && [ "$SECONDS" -lt "$cell_deadline" ]; then
      pause "$retry_sleep" "$cell_deadline"
      continue
    fi
    break
  done

  end_watch_events
  [ "$ups" -gt 0 ] || budget_over "$cell"

  if cell_cid "$cell"; then
    new_cid="$CELL_CID"
    if ! cell_state "$new_cid"; then
      seen=0
    elif [ -n "$CELL_STATE" ]; then
      read -r st hl new_sa <<<"$CELL_STATE"
    fi
  else
    seen=0
  fi
  # Not healthy so far, and no answer now: that isn't known to be a cell that failed.
  if [ "$healthy" -ne 1 ] && [ "$seen" -eq 0 ]; then health_rc=2; fi

  if [ "$was_running" -eq 1 ]; then
    if [ "$new_cid" != "$old_cid" ] || [ "$new_sa" != "$old_sa" ]; then
      check_stopped_cleanly "$cell" "$old_cid" "$since_ts"
    elif [ "$healthy" -eq 1 ]; then
      echo "$cell: unchanged"
    fi
  fi

  if [ "$health_rc" -eq 2 ]; then
    if [ "$SECONDS" -ge "$roll_deadline" ]; then
      echo "::error title=Elsa cell rollout::The time of the rollout was over before $cell could be checked after its start; it is not known whether it is healthy. Remaining cells were left running."
    else
      echo "::error title=Elsa cell rollout::$cell could not be checked after its start (Docker didn't answer or named two containers); remaining cells were left running."
    fi
    exit 1
  fi
  if [ "$healthy" -ne 1 ]; then
    if ! is_healthy_state "$st" "$hl"; then
      echo "::error title=Elsa cell rollout::$cell did not become healthy$([ "$up_rc" -eq 0 ] || echo " (Docker Compose's last command failed, exit code $up_rc)"); remaining cells were left running."
    elif [ "$up_rc" -ne 0 ]; then
      echo "::error title=Elsa cell rollout::Docker Compose's last command for $cell failed (exit code $up_rc), but Docker shows the cell healthy; its rollout is not confirmed. Remaining cells were left running."
    else
      echo "::error title=Elsa cell rollout::$cell was not healthy when its start had ended, and is now; its rollout is not confirmed. Remaining cells were left running."
    fi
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
  for cell in "${pool_cells[@]}"; do
    if ! cell_cid "$cell"; then
      echo "::error title=Elsa cell rollout::$(cid_trouble "$cell") in pool $pool; stopping before touching any cell in this pool."
      exit 1
    fi
    if [ -n "$CELL_CID" ]; then
      if ! cell_state "$CELL_CID"; then
        echo "::error title=Elsa cell rollout::$(no_answer "Could not inspect" "$cell") in pool $pool; stopping before touching any cell in this pool."
        exit 1
      fi
      if [ -n "$CELL_STATE" ]; then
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

  [ "$SECONDS" -lt "$roll_deadline" ] || budget_over "the cells of pool $pool"
  if ! pool_keeps_image "$pool"; then
    echo "::error title=Elsa cell rollout::The cells of pool $pool would get another image than they have, or that can't be told; stopping before touching any cell in this pool. Only a pool move changes the engine."
    exit 1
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
          echo "::error title=Elsa cell rollout::$(cid_trouble "neighbour $other") in pool $pool; stopping before touching $cell."
          exit 1
        fi
      done
      if [ "$neighbour_ok" -ne 1 ]; then
        echo "::error title=Elsa cell rollout::Refusing to roll $cell because no neighbour in pool $pool is healthy."
        exit 1
      fi
    fi
    roll_one_cell "$cell" "$pool"
  done
  check_pool_again "$pool" "${pool_cells[@]}"
done
