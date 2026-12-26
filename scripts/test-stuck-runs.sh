#!/usr/bin/env bash
# Tests deploy/hetzner/stuck-runs.sh with a stub docker:
# - read-only psql over the pool's database container socket (no password)
# - hard timeout cap (25s SIGTERM, 5s SIGKILL)
# - looks twice with a short pause and reports only runs stuck both times
# - excludes self-healing sub-flow spawns (kind=spawn_request, subFlow=true)
# - public stdout prints ONLY "stuck runs: <pool> none|some|unknown" (never a
#   number, id, hash, or error text)
# - numeric count written to an administrator-only (0600) report file on host;
#   test output itself never prints the report file's counts
# - always exits 0 (never fails a deploy), including when database is unreadable
# - checks deploy-hetzner.yml uploads and runs it after new cells are healthy
#
#   test-stuck-runs.sh [--postgres]
#
# With --postgres (CI), runs the SQL on a real postgres:16-alpine with Elsa
# 3.5.3's real "Elsa"."WorkflowInstances" (including "IsExecuting" and
# "DataCompressionAlgorithm") and "Elsa"."Bookmarks" (PK "Id", NOT "BookmarkId")
# tables, verifies a wrong column name fails, and tests live PostgreSQL
# advisory locks using a cleanly closed session (no killed docker exec).
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/stuck-runs.sh"
wf=".github/workflows/deploy-hetzner.yml"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin"

# Stub docker: supports per-call answers via STUB_ANSWER_1 / STUB_ANSWER_2
# (falling back to STUB_ANSWER) so we can test looking twice!
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
call=1
if [ -f "$STUB_DIR/calls" ]; then call=$(( $(cat "$STUB_DIR/calls") + 1 )); fi
printf '%s' "$call" > "$STUB_DIR/calls"
printf '%s\n' "$@" > "$STUB_DIR/argv"
cat > "$STUB_DIR/stdin"
var="STUB_ANSWER_${call}"
answer="${!var-${STUB_ANSWER:-}}"
case "$answer" in
  fail) echo "service \"elsa-x-db\" is not running" >&2; exit 1 ;;
  hang) sleep 1; exit 124 ;;
  ignore-term) trap '' TERM; exec sleep 60 ;;
  *) printf '%b' "$answer" ;;
esac
STUB
cat > "$stub/bin/timeout" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$1" "$2" > "$STUB_DIR/timeout-argv"
shift 2
exec "$@"
STUB
cat > "$stub/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/sleeps"
STUB
chmod +x "$stub/bin/docker" "$stub/bin/timeout" "$stub/bin/sleep"

compose="$stub/docker-compose.cells.yml"
report="$stub/stuck-runs.txt"

h1="1111111111111111111111111111111111111111111111111111111111111111"
h2="2222222222222222222222222222222222222222222222222222222222222222"
h3="3333333333333333333333333333333333333333333333333333333333333333"

run() {
  local a1="$1" a2="$2"; shift 2
  rm -f "$stub/argv" "$stub/stdin" "$stub/timeout-argv" "$stub/calls" "$stub/sleeps" "$report"
  local status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER_1="$a1" STUB_ANSWER_2="$a2" STUB_ANSWER="$a1" \
    STUCK_RUNS_REPORT="$report" PATH="$stub/bin:$PATH" bash "$script" "$compose" "$@" 2>&1)" || status=$?
  [ "$status" -eq 0 ] || fail "exit $status"
}

expect() {
  local name="$1" a1="$2" a2="$3" want_out="$4" want_report="$5"; shift 5
  run "$a1" "$a2" "$@"
  printf -- '--- %s\n%s\n' "$name" "$OUT"
  [ "$OUT" = "$want_out" ] || fail "$name: got [$OUT], want [$want_out]"
  # Public log output must NEVER contain any digits.
  if grep -qE '[0-9]' <<<"$OUT"; then
    fail "$name: printed a number to public stdout"
  fi
  if [ -n "$want_report" ]; then
    [ -f "$report" ] || fail "$name: report file not written"
    [ "$(cat "$report")" = "$want_report" ] || fail "$name: report file content mismatch"
    mode="$(stat -c '%a' "$report" 2>/dev/null || stat -f '%Lp' "$report")"
    [ "$mode" = "600" ] || fail "$name: report mode is $mode, want 600"
  fi
}

