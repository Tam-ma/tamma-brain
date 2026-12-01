#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${TAMMA_CHECKOUT:=../Tamma}"
export TAMMA_ELSA_SERVER_IMAGE="tamma-elsa:contract-$$"
docker build -t "$TAMMA_ELSA_SERVER_IMAGE" -f "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" "$TAMMA_CHECKOUT/apps/tamma-elsa"
# Compose validates all substitutions, including unused gateway and tunnel services.
export TAMMA_BRAIN_SEAT_PUBKEYS=unused TAMMA_BRAIN_TOKEN_KEYS=unused TAMMA_BRAIN_WATERMARK_KEY=unused
export TAMMA_BRAIN_ADMIN_TOKEN_SHA256=unused CLOUDFLARE_TUNNEL_TOKEN=unused
export ELSA_DESKTOP_DB_PASSWORD=desktop_test ELSA_SAAS_DB_PASSWORD=saas_test
export CELL_KEY_DESKTOP="$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)" CELL_KEY_SAAS="$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)"
dc=(docker compose -p "cell-contract-$$" -f deploy/docker-compose.cells.yml -f tests/cell-contract/compose.yml)
cleanup() {
  "${dc[@]}" down -v
  docker image rm "$TAMMA_ELSA_SERVER_IMAGE" >/dev/null
}
trap cleanup EXIT
"${dc[@]}" up -d --wait --wait-timeout 180 dispatch-observer desktop-cell-1 saas-cell-1 || {
  "${dc[@]}" logs --tail=80 desktop-cell-1 saas-cell-1
  exit 1
}
export DESKTOP_CELL_URL="http://$("${dc[@]}" port desktop-cell-1 8080)"
export SAAS_CELL_URL="http://$("${dc[@]}" port saas-cell-1 8080)"
cargo test -p tamma-brain-server --test elsa_cells real_cell_contract -- --ignored
# nginx writes every access to stdout. Any request to the dispatch mediator is a failure.
access_log=$("${dc[@]}" logs dispatch-observer)
if grep -E '"[A-Z]+ /' <<<"$access_log"; then
  exit 1
fi
