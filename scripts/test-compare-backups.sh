#!/usr/bin/env bash
# Tests of compare-backups.yml and what it runs: compare-backups.sh and .py, get-backup.sh, quietly.sh.
#
#   test-compare-backups.sh [--docker]
#
# With --docker (CI) made-up stores in real containers go through the whole run, encrypted
# with real age. No secret and no server is used.
set -euo pipefail
cd "$(dirname "$0")/.."
script="$PWD/deploy/hetzner/compare-backups.sh" quietly="$PWD/deploy/hetzner/quietly.sh" wf=.github/workflows/compare-backups.yml
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
t="$(mktemp -d)" made=""
# shellcheck disable=SC2086 # one word per container
trap 'rm -rf -- "${t:?}"; [ -z "$made" ] || docker rm -fv $made >/dev/null 2>&1 || true' EXIT
mkdir "$t/bin" "$t/tmp"
stub() { cat >"$t/bin/$1"; chmod +x "$t/bin/$1"; }
export BUCKET=b BUCKET_DIR="$t/bucket" GET_BACKUP_WAIT=0 WRANGLER="$t/bin/wrangler" COMPARE_DIR="$t/c" RUNNER_TEMP="$t/tmp"
export GITHUB_EVENT_PATH="$t/event.json"
event() { jq -n --arg from "$1" --arg to "$2" --arg report_key "$3" '{inputs: $ARGS.named}' >"$GITHUB_EVENT_PATH"; }

echo "--- the facts"
python3 -B scripts/test-compare-backups.py 2>&1 | tail -n 3
[ "${PIPESTATUS[0]}" -eq 0 ] || fail "the unit tests"

echo "--- the inputs"
age-keygen -o "$t/key" 2>/dev/null
REPORT_KEY="$(age-keygen -y "$t/key")"
event 2026-01-01 2026-01-02 "$REPORT_KEY"
"$script" check >/dev/null || fail "good inputs are refused"
last=q; [ "${REPORT_KEY: -1}" != q ] || last=p
while IFS='|' read -r what from to key; do
  event "$from" "$to" "$key"
  if out="$("$script" check 2>&1)"; then fail "$what: not refused"; fi
  [[ "$out" == "::error::"* ]] || fail "$what: no reason given"
done <<CASES
no key|2026-01-01|2026-01-03|
a private key|2026-01-01|2026-01-03|AGE-SECRET-KEY-1ABC
a mistyped key|2026-01-01|2026-01-03|${REPORT_KEY%?}$last
a bad date|2025-1-1|2026-01-03|$REPORT_KEY
a command as a date|2026-01-01|3\$(id)|$REPORT_KEY
the same day|2026-01-01|2026-01-01|$REPORT_KEY
CASES
event 2026-01-01 2026-01-02 "$REPORT_KEY"

echo "--- the download"
# A bucket in a folder. "wrangler" logs an id, as an error of a store could.
stub wrangler <<'STUB'
#!/usr/bin/env bash
echo "madeup-id 12345" >&2
[ "$WRANGLER_WRITE_LOGS" = false ] || exit 1
case "$1 $2" in
  "r2 object") cp "$BUCKET_DIR/${4#*/brain/}" "$6" ;;
  "kv key") sleep 1; cat "$BUCKET_DIR/log.json" ;;
esac
STUB
manifest() { # manifest <date> <taken_at_ms>
  (cd "$BUCKET_DIR/$1"
    # shellcheck disable=SC2046 # two words per file
    jq -n --argjson ms "$2" '{taken_at_ms: $ms, objects: [$ARGS.positional as $a | range(0; $a | length; 2) | {name: $a[. + 1], sha256: $a[.]}]}' \
      --args $(sha256sum -- *.age | tr -d '*') >manifest.json)
}
for day in 01 02; do
  mkdir -p "$BUCKET_DIR/2026-01-$day"
  for f in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do echo "$f $day" >"$BUCKET_DIR/2026-01-$day/$f.gz.age"; done
  manifest "2026-01-$day" 1767229200000
