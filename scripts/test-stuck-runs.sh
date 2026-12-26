#!/usr/bin/env bash
# Tests deploy/hetzner/stuck-runs.sh with a stub docker:
# - read-only psql over the pool's database container socket (no password)
# - hard timeout cap (25s SIGTERM, 5s SIGKILL)
# - public stdout prints ONLY "stuck runs: <pool> none|some|unknown" (never a
#   number, id, or error text)
# - numeric count written to an administrator-only (0600) report file on the host
# - always exits 0 (never fails a deploy), including when database is unreadable
# - checks deploy-hetzner.yml uploads and runs it after new cells are healthy
#
#   test-stuck-runs.sh [--postgres]
#
# With --postgres (CI), runs the SQL on a real postgres:16-alpine with Elsa
# 3.5.3's "Elsa"."WorkflowInstances" and "Elsa"."Bookmarks" tables, including
# live PostgreSQL advisory locks matching PostgresAdvisoryDistributedLockProvider.
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/stuck-runs.sh"
wf=".github/workflows/deploy-hetzner.yml"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin"

cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$STUB_DIR/argv"
cat > "$STUB_DIR/stdin"
case "${STUB_ANSWER:-}" in
  fail) echo "service \"elsa-x-db\" is not running" >&2; exit 1 ;;
  hang) sleep 1; exit 124 ;;
  ignore-term) trap '' TERM; exec sleep 60 ;;
  *) printf '%b' "${STUB_ANSWER:-}" ;;
esac
STUB
cat > "$stub/bin/timeout" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$1" "$2" > "$STUB_DIR/timeout-argv"
shift 2
exec "$@"
STUB
chmod +x "$stub/bin/docker" "$stub/bin/timeout"

compose="$stub/docker-compose.cells.yml"
report="$stub/stuck-runs.txt"

run() {
  local answer="$1"; shift
  rm -f "$stub/argv" "$stub/stdin" "$stub/timeout-argv" "$report"
  local status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER="$answer" STUCK_RUNS_REPORT="$report" \
    PATH="$stub/bin:$PATH" bash "$script" "$compose" "$@" 2>&1)" || status=$?
  [ "$status" -eq 0 ] || fail "exit $status for answer '$answer'"
}

expect() {
  local name="$1" answer="$2" want_out="$3" want_report="$4"; shift 4
  run "$answer" "$@"
  printf -- '--- %s\n%s\n' "$name" "$OUT"
  [ "$OUT" = "$want_out" ] || fail "$name: got [$OUT], want [$want_out]"
  # Public log output must NEVER contain any digits.
  if grep -qE '[0-9]' <<<"$OUT"; then
    fail "$name: printed a number to public stdout: [$OUT]"
  fi
  if [ -n "$want_report" ]; then
    [ -f "$report" ] || fail "$name: report file not written"
    [ "$(cat "$report")" = "$want_report" ] || fail "$name: report got [$(cat "$report")], want [$want_report]"
    # Admin-only mode 0600 (portable stat across macOS and Linux).
    mode="$(stat -c '%a' "$report" 2>/dev/null || stat -f '%Lp' "$report")"
    [ "$mode" = "600" ] || fail "$name: report mode is $mode, want 600"
  fi
}

expect "none" '0|0\n' 'stuck runs: saas none' 'saas 0' saas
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

expect "some (count hidden from stdout, written to report)" '3|0\n' 'stuck runs: saas some' 'saas 3' saas
expect "some with unreadable rows too" '2|1\n' 'stuck runs: saas some' 'saas 2+' saas
expect "zero stuck but unreadable row => unknown" '0|1\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "CRLF and spaces" ' 0 | 0 \r\n' 'stuck runs: desktop none' 'desktop 0' desktop
expect "tabs around fields" '\t5\t|\t0\t\n' 'stuck runs: desktop some' 'desktop 5' desktop
expect "both pools" '1|0\n' $'stuck runs: desktop some\nstuck runs: saas some' $'desktop 1\nsaas 1' desktop saas
[ "$(sed -n 8p "$stub/argv")" = "elsa-saas-db" ] || fail "second pool asked the wrong database"

