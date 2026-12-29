#!/usr/bin/env bash
# Runner-side workflow wrapper for whole-pool moves (.github/workflows/deploy-hetzner.yml).
# Uploads scripts and compose files to a per-run staging folder (.stage-<op>-<attempt>)
# so shared files and any running script are NEVER overwritten outside deploy.lock.
# Pipes ONLY the admin token on stdin over SSH and requires POOL_MOVE_DONE as the last line.
#
# Usage:
#   invoke-pool-move.sh <op_id> <action> <pool> <image_tag_or_empty> <accept_unclean_0_or_1> <target> <ssh_port> <ssh_dir>
set -euo pipefail
umask 077

[ "$#" -eq 8 ] || { echo "usage: invoke-pool-move.sh <op_id> <action> <pool> <image_tag_or_empty> <accept_unclean> <target> <ssh_port> <ssh_dir>" >&2; exit 2; }
OP_ID="$1"
ACTION="$2"
POOL="$3"
IMAGE_TAG="$4"
ACCEPT_UNCLEAN="$5"
TARGET="$6"
SSH_PORT="$7"
SSH_DIR="$8"

: "${ADMIN_TOKEN:?ADMIN_TOKEN is required}"
RUN_ATTEMPT="${RUN_ATTEMPT-${GITHUB_RUN_ATTEMPT-}}"
ACCEPT_UNEXPECTED_RUNS="${ACCEPT_UNEXPECTED_RUNS:-0}"
RESTORE_MOVE_ID="${RESTORE_MOVE_ID:-}"
SSH_BIN="${SSH_BIN:-ssh}"
SCP_BIN="${SCP_BIN:-scp}"
REMOTE_DEPLOY_DIR="${REMOTE_DEPLOY_DIR:-/opt/tamma-brain/deploy}"

[[ "$OP_ID" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "::error::Invalid operation id." >&2; exit 2; }
STAGE_ATTEMPT="$RUN_ATTEMPT"
if ! [[ "$STAGE_ATTEMPT" =~ ^[A-Za-z0-9._-]+$ ]]; then STAGE_ATTEMPT="retry"; RUN_ATTEMPT="invalid"; fi
[[ "$ACTION" =~ ^(upgrade|restore|reset_empty|start_again)$ ]] || { echo "::error::Invalid pool_upgrade_action." >&2; exit 2; }
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "::error::Invalid pool_upgrade_pool." >&2; exit 2; }
[[ "$ACCEPT_UNCLEAN" =~ ^(0|1)$ ]] || { echo "::error::Invalid accept_unclean_stop." >&2; exit 2; }
[[ "$ACCEPT_UNEXPECTED_RUNS" =~ ^(0|1)$ ]] || { echo "::error::Invalid accept_unexpected_runs." >&2; exit 2; }
if [ "$ACTION" = "restore" ]; then
  if [ -n "$IMAGE_TAG" ]; then
    echo "::error::Do not provide pool_upgrade_image_tag for restore; restore uses the saved old image." >&2
    exit 2
  fi
  [[ "$RESTORE_MOVE_ID" =~ ^[A-Za-z0-9._-]+$ ]] \
    || { echo "::error::pool_upgrade_restore_move_id is required for restore." >&2; exit 2; }
elif [ "$ACTION" = "start_again" ]; then
  if [ -n "$IMAGE_TAG$RESTORE_MOVE_ID" ]; then
    echo "::error::start_again takes only the pool: it uses the image the pool last ran." >&2
    exit 2
  fi
else
  if [ -n "$RESTORE_MOVE_ID" ]; then
    echo "::error::Do not provide pool_upgrade_restore_move_id except for restore." >&2
    exit 2
  fi
  [[ "$IMAGE_TAG" =~ ^sha-[0-9a-f]{7,40}$ ]] \
    || { echo "::error::pool_upgrade_image_tag must be an approved sha-<commit> tag." >&2; exit 2; }
  SCRIPT_DIR="$(cd -P "$(dirname "$0")" && pwd -P)"
  PAUSED_RUNS_LOCAL="${SCRIPT_DIR}/paused-runs.sh"
  [ -r "$PAUSED_RUNS_LOCAL" ] \
    || { echo "::error::Approved cell engine list (${PAUSED_RUNS_LOCAL}) is missing; refusing move before touching the host." >&2; exit 2; }
  target_engine="$(bash "$PAUSED_RUNS_LOCAL" --engine-of "ghcr.io/tam-ma/tamma-elsa:${IMAGE_TAG}" 2>/dev/null || true)"
  if [[ ! "$target_engine" =~ ^[1-9][0-9]*$ ]]; then
    echo "::error::Target image tag '${IMAGE_TAG}' is not in ${PAUSED_RUNS_LOCAL}; refusing move before touching the host." >&2
    exit 2
  fi
