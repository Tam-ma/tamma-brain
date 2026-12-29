#!/usr/bin/env bash
# Reconciles a normal/automatic deploy's incoming .env against unfinished
# whole-pool moves (STATE_DIR/move-<pool>.env) and post-move pins
# (STATE_DIR/pin-<pool>.env). Caller holds STATE_DIR/deploy.lock before reading
# or writing shared deploy files.
#
# Rules:
# 1. Unfinished move (move-<pool>.env exists, process gone):
#    - Keep that pool's existing .env lines (TAMMA_ELSA_<POOL>_IMAGE, FLOWS_<POOL>_*)
#      untouched; exclude its cells from the printed roll list; print one plain line.
# 2. Post-move pin (pin-<pool>.env exists, no unfinished move):
#    - Clear pin-<pool>.env ONLY when the saved GitHub Environment variable
#      (SAVED_ELSA_TAG_<POOL>) itself matches PIN_TAG (a one-off elsa_image_tag
#      input never clears the pin while the saved variable is still old);
#    - While pinned, override TAMMA_ELSA_<POOL>_IMAGE=PIN_IMAGE so a queued normal
#      deploy cannot roll the pool back to the old image.
# 3. The engine image of a pool that already has one never changes here: a normal deploy rolls
#    one cell after the other, and two engine versions must not write to one database. The
#    deploy is refused before any container is touched; the whole-pool move is the only way.
#    A tag can be published again, and .env can be missing, so what decides is the image ID of
#    the pool's containers: the new image must be on this host already and be that very image.
#    A pool without cell containers can't be checked, so it is always refused, a brand-new one, too.
#    roll-cells.sh asks here, too (--check-image), so this is decided in one place.
#    Containers are those of this Compose project: COMPOSE_PROJECT, or else COMPOSE_PROJECT_NAME (the deploy
#    finds it once, for all that follows), by default the name in docker-compose.cells.yml.
# (The TAMMA_BRAIN_CELL_RESUME_UNCLAIMED switch lives in optional ./pool-<pool>.env,
# which normal deploys never touch.)
#
# Usage:
#   SAVED_ELSA_TAG_DESKTOP=<tag> SAVED_ELSA_TAG_SAAS=<tag> \
#     apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>
#   apply-pool-pins.sh --check-image <pool> <new_image> <cells_list>    (only rule 3's look at the containers; exit 3 = refused)
set -euo pipefail
umask 077

[ "$#" -eq 4 ] || { echo "usage: apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>" >&2; exit 2; }
OLD_ENV="$1"
NEW_ENV="$2"
STATE_DIR="$3"
CELLS_IN="$4"
PROJECT_LABEL="label=com.docker.compose.project=${COMPOSE_PROJECT:-${COMPOSE_PROJECT_NAME:-tamma-cells}}"
PIN_CMD_TIMEOUT="${PIN_CMD_TIMEOUT:-30}"

run_bounded() {
  local secs="$1"; shift
  timeout -k 10 "$secs" "$@" 9>&-
}

get_kv() {
  local f="$1" k="$2"
  [ -f "$f" ] || return 0
  grep -m1 "^${k}=" "$f" 2>/dev/null | cut -d= -f2- || true
}

set_kv() {
  local f="$1" k="$2" v="$3" tmp="${1}.tmp.$$" rc=0
  [ -r "$f" ] || return 1
  grep -v "^${k}=" "$f" > "$tmp" || rc=$?
  if [ "$rc" -ne 0 ] && [ "$rc" -ne 1 ]; then rm -f "$tmp"; return 1; fi
  if ! { printf '%s=%s\n' "$k" "$v" >> "$tmp" && chmod 600 "$tmp" && mv "$tmp" "$f"; }; then rm -f "$tmp"; return 1; fi
}

