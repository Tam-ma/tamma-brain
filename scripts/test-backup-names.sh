#!/usr/bin/env bash
# The names of backup sets: deploy/hetzner/backup-name.sh, and the steps of the
# workflows that write, read and watch the sets. The steps are cut out of the
# workflows and run with stand-ins for wrangler, curl, gh and the clock.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
script="$root/deploy/hetzner/backup-name.sh"
t="$(mktemp -d)"
trap 'rm -rf -- "${t:?}"' EXIT
fail() { echo "FAIL: $1"; [ ! -s "$t/log" ] || sed 's/^/  | /' "$t/log"; exit 1; }

mkdir "$t/bin"
# A bucket in a folder. BROKEN: a pattern of keys that can't be downloaded. SPOIL: which
# downloads of a manifest have something after its end, or SPOIL_EDIT (for sed) done to it.
cat > "$t/bin/wrangler" <<'STUB'
#!/usr/bin/env bash
set -eu
echo "$3 ${4#*/}" >> "$CALLS"
case "$3" in
  put) mkdir -p "$(dirname "$STORE/$4")"; cp "$6" "$STORE/$4" ;;
  get)
    : > "$6" # wrangler makes the file first
    # shellcheck disable=SC2254 # a pattern, by design
    case "$4" in ${BROKEN:-none}) [ "$(grep -c "^get ${4#*/}" "$CALLS")" -gt "${BROKEN_TIMES:-99}" ] || { echo "[ERROR] The specified key does not exist." >&2; exit 1; } ;; esac
    [ -e "$STORE/$4" ] || exit 1
    cp "$STORE/$4" "$6"
    case "$4  ${SPOIL:-} " in *"/manifest.json "*" $(grep -c "^get ${4#*/}" "$CALLS") "*)
      if [ -n "${SPOIL_EDIT:-}" ]; then sed "$SPOIL_EDIT" "$STORE/$4" > "$6"; else echo "${SPOIL_WITH:-invalid}" >> "$6"; fi ;; esac ;;
esac
STUB
# Cloudflare's list of the bucket. LIST: the HTTP code and the body to answer instead, the
# first LIST_TIMES times. LIST_BYTES: the body to answer, its \0nnn are bytes.
cat > "$t/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -eu
config="$(cat)" all=" $* " prefix="" out=/dev/stdout
while [ $# -gt 0 ]; do case "$1" in --data-urlencode) prefix="${2#prefix=}" ;; -o) out="$2" ;; esac; shift; done
echo "list $prefix" >> "$CALLS"
case "$all" in *a-token*) echo "the token is an argument" >> "$LEAKS" ;; esac
answer() { printf '%s\n' "$2" > "$out"; printf '%s' "$1"; exit "${3:-0}"; }
[ -z "${LIST_BYTES:-}" ] || { printf '%b' "$LIST_BYTES" > "$out"; printf 200; exit 0; }
[ -z "${LIST:-}" ] || [ "$(grep -c '^list ' "$CALLS")" -gt "${LIST_TIMES:-99}" ] || answer "${LIST%% *}" "${LIST#* }" "${LIST_ENDS:-0}"
case "$config" in *'header = "Authorization: Bearer a-token"'*) ;; *) answer 403 '{"success":false,"result":null}' ;; esac
case "$config$all" in *"/accounts/an-account/r2/buckets/$BUCKET/objects\""*" cf-r2-jurisdiction: eu "*) ;; *) answer 404 '{"success":false,"result":null}' ;; esac
cd "$STORE/$BUCKET" 2>/dev/null || cd "$STORE"
answer 200 "$(find . -type f | sed 's|^\./||' | jq -Rnc --arg p "$prefix" '{success: true, errors: [], result: [inputs | select(startswith($p)) | {key: .}]}')"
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
# The limit of a call, a second here. Only a call that is to hang needs it.
cat > "$t/bin/timeout" <<'STUB'
#!/usr/bin/env bash
[ "$1 $2 $3" = "-k 2 12" ] || { echo "unexpected: timeout $*" >&2; exit 1; }
shift 3
[ -n "${HANG:-}" ] || exec "$@"
exec perl -e 'alarm 1; exec @ARGV' "$@"
STUB
# Runs from RUNS; what happens to issues goes to ISSUES. HANG: a pattern of calls that
# answer too late, the first HANG_TIMES times, or those whose numbers are in HANG_AT. COMMENTS: the pages of comments of the open
# issue. What the watch writes goes to SENT.
cat > "$t/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -eu
# shellcheck disable=SC2254 # a pattern, by design
case "$*" in ${HANG:-none})
  echo hung >> "$HUNG"
  n="$(grep -c . "$HUNG")"
  case " ${HANG_AT:-$n} " in *" $n "*) [ "$n" -gt "${HANG_TIMES:-99}" ] || /bin/sleep 2 >/dev/null 2>&1 ;; esac ;;
