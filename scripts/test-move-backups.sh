#!/usr/bin/env bash
# Tests deploy/hetzner/move-backups.sh, move-backups-run.sh and check-move-backup.sh
# with real age.
#   test-move-backups.sh [--postgres]
# With --postgres (CI): real dumps go through the whole run, with ssh replaced by a
# local shell.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
script="$root/deploy/hetzner/move-backups.sh"
wf="$root/.github/workflows/move-backups.yml"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
t="$(mktemp -d)"
pg="move-backups-test-$$"
container=""
trap 'if [ -n "$container" ]; then docker rm -fv "$container" >/dev/null 2>&1 || true; fi; rm -rf -- "${t:?}"' EXIT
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
[ "$(grep -c '^BACKUP ' "$t/out")" = 2 ] || fail "list shows both backups"
if grep -qE '[0-9a-f]{64}' "$t/out"; then fail "list prints a hash"; fi
[ ! -e "$s/$a.age" ] || fail "list changed something"
chmod 700 "$s"; chmod 600 "$s/$a"; chmod 644 "$s/$b"
run list > "$t/out"
grep -q "^FOLDER owner $(id -un), mode 700\$" "$t/out" || fail "list shows who can open the folder"
grep -q "^BACKUP $a .*, owner $(id -un), mode 600\$" "$t/out" || fail "list shows who can read a backup"
grep -q "^BACKUP $b .*, owner $(id -un), mode 644\$" "$t/out" || fail "list shows a wider mode as it is"
# A stat that fails, for the folder or for one file, ends the list. With both kinds of stat.
mkdir "$t/stat"
for kind in gnu bsd; do
  for bad in . "$b"; do
    cat > "$t/stat/stat" <<STUB
#!/bin/sh
if [ "\$1" = --version ]; then [ $kind = gnu ]; exit; fi
if [ "\$1" = -f ] && [ $kind = gnu ]; then echo "a file system"; exit 1; fi
for last; do :; done
if [ "\$last" = "$bad" ]; then exit 1; fi
echo "owner x, mode 600"
STUB
    chmod +x "$t/stat/stat"
    if PATH="$t/stat:$PATH" run list > "$t/out" 2>&1; then fail "list goes on without owner and mode ($kind, $bad)"; fi
    if grep -qE "file system|^FOLDER \$|, \$" "$t/out"; then fail "list prints something else as owner and mode ($kind, $bad)"; fi
  done
done

run encrypt "$r1" "$r2" > "$t/files"
grep -q "^FILE $a .* yes\$" "$t/files" || fail "the recorded hash was not compared"
grep -q "^FILE $b .* no\$" "$t/files" || fail "a backup without a record is marked so"
for f in "$a" "$b"; do
  for k in k1 k2; do age -d -i "$t/$k" "$s/$f.age" | cmp -s - "$s/$f" || fail "$f does not open with $k"; done
done
if compgen -G "$s/.move-backup-encrypting.*" >/dev/null; then fail "a temporary file is left"; fi

run send "$a" | cmp -s - "$s/$a.age" || fail "send gives the encrypted copy"
refused "send of another file" "no such" run send ../done-desktop.env
ca="$a:$(sha "$s/$a"):$(sha "$s/$a.age")" cb="$b:$(sha "$s/$b"):$(sha "$s/$b.age")"
zero="$(printf '0%.0s' $(seq 64))"
refused "another encrypted copy" "age is not the file" run remove "$ca" "$b:$(sha "$s/$b"):$zero"
refused "another original" "is not the file" run remove "$ca" "$b:$zero:$(sha "$s/$b.age")"
refused "no name" "nothing named" run remove
refused "a path" "bad argument" run remove "../$ca"
: > "$s/move-saas.env"
refused "remove in an unfinished move" "unfinished" run remove "$ca" "$cb"
refused "encrypt in an unfinished move" "unfinished" run encrypt "$r1"
refused "expire in an unfinished move" "unfinished" run expire
mv "$s/move-saas.env" "$s/move-desktop.env"
refused "remove in the other pool's move" "unfinished" run remove "$ca" "$cb"
mv "$s/move-desktop.env" "$t/moved"
if [ ! -e "$t/bin/flock" ]; then
  exec 8>"$s/deploy.lock"; flock 8
  refused "remove during a deploy" "still running" run remove "$ca" "$cb" 8>&-
  refused "encrypt during a deploy" "still running" run encrypt "$r1" 8>&-
  exec 8>&-
fi
mv "$s/$b.age" "$t/enc"; refused "no encrypted copy" "is missing" run remove "$ca" "$cb"; mv "$t/enc" "$s/$b.age"
mv "$s/$b.age" "$t/enc"; age -r "$r1" -o "$s/$b.age" "$s/$b"
refused "a copy for one key" "one key only" run remove "$ca" "$b:$(sha "$s/$b"):$(sha "$s/$b.age")"
mv "$t/enc" "$s/$b.age"
run remove "$ca" "$cb" > "$t/out" || fail "checked originals were not removed"
if [ -e "$s/$a" ] || [ -e "$s/$b" ] || [ ! -e "$s/$a.age" ] || [ ! -e "$s/$b.age" ]; then fail "remove left the wrong files"; fi