done
echo '[]' >"$BUCKET_DIR/log.json"
before="$(date +%s)"
[ "$("$script" download 2>&1)" = "Download finished." ] || fail "a good download"
cmp -s "$BUCKET_DIR/2026-01-02/redis.rdb.gz.age" "$t/c/work/to/enc/redis.rdb.gz.age" || fail "the download differs"
listed="$(cat "$t/c/work/deletion-log.time")"
if [ "$listed" -lt "${before}000" ] || [ "$listed" -ge "$(date +%s)000" ]; then fail "the time is not that of the start of the listing"; fi
rm -r -- "${t:?}/c"; rm "$BUCKET_DIR/log.json"
echo changed >>"$BUCKET_DIR/2026-01-01/redis.rdb.gz.age"; manifest 2026-01-02 5
out="$("$script" download 2>&1)"
[ "$(grep -c 'One of the backups is missing' <<<"$out")" = 2 ] || fail "a changed file or a manifest without a time is taken"
grep -q 'The deletion log could not be read' <<<"$out" || fail "a log that is not there"
if grep -qE 'madeup|[0-9]' <<<"$out"; then fail "the download shows an output"; fi
if [ -e "$t/c/work/from/manifest.json" ] || [ -e "$t/c/work/deletion-log.json" ]; then fail "a part that failed is used"; fi

echo "--- the wrapper"
if command -v timeout >/dev/null; then
  step() { PATH="$t/bin:$PATH" "$quietly" "$@" 2>&1; }
  [ "$(step 1 sh -c 'echo madeup; echo madeup >&2; echo Download finished.')" = "Download finished." ] || fail "a step that works"
  [ -z "$(step 1 echo "Download finished. 5")" ] || fail "more than the sentence is shown"
  [ "$(step 1 sh -c 'echo madeup; exit 7')" = "::error::The step failed." ] || fail "a step that fails"
  [ "$(step 0.02 sh -c 'echo madeup; exec sleep 60')" = "::error::The step took too long." ] || fail "a step that hangs"
  for signal in INT TERM; do
    # Python, because a shell hands "ignore INT" on to what it starts in the background.
    out="$(python3 - "$quietly" "$signal" "$t/started" <<'PY'
import os, signal, subprocess, sys, time
p = subprocess.Popen([sys.argv[1], "1", "sh", "-c", 'echo $$ madeup; echo $$ > "$1.new"; mv "$1.new" "$1"; exec sleep 60', "sh", sys.argv[3]], stdout=-1, stderr=-2, text=True,
                     preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
while not os.path.exists(sys.argv[3]): time.sleep(0.05)
p.send_signal(getattr(signal, "SIG" + sys.argv[2]))
print(p.communicate(timeout=20)[0], end="")
try: os.kill(int(open(sys.argv[3]).read()), 0); print("it goes on")
except ProcessLookupError: pass
os.remove(sys.argv[3])
PY
)"
    [ "$out" = "::error::The step was stopped." ] || fail "a step that is stopped ($signal): $out"
  done
  [ -z "$(ls "$t/tmp")" ] || fail "the output of a step is left"
  printf '#!/bin/sh\nexit 1\n' | stub rm
  if out="$(step 1 echo "Download finished.")"; then fail "an output that stays is no failure"; fi
  [ "$out" = $'Download finished.\n::error::The output of the step could not be removed.\n::error::The step failed.' ] || fail "an output that stays: $out"
  rm -- "$t/bin/rm" "$t"/tmp/step.*
else
  echo "skipped: there is no timeout here"
