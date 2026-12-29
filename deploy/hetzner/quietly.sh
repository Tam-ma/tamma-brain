#!/usr/bin/env bash
# Runs one step of compare-backups.yml. The log of a run is public, and the steps read
# private data: so nothing they write gets there, whatever fails or stops them. Their
# whole output goes to a file that is removed. Of it only the sentences listed here
# are shown, word for word, and at the end how the step ended.
#
#   quietly.sh <minutes> <command> [arguments...]
#
# After that time, or a signal, the command and all it started are ended.
set -uo pipefail
umask 077
exec 3>&1 >/dev/null 2>&1 </dev/null
say() { printf '%s\n' "$1" >&3; }

SENTENCES=(
  "The inputs are valid."
  "::error::report_key must be an age public key"
  "::error::report_key is not a valid age public key"
  "::error::from and to must be YYYY-MM-DD"
  "::error::from must be before to"
  "::error::COUNT_PREFIX is not valid"
  "::error::date must be YYYY-MM-DD"
  "::warning::the manifest could not be downloaded"
  "::warning::the manifest has no valid time"
  "::warning::the manifest has no hash for a file"
  "::warning::a file could not be downloaded"
  "::warning::a file does not match the manifest"
  "::error::the backup could not be downloaded and checked"
  "::warning::One of the backups is missing."
  "::warning::The deletion log could not be read."
  "Download finished."
  "::error::BACKUP_AGE_PRIVATE_KEY is missing"
  "::warning::A backup file could not be decrypted."
  "::warning::The Redis image could not be built."
  "::warning::A database backup could not be read."
  "::warning::A Redis backup could not be read."
  "Reading the backups finished."
  "::error::the settings for ssh are not valid"
  "Counting the live stores finished."
  "::warning::The live stores could not be counted."
  "::error::The comparison could not be made."
  "The answers are in the report."
  "::error::The report could not be encrypted."
  "The comparison is finished."
  "Everything but the encrypted report is removed."
  "::error::Not every file could be removed."
  "::error::Not every container could be removed."
  "::error::It could not be seen whether the containers are removed."
)

child="" stopped="" rc=0
# shellcheck disable=SC2329 # called by the trap
stop() {
  stopped=1
  [ -z "$child" ] || kill -TERM "$child"
}
trap stop INT TERM HUP
log="$(mktemp "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/step.XXXXXX")" || { say "::error::The step could not start."; exit 1; }
trap 'rm -f -- "${log:?}"' EXIT

minutes="${1:?}"
shift
if [ -z "$stopped" ]; then
  # timeout passes a TERM on to everything the command started, and kills what stays.
  timeout -k 5 "${minutes}m" "$@" >"$log" 2>&1 3>&- &
  child=$!
  [ -z "$stopped" ] || kill -TERM "$child"
  # A signal ends a wait, not the child.
  while :; do
    rc=0
    wait "$child" || rc=$?
    kill -0 "$child" || break
  done
fi

for sentence in "${SENTENCES[@]}"; do
  if grep -aqxF -e "$sentence" "$log"; then say "$sentence"; fi
done
if [ -n "$stopped" ]; then
  say "::error::The step was stopped."
elif [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
  say "::error::The step took too long."
elif [ "$rc" != 0 ]; then
  say "::error::The step failed."
else
  exit 0
fi
exit 1