fresh; refused "no recipient" "no recipient" run encrypt
refused "a bad recipient" "bad recipient" run encrypt 'age1x; true'
refused "an unknown action" "usage" run delete
echo damaged > "$s/$b"; refused "a damaged backup" "damaged" run encrypt "$r1"
fresh; echo other | gzip > "$s/$a"; refused "not the recorded file" "recorded" run encrypt "$r1"
fresh; echo "BACKUP_FILE=$s/$a" > "$s/done-desktop.env"; refused "half a record" "incomplete" run encrypt "$r1"
fresh; mv "$s/done-desktop.env" "$t/record"; ln -s "$t/none" "$s/done-desktop.env"; refused "a dead link as record" "not a file" run encrypt "$r1"
# A name in the way that is another name of an original must not be written through.
fresh; ln "$s/$b" "$s/$a.age"; before="$(sha "$s/$b")"
run encrypt "$r1" >/dev/null || fail "an old copy stops encrypting"
[ "$(sha "$s/$b")" = "$before" ] || fail "an original was written over"

# expire: by the dump's time, never an original.
fresh; touch -t 202601010000 "$s/$a"; run encrypt "$r1" >/dev/null
run expire > "$t/out"
if [ -e "$s/$a.age" ] || [ ! -e "$s/$b.age" ] || [ ! -e "$s/$a" ] || [ ! -e "$s/$b" ]; then fail "expire removed the wrong files"; fi

# A name with a line break must not lead to another file, and nothing goes before all is checked.
fresh; run encrypt "$r1" >/dev/null; touch -t 202601010000 "$s/$a.age"
odd="$s/$b"$'\n'"z.pgdump.gz.age"; echo x > "$odd"; touch -t 202601010000 "$odd"
refused "expire with a line break in a name" "unexpected entry" run expire
[ -e "$s/$a.age" ] || fail "expire removed a copy before everything was checked"
# Only this script's own temporary files go.
fresh; : > "$s/.encrypting.notes"; : > "$s/.move-backup-encrypting.notes"; : > "$s/.move-backup-encrypting.abcd1234"
run expire > "$t/out" || fail "expire failed"
if [ ! -e "$s/.encrypting.notes" ] || [ ! -e "$s/.move-backup-encrypting.notes" ]; then fail "expire removed a file it did not make"; fi
[ ! -e "$s/.move-backup-encrypting.abcd1234" ] || fail "a leftover temporary file stays"

# The lock file is opened without emptying it.
fresh; before="$(sha "$s/$a")"; ln "$s/$a" "$s/deploy.lock"; run expire >/dev/null || fail "expire failed"
[ "$(sha "$s/$a")" = "$before" ] || fail "taking the lock emptied a file"
fresh; ln -s "$s/$a" "$s/deploy.lock"; refused "a link as lock" "not a file" run encrypt "$r1"

fresh; refused "the same recipient twice" "same recipient" run encrypt "$r1" "$r1"
fresh; mkfifo "$s/$a.age"; refused "a pipe in the way" "is not a file" run encrypt "$r1"

# Too little space: nothing is written.
fresh; mkdir "$t/full"; printf '#!/bin/sh\necho head\necho "disk 9 9 524288 99%% /"\n' > "$t/full/df"; chmod +x "$t/full/df"
PATH="$t/full:$PATH" refused "a full disk" "not enough free space" run encrypt "$r1"
[ ! -e "$s/$a.age" ] || fail "a copy was written on a full disk"

# A copy for two keys is not replaced by one for a single key.
fresh; run encrypt "$r1" "$r2" >/dev/null; before="$(sha "$s/$a.age")"
refused "fewer keys than before" "more keys" run encrypt "$r1"
[ "$(sha "$s/$a.age")" = "$before" ] || fail "the copy for two keys was replaced"
# A relative state folder.
cd "$t"; TAMMA_STATE_DIR="${s##*/}" run remove "$a:$(sha "$s/$a"):$(sha "$s/$a.age")" >/dev/null || fail "remove failed"; cd "$root"
[ ! -e "$s/$a" ] || fail "remove with a relative folder left the original"

# A header check that breaks off must not count.
fresh; run encrypt "$r1" "$r2" >/dev/null
mkdir "$t/badsed"; printf '#!/bin/sh\nprintf "1\\n2\\n"\nexit 1\n' > "$t/badsed/sed"; chmod +x "$t/badsed/sed"
PATH="$t/badsed:$PATH" refused "a broken header check" "can't be read" run remove "$a:$(sha "$s/$a"):$(sha "$s/$a.age")"

fresh; mv "$s/$b" "$t/real"; ln -s "$t/real" "$s/$b"; refused "a link" "unexpected entry" run encrypt "$r1"