fi
programs=(deploy/hetzner/compare-backups.{sh,py} deploy/hetzner/get-backup.sh)
grep -ohE '"::(error|warning)::[^"$]+"|echo "[A-Z][^"$]+\."|print\("[^"]+' "${programs[@]}" | sed -E 's/^(echo |print\()//; s/"//g' >"$t/sentences"
sed -nE 's/.*missing "([^"]+)".*/::warning::\1/p' "${programs[@]}" >>"$t/sentences"
[ "$(wc -l <"$t/sentences")" -ge 25 ] || fail "too few sentences found"
while IFS= read -r sentence; do
  grep -qxF "  \"$sentence\"" "$quietly" || fail "the wrapper does not know: $sentence"
done <"$t/sentences"

echo "--- the clean-up"
stub docker <<'STUB'
#!/usr/bin/env bash
echo "madeup-id 12345" >&2
case "$DOCKER $1 $2" in
  down* | "blind-ps ps "* | "blind-volume volume ls" | "blind-image image ls") exit 1 ;;
  "ps ps "* | "volume volume ls" | "image image ls") echo madeup-left ;;
esac
STUB
clean_with() { # clean_with <what docker does> <what it must say>
  mkdir -p "$t/c/work/from" "$t/c/out"; echo kept >"$t/c/out/report.md.age"
  local rc=0 out
  out="$(DOCKER="$1" PATH="$t/bin:$PATH" "$script" clean 2>&1)" || rc=1
  [ "$rc $out" = "$2" ] || fail "the clean-up when Docker is $1: $out"
  if [ -e "$t/c/work" ] && [ "$1" != rm ]; then fail "the files stay when Docker is $1"; fi
  [ -s "$t/c/out/report.md.age" ] || fail "the report is gone"
}
clean_with fine "0 Everything but the encrypted report is removed."
for how in down blind-ps blind-volume blind-image; do clean_with "$how" "1 ::error::It could not be seen whether the containers are removed."; done
for how in ps volume image; do clean_with "$how" "1 ::error::Not every container could be removed."; done
printf '#!/bin/sh\nexit 1\n' | stub rm
clean_with rm "1 ::error::Not every file could be removed."
rm -- "$t/bin/rm" "$t/bin/docker"; rm -r -- "${t:?}/c"

echo "--- the workflow"
for line in "    if: github.ref == 'refs/heads/main'" "    environment: production" "        if: always()" "          retention-days: 1" \
  "          path: \${{ runner.temp }}/compare/out/report.md.age"; do
  [ "$(grep -cxF -- "$line" "$wf")" = 1 ] || fail "the workflow has no, or more than one:$line"
done
if grep -nE 'inputs\.|github\.event' "$wf"; then fail "an input is shown, or used in a command"; fi
if grep -n 'apt-get' "$wf" | grep -vF '; } >/dev/null 2>&1 ||'; then fail "an installation shows its output"; fi
[ "$(grep -cE '^ +(run: )?(COMPARE_DIR=\S+ )?exec deploy/hetzner/quietly\.sh [0-9]+ deploy/hetzner/compare-backups\.sh [a-z_]+$' "$wf")" = 5 ] \
  || fail "a step does not go through the wrapper"
if grep -nE 'HETZNER_|ssh ' "$wf"; then fail "the workflow gets to the server"; fi
if grep -nE 'set -[a-z]*x|xtrace' "$wf" deploy/hetzner/{compare-backups,get-backup,quietly}.sh; then fail "commands are shown"; fi
job="$(sed -n '/^  compare-backups:/,/^  [a-z-]*:$/p' .github/workflows/ci.yml)"
if [ -z "$job" ] || grep -nE 'secrets|environment:|vars\.' <<<"$job"; then fail "no CI job, or it sees a secret"; fi