esac
case "$1 $2" in
  "run list")
    file="" event=""
    while [ $# -gt 0 ]; do
      case "$1" in --workflow) file="$2" ;; --event) event="$2" ;; esac
      shift
    done
    echo "$file" >> "$LISTED"
    if [ "$file" = backup.yml ] && [ "$(grep -c '^backup.yml' "$LISTED")" -le "${NO_LIST:-0}" ]; then echo "HTTP 502" >&2; exit 1; fi
    jq -c --arg f "$file" --arg e "$event" '[.[] | select(.file == $f and ($e == "" or .event == $e))]' "$RUNS" ;;
  "api "*/attempts/1)
    id="${2%/attempts/1}"
    id="${id##*/}"
    echo "$id" >> "$ASKED"
    if [ "$(grep -c . "$ASKED")" -le "${NO_ANSWER:-0}" ]; then echo "HTTP 502" >&2; exit 1; fi
    jq -r --arg id "$id" '.[] | select(.databaseId == ($id | tonumber)) | .first' "$RUNS" ;;
  "issue list")
    # Only the open issues that the watch itself opened, and only the fields asked for.
    case " $* " in *" --state open --author app/github-actions "*) ;; *) echo "unexpected: gh $*" >&2; exit 1 ;; esac
    while [ "$1" != --json ]; do shift; done
    jq -c --arg f "$2" '[.[] | with_entries(select(.key as $k | $f | split(",") | index($k)))]' <<<"${OPEN:-[]}" ;;
  "api --paginate"|"api repos/$GH_REPO/issues/"*)
    all='.[0] // []'; [ "$2" != --paginate ] || { all='.[]'; shift; }
    [ "$2 $3" = "repos/$GH_REPO/issues/7/comments?per_page=100 --jq" ] || { echo "unexpected: gh $*" >&2; exit 1; }
    jq -r "$all | $4" <<<"${COMMENTS:-[]}" ;;
  "issue "*)
    echo "$2" >> "$ISSUES"
    while [ $# -gt 0 ]; do case "$1" in --body) printf '%s\n' "$2" >> "$SENT" ;; esac; shift; done ;;
  *) echo "unexpected: gh $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH" STORE="$t/store" CALLS="$t/calls" RUNS="$t/runs" ISSUES="$t/issues" ASKED="$t/asked" LISTED="$t/listed" LEAKS="$t/leaks" HUNG="$t/hung" SENT="$t/sent" TMPDIR="$t/tmpdir"
mkdir "$TMPDIR"
export CLOUDFLARE_API_TOKEN=a-token CLOUDFLARE_ACCOUNT_ID=an-account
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
refused() { # refused <what> <upload arguments>
  local before what="$1"; shift
  before="$(stored)"; : > "$CALLS"
  if upload "$@"; then fail "$what: not refused"; fi
  grep -q "^::error::.* is not clearly empty" "$t/log" || fail "$what: no clear error"
  if grep -q '^put' "$CALLS"; then fail "$what: something was uploaded"; fi
  [ "$(stored)" = "$before" ] || fail "$what: the bucket changed"
}
old_run() { # old_run <date> <objects>: a run from before these names writes to the plain date, and may be stopped early
  local f
  mkdir -p "$STORE/$BUCKET/brain/$1"
  for f in $2; do echo old > "$STORE/$BUCKET/brain/$1/$f"; done
}
NOW=1798511700 # 2026-12-29T02:35:00Z
clean
upload schedule 1 $at nightly 70 || fail "the nightly run failed"
written 2026-12-29-nightly nightly
: > "$CALLS"
upload workflow_dispatch 1 $at by-hand 71 || fail "a run by hand failed"
written 2026-12-29T0230Z-71-1 by-hand
[ "$(head -n 1 "$CALLS")" = "list brain/2026-12-29T0230Z-71-1/" ] || fail "a run by hand does not look at its name first"
[ "$(tail -n 1 "$t/log")" = "::notice::Backup set: 2026-12-29T0230Z-71-1" ] || fail "the run does not end with the name"
# shellcheck disable=SC2016 # the backquotes are text
[ "$(tail -n 1 "$t/summary")" = 'Backup set: `2026-12-29T0230Z-71-1`' ] || fail "the summary does not end with the name"
upload workflow_dispatch 1 $at by-hand-too 72 || fail "a second run by hand in one minute failed"
upload workflow_dispatch 2 $at by-hand-again 71 || fail "a repeat of a run by hand in one minute failed"
upload push 1 $at merge 73 || fail "a run after a merge failed"
upload schedule 2 $at repeated 70 || fail "a repeat of the nightly run failed"
old_run 2026-12-29 "elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age manifest.json"
# Each set is as its own run wrote it.
written 2026-12-29-nightly nightly
written 2026-12-29T0230Z-71-1 by-hand
written 2026-12-29T0230Z-72-1 by-hand-too
written 2026-12-29T0230Z-71-2 by-hand-again
written 2026-12-29T0230Z-73-1 merge
written 2026-12-29T0230Z-70-2 repeated
refused "a second nightly run on one day" schedule 1 $((at + 72000000)) again 74

