#!/usr/bin/env bash
# Prints the `.env` lines that give each Elsa cell pool its image and, from the
# image on that needs it, the flow store (docs/HETZNER-DEPLOYMENT.md, "Cell
# images and the flow store").
#
#   ELSA_TAG_DESKTOP, ELSA_TAG_SAAS  tamma-elsa tag; default: $BUILT_IN
#   CLOUDFLARE_ACCOUNT_ID            the account that holds the store
#   FLOWS_STORE_ACCESS_KEY_ID        read-only credential for the store
#   FLOWS_STORE_SECRET_ACCESS_KEY
#
# Values are never printed to stderr. The output holds the secret: pipe it, do
# not show it.
set -euo pipefail

# The last image with its flows built in. Every other one gets the store.
BUILT_IN=sha-65fa001

: "${CLOUDFLARE_ACCOUNT_ID:=}" "${FLOWS_STORE_ACCESS_KEY_ID:=}" "${FLOWS_STORE_SECRET_ACCESS_KEY:=}"
bad() { echo "::error::$1" >&2; exit 1; }

missing=()
for name in CLOUDFLARE_ACCOUNT_ID FLOWS_STORE_ACCESS_KEY_ID FLOWS_STORE_SECRET_ACCESS_KEY; do
  if [ -z "${!name}" ]; then
    missing+=("$name")
  elif [[ ! "${!name}" =~ ^[A-Za-z0-9]+$ ]]; then
    bad "$name has unexpected characters."
  fi
done
if [[ -n "$CLOUDFLARE_ACCOUNT_ID" && ! "$CLOUDFLARE_ACCOUNT_ID" =~ ^[0-9a-f]{32}$ ]]; then
  bad "CLOUDFLARE_ACCOUNT_ID must be 32 hex characters."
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
    bad "The $pool cells' image $tag needs the flow store. Missing: ${missing[*]}. Until they are set, use $BUILT_IN."
  fi
  out+=(
    "FLOWS_${pool}_S3_HOST=$CLOUDFLARE_ACCOUNT_ID.r2.cloudflarestorage.com"
    "FLOWS_${pool}_S3_ACCESS_KEY_ID=$FLOWS_STORE_ACCESS_KEY_ID"
    "FLOWS_${pool}_S3_SECRET_ACCESS_KEY=$FLOWS_STORE_SECRET_ACCESS_KEY"
    # A cell without flows asks the store again only after this long.
    "FLOWS_${pool}_REFRESH_MINUTES=1"
  )
done
printf '%s\n' "${out[@]}"
