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
# A bucket in a folder, with wrangler 4.169.1's own words. For keys that match BROKEN
# every read fails with the text SAYS.
cat > "$t/bin/wrangler" <<'STUB'
#!/usr/bin/env bash
set -eu
echo "$3 ${4#*/}" >> "$CALLS"
error() { printf '\033[31mX \033[41;31m[\033[41;97mERROR\033[41;31m]\033[0m \033[1m%b\n' "$1" >&2; exit 1; }
case "$3" in
  put) mkdir -p "$(dirname "$STORE/$4")"; cp "$6" "$STORE/$4" ;;
  get)
    : > "$6" # wrangler makes the file first
    # shellcheck disable=SC2254 # a pattern, by design
    case "$4" in ${BROKEN:-none}) error "$SAYS" ;; esac
    [ -e "$STORE/$4" ] || error 'The specified key does not exist.\033[0m'
    cp "$STORE/$4" "$6" ;;
esac
STUB
# The clock stands at NOW (Unix seconds).
cat > "$t/bin/date" <<'STUB'
#!/usr/bin/env bash
set -eu
[ "$1" != -u ] || shift
at="$NOW"
if [ "$1" = -d ]; then
  case "$2" in
    -*" day") d="${2#-}"; at=$((NOW - ${d% day} * 86400)) ;;
    *T*) at="$(jq -nr --arg d "$2" '$d | fromdate')" ;;
    *) at="$(jq -nr --arg d "$2" '$d + "T00:00:00Z" | fromdate')" ;;
  esac
  shift 2
fi
case "$1" in
  +%s) echo "$at" ;;
  +%F) jq -nr --argjson at "$at" '$at | strftime("%Y-%m-%d")' ;;
  *) echo "unexpected: date $*" >&2; exit 1 ;;
esac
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
    id="${id##*/}"
    case " ${NO_ANSWER:-} " in *" $id "*) echo "HTTP 502" >&2; exit 1 ;; esac
    jq -r --arg id "$id" '.[] | select(.databaseId == ($id | tonumber)) | .first' "$RUNS" ;;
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

# No two backups run at once, none cancels another, and only main writes.
group="$(grep -A4 '^concurrency:' .github/workflows/backup.yml)"
grep -q '^  group: backup-hetzner$' <<<"$group" || fail "two backups could run at once"
grep -q '^  queue: max$' <<<"$group" || fail "a third run would cancel the one that waits"
grep -q '^  cancel-in-progress: false$' <<<"$group" || fail "a new run would cancel the one at work"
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
[ "$(name schedule 1 $at 77)" = 2026-12-29-nightly ] || fail "the nightly run does not get the date"
for run in "schedule 2" "schedule 10" "workflow_dispatch 1" "workflow_dispatch 2" "push 1" "other 1"; do
  # shellcheck disable=SC2086 # two words, by design
  [ "$(name $run $at 77)" = "2026-12-29T0230Z-77-${run#* }" ] || fail "'$run' does not get its own name"
done
for bad in "schedule 1 179851145900 77" "schedule 1 x 77" "schedule 0 $at 77" "schedule x $at 77" "schedule 1" \
    "push 1 $at" "push 1 $at x" "push 1 $at 0"; do
  # shellcheck disable=SC2086
  if name $bad >/dev/null; then fail "a name was given for '$bad'"; fi
done

check() { "$script" check "$1" >"$t/log" 2>&1; }
for good in 2026-12-29 2026-01-01 2026-12-29-nightly 2026-12-29T0230Z-77-1 2026-10-31T2359Z-52435394053-12; do
  check "$good" || fail "$good was refused"