# Anything at the name is enough to stop, whatever it is.
for f in redis.rdb.gz.age manifest.json other; do
  clean
  mkdir -p "$STORE/$BUCKET/brain/2026-12-29-nightly"; echo part > "$STORE/$BUCKET/brain/2026-12-29-nightly/$f"
  refused "only $f is there" schedule 1 $at nightly
done
# So is every answer that is not a clear, whole, empty list, here for a name with a good set.
clean
upload schedule 1 $at good || fail "setup"
empty='{"success":true,"result":[],"result_info":{"is_truncated":false}}'
unclear=("403 $empty" "404 $empty" "500 $empty" "302 $empty" "000 " "200 " "200 not json" "200 $empty $empty"
  '200 {"success":false,"result":[]}' '200 {"result":[]}' '200 {"success":"true","result":[]}' '200 {"success":true}'
  '200 {"success":true,"result":null}' '200 {"success":true,"result":{}}' '200 {"success":true,"result":""}'
  '200 {"success":true,"result":[],"result_info":{"is_truncated":true}}'
  '200 {"success":true,"result":[],"result_info":{"is_truncated":"true"}}'
  '200 {"success":true,"result":[],"result_info":{"cursor":"more"}}' '200 {"success":true,"result":[]}invalid'
  '200 {"success":true,"result":[],"errors":[{"code":1000,"message":"no"}]}'
  '200 {"success":true,"result":[{"key":"a"}],"result":[]}' '200 {"success":true,"result":[{"\u006bey":"a"}],"result":[]}'
  '200 {"success":true,"errors":[{"code":1000}],"errors":[],"result":[]}' '200 {"success":true,"errors":"no","result":[]}'
  '200 {"success":true,"result":[],"result_info":{"is_truncated":true,"is_truncated":false}}'
  '200 {"success":true,"result":[],"result_info":{"delimited":["brain/"]}}' '200 {"success":true,"result":[],"result_info":[]}'
  '200 {"success":false,"\u0073uccess":true,"result":[]}' '200 [{"success":true,"result":[]}]' '200 {"success":1,"result":[]}')
for LIST in "${unclear[@]}"; do
  export LIST
  refused "answer '$LIST'" schedule 1 $at nightly
  tries=1; case "$LIST" in 000* | 5*) tries=3 ;; esac
  [ "$(grep -c '^list ' "$CALLS")" = "$tries" ] || fail "answer '$LIST': not asked $tries times"
