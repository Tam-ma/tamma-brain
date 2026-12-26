#!/usr/bin/env bash
# Rolls the Elsa cells one by one within each pool: stops the first cell with
# SIGTERM and a 60s grace period, checks whether it exited cleanly or had to
# be killed, recreates it and waits until it is healthy before stopping the
# next cell in that pool. If a cell fails to become healthy, the remaining
# cells keep running and this exits non-zero with a clear error.
#
#   roll-cells.sh <compose file> [--profile <p>]... -- <service>=<pool>...
#
# This rolling order is for normal releases with an unchanged database schema.
# Do NOT use it for the later Elsa upgrade (e.g. Elsa 3.5.3 -> 3.11.x): old
# and new cells cannot share the migrated database.
#
# Environment:
#   CELL_FLOWS_ON          Space-separated pool names that read the flow store
#                          (their cells retry `up --wait` up to wait_timeout
#                          because a cell without flows answers 503 and polls
#                          every minute).
#   CELL_STOP_TIMEOUT      SIGTERM grace period in seconds (default 60).
#                          Passed explicitly to `docker compose stop -t` so
#                          containers created before `stop_grace_period: 60s`
#                          also get the full 60s on their first move.
#   CELL_WAIT_TIMEOUT      Health wait timeout in seconds (default 240).
#   CELL_WAIT_RETRY_SLEEP  Sleep between retries for flow-store pools (default 10).
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: roll-cells.sh <compose file> [--profile <p>]... -- <service>=<pool>..." >&2
  exit 2
fi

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
retry_sleep="${CELL_WAIT_RETRY_SLEEP:-10}"
[[ "$stop_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || stop_timeout=60
[[ "$wait_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || wait_timeout=240
[[ "$retry_sleep" =~ ^[1-9][0-9]{0,2}$ ]] || retry_sleep=10
flows_on="${CELL_FLOWS_ON:-}"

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

stop_cell() {
  local cell="$1" cid pre_status stop_rc inspect_out
  cid="$(docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" ps -a -q "$cell" </dev/null 2>/dev/null | head -n1 || true)"
  if [ -z "$cid" ]; then
    return 0
  fi
  pre_status="$(docker inspect --format '{{.State.Status}}' "$cid" </dev/null 2>/dev/null || true)"
  case "$pre_status" in
    exited|created|dead) return 0 ;;
  esac

  stop_rc=0
  docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" stop -t "$stop_timeout" "$cell" </dev/null || stop_rc=$?
  inspect_out="$(docker inspect --format '{{.State.Status}} {{.State.OOMKilled}} {{.State.ExitCode}}' "$cid" </dev/null 2>/dev/null || true)"
  if [ "$stop_rc" -eq 0 ] && [ "$inspect_out" = "exited false 0" ]; then
    echo "$cell: stopped cleanly"
  else
    echo "::warning title=Elsa cell stop::$cell: was killed"
  fi
}

start_cell() {
  local cell="$1" pool="$2" reads_store=0 started healthy=0
  if pool_reads_store "$pool"; then reads_store=1; fi
  started=$SECONDS
  while :; do
    if docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" up -d --no-deps --wait --wait-timeout "$wait_timeout" "$cell" </dev/null; then
      healthy=1
      break
    fi
    if [ "$reads_store" -eq 1 ] && [ $((SECONDS - started)) -lt "$wait_timeout" ]; then
      sleep "$retry_sleep"
      continue
    fi
    break
  done
  if [ "$healthy" -ne 1 ]; then
    echo "::error title=Elsa cell rollout::$cell did not become healthy; remaining cells were left running. To go back, set the pool's previous image tag and deploy."
    exit 1
  fi
}

for pool in "${pools[@]}"; do
  for entry in "${entries[@]}"; do
    if [ "${entry#*=}" = "$pool" ]; then
      cell="${entry%%=*}"
      stop_cell "$cell"
      start_cell "$cell" "$pool"
    fi
  done
done
