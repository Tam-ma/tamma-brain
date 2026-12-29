#!/usr/bin/env bash
# The name of a backup set: its folder under brain/ in the bucket (docs/BACKUPS.md).
#
#   backup-name.sh name <event> <attempt> <taken_at_ms> <run id>   prints the name
#   backup-name.sh check <name>                     has this the form of a name?
#   backup-name.sh get <name> <object> <file>       downloads one object
#   backup-name.sh free <name>                      is nothing there yet?
#
# The nightly run's first attempt gets <YYYY-MM-DD>-nightly. Every other run, a
# re-run of the nightly one too, gets <YYYY-MM-DDTHHMMZ>-<run id>-<attempt>, which
# no other run can get. Both start with the UTC time the dumps started. A plain
# <YYYY-MM-DD> is a set from before these names; no run gets it.
#
# "get" ends with 3 when the object is clearly not there, and with 1 when there is no
# clear answer. "get" and "free" need BUCKET and Cloudflare's credentials, "get" also
# WRANGLER.
set -euo pipefail
export LC_ALL=C

die() { echo "::error::$1" >&2; exit 1; }

name() {
  local number='^[1-9][0-9]*$'
  [[ "$2" =~ $number ]] || die "bad attempt number"
  [[ "$3" =~ ^[0-9]{13}$ ]] || die "bad backup time"
  [[ "$4" =~ $number ]] || die "bad run id"
  if [ "$1" = schedule ] && [ "$2" = 1 ]; then
    jq -nr --argjson ms "$3" '$ms / 1000 | floor | strftime("%Y-%m-%d-nightly")'
  else
    jq -nr --argjson ms "$3" --arg run "$4-$2" '$ms / 1000 | floor | strftime("%Y-%m-%dT%H%MZ-") + $run'
  fi
}

check() {
  local day='[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])' time='T([01][0-9]|2[0-3])[0-5][0-9]Z'
  [[ "$1" =~ ^$day(-nightly|$time-[1-9][0-9]*-[1-9][0-9]*)?$ ]] \
    || die "a backup's name is YYYY-MM-DD-nightly, YYYY-MM-DDTHHMMZ-<run id>-<attempt>, or an old YYYY-MM-DD"
}

# Reads Cloudflare's answer: is it one whole, clearly empty list? A field that is there
# twice, an error, a further page or anything unexpected is not.
clearly_empty() {
  python3 -I -c '
import json, sys

def once(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("a field is there twice")
    return fields

answer = json.loads(sys.stdin.read(), object_pairs_hook=once)
info = answer.get("result_info")
info = {} if info is None else info
sys.exit(not (
    answer["success"] is True
    and answer.get("errors") in (None, "", [])
    and answer["result"] == []
    and info.get("is_truncated", False) is False
    and info.get("cursor") in (None, "", [])
    and info.get("delimited") in (None, "", [])
))' 2>/dev/null
}

# Does Cloudflare's list say that no key begins with this? 0: yes. 1: no, or an odd
# answer. 2: no answer; it may help to ask again. The token and the account go in on
# standard input, never on the command line.
# https://developers.cloudflare.com/api/resources/r2/subresources/buckets/subresources/objects/methods/list/
nothing_at() {
  local answer code
  : "${BUCKET:?}" "${CLOUDFLARE_ACCOUNT_ID:?}" "${CLOUDFLARE_API_TOKEN:?}"
  answer="$(curl -q -s --max-time 20 -K - -G -H 'cf-r2-jurisdiction: eu' --data-urlencode "prefix=$1" \
    --data per_page=1000 -w '\n%{http_code}' <<EOF
url = "https://api.cloudflare.com/client/v4/accounts/$CLOUDFLARE_ACCOUNT_ID/r2/buckets/$BUCKET/objects"
header = "Authorization: Bearer $CLOUDFLARE_API_TOKEN"
EOF
)" || { echo "no list of $1" >&2; return 2; }
  code="${answer##*$'\n'}"
  if [ "$code" = 200 ] && clearly_empty <<<"${answer%$'\n'*}"; then return 0; fi
  echo "the list of $1 is not clearly empty (HTTP $code)" >&2
  case "$code" in 000 | 429 | 5??) return 2 ;; *) return 1 ;; esac
}

get() {
  local out
  check "$1"
  : "${BUCKET:?}" "${WRANGLER:?}"
  # shellcheck disable=SC2086 # WRANGLER is a command with its arguments
  if out="$($WRANGLER r2 object get "$BUCKET/brain/$1/$2" --file "$3" --jurisdiction eu --remote </dev/null 2>&1)"; then
    return 0
  fi
  rm -f -- "$3"
  if nothing_at "brain/$1/$2"; then return 3; fi
  tail -n 3 <<<"$out" >&2
  return 1
}

free() {
  local try rc
  check "$1"
  for try in 1 2 3; do
    [ "$try" = 1 ] || sleep 5
    rc=0; nothing_at "brain/$1/" || rc=$?
    [ "$rc" = 2 ] || break
  done
  [ "$rc" = 0 ] || die "brain/$1 is not clearly empty; nothing was uploaded. Start a new backup by hand."
}

case "${1:-}/$#" in
  name/5 | check/2 | get/4 | free/2) "$@" ;;
  *) die "usage: backup-name.sh name|check|get|free ... (see the top of this file)" ;;
esac
