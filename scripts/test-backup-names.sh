#!/usr/bin/env bash
# The names of backup sets: deploy/hetzner/backup-name.sh, and the steps of the
# workflows that write, read and watch the sets. The steps are cut out of the
# workflows and run with stand-ins for wrangler, gh and the clock.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
script="$root/deploy/hetzner/backup-name.sh"
t="$(mktemp -d)"
trap 'rm -rf -- "${t:?}"' EXIT
fail() { echo "FAIL: $1"; [ ! -s "$t/log" ] || sed 's/^/  | /' "$t/log"; exit 1; }

mkdir "$t/bin"
# A bucket in a folder. BROKEN: every read fails with another error.
cat > "$t/bin/wrangler" <<'STUB'
#!/usr/bin/env bash
set -eu
echo "$3 ${4#*/}" >> "$CALLS"
case "$3" in
  put) mkdir -p "$(dirname "$STORE/$4")"; cp "$6" "$STORE/$4" ;;
  get)
    if [ -n "${BROKEN:-}" ]; then echo "X [ERROR] $BROKEN" >&2; exit 1; fi
    if [ ! -e "$STORE/$4" ]; then echo "X [ERROR] The specified key does not exist." >&2; exit 1; fi
    cp "$STORE/$4" "$6" ;;
esac
STUB
# The clock stands at NOW (Unix seconds).
cat > "$t/bin/date" <<'STUB'
#!/usr/bin/env python3
import os, re, sys
from datetime import datetime, timedelta, timezone
args = [a for a in sys.argv[1:] if a != "-u"]
at = datetime.fromtimestamp(int(os.environ["NOW"]), timezone.utc)
if args[0] == "-d":
    days = re.fullmatch(r"-(\d+) day", args[1])
    if days:
        at -= timedelta(days=int(days.group(1)))
    else:
        at = datetime.fromisoformat(args[1].replace("Z", "+00:00"))
        at = at if at.tzinfo else at.replace(tzinfo=timezone.utc)
    args = args[2:]
print({"+%F": at.strftime("%Y-%m-%d"), "+%s": str(int(at.timestamp()))}[args[0]])
STUB
printf '#!/bin/sh\nexit 0\n' > "$t/bin/sleep"
if ! stat -c %s "$0" >/dev/null 2>&1; then
  # shellcheck disable=SC2016 # for the stand-in
  printf '#!/bin/sh\nexec /usr/bin/stat -f %%z "$3"\n' > "$t/bin/stat"
fi
# Runs from RUNS; what happens to issues goes to ISSUES.
cat > "$t/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -eu
case "$1 $2" in
  "run list")
    file="" event=""
    while [ $# -gt 0 ]; do
      case "$1" in --workflow) file="$2" ;; --event) event="$2" ;; esac
      shift
    done
    jq -c --arg f "$file" --arg e "$event" '[.[] | select(.file == $f and ($e == "" or .event == $e))]' "$RUNS" ;;
  "api "*/attempts/1)
    id="${2%/attempts/1}"
    jq -r --arg id "${id##*/}" '.[] | select(.databaseId == ($id | tonumber)) | .first' "$RUNS" ;;
  "issue list") echo "${OPEN:-[]}" ;;
  "issue view") echo ;;
  "issue "*) echo "$2" >> "$ISSUES" ;;
  *) echo "unexpected: gh $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH" STORE="$t/store" CALLS="$t/calls" RUNS="$t/runs" ISSUES="$t/issues"
export BUCKET=a-bucket WRANGLER=wrangler RUNNER_TEMP="$t/tmp" GH_REPO=an/example NOW
export GITHUB_STEP_SUMMARY="$t/summary" GITHUB_ENV="$t/env"

step() { # step <workflow> <name of the step>: its script
  awk -v head="      - name: $2" '
    $0 == head { on = 1; next }
    on && /^      - / { exit }
    on && run { sub(/^          /, ""); print }
    on && /^        run: \|/ { run = 1 }' ".github/workflows/$1"
}
step backup.yml "Upload to R2 and read back" > "$t/upload.sh"
step backup-restore-test.yml "Download the backups" > "$t/download.sh"
step backup-watch.yml "Open or close the issues" > "$t/watch.sh"
for s in upload download watch; do [ -s "$t/$s.sh" ] || fail "the step for $s is not where expected"; done

# A free name stays free only while no two backups run at once; and only main writes.
grep -A2 '^concurrency:' .github/workflows/backup.yml | grep -q 'group: backup-hetzner$' || fail "two backups could run at once"
grep -q "^    if: github.ref == 'refs/heads/main'$" .github/workflows/backup.yml || fail "another branch could write a backup"

clean() {
  rm -rf -- "${t:?}/store" "${t:?}/tmp" "${t:?}/work"
  mkdir -p "$STORE" "$RUNNER_TEMP" "$t/work"
  : > "$CALLS"
  ln -s "$root/deploy" "$t/work/deploy"
}
stored() { (cd "$STORE" && find . -type f -exec sha256sum {} + | LC_ALL=C sort); }

