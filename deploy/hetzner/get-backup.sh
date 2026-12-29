#!/usr/bin/env bash
# Downloads one nightly backup (docs/BACKUPS.md) and checks each file against the
# SHA-256 in its manifest.json. A repeated backup on the same day can be half
# uploaded, so it starts again up to three times, and never takes another day.
#
#   get-backup.sh <YYYY-MM-DD> <folder> <log file>
#
# Needs BUCKET, WRANGLER, and Cloudflare's credentials in the environment. The
# output of wrangler goes to the log file only. What this prints has no numbers.
set -euo pipefail

day="${1:?}" dir="${2:?}" log="${3:?}"
: "${BUCKET:?}" "${WRANGLER:?}"
[[ "$day" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || { echo "::error::date must be YYYY-MM-DD"; exit 1; }
mkdir -p "$dir"

get() {
  # shellcheck disable=SC2086 # WRANGLER is a command with its arguments
  $WRANGLER r2 object get "$BUCKET/brain/$day/$1" --file "$dir/$1" --jurisdiction eu --remote \
    </dev/null >"$log" 2>&1
}

attempt() {
  local obj want
  rm -f "$dir/manifest.json"
  get manifest.json || { echo "::warning::the manifest could not be downloaded"; return 1; }
  jq -e '.taken_at_ms | type == "number" and . >= 1e12 and . < 1e13' "$dir/manifest.json" >/dev/null 2>&1 \
    || { echo "::warning::the manifest has no valid time"; return 1; }
  for obj in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age; do
    rm -f "$dir/$obj"
    want="$(jq -er --arg n "$obj" '.objects[] | select(.name == $n) | .sha256' "$dir/manifest.json" 2>/dev/null || true)"
    [[ "$want" =~ ^[0-9a-f]{64}$ ]] || { echo "::warning::the manifest has no hash for a file"; return 1; }
    get "$obj" || { echo "::warning::a file could not be downloaded"; return 1; }
    [ "$(sha256sum "$dir/$obj" | cut -d' ' -f1)" = "$want" ] \
      || { echo "::warning::a file does not match the manifest"; return 1; }
  done
}

for try in 1 2 3; do
  if attempt; then exit 0; fi
  [ "$try" = 3 ] || sleep "${GET_BACKUP_WAIT:-15}"
done
echo "::error::the backup could not be downloaded and checked"
exit 1
