#!/usr/bin/env bash
# The flow-store relay's secrets on the Lite Worker are not the Lite deploy's:
# FLOW_RELAY_KEYS (the cells') is written by the Hetzner deploy alone, and
# FLOW_RELAY_API_KEYS (the SaaS API's) by the "Flow relay API key" workflow
# in Tam-ma/tamma alone. The Lite deploy records which ones Lite has before
# it changes anything, and after each write checks that they are all still
# there. Only names are read, never values.
#
#   relay-secrets.sh record -- WRANGLER...   prints, for $GITHUB_ENV:
#                                            RELAY_KEYS_BEFORE=true|false
#                                            RELAY_API_KEYS_BEFORE=true|false
#   relay-secrets.sh check  -- WRANGLER...   fails, naming each one, if a
#                                            secret recorded as there is gone
#
# It runs `secret list --format json` with the command line after --. A
# list it cannot read fails both commands.
set -uo pipefail

cmd="${1:-}"
case "$cmd" in record | check) ;; *) cmd="" ;; esac
if [ -z "$cmd" ] || [ "${2:-}" != "--" ] || [ $# -lt 3 ]; then
  echo "usage: relay-secrets.sh record|check -- WRANGLER..." >&2; exit 2
fi
shift 2

# NAME  ENV-VAR  WHO-SETS-IT
SECRETS=(
  "FLOW_RELAY_KEYS RELAY_KEYS_BEFORE the Hetzner deploy"
  "FLOW_RELAY_API_KEYS RELAY_API_KEYS_BEFORE the Flow relay API key workflow (Tam-ma/tamma)"
)

if [ "$cmd" = check ] && [ "${RELAY_KEYS_BEFORE:-false}" != true ] && [ "${RELAY_API_KEYS_BEFORE:-false}" != true ]; then
  exit 0 # none was there before: nothing to keep
fi

list="$("$@" secret list --format json </dev/null)" || {
  echo "::error::could not list Lite's secrets" >&2; exit 1; }
names="$(jq -er 'if type == "array" then [.[].name | strings] | join("\n") else error end' <<<"$list" 2>/dev/null)" || {
  echo "::error::Lite's secret list is not a JSON array" >&2; exit 1; }
has() { grep -qxF "$1" <<<"$names"; }

failed=0
for entry in "${SECRETS[@]}"; do
  read -r name var who <<<"$entry"
  case "$cmd" in
    record)
      if has "$name"; then echo "$var=true"; else echo "$var=false"; fi
      ;;
    check)
      if [ "${!var:-false}" = true ] && ! has "$name"; then
        echo "::error::$name was dropped by this deploy; run $who to set it again" >&2
        failed=1
      fi
      ;;
  esac
done
exit "$failed"
