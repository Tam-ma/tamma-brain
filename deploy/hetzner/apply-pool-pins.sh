#!/usr/bin/env bash
# Reconciles a normal/automatic deploy's incoming .env against active pool locks,
# unfinished whole-pool moves (STATE_DIR/move-<pool>.env), and post-move pins
# (STATE_DIR/pin-<pool>.env).
#
# Rules:
# 1. Locked pool (named in LOCKED_POOLS) or unfinished move (move-<pool>.env exists):
#    - Keep that pool's existing .env lines (TAMMA_ELSA_<POOL>_IMAGE, FLOWS_<POOL>_*)
#      untouched; exclude its cells from the printed roll list; print one plain line.
# 2. Post-move pin (pin-<pool>.env exists, no lock/unfinished move):
#    - If the new .env's image tag already matches PIN_TAG, remove pin-<pool>.env;
#    - Otherwise override TAMMA_ELSA_<POOL>_IMAGE=PIN_IMAGE so a queued normal deploy
#      cannot roll the pool back to the old image.
# (The TAMMA_BRAIN_CELL_RESUME_UNCLAIMED switch lives in optional ./pool-<pool>.env,
# which normal deploys never touch.)
#
# Usage:
#   [LOCKED_POOLS="desktop"] apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>
# Writes reconciled .env to <new_env> in place and prints the filtered <cells_list> to stdout.
set -euo pipefail
umask 077

[ "$#" -eq 4 ] || { echo "usage: apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>" >&2; exit 2; }
OLD_ENV="$1"
NEW_ENV="$2"
STATE_DIR="$3"
CELLS_IN="$4"
LOCKED_POOLS="${LOCKED_POOLS:-}"

get_kv() {
  local f="$1" k="$2"
  [ -f "$f" ] || return 0
  grep -m1 "^${k}=" "$f" 2>/dev/null | cut -d= -f2- || true
}

set_kv() {
  local f="$1" k="$2" v="$3" tmp="${1}.tmp.$$"
  grep -v "^${k}=" "$f" > "$tmp" || true
  printf '%s=%s\n' "$k" "$v" >> "$tmp"
  chmod 600 "$tmp" && mv "$tmp" "$f"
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

SKIP_POOLS=()

for pool in desktop saas; do
  POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$pool")"
  move_f="${STATE_DIR}/move-${pool}.env"
  pin_f="${STATE_DIR}/pin-${pool}.env"
  img_k="TAMMA_ELSA_${POOL_UPPER}_IMAGE"

  if [[ " ${LOCKED_POOLS} " == *" ${pool} "* ]]; then
    echo "Pool ${pool} is locked by an active whole-pool move; leaving its cells and settings untouched." >&2
    SKIP_POOLS+=("$pool")
    preserve_pool_env "$POOL_UPPER"
    continue
  fi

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
    want_img="$(get_kv "$NEW_ENV" "$img_k")"
    want_tag="${want_img##*:}"
    if [ -n "$PIN_TAG" ] && [ "$want_tag" = "$PIN_TAG" ]; then
      rm -f "$pin_f"
      echo "Pool ${pool} deploy variable now matches pinned tag ${PIN_TAG}; cleared pin." >&2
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
