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
#   relay-secrets.sh guard  WRANGLER_TOML    fails if the file sets either
#                                            name (as a var or any other key)
#
# record and check run `secret list --format json` with the command line
# after --. A list they cannot read, or whose entries are not all objects
# with a non-empty string name, fails them.
set -uo pipefail

usage() { echo "usage: relay-secrets.sh record|check -- WRANGLER... | guard WRANGLER_TOML" >&2; exit 2; }
NAMES_RE='FLOW_RELAY_KEYS|FLOW_RELAY_API_KEYS'

cmd="${1:-}"
if [ "$cmd" = guard ]; then
  toml="${2:-}"
  [ -n "$toml" ] && [ $# = 2 ] || usage
  [ -r "$toml" ] || { echo "::error::cannot read $toml" >&2; exit 1; }
  # A key named like a relay secret, bare or quoted, plain, dotted or in an
  # inline table.
  if grep -nE "(^|[[:space:]{,.])[\"']?($NAMES_RE)[\"']?[[:space:]]*=" "$toml" >&2; then
    echo "::error::$toml sets a relay secret's name (FLOW_RELAY_KEYS: the Hetzner deploy's; FLOW_RELAY_API_KEYS: Tam-ma/tamma's Flow relay API key workflow's)" >&2
    exit 1
  fi
  # And structurally, where Python has a TOML reader (3.11+).
  if command -v python3 >/dev/null && python3 -I -c 'import tomllib' 2>/dev/null; then
    python3 -I - "$toml" <<'PY' >&2 || { echo "::error::$toml sets a relay secret's name, or is not TOML" >&2; exit 1; }
import sys, tomllib
names = {"FLOW_RELAY_KEYS", "FLOW_RELAY_API_KEYS"}
with open(sys.argv[1], "rb") as f:
    doc = tomllib.load(f)
def walk(v, path):
    if isinstance(v, dict):
        for k, x in v.items():
            if k in names:
                print(f"{'.'.join(path + [k])}")
                sys.exit(1)
            walk(x, path + [k])
    elif isinstance(v, list):
        for x in v:
            walk(x, path)
walk(doc, [])
PY
  fi
  exit 0
fi
case "$cmd" in record | check) ;; *) usage ;; esac
[ "${2:-}" = "--" ] && [ $# -ge 3 ] || usage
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
names="$(jq -er 'if type == "array" and all(.[]; type == "object" and (.name | type == "string" and length > 0))
                 then [.[].name] | join("\n") else error end' <<<"$list" 2>/dev/null)" || {
  echo "::error::Lite's secret list is not a JSON array of entries with a name" >&2; exit 1; }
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
