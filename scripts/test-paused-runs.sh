#!/usr/bin/env bash
# Checks deploy/hetzner/paused-runs.sh with a stub docker: the SQL it sends,
# how it asks (no password, the pool's own database container), what it
# prints for each answer, which engine it takes each cell image to have, and
# that it never fails. Also checks that the
# deploy workflow runs it before the cells are recreated, and that the compose
# file has the databases it asks.
#
#   test-paused-runs.sh [--postgres]
#
# With --postgres (CI), it also runs the SQL on a real postgres:16-alpine,
# with the columns of Elsa 3.5.3's "Elsa"."WorkflowInstances".
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/paused-runs.sh"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin"
# The stub records its arguments and stdin, then answers as STUB_ANSWER says;
# the question about engines, in files of its own, as STUB_NEWER says.
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$STUB_DIR/argv.$$"
cat > "$STUB_DIR/stdin.$$"
question="" answer="$STUB_ANSWER"
if grep -q RequiresEngine "$STUB_DIR/stdin.$$"; then question=-newer answer="${STUB_NEWER:-}"; fi
mv "$STUB_DIR/argv.$$" "$STUB_DIR/argv$question"; mv "$STUB_DIR/stdin.$$" "$STUB_DIR/stdin$question"
case "$answer" in
  fail) echo "service \"elsa-x-db\" is not running" >&2; exit 1 ;;
  hang) sleep 1; exit 124 ;;
  ignore-term) trap '' TERM; exec sleep 60 ;;
  *) printf '%b' "$answer" ;;
esac
STUB
# Records its arguments and runs the command without a limit. The real
# coreutils timeout is tested below, where there is one.
cat > "$stub/bin/timeout" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$1" "$2" > "$STUB_DIR/timeout-argv"
shift 2
exec "$@"
STUB
chmod +x "$stub/bin/docker" "$stub/bin/timeout"

# The .env next to the compose file names the images, as on the host.
compose="$stub/docker-compose.cells.yml"
newer_line='^runs needing a newer engine: '

# run <answer> <pool>...: the script's output with the stub answering.
run() {
  local answer="$1"; shift
  rm -f "$stub/argv" "$stub/stdin" "$stub/argv-newer" "$stub/stdin-newer"
  local status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER="$answer" PATH="$stub/bin:$PATH" \
    bash "$script" "$compose" "$@" 2>&1)" || status=$?
  [ "$status" -eq 0 ] || fail "exit $status for answer '$answer'"
}

# expect <name> <answer> <expected output> <pool>...: the paused and running
# lines. Every pool also has one line about engines (expect_newer, below).
expect() {
  local name="$1" answer="$2" want="$3"; shift 3
  run "$answer" "$@"
  printf -- '--- %s\n%s\n' "$name" "$OUT"
  [ "$(grep -v "$newer_line" <<<"$OUT")" = "$want" ] || fail "$name: got [$OUT], want [$want]"
  [ "$(grep -c "$newer_line" <<<"$OUT")" = "$#" ] || fail "$name: not one engine line per pool: [$OUT]"
}

want_sql='select count(*) filter (where "SubStatus" = '\''Suspended'\''), count(*) filter (where "SubStatus" <> '\''Suspended'\'') from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null;'

expect "counts" '3|1\n' $'paused runs: saas 3\nrunning runs: saas 1' saas
[ "$(cat "$stub/stdin")" = "$want_sql" ] || fail "SQL sent: $(cat "$stub/stdin")"
# SIGTERM after 25s, then SIGKILL 5s later: a hard cap of 30s.
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "timeout arguments: $(cat "$stub/timeout-argv")"
# shellcheck disable=SC2016 # literal: the container expands them
want_argv='compose
-f
COMPOSE
exec
-T
-e
PGOPTIONS=-c default_transaction_read_only=on -c statement_timeout=15000
elsa-saas-db
sh
-c
exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"'
want_argv="${want_argv/COMPOSE/$compose}"
[ "$(cat "$stub/argv")" = "$want_argv" ] || fail "docker arguments: $(cat "$stub/argv")"
if grep -qiE 'password|PGPASS|-W' "$stub/argv"; then fail "a password on the command line"; fi

expect "zero, with a CRLF and spaces" ' 0 | 0 \r\n' $'paused runs: desktop 0\nrunning runs: desktop 0' desktop
expect "both pools" '12|0\n' $'paused runs: desktop 12\nrunning runs: desktop 0\npaused runs: saas 12\nrunning runs: saas 0' desktop saas
[ "$(sed -n 8p "$stub/argv")" = "elsa-saas-db" ] || fail "second pool asked the wrong database"
expect "database not running" fail $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "empty answer" '' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "timed out" hang $'paused runs: saas unknown\nrunning runs: saas unknown' saas

