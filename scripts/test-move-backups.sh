#!/usr/bin/env bash
# Tests deploy/hetzner/move-backups.sh and check-move-backup.sh with real age.
#   test-move-backups.sh [--postgres]
# With --postgres (CI): a real dump goes through encrypt, decrypt, compare, restore.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
script="$root/deploy/hetzner/move-backups.sh"
check="$root/deploy/hetzner/check-move-backup.sh"
wf="$root/.github/workflows/move-backups.yml"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
t="$(mktemp -d)"
pg="move-backups-test-$$"
trap 'docker rm -f "$pg" >/dev/null 2>&1 || true; rm -rf -- "${t:?}"' EXIT
mkdir -p "$t/bin"
# macOS has no flock; the lock itself is tested in CI only.
if ! command -v flock >/dev/null 2>&1; then printf '#!/bin/sh\nexit 0\n' > "$t/bin/flock"; chmod +x "$t/bin/flock"; fi
export PATH="$t/bin:$PATH" LOCK_WAIT=1
sha() { sha256sum "$1" | cut -d' ' -f1; }
age-keygen -o "$t/k1" 2>/dev/null; r1="$(age-keygen -y "$t/k1")"
age-keygen -o "$t/k2" 2>/dev/null; r2="$(age-keygen -y "$t/k2")"

a=elsa-desktop-20260101T000000Z.pgdump.gz b=elsa-saas-20260101T000000Z.pgdump.gz
n=0
fresh() { # a new state folder with one backup per pool; desktop's hash is recorded
  n=$((n + 1)); s="$t/state$n"; export TAMMA_STATE_DIR="$s"
  mkdir "$s"
  echo "desktop data" | gzip > "$s/$a"; echo "saas data" | gzip > "$s/$b"
  printf 'BACKUP_FILE=%s\nBACKUP_SHA256=%s\n' "$s/$a" "$(sha "$s/$a")" > "$s/done-desktop.env"
}
refused() { # refused <what> <words in the message> <command...>; both originals must stay
  local what="$1" why="$2"; shift 2
  if "$@" >"$t/out" 2>&1; then fail "$what: not refused"; fi
  grep -q -- "$why" "$t/out" || fail "$what: refused for another reason: $(cat "$t/out")"
  if [ ! -e "$s/$a" ] || [ ! -e "$s/$b" ]; then fail "$what: an original is gone"; fi
}
run() { "$BASH" "$script" "$@"; }

fresh
run list > "$t/out"
[ "$(grep -c '^ENTRY ' "$t/out")" = 2 ] || fail "list shows both backups"
[ ! -e "$s/$a.age" ] || fail "list changed something"

run encrypt "$r1" "$r2" > "$t/files"
grep -q "^FILE $a .* yes\$" "$t/files" || fail "the recorded hash was not compared"
grep -q "^FILE $b .* no\$" "$t/files" || fail "a backup without a record is marked so"
for f in "$a" "$b"; do
  for k in k1 k2; do age -d -i "$t/$k" "$s/$f.age" | cmp -s - "$s/$f" || fail "$f does not open with $k"; done
done
if compgen -G "$s/*.partial" >/dev/null; then fail "a partial file is left"; fi

ca="$a:$(sha "$s/$a"):$(sha "$s/$a.age")" cb="$b:$(sha "$s/$b"):$(sha "$s/$b.age")"
zero="$(printf '0%.0s' $(seq 64))"
refused "another encrypted copy" "age is not the file" run remove "$ca" "$b:$(sha "$s/$b"):$zero"
refused "another original" "is not the file" run remove "$ca" "$b:$zero:$(sha "$s/$b.age")"
refused "no name" "nothing named" run remove
refused "a path" "bad argument" run remove "../$ca"
: > "$s/move-saas.env"
refused "remove in an unfinished move" "unfinished" run remove "$ca" "$cb"
refused "encrypt in an unfinished move" "unfinished" run encrypt "$r1"
mv "$s/move-saas.env" "$t/moved"
if [ ! -e "$t/bin/flock" ]; then
  exec 8>"$s/deploy.lock"; flock 8
  refused "remove during a deploy" "still running" run remove "$ca" "$cb" 8>&-
  exec 8>&-
