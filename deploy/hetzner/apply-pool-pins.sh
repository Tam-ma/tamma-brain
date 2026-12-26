#!/usr/bin/env bash
# Reconciles a normal/automatic deploy's new .env against any active whole-pool
# move file (STATE_DIR/move-<pool>.env) or post-move pin file (STATE_DIR/pin-<pool>.env).
#
# Rules:
# 1. Unfinished move (move-<pool>.env exists):
#    - Keep that pool's existing .env lines (TAMMA_ELSA_<POOL>_IMAGE,
#      TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_<POOL>, FLOWS_<POOL>_*) untouched;
#    - Exclude that pool's cells from the printed roll list;
#    - Print one plain notice line to stderr.
# 2. Post-move pin (pin-<pool>.env exists, no unfinished move):
#    - If the new .env's image tag already matches PIN_TAG, remove pin-<pool>.env
#      (pin satisfied) while keeping TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_<POOL>=PIN_RESUME;
#    - Otherwise override TAMMA_ELSA_<POOL>_IMAGE=PIN_IMAGE and
#      TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_<POOL>=PIN_RESUME so a queued/old normal
#      deploy cannot roll the pool back to the old image.
# 3. No move and no pin:
#    - Preserve any existing TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_<POOL> from the old .env
#      (default false) so a completed move's switch stays on.
#
# Usage:
#   apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>
# Writes reconciled .env to <new_env> in place and prints the filtered <cells_list>
# (space-separated service=pool entries) to stdout.
set -euo pipefail
umask 077

[ "$#" -eq 4 ] || { echo "usage: apply-pool-pins.sh <old_env> <new_env> <state_dir> <cells_list>" >&2; exit 2; }
OLD_ENV="$1"
NEW_ENV="$2"
STATE_DIR="$3"
CELLS_IN="$4"

get_kv() {
  local f="$1" k="$2"
  [ -f "$f" ] || return 0
  grep -m1 "^${k}=" "$f" 2>/dev/null | cut -d= -f2- || true
}

set_kv() {
  local f="$1" k="$2" v="$3" tmp="${1}.tmp.$$"
  grep -v "^${k}=" "$f" > "$tmp" || true
  printf '%s=%s\n' "$k" "$v" >> "$tmp"
  chmod 600 "$tmp"
  mv "$tmp" "$f"
}

SKIP_POOLS=()

for pool in desktop saas; do
  POOL_UPPER="$(tr '[:lower:]' '[:upper:]' <<<"$pool")"
  move_f="${STATE_DIR}/move-${pool}.env"
  pin_f="${STATE_DIR}/pin-${pool}.env"
  img_k="TAMMA_ELSA_${POOL_UPPER}_IMAGE"
  res_k="TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_${POOL_UPPER}"

  if [ -f "$move_f" ]; then
    echo "Pool ${pool} has an unfinished whole-pool move; leaving its cells and settings untouched." >&2
    SKIP_POOLS+=("$pool")
    # Preserve all per-pool keys from the old .env verbatim.
    for k in "$img_k" "$res_k" \
             "FLOWS_${POOL_UPPER}_RELAY_HOST" "FLOWS_${POOL_UPPER}_RELAY_URL" \
             "FLOWS_${POOL_UPPER}_RELAY_KEY_ID" "FLOWS_${POOL_UPPER}_RELAY_KEY" \
             "FLOWS_${POOL_UPPER}_REFRESH_MINUTES"; do
      old_v="$(get_kv "$OLD_ENV" "$k")"
      if [ -n "$old_v" ]; then set_kv "$NEW_ENV" "$k" "$old_v"; fi
    done
    continue
  fi

  if [ -f "$pin_f" ]; then
    PIN_IMAGE="" PIN_TAG="" PIN_RESUME="false"
    # shellcheck disable=SC1090
    . "$pin_f"
    want_img="$(get_kv "$NEW_ENV" "$img_k")"
    want_tag="${want_img##*:}"
    if [ -n "$PIN_TAG" ] && [ "$want_tag" = "$PIN_TAG" ]; then
      rm -f "$pin_f"
      echo "Pool ${pool} deploy variable now matches pinned tag ${PIN_TAG}; cleared pin." >&2
      set_kv "$NEW_ENV" "$res_k" "$PIN_RESUME"
    else
      echo "Pool ${pool} is pinned to ${PIN_TAG}; keeping pinned image and settings for this deploy." >&2
      set_kv "$NEW_ENV" "$img_k" "$PIN_IMAGE"
      set_kv "$NEW_ENV" "$res_k" "$PIN_RESUME"
      # If pinned image needs flow relay and old .env had it while new .env omitted it, keep it.
      for k in "FLOWS_${POOL_UPPER}_RELAY_HOST" "FLOWS_${POOL_UPPER}_RELAY_URL" \
               "FLOWS_${POOL_UPPER}_RELAY_KEY_ID" "FLOWS_${POOL_UPPER}_RELAY_KEY" \
               "FLOWS_${POOL_UPPER}_REFRESH_MINUTES"; do
        if [ -z "$(get_kv "$NEW_ENV" "$k")" ]; then
          old_v="$(get_kv "$OLD_ENV" "$k")"
          [ -n "$old_v" ] && set_kv "$NEW_ENV" "$k" "$old_v"
        fi
      done
    fi
    continue
  fi

  old_res="$(get_kv "$OLD_ENV" "$res_k")"
  if [ "$old_res" = "true" ] || [ "$old_res" = "false" ]; then
    set_kv "$NEW_ENV" "$res_k" "$old_res"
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