done
refused "an unclear answer, by hand" workflow_dispatch 1 $at by-hand
LIST="200 $empty" LIST_ENDS=28 refused "a list that broke off" schedule 1 $at nightly
[ "$(grep -c '^list ' "$CALLS")" = 3 ] || fail "a list that broke off: not asked three times"
unset LIST
# Bytes that a shell variable or a lenient reader would drop.
LIST_BYTES='{"success":true,"errors":[],"result":[\0000]}' refused "a NUL in the list" schedule 1 $at nightly
LIST_BYTES='{"success":true,"errors":[],"result":[],"messages":["\0377"]}' refused "a list that is not UTF-8" schedule 1 $at nightly
LIST_BYTES='{"success":true,"errors":[],"result":[],"other":NaN}' refused "a list that is not JSON" schedule 1 $at nightly
LIST="503 " LIST_TIMES=2 refused "something is there, after two times no answer" schedule 1 $at nightly
export LIST
yes() { # yes <what>: nothing is there, and it is uploaded
  clean
  upload schedule 1 $at nightly || fail "refused: $1"
}
for LIST in "200 $empty" '200 {"success":true,"result":[]}' \
    '200 {"success":true,"errors":null,"result":[],"result_info":{"cursor":null,"delimited":null}}' \
    '200 {"success":true,"errors":[],"messages":[],"result":[],"result_info":{"cursor":"","delimited":[],"per_page":1000}}'; do
  yes "$LIST"
done
for LIST in "429 " "503 " "000 "; do LIST_TIMES=2 yes "two times '$LIST', then a clear answer"; done
LIST="200 $empty" LIST_ENDS=28 LIST_TIMES=2 yes "a list that broke off twice, then a clear answer"
unset LIST

# --- Reading ----------------------------------------------------------------
# The reader gives the time and the three hashes of a whole manifest, and nothing of any other.
clean
upload schedule 1 $at nightly || fail "setup"
whole="$(jq -c . "$t/work/out/manifest.json")"
manifest() { python3 -I "$root/deploy/hetzner/strict-json.py" manifest "$t/read" >"$t/log" 2>/dev/null; }
echo "$whole" > "$t/read"
manifest || fail "a good manifest was refused"
[ "$(cat "$t/log")" = "$(echo $at; cd "$t/work/out" && sha256sum -- *.age)" ] || fail "not the time and the hashes of the manifest"
a_hash="$(jq -r '.objects[0].sha256' <<<"$whole")"
for edit in 's/^{/{"taken_at_ms":1798518659000,/' 's/^{/{"taken_at_\\u006ds":1798518659000,/' 's/^{/{"objects":[],/' \
    's/"name":/"name":"redis.rdb.gz.age","name":/' "s/\"sha256\":/\"sha256\":\"$a_hash\",\"sha256\":/" 's/"objects":\[/"objects":[5,/' \
    's/"taken_at_ms":/"other":/' 's/"taken_at_ms":\([0-9]*\)/"taken_at_ms":"\1"/' 's/"taken_at_ms":\([0-9]*\)/"taken_at_ms":\1.0/' \
    's/"taken_at_ms":/"taken_at_ms":1/' 's/"taken_at_ms":[0-9]*/"taken_at_ms":-179851145900/' \
    's/"taken_at_ms":[0-9]*/"taken_at_ms":17985114590.5/' 's/redis.rdb/elsa-saas.pgdump/' 's/redis.rdb/other/' \
    "s/$a_hash/${a_hash%?}/" "s/$a_hash/${a_hash%?}G/" "s/\"$a_hash\"/5/" 's/^{/{"other":NaN,/' 's/}$//' 's/^/[/;s/$/]/' 's/$/{}/'; do
  sed "$edit" <<<"$whole" > "$t/read"
  ! cmp -s "$t/read" - <<<"$whole" || fail "the edit '$edit' changes nothing"
  if manifest; then fail "a manifest was accepted after '$edit'"; fi
  [ ! -s "$t/log" ] || fail "something was read from a manifest after '$edit'"
done
for bytes in '\0000' '\0377'; do
  { printf '%s' "${whole%\}}"; printf '%b' ",\"other\":\"$bytes\"}"; } > "$t/read"
  if manifest; then fail "a manifest with the byte $bytes was accepted"; fi