preserve_pool_env() {
  local pool_upper="$1" k old_v
  for k in "TAMMA_ELSA_${pool_upper}_IMAGE" \
           "FLOWS_${pool_upper}_RELAY_HOST" "FLOWS_${pool_upper}_RELAY_URL" \
           "FLOWS_${pool_upper}_RELAY_KEY_ID" "FLOWS_${pool_upper}_RELAY_KEY" \
           "FLOWS_${pool_upper}_REFRESH_MINUTES"; do
    old_v="$(get_kv "$OLD_ENV" "$k")"
    if [ -n "$old_v" ]; then set_kv "$NEW_ENV" "$k" "$old_v"; fi
  done
}

refuse_engine() {
  echo "::error title=Engine change refused::Pool ${pool} $1. A normal deploy does not change a pool's engine: use pool_upgrade_action=upgrade${2:-}.${UNCHANGED}" >&2
  exit 3
}
UNCHANGED=" No container, setting or pin was changed."

refuse_no_cells() {
  echo "::error title=Pool without cells::Pool ${pool} has no $1, so nothing shows which engine image belongs to its database. A normal deploy never starts such a pool; a brand-new pool is not possible with the normal deploy, by design. To start it on the image it last ran, with its database as it is: run workflow \"Deploy Hetzner Docker Compose\" with pool_upgrade_action=start_again, pool_upgrade_pool=${pool}.${UNCHANGED}" >&2
  exit 3
}

refuse_channel() {
  echo "::error title=Flow channel change refused::Pool ${pool} $1. A deploy does not change a pool's flow channel. No container, setting or pin was changed." >&2
  exit 3
}

refuse_cells() {
  echo "::error title=Cell containers refused::Pool ${pool} $1.${UNCHANGED}" >&2
  exit 3
}

# Prints "<service> <container id>" for each container (running or not) of this pool's cells.
pool_containers() {
  local entry cids cid
  for entry in $CELLS_IN; do
    if [ "${entry#*=}" != "$1" ]; then continue; fi
    cids="$(run_bounded "$PIN_CMD_TIMEOUT" docker ps -aq --no-trunc --filter "$PROJECT_LABEL" --filter "label=com.docker.compose.service=${entry%%=*}" --filter "label=com.docker.compose.oneoff=False" </dev/null)" || return 1
    for cid in $cids; do printf '%s %s\n' "${entry%%=*}" "$cid"; done
  done
}

# Prints the image ID of each container in this list of pool_containers.
pool_image_ids() {
  local service cid out
  while read -r service cid; do
    if [ -z "$service" ]; then continue; fi
    if ! run_bounded "$PIN_CMD_TIMEOUT" docker inspect --format '{{.Image}}' "$cid" </dev/null 2>/dev/null; then
      # Gone meanwhile is no container; anything else is no answer.
      out="$(run_bounded "$PIN_CMD_TIMEOUT" docker inspect --format '{{.Image}}' "$cid" </dev/null 2>&1 || true)"
      case "$out" in *"No such object"*|*"No such container"*) ;; *) return 1 ;; esac
    fi
  done <<<"$1"
}

# Whether a cell of this pool runs; an answer that can't be read counts as yes and is refused by the checks that follow.
pool_runs() {
  local entry cids
  for entry in $CELLS_IN; do
    if [ "${entry#*=}" != "$1" ]; then continue; fi
    cids="$(run_bounded "$PIN_CMD_TIMEOUT" docker ps -q --no-trunc --filter "$PROJECT_LABEL" --filter "label=com.docker.compose.service=${entry%%=*}" --filter "label=com.docker.compose.oneoff=False" </dev/null)" || return 0
    if [ -n "$cids" ]; then return 0; fi
  done
  return 1
}

