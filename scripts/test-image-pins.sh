#!/usr/bin/env bash
# Every public image of the production compose file is pinned by digest, one digest
# per image, and the check of a move's backup uses the PostgreSQL of both databases.
# Reads the services as Docker Compose does, with every profile, and the image of the check as docker gets it.
# Needs no daemon.
#
#   test-image-pins.sh [<compose file> <check-move-backup.sh>]
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

tag='[A-Za-z0-9._-]+'
pinned="[a-z0-9./-]+:$tag@sha256:[0-9a-f]{64}"
# Our own images may come from a setting, and without it they are still ours.
brain="\\$\{TAMMA_BRAIN_IMAGE:-(ghcr\.io/tam-ma/tamma-brain:$tag)\}"
cells="\\$\{TAMMA_ELSA_(DESKTOP|SAAS)_IMAGE:-\\$\{TAMMA_ELSA_SERVER_IMAGE:-(ghcr\.io/tam-ma/tamma-elsa:$tag)\}\}"
studio="\\$\{TAMMA_STUDIO_IMAGE:-(ghcr\.io/tam-ma/tamma-studio:$tag)\}"

# services <compose file>: "<service> <image>" for each, with no image setting set and a
# made-up value for each setting that must be there.
services() {
  local name settings=()
  while read -r name; do settings+=("$name=0"); done \
    < <(grep -oE '\$\{[A-Z0-9_]+:?\?' "$1" | grep -oE '[A-Z0-9_]+' | sort -u)
  env -i PATH="$PATH" HOME="$HOME" ${settings[@]+"${settings[@]}"} \
    docker compose -f "$1" --env-file /dev/null --profile '*' config --format json \
    | jq -r '.services | to_entries[] | "\(.key) \(.value.image // "none")"'
}

# images_run <check-move-backup.sh>: the image of each container that the script starts, one on a line. The script runs to
# its end here, with stand-ins for docker and age. The one for `docker run` knows the options that are in use there, and
# after them only the image may follow, no command for the container.
images_run() {
  local dir rc=0
  dir="$(mktemp -d)"
  mkdir "$dir/bin"
  cat > "$dir/bin/docker" <<'STUB'
#!/usr/bin/env bash
case "$1 $*" in
  "run "*)
    shift
    while [[ "${1:-}" == -* ]]; do
      case "$1" in
        -d) shift ;;
        --network|-e) shift 2 ;;
        *) echo "an option this test doesn't know: $1" >&2; exit 2 ;;
      esac
    done
    [ "$#" -eq 1 ] || { echo "not exactly one image after the options: $*" >&2; exit 2; }
    printf '%s\n' "$1" >> "$RUN_LOG"; echo made-up ;;
  "logs "*) echo "PostgreSQL init process complete" ;;
  "exec "*"pg_restore -l"*) echo "1; 2 3 TABLE Elsa made-up" ;;
  "exec "*"count(distinct"*) echo 3 ;;
  "exec "*"select count"*) echo "1|1" ;;
  "exec "*pg_isready* | "exec "*pg_restore* | "rm "*) ;;
  *) echo "unexpected: docker $*" >&2; exit 2 ;;
esac
STUB
  # shellcheck disable=SC2016 # the stand-in's own text
  printf '#!/usr/bin/env bash\nout=""; while [ "$#" -gt 1 ]; do if [ "$1" = -o ]; then out="$2"; fi; shift; done\ncp "$1" "$out"\n' > "$dir/bin/age"
  # shellcheck disable=SC2016 # the stand-in's own text
  printf '#!/usr/bin/env bash\necho "made-up  $1"\n' > "$dir/bin/sha256sum"
  chmod +x "$dir/bin/docker" "$dir/bin/age" "$dir/bin/sha256sum"
  echo dump | gzip > "$dir/copy"
  : > "$dir/run"
  env -i PATH="$dir/bin:$PATH" TMPDIR="$dir" RUN_LOG="$dir/run" bash "$1" "$dir/copy" key made-up >"$dir/out" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ]; then cat "$dir/run"; else cat "$dir/out" >&2; fi
  rm -rf -- "${dir:?}"
  return "$rc"
}