done
got() { rc=0; "$script" get 2026-12-29-nightly "$1" "$t/got" >"$t/log" 2>&1 || rc=$?; [ "$rc" = "$2" ] || fail "get $1: $rc, expected $2"; }
clean
upload schedule 1 $at nightly || fail "setup"
got redis.rdb.gz.age 0
cmp -s "$t/got" "$t/work/out/redis.rdb.gz.age" || fail "get: not the object"
got other.age 3
[ ! -e "$t/got" ] || fail "get leaves a file without an object"
LIST="500 " got other.age 1
# wrangler says "does not exist", the list says otherwise.
BROKEN='*' got redis.rdb.gz.age 1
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
old_run 2026-12-31 "elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age"; echo '{"taken_at_ms": 1798700000000}' > "$sets/2026-12-31/manifest.json"
NOW=1798718400 # 2026-12-31T12:00:00Z
download "" || fail "the newest nightly set was not read"
took 2026-12-29-nightly "an empty input does not take the newest nightly set"
[ "$(grep -c '^get .*/manifest.json$' "$CALLS")" = 3 ] || fail "asked again after a clear answer"
download 2026-12-28-nightly || fail "a set was not read by its name"
took 2026-12-28-nightly "another set than the named nightly one"
download 2026-12-30T0230Z-77-1 || fail "a set was not read by its longer name"
took 2026-12-30T0230Z-77-1 "another set than the longer name"
grep -qx "TAKEN_AT_MS=$((at + 86400000))" "$GITHUB_ENV" || fail "not the time of the named set"
for bad in 2026-12-30T0230Z ../2026-12-29 2026-12-30T9930Z-77-1 $'2026-12-29\n::warning::words'; do
  unread "$bad" "'$bad'"
  [ ! -s "$CALLS" ] || fail "'$bad' reached the bucket"
  if grep -qF -- "${bad##*$'\n'}" "$t/log"; then fail "the input is repeated in the log"; fi
done
for none in 2026-12-27-nightly 2026-12-30T0230Z-78-1 2026-12-29; do unread "$none" "a name without a set" "no complete backup"; done
# A manifest that is there but not good, or no clear answer: never another set, never without it.
for name in "" 2026-12-29-nightly 2026-12-30T0230Z-77-1; do
  f="$sets/${name:-2026-12-29-nightly}/manifest.json"; cp "$f" "$t/kept"
  for text in "" "not json" '{}' "$(cat "$t/kept" "$t/kept")" "$(jq -c '.taken_at_ms = 5' "$t/kept")"; do
    echo "$text" > "$f"; unread "$name" "manifest '$text' of '$name'" "the manifest of .* could not be read"
  done
  cp "$t/kept" "$f"
  BROKEN='*/manifest.json' unread "$name" "unreadable manifest of '$name'" "the manifest of .* could not be read"
  [ "$(grep -c "^get brain/${name:-2026-12-29-nightly}/" "$CALLS")" = 3 ] || fail "an unreadable manifest: not three tries for one set"
  BROKEN='*/manifest.json' BROKEN_TIMES=2 download "$name" || fail "the third try did not count"
  took "${name:-2026-12-29-nightly}" "another set after a second try"
done
# A broken manifest counts for nothing in a later try either.
BROKEN='*/redis.rdb.gz.age' BROKEN_TIMES=1 SPOIL="2 3" unread 2026-12-29-nightly "a manifest broken in later tries" "did not match manifest.json"
BROKEN='*/redis.rdb.gz.age' BROKEN_TIMES=1 SPOIL=2 download 2026-12-29-nightly || fail "a third try with a good manifest did not count"
export SPOIL_WITH='{"taken_at_ms":"","objects":[]}'
SPOIL="1 2 3" unread 2026-12-29-nightly "a manifest with a second document" "the manifest of .* could not be read"
BROKEN='*/redis.rdb.gz.age' BROKEN_TIMES=1 SPOIL="2 3" unread 2026-12-29-nightly "a second document in later tries" "did not match manifest.json"
unset SPOIL_WITH
# Two times in one manifest: nobody can say which one counts.
export SPOIL_EDIT='s/"taken_at":/"taken_at_ms": 1798518659000, "taken_at":/'
SPOIL="1 2 3" unread 2026-12-29-nightly "a manifest with two times" "the manifest of .* could not be read"
BROKEN='*/redis.rdb.gz.age' BROKEN_TIMES=1 SPOIL="2 3" unread 2026-12-29-nightly "two times in later tries" "did not match manifest.json"
unset SPOIL_EDIT
SPOIL="1 2" download 2026-12-29-nightly || fail "a good manifest in the third try did not count"
grep -qx "TAKEN_AT_MS=$at" "$GITHUB_ENV" || fail "not the time of the good manifest"
f="$sets/2026-12-29-nightly/manifest.json"; cp "$f" "$t/kept"
jq '.objects += [5]' "$t/kept" > "$f"
unread 2026-12-29-nightly "a manifest with something else in its list" "the manifest of .* could not be read"
cp "$t/kept" "$f"
# Sets from before these names, of the days before the merge: whole, and read by their date.
clean
mkdir -p "$sets"
upload workflow_dispatch 1 $at by-hand || fail "setup"
for d in 2026-12-30 2026-12-29; do cp -R "$sets/2026-12-29T0230Z-77-1" "$sets/$d"; done
rm -r -- "${sets:?}/2026-12-29T0230Z-77-1"
before="$(stored)"
download "" || fail "the newest plain date was not read"
took 2026-12-30 "without nightly names, not the newest plain date"
# After midnight and the merge, a run from before it is repeated and stopped after its first object ...
old_run 2026-12-31 elsa-desktop.pgdump.gz.age
[ "$(stored | grep -v 2026-12-31)" = "$before" ] || fail "a run from before the merge changed an earlier set"
download "" || fail "no whole set was read beside a part of one"
took 2026-12-30 "a part of a set was read"
unread 2026-12-31 "a part of a set, by its date" "no complete backup"
# ... or stopped over the whole set of another such run: a mixture.
cp -R "$sets/2026-12-30/." "$sets/2026-12-31"
old_run 2026-12-31 elsa-desktop.pgdump.gz.age
unread "" "a mixture" "did not match manifest.json"
unread 2026-12-31 "a mixture, by its date" "did not match manifest.json"
rm -r -- "${sets:?}/2026-12-31"
echo "not json" > "$sets/2026-12-30/manifest.json"
unread 2026-12-30 "a broken manifest of a plain date" "the manifest of .* could not be read"
unread "" "a broken manifest of the newest plain date" "the manifest of .* could not be read"
# Without a manifest there is no set, whatever the name.
for name in 2026-12-29 2026-12-29-nightly 2026-12-29T0230Z-77-1; do
  [ -d "$sets/$name" ] || cp -R "$sets/2026-12-29" "$sets/$name"
  rm -f -- "${sets:?}/$name/manifest.json"
  unread "$name" "'$name' without a manifest" "no complete backup"
