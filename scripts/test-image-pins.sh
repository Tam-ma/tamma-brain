#!/usr/bin/env bash
# Every public image of the production compose file is pinned by digest, one digest
# per image, and the check of a move's backup uses the PostgreSQL of both databases.
# Reads the services as Docker Compose does, with every profile. Needs no daemon.
#
#   test-image-pins.sh [<compose file> <check-move-backup.sh>]
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Our own images, by the setting that names each: they may come without a digest, and
# without the setting they are still ours. Any other setting in an image name is refused.
own=(TAMMA_BRAIN_IMAGE TAMMA_ELSA_DESKTOP_IMAGE TAMMA_ELSA_SAAS_IMAGE TAMMA_STUDIO_IMAGE)

# services <compose file> [unset]: "<service> <image>" for each. A setting in an image
# name reads as "setting/<its name>", or with "unset" as what the file has without it;
# settings that must be there get a made-up value.
services() {
  local name settings=()
  while read -r name; do settings+=("$name=0"); done \
    < <(grep -oE '\$\{[A-Z0-9_]+:?\?' "$1" | grep -oE '[A-Z0-9_]+' | sort -u)
  [ "${2:-}" = unset ] || while read -r name; do settings+=("$name=setting/$name"); done \
    < <(grep -E '^[[:space:]]*image:' "$1" | grep -oE '\$\{[A-Z0-9_]+' | grep -oE '[A-Z0-9_]+' | sort -u)
  env -i PATH="$PATH" HOME="$HOME" ${settings[@]+"${settings[@]}"} \
    docker compose -f "$1" --env-file /dev/null --profile '*' config --format json \
    | jq -r '.services | to_entries[] | "\(.key) \(.value.image // "none")"'
}

check() {
  local services fallback service image mine public="" bad=0 pg db
  services="$(services "$1")" || { echo "unreadable: $1"; return 1; }
  fallback="$(services "$1" unset)" || { echo "unreadable: $1"; return 1; }
  [ -n "$services" ] || { echo "no service found in $1"; return 1; }
  while read -r service image; do
    for mine in "${own[@]}"; do if [ "$image" = "setting/$mine" ]; then
      grep -qE "^$service ghcr\.io/tam-ma/tamma-(brain|elsa|studio):[A-Za-z0-9._-]+$" <<<"$fallback" \
        || { echo "not our own image without its setting: $service"; bad=1; }
      continue 2
    fi; done
    if [[ ! "$image" =~ ^[a-z0-9./-]+:[A-Za-z0-9._-]+@sha256:[0-9a-f]{64}$ ]]; then
      echo "not pinned by digest: $service $image"; bad=1; continue
    fi
    image="${image#index.}"; image="${image#docker.io/}"; public+="${image#library/}"$'\n'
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

file="$root/deploy/docker-compose.cells.yml" backup="$root/deploy/hetzner/check-move-backup.sh"
check "$file" "$backup" || { echo "FAIL: image pins"; exit 1; }

# The check notices each of these.
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
refused() {
  if ! cmp -s "$file" "$work/compose.yml" || ! cmp -s "$backup" "$work/backup.sh"; then :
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
      print line[i] } }' "$file" > "$work/compose.yml"
}
cp "$backup" "$work/backup.sh"
sed -E 's/(haproxy:[^@]+)@.*/\1/' "$file" > "$work/compose.yml"
refused "a tag without a digest" "not pinned by digest: flow-store-desktop haproxy"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/image: (cloudflare[^@]+)@.*/image: ${TAMMA_TUNNEL_IMAGE:-\1}/' "$file" > "$work/compose.yml"
refused "a public image behind a setting" "not pinned by digest: cloudflared "
sed 's#ghcr.io/tam-ma/tamma-studio#ghcr.io/other/tamma-studio#' "$file" > "$work/compose.yml"
refused "our own setting with another image behind it" "not our own image without its setting: studio-"
other_build redis
refused "two builds of one image" "two versions of one image"
other_build postgres
refused "one database with another build" "the check of a backup uses another PostgreSQL than elsa-"
other_build cloudflare/cloudflared
awk '/image: cloudflare/ && !n++ { sub(/image: /, "image: index.docker.io/") } { print }' "$work/compose.yml" > "$work/long.yml"
mv "$work/long.yml" "$work/compose.yml"
refused "two builds, one under its long name" "two versions of one image"
cp "$file" "$work/compose.yml"
sed -E 's/(postgres:[^@]+)@[^)]*/\1/' "$backup" > "$work/backup.sh"
refused "another PostgreSQL for the backup" "the check of a backup uses another PostgreSQL"
echo "image pins: ok"
