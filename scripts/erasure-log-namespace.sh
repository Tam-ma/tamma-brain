#!/usr/bin/env bash
# Print the production seat-erasure-log KV namespace id from the router's
# wrangler.toml (the top-level [[kv_namespaces]] ERASURE_LOG binding).
# Fails while the id is still the placeholder, so a deploy, the restore test
# and the restore runbook all stop until the owner has created the namespace
# (docs/LITE-CLOUDFLARE.md, "Erasure log").
#
#   scripts/erasure-log-namespace.sh [path/to/wrangler.toml]
set -euo pipefail

toml="${1:-$(dirname "$0")/../crates/tamma-brain-router/wrangler.toml}"
[ -r "$toml" ] || { echo "erasure-log-namespace: cannot read $toml" >&2; exit 1; }

id=$(awk '
  /^\[\[kv_namespaces\]\]/ { f = 1; b = ""; next }
  /^\[/                    { f = 0 }
  f && /^binding *=/       { b = $0; sub(/^binding *= *"/, "", b); sub(/".*/, "", b) }
  f && /^id *=/ && b == "ERASURE_LOG" {
    v = $0; sub(/^id *= *"/, "", v); sub(/".*/, "", v); print v; exit
  }
' "$toml")

if ! [[ "$id" =~ ^[0-9a-f]{32}$ ]]; then
  echo "erasure-log-namespace: no ERASURE_LOG namespace id in $toml (found '${id}')." >&2
  echo "Create it first: see docs/LITE-CLOUDFLARE.md, \"Erasure log\"." >&2
  exit 1
fi
printf '%s\n' "$id"