# Prints the flow channel of each container in this list of pool_containers: what it reports via /internal/brain/v1/health.
# A cell that gives no answer (stopped, or starting again because its database is gone) counts with the channel
# its container was made with. A container's settings never change, so that is what it runs once it is up again.
# Without this a deploy could never repair a cell that is down. An answer without a channel is refused as before.
# One that breaks off is asked for once more, and only the second answer counts: a whole one is taken, one that breaks off
# again is refused, and if there is none then, the container's setting counts as above. With codes 125 to 128 the command usually could not be run and the text is docker's (or
# timeout's) message, so it isn't taken for an answer. That is no proof: `docker exec` also passes on the command's own code.
pool_cell_channels() {
  local service cid body ch env rc
  while read -r service cid; do
    if [ -n "$service" ]; then
      body="$(run_bounded "$PIN_CMD_TIMEOUT" docker exec "$cid" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null)" && rc=0 || rc=$?
      if [ "$rc" -ne 0 ] && [ -n "$body" ]; then
        body="$(run_bounded "$PIN_CMD_TIMEOUT" docker exec "$cid" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null)" && rc=0 || rc=$?
      fi
      if [ "$rc" -ge 125 ] && [ "$rc" -le 128 ]; then body=""; fi
      if [ "$rc" -ne 0 ] && [ -n "$body" ]; then return 1; fi
      if [ -z "$body" ]; then
        env="$(run_bounded "$PIN_CMD_TIMEOUT" docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$cid" </dev/null 2>/dev/null)" || return 1
        ch="$(sed -n 's/^TAMMA_BRAIN_FLOWS_CHANNEL=//p' <<<"$env")"
        case "$ch" in production|staging) ;; *) return 1 ;; esac
        echo "Cell ${service} does not answer; its container is set to flow channel ${ch}." >&2
        printf '%s\n' "$ch"
        continue
      fi
      ch="$(printf '%s' "$body" | run_bounded "$PIN_CMD_TIMEOUT" python3 -c 'import json,sys; d=json.load(sys.stdin); c=(d.get("flows") or {}).get("channel"); assert isinstance(c,str) and c; print(c)' 2>/dev/null)" || return 1
      printf '%s\n' "$ch"
    fi
  done <<<"$1"
}

# Refuses unless pool $pool has cell containers, one of each cell at most, and every one has the image that $1 names on
# this host. Sets $cells to the list of pool_containers.
check_pool_image() {
  local new_img="$1" new_id run_ids twice
  cells="$(pool_containers "$pool")" || refuse_engine "could not be asked which image its cells run"
  twice="$(cut -d' ' -f1 <<<"$cells" | sort | uniq -d)"
  if [ -n "$twice" ]; then refuse_cells "has more than one container of ${twice//$'\n'/, }, and which of them counts is unknown"; fi
  run_ids="$(pool_image_ids "$cells")" || refuse_engine "could not be asked which image its cells run"
  run_ids="$(sort -u <<<"$run_ids")"
  [ -n "$run_ids" ] || refuse_no_cells "cell container"
  new_id="$(run_bounded "$PIN_CMD_TIMEOUT" docker image inspect --format '{{.Id}}' "$new_img" </dev/null 2>/dev/null || true)"
  if [ "$run_ids" != "$new_id" ]; then
    refuse_engine "has cells that do not all run the image that ${new_img##*:} names on this host"
  fi
}

if [ "$1" = "--check-image" ]; then
  pool="$2" UNCHANGED=""
  check_pool_image "$3"
  exit 0
fi

SKIP_POOLS=()
CLEAR_PINS=()
CHECKED_POOLS=()
CHECKED_CELLS=()

