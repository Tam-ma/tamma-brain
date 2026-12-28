#!/usr/bin/env bash
# The nightly backup's keys: deploy/hetzner/backup-stores.sh with real age and a
# stand-in for Docker, and the workflow's own check of the number of keys.
# shellcheck disable=SC2016,SC2034,SC2154  # lines of the workflow, run with eval
set -euo pipefail
cd "$(dirname "$0")/.."
wf=.github/workflows/backup.yml
fail() { echo "FAIL: $1"; exit 1; }
t="$(mktemp -d)"
made=""
trap 'if [ -n "$made" ]; then rm -rf -- "${made:?}"; fi; rm -rf -- "${t:?}"' EXIT
mkdir "$t/bin"
if ! command -v flock >/dev/null 2>&1; then printf '#!/bin/sh\nexit 0\n' > "$t/bin/flock"; fi
cat > "$t/bin/docker" <<'STUB'
#!/bin/sh
case "$*" in
  ps*) echo container ;;
  *pg_dump*) echo "a dump" ;;
  *LASTSAVE*) if [ -e "$SAVED" ]; then echo 200; else echo 100; fi ;;
  *BGSAVE*) : > "$SAVED" ;;
  *persistence*) echo rdb_last_bgsave_status:ok ;;
  *dump.rdb*) echo "a dump" ;;
esac
STUB
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH" SAVED="$t/saved" TAMMA_STATE_DIR="$t/state"
age-keygen -o "$t/k1" 2>/dev/null; r1="$(age-keygen -y "$t/k1")"
age-keygen -o "$t/k2" 2>/dev/null; r2="$(age-keygen -y "$t/k2")"

backup() { # backup <recovery public key or nothing>
  if [ -n "$made" ]; then rm -rf -- "${made:?}"; made=""; fi
  rm -f -- "${SAVED:?}"
  AGE_RECIPIENT="$r1" AGE_RECOVERY_RECIPIENT="$1" bash deploy/hetzner/backup-stores.sh > "$t/out" 2>&1 || fail "the backup failed: $(cat "$t/out")"
  made="$(sed -n 's/^DIR //p' "$t/out")"
  [ "$(grep -c '\.age ' "$t/out")" = 3 ] || fail "not three files"
}
# The lines of the workflow that count the keys, run on one file.
count="$(sed -n 's/^ *\(keys=\$(.*\)$/\1/p' "$wf")"
[ "$(grep -c . <<<"$count")" = 1 ] || fail "the workflow does not count the keys once"
keys_of() { mkdir -p "$t/w/out"; cp "$1" "$t/w/out/f"; (cd "$t/w"; name=f; eval "$count"; echo $((keys))); }

backup "$r2"
for f in "$made"/*.age; do
  for k in k1 k2; do [ "$(age -d -i "$t/$k" "$f" | gunzip)" = "a dump" ] || fail "${f##*/} does not open with $k"; done
  [ "$(keys_of "$f")" = 2 ] || fail "the workflow does not count two keys"
done
backup ""
for f in "$made"/*.age; do
  [ "$(age -d -i "$t/k1" "$f" | gunzip)" = "a dump" ] || fail "${f##*/} does not open with the nightly key"
  if age -d -i "$t/k2" "$f" >/dev/null 2>&1; then fail "${f##*/} opens with another key"; fi
  [ "$(keys_of "$f")" = 1 ] || fail "the workflow does not count one key"
done

# The workflow's check of the variable.
check="$(sed -n '/\[\[ "\$AGE_RECOVERY_RECIPIENT" =~/p; /\[ "\$AGE_RECOVERY_RECIPIENT" != /p; /echo "KEYS=/p' "$wf")"
[ "$(grep -c . <<<"$check")" = 3 ] || fail "the workflow's check of the variable is not where expected"
var() { GITHUB_ENV="$t/env" AGE_RECIPIENT="$r1" AGE_RECOVERY_RECIPIENT="$1" bash -euo pipefail -c "$check" >/dev/null && tail -n1 "$t/env"; }
[ "$(var "$r2")" = KEYS=2 ] || fail "a recovery key is not expected in the files"
[ "$(var "")" = KEYS=1 ] || fail "no recovery key: one key is not expected"
for bad in "$r1" " " "age1x" "$r2'; true '" "$r2"$'\n'"$r2"; do
  if var "$bad" >/dev/null; then fail "a bad recovery key was accepted"; fi
done
echo "backup keys: all checks passed"