# Clean pool: 1 look, no sleep, prints none.
expect "none (single look)" 'U|0\n' 'U|0\n' 'stuck runs: saas none' 'saas 0' saas
[ "$(cat "$stub/calls")" = "1" ] || fail "clean pool queried twice unnecessarily"
[ ! -e "$stub/sleeps" ] || fail "clean pool slept unnecessarily"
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

# Stuck on both looks -> some; only intersection counted in 0600 report file.
expect "stuck both looks (2 of 3 persist)" \
  "H|$h1\nH|$h2\nH|$h3\nU|0\n" \
  "H|$h1\nH|$h3\nU|0\n" \
  'stuck runs: saas some' 'saas 2' saas
[ "$(cat "$stub/calls")" = "2" ] || fail "did not look twice when first look had stuck candidates"
[ "$(cat "$stub/sleeps")" = "2" ] || fail "did not pause 2s between looks"

# Transient run on look 1 disappears by look 2 -> none!
expect "transient clears by second look" \
  "H|$h1\nU|0\n" \
  "U|0\n" \
  'stuck runs: saas none' 'saas 0' saas

# Different transient runs on look 1 vs look 2 -> intersection empty -> none!
expect "different transient runs on look 1 vs look 2" \
  "H|$h1\nU|0\n" \
  "H|$h2\nU|0\n" \
  'stuck runs: saas none' 'saas 0' saas

# Persistent stuck run plus unreadable row -> some (report marks +).
expect "some with unreadable rows" \
  "H|$h1\nH|$h2\nU|1\n" \
  "H|$h1\nH|$h2\nU|0\n" \
  'stuck runs: saas some' 'saas 2+' saas

# Zero stuck but unreadable row -> unknown.
expect "zero stuck with unreadable row" 'U|1\n' 'U|1\n' 'stuck runs: saas unknown' 'saas unknown' saas

# Second look fails -> unknown (never trusts a single look).
expect "second look fails" "H|$h1\nU|0\n" fail 'stuck runs: saas unknown' 'saas unknown' saas

# CRLF and spaces around fields.
expect "CRLF and spaces" ' U | 0 \r\n' ' U | 0 \r\n' 'stuck runs: desktop none' 'desktop 0' desktop

# Both pools (each clean on 1 look).
expect "both pools" 'U|0\n' 'U|0\n' $'stuck runs: desktop none\nstuck runs: saas none' $'desktop 0\nsaas 0' desktop saas
[ "$(sed -n 8p "$stub/argv")" = "elsa-saas-db" ] || fail "second pool asked wrong database"

# Database not readable / malformed output: always unknown, exit 0, never leaks anything.
expect "database not running" fail fail 'stuck runs: saas unknown' 'saas unknown' saas
expect "empty answer" '' '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "timed out" hang hang 'stuck runs: saas unknown' 'saas unknown' saas
expect "rows instead of hashes" 'run-abc-123|bm-secret\n' '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "SQL error on stdout" 'ERROR:  column b.BookmarkId does not exist\n' '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "missing U sentinel" "H|$h1\n" '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "duplicate U sentinel" 'U|0\nU|0\n' '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "bad hash length" 'H|abcd\nU|0\n' '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "negative unreadable count" 'U|-1\n' '' 'stuck runs: saas unknown' 'saas unknown' saas

# Invalid pool name: never asks docker, prints unknown.
expect "invalid pool name" 'U|0\n' '' 'stuck runs: <invalid> unknown' '' 'saas;rm'
[ ! -e "$stub/argv" ] || fail "asked docker for an invalid pool"

# Unwritable report path never fails the script.
rm -f "$report"
status=0
OUT="$(STUB_DIR="$stub" STUB_ANSWER_1="H|$h1\nU|0\n" STUB_ANSWER_2="H|$h1\nU|0\n" \
  STUCK_RUNS_REPORT="$stub/no-such-dir/stuck-runs.txt" \
  PATH="$stub/bin:$PATH" bash "$script" "$compose" saas 2>&1)" || status=$?