for pool in desktop saas; do
  POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$pool")"
  move_f="${STATE_DIR}/move-${pool}.env"
  pin_f="${STATE_DIR}/pin-${pool}.env"
  img_k="TAMMA_ELSA_${POOL_UPPER}_IMAGE"
  saved_var_name="SAVED_ELSA_TAG_${POOL_UPPER}"
  saved_tag="${!saved_var_name:-}"

  if [ -f "$move_f" ]; then
    echo "Pool ${pool} has an unfinished whole-pool move; leaving its cells and settings untouched." >&2
    SKIP_POOLS+=("$pool")
    preserve_pool_env "$POOL_UPPER"
    continue
  fi

  if [ -f "$pin_f" ]; then
    PIN_IMAGE="" PIN_TAG=""
    # shellcheck disable=SC1090
    . "$pin_f"
    if [ -n "$PIN_TAG" ] && [ "$saved_tag" = "$PIN_TAG" ]; then
      CLEAR_PINS+=("$pin_f")
      echo "Pool ${pool} saved variable now matches pinned tag ${PIN_TAG}." >&2
    else
      echo "Pool ${pool} is pinned to ${PIN_TAG}; keeping pinned image for this deploy." >&2
      set_kv "$NEW_ENV" "$img_k" "$PIN_IMAGE"
      for k in "FLOWS_${POOL_UPPER}_RELAY_HOST" "FLOWS_${POOL_UPPER}_RELAY_URL" \
               "FLOWS_${POOL_UPPER}_RELAY_KEY_ID" "FLOWS_${POOL_UPPER}_RELAY_KEY" \
               "FLOWS_${POOL_UPPER}_REFRESH_MINUTES"; do
        if [ -z "$(get_kv "$NEW_ENV" "$k")" ]; then
          old_v="$(get_kv "$OLD_ENV" "$k")"
          [ -n "$old_v" ] && set_kv "$NEW_ENV" "$k" "$old_v"
        fi
      done
    fi
  fi

  # First, because an upgrade is not possible then either, whatever image this deploy has.
  pool_runs "$pool" || refuse_no_cells "running cell"
  old_img="$(get_kv "$OLD_ENV" "$img_k")"
  if [ -z "$old_img" ]; then old_img="$(get_kv "$OLD_ENV" TAMMA_ELSA_SERVER_IMAGE)"; fi
  new_img="$(get_kv "$NEW_ENV" "$img_k")"
  if [ -n "$old_img" ] && [ "$new_img" != "$old_img" ]; then
    refuse_engine "runs ${old_img##*:}, this deploy has ${new_img##*:}" ", or set TAMMA_ELSA_TAG_${POOL_UPPER} back to ${old_img##*:}"
  fi
  # One list for all checks of this pool.
  check_pool_image "$new_img"
  CHECKED_POOLS+=("$pool") CHECKED_CELLS+=("$cells")
  new_ch="$(get_kv "$NEW_ENV" FLOWS_CHANNEL)"; [ -n "$new_ch" ] || new_ch="production"
  run_chs="$(pool_cell_channels "$cells")" || refuse_channel "could not read the flow channel of its cells"
  run_chs="$(sort -u <<<"$run_chs")"
  if [ -z "$run_chs" ] || [ "$run_chs" != "$new_ch" ]; then
    refuse_channel "runs flow channel '${run_chs//$'\n'/,}', this deploy has '${new_ch}'"
  fi
done
# What was checked has to be what is there. A cell that only starts again keeps its container.
for i in ${CHECKED_POOLS[@]+"${!CHECKED_POOLS[@]}"}; do
  pool="${CHECKED_POOLS[$i]}"
  cells="$(pool_containers "$pool")" || refuse_cells "could not be asked for its cell containers once more"
  if [ "$cells" != "${CHECKED_CELLS[$i]}" ]; then refuse_cells "got other cell containers while it was checked; start the deploy again"; fi
done
for f in "${CLEAR_PINS[@]+"${CLEAR_PINS[@]}"}"; do
  rm -f "$f"
  echo "Cleared $(basename "$f" .env)." >&2
done

out_cells=()
for entry in $CELLS_IN; do
  p="${entry#*=}"
  skip=0
  for sp in "${SKIP_POOLS[@]+"${SKIP_POOLS[@]}"}"; do
    [ "$p" = "$sp" ] && skip=1
  done
  [ "$skip" -eq 0 ] && out_cells+=("$entry")
done
printf '%s\n' "${out_cells[*]:-}"
