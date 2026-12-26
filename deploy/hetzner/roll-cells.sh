#!/usr/bin/env bash
# Rolls the Elsa cells one by one within each pool using
# `docker compose ... up -d --no-deps -t 60 --wait --wait-timeout <N> <cell>`:
# - Unchanged running cells are left untouched (same container id and start
#   time; gateway-only deploys and single-pool moves never restart them).
# - Changed cells are replaced with `-t 60` (SIGTERM + 60s grace, longer than
#   .NET's 30s default ShutdownTimeout) and waited on until healthy before the
#   next cell in that pool is touched.
# - After a replacement, docker events for the old container are checked to
#   log only "<cell>: stopped cleanly" or a warning "<cell>: was killed"
#   (killed never stops the deploy).
# - Within a pool, any down/unhealthy cell is repaired FIRST before touching a
#   healthy neighbour; before changing a healthy cell, at least one neighbour
#   must be healthy. If a cell cannot be made healthy, remaining cells stay
#   running and this exits non-zero with a clear error.
# - Enforces one overall deadline (CELL_ROLL_BUDGET, default 900s) so four
#   stops and waits never exhaust the deploy job's timeout and always leave
#   time for post-rollout checks.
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
roll_budget="${CELL_ROLL_BUDGET:-900}"
retry_sleep="${CELL_WAIT_RETRY_SLEEP:-10}"
[[ "$stop_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || stop_timeout=60
[[ "$wait_timeout" =~ ^[1-9][0-9]{0,2}$ ]] || wait_timeout=240
[[ "$roll_budget" =~ ^[1-9][0-9]{0,3}$ ]] || roll_budget=900
[[ "$retry_sleep" =~ ^[1-9][0-9]{0,2}$ ]] || retry_sleep=10
flows_on="${CELL_FLOWS_ON:-}"

# Require Docker Compose >= 2.20.0, where `up -t` passes the stop timeout to
# ContainerStop for the old container being replaced.
check_compose_version() {
  local raw ver major minor
  if ! raw="$(docker compose version --short </dev/null 2>/dev/null)"; then
    echo "::error title=Docker Compose version::Could not read Docker Compose version (need >= 2.20.0 so 'up -t' applies to replaced containers)."
    exit 1
  fi
  ver="${raw#v}"
  if [[ "$ver" =~ ^([0-9]+)\.([0-9]+) ]]; then
    major="${BASH_REMATCH[1]}"
    minor="${BASH_REMATCH[2]}"
    if [ "$major" -gt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -ge 20 ]; }; then
      return 0
    fi
  fi
  echo "::error title=Docker Compose version::Docker Compose $raw is unsupported; need >= 2.20.0 so 'up -t' applies to replaced containers."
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

cell_cid() {
  docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" ps -a -q "$1" </dev/null 2>/dev/null | head -n1 || true
}

# Prints "<status> <health> <started_at>" or empty on failure/missing.
cell_state() {
  local cid="$1"
  [ -n "$cid" ] || return 0
  docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.State.StartedAt}}' "$cid" </dev/null 2>/dev/null || true
}

is_healthy_state() {
  local status="$1" health="$2"
  [ "$status" = "running" ] && { [ "$health" = "healthy" ] || [ "$health" = "none" ]; }
}

is_cell_healthy() {
  local cid info st hl _rest
  cid="$(cell_cid "$1")"
  [ -n "$cid" ] || return 1
  info="$(cell_state "$cid")"
  [ -n "$info" ] || return 1
  read -r st hl _rest <<<"$info"
  is_healthy_state "$st" "$hl"
}

check_stopped_cleanly() {
  local cell="$1" old_cid="$2" since_ts="$3" until_ts ev_out ev_rc=0
  until_ts=$(( $(date +%s) + 1 ))
  ev_out="$(docker events --since "$since_ts" --until "$until_ts" \
    --filter "type=container" --filter "container=$old_cid" \
    --format '{{.Action}} {{index .Actor.Attributes "exitCode"}} {{index .Actor.Attributes "signal"}}' \
    </dev/null 2>/dev/null)" || ev_rc=$?
  if [ "$ev_rc" -eq 0 ] \
     && grep -qE '^die 0( |$)' <<<"$ev_out" \
     && ! grep -qE '^oom( |$)|^kill [^ ]* 9$' <<<"$ev_out"; then
    echo "$cell: stopped cleanly"
  else
    echo "::warning title=Elsa cell stop::$cell: was killed"
  fi
}