# Database not readable: always unknown, exit 0, never leaks error/id/text.
expect "database not running" fail 'stuck runs: saas unknown' 'saas unknown' saas
expect "empty answer" '' 'stuck runs: saas unknown' 'saas unknown' saas
expect "timed out" hang 'stuck runs: saas unknown' 'saas unknown' saas
expect "rows instead of counts" 'run-abc-123|bm-secret\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "two rows" '0|0\n1|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "SQL error on stdout" 'ERROR:  relation "Elsa.Bookmarks" does not exist\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "negative count" '-1|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "huge count" '12345678901|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "three columns" '0|0|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "space inside field" '1 2|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "empty field" '|0\n' 'stuck runs: saas unknown' 'saas unknown' saas
expect "sign" '+1|0\n' 'stuck runs: saas unknown' 'saas unknown' saas

# Invalid pool name: never asks docker, prints unknown.
expect "invalid pool name" '0|0\n' 'stuck runs: <invalid> unknown' '' 'saas;rm'
[ ! -e "$stub/argv" ] || fail "asked docker for an invalid pool"

# Unwritable report file path never fails the script or leaks anything.
rm -f "$report"
status=0
OUT="$(STUB_DIR="$stub" STUB_ANSWER='2|0\n' STUCK_RUNS_REPORT="$stub/no-such-dir/stuck-runs.txt" \
  PATH="$stub/bin:$PATH" bash "$script" "$compose" saas 2>&1)" || status=$?
[ "$status" -eq 0 ] || fail "unwritable report path exited $status"
[ "$OUT" = "stuck runs: saas some" ] || fail "unwritable report path output: [$OUT]"

# Bad timeout env vars are ignored.
STUB_DIR="$stub" STUB_ANSWER='0|0\n' STUCK_RUNS_TIMEOUT='1;x' STUCK_RUNS_KILL_AFTER='bad' \
  STUCK_RUNS_REPORT="$report" PATH="$stub/bin:$PATH" bash "$script" "$compose" saas >/dev/null 2>&1 \
  || fail "bad duration failed the script"
[ "$(cat "$stub/timeout-argv")" = $'--kill-after=5s\n25s' ] || fail "bad duration was used: $(cat "$stub/timeout-argv")"

# Hard cap with real coreutils timeout when command ignores SIGTERM.
real_timeout="$(command -v timeout gtimeout 2>/dev/null | grep -v "^$stub/" | head -n1 || true)"
if [ -n "$real_timeout" ] && "$real_timeout" --kill-after=1s 5s true 2>/dev/null; then
  mkdir -p "$stub/hard"
  cp "$stub/bin/docker" "$stub/hard/docker"
  if [ "$(basename "$real_timeout")" != timeout ]; then ln -s "$real_timeout" "$stub/hard/timeout"; fi
  started=$SECONDS status=0
  OUT="$(STUB_DIR="$stub" STUB_ANSWER=ignore-term STUCK_RUNS_TIMEOUT=1s STUCK_RUNS_KILL_AFTER=1s \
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
grep -qE '^ +deploy/hetzner/stuck-runs\.sh "\$\{TARGET\}:/opt/tamma-brain/deploy/stuck-runs\.sh"; then$' "$wf" \
  || fail "copy of stuck-runs.sh is not guarded"
health_wait_line="$(grep -n 'deploy/hetzner/cell-health-wait\.sh' "$wf" | head -n1 | cut -d: -f1 || true)"
stuck_line="$(grep -n 'bash stuck-runs\.sh docker-compose\.cells\.yml desktop saas' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$stuck_line" ]; then
  fail "$wf does not run stuck-runs.sh"
elif [ -z "$health_wait_line" ] || [ "$stuck_line" -le "$health_wait_line" ]; then
  fail "$wf runs stuck-runs.sh before new cells are confirmed healthy"
fi
grep -qF 'STUCK_RUNS_UPLOADED' "$wf" || fail "$wf does not guard execution on STUCK_RUNS_UPLOADED"

