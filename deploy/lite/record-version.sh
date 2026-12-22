#!/usr/bin/env bash
# Prints the Worker version serving all traffic now, from the deployment
# status COMMAND prints as JSON (`wrangler deployments status --json`):
#
#   record-version.sh -- $WRANGLER deployments status --json
#
# Prints nothing (exit 0) when there is nothing to go back to: the Worker
# does not exist or has never been deployed (a first deploy), or traffic is
# split between versions (said on stderr). Any other failure exits 1: a
# deploy that could not record what it replaces does not start.
set -uo pipefail
[ "${1:-}" = "--" ] && [ $# -ge 2 ] || { echo "usage: record-version.sh -- COMMAND..." >&2; exit 2; }
shift

out="$(mktemp)"; err="$(mktemp)"
trap 'rm -f "$out" "$err"' EXIT
if ! "$@" </dev/null >"$out" 2>"$err"; then
  if grep -qiE 'has no deployments|does not exist|\[code: 10007\]' "$out" "$err"; then
    echo "no deployment yet" >&2
    exit 0
  fi
  sed 's/^/  /' "$err" "$out" | tail -20 >&2
  exit 1
fi
# With --json the banner is off; still, read from the first "{".
json="$(sed -n '/^{/,$p' "$out")"
jq -e 'has("versions")' <<<"$json" >/dev/null 2>&1 || { echo "deployment status is not JSON" >&2; exit 1; }
v="$(jq -r 'if (.versions | length) == 1 and .versions[0].percentage == 100
            then .versions[0].version_id else "" end' <<<"$json" 2>/dev/null)" || {
  echo "deployment status is not JSON" >&2; exit 1; }
if [ -z "$v" ]; then
  echo "traffic is split: $(jq -c '[.versions[]? | "\(.version_id)@\(.percentage)%"]' <<<"$json")" >&2
  exit 0
fi
[[ "$v" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] || {
  echo "not a version id: $v" >&2; exit 1; }
echo "$v"