# Anything but two counts is never printed: no ids, no names, no errors.
expect "rows instead of counts" 'abc-123|Suspended\nsecret|x\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "two rows" '1|2\n3|4\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "an error on stdout" 'ERROR:  relation "Elsa.WorkflowInstances" does not exist\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "a negative count" '-1|2\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "a huge count" '12345678901|2\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "three columns" '1|2|3\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
# Spaces and CRs are trimmed around a field, never joined inside one.
expect "a space and a CR inside the fields" '1 2|3\r4\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "tabs around the fields" '\t5\t|\t6\t\n' $'paused runs: saas 5\nrunning runs: saas 6' saas
expect "an empty field" '|4\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas
expect "a sign" '+1|4\n' $'paused runs: saas unknown\nrunning runs: saas unknown' saas

# --- Open runs that need a newer engine than the image being deployed.
# newer <name> <answer to the engine question> <expected count> <.env lines>
newer() {
  local name="$1" want="$3"
  printf '%b' "$4" > "$stub/.env"
  export STUB_NEWER="$2"
  run '3|1\n' saas
  unset STUB_NEWER
  rm -f "$stub/.env"
  printf -- '--- %s\n%s\n' "$name" "$OUT"
  [ "$OUT" = $'paused runs: saas 3\nrunning runs: saas 1\nruns needing a newer engine: saas '"$want" ] \
    || fail "$name: got [$OUT], want $want"
}
image=ghcr.io/tam-ma/tamma-elsa
live="TAMMA_ELSA_SAAS_IMAGE=$image:sha-7b9904a\n"
# newer_sql <engine>
newer_sql() {
  # shellcheck disable=SC1003 # the SQL has backslashes in quotes, and escapes no quote
  printf '%s' 'select count(*) filter (where case when engine ~ '\''^[0-9]{1,9}$'\'' then engine::int > '"$1"' else false end), count(*) filter (where kind is distinct from '\''object'\'' or props <> '\''object'\'') from (select json_typeof(state) as kind, json_typeof(state -> '\''properties'\'') as props, state -> '\''properties'\'' ->> '\''Tamma:BrainCell:RequiresEngine'\'' as engine from (select replace(replace("Data", '\''\\'\'', '\''//'\''), '\''\u0000'\'', '\'' '\'')::json as state from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null) states) open_runs;'
}
newer "engine 27" '2|0\n' 2 "$live"
[ "$(cat "$stub/stdin-newer")" = "$(newer_sql 27)" ] || fail "engine SQL sent: $(cat "$stub/stdin-newer")"
[ "$(cat "$stub/argv-newer")" = "$want_argv" ] || fail "engine question asked another way: $(cat "$stub/argv-newer")"
newer "none" ' 0 | 0 \r\n' 0 "$live"
newer "the image for both pools" '1|0\n' 1 "TAMMA_ELSA_SAAS_IMAGE=\nTAMMA_ELSA_SERVER_IMAGE=$image:sha-6ddd6c0\n"
[ "$(cat "$stub/stdin-newer")" = "$(newer_sql 25)" ] || fail "the shared image was not used"
# --engine-of returns the approved engine for listed tags and empty for unlisted / b1be75c.
[ "$(bash "$script" --engine-of "$image:sha-7b9904a")" = "27" ] || fail "--engine-of missed 7b9904a"
[ "$(bash "$script" --engine-of "$image:sha-a9aad36")" = "29" ] || fail "--engine-of missed a9aad36"
[ "$(bash "$script" --engine-of "$image:sha-f246727")" = "29" ] || fail "--engine-of missed f246727"
[ -z "$(bash "$script" --engine-of "$image:sha-99a7ecd")" ] || fail "--engine-of must not keep superseded 99a7ecd"
[ -z "$(bash "$script" --engine-of "$image:sha-666bd48")" ] || fail "--engine-of must not keep superseded 666bd48"
[ -z "$(bash "$script" --engine-of "$image:sha-b1be75c")" ] || fail "--engine-of must not list b1be75c"
[ "$(bash "$script" --engine-of "$image:sha-a9aad36f6abba0a01efd943c667fa50d15798d24")" = "29" ] || fail "--engine-of missed the full commit of a9aad36"
[ "$(bash "$script" --engine-of "$image:sha-f2467278282cf4e98f2c6a87ac831cf4182735e1")" = "29" ] || fail "--engine-of missed the full commit of f246727"
[ -z "$(bash "$script" --engine-of "$image:sha-a9aad36000000000000000000000000000000000")" ] || fail "--engine-of took another commit for a9aad36"
[ -z "$(bash "$script" --engine-of "$image:sha-deadbee")" ] || fail "--engine-of must not list unknown sha"
newer "a full commit in the tag" '1|0\n' 1 "TAMMA_ELSA_SAAS_IMAGE=$image:sha-bb8d481e5946790b64e170b0e479a75145fe9fc2\n"
newer "a run whose state is not one" '1|1\n' unknown "$live"
newer "a run that is not JSON" 'ERROR:  invalid input syntax for type json\n' unknown "$live"
newer "the question fails" fail unknown "$live"
newer "the question times out" hang unknown "$live"
newer "rows instead of counts" 'abc-123|x\n' unknown "$live"
newer "no answer" '' unknown "$live"
# An image whose engine is not known is never asked about.
for env in "" "TAMMA_ELSA_SAAS_IMAGE=$image:sha-0000000\n" "TAMMA_ELSA_SAAS_IMAGE=$image:main\n" \
  "TAMMA_ELSA_SAAS_IMAGE=$image:sha-bb8d4810\n" "TAMMA_ELSA_DESKTOP_IMAGE=$image:sha-bb8d481\n"; do
  newer "image not known: ${env:-no .env line}" '7|0\n' unknown "$env"
  [ ! -e "$stub/stdin-newer" ] || fail "asked without an engine: $env"
done
# Each pool has its own image.
printf 'TAMMA_ELSA_DESKTOP_IMAGE=%s:sha-f7aced7\nTAMMA_ELSA_SAAS_IMAGE=%s:sha-other\n' "$image" "$image" > "$stub/.env"
STUB_NEWER='4|0\n' run '3|1\n' desktop saas
rm -f "$stub/.env"
[ "$(grep "$newer_line" <<<"$OUT")" = $'runs needing a newer engine: desktop 4\nruns needing a newer engine: saas unknown' ] \
  || fail "two images: $OUT"
[ "$(cat "$stub/stdin-newer")" = "$(newer_sql 20)" ] || fail "desktop's engine was not used"
# A database that does not answer the first question is not asked a second one.
printf '%b' "$live" > "$stub/.env"
STUB_NEWER='4|0\n' run fail saas
rm -f "$stub/.env"
[ "$OUT" = $'paused runs: saas unknown\nrunning runs: saas unknown\nruns needing a newer engine: saas unknown' ] || fail "database down: $OUT"
[ ! -e "$stub/stdin-newer" ] || fail "asked a database that is down again"
# Every cell image CI tests has its engine in the script, as CI names it.
engine_of() { sed -nE "s/^  $1\) echo ([0-9]+) ;;.*/\1/p" "$script"; }
# There may be no "engine" entry: none is there while no newer cell waits for its move.
while read -r engine sha; do
  [ "$(engine_of "${sha:0:7}")" = "$engine" ] || fail "$script does not say sha-${sha:0:7} has engine $engine"
done < <(sed -nE 's/^ +- name: engine ([0-9]+), ([0-9a-f]{8})$/\1 \2/p' .github/workflows/ci.yml)
live_sha="$(sed -nE 's/^ +- name: live sha-([0-9a-f]{7})$/\1/p' .github/workflows/ci.yml)"
[ -n "$live_sha" ] && [ -n "$(engine_of "$live_sha")" ] || fail "$script does not know the live image's engine"

# The hard cap holds when the command ignores SIGTERM: it is killed, and the
# pool prints unknown. Needs coreutils timeout (the deploy host has it).
real_timeout="$(command -v timeout gtimeout 2>/dev/null | grep -v "^$stub/" | head -n1 || true)"
if [ -n "$real_timeout" ] && "$real_timeout" --kill-after=1s 5s true 2>/dev/null; then
  mkdir -p "$stub/hard"
  cp "$stub/bin/docker" "$stub/hard/docker"
  if [ "$(basename "$real_timeout")" != timeout ]; then ln -s "$real_timeout" "$stub/hard/timeout"; fi
  started=$SECONDS status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER=ignore-term PAUSED_RUNS_TIMEOUT=1s PAUSED_RUNS_KILL_AFTER=1s \
    PATH="$stub/hard:$PATH" bash "$script" "$compose" saas 2>&1)" || status=$?
  took=$((SECONDS - started))
  printf -- '--- ignores SIGTERM (%ss)\n%s\n' "$took" "$OUT"
  [ "$status" -eq 0 ] || fail "ignores SIGTERM: exit $status"
  [ "$OUT" = $'paused runs: saas unknown\nrunning runs: saas unknown\nruns needing a newer engine: saas unknown' ] || fail "ignores SIGTERM: $OUT"
  [ "$took" -le 10 ] || fail "ignores SIGTERM: took ${took}s, the cap is 2s"
elif [ -n "${CI:-}" ]; then
  fail "coreutils timeout is needed in CI"
else
  echo "--- no coreutils timeout: the hard cap is checked in CI only"
fi
# Durations other than <N>s are not used.
run '1|2\n' saas
STUB_DIR="$stub" STUB_ANSWER='1|2\n' PAUSED_RUNS_TIMEOUT='1;x' PATH="$stub/bin:$PATH" \
  bash "$script" "$compose" saas >/dev/null 2>&1 || fail "a bad duration fails the script"
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "a bad duration was used: $(cat "$stub/timeout-argv")"
expect "a pool that is not a name" '1|2\n' $'paused runs: <invalid> unknown\nrunning runs: <invalid> unknown' 'saas;rm'
[ ! -e "$stub/argv" ] || fail "asked a database for an invalid pool"

# The deploy runs it on the host, before the cells are recreated, and never
# stops on it.
wf=".github/workflows/deploy-hetzner.yml"
count_line="$(grep -nF 'bash paused-runs.sh docker-compose.cells.yml desktop saas </dev/null || true' "$wf" | cut -d: -f1 || true)"
up_line="$(grep -nE 'up( --pull never)? -d --remove-orphans --wait' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$count_line" ]; then
  fail "the deploy does not run paused-runs.sh"
elif [ -z "$up_line" ] || [ "$count_line" -ge "$up_line" ]; then
  fail "the deploy counts runs after the cells are recreated"
fi
# Copied on its own: a failed upload of this diagnostic never stops the
# deploy, and the host then says so instead of running an old copy.
grep -qE '^ +deploy/docker-compose\.cells\.yml "\$\{TARGET\}:(\$\{STAGE_DIR\}|/opt/tamma-brain/deploy)/docker-compose\.cells\.yml"$' "$wf" \
  || fail "the compose file is not copied on its own"
# shellcheck disable=SC2016 # a literal ${TARGET}
[ "$(grep -c 'paused-runs\.sh "\${TARGET}' "$wf")" = 1 ] || fail "paused-runs.sh is not copied exactly once"
grep -qE '^ +deploy/hetzner/paused-runs\.sh "\$\{TARGET\}:(\$\{STAGE_DIR\}|/opt/tamma-brain/deploy)/paused-runs\.sh"; then$' "$wf" \
  || fail "the copy of paused-runs.sh is not guarded"
grep -qF "PAUSED_RUNS_UPLOADED='\$PAUSED_RUNS_UPLOADED' bash -s" "$wf" || fail "the host is not told whether the script was uploaded"
grep -qF 'echo "paused runs: unknown (script not uploaded)"' "$wf" || fail "no message when the script was not uploaded"

# The databases it asks, as the compose file names them.
if command -v yq >/dev/null 2>&1; then
  for pool in desktop saas; do
    db="$(yq -r ".services.\"elsa-$pool-db\".environment | .POSTGRES_USER + \"/\" + .POSTGRES_DB" deploy/docker-compose.cells.yml)"
    [ "$db" = "elsa/elsa" ] || fail "elsa-$pool-db: user/database $db"
  done
elif [ -n "${CI:-}" ]; then
  fail "yq is needed in CI"
else
  echo "--- yq not installed: the compose databases are checked in CI only"
fi

# The SQL on a real Postgres, with Elsa's table and text enums.
if [ "${1:-}" = "--postgres" ]; then
  name="paused-runs-test-$$"
  real_docker="$(command -v docker)"
  trap 'rm -rf "$stub"; "$real_docker" rm -f "$name" >/dev/null 2>&1 || true' EXIT
  "$real_docker" run -d --name "$name" -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa \
    -e POSTGRES_PASSWORD=not-a-secret-test-only postgres:16-alpine >/dev/null
  # Postgres's first-run init server listens on the socket only; the real
  # server is up once TCP answers.
  ready=""
  for _ in $(seq 1 60); do
    if "$real_docker" exec "$name" pg_isready -h 127.0.0.1 -U elsa -d elsa >/dev/null 2>&1; then ready=1; break; fi
    sleep 1
  done
  [ -n "$ready" ] || fail "Postgres did not start"
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
create schema "Elsa";
create table "Elsa"."WorkflowInstances" (
  "Id" text primary key, "DefinitionId" text not null, "Status" text not null,
  "SubStatus" text not null, "ParentWorkflowInstanceId" text, "Data" text);
-- "Data" as Elsa 3.5.3's workflow state serializer writes it (not compressed).
-- One engine is a text inside another property, one run holds a \u0000.
insert into "Elsa"."WorkflowInstances" values
  ('r1', 'desktop-coding', 'Running', 'Suspended', null, '{"$id":"1","status":"Running","properties":{"Tamma:BrainCell:RequiresEngine":"22","other":"a \u0000 b"}}'),
  ('r2', 'desktop-issue-cycle', 'Running', 'Suspended', null, '{"properties":{"Tamma:BrainCell:RequiresEngine":"16","other":"\u0022Tamma:BrainCell:RequiresEngine\u0022:\u002299\u0022"}}'),
  ('c1', 'desktop-subtask', 'Running', 'Suspended', 'r2', '{"properties":{"Tamma:BrainCell:RequiresEngine":"22"}}'),
  ('r3', 'desktop-triage', 'Running', 'Executing', null, '{"properties":{"Tamma:BrainCell:RequiresEngine":"17"}}'),
  ('r4', 'desktop-debug', 'Running', 'Pending', null, '{"properties":{"Tamma:BrainCell:RequiresEngine":"not a number"}}'),
  ('r5', 'desktop-coding', 'Finished', 'Finished', null, '{"properties":{"Tamma:BrainCell:RequiresEngine":"22"}}'),
  ('r6', 'desktop-coding', 'Finished', 'Cancelled', null, '{}'),
  ('r7', 'desktop-coding', 'Finished', 'Faulted', null, '{}');
SQL
  # docker compose -f <file> exec -T [-e X]... <service> <cmd>... -> docker exec -i [-e X]... <container> <cmd>...
  cat > "$stub/bin/docker" <<STUB
#!/usr/bin/env bash
[ "\$1 \$4 \$5" = "compose exec -T" ] || exit 2
shift 5
envs=()
while [ "\$1" = -e ]; do envs+=(-e "\$2"); shift 2; done
shift
exec "$real_docker" exec -i "\${envs[@]}" "$name" "\$@"
STUB
  # real <name> <image tag> <expected engine count>
  real() {
    echo "TAMMA_ELSA_DESKTOP_IMAGE=$image:$2" > "$stub/.env"
    OUT="$(PATH="$stub/bin:$PATH" bash "$script" "$compose" desktop)"
    printf -- '--- real Postgres, %s\n%s\n' "$1" "$OUT"
    [ "$OUT" = $'paused runs: desktop 2\nrunning runs: desktop 2\nruns needing a newer engine: desktop '"$3" ] || fail "real Postgres, $1: $OUT"
  }
  real "engine 16" sha-bb8d481 2
  real "engine 20" sha-f7aced7 1
  real "engine 22" sha-b1bd00b 0
  # real_data <data, an SQL value> <expected engine count>: r4 with that state.
  real_data() {
    "$real_docker" exec "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
      -c "update \"Elsa\".\"WorkflowInstances\" set \"Data\" = $1 where \"Id\" = 'r4'" || fail "cannot set $1"
    real "a run with data $1" sha-bb8d481 "$2"
  }
  # One run that cannot be read: that count is unknown, the others stay.
  for data in "'not json'" "null" "'null'" "'[]'" "'5'" "'\"x\"'" \
    "'{\"properties\":null}'" "'{\"properties\":[]}'" "'{\"properties\":\"x\"}'" "'{\"properties\":5}'"; do real_data "$data" unknown; done
  # As the cell reads it: a run without an engine needs engine 1.
  real_data "'{}'" 2
  # Backslashes in a run's texts: a \u0000 typed as text, a real one, one
  # after a backslash, and a text that looks like the property.
  for text in 'a \\u0000 b' '\u0000\u0000' '\\\u0000' '\\\",\"Tamma:BrainCell:RequiresEngine\":\"1'; do
    real_data "'{\"properties\":{\"other\":\"$text\",\"Tamma:BrainCell:RequiresEngine\":\"22\"}}'" 3
  done
  # Read-only: a write in the same session settings is refused.
  if "$real_docker" exec -e PGOPTIONS='-c default_transaction_read_only=on' "$name" \
       psql -X -q -U elsa -d elsa -c 'delete from "Elsa"."WorkflowInstances"' >/dev/null 2>&1; then
    fail "the session settings allow a write"
  fi
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all paused-run count checks passed"