[ "$status" -eq 0 ] || fail "unwritable report path exited $status"
[ "$OUT" = "stuck runs: saas some" ] || fail "unwritable report path output: [$OUT]"

# Bad timeout / pause env vars fall back to defaults.
STUB_DIR="$stub" STUB_ANSWER_1='U|0\n' STUCK_RUNS_TIMEOUT='1;x' STUCK_RUNS_KILL_AFTER='bad' \
  STUCK_RUNS_PAUSE='bad' STUCK_RUNS_REPORT="$report" PATH="$stub/bin:$PATH" \
  bash "$script" "$compose" saas >/dev/null 2>&1 || fail "bad durations failed script"
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "bad duration was used: $(cat "$stub/timeout-argv")"

# Hard cap with real coreutils timeout when command ignores SIGTERM.
real_timeout="$(command -v timeout gtimeout 2>/dev/null | grep -v "^$stub/" | head -n1 || true)"
if [ -n "$real_timeout" ] && "$real_timeout" --kill-after=1s 5s true 2>/dev/null; then
  mkdir -p "$stub/hard"
  cp "$stub/bin/docker" "$stub/hard/docker"
  if [ "$(basename "$real_timeout")" != timeout ]; then ln -s "$real_timeout" "$stub/hard/timeout"; fi
  started=$SECONDS status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER_1=ignore-term STUCK_RUNS_TIMEOUT=1s STUCK_RUNS_KILL_AFTER=1s \
    STUCK_RUNS_REPORT="$report" PATH="$stub/hard:$PATH" bash "$script" "$compose" saas 2>&1)" || status=$?
  took=$((SECONDS - started))
  printf -- '--- ignores SIGTERM (%ss)\n%s\n' "$took" "$OUT"
  [ "$status" -eq 0 ] || fail "ignores SIGTERM: exit $status"
  [ "$OUT" = 'stuck runs: saas unknown' ] || fail "ignores SIGTERM: $OUT"
  [ "$took" -le 10 ] || fail "ignores SIGTERM: took ${took}s, cap is 2s"
elif [ -n "${CI:-}" ]; then
  fail "coreutils timeout is needed in CI"
else
  echo "--- no coreutils timeout: hard cap checked in CI only"
fi

# Deploy workflow wiring: guarded upload, runs AFTER cell-health-wait.sh, never fails deploy.
# shellcheck disable=SC2016 # literal ${TARGET}
[ "$(grep -c 'stuck-runs\.sh "\${TARGET}' "$wf")" = 1 ] || fail "stuck-runs.sh is not copied exactly once"
grep -qE '^ +deploy/hetzner/stuck-runs\.sh "\$\{TARGET\}:(\$\{STAGE_DIR\}|/opt/tamma-brain/deploy)/stuck-runs\.sh"; then$' "$wf" \
  || fail "copy of stuck-runs.sh is not guarded"
health_wait_line="$(grep -n 'deploy/hetzner/cell-health-wait\.sh' "$wf" | head -n1 | cut -d: -f1 || true)"
stuck_line="$(grep -n 'bash stuck-runs\.sh docker-compose\.cells\.yml desktop saas' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$stuck_line" ]; then
  fail "$wf does not run stuck-runs.sh"
elif [ -z "$health_wait_line" ] || [ "$stuck_line" -le "$health_wait_line" ]; then
  fail "$wf runs stuck-runs.sh before new cells are confirmed healthy"
fi
grep -qF 'STUCK_RUNS_UPLOADED' "$wf" || fail "$wf does not guard execution on STUCK_RUNS_UPLOADED"