# The runner's side, with ssh as a local shell.
cat > "$t/bin/ssh" <<'STUB'
#!/bin/sh
while [ "$1" != brain ]; do shift; done
[ -z "${SSH_FAILS:-}" ] || case "$2" in *"$SSH_FAILS"*) exit 255 ;; esac
exec bash -c "$2"
STUB
chmod +x "$t/bin/ssh"
export SSH_CONFIG=x AGE_RECIPIENT="$r1" AGE_KEY_FILE="$t/k1"
go() { "$BASH" "$root/deploy/hetzner/move-backups-run.sh" "$@"; }
fresh
AGE_RECOVERY_RECIPIENT='' refused "removal without a recovery key" "needs a recovery key" go encrypt_and_remove
AGE_RECOVERY_RECIPIENT="$r1" refused "the same key twice" "bad recovery key" go encrypt_and_remove
AGE_RECOVERY_RECIPIENT=' ' refused "a blank recovery key" "bad recovery key" go encrypt_and_remove
[ ! -e "$s/$a.age" ] || fail "a refused run encrypted something"
export AGE_RECOVERY_RECIPIENT="$r2"
refused "removal before the key is tested" "has tested" go encrypt_and_remove
AGE_RECOVERY_PROVEN="$r1" refused "another key was tested" "has tested" go encrypt_and_remove
[ ! -e "$s/$a.age" ] || fail "a refused run encrypted something"
export AGE_RECOVERY_PROVEN="$r2"
SSH_FAILS=encrypt refused "a lost connection" "encrypting on the server failed" go encrypt_and_remove
SSH_FAILS=send refused "a lost copy" "could not copy" go encrypt_and_remove

grep -q "if: github.ref == 'refs/heads/main'" "$wf" || fail "the workflow runs outside main"
[ "$(sed -n 's/^  AGE_RECIPIENT: //p' "$wf")" = "$(sed -n 's/^  AGE_RECIPIENT: //p' "$root/.github/workflows/backup.yml")" ] || fail "not the nightly backup's key"

if [ "${1:-}" = "--postgres" ]; then
  container="$(docker run -d --name "$pg" --network none -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa postgres:16-alpine)"
  for _ in $(seq 1 90); do
    logs="$(docker logs "$pg" 2>&1)"
    if grep -q 'PostgreSQL init process complete' <<<"$logs" && docker exec "$pg" pg_isready -U elsa -d elsa -q; then break; fi
    sleep 1
  done
  sql() { docker exec "$pg" psql -q -U elsa -d elsa -v ON_ERROR_STOP=1 -c "$1"; }
  dump() { docker exec "$pg" pg_dump -U elsa -d elsa -Fc -Z0 | gzip -6 > "$1"; }
  sql 'create table other (x int)'
  dump "$t/other.gz"
  sql 'drop table other; create schema "Elsa"; create table "Elsa"."WorkflowInstances" ("Id" int primary key, "Data" text); insert into "Elsa"."WorkflowInstances" select g, md5(g::text) from generate_series(1, 1234) g; create table "Elsa"."WorkflowDefinitions" (x int); create table "Elsa"."Bookmarks" (x int); create table "Elsa"."DATA other" (x int)'
  dump "$t/good.gz"
  # A row the restore can't load; the database quotes it in its message.
  tab=$'\t'
  gunzip -c "$t/good.gz" | LC_ALL=C sed "s/1007$tab/10x7$tab/" | gzip > "$t/breaks.gz"
  gunzip -c "$t/breaks.gz" | LC_ALL=C grep -q "10x7$tab" || fail "the test's own bad row is missing"
  both() { fresh; cp "$t/good.gz" "$s/$a"; cp "$1" "$s/$b"; mv "$s/done-desktop.env" "$t/record"; }

  both "$t/breaks.gz"; refused "a dump that doesn't restore" "the restore failed" go encrypt_and_remove
  if grep -q 10x7 "$t/out"; then fail "row text reached the output"; fi
  both "$t/other.gz"; refused "another database" "not an Elsa database" go encrypt_and_remove
  both "$t/good.gz"; AGE_KEY_FILE="$t/record" refused "a wrong private key" "could not decrypt" go encrypt_and_remove
  go encrypt > "$t/out" 2>&1 || fail "encrypt failed: $(cat "$t/out")"
  [ "$(grep -c 'CHECKED tables=4 rows=1234' "$t/out")" = 2 ] || fail "both copies were not checked: $(cat "$t/out")"
  if grep -qE '[0-9a-f]{64}' "$t/out"; then fail "a hash reached the output"; fi
  if [ ! -e "$s/$a" ] || [ ! -e "$s/$b" ]; then fail "encrypt removed an original"; fi
  want="$(sha "$s/$b")"
  go encrypt_and_remove > "$t/out" 2>&1 || fail "encrypt_and_remove failed: $(cat "$t/out")"
  if [ -e "$s/$a" ] || [ -e "$s/$b" ]; then fail "a checked original stayed"; fi
  [ "$(age -d -i "$t/k2" "$s/$b.age" | sha256sum | cut -d' ' -f1)" = "$want" ] || fail "the recovery key does not open the copy"
fi

[ "$failures" = 0 ] || { echo "$failures failed"; exit 1; }
echo "move backups: all checks passed"
