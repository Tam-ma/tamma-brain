#!/usr/bin/env bash
# Checks deploy/hetzner/paused-runs.sh with a stub docker: the SQL it sends,
# how it asks (no password, the pool's own database container), what it
# prints for each answer, and that it never fails. Also checks that the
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
# The stub records its arguments and stdin, then answers as STUB_ANSWER says.
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$STUB_DIR/argv.$$"
cat > "$STUB_DIR/stdin.$$"
mv "$STUB_DIR/argv.$$" "$STUB_DIR/argv"; mv "$STUB_DIR/stdin.$$" "$STUB_DIR/stdin"
case "$STUB_ANSWER" in
  fail) echo "service \"elsa-x-db\" is not running" >&2; exit 1 ;;
  hang) sleep 1; exit 124 ;;
  ignore-term) trap '' TERM; exec sleep 60 ;;
  *) printf '%b' "$STUB_ANSWER" ;;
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

# run <answer> <pool>...: the script's output with the stub answering.
run() {
  local answer="$1"; shift
  rm -f "$stub/argv" "$stub/stdin"
  local status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER="$answer" PATH="$stub/bin:$PATH" \
    bash "$script" docker-compose.cells.yml "$@" 2>&1)" || status=$?
  [ "$status" -eq 0 ] || fail "exit $status for answer '$answer'"
}

# expect <name> <answer> <expected output> <pool>...
expect() {
  local name="$1" answer="$2" want="$3"; shift 3
  run "$answer" "$@"
  printf -- '--- %s\n%s\n' "$name" "$OUT"
  [ "$OUT" = "$want" ] || fail "$name: got [$OUT], want [$want]"
}

want_sql='select count(*) filter (where "SubStatus" = '\''Suspended'\''), count(*) filter (where "SubStatus" <> '\''Suspended'\'') from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null;'

expect "counts" '3|1\n' $'paused runs: saas 3\nrunning runs: saas 1' saas
[ "$(cat "$stub/stdin")" = "$want_sql" ] || fail "SQL sent: $(cat "$stub/stdin")"
# SIGTERM after 25s, then SIGKILL 5s later: a hard cap of 30s.
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "timeout arguments: $(cat "$stub/timeout-argv")"
# shellcheck disable=SC2016 # literal: the container expands them
want_argv='compose
-f
docker-compose.cells.yml
exec
-T
-e
PGOPTIONS=-c default_transaction_read_only=on -c statement_timeout=15000
elsa-saas-db
sh
-c
exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"'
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

# The hard cap holds when the command ignores SIGTERM: it is killed, and the
# pool prints unknown. Needs coreutils timeout (the deploy host has it).
real_timeout="$(command -v timeout gtimeout 2>/dev/null | grep -v "^$stub/" | head -n1 || true)"
if [ -n "$real_timeout" ] && "$real_timeout" --kill-after=1s 5s true 2>/dev/null; then
  mkdir -p "$stub/hard"
  cp "$stub/bin/docker" "$stub/hard/docker"
  if [ "$(basename "$real_timeout")" != timeout ]; then ln -s "$real_timeout" "$stub/hard/timeout"; fi
  started=$SECONDS status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER=ignore-term PAUSED_RUNS_TIMEOUT=1s PAUSED_RUNS_KILL_AFTER=1s \
    PATH="$stub/hard:$PATH" bash "$script" docker-compose.cells.yml saas 2>&1)" || status=$?
  took=$((SECONDS - started))
  printf -- '--- ignores SIGTERM (%ss)\n%s\n' "$took" "$OUT"
  [ "$status" -eq 0 ] || fail "ignores SIGTERM: exit $status"
  [ "$OUT" = $'paused runs: saas unknown\nrunning runs: saas unknown' ] || fail "ignores SIGTERM: $OUT"
  [ "$took" -le 10 ] || fail "ignores SIGTERM: took ${took}s, the cap is 2s"
elif [ -n "${CI:-}" ]; then
  fail "coreutils timeout is needed in CI"
else
  echo "--- no coreutils timeout: the hard cap is checked in CI only"
fi
# Durations other than <N>s are not used.
run '1|2\n' saas
STUB_DIR="$stub" STUB_ANSWER='1|2\n' PAUSED_RUNS_TIMEOUT='1;x' PATH="$stub/bin:$PATH" \
  bash "$script" docker-compose.cells.yml saas >/dev/null 2>&1 || fail "a bad duration fails the script"
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "a bad duration was used: $(cat "$stub/timeout-argv")"
expect "a pool that is not a name" '1|2\n' $'paused runs: <invalid> unknown\nrunning runs: <invalid> unknown' 'saas;rm'
[ ! -e "$stub/argv" ] || fail "asked a database for an invalid pool"

# The deploy runs it on the host, before the cells are recreated, and never
# stops on it.
wf=".github/workflows/deploy-hetzner.yml"
count_line="$(grep -nF 'bash paused-runs.sh docker-compose.cells.yml desktop saas </dev/null || true' "$wf" | cut -d: -f1 || true)"
up_line="$(grep -n 'up -d --remove-orphans --wait' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$count_line" ]; then
  fail "the deploy does not run paused-runs.sh"
elif [ -z "$up_line" ] || [ "$count_line" -ge "$up_line" ]; then
  fail "the deploy counts runs after the cells are recreated"
fi
# Copied on its own: a failed upload of this diagnostic never stops the
# deploy, and the host then says so instead of running an old copy.
grep -qE '^ +deploy/docker-compose\.cells\.yml "\$\{TARGET\}:/opt/tamma-brain/deploy/docker-compose\.cells\.yml"$' "$wf" \
  || fail "the compose file is not copied on its own"
# shellcheck disable=SC2016 # a literal ${TARGET}
[ "$(grep -c 'paused-runs\.sh "\${TARGET}' "$wf")" = 1 ] || fail "paused-runs.sh is not copied exactly once"
grep -qE '^ +deploy/hetzner/paused-runs\.sh "\$\{TARGET\}:/opt/tamma-brain/deploy/paused-runs\.sh"; then$' "$wf" \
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
insert into "Elsa"."WorkflowInstances" values
  ('r1', 'desktop-coding', 'Running', 'Suspended', null, '{}'),
  ('r2', 'desktop-issue-cycle', 'Running', 'Suspended', null, '{}'),
  ('c1', 'desktop-subtask', 'Running', 'Suspended', 'r2', '{}'),
  ('r3', 'desktop-triage', 'Running', 'Executing', null, '{}'),
  ('r4', 'desktop-debug', 'Running', 'Pending', null, '{}'),
  ('r5', 'desktop-coding', 'Finished', 'Finished', null, '{}'),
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
  OUT="$(PATH="$stub/bin:$PATH" bash "$script" docker-compose.cells.yml desktop)"
  printf -- '--- real Postgres\n%s\n' "$OUT"
  [ "$OUT" = $'paused runs: desktop 2\nrunning runs: desktop 2' ] || fail "real Postgres: $OUT"
  # Read-only: a write in the same session settings is refused.
  if "$real_docker" exec -e PGOPTIONS='-c default_transaction_read_only=on' "$name" \
       psql -X -q -U elsa -d elsa -c 'delete from "Elsa"."WorkflowInstances"' >/dev/null 2>&1; then
    fail "the session settings allow a write"
  fi
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all paused-run count checks passed"
