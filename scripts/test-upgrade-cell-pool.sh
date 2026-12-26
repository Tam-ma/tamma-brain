#!/usr/bin/env bash
# Fast stub + structural tests for deploy/hetzner/upgrade-cell-pool.sh,
# deploy/docker-compose.cells.yml's TAMMA_BRAIN_CELL_RESUME_UNCLAIMED wiring,
# and .github/workflows/deploy-hetzner.yml's workflow_dispatch-only whole-pool move.
set -euo pipefail
cd "$(dirname "$0")/.."

upgrade="deploy/hetzner/upgrade-cell-pool.sh"
rehearse="tests/cell-upgrade/rehearse.sh"
wf=".github/workflows/deploy-hetzner.yml"
compose="deploy/docker-compose.cells.yml"
failures=0
fail() { echo "FAIL: $1" >&2; failures=$((failures + 1)); }

# 1. Syntax & lint checks
bash -n "$upgrade"  || fail "bash -n failed on $upgrade"
bash -n "$rehearse" || fail "bash -n failed on $rehearse"
if command -v shellcheck >/dev/null 2>&1; then
  shellcheck -s bash "$upgrade"  || fail "shellcheck failed on $upgrade"
  shellcheck -s bash "$rehearse" || fail "shellcheck failed on $rehearse"
fi

# 2. Required wiring in compose & deploy-hetzner.yml
# shellcheck disable=SC2016 # literal compose substitution text
grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: \${TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP:-false}' "$compose" \
  || fail "compose missing TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP default false"
# shellcheck disable=SC2016 # literal compose substitution text
grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: \${TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_SAAS:-false}' "$compose" \
  || fail "compose missing TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_SAAS default false"
grep -q 'pool_upgrade_action:' "$wf" || fail "deploy-hetzner.yml missing pool_upgrade_action"
grep -q 'EVENT_NAME.*workflow_dispatch' "$wf" || fail "deploy-hetzner.yml missing workflow_dispatch guard"
grep -q 'RUN_MIGRATE_ONLY=0' "$wf" || fail "deploy-hetzner.yml should keep RUN_MIGRATE_ONLY=0 in whole-pool move PR"
grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_(DESKTOP|SAAS)' "$wf" \
  || fail "deploy-hetzner.yml must preserve TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_* on normal deploys"

# 3. Stub tests for upgrade-cell-pool.sh: happy whole-pool move, still-running
#    old cell refusal, failure at every step, interrupted swap resume, restore, reset_empty.
stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/u" "$stub/u/bin"
touch "$stub/u/docker-compose.cells.yml"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
printf 'test-admin-secret' > "$stub/u/admin.tok"
chmod 600 "$stub/u/admin.tok"

cat > "$stub/u/stuck-runs.sh" <<'STUB'
#!/usr/bin/env bash
echo "stuck runs: $2 ${STUB_STUCK:-none}"
STUB
chmod +x "$stub/u/stuck-runs.sh"

cat > "$stub/u/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
method="GET" url=""
for arg in "$@"; do
  case "$arg" in
    POST|GET) method="$arg" ;;
    http://*) url="$arg" ;;
  esac
done
cat >/dev/null || true
printf '%s %s\n' "$method" "$url" >> "$STUB_LOG"
if [ "${STUB_OFFLINE_FAIL:-0}" -eq 1 ] && [[ "$url" == */v1/admin/cells/offline ]]; then
  exit 22
fi
case "$url" in
  */v1/admin/cells)
    printf '{"cells":[{"cell_id":"desktop-cell-1","pool":"desktop","base_url":"http://desktop-cell-1:8080","region":"","status":"active","weight":100,"max_tenants":0},{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2:8080","region":"","status":"active","weight":100,"max_tenants":0}]}\n'
    ;;
  *) printf '{"ok":true}\n' ;;
esac
STUB

