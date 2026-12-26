#!/usr/bin/env bash
# Remote entry point uploaded to /opt/tamma-brain/deploy/run-pool-move-remote.sh
# and executed by .github/workflows/deploy-hetzner.yml with the gateway admin
# token piped on stdin (NEVER via heredoc, so stdin is exclusively the token).
#
# Usage:
#   printf '%s' "$ADMIN_TOKEN" | ssh ... bash /opt/tamma-brain/deploy/run-pool-move-remote.sh \
#     <action> <pool> <image_tag_or_empty> <accept_unclean_stop_0_or_1>
set -euo pipefail
umask 077

[ "$#" -eq 4 ] || { echo "usage: run-pool-move-remote.sh <action> <pool> <image_tag_or_empty> <accept_unclean_stop>" >&2; exit 2; }
ACTION="$1"
POOL="$2"
IMAGE_TAG="$3"
ACCEPT_UNCLEAN="$4"

[[ "$ACTION" =~ ^(upgrade|restore|reset_empty)$ ]] || { echo "invalid action" >&2; exit 2; }
[[ "$POOL" =~ ^(desktop|saas)$ ]] || { echo "invalid pool" >&2; exit 2; }
[[ "$ACCEPT_UNCLEAN" =~ ^(0|1)$ ]] || { echo "invalid accept_unclean_stop" >&2; exit 2; }

DEPLOY_DIR="${TAMMA_DEPLOY_DIR:-/opt/tamma-brain/deploy}"
STATE_DIR="${TAMMA_STATE_DIR:-/opt/tamma-brain/upgrade-state}"
IMAGE_REPO="${TAMMA_ELSA_IMAGE_REPO:-ghcr.io/tam-ma/tamma-elsa}"

cd "$DEPLOY_DIR"

tok_file="$(mktemp /var/tmp/tamma-admin-tok.XXXXXX)"
chmod 600 "$tok_file"
trap 'shred -u "$tok_file" 2>/dev/null || rm -f "$tok_file"' EXIT
cat > "$tok_file"
[ -s "$tok_file" ] || { echo "::error::Admin token was not received on stdin." >&2; exit 1; }

PROFILES=(--profile shared-stores)
if grep -q '^CLOUDFLARE_TUNNEL_TOKEN=.' .env 2>/dev/null; then PROFILES+=(--profile tunnel); fi
for p in desktop saas; do
  if grep -q "^FLOWS_${p^^}_RELAY_HOST=." .env 2>/dev/null; then PROFILES+=(--profile "flows-$p"); fi
done

TARGET_IMAGE=""
if [ "$ACTION" = "restore" ]; then
  if [ -n "$IMAGE_TAG" ]; then
    echo "::error::Do not specify pool_upgrade_image_tag for restore; restore uses the saved old image." >&2
    exit 2
  fi
  # Pull saved OLD_IMAGE before closing the pool if we can read it from the move or backup file.
  pull_img=""
  for f in "${STATE_DIR}/move-${POOL}.env" "${STATE_DIR}/last-backup-${POOL}.env"; do
    if [ -f "$f" ]; then
      # shellcheck disable=SC1090
      pull_img="$(. "$f" && printf '%s' "${OLD_IMAGE:-}")"
      [ -n "$pull_img" ] && break
    fi
  done
  if [ -n "$pull_img" ] && [ "${SKIP_DOCKER_PULL:-0}" != "1" ]; then
    docker pull "$pull_img" >/dev/null
  fi
else
  [[ "$IMAGE_TAG" =~ ^(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)$ ]] \
    || { echo "::error::Invalid pinned image tag." >&2; exit 2; }
  TARGET_IMAGE="${IMAGE_REPO}:${IMAGE_TAG}"
  if [ "${SKIP_DOCKER_PULL:-0}" != "1" ]; then
    docker pull "$TARGET_IMAGE" >/dev/null
  fi
fi

exec env \
  ADMIN_TOKEN_FILE="$tok_file" \
  TARGET_IMAGE="$TARGET_IMAGE" \
  STATE_DIR="$STATE_DIR" \
  ACCEPT_UNCLEAN_STOP="$ACCEPT_UNCLEAN" \
  bash "${DEPLOY_DIR}/upgrade-cell-pool.sh" "$ACTION" docker-compose.cells.yml "${PROFILES[@]}" -- "$POOL"