fi

COMMON_SSH_OPTS=(
  -i "$SSH_DIR/id"
  -o BatchMode=yes
  -o StrictHostKeyChecking=yes
  -o UserKnownHostsFile="$SSH_DIR/known_hosts"
)

STAGE_DIR="${REMOTE_DEPLOY_DIR}/.stage-${OP_ID}-${STAGE_ATTEMPT}"
out_file="$(mktemp)"
cleanup_invoke() {
  rm -f "$out_file"
  "$SSH_BIN" -p "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" -o ConnectTimeout=10 "$TARGET" \
    "rm -rf '${STAGE_DIR}'" </dev/null >/dev/null 2>&1 || true
}
trap cleanup_invoke EXIT

"$SSH_BIN" -p "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" -o ConnectTimeout=15 "$TARGET" \
  "mkdir -p '${STAGE_DIR}' && chmod 700 '${STAGE_DIR}'" </dev/null
SCRIPT_DIR="$(cd -P "$(dirname "$0")" && pwd -P)"
for f in "${SCRIPT_DIR}/upgrade-cell-pool.sh" "${SCRIPT_DIR}/run-pool-move-remote.sh" deploy/docker-compose.cells.yml deploy/hetzner/stuck-runs.sh deploy/hetzner/unexpected-runs.sh "${SCRIPT_DIR}/paused-runs.sh"; do
  "$SCP_BIN" -P "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" "$f" "${TARGET}:${STAGE_DIR}/$(basename "$f")"
done

rc=0
printf '%s' "$ADMIN_TOKEN" | "$SSH_BIN" -p "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" -o ConnectTimeout=15 "$TARGET" \
  "bash '${STAGE_DIR}/run-pool-move-remote.sh' '${OP_ID}' '${ACTION}' '${POOL}' '${IMAGE_TAG}' '${ACCEPT_UNCLEAN}' '${ACCEPT_UNEXPECTED_RUNS}' '${RUN_ATTEMPT}' '${RESTORE_MOVE_ID}'" \
  | tee "$out_file" || rc=$?

if [ "$rc" -ne 0 ]; then
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ] && grep -q '^POOL_MOVE_SUMMARY_BEGIN$' "$out_file"; then
    awk '/^POOL_MOVE_SUMMARY_BEGIN$/{p=1;next}/^POOL_MOVE_SUMMARY_END$/{p=0;exit}p' "$out_file" >> "$GITHUB_STEP_SUMMARY" || true
  fi
  exit "$rc"
fi

last_line="$(awk 'NF { line = $0 } END { print line }' "$out_file")"
if [[ ! "$last_line" =~ ^POOL_MOVE_DONE\ action=([a-z_]+)\ pool=([a-z]+)\ tag=([A-Za-z0-9._-]+)$ ]]; then
  echo "::error::Whole-pool move exited 0 without reporting POOL_MOVE_DONE; treating as failed." >&2
  exit 1
fi
got_action="${BASH_REMATCH[1]}"
got_pool="${BASH_REMATCH[2]}"
got_tag="${BASH_REMATCH[3]}"

if [ "$got_action" != "$ACTION" ] || [ "$got_pool" != "$POOL" ]; then
  echo "::error::Whole-pool move finished line mismatch (got action=${got_action} pool=${got_pool}, expected action=${ACTION} pool=${POOL})." >&2
  exit 1
fi
if [[ ! "$ACTION" =~ ^(restore|start_again)$ ]] && [ "$got_tag" != "$IMAGE_TAG" ]; then
  echo "::error::Whole-pool move finished tag mismatch (got ${got_tag}, expected ${IMAGE_TAG})." >&2
  exit 1
fi

if [ "$ACTION" = "start_again" ]; then echo "::notice::Pool ${POOL} runs again (tag ${got_tag})."; exit 0; fi
echo "::notice::Pool ${POOL} ${ACTION} succeeded (tag ${got_tag}). Update GitHub Environment variable TAMMA_ELSA_TAG_${POOL^^}=${got_tag} when ready."
