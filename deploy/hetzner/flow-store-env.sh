#!/usr/bin/env bash
# Prints the `.env` lines that give each Elsa cell pool its image and, from the
# image on that needs it, the brain flow store through the Lite Worker's relay
# (docs/HETZNER-DEPLOYMENT.md, "Cell images and the flow store").
#
#   ELSA_TAG_DESKTOP, ELSA_TAG_SAAS  tamma-elsa tag; default: $BUILT_IN
#   FLOW_RELAY_URL                   the relay; default: $RELAY_URL
#   FLOW_RELAY_KEY_ID                the relay key the cells sign with
#   FLOW_RELAY_KEY                   (from deploy/hetzner/flow-relay-keys.sh)
#
# Values are never printed to stderr. The output holds the key: pipe it, do
# not show it.
set -euo pipefail

# The last image with its flows built in. Every other one reads the relay.
BUILT_IN=sha-65fa001
RELAY_URL=https://brain.tamma.dev/v1/lite/flow-store

: "${FLOW_RELAY_URL:=$RELAY_URL}" "${FLOW_RELAY_KEY_ID:=}" "${FLOW_RELAY_KEY:=}"
bad() { echo "::error::$1" >&2; exit 1; }

if [[ ! "$FLOW_RELAY_URL" =~ ^https://([a-z0-9.-]+)/v1/lite/flow-store$ ]]; then
  bad "FLOW_RELAY_URL must be https://<host>/v1/lite/flow-store."
fi
host="${BASH_REMATCH[1]}"
missing=()
for name in FLOW_RELAY_KEY_ID FLOW_RELAY_KEY; do
  [ -n "${!name}" ] || missing+=("$name")
done
if [[ -n "$FLOW_RELAY_KEY_ID" && ! "$FLOW_RELAY_KEY_ID" =~ ^[a-z0-9-]{1,32}$ ]]; then
  bad "FLOW_RELAY_KEY_ID has unexpected characters."
fi
if [[ -n "$FLOW_RELAY_KEY" && ! "$FLOW_RELAY_KEY" =~ ^[A-Za-z0-9_-]{43}$ ]]; then
  bad "FLOW_RELAY_KEY is not 32 bytes of base64url."
fi

out=()
for pool in DESKTOP SAAS; do
  tag="ELSA_TAG_$pool"
  tag="${!tag:-$BUILT_IN}"
  # Not `main` or `latest`: they move, so there would be no way back.
  if [[ ! "$tag" =~ ^(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    bad "The $pool cells' image tag must be sha-<commit> or a version."
  fi
  out+=("TAMMA_ELSA_${pool}_IMAGE=ghcr.io/tam-ma/tamma-elsa:$tag")
  [ "$tag" != "$BUILT_IN" ] || continue
  if [ "${#missing[@]}" -gt 0 ]; then
    bad "The $pool cells' image $tag needs the flow-store relay. Missing: ${missing[*]}. Until they are set, use $BUILT_IN."
  fi
  out+=(
    "FLOWS_${pool}_RELAY_HOST=$host"
    "FLOWS_${pool}_RELAY_URL=$FLOW_RELAY_URL"
    "FLOWS_${pool}_RELAY_KEY_ID=$FLOW_RELAY_KEY_ID"
    "FLOWS_${pool}_RELAY_KEY=$FLOW_RELAY_KEY"
    # A cell without flows asks the store again only after this long.
    "FLOWS_${pool}_REFRESH_MINUTES=1"
  )
done
printf '%s\n' "${out[@]}"