done
[ ! -s "$LEAKS" ] || fail "$(head -n 1 "$LEAKS")"
[ -z "$(ls -A "$TMPDIR")" ] || fail "a temporary file was left"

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
  jq -s . > "$RUNS" <<<"$runs"'{"file":"backup-restore-test.yml","event":"workflow_dispatch","createdAt":"'"${RESTORED:-2026-12-27T04:00:00Z}"'","status":"completed","conclusion":"'"${RESTORE:-success}"'","attempt":1,"databaseId":99,"url":"run/99"}'
  : > "$ISSUES"; : > "$ASKED"; : > "$LISTED"; : > "$HUNG"; : > "$SENT"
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
# A nightly run that has not ended is late, not missing, if the night before was good.
queued="schedule 2026-12-29T02:30:00Z queued -"
two_before="schedule 2026-12-27T02:30:00Z completed success"
watch "" "" "$queued" "$before"
watch "" "" "$queued" "schedule 2026-12-28T05:00:00Z completed success"
watch "" "create" "$queued" "$two_before"
watch "" "create" "$queued" "schedule 2026-12-28T02:30:00Z completed failure"
watch "" "create" "$queued"
grep -q "None of the last 20 runs has ended" "$t/log" || fail "the issue does not say that no run has ended"
watch "" "create" "schedule 2026-12-28T23:00:00Z queued -" "$before"
watch "" "create" "schedule 2026-12-28T05:00:00Z queued -" "$two_before"
# The night of today is missing, however late the last good one was.
watch "" "create" "$before"
watch "" "create" "schedule 2026-12-28T03:16:00Z completed success"
watch "" "create" "schedule 2026-12-28T05:00:00Z completed success"
watch "" "create"
# At 03:00, and up to 06:30, the night of today is not due yet.
NOW=1798513200; watch "" "" "$before"
watch "" "create" "schedule 2026-12-28T02:30:00Z completed failure"
watch "" "create" "$two_before"
# ... and a run of that night excuses only itself, not the night before.
watch "" "create" "$queued" "$two_before"
watch "" "" "$queued" "$before"
NOW=1798525799; watch "" "" "$before"
NOW=1798525800; watch "" "create" "$before"
NOW=1798528500
# The restore test: 192 hours, to the second.
RESTORED=2026-12-21T07:15:00Z watch "" "" "$night success"
RESTORED=2026-12-21T07:14:59Z watch "" "create" "$night success"
RESTORE=failure watch "" "create" "$night success"
# The first attempt is asked for only up to the newest run that has ended, three times at most.
watch "" "" "$night success" "$before 2 failure"
[ ! -s "$ASKED" ] || fail "an attempt was asked for without need"
watch "" "" "$night failure 2 success"
[ "$(grep -c . "$ASKED")" = 1 ] || fail "asked again after an answer"
NO_ANSWER=2 watch "" "" "$night failure 2 success"
ENDS=failed watch "" "create" "$night success 2"
grep -q 'The result of run/1 could not be read' "$t/log" || fail "an answer without a result was taken as one"
export NO_ANSWER=99
ENDS=failed watch "" "create" "$night success 2 success" "$before"
grep -q 'The result of run/1 could not be read' "$t/log" || fail "the issue does not name the run that could not be read"
[ "$(grep -c . "$ASKED")" = 3 ] || fail "not asked three times"
ENDS=failed watch "$opened" "comment" "$two_before 2 success"
RESTORE=failure ENDS=failed watch "" $'create\ncreate' "$night success 2 success" "$before"
unset NO_ANSWER
# The list of runs: three tries too, then the same way.
NO_LIST=2 watch "" "" "$night success"
export NO_LIST=99
ENDS=failed watch "" "create" "$night success"
grep -q 'The list of runs .* could not be read' "$t/log" || fail "the issue does not say that the list could not be read"
[ "$(grep -c '^backup.yml' "$LISTED")" = 3 ] || fail "the list was not asked for three times"
ENDS=failed watch "$opened" "comment" "$night success"
RESTORE=failure ENDS=failed watch "" $'create\ncreate' "$night success"
unset NO_LIST
grep -q "^    timeout-minutes: 10$" .github/workflows/backup-watch.yml || fail "the watch may not have the time its calls can take"
# A call that hangs is no answer; the issue is opened, and the other check still runs.
export HANG='run list --workflow backup.yml *'
RESTORE=failure ENDS=failed watch "" $'create\ncreate' "$night success"
grep -q 'The list of runs .* could not be read' "$t/log" || fail "a list that hangs is not reported"
# So is a search for the issue: after the second one it is opened without knowing.
repeat="could not check whether it said this before, so this may be a repeat"
HANG='issue list *Nightly*'
RESTORE=failure ENDS=failed watch "" $'create\ncreate' "$night failure"
[ "$(grep -c "$repeat" "$SENT")" = 1 ] || fail "not one message says that it may be a repeat"
# shellcheck disable=SC2016 # the backquotes are text
grep -q '^::warning::Nightly backup is failing: The last run ended `failure`: run/1' "$t/log" || fail "a problem is not in the log when the issues can't be read"
# Without a problem there is nothing to say; a failed search is still a failure.
ENDS=failed watch "" "" "$night success"
# One late answer hides nothing: everything about the issue is done once more, after a new look.
export HANG HANG_TIMES=1
for HANG in 'issue list *Nightly*' 'issue create *Nightly*'; do
  watch "" "create" "$night failure"
  if grep -q "$repeat" "$SENT"; then fail "one late answer makes a message that may be a repeat"; fi