if [ "${1:-}" = --docker ]; then
  echo "--- the whole run, with real stores"
  age-keygen -o "$t/nightly" 2>/dev/null
  pack() { gzip | age -r "$(age-keygen -y "$t/nightly")" >"$BUCKET_DIR/2026-01-$1/$2.gz.age"; } # pack <day> <file>
  wait_for() { for _ in $(seq 90); do if "$@" >/dev/null 2>&1; then return 0; fi; sleep 1; done; fail "no answer: $*"; exit 1; }
  now="$(date +%s)" active='dev:{madeup-t/madeup-s}:active' p=tamma:brain:v1:
  # The listing is made ten minutes later than it is.
  # shellcheck disable=SC2016 # expanded there
  printf '#!/bin/sh\nif [ "$*" = +%%s ]; then echo $(($(/usr/bin/date +%%s) + 600)); else exec /usr/bin/date "$@"; fi\n' | stub date
  echo "[{\"name\": \"erase/$((now + 1))000/madeup-t/madeup-s\"}]" >"$BUCKET_DIR/log.json"
  made="compare-test-db compare-test-redis"
  docker run -d --name compare-test-db --network none -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=elsa postgres:16-alpine >/dev/null
  docker run -d --name compare-test-redis --network none redis:7.4-alpine >/dev/null
  wait_for docker exec compare-test-db psql -h 127.0.0.1 -U elsa -c "select 1" # only the real server listens there
  wait_for docker exec compare-test-redis redis-cli PING
  sql() { docker exec -i compare-test-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa; }
  key() { docker exec compare-test-redis redis-cli "$@" >/dev/null; }
  save() { # save <day> <taken, in seconds>
    local pool
    for pool in desktop saas; do docker exec compare-test-db pg_dump -U elsa -d elsa -Fc -Z0 | pack "$1" "elsa-$pool.pgdump"; done
    key SAVE; docker exec compare-test-redis cat /data/dump.rdb | pack "$1" redis.rdb
    manifest "2026-01-$1" "${2}000"
  }
  run() { # run <name>: to report.md
    : >"$t/public"
    for step in check download read_all report clean; do
      BACKUP_AGE_PRIVATE_KEY="$(cat "$t/nightly")" PATH="$t/bin:$PATH" "$quietly" 10 "$script" "$step" >>"$t/public" 2>&1 || fail "$1: $step failed"
    done
    echo "$1:"; sed 's/^/  /' "$t/public"
    if grep -nE 'madeup|[0-9]' "$t/public"; then fail "$1: an id or a number is public"; fi
    [ "$(cd "$t/c" && find . -type f)" = ./out/report.md.age ] || fail "$1: files are left"
    if { docker ps -a --format '{{.Names}}'; docker volume ls -q; } | grep -E '^compare-(from|to)-'; then fail "$1: containers or volumes are left"; fi
    age -d -i "$t/key" "$t/c/out/report.md.age" >"$t/report.md" || fail "$1: the report does not open"
    if grep -n madeup "$t/report.md"; then fail "$1: an id is in the report"; fi
  }
  reported() { grep -qxF -- "| $1 |" "$t/report.md" || fail "the report has no line: $1"; }

  sql <<'SQL'
create schema "Elsa";
create table "Elsa"."WorkflowInstances" ("Id" text primary key, "ParentWorkflowInstanceId" text, "Status" text, "CreatedAt" timestamptz, "UpdatedAt" timestamptz, "Data" text);
insert into "Elsa"."WorkflowInstances" select 'madeup-' || n, null, 'Running', now() - interval '200 h', now() - interval '50 h', '{"note": "a\u0000b", "properties":
  {"Tamma:BrainCell:TenantId": "madeup-t", "Tamma:BrainCell:SeatId": "madeup-s", "Tamma:BrainCell:Directive": "{\"kind\": \"await_human\"}"}}' from generate_series(1, 3) n;