cat > "$stub/u/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
cmd="${1:-}"; shift || true
case "$cmd" in
  ps) echo ""; exit 0 ;;
  inspect)
    fmt=""
    while [ "$#" -gt 0 ]; do
      case "$1" in --format|-f) fmt="$2"; shift 2 ;; *) shift ;; esac
    done
    if [[ "$fmt" == *".State.Running"* ]]; then
      if [ "${STUB_STILL_RUNNING:-0}" -eq 1 ]; then
        echo "running true ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4"
      else
        echo "exited false ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4"
      fi
    else
      echo "exited exit=0 oom=false"
    fi
    exit 0 ;;
  exec)
    while [[ "${1:-}" == -* ]]; do shift; done
    shift # container id
    if [ "${1:-}" = "pg_dump" ]; then
      [ "${STUB_BACKUP_FAIL:-0}" -eq 0 ] || exit 1
      printf 'PGDMP-stub-content\n'
      exit 0
    fi
    if [ "${1:-}" = "pg_restore" ]; then
      cat >/dev/null
      exit 0
    fi
    if [ "${1:-}" = "sh" ]; then
      sql="$(cat || true)"
      if grep -q "pg_database WHERE datname = 'elsa'" <<<"$sql"; then
        printf '%s\n' "${STUB_HAS_ELSA:-1}"
      elif grep -q "pg_database WHERE datname = " <<<"$sql"; then
        printf '%s\n' "${STUB_HAS_PENDING:-1}"
      elif grep -q "WorkflowDefinitions" <<<"$sql"; then
        echo "1"
      fi
      printf 'sql:%s\n' "$(tr '\n' ' ' <<<"$sql")" >> "$STUB_LOG"
      exit 0
    fi
    exit 0
    ;;
  compose)
    while [ "$#" -gt 0 ]; do
      case "$1" in -f|-p|--profile) shift 2 ;; *) break ;; esac
    done
    sub="${1:-}"; shift || true
    printf 'compose %s %s\n' "$sub" "$*" >> "$STUB_LOG"
    case "$sub" in
      ps) echo "cid-stub"; exit 0 ;;
      stop)
        [ "${STUB_STOP_FAIL:-0}" -eq 0 ] || exit 1
        exit 0 ;;
      run)
        [ "${STUB_MIGRATE_FAIL:-0}" -eq 0 ] || exit 1
        exit 0 ;;
      up)
        [ "${STUB_UP_FAIL:-0}" -eq 0 ] || exit 1
        exit 0 ;;
      exec)
        if [ "${STUB_UNHEALTHY:-0}" -eq 1 ]; then
          printf '{"ready":false,"reason":"seeding_failed"}\n'
        else
          printf '{"ready":true}\n'
        fi
        exit 0 ;;
    esac
    ;;
esac
STUB
chmod +x "$stub/u/bin/curl" "$stub/u/bin/docker"

run_u() {
  local action="$1"; shift
  env PATH="$stub/u/bin:$PATH" \
    STUB_LOG="$stub/u/log" \
    TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next123" \
    ADMIN_TOKEN_FILE="$stub/u/admin.tok" \
    STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" \
    DRAIN_WAIT=0 WAIT_TIMEOUT=2 \
    "$@" \
    bash "$upgrade" "$action" "$stub/u/docker-compose.cells.yml" -- desktop
}

# 3a. Happy whole-pool move: turns on TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP, skips migrate-only by default.
: > "$stub/u/log"
out="$(run_u upgrade 2>&1)" || fail "happy move failed: $out"
grep -q 'POST http://127.0.0.1:8080/v1/admin/cells/offline' "$stub/u/log" || fail "did not offline pool"
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=true$' "$stub/u/.env" || fail "did not enable RESUME_UNCLAIMED for desktop"
if grep -q 'TAMMA_MIGRATE_ONLY=true' "$stub/u/log"; then fail "should not run TAMMA_MIGRATE_ONLY when RUN_MIGRATE_ONLY=0"; fi
grep -q '^stuck runs: desktop none$' <<<"$out" || fail "missing stuck runs none line: $out"
grep -q 'POST http://127.0.0.1:8080/v1/admin/cells/register' "$stub/u/log" || fail "did not reopen pool"