fi
mv "$s/$b.age" "$t/enc"; refused "no encrypted copy" "is missing" run remove "$ca" "$cb"; mv "$t/enc" "$s/$b.age"
run remove "$ca" "$cb" > "$t/out" || fail "checked originals were not removed"
if [ -e "$s/$a" ] || [ -e "$s/$b" ] || [ ! -e "$s/$a.age" ] || [ ! -e "$s/$b.age" ]; then fail "remove left the wrong files"; fi

fresh; refused "no recipient" "no recipient" run encrypt
refused "a bad recipient" "bad recipient" run encrypt 'age1x; true'
refused "an unknown action" "usage" run delete
echo damaged > "$s/$b"; refused "a damaged backup" "damaged" run encrypt "$r1"
fresh; echo other | gzip > "$s/$a"; refused "not the recorded file" "recorded" run encrypt "$r1"
fresh; mv "$s/$b" "$t/real"; ln -s "$t/real" "$s/$b"; refused "a link" "unexpected entry" run encrypt "$r1"

# The workflow: removal comes last, needs the recovery key, and runs on main only.
grep -q "if: github.ref == 'refs/heads/main'" "$wf" || fail "the workflow runs outside main"
order="$(sed -nE 's/^ *- name: (Removal needs|Decrypt, compare|Remove the checked).*/\1/p' "$wf" | cut -d' ' -f1 | tr '\n' ' ')"
[ "$order" = "Removal Decrypt, Remove " ] || fail "workflow order is: $order"
[ "$(sed -n 's/^  AGE_RECIPIENT: //p' "$wf")" = "$(sed -n 's/^  AGE_RECIPIENT: //p' "$root/.github/workflows/backup.yml")" ] || fail "not the nightly backup's key"

if [ "${1:-}" = "--postgres" ]; then
  docker run -d --name "$pg" --network none -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa postgres:16-alpine >/dev/null
  for _ in $(seq 1 90); do
    logs="$(docker logs "$pg" 2>&1)"
    if grep -q 'PostgreSQL init process complete' <<<"$logs" && docker exec "$pg" pg_isready -U elsa -d elsa -q; then break; fi
    sleep 1
  done
  docker exec "$pg" psql -q -U elsa -d elsa -v ON_ERROR_STOP=1 -c \
    'create schema "Elsa"; create table "Elsa"."Runs" ("Id" int primary key, "Data" text); insert into "Elsa"."Runs" select g, md5(g::text) from generate_series(1, 1234) g; create table "Elsa"."DATA other" (x int)'
  docker exec "$pg" pg_dump -U elsa -d elsa -Fc -Z0 | gzip -6 > "$t/dump.gz"
  fresh; cp "$t/dump.gz" "$s/$b"
  run encrypt "$r1" >/dev/null
  good="$(sha "$s/$b")"
  out="$("$BASH" "$check" "$s/$b.age" "$t/k1" "$good")" || fail "a good backup did not pass"
  [ "$out" = "CHECKED tables=2 rows=1234" ] || fail "counted: $out"
  if "$BASH" "$check" "$s/$b.age" "$t/k1" "$(sha "$s/$a")" >/dev/null 2>&1; then fail "a copy of something else passed"; fi
  if "$BASH" "$check" "$s/$b.age" "$t/k2" "$good" >/dev/null 2>&1; then fail "the wrong key passed"; fi
  if "$BASH" "$check" "$s/$a.age" "$t/k1" "$(sha "$s/$a")" >/dev/null 2>&1; then fail "a file that is no database passed"; fi
fi

[ "$failures" = 0 ] || { echo "$failures failed"; exit 1; }
echo "move backups: all checks passed"