# Real Postgres test (CI): real Elsa 3.5.3 migration columns + live advisory locks.
if [ "${1:-}" = "--postgres" ]; then
  name="stuck-runs-test-$$"
  real_docker="$(command -v docker)"
  lock_pid=""
  fifo="$stub/lock.fifo"
  cleanup_pg() {
    exec 3>&- 2>/dev/null || true
    if [ -n "$lock_pid" ]; then wait "$lock_pid" 2>/dev/null || true; fi
    rm -rf "$stub"
    "$real_docker" rm -f "$name" >/dev/null 2>&1 || true
  }
  trap cleanup_pg EXIT

  "$real_docker" run -d --name "$name" -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa \
    -e POSTGRES_PASSWORD=not-a-secret-test-only postgres:16-alpine >/dev/null
  ready=""
  for _ in $(seq 1 60); do
    if "$real_docker" exec "$name" pg_isready -h 127.0.0.1 -U elsa -d elsa >/dev/null 2>&1; then ready=1; break; fi
    sleep 1
  done
  [ -n "$ready" ] || fail "Postgres did not start"

  # Real Elsa 3.5.3 PostgreSQL schema (from Elsa.EntityFrameworkCore.PostgreSql 3.5.3
  # Management + Runtime migrations, V3_0..V3_5):
  # - "WorkflowInstances" has "IsExecuting" (boolean) and "DataCompressionAlgorithm" (text)
  # - "Bookmarks" primary key column is "Id" (renamed from "BookmarkId" in Elsa 3.x)
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
create schema "Elsa";
create table "Elsa"."WorkflowInstances" (
  "Id" text primary key,
  "DefinitionId" text not null,
  "DefinitionVersionId" text not null default '',
  "Version" integer not null default 1,
  "Status" text not null,
  "SubStatus" text not null,
  "CorrelationId" text,
  "Name" text,
  "IncidentCount" integer not null default 0,
  "IsSystem" boolean not null default false,
  "IsExecuting" boolean not null default false,
  "CreatedAt" timestamp with time zone not null default now(),
  "UpdatedAt" timestamp with time zone not null default now(),
  "FinishedAt" timestamp with time zone,
  "Data" text,
  "DataCompressionAlgorithm" text,
  "ParentWorkflowInstanceId" text,
  "TenantId" text
);
create table "Elsa"."Bookmarks" (
  "Id" text primary key,
  "ActivityTypeName" text not null,
  "Name" text not null,
  "Hash" text not null,
  "WorkflowInstanceId" text not null,
  "ActivityInstanceId" text not null,
  "CorrelationId" text,
  "CreatedAt" timestamp with time zone not null default now(),
  "SerializedMetadata" text,
  "SerializedPayload" text,
  "TenantId" text
);

-- Healthy runs & non-stuck exclusions:
-- h1: step bookmark present in "Elsa"."Bookmarks" ("Id" = 'bm-h1')
-- h2: human wait ($values), bookmark present, plus \u0000 in Data
-- h3: child run, fan-in bookmark present
-- h4: non-BrainCell workflow (no Tamma:BrainCell:Directive) => not stuck
-- h5: Running/Executing => not stuck
-- h6: Running/Suspended with real column "IsExecuting" = true => not stuck
-- h7: Finished => not stuck
-- h8: sub-flow spawn (kind=spawn_request, subFlow=true) with missing bookmark => NOT stuck (self-healing)
insert into "Elsa"."WorkflowInstances" ("Id", "DefinitionId", "Status", "SubStatus", "IsExecuting", "ParentWorkflowInstanceId", "Data") values
  ('h1', 'desktop-coding', 'Running', 'Suspended', false, null,
   '{"$id":"1","bookmarks":[{"id":"bm-h1","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"stageId\":\"plan\",\"bookmarkId\":\"bm-h1\"}"}}'),
  ('h2', 'desktop-requirements', 'Running', 'Suspended', false, null,
   '{"$id":"1","bookmarks":{"$id":"2","$values":[{"$id":"3","id":"bm-h2","name":"tamma-brain-human-wait"}]},"properties":{"note":"a \u0000 b","Tamma:BrainCell:Directive":"{\"kind\":\"await_human\",\"stageId\":\"q\",\"bookmarkId\":\"bm-h2\"}"}}'),
  ('h3', 'desktop-subtask', 'Running', 'Suspended', false, 'h1',
   '{"$id":"1","bookmarks":{"$id":"2","$values":[{"id":"bm-h3","name":"tamma-brain-fan-in"}]},"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"await_children\",\"stageId\":\"fan\",\"bookmarkId\":\"bm-h3\"}"}}'),
  ('h4', 'adl-orchestrator', 'Running', 'Suspended', false, null,
   '{"$id":"1","bookmarks":[{"id":"bm-adl","name":"agent-run-wait"}],"properties":{}}'),
  ('h5', 'desktop-coding', 'Running', 'Executing', false, null,
   '{"$id":"1","bookmarks":[{"id":"bm-exec","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"stageId\":\"plan\",\"bookmarkId\":\"bm-exec\"}"}}'),
  ('h6', 'desktop-coding', 'Running', 'Suspended', true, null,
   '{"$id":"1","bookmarks":[{"id":"bm-isexec","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"stageId\":\"plan\",\"bookmarkId\":\"bm-isexec\"}"}}'),
  ('h7', 'desktop-coding', 'Finished', 'Finished', false, null,
   '{"$id":"1","bookmarks":[{"id":"bm-fin","name":"tamma-brain-human-wait"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"await_human\",\"stageId\":\"q\",\"bookmarkId\":\"bm-fin\"}"}}'),
  ('h8', 'desktop-issue-cycle', 'Running', 'Suspended', false, null,
   '{"$id":"1","bookmarks":[{"id":"bm-subflow","name":"tamma-brain-spawn"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"spawn_request\",\"stageId\":\"sub\",\"bookmarkId\":\"bm-subflow\",\"subFlow\":true}"}}');