done
HANG='issue comment *'; watch "$opened" "comment" "$night failure"
HANG='issue close *'; watch "$opened" "close" "$night success"
# What the watch has said about a run is not said again, also when it is read too late once.
# It may stand in the issue itself, in a comment, or in a comment on a later page.
unset HANG HANG_TIMES
with_body() { jq -c --arg b "$1" '.[0].body = $b' <<<"$opened"; }
by() { jq -nc --arg w "$1" --arg b "$2" '[{user: {login: $w}, body: $b}]'; } # one page with one comment
bot="github-actions[bot]"
watch "" "create" "$night failure"; failed="$(cat "$SENT")"
grep -q 'run/1' <<<"$failed" || fail "the message does not name the run"
export COMMENTS HANG="" HANG_TIMES=1
for HANG in none 'api --paginate *'; do
  COMMENTS='[]'; watch "$(with_body "$failed")" "" "$night failure"
  COMMENTS="[$(by "$bot" "$failed")]"; watch "$(with_body other)" "" "$night failure"
  COMMENTS="[$(by someone other),$(by "$bot" "$failed")]"; watch "$(with_body other)" "" "$night failure"
  COMMENTS="[$(by "$bot" "another run")]"; watch "$(with_body other)" "comment" "$night failure"
done
unset HANG HANG_TIMES
# The comment carries the mark itself: the next look finds it.
COMMENTS="[$(by "$bot" "$(cat "$SENT")")]"; watch "$(with_body other)" "" "$night failure"
# What a person writes does not count, not even a copy of the message.
for person in someone github-actions "github-actions-bot"; do
  COMMENTS="[$(by "$person" "$failed")]"; watch "$(with_body other)" "comment" "$night failure"
