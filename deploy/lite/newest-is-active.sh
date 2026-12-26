#!/usr/bin/env bash
# Is the newest version of a Worker the one that serves all traffic?
#
#   newest-is-active.sh NAME -- WRANGLER...
#
# Cloudflare sets a Worker's secret only then. After a rolled-back Lite deploy
# the newest version is not active, and the Hetzner deploy could not set the
# relay key. This is its first step, so it stops before it changes anything.
#
# exit 0: yes, or the Worker does not exist yet
# exit 1: no; says which version is active and what to do
# exit 3: Cloudflare could not be read (the caller decides)
set -uo pipefail
name="${1:-}"
[ -n "$name" ] && [ "${2:-}" = "--" ] && [ $# -ge 3 ] || { echo "usage: newest-is-active.sh NAME -- WRANGLER..." >&2; exit 2; }
shift 2
nap="${NEWEST_SLEEP:-sleep}"

out="$(mktemp)"; err="$(mktemp)"
trap 'rm -f "$out" "$err"' EXIT
# json_of FILTER ARGS...: what FILTER picks from the command's JSON, in $got.
json_of() {
  local filter="$1"; shift
  "$@" </dev/null >"$out" 2>"$err" || return 1
  got="$(sed -n '/^[[{]/,$p' "$out" | jq -er "$filter" 2>/dev/null)"
}

for try in 1 2 3; do
  [ "$try" = 1 ] || $nap 5
  if ! json_of '[.versions[] | "\(.version_id)@\(.percentage)"] | join(" ")' "$@" deployments status --name "$name" --json; then
    if grep -qiE 'has no deployments|does not exist|\[code: 10007\]' "$out" "$err"; then
      echo "$name has no deployment yet"
      exit 0
    fi
    continue
  fi
  active="$got"
  json_of 'max_by(.metadata.created_on).id' "$@" versions list --name "$name" --json || continue
  if [ "$active" = "$got@100" ]; then
    echo "$name: the newest version is active ($got)"
    exit 0
  fi
  echo "::error title=$name::The newest version of $name ($got) is not the active one ($active), so its secrets cannot be set. Nothing was changed. Run \"Deploy Tamma AI Lite\" (route=on), then run this deploy again."
  exit 1
done
echo "::warning title=$name::Could not read the versions of $name from Cloudflare."
exit 3
