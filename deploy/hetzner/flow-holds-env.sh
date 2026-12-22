#!/usr/bin/env bash
# Prints the `.env` lines that point the gateway at the Lite relay of the
# signed flow holds document (docs/HETZNER-DEPLOYMENT.md, "Flow holds").
#
#   $1  the GitHub Environment being deployed (production, staging)
#
# Everything here is public: the relay URL, the channel, the switch from
# flow-holds.json, and the flow store's public keys from the Lite Worker's
# wrangler.toml, so both read the same keys. An environment without an entry
# gets no holds.
set -euo pipefail

env_name="${1:?environment}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
wrangler="$here/../../crates/tamma-brain-lite-worker/wrangler.toml"
bad() { echo "::error::$1" >&2; exit 1; }

[[ "$env_name" =~ ^[a-z]+$ ]] || bad "unexpected environment name"
entry="$(jq -c --arg e "$env_name" '.[$e] // empty' "$here/flow-holds.json")"
if [ -z "$entry" ]; then
  echo "::notice::No flow holds for $env_name." >&2
  exit 0
fi
url="$(jq -r '.url' <<<"$entry")"
channel="$(jq -r '.channel' <<<"$entry")"
enforce="$(jq -r '.enforce' <<<"$entry")"
[[ "$url" =~ ^https://[a-z0-9.-]+/v1/lite/flows/holds$ ]] || bad "flow-holds.json: url"
[[ "$channel" =~ ^[a-z0-9-]+$ ]] || bad "flow-holds.json: channel"
case "$enforce" in true) enforce=1 ;; false) enforce= ;; *) bad "flow-holds.json: enforce" ;; esac

# The first FLOW_PUBKEYS in wrangler.toml: production's, which staging repeats.
keys="$(sed -n 's/^FLOW_PUBKEYS = "\([^"]*\)".*/\1/p' "$wrangler" | head -n 1)"
[[ "$keys" =~ ^[A-Za-z0-9._-]+:[A-Za-z0-9_-]{43}(,[A-Za-z0-9._-]+:[A-Za-z0-9_-]{43})*$ ]] \
  || bad "wrangler.toml: FLOW_PUBKEYS"

printf 'TAMMA_BRAIN_FLOW_HOLDS_URL=%s\n' "$url"
printf 'TAMMA_BRAIN_FLOW_CHANNEL=%s\n' "$channel"
printf 'TAMMA_BRAIN_FLOW_PUBKEYS=%s\n' "$keys"
printf 'TAMMA_BRAIN_FLOW_HOLDS_ENFORCE=%s\n' "$enforce"