roll_one_cell() {
  local cell="$1" pool="$2"
  local old_cid old_info old_st="" old_sa="" was_running=0
  local since_ts reads_store=0 cell_start cell_deadline rem wt healthy=0
  local new_cid new_info new_sa=""

  old_cid="$(cell_cid "$cell")"
  if [ -n "$old_cid" ]; then
    old_info="$(cell_state "$old_cid")"
    if [ -n "$old_info" ]; then
      read -r old_st _ old_sa <<<"$old_info"
      case "$old_st" in
        running|restarting|paused) was_running=1 ;;
      esac
    fi
  fi

  rem=$((roll_deadline - SECONDS))
  if [ "$rem" -le 0 ]; then
    echo "::error title=Elsa cell rollout::Overall rollout budget (${roll_budget}s) exhausted before $cell; remaining cells were left running. To go back, set the pool's previous image tag and deploy."
    exit 1
  fi

  since_ts=$(( $(date +%s) - 1 ))
  if pool_reads_store "$pool"; then reads_store=1; fi
  cell_start=$SECONDS
  cell_deadline=$((cell_start + wait_timeout))
  if [ "$cell_deadline" -gt "$roll_deadline" ]; then
    cell_deadline=$roll_deadline
  fi

  # Always pass -t "$stop_timeout" even if ps/inspect failed above.
  while :; do
    rem=$((cell_deadline - SECONDS))
    [ "$rem" -gt 0 ] || break
    wt="$rem"
    [ "$wt" -le "$wait_timeout" ] || wt="$wait_timeout"
    if docker compose -f "$compose_file" "${profiles[@]+"${profiles[@]}"}" \
         up -d --no-deps -t "$stop_timeout" --wait --wait-timeout "$wt" "$cell" </dev/null; then
      healthy=1
      break
    fi
    if [ "$reads_store" -eq 1 ] && [ "$SECONDS" -lt "$cell_deadline" ]; then
      sleep "$retry_sleep"
      continue
    fi
    break
  done

  new_cid="$(cell_cid "$cell")"
  if [ -n "$new_cid" ]; then
    new_info="$(cell_state "$new_cid")"
    if [ -n "$new_info" ]; then
      read -r _ _ new_sa <<<"$new_info"
    fi
  fi

  if [ "$was_running" -eq 1 ]; then
    if [ "$new_cid" != "$old_cid" ] || [ "$new_sa" != "$old_sa" ]; then
      check_stopped_cleanly "$cell" "$old_cid" "$since_ts"
    elif [ "$healthy" -eq 1 ]; then
      echo "$cell: unchanged"
    fi
  fi

  if [ "$healthy" -ne 1 ]; then
    echo "::error title=Elsa cell rollout::$cell did not become healthy; remaining cells were left running. To go back, set the pool's previous image tag and deploy."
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

  # Partition into down/unhealthy vs currently healthy cells.
  # Fresh install (all missing) brings them up in compose order.
  down_cells=()
  healthy_cells=()
  existing_count=0
  for cell in "${pool_cells[@]}"; do
    cid="$(cell_cid "$cell")"
    if [ -n "$cid" ]; then
      existing_count=$((existing_count + 1))
      info="$(cell_state "$cid")"
      st="" hl="" _rest=""
      if [ -n "$info" ]; then read -r st hl _rest <<<"$info"; fi
      if is_healthy_state "$st" "$hl"; then
        healthy_cells+=("$cell")
      else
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
        if is_cell_healthy "$other"; then
          neighbour_ok=1
          break
        fi
      done
      if [ "$neighbour_ok" -ne 1 ]; then
        echo "::error title=Elsa cell rollout::Refusing to roll $cell because no neighbour in pool $pool is healthy. To go back, set the pool's previous image tag and deploy."
        exit 1
      fi
    fi
    roll_one_cell "$cell" "$pool"
  done
done
