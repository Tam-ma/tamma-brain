#!/usr/bin/env bash
# Is the newest version of a Worker the one that serves all traffic?
#
#   newest-is-active.sh NAME -- WRANGLER...
#
# Cloudflare sets a Worker's secret only then. After a rolled-back Lite deploy
# the newest version is not active, and the Hetzner deploy could not set the
# relay key. This is its first step, so it stops before it changes anything.
#
# A Lite deploy may run at the same time, so only a difference read twice in a
# row counts. It is a check in advance; the secret's own write still decides.
#
# exit 0: yes, or the Worker does not exist yet
# exit 1: no; says which version is active and what to do
# exit 3: Cloudflare gave no clear answer (the caller decides)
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

ACTIVE='.versions | select(type == "array" and length > 0)
  | map(select((.version_id | type == "string" and length > 0) and (.percentage | type == "number"))
        | "\(.version_id)@\(.percentage)") as $v
  | select(($v | length) == length) | $v | join(" ")'
NEWEST='select(type == "array" and length > 0)
  | select(all(.[]; (.id | type == "string" and length > 0) and (.metadata.created_on | type == "string" and length > 0)))
  | max_by(.metadata.created_on).id'

seen=
for try in 1 2 3 4; do
  [ "$try" = 1 ] || $nap 5
  if ! json_of "$ACTIVE" "$@" deployments status --name "$name" --json; then
    if grep -qiE 'has no deployments|does not exist|\[code: 10007\]' "$out" "$err"; then
      echo "$name has no deployment yet"
      exit 0
    fi
    seen=
    continue
  fi
  active="$got"
  if ! json_of "$NEWEST" "$@" versions list --name "$name" --json; then seen=; continue; fi
  if [ "$active" = "$got@100" ]; then
    echo "$name: the newest version is active ($got)"
    exit 0
  fi
  if [ "$seen" = "$active $got" ]; then
    echo "::error title=$name::The newest version of $name ($got) is not the active one ($active), so its secrets cannot be set. Nothing was changed. Run \"Deploy Tamma AI Lite\" (route=on), then run this deploy again."
    exit 1
  fi
  seen="$active $got"
done
echo "::warning title=$name::Cloudflare gave no clear answer about the versions of $name."
exit 3