create table "Elsa".tamma_brain_run_claims (instance_id text primary key, generation bigint not null, updated_at timestamptz not null);
insert into "Elsa".tamma_brain_run_claims select 'madeup-' || n, n, now() - interval '8 days' from generate_series(1, 4) n;
create table "Elsa"."Bookmarks" ("Id" text primary key, "WorkflowInstanceId" text);
insert into "Elsa"."Bookmarks" values ('madeup-b1', 'madeup-1'), ('madeup-b2', 'madeup-2');
create table "Elsa"."ActivityExecutionRecords" ("Id" text primary key, "WorkflowInstanceId" text);
create table "Elsa"."WorkflowExecutionLogRecords" ("Id" text primary key, "WorkflowInstanceId" text);
create table "Elsa"."Pairs of ""two""" (a int, b text, primary key (b, a));
insert into "Elsa"."Pairs of ""two""" values (1, 'madeup |'), (2, 'madeup |');
create table "Elsa"."Loose" (a text);
insert into "Elsa"."Loose" values ('madeup');
create table "Elsa"."Noted" (note text, id text, primary key (id) include (note));
insert into "Elsa"."Noted" values ('madeup', 'madeup');
SQL
  key HSET "$p$active" madeup-d1 x madeup-d2 x
  key SET "${p}dpop:0a" x PX 3000
  key SET "${p}madeup odd" x
  save 01 "$now"
  sql <<'SQL'
delete from "Elsa"."WorkflowInstances" where "Id" <> 'madeup-3';
delete from "Elsa"."Bookmarks" where "Id" = 'madeup-b1';
update "Elsa".tamma_brain_run_claims set generation = 9, updated_at = now() where instance_id = 'madeup-1';
delete from "Elsa".tamma_brain_run_claims where instance_id = 'madeup-4';
delete from "Elsa"."Pairs of ""two""" where a = 1;
update "Elsa"."Noted" set note = 'madeup too';
SQL
  key HDEL "$p$active" madeup-d1
  key SADD "$p${active%active}revoked" madeup-d1
  key DEL "${p}madeup odd"
  sleep 4
  save 02 "$((now + 1))"
  run "every kind of thing"
  for pool in desktop saas; do
    reported "$pool | 3 | 1 | 1 | 2 | 0"
    reported "$pool | Running | no | 46 h or more | 166 h or more | await_human | yes | higher number | no | 1"
    reported "$pool | Running | no | 46 h or more | 166 h or more | await_human | yes | same number | yes | 1"
    reported "$pool | 7 days or more | no | no | 1"
    reported "$pool | Elsa.Bookmarks | yes | no | 1"
    reported "$pool | Elsa.Pairs of \"two\" | no column for it | - | 1"
    reported "$pool | Elsa.Noted | 1 | 1 | 1 | 0 | 0"
    reported "$pool | Elsa.Loose | 1 | 1 | - | - | -"
  done
  reported "2 | 1 | 1 | 1 | 0"
  reported "none | yes | yes | 1"
  # By now that key is over: only a Redis with an early clock still has it.
  reported "\`dpop:<hex>\` | passed | names no seat | 1"
  reported "\`other\` | none | names no seat | 1"

  # A whole file with a key that expired in 1999, and a dump that is none.
  python3 -c 'import struct, sys
s = lambda b: bytes([len(b)]) + b
sys.stdout.buffer.write(b"REDIS0011\xfa" + s(b"ctime") + s(sys.argv[1].encode()) + b"\xfe\x00\xfb\x01\x01\xfc" + struct.pack("<q", 940000000000)
                        + b"\x00" + s(b"tamma:brain:v1:dpop:0a") + s(b"x") + b"\xff" + bytes(8))' "$now" >"$t/1999.rdb"
  docker run --rm -i --network none --entrypoint sh redis:7.4-alpine -c 'cat > /tmp/x; redis-check-rdb /tmp/x' <"$t/1999.rdb" | grep -q '1 keys read' || fail "the file of 1999 is not whole"
  pack 02 redis.rdb <"$t/1999.rdb"
  echo "no dump" | pack 02 elsa-saas.pgdump
  manifest 2026-01-02 "$((now + 1))000"
  run "two parts that cannot be read"
  reported "desktop | 3 | 1 | 1 | 2 | 0"
  reported "saas | 3 | could not be read | - | - | -"
  grep -qx 'Redis could not be compared. Nothing of it is counted.' "$t/report.md" || fail "a key that expired in 1999 goes without a word"
fi

if [ "$failures" -gt 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "compare-backups: all checks passed"