insert into "Elsa"."Bookmarks" ("Id", "ActivityTypeName", "Name", "Hash", "WorkflowInstanceId", "ActivityInstanceId") values
  ('bm-h1', 'Tamma.BrainCell.WaitForDesktopStepActivity', 'tamma-brain-step', 'h1', 'h1', 'a1'),
  ('bm-h2', 'Tamma.BrainCell.WaitForHumanResponseActivity', 'tamma-brain-human-wait', 'h2', 'h2', 'a2'),
  ('bm-h3', 'Tamma.BrainCell.WaitForDesktopStepActivity', 'tamma-brain-fan-in', 'h3', 'h3', 'a3');
SQL

  # Prove the test table rejects the wrong column name ("BookmarkId" does not exist in Elsa 3.5.3).
  if "$real_docker" exec "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
       -c 'select "BookmarkId" from "Elsa"."Bookmarks"' >/dev/null 2>&1; then
    fail "test Bookmarks table unexpectedly has wrong column BookmarkId"
  fi

  cat > "$stub/bin/docker" <<STUB
#!/usr/bin/env bash
[ "\$1 \$4 \$5" = "compose exec -T" ] || exit 2
shift 5
envs=()
while [ "\$1" = -e ]; do envs+=(-e "\$2"); shift 2; done
shift
exec "$real_docker" exec -i "\${envs[@]}" "$name" "\$@"
STUB
  chmod +x "$stub/bin/docker"

  # Never print the report file's counts to public CI stdout!
  real_check() {
    local label="$1" want_out="$2" want_rep="$3"
    rm -f "$report"
    OUT="$(STUCK_RUNS_PAUSE=0 STUCK_RUNS_REPORT="$report" PATH="$stub/bin:$PATH" bash "$script" "$compose" desktop)"
    printf -- '--- real Postgres, %s\n%s\n' "$label" "$OUT"
    [ "$OUT" = "$want_out" ] || fail "real Postgres, $label: got [$OUT], want [$want_out]"
    if grep -qE '[0-9]' <<<"$OUT"; then fail "real Postgres, $label: printed a number to stdout"; fi
    [ "$(cat "$report")" = "$want_rep" ] || fail "real Postgres, $label: report count mismatch"
  }

  real_check "healthy baseline (including self-healing sub-flow spawn)" "stuck runs: desktop none" "desktop 0"

  # Add a stuck root run (human wait, $values, timer bookmark still present) and a stuck child run (step).
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
insert into "Elsa"."WorkflowInstances" ("Id", "DefinitionId", "Status", "SubStatus", "IsExecuting", "ParentWorkflowInstanceId", "Data") values
  ('s1', 'desktop-coding', 'Running', 'Suspended', false, null,
   '{"$id":"1","bookmarks":{"$id":"2","$values":[{"id":"bm-s1","name":"tamma-brain-human-wait"},{"id":"bm-timer","name":"Elsa.Delay"}]},"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"await_human\",\"stageId\":\"q\",\"bookmarkId\":\"bm-s1\"}"}}'),
  ('s2', 'desktop-subtask', 'Running', 'Suspended', false, 'h1',
   '{"$id":"1","bookmarks":[{"id":"bm-s2","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"stageId\":\"code\",\"bookmarkId\":\"bm-s2\"}"}}');