done
# A mark counts only as the last line, whatever ends that line.
mark="$(tail -n 1 <<<"$failed")"
for text in "$mark"$'\nmore' "> $mark" "$mark and more"; do
  COMMENTS="[$(by "$bot" "$text")]"; watch "$(with_body other)" "comment" "$night failure"
  COMMENTS='[]'; watch "$(with_body "$text")" "comment" "$night failure"
done
COMMENTS="[$(by "$bot" "text"$'\r\n'"$mark"$'\r\n')]"; watch "$(with_body other)" "" "$night failure"
COMMENTS='[[{"user":{"login":"github-actions[bot]"},"body":null},{"user":{"login":"github-actions[bot]"},"body":""}]]'
watch "$(with_body other)" "comment" "$night failure"
# "Could not be read" does not stand for "failed", nor one run for another, nor for a message
# from before the marks. Each is said, once.
COMMENTS='[]'
NO_ANSWER=99 ENDS=failed watch "" "create" "$night failure 2 failure"; unreadable="$(cat "$SENT")"
NO_ANSWER=99 ENDS=failed watch "$(with_body "$unreadable")" "" "$night failure 2 failure"
watch "$(with_body "$unreadable")" "comment" "$night failure 2 failure"
COMMENTS="[$(by "$bot" "$(cat "$SENT")")]"; watch "$(with_body "$unreadable")" "" "$night failure 2 failure"
COMMENTS="[$(by "$bot" "$unreadable")]"; watch "$(with_body "$failed")" "" "$night failure 2 failure"
COMMENTS='[]'
watch "$(with_body "${failed//run\/1/run/12}")" "comment" "$night failure"
# shellcheck disable=SC2016 # the backquotes are text
watch "$(with_body 'The last run ended `failure`: run/1.')" "comment" "$night failure"
NO_LIST=99 ENDS=failed watch "" "create" "$night success"; unreadable="$(cat "$SENT")"
watch "$(with_body "$unreadable")" "comment" "$before"; missing="$(cat "$SENT")"
watch "$(with_body "$missing")" "" "$before"
watch "$(with_body "$missing")" "comment" "$queued"
watch "$(with_body "$(cat "$SENT")")" "" "$queued"
export HANG='api --paginate *'
# If it can't be read twice, the problem is said once and may be a repeat; the watch fails and
# the other check still runs.
RESTORE=failure ENDS=failed watch "$opened" $'comment\ncreate' "$night failure"
[ "$(grep -c . "$HUNG")" = 2 ] || fail "the issue was not read twice"
grep -q '^::warning::Nightly backup is failing: ' "$t/log" || fail "a problem is not in the log when the issue can't be read"
[ "$(grep -c "$repeat" "$SENT")" = 1 ] || fail "not one message says that it may be a repeat"
ENDS=failed watch "$opened" "comment" "$night failure"; said="$(cat "$SENT")"
unset HANG
# The next look finds that message too, and the next good night closes the issue it stands in.
COMMENTS="[$(by "$bot" "$said")]"
watch "$opened" "" "$night failure"
watch "$opened" "close" "schedule 2026-12-29T03:30:00Z completed success" "$night failure"
# The issue found at first is still known when the second search fails, or when only the
# comment itself failed before.
COMMENTS='[]'
for at in "2 3" "3 4"; do
  export HANG='*issue*' HANG_AT="$at"
  ENDS=failed watch "$opened" "comment" "$night failure"
  grep -q "$repeat" "$SENT" || fail "the message does not say that it may be a repeat"
done
# One failed read, then a good one: no repeat.
HANG_AT=2
COMMENTS="[$(by "$bot" "$failed")]"; watch "$opened" "" "$night failure"
COMMENTS='[]'; watch "$opened" "comment" "$night failure"
if grep -q "$repeat" "$SENT"; then fail "one failed read makes a message that may be a repeat"; fi
unset HANG HANG_AT COMMENTS

echo "backup names: all checks passed"
