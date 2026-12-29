#!/usr/bin/env bash
# Every public image of the production compose file is pinned by digest, one digest
# per image, and the check of a move's backup uses the PostgreSQL of both databases.
# Reads the services as Docker Compose does, with every profile. Needs no daemon.
#
#   test-image-pins.sh [<compose file> <check-move-backup.sh>]
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Our own images: the deploy sets their tag. Any other setting in an image name is refused.
# shellcheck disable=SC2016 # the text as the file has it
own=(
  '${TAMMA_BRAIN_IMAGE:-ghcr.io/tam-ma/tamma-brain:latest}'
  '${TAMMA_ELSA_DESKTOP_IMAGE:-${TAMMA_ELSA_SERVER_IMAGE:-ghcr.io/tam-ma/tamma-elsa:sha-65fa001}}'
  '${TAMMA_ELSA_SAAS_IMAGE:-${TAMMA_ELSA_SERVER_IMAGE:-ghcr.io/tam-ma/tamma-elsa:sha-65fa001}}'
  '${TAMMA_STUDIO_IMAGE:-ghcr.io/tam-ma/tamma-studio:main}'
)

check() {
  local services service image mine public="" bad=0 pg db
  services="$(docker compose -f "$1" --profile '*' config --no-interpolate --format json \
    | jq -r '.services | to_entries[] | "\(.key) \(.value.image // "none")"')" \
    || { echo "unreadable: $1"; return 1; }
  [ -n "$services" ] || { echo "no service found in $1"; return 1; }
  while read -r service image; do
    for mine in "${own[@]}"; do if [ "$image" = "$mine" ]; then continue 2; fi; done
    if [[ ! "$image" =~ ^[a-z0-9./-]+:[A-Za-z0-9._-]+@sha256:[0-9a-f]{64}$ ]]; then
      echo "not pinned by digest: $service $image"; bad=1; continue
    fi
    image="${image#docker.io/}"; public+="${image#library/}"$'\n'
  done <<<"$services"
  if [ -n "$(sort -u <<<"$public" | sed -E 's/[:@].*//' | uniq -d)" ]; then echo "two versions of one image"; bad=1; fi
  pg="$(sed -nE 's/.* (postgres:[^ )]+)\)"$/\1/p' "$2")"
  for db in elsa-desktop-db elsa-saas-db; do
    if [ -z "$pg" ] || ! grep -qxF "$db $pg" <<<"$services"; then
      echo "the check of a backup uses another PostgreSQL than $db"; bad=1
    fi
  done
  return "$bad"
}

if [ "$#" -eq 2 ]; then check "$1" "$2"; exit; fi

compose="$root/deploy/docker-compose.cells.yml" backup="$root/deploy/hetzner/check-move-backup.sh"
check "$compose" "$backup" || { echo "FAIL: image pins"; exit 1; }

# The check notices each of these.
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
refused() {
  if ! cmp -s "$compose" "$work/compose.yml" || ! cmp -s "$backup" "$work/backup.sh"; then :
  else echo "FAIL: nothing was changed for: $1"; exit 1; fi
  if check "$work/compose.yml" "$work/backup.sh" >"$work/out"; then echo "FAIL: not noticed: $1"; exit 1; fi
  grep -qF "$2" "$work/out" || { echo "FAIL: $1: $(cat "$work/out")"; exit 1; }
}
# other_build <image>: the last <image> gets another digest, whatever its digest is now.
other_build() {
  awk -v image="image: $1:" '
    { line[NR] = $0; if (index($0, image)) last = NR }
    END { for (i = 1; i <= NR; i++) {
      if (i == last) {
        at = index(line[i], "@sha256:") + 8
        line[i] = substr(line[i], 1, at - 1) (substr(line[i], at, 1) == "0" ? "1" : "0") substr(line[i], at + 1)
      }
      print line[i] } }' "$compose" > "$work/compose.yml"
}
cp "$backup" "$work/backup.sh"
sed -E 's/(haproxy:[^@]+)@.*/\1/' "$compose" > "$work/compose.yml"
refused "a tag without a digest" "not pinned by digest: flow-store-desktop haproxy"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/image: (cloudflare[^@]+)@.*/image: ${TAMMA_TUNNEL_IMAGE:-\1}/' "$compose" > "$work/compose.yml"
refused "a public image behind a setting" "not pinned by digest: cloudflared "
other_build redis
refused "two builds of one image" "two versions of one image"
other_build postgres
refused "one database with another build" "the check of a backup uses another PostgreSQL than elsa-"
sed 's#image: postgres:#image: docker.io/library/postgres:#' "$work/compose.yml" > "$work/long.yml"
mv "$work/long.yml" "$work/compose.yml"
refused "two builds under the long name" "two versions of one image"
cp "$compose" "$work/compose.yml"
sed -E 's/(postgres:[^@]+)@[^)]*/\1/' "$backup" > "$work/backup.sh"
refused "another PostgreSQL for the backup" "the check of a backup uses another PostgreSQL"
echo "image pins: ok"