# 3b. Refusal when a cell of the pool is still running on the old image (fails before .env / up / register).
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
: > "$stub/u/log"
rc=0; out="$(run_u upgrade STUB_STILL_RUNNING=1 2>&1)" || rc=$?
[ "$rc" -ne 0 ] || fail "still-running old cell should fail"
grep -q 'still running' <<<"$out" || fail "missing still-running error: $out"
if grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=true' "$stub/u/.env"; then fail "enabled RESUME_UNCLAIMED while old cell was still running"; fi
if grep -q '/v1/admin/cells/register' "$stub/u/log"; then fail "reopened pool while old cell was still running"; fi

# 3c. Failure at every step leaves pool closed (never calls register).
for spec in \
  "offline|STUB_OFFLINE_FAIL=1" \
  "stop|STUB_STOP_FAIL=1" \
  "backup|STUB_BACKUP_FAIL=1" \
  "migrate|RUN_MIGRATE_ONLY=1 STUB_MIGRATE_FAIL=1" \
  "up|STUB_UP_FAIL=1" \
  "unhealthy|STUB_UNHEALTHY=1" \
  "stuck_some|STUB_STUCK=some" \
  "stuck_unknown|STUB_STUCK=unknown"; do
  name="${spec%%|*}"
  vars="${spec#*|}"
  : > "$stub/u/log"
  rc=0
  # shellcheck disable=SC2086
  run_u upgrade $vars >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "failure drill '$name' should exit non-zero"
  if grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "failure drill '$name' must NOT reopen pool"
  fi
done

# 3d. Broken backup refuses restore before touching DB.
printf 'corrupt-bytes' > "$stub/u/bad.pgdump.gz"
printf '0000000000000000000000000000000000000000000000000000000000000000  %s\n' "$stub/u/bad.pgdump.gz" > "$stub/u/bad.pgdump.gz.sha256"
: > "$stub/u/log"
rc=0; run_u restore BACKUP_FILE="$stub/u/bad.pgdump.gz" BACKUP_SHA256="$stub/u/bad.pgdump.gz.sha256" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "broken backup should fail restore"
if grep -q 'ALTER DATABASE' "$stub/u/log"; then fail "broken backup must not rename DB"; fi

# 3e. Interrupted swap resumed cleanly on second run; restore sets RESUME_UNCLAIMED back to false.
printf 'PENDING_SWAP_NEW=elsa_restore_20261226T000000Z\nPENDING_SWAP_PREV=elsa_prev_20261226T000000Z\n' >> "$stub/u/state/state-desktop.env"
: > "$stub/u/log"
run_u restore STUB_HAS_ELSA=0 STUB_HAS_PENDING=1 TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4" >/dev/null || fail "interrupted swap resume failed"
grep -q 'ALTER DATABASE "elsa_restore_20261226T000000Z" RENAME TO elsa;' "$stub/u/log" \
  || fail "interrupted swap did not finish second rename"
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=false$' "$stub/u/.env" \
  || fail "restore did not restore RESUME_UNCLAIMED_DESKTOP=false"
grep -q '/v1/admin/cells/register' "$stub/u/log" || fail "resumed restore did not reopen pool"

# 3f. reset_empty swaps a fresh empty DB and reopens.
: > "$stub/u/log"
run_u reset_empty >/dev/null || fail "reset_empty failed"
grep -q 'CREATE DATABASE "elsa_empty_' "$stub/u/log" || fail "reset_empty did not create empty DB"
grep -q '/v1/admin/cells/register' "$stub/u/log" || fail "reset_empty did not reopen pool"

if [ "$failures" -gt 0 ]; then
  echo "test-upgrade-cell-pool.sh: $failures failure(s)" >&2
  exit 1
fi
echo "test-upgrade-cell-pool.sh: all checks passed"