check() {
  local services lines other names service image bad=0 pg run db
  # Each image stands on a line of its own, written out in full: a pinned public one, or
  # one of our own. So no other setting, and no other way to write it, can change one.
  lines="$(grep -vE '^[[:space:]]*#' "$1" | grep -iE "image[\"']?[[:space:]]*:" || true)"
  other="$(grep -vE "^ +image: ($pinned|$brain|$cells|$studio)$" <<<"$lines" || true)"
  if [ -n "$other" ]; then echo "neither pinned by digest nor our own: $other"; bad=1; fi
  names="$(sed -E "s#^ *image: ##; s#^($brain|$cells|$studio)\$#\2\4\5#" <<<"$lines")"
  services="$(services "$1")" || { echo "unreadable: $1"; return 1; }
  [ -n "$services" ] || { echo "no service found in $1"; return 1; }
  while read -r service image; do
    grep -qxF -- "$image" <<<"$names" || { echo "not from a line of its own: $service $image"; bad=1; }
  done <<<"$services"
  if [ "$(grep -E "^$pinned$" <<<"$names" | sort -u | sed -E 's/@.*//; s/:[^:]*$//; s#^(index\.)?docker\.io/##; s#^library/##' | sort | uniq -d)" != "" ]; then
    echo "two versions of one image"; bad=1
  fi
  pg="$(grep -vE '^[[:space:]]*#' "$2" | grep -oE "[a-z0-9./-]*postgres[:@][^ )\"']+" || true)"
  if [ "$(grep -c . <<<"$pg")" -ne 1 ]; then echo "the check of a backup needs exactly one PostgreSQL, not: $pg"; bad=1; fi
  run="$(images_run "$2" 2>&1)" || { echo "the check of a backup does not run to its end with stand-ins: $run"; return 1; }
  for db in elsa-desktop-db elsa-saas-db; do
    if [ -z "$run" ] || [ "$(sort -u <<<"$run" | wc -l)" -ne 1 ] || ! grep -qxF "$db $(head -n1 <<<"$run")" <<<"$services"; then
      echo "the check of a backup uses another PostgreSQL than $db"; bad=1
    fi
  done
  # And it stands in the command itself, so no setting can put another one in its place.
  if ! sed -e ':a' -e '/\\$/N; s/\\\n//; ta' "$2" | grep -E '^c="\$\(docker run ' | grep -qF " $(head -n1 <<<"$run"))\""; then
    echo "the check of a backup does not name its PostgreSQL in the command itself"; bad=1
  fi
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
refused "a tag without a digest" "nor our own:   image: haproxy:"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/image: (cloudflare[^@]+)@.*/image: ${TAMMA_TUNNEL_IMAGE:-\1}/' "$file" > "$work/compose.yml"
refused "a public image behind a setting" "nor our own:     image: \${TAMMA_TUNNEL_IMAGE:-"
sed 's#ghcr.io/tam-ma/tamma-studio#ghcr.io/other/tamma-studio#' "$file" > "$work/compose.yml"
refused "our own setting with another image behind it" "nor our own:     image: \${TAMMA_STUDIO_IMAGE:-ghcr.io/other/"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/(image: redis:[^@]+)(@.*)/\1${PIN_REDIS:+\2}/' "$file" > "$work/compose.yml"
refused "a digest that a setting turns on" "nor our own:     image: redis:"
# shellcheck disable=SC2016 # the text as the file has it
awk '/^    image: redis:/ && !n++ { ref = $2; print "    image: >-"; print "      ${REDIS_IMAGE:-" ref "}"; next } { print }' \
  "$file" > "$work/compose.yml"
refused "a setting on the next line" "nor our own:     image: >-"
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
cp "$file" "$work/compose.yml"
awk '/^c="/ { print "docker run -d docker.io/library/postgres:17-alpine" } { print }' "$backup" > "$work/backup.sh"
refused "a second PostgreSQL for the backup" "the check of a backup needs exactly one PostgreSQL"
sed '/postgres:/s/^/# /' "$backup" > "$work/backup.sh"
refused "only a commented-out PostgreSQL for the backup" "the check of a backup needs exactly one PostgreSQL"
# The image is what docker is told to run, not what a comment beside it says.
sed -E 's/ (postgres:[^ )]+)\)"$/ postgres)" # \1/' "$backup" > "$work/backup.sh"
refused "a pinned PostgreSQL only in a comment beside the command" "the check of a backup uses another PostgreSQL"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/ (postgres:[^ )]+)\)"$/ "${PG_IMAGE:-postgres}")" # \1/' "$backup" > "$work/backup.sh"
refused "a PostgreSQL behind a setting" "the check of a backup uses another PostgreSQL"
# What follows the image is given to the container, and says nothing about the image.
sed -E 's/ (postgres:[^ )]+)\)"$/ postgres echo \1)"/' "$backup" > "$work/backup.sh"
refused "a pinned PostgreSQL only behind the image" "not exactly one image after the options: postgres echo postgres:"
# shellcheck disable=SC2016 # the text as the file has it
sed -E 's/ (postgres:[^ )]+)\)"$/ "${PG_IMAGE:-\1}")"/' "$backup" > "$work/backup.sh"
refused "a pinned PostgreSQL that a setting can replace" "the check of a backup does not name its PostgreSQL in the command itself"
# shellcheck disable=SC2016 # the text as the file has it
awk '/^c="/ { print "pinned=" ref } { sub(/postgres:[^ )]+/, "\"${PG_IMAGE:-$pinned}\""); print }' \
  ref="$(grep -oE 'postgres:[^ )]+' "$backup")" "$backup" > "$work/backup.sh"
refused "a setting beside a pinned PostgreSQL in a variable" "the check of a backup does not name its PostgreSQL in the command itself"
sed -E 's/docker run -d /docker run -d --platform linux\/amd64 /' "$backup" > "$work/backup.sh"
refused "an option that this test doesn't know" "an option this test doesn't know: --platform"
# A command that is commented out doesn't count.
awk '/^c="/ { print "# docker run -d postgres:15-alpine" } { print }' "$backup" > "$work/backup.sh"
if cmp -s "$backup" "$work/backup.sh" || ! check "$work/compose.yml" "$work/backup.sh" >"$work/out"; then
  echo "FAIL: a commented-out PostgreSQL counts: $(cat "$work/out")"; exit 1
fi
echo "image pins: ok"
