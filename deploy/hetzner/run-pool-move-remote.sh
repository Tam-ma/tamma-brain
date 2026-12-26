#!/usr/bin/env bash
# Remote entry point executed from its per-run staging dir (.stage-<op>-<attempt>)
# with the gateway admin token piped on stdin (never written to disk; never overwrites
# shared files or any running script outside deploy.lock).
#
# Usage:
#   printf '%s' "$ADMIN_TOKEN" | ssh ... bash <stage_dir>/run-pool-move-remote.sh \
#     <op_id> <action> <pool> <image_tag_or_empty> <accept_unclean_stop_0_or_1>
set -euo pipefail
umask 077

[ "$#" -ge 5 ] && [ "$#" -le 8 ] || { echo "usage: run-pool-move-remote.sh <op_id> <action> <pool> <image_tag_or_empty> <accept_unclean_stop> [accept_unexpected_runs] [run_attempt] [restore_move_id]" >&2; exit 2; }
OP_ID="$1"
ACTION="$2"
POOL="$3"
IMAGE_TAG="$4"
ACCEPT_UNCLEAN="$5"
ACCEPT_UNEXPECTED="${6:-0}"
RUN_ATTEMPT="${7:-}"
RESTORE_MOVE_ID="${8:-}"

[[ "$OP_ID" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "invalid op_id" >&2; exit 2; }
[[ "$ACTION" =~ ^(upgrade|restore|reset_empty)$ ]] || { echo "invalid action" >&2; exit 2; }
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "invalid pool" >&2; exit 2; }
[[ "$ACCEPT_UNCLEAN" =~ ^(0|1)$ ]] || { echo "invalid accept_unclean_stop" >&2; exit 2; }
[[ "$ACCEPT_UNEXPECTED" =~ ^(0|1)$ ]] || { echo "invalid accept_unexpected_runs" >&2; exit 2; }

STAGE_DIR="$(cd "$(dirname "$0")" && pwd)"
cleanup_stage() { if [[ "$STAGE_DIR" == */.stage-* ]]; then rm -rf "$STAGE_DIR"; fi; }
trap cleanup_stage EXIT

DEPLOY_DIR="${TAMMA_DEPLOY_DIR:-/opt/tamma-brain/deploy}"
STATE_DIR="${TAMMA_STATE_DIR:-/opt/tamma-brain/upgrade-state}"
IMAGE_REPO="${TAMMA_ELSA_IMAGE_REPO:-ghcr.io/tam-ma/tamma-elsa}"

cd "$DEPLOY_DIR"

PROFILES=(--profile shared-stores)
if grep -q '^CLOUDFLARE_TUNNEL_TOKEN=.' .env 2>/dev/null; then PROFILES+=(--profile tunnel); fi
for p in desktop saas; do
  p_up="$(tr '[:lower:]' '[:upper:]' <<<"$p")"
  if grep -q "^FLOWS_${p_up}_RELAY_HOST=." .env 2>/dev/null; then PROFILES+=(--profile "flows-$p"); fi
done

TARGET_IMAGE="" PULL_TARGET=0
if [ "$ACTION" = "restore" ]; then
  if [ -n "$IMAGE_TAG" ]; then
    echo "::error::Do not specify pool_upgrade_image_tag for restore; restore uses the saved old image." >&2
    exit 2
  fi
  [[ "$RESTORE_MOVE_ID" =~ ^[A-Za-z0-9._-]+$ ]] \
    || { echo "::error::pool_upgrade_restore_move_id is required for restore." >&2; exit 2; }
  # Local-first restore image lookup: check if the recorded immutable image ID is
  # already present on the host BEFORE pulling (so a registry outage does not block
  # restore and a moved mutable tag never replaces the right local image). Pull ONLY
  # by immutable digest when missing locally; never pull a mutable tag on restore.
  if [ -r "${STATE_DIR}/move-${POOL}.env" ]; then
    mf_mid="$(grep -m1 '^MOVE_ID=' "${STATE_DIR}/move-${POOL}.env" 2>/dev/null | cut -d= -f2- | tr -d "\"'" || true)"
    if [ "$mf_mid" = "$RESTORE_MOVE_ID" ]; then
      mf_old_id="$(grep -m1 '^OLD_IMAGE_ID=' "${STATE_DIR}/move-${POOL}.env" 2>/dev/null | cut -d= -f2- | tr -d "\"'" || true)"
      mf_old_dig="$(grep -m1 '^OLD_IMAGE_DIGEST=' "${STATE_DIR}/move-${POOL}.env" 2>/dev/null | cut -d= -f2- | tr -d "\"'" || true)"
      have_local_id=0
      if [ -n "$mf_old_id" ]; then
        got_local_id="$(docker image inspect --format '{{.Id}}' "$mf_old_id" 2>/dev/null || true)"
        if [ "$got_local_id" = "$mf_old_id" ]; then have_local_id=1; fi
      fi
      if [ "$have_local_id" -eq 0 ] && [ "${SKIP_DOCKER_PULL:-0}" != "1" ] && [ -n "$mf_old_dig" ]; then
        docker pull "$mf_old_dig" </dev/null >/dev/null
      fi
    fi
  fi
else
  if [ -n "$RESTORE_MOVE_ID" ]; then
    echo "::error::Do not specify pool_upgrade_restore_move_id except for restore." >&2
    exit 2
  fi
  [[ "$IMAGE_TAG" =~ ^(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)$ ]] \
    || { echo "::error::Invalid pinned image tag." >&2; exit 2; }
  TARGET_IMAGE="${IMAGE_REPO}:${IMAGE_TAG}"
  # upgrade-cell-pool.sh pulls it once it holds the deploy lock.
  if [ "${SKIP_DOCKER_PULL:-0}" != "1" ]; then PULL_TARGET=1; fi
fi

# Stdin still holds ONLY the admin token; upgrade-cell-pool.sh runs from STAGE_DIR,
# takes deploy.lock, installs staged shared files, and cleans up STAGE_DIR on exit.
exec env \
  OP_ID="$OP_ID" \
  RUN_ATTEMPT="$RUN_ATTEMPT" \
  RESTORE_MOVE_ID="$RESTORE_MOVE_ID" \
  STAGE_DIR="$STAGE_DIR" \
  TARGET_IMAGE="$TARGET_IMAGE" \
  PULL_TARGET="$PULL_TARGET" \
  STATE_DIR="$STATE_DIR" \
  ACCEPT_UNCLEAN_STOP="$ACCEPT_UNCLEAN" \
  ACCEPT_UNEXPECTED_RUNS="$ACCEPT_UNEXPECTED" \
  bash "${STAGE_DIR}/upgrade-cell-pool.sh" "$ACTION" "${DEPLOY_DIR}/docker-compose.cells.yml" "${PROFILES[@]}" -- "$POOL"