# Real Postgres test (CI): Elsa 3.5.3 schema + live PostgreSQL advisory locks.
if [ "${1:-}" = "--postgres" ]; then
  name="stuck-runs-test-$$"
  real_docker="$(command -v docker)"
  lock_pid=""
  cleanup_pg() {
    if [ -n "$lock_pid" ]; then kill "$lock_pid" >/dev/null 2>&1 || true; fi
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

  # Elsa 3.5.3 tables: "Elsa"."WorkflowInstances" and "Elsa"."Bookmarks" (PK is "BookmarkId").
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
create schema "Elsa";
create table "Elsa"."WorkflowInstances" (
  "Id" text primary key,
  "DefinitionId" text not null,
  "Status" text not null,
  "SubStatus" text not null,
  "ParentWorkflowInstanceId" text,
  "Data" text
);
create table "Elsa"."Bookmarks" (
  "BookmarkId" text primary key,
  "ActivityTypeName" text not null,
  "Hash" text not null,
  "WorkflowInstanceId" text not null,
  "ActivityInstanceId" text not null,
  "Name" text not null
);

-- Healthy runs:
-- h1: plain bookmarks array, step bookmark exists
-- h2: ReferenceHandler.Preserve ($values), human wait bookmark exists, plus \u0000 in Data
-- h3: child run, fan-in bookmark exists
-- h4: non-BrainCell workflow (ADL) with missing non-client bookmark => NOT stuck
-- h5: Running/Executing with missing client bookmark => NOT stuck (executing)
-- h6: Running/Suspended with isExecuting=true and missing client bookmark => NOT stuck
-- h7: Finished with missing client bookmark => NOT stuck
insert into "Elsa"."WorkflowInstances" values
  ('h1', 'desktop-coding', 'Running', 'Suspended', null,
   '{"$id":"1","isExecuting":false,"bookmarks":[{"id":"bm-h1","name":"tamma-brain-step"}]}'),
  ('h2', 'desktop-requirements', 'Running', 'Suspended', null,
   '{"$id":"1","isExecuting":false,"bookmarks":{"$id":"2","$values":[{"$id":"3","id":"bm-h2","name":"tamma-brain-human-wait"}]},"properties":{"note":"a \u0000 b"}}'),
  ('h3', 'desktop-subtask', 'Running', 'Suspended', 'h1',
   '{"$id":"1","bookmarks":{"$id":"2","$values":[{"id":"bm-h3","name":"tamma-brain-fan-in"}]}}'),
  ('h4', 'adl-orchestrator', 'Running', 'Suspended', null,
   '{"$id":"1","bookmarks":[{"id":"bm-adl","name":"agent-run-wait"}]}'),
  ('h5', 'desktop-coding', 'Running', 'Executing', null,
   '{"$id":"1","bookmarks":[{"id":"bm-exec","name":"tamma-brain-step"}]}'),
  ('h6', 'desktop-coding', 'Running', 'Suspended', null,
   '{"$id":"1","isExecuting":true,"bookmarks":[{"id":"bm-isexec","name":"tamma-brain-step"}]}'),
  ('h7', 'desktop-coding', 'Finished', 'Finished', null,
   '{"$id":"1","bookmarks":[{"id":"bm-fin","name":"tamma-brain-human-wait"}]}');

insert into "Elsa"."Bookmarks" values
  ('bm-h1', 'Tamma.BrainCell.WaitForDesktopStepActivity', 'h1', 'h1', 'a1', 'tamma-brain-step'),
  ('bm-h2', 'Tamma.BrainCell.WaitForHumanResponseActivity', 'h2', 'h2', 'a2', 'tamma-brain-human-wait'),
  ('bm-h3', 'Tamma.BrainCell.WaitForDesktopStepActivity', 'h3', 'h3', 'a3', 'tamma-brain-fan-in');
SQL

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

  real_check() {
    local label="$1" want_out="$2" want_rep="$3"
    rm -f "$report"
    OUT="$(STUCK_RUNS_REPORT="$report" PATH="$stub/bin:$PATH" bash "$script" "$compose" desktop)"
    printf -- '--- real Postgres, %s\n%s (report: %s)\n' "$label" "$OUT" "$(cat "$report")"
    [ "$OUT" = "$want_out" ] || fail "real Postgres, $label: got [$OUT], want [$want_out]"
    [ "$(cat "$report")" = "$want_rep" ] || fail "real Postgres, $label: report [$(cat "$report")], want [$want_rep]"
  }

  real_check "healthy baseline" "stuck runs: desktop none" "desktop 0"

  # Add a stuck root run (human wait, $values) and a stuck child run (step, array).
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
insert into "Elsa"."WorkflowInstances" values
  ('s1', 'desktop-coding', 'Running', 'Suspended', null,
   '{"$id":"1","isExecuting":false,"bookmarks":{"$id":"2","$values":[{"id":"bm-s1","name":"tamma-brain-human-wait"},{"id":"bm-timer","name":"Elsa.Delay"}]}}'),
  ('s2', 'desktop-subtask', 'Running', 'Suspended', 'h1',
   '{"$id":"1","bookmarks":[{"id":"bm-s2","name":"tamma-brain-step"}]}');
-- Even if the timer bookmark still exists, the missing client bookmark makes s1 stuck.
insert into "Elsa"."Bookmarks" values
  ('bm-timer', 'Elsa.Delay', 't1', 's1', 'a4', 'Elsa.Delay');
SQL

  real_check "two stuck runs (root + child)" "stuck runs: desktop some" "desktop 2"

  # Hold PostgreSQL session advisory lock for 's1' using the exact C# key formula:
  # BinaryPrimitives.ReadInt64LittleEndian(SHA256("tamma:elsa:lock:workflow-instance:s1")[0..8])
  key_s1="$(python3 -c '
import hashlib, struct
h = hashlib.sha256(b"tamma:elsa:lock:workflow-instance:s1").digest()
print(struct.unpack("<q", h[:8])[0])
')"
  # Also test an id whose little-endian int64 is negative (high bit set), to verify signed/unsigned handling.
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
insert into "Elsa"."WorkflowInstances" values
  ('$neg_name', 'desktop-coding', 'Running', 'Suspended', null,
   '{"bookmarks":[{"id":"bm-neg","name":"tamma-brain-step"}]}');
SQL
  real_check "three stuck runs before lock" "stuck runs: desktop some" "desktop 3"

  # Hold both advisory locks in a background session while querying.
  "$real_docker" exec "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
    -c "select pg_advisory_lock($key_s1), pg_advisory_lock($neg_key); select pg_sleep(30);" >/dev/null 2>&1 &
  lock_pid=$!
  # Wait until both advisory locks appear in pg_locks.
  for _ in $(seq 1 30); do
    cnt="$("$real_docker" exec "$name" psql -X -q -t -A -U elsa -d elsa \
      -c "select count(*) from pg_locks where locktype = 'advisory' and objsubid = 1 and granted" 2>/dev/null || echo 0)"
    if [ "${cnt:-0}" -ge 2 ]; then break; fi
    sleep 0.2
  done
  real_check "two locked runs excluded, one still stuck" "stuck runs: desktop some" "desktop 1"

  kill "$lock_pid" >/dev/null 2>&1 || true
  wait "$lock_pid" 2>/dev/null || true
  lock_pid=""
  # Wait for session locks to clear.
  for _ in $(seq 1 30); do
    cnt="$("$real_docker" exec "$name" psql -X -q -t -A -U elsa -d elsa \
      -c "select count(*) from pg_locks where locktype = 'advisory' and objsubid = 1 and granted" 2>/dev/null || echo 0)"
    if [ "${cnt:-0}" -eq 0 ]; then break; fi
    sleep 0.2
  done
  real_check "after locks released, all three stuck again" "stuck runs: desktop some" "desktop 3"

  # Remove stuck runs and insert an unreadable suspended row => unknown.
  "$real_docker" exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<SQL
delete from "Elsa"."WorkflowInstances" where "Id" in ('s1', 's2', '$neg_name');
insert into "Elsa"."WorkflowInstances" values
  ('u1', 'desktop-coding', 'Running', 'Suspended', null, '[]');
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