# --- The name ---------------------------------------------------------------
at=1798511459000 # 2026-12-29T02:30:59Z
name() { "$script" name "$@" 2>"$t/log"; }
[ "$(name schedule 1 $at)" = 2026-12-29 ] || fail "the nightly run does not get the date"
for run in "schedule 2" "schedule 10" "workflow_dispatch 1" "workflow_dispatch 2" "push 1" "other 1"; do
  # shellcheck disable=SC2086 # two words, by design
  [ "$(name $run $at)" = 2026-12-29T0230Z ] || fail "'$run' does not get the date and time"
done
for bad in "schedule 1 179851145900" "schedule 1 x" "schedule 0 $at" "schedule x $at" "schedule 1"; do
  # shellcheck disable=SC2086
  if name $bad >/dev/null; then fail "a name was given for '$bad'"; fi
done

check() { "$script" check "$1" >"$t/log" 2>&1; }
for good in 2026-12-29 2026-01-01 2026-12-29T0230Z 2026-10-31T2359Z; do check "$good" || fail "$good was refused"; done
for bad in "" 2026-13-01 2026-00-10 2026-12-32 2026-12-00 2026-12-29T2400Z 2026-12-29T0260Z 2026-12-29T0230 \
    2026-12-29T02:30Z 2026-12-29t0230Z 2026-12-29/ ../2026-12-29 2026-12-29/../x " 2026-12-29" 26-12-29 \
    $'2026-12-29\n' $'x\n2026-12-29' "2026-12-29 2026-12-28"; do
  if check "$bad"; then fail "'$bad' was accepted"; fi
done

# --- Writing ----------------------------------------------------------------
upload() { # upload <event> <attempt> <time in ms> <text>
  rm -rf -- "${t:?}/work/out"; mkdir "$t/work/out"; : > "$GITHUB_STEP_SUMMARY"
  local f
  for f in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age; do
    echo "$4 $f" > "$t/work/out/$f"
    echo "$f $(wc -c < "$t/work/out/$f" | tr -d ' ') $(sha256sum "$t/work/out/$f" | cut -d' ' -f1)"
  done > "$t/work/manifest.txt"
  (cd "$t/work" && GITHUB_EVENT_NAME="$1" GITHUB_RUN_ATTEMPT="$2" TAKEN_AT_MS="$3" bash -e "$t/upload.sh") >"$t/log" 2>&1
}
written() { # written <name> <text>
  local f
  for f in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age; do
    [ "$(cat "$STORE/$BUCKET/brain/$1/$f" 2>/dev/null)" = "$2 $f" ] || fail "$1 does not hold $2"
  done
  [ -s "$STORE/$BUCKET/brain/$1/manifest.json" ] || fail "$1 has no manifest"
}
refused() { # refused <what> <expected words> <upload arguments>
  local before what="$1" words="$2"; shift 2
  before="$(stored)"; : > "$CALLS"
  if upload "$@"; then fail "$what: not refused"; fi
  grep -q "^::error::.*$words" "$t/log" || fail "$what: no clear error"
  if grep -q '^put' "$CALLS"; then fail "$what: something was uploaded"; fi
  [ "$(stored)" = "$before" ] || fail "$what: the bucket changed"
}
NOW=1798511700 # 2026-12-29T02:35:00Z
clean
upload schedule 1 $at nightly || fail "the nightly run failed"
written 2026-12-29 nightly
upload workflow_dispatch 1 $at by-hand || fail "a run by hand failed"
written 2026-12-29T0230Z by-hand
written 2026-12-29 nightly
[ "$(tail -n 1 "$t/log")" = "::notice::Backup set: 2026-12-29T0230Z" ] || fail "the run does not end with the name"
# shellcheck disable=SC2016 # the backquotes are text
[ "$(tail -n 1 "$t/summary")" = 'Backup set: `2026-12-29T0230Z`' ] || fail "the summary does not end with the name"
refused "by hand twice in one minute" "already has a manifest" workflow_dispatch 1 $((at - 50000)) again
refused "a second nightly run on one day" "already has a manifest" schedule 1 $((at + 3600000)) again
upload workflow_dispatch 1 $((at + 60000)) later || fail "a run by hand a minute later failed"
written 2026-12-29T0231Z later
upload schedule 2 $((at + 3600000)) re-run || fail "a re-run of the nightly run failed"
written 2026-12-29T0330Z re-run
written 2026-12-29 nightly
written 2026-12-29T0230Z by-hand

# An answer that is neither the manifest nor "not there".
clean
for text in "Failed to fetch - 403: Forbidden;" "Failed to fetch - 500: Internal Server Error;" "fetch failed" \
    "The specified bucket does not exist." " "; do
  export BROKEN="$text"
  refused "unreadable answer '$text'" "could not be checked" schedule 1 $at nightly
  refused "unreadable answer '$text', by hand" "could not be checked" workflow_dispatch 1 $at by-hand
