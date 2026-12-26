#!/usr/bin/env bash
# Runner-side workflow wrapper for whole-pool moves (.github/workflows/deploy-hetzner.yml).
# Uploads upgrade-cell-pool.sh and run-pool-move-remote.sh first, then pipes ONLY the
# gateway admin token on stdin over SSH (no heredoc). Succeeds ONLY when the remote
# command exits 0 AND its final non-empty line reports the finished action, pool, and tag.
#
# Usage:
#   invoke-pool-move.sh <action> <pool> <image_tag_or_empty> <accept_unclean_0_or_1> <target> <ssh_port> <ssh_dir>
# Environment:
#   ADMIN_TOKEN          Plaintext admin bearer token (required).
#   SSH_BIN              Optional override for ssh (default: ssh; used by CI wrapper test).
#   SCP_BIN              Optional override for scp (default: scp; used by CI wrapper test).
#   REMOTE_DEPLOY_DIR    Remote deploy dir (default: /opt/tamma-brain/deploy).
set -euo pipefail
umask 077

[ "$#" -eq 7 ] || { echo "usage: invoke-pool-move.sh <action> <pool> <image_tag_or_empty> <accept_unclean> <target> <ssh_port> <ssh_dir>" >&2; exit 2; }
ACTION="$1"
POOL="$2"
IMAGE_TAG="$3"
ACCEPT_UNCLEAN="$4"
TARGET="$5"
SSH_PORT="$6"
SSH_DIR="$7"

: "${ADMIN_TOKEN:?ADMIN_TOKEN is required}"
SSH_BIN="${SSH_BIN:-ssh}"
SCP_BIN="${SCP_BIN:-scp}"
REMOTE_DEPLOY_DIR="${REMOTE_DEPLOY_DIR:-/opt/tamma-brain/deploy}"

[[ "$ACTION" =~ ^(upgrade|restore|reset_empty)$ ]] || { echo "::error::Invalid pool_upgrade_action." >&2; exit 2; }
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "::error::Invalid pool_upgrade_pool." >&2; exit 2; }
[[ "$ACCEPT_UNCLEAN" =~ ^(0|1)$ ]] || { echo "::error::Invalid accept_unclean_stop." >&2; exit 2; }
if [ "$ACTION" = "restore" ]; then
  if [ -n "$IMAGE_TAG" ]; then
    echo "::error::Do not provide pool_upgrade_image_tag for restore; restore uses the saved old image." >&2
    exit 2
  fi
else
  [[ "$IMAGE_TAG" =~ ^(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)$ ]] \
    || { echo "::error::pool_upgrade_image_tag must be a pinned sha-<commit> or semver tag." >&2; exit 2; }
fi

COMMON_SSH_OPTS=(
  -i "$SSH_DIR/id"
  -o BatchMode=yes
  -o StrictHostKeyChecking=yes
  -o UserKnownHostsFile="$SSH_DIR/known_hosts"
)

# Upload both scripts before executing (never inline via heredoc with piped stdin).
"$SCP_BIN" -P "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" \
  deploy/hetzner/upgrade-cell-pool.sh "${TARGET}:${REMOTE_DEPLOY_DIR}/upgrade-cell-pool.sh"
"$SCP_BIN" -P "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" \
  deploy/hetzner/run-pool-move-remote.sh "${TARGET}:${REMOTE_DEPLOY_DIR}/run-pool-move-remote.sh"

out_file="$(mktemp)"
trap 'rm -f "$out_file"' EXIT

rc=0
printf '%s' "$ADMIN_TOKEN" | "$SSH_BIN" -p "$SSH_PORT" "${COMMON_SSH_OPTS[@]}" -o ConnectTimeout=15 "$TARGET" \
  "bash '${REMOTE_DEPLOY_DIR}/run-pool-move-remote.sh' '${ACTION}' '${POOL}' '${IMAGE_TAG}' '${ACCEPT_UNCLEAN}'" \
  | tee "$out_file" || rc=$?

if [ "$rc" -ne 0 ]; then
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
if [ "$ACTION" != "restore" ] && [ "$got_tag" != "$IMAGE_TAG" ]; then
  echo "::error::Whole-pool move finished tag mismatch (got ${got_tag}, expected ${IMAGE_TAG})." >&2
  exit 1
fi

echo "::notice::Pool ${POOL} ${ACTION} succeeded (tag ${got_tag}). Update GitHub Environment variable TAMMA_ELSA_TAG_${POOL^^}=${got_tag} when ready."
