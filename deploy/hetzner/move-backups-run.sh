#!/usr/bin/env bash
# The runner's side of .github/workflows/move-backups.yml.
#   move-backups-run.sh list|encrypt|encrypt_and_remove|expire
# Needs SSH_CONFIG (host "brain"), AGE_RECIPIENT, AGE_RECOVERY_RECIPIENT and
# AGE_KEY_FILE; removal also AGE_RECOVERY_PROVEN, the recovery key its owner has tested. Prints no hashes: the log is public.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
action="${1:-}"
die() { echo "::error::$1" >&2; exit 1; }
server() { ssh -F "$SSH_CONFIG" brain "bash -s -- $*" < "$here/move-backups.sh"; }
key_ok() { [[ "$1" =~ ^age1[a-z0-9]{58}$ ]]; }

case "$action" in
  list) server list; exit ;;
  expire) server expire; server list; exit ;;
  encrypt|encrypt_and_remove) ;;
  *) die "unknown action" ;;
esac

key_ok "$AGE_RECIPIENT" || die "bad public key"
if [ -n "${AGE_RECOVERY_RECIPIENT:-}" ]; then
  key_ok "$AGE_RECOVERY_RECIPIENT" && [ "$AGE_RECOVERY_RECIPIENT" != "$AGE_RECIPIENT" ] || die "bad recovery key"
elif [ "$action" = encrypt_and_remove ]; then
  die "removal needs a recovery key"
fi

if [ "$action" = encrypt_and_remove ] && [ "${AGE_RECOVERY_PROVEN:-}" != "$AGE_RECOVERY_RECIPIENT" ]; then
  die "removal needs a recovery key that its owner has tested"
fi

umask 077
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
server encrypt "$AGE_RECIPIENT" "${AGE_RECOVERY_RECIPIENT:-}" > "$work/files" || die "encrypting on the server failed"
total="$(grep -c '^FILE ' "$work/files" || true)"
[ "$total" -ge 1 ] || die "nothing was encrypted"

checked=()
while read -r word name want enc recorded extra <&3; do
  [ "$word" = FILE ] && [[ "$name" =~ ^elsa-(desktop|saas)-[A-Za-z0-9._-]+\.pgdump\.gz$ && "$want" =~ ^[0-9a-f]{64}$ && "$enc" =~ ^[0-9a-f]{64}$ && -n "$recorded" && -z "$extra" ]] \
    || die "unexpected answer from the server"
  server send "$name" > "$work/copy.age" || die "$name: could not copy"
  [ "$(sha256sum "$work/copy.age" | cut -d' ' -f1)" = "$enc" ] || die "$name: the copy does not match the server"
  result="$("$here/check-move-backup.sh" "$work/copy.age" "$AGE_KEY_FILE" "$want")" || die "$name: the encrypted copy failed its check"
  echo "$name: same as the original (recorded by its move: $recorded). $result"
  checked+=("$name:$want:$enc")
done 3< "$work/files"
[ "${#checked[@]}" = "$total" ] || die "not every backup was checked"

if [ "$action" = encrypt_and_remove ]; then server remove "${checked[@]}"; fi
server list