done
for bad in "" 2026-13-01 2026-00-10 2026-12-32 2026-12-00 2026-12-29T2400Z-77-1 2026-12-29T0260Z-77-1 2026-12-29T0230Z \
    2026-12-29T0230Z-77 2026-12-29T0230Z-77-0 2026-12-29T0230Z-x-1 2026-12-29T0230Z-77-1/ 2026-12-29t0230Z-77-1 \
    2026-12-29-Nightly 2026-12-29-nightly/ 2026-12-29-nightly-77-1 2026-12-29-77-1 2026-12-29/ ../2026-12-29 \
    2026-12-29/../x " 2026-12-29" 26-12-29 $'2026-12-29\n' $'x\n2026-12-29' "2026-12-29 2026-12-28"; do
  if check "$bad"; then fail "'$bad' was accepted"; fi
done

# --- Writing ----------------------------------------------------------------
upload() { # upload <event> <attempt> <time in ms> <text> [<run id>]
  rm -rf -- "${t:?}/work/out"; mkdir "$t/work/out"; : > "$GITHUB_STEP_SUMMARY"
  local f
  for f in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age; do
    echo "$4 $f" > "$t/work/out/$f"
    echo "$f $(wc -c < "$t/work/out/$f" | tr -d ' ') $(sha256sum "$t/work/out/$f" | cut -d' ' -f1)"
  done > "$t/work/manifest.txt"
  (cd "$t/work" && GITHUB_EVENT_NAME="$1" GITHUB_RUN_ATTEMPT="$2" GITHUB_RUN_ID="${5:-77}" TAKEN_AT_MS="$3" bash -e "$t/upload.sh") >"$t/log" 2>&1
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
old_run() { # what a run from before these names does: the plain date, no questions
  mkdir -p "$STORE/$BUCKET/brain/$1"
  for f in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age manifest.json; do echo old > "$STORE/$BUCKET/brain/$1/$f"; done
}
NOW=1798511700 # 2026-12-29T02:35:00Z
clean
upload schedule 1 $at nightly 70 || fail "the nightly run failed"
written 2026-12-29-nightly nightly
: > "$CALLS"
upload workflow_dispatch 1 $at by-hand 71 || fail "a run by hand failed"
written 2026-12-29T0230Z-71-1 by-hand
[[ "$(head -n 1 "$CALLS")" == put* ]] || fail "a name of its own needs no question first"
[ "$(tail -n 1 "$t/log")" = "::notice::Backup set: 2026-12-29T0230Z-71-1" ] || fail "the run does not end with the name"
# shellcheck disable=SC2016 # the backquotes are text
[ "$(tail -n 1 "$t/summary")" = 'Backup set: `2026-12-29T0230Z-71-1`' ] || fail "the summary does not end with the name"
upload workflow_dispatch 1 $at by-hand-too 72 || fail "a second run by hand in one minute failed"
upload workflow_dispatch 2 $at by-hand-again 71 || fail "a repeat of a run by hand in one minute failed"
upload push 1 $at merge 73 || fail "a run after a merge failed"
upload schedule 2 $at repeated 70 || fail "a repeat of the nightly run failed"
old_run 2026-12-29
# Each set is as its own run wrote it.
written 2026-12-29-nightly nightly
written 2026-12-29T0230Z-71-1 by-hand
written 2026-12-29T0230Z-72-1 by-hand-too
written 2026-12-29T0230Z-71-2 by-hand-again
written 2026-12-29T0230Z-73-1 merge
written 2026-12-29T0230Z-70-2 repeated
refused "a second nightly run on one day" "is already there" schedule 1 $((at + 72000000)) again 74

# Any one object of the nightly name is enough to stop.
for f in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age manifest.json; do
  clean
  mkdir -p "$STORE/$BUCKET/brain/2026-12-29-nightly"; echo part > "$STORE/$BUCKET/brain/2026-12-29-nightly/$f"
  refused "only $f is there" "is already there" schedule 1 $at nightly
done
# So is an answer that is not clearly "not there", for any one of them.
clean
missing='The specified key does not exist.'
# shellcheck disable=SC2089 # the text of an answer
for SAYS in "Failed to fetch /x - 403: Forbidden;" "Failed to fetch /x - 500: Internal Server Error;\n  {\"message\": \"$missing\"}" \
    "Failed to fetch /x - 500: Internal Server Error;\n  X [ERROR] $missing" "$missing\nX [ERROR] fetch failed" \
    "fetch failed" "$missing And more." " "; do
  # shellcheck disable=SC2090
  export SAYS BROKEN='*'
  refused "unclear answer '$SAYS'" "could not be read" schedule 1 $at nightly
  BROKEN='*/redis.rdb.gz.age'
  refused "unclear answer for one object '$SAYS'" "could not be read" schedule 1 $at nightly
done
unset BROKEN

# --- Reading ----------------------------------------------------------------
got() { rc=0; "$script" get 2026-12-29-nightly "$1" "$t/got" >"$t/log" 2>&1 || rc=$?; [ "$rc" = "$2" ] || fail "get $1: $rc, expected $2"; }
clean
upload schedule 1 $at nightly || fail "setup"
got redis.rdb.gz.age 0
cmp -s "$t/got" "$t/work/out/redis.rdb.gz.age" || fail "get: not the object"
got other.age 3
[ ! -e "$t/got" ] || fail "get leaves a file without an object"
SAYS="fetch failed" BROKEN='*' got redis.rdb.gz.age 1
[ ! -e "$t/got" ] || fail "get leaves a file without an answer"
download() { # download <input>
  rm -rf -- "${t:?}/work/enc"; : > "$GITHUB_ENV"; : > "$CALLS"
  (cd "$t/work" && INPUT_DATE="$1" bash -e "$t/download.sh") >"$t/log" 2>&1
}
took() { grep -qx "DAY=$1" "$GITHUB_ENV" || fail "$2"; }
sets="$STORE/$BUCKET/brain"
unread() { # unread <input> <what> [<expected words>]: fails, and takes no set
  if download "$1"; then fail "$2: not refused"; fi
  grep -q "^::error::.*${3:-}" "$t/log" || fail "$2: no clear error"
  [ ! -s "$GITHUB_ENV" ] || fail "$2: a set was taken"
}
clean
upload schedule 1 $((at - 86400000)) older || fail "setup"
upload schedule 1 $at nightly || fail "setup"
upload workflow_dispatch 1 $((at + 86400000)) by-hand || fail "setup"
old_run 2026-12-31; echo '{"taken_at_ms": 1798700000000}' > "$sets/2026-12-31/manifest.json"
NOW=1798718400 # 2026-12-31T12:00:00Z
download "" || fail "the newest nightly set was not read"
took 2026-12-29-nightly "an empty input does not take the newest nightly set"
download 2026-12-28-nightly || fail "a set was not read by its name"
took 2026-12-28-nightly "another set than the named nightly one"
download 2026-12-30T0230Z-77-1 || fail "a set was not read by its longer name"
took 2026-12-30T0230Z-77-1 "another set than the longer name"
grep -qx "TAKEN_AT_MS=$((at + 86400000))" "$GITHUB_ENV" || fail "not the time of the named set"
for bad in 2026-12-30T0230Z ../2026-12-29 2026-12-30T9930Z-77-1; do
  unread "$bad" "'$bad'"
  [ ! -s "$CALLS" ] || fail "'$bad' reached the bucket"
done
for none in 2026-12-27-nightly 2026-12-30T0230Z-78-1 2026-12-29; do unread "$none" "a name without a set"; done
# A manifest that is there but not good, or no clear answer: never another set, never without it.
for name in "" 2026-12-29-nightly 2026-12-30T0230Z-77-1; do
  f="$sets/${name:-2026-12-29-nightly}/manifest.json"; cp "$f" "$t/kept"
  for text in "" "not json" '{}' "$(jq -c '.taken_at_ms = 5' "$t/kept")"; do
    echo "$text" > "$f"; unread "$name" "manifest '$text' of '$name'" "the manifest of .* could not be read"
  done
  cp "$t/kept" "$f"
  SAYS="Failed to fetch /x - 503: Service Unavailable;" BROKEN='*/manifest.json' unread "$name" "unreadable manifest of '$name'"
done
# Before these names: the plain date, and without a manifest only when that is clearly not there.
clean
mkdir -p "$sets"
upload workflow_dispatch 1 $at by-hand || fail "setup"
for d in 2026-12-30 2026-12-29; do cp -R "$sets/2026-12-29T0230Z-77-1" "$sets/$d"; done
download "" || fail "the newest plain date was not read"
took 2026-12-30 "without nightly names, not the newest plain date"
echo "not json" > "$sets/2026-12-30/manifest.json"
unread 2026-12-30 "a broken manifest of a plain date"
unread "" "a broken manifest of the newest plain date"
SAYS="Failed to fetch /x - 503: Service Unavailable;" BROKEN='*/manifest.json' unread 2026-12-29 "an unreadable manifest of a plain date"
rm -- "${sets:?}/2026-12-29/manifest.json" "${sets:?}/2026-12-29T0230Z-77-1/manifest.json"
download 2026-12-29 || fail "a plain date without a manifest was not read"
took 2026-12-29 "another set than the plain date"
grep -qx TAKEN_AT_MS=1798502400000 "$GITHUB_ENV" || fail "a plain date without a manifest: not midnight"
unread 2026-12-29T0230Z-77-1 "a longer name without a manifest" "no complete backup"
if grep -q midnight "$t/log"; then fail "midnight is only for a plain date"; fi
mv "$sets/2026-12-29" "$sets/2026-12-29-nightly"
unread 2026-12-29-nightly "a nightly name without a manifest" "no complete backup"
if grep -q midnight "$t/log"; then fail "midnight is only for a plain date"; fi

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
  # Any run of the restore test counts, also one started by hand.
  jq -s . > "$RUNS" <<<"$runs"'{"file":"backup-restore-test.yml","event":"workflow_dispatch","createdAt":"2026-12-27T04:00:00Z","status":"completed","conclusion":"'"${RESTORE:-success}"'","attempt":1,"databaseId":99,"url":"run/99"}'
  : > "$ISSUES"
  ended=ok
  OPEN="$open" bash -e "$t/watch.sh" >"$t/log" 2>&1 || ended=failed
  [ "$ended" = "${ENDS:-ok}" ] || fail "the watch ended '$ended' for: $runs"
  got="$(cat "$ISSUES")"
  [ "$got" = "$want" ] || fail "watch: expected '$want', got '$got' for: $runs"
}
night="schedule 2026-12-29T02:30:00Z completed"
before="schedule 2026-12-28T02:30:00Z completed success"
hand="workflow_dispatch 2026-12-29T06:00:00Z completed"
watch "" "" "$night success" "$before"
watch "" "create" "$night failure" "$before"
watch "" "create" "$night failure" "schedule 2026-12-28T06:00:00Z completed success"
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
# ... unless an earlier night is missing too.
watch "" "create" "schedule 2026-12-29T02:30:00Z queued -" "schedule 2026-12-27T02:30:00Z completed success"
# The first attempt is asked for only as far as needed.
export NO_ANSWER="3"
old="schedule 2026-12-27T02:30:00Z completed success 2 failure"
watch "" "" "$night success" "$before" "$old"
watch "" "create" "$night failure" "$before" "$old"
# No answer where it is needed: the watch says so, and still does what it can.
ENDS=failed watch "" "create" "$night failure" "schedule 2026-12-28T02:30:00Z completed failure" "$old"
grep -q '^::error::.*could not be read' "$t/log" || fail "a failed lookup is not reported"
NO_ANSWER="1"
ENDS=failed watch "" "" "$night success 2 success" "$before"
grep -q '^::error::.*could not be read' "$t/log" || fail "a failed lookup is not reported"
RESTORE=failure ENDS=failed watch "" "create" "$night success 2 success" "$before"
grep -q 'Backup restore test is failing' "$t/log" || fail "a failed lookup stopped the check of the restore test"
unset NO_ANSWER

echo "backup names: all checks passed"
