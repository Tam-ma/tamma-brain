#!/usr/bin/env bash
# The name of a backup set: its folder under brain/ in the bucket (docs/BACKUPS.md).
#
#   backup-name.sh name <event> <attempt> <taken_at_ms>   prints the name
#   backup-name.sh check <name>                           is this the form of a name?
#   backup-name.sh free <name>                            is there no such set yet?
#
# The nightly run's first attempt gets <YYYY-MM-DD>; every other run, a re-run
# of the nightly one too, gets <YYYY-MM-DDTHHMMZ>. Both are the UTC time the
# dumps started. "free" needs BUCKET, WRANGLER and Cloudflare's credentials.
set -euo pipefail
export LC_ALL=C

die() { echo "::error::$1"; exit 1; }

name() {
  local format=%Y-%m-%dT%H%MZ
  [[ "${2:-}" =~ ^[1-9][0-9]*$ ]] || die "bad attempt number" >&2
  [[ "${3:-}" =~ ^[0-9]{13}$ ]] || die "bad backup time" >&2
  if [ "$1" = schedule ] && [ "$2" = 1 ]; then format=%Y-%m-%d; fi
  jq -nr --argjson ms "$3" --arg f "$format" '$ms / 1000 | floor | strftime($f)'
}

check() {
  local day='[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])' time='T([01][0-9]|2[0-3])[0-5][0-9]Z'
  [[ "$1" =~ ^$day($time)?$ ]] || die "a backup's name is YYYY-MM-DD or YYYY-MM-DDTHHMMZ"
}

free() {
  local tmp
  check "$1"
  : "${BUCKET:?}" "${WRANGLER:?}"
  tmp="$(mktemp -d)"
  # shellcheck disable=SC2064 # the folder of now
  trap "rm -rf -- '$tmp'" EXIT
  # shellcheck disable=SC2086 # WRANGLER is a command with its arguments
  if $WRANGLER r2 object get "$BUCKET/brain/$1/manifest.json" --file "$tmp/manifest.json" \
      --jurisdiction eu --remote </dev/null >"$tmp/log" 2>&1; then
    die "brain/$1 already has a manifest; nothing was uploaded. Start a new backup by hand."
  fi
  # wrangler's words for "404", and for nothing else. Any other answer is not a yes.
  grep -qF 'The specified key does not exist.' "$tmp/log" \
    || die "brain/$1 could not be checked; nothing was uploaded. Start a new backup by hand."
}

case "${1:-}" in
  name) name "${2:-}" "${3:-}" "${4:-}" ;;
  check) check "${2:-}" ;;
  free) free "${2:-}" ;;
  *) die "usage: backup-name.sh name|check|free ..." ;;
esac