done
unset BROKEN

# --- Reading ----------------------------------------------------------------
download() { # download <input>
  rm -rf -- "${t:?}/work/enc"; : > "$GITHUB_ENV"; : > "$CALLS"
  (cd "$t/work" && INPUT_DATE="$1" bash -e "$t/download.sh") >"$t/log" 2>&1
}
took() { grep -qx "DAY=$1" "$GITHUB_ENV" || fail "$2"; }
clean
upload schedule 1 $((at - 86400000)) older || fail "setup"
upload schedule 1 $at nightly || fail "setup"
upload workflow_dispatch 1 $((at + 86400000)) by-hand || fail "setup"
NOW=1798718400 # 2026-12-31T12:00:00Z
download "" || fail "the newest nightly set was not read"
took 2026-12-29 "an empty input does not take the newest nightly set"
download 2026-12-28 || fail "a set was not read by its date"
took 2026-12-28 "another set than the named date"
download 2026-12-30T0230Z || fail "a set was not read by its longer name"
took 2026-12-30T0230Z "another set than the longer name"
grep -qx "TAKEN_AT_MS=$((at + 86400000))" "$GITHUB_ENV" || fail "not the time of the named set"
for bad in 2026-12-30T0230 ../2026-12-29 2026-12-30T9930Z; do
  if download "$bad"; then fail "'$bad' was accepted"; fi
  [ ! -s "$CALLS" ] || fail "'$bad' reached the bucket"
done
# Sets from before the manifest have a date only.
for old in 2026-12-28 2026-12-30T0230Z; do rm -- "${STORE:?}/${BUCKET:?}/brain/${old:?}/manifest.json"; done
download 2026-12-28 || fail "an old set without a manifest was not read"
if download 2026-12-30T0230Z; then fail "a longer name without a manifest was read"; fi
grep -q '^::error::no complete backup' "$t/log" || fail "a longer name without a manifest: no clear error"

# --- Watching ---------------------------------------------------------------
NOW=1798528500 # 2026-12-29T07:15:00Z
opened='[{"number":7,"title":"Nightly backup is failing","createdAt":"2026-12-28T07:15:00Z"}]'
# watch <issue open before or ""> <expected> <run>...
# run: <event> <created> <status> <conclusion> [<attempt> <conclusion of the first>]
watch() {
  local open="$1" want="$2" got runs="" r id=0; shift 2
  for r in "$@"; do
    id=$((id + 1))
    # shellcheck disable=SC2086 # one word per field, by design
    set -- $r
    runs="$runs$(jq -nc --arg e "$1" --arg c "$2" --arg s "$3" --arg r "${4#-}" --argjson a "${5:-1}" --arg f "${6:-}" --argjson id $id \
      '{file: "backup.yml", event: $e, createdAt: $c, status: $s, conclusion: $r, attempt: $a, first: $f, databaseId: $id, url: "run/\($id)"}')"
  done
  # The restore test succeeded, started by hand: any run of it counts.
  jq -s . > "$RUNS" <<<"$runs"'{"file":"backup-restore-test.yml","event":"workflow_dispatch","createdAt":"2026-12-27T04:00:00Z","status":"completed","conclusion":"success","attempt":1,"databaseId":99,"url":"run/99"}'
  : > "$ISSUES"
  OPEN="$open" bash -e "$t/watch.sh" >"$t/log" 2>&1 || fail "the watch failed: $runs"
  got="$(cat "$ISSUES")"
  [ "$got" = "$want" ] || fail "watch: expected '$want', got '$got' for: $runs"
}
night="schedule 2026-12-29T02:30:00Z completed"
before="schedule 2026-12-28T02:30:00Z completed success"
hand="workflow_dispatch 2026-12-29T06:00:00Z completed"
watch "" "" "$night success" "$before"
watch "" "create" "$night failure" "$before"
# A run by hand says nothing about the nightly one.
watch "" "create" "$hand success" "$before"
watch "" "create" "$hand success" "$night failure" "$before"
watch "$opened" "comment" "$hand success" "$night failure" "$before"
watch "" "" "$hand failure" "$night success" "$before"
watch "" "" "push 2026-12-29T06:00:00Z completed failure" "$night success"
watch "$opened" "close" "$night success" "$before"
# A re-run started by hand does not change what the nightly run was.
watch "" "" "$night failure 2 success" "$before"
watch "" "" "schedule 2026-12-29T02:30:00Z in_progress - 2 success" "$before"
watch "" "create" "$night success 2 failure" "$before"
# A nightly run that waits for a run by hand is late, not missing.
watch "" "" "schedule 2026-12-29T02:30:00Z queued -" "$before"
watch "" "create" "schedule 2026-12-28T02:30:00Z queued -" "schedule 2026-12-27T02:30:00Z completed success"
watch "" "create" "schedule 2026-12-29T02:30:00Z queued -" "schedule 2026-12-28T02:30:00Z completed failure"

echo "backup names: all checks passed"