insert into "Elsa"."Bookmarks" ("Id", "ActivityTypeName", "Name", "Hash", "WorkflowInstanceId", "ActivityInstanceId") values
  ('bm-timer', 'Elsa.Delay', 'Elsa.Delay', 't1', 's1', 'a4');
SQL

  real_check "two stuck runs (root + child)" "stuck runs: desktop some" "desktop 2"

  # Compute exact PostgresAdvisoryDistributedLockProvider keys (positive and negative int64).
  key_s1="$(python3 -c '
import hashlib, struct
h = hashlib.sha256(b"tamma:elsa:lock:workflow-instance:s1").digest()
print(struct.unpack("<q", h[:8])[0])
')"
  neg_id="$(python3 -c '
import hashlib, struct
for i in range(1000):
    s = f"neg-{i}"
    h = hashlib.sha256(f"tamma:elsa:lock:workflow-instance:{s}".encode()).digest()
    v = struct.unpack("<q", h[:8])[0]
    if v < 0:
        print(s, v)
        break
')"
  neg_name="${neg_id%% *}"
  neg_key="${neg_id#* }"

  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<SQL
insert into "Elsa"."WorkflowInstances" ("Id", "DefinitionId", "Status", "SubStatus", "IsExecuting", "ParentWorkflowInstanceId", "Data") values
  ('$neg_name', 'desktop-coding', 'Running', 'Suspended', false, null,
   '{"bookmarks":[{"id":"bm-neg","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"stageId\":\"code\",\"bookmarkId\":\"bm-neg\"}"}}');
SQL
  real_check "three stuck runs before lock" "stuck runs: desktop some" "desktop 3"

  # Hold both advisory locks in a dedicated psql session controlled cleanly over a FIFO
  # so unlock + disconnect completes deterministically without orphaned backends.
  mkfifo "$fifo"
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa < "$fifo" >/dev/null 2>&1 &
  lock_pid=$!
  exec 3>"$fifo"
  printf 'select pg_advisory_lock(%s), pg_advisory_lock(%s);\n' "$key_s1" "$neg_key" >&3
  for _ in $(seq 1 50); do
    cnt="$("$real_docker" exec "$name" psql -X -q -t -A -U elsa -d elsa \
      -c "select count(*) from pg_locks where locktype = 'advisory' and objsubid = 1 and granted" 2>/dev/null || echo 0)"
    if [ "${cnt:-0}" -ge 2 ]; then break; fi
    sleep 0.1
  done
  real_check "two locked runs excluded, one still stuck" "stuck runs: desktop some" "desktop 1"

  # Release locks cleanly inside PostgreSQL and wait for psql to exit cleanly.
  printf 'select pg_advisory_unlock_all();\n\\q\n' >&3
  exec 3>&-
  wait "$lock_pid" 2>/dev/null || true
  lock_pid=""
  real_check "after locks released cleanly, all three stuck again" "stuck runs: desktop some" "desktop 3"

  # Remove stuck runs and insert an unreadable suspended row => unknown.
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<SQL
delete from "Elsa"."WorkflowInstances" where "Id" in ('s1', 's2', '$neg_name');
insert into "Elsa"."WorkflowInstances" ("Id", "DefinitionId", "Status", "SubStatus", "IsExecuting", "ParentWorkflowInstanceId", "Data") values
  ('u1', 'desktop-coding', 'Running', 'Suspended', false, null, '[]');
SQL
  real_check "unreadable state => unknown" "stuck runs: desktop unknown" "desktop unknown"

  # Read-only session verification.
  if "$real_docker" exec -e PGOPTIONS='-c default_transaction_read_only=on' "$name" \
       psql -X -q -U elsa -d elsa -c 'delete from "Elsa"."Bookmarks"' >/dev/null 2>&1; then
    fail "session settings allow a write"
  fi
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all stuck-runs checks passed"
