#!/usr/bin/env bash
# Every public image of the production compose file is pinned by digest, one digest
# per image, and the check of a move's backup uses the same PostgreSQL.
#
#   test-image-pins.sh [<compose file> <check-move-backup.sh>]
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

check() {
  local images image bad=0 pg
  images="$(sed -nE 's/^[[:space:]]*image:[[:space:]]*([^[:space:]#]+).*/\1/p' "$1" | tr -d "\"'")"
  [ -n "$images" ] || { echo "no image found in $1"; return 1; }
  while IFS= read -r image; do
    # Our own images: the deploy sets their tag.
    # shellcheck disable=SC2016 # the text as the file has it
    if [[ "$image" == '${TAMMA_'* ]]; then continue; fi
    if [[ ! "$image" =~ ^[a-z0-9./-]+:[A-Za-z0-9._-]+@sha256:[0-9a-f]{64}$ ]]; then
      echo "not pinned by digest: $image"; bad=1
    fi
  done <<<"$images"
  if [ "$(sort -u <<<"$images" | sed -E 's/[:@].*//' | grep -v '^\$' | sort | uniq -d)" != "" ]; then
    echo "two versions of one image"; bad=1
  fi
  pg="$(grep -E '^postgres:' <<<"$images" | head -n1 || true)"
  if [ -z "$pg" ] || ! grep -qF " $pg)" "$2"; then echo "the check of a backup uses another PostgreSQL"; bad=1; fi
  return "$bad"
}

if [ "$#" -eq 2 ]; then check "$1" "$2"; exit; fi

compose="$root/deploy/docker-compose.cells.yml" backup="$root/deploy/hetzner/check-move-backup.sh"
check "$compose" "$backup" || { echo "FAIL: image pins"; exit 1; }

# The check notices each of these.
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
refused() {
  if check "$work/compose.yml" "$work/backup.sh" >"$work/out"; then echo "FAIL: not noticed: $1"; exit 1; fi
  grep -qF "$2" "$work/out" || { echo "FAIL: $1: $(cat "$work/out")"; exit 1; }
}
cp "$backup" "$work/backup.sh"
sed -E 's/(haproxy:[^@]+)@.*/\1/' "$compose" > "$work/compose.yml"
refused "a tag without a digest" "not pinned by digest: haproxy"
awk '/image: redis:/ && !n++ { sub(/@sha256:./, "@sha256:0") } { print }' "$compose" > "$work/compose.yml"
refused "two builds of one image" "two versions of one image"
cp "$compose" "$work/compose.yml"
sed -E 's/(postgres:[^@]+)@[^)]*/\1/' "$backup" > "$work/backup.sh"
refused "another PostgreSQL for the backup" "the check of a backup uses another PostgreSQL"
echo "image pins: ok"
