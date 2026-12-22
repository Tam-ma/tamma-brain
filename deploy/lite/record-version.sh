#!/usr/bin/env bash
# Prints the Worker version a failed deploy may go back to: the one serving
# all traffic now, read with the wrangler command line given after --:
#
#   record-version.sh        -- $WRANGLER     the router: "<version>"
#   record-version.sh --lite -- $WRANGLER     Lite: "<version>\t<admin fp>"
#
# It runs `deployments status --json`, then (Lite) `versions view <id>
# --json`. A Lite version is taken only if it is clean: exactly one plain
# SEAT_PUBKEYS var, and no key in it is a contract key (`contract-<run>`, a
# run that died before dropping it). <admin fp> is its ADMIN_HASH_FP var
# (empty when it has none; rollback.sh then never puts its admin hash back).
#
# Prints nothing (exit 0) when there is nothing safe to go back to: the
# Worker does not exist or was never deployed (a first deploy), traffic is
# split, or the Lite version is not clean (said on stderr). Any other
# failure exits 1: a deploy that could not record what it replaces does not
# start.
set -uo pipefail
lite=0
if [ "${1:-}" = "--lite" ]; then lite=1; shift; fi
[ "${1:-}" = "--" ] && [ $# -ge 2 ] || { echo "usage: record-version.sh [--lite] -- WRANGLER..." >&2; exit 2; }
shift

out="$(mktemp)"; err="$(mktemp)"
trap 'rm -f "$out" "$err"' EXIT
# json_of ARGS...: the command's JSON (from the first "{" line) in $json.
json_of() {
  "$@" </dev/null >"$out" 2>"$err" || return 1
  json="$(sed -n '/^{/,$p' "$out")"
}
fail() { echo "$1" >&2; sed 's/^/  /' "$err" "$out" | tail -20 >&2; exit 1; }

if ! json_of "$@" deployments status --json; then
  if grep -qiE 'has no deployments|does not exist|\[code: 10007\]' "$out" "$err"; then
    echo "no deployment yet" >&2
    exit 0
  fi
  fail "deployment status failed"
fi
jq -e 'has("versions")' <<<"$json" >/dev/null 2>&1 || fail "deployment status is not JSON"
v="$(jq -r 'if (.versions | length) == 1 and .versions[0].percentage == 100
            then .versions[0].version_id else "" end' <<<"$json")"
if [ -z "$v" ]; then
  echo "traffic is split: $(jq -c '[.versions[]? | "\(.version_id)@\(.percentage)%"]' <<<"$json")" >&2
  exit 0
fi
[[ "$v" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] || fail "not a version id: $v"
if [ "$lite" = 0 ]; then echo "$v"; exit 0; fi

json_of "$@" versions view "$v" --json || fail "versions view $v failed"
jq -e '.resources.bindings | type == "array"' <<<"$json" >/dev/null 2>&1 || fail "versions view $v is not JSON"
keys="$(jq -r '[.resources.bindings[] | select(.name == "SEAT_PUBKEYS")]
               | if length == 1 and .[0].type == "plain_text" and (.[0].text | type == "string")
                 then .[0].text else "" end' <<<"$json")"
if [ -z "$keys" ]; then
  echo "$v has no single plain SEAT_PUBKEYS var: not a known clean version" >&2
  exit 0
fi
dirty="$(tr ',' '\n' <<<"$keys" | sed 's/[[:space:]]//g; s/:.*//' | grep -E '^contract-' | paste -sd' ' -)"
if [ -n "$dirty" ]; then
  echo "$v still trusts the contract key(s) $dirty: not a version to go back to" >&2
  exit 0
fi
fp="$(jq -r '[.resources.bindings[] | select(.name == "ADMIN_HASH_FP" and .type == "plain_text") | .text][0] // ""' <<<"$json")"
[[ "$fp" =~ ^[0-9a-f]{16}$ ]] || fp=""
printf '%s\t%s\n' "$v" "$fp"
