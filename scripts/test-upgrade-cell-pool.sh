#!/usr/bin/env bash
# Fast stub + structural tests for PR A (whole-pool cell move):
# - bash -n & shellcheck on all move scripts
# - embedded Python syntax checks (compile only, no Docker or DB)
# - Point 1: fix-forward image change during phase=reopening re-closes & stops cleanly, skipping only backup/DB
# - Point 2: interrupted restore / reset_empty (DB_STATE set) refuses upgrade; allows finishing restore/reset_empty
# - Point 3: every background process under deploy.lock closes FD 9 (9>&-), verified live with flock
# - Point 4: per-run staging upload (.stage-<op>-<attempt>), never overwrites shared files or running script outside lock
# - Point 5: failed/empty ssh cat of deploy-cells.txt fails deploy; explicit NONE sets empty CELLS & POOLS_SKIPPED
set -euo pipefail
cd "$(dirname "$0")/.."

upgrade="deploy/hetzner/upgrade-cell-pool.sh"
remote="deploy/hetzner/run-pool-move-remote.sh"
invoke="deploy/hetzner/invoke-pool-move.sh"
pins="deploy/hetzner/apply-pool-pins.sh"
roll="deploy/hetzner/roll-cells.sh"
rehearse="tests/cell-upgrade/rehearse.sh"
wf=".github/workflows/deploy-hetzner.yml"
compose="deploy/docker-compose.cells.yml"
failures=0
fail() { echo "FAIL: $1" >&2; failures=$((failures + 1)); }

# 1. Syntax, shellcheck & embedded Python compile checks
for f in "$upgrade" "$remote" "$invoke" "$pins" "$roll" "$rehearse"; do
  bash -n "$f" || fail "bash -n failed on $f"
  if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -s bash "$f" || fail "shellcheck failed on $f"
  fi
done
python3 - "$upgrade" "$rehearse" <<'PY' || fail "embedded Python syntax check failed"
import re, sys
for path in sys.argv[1:]:
    text = open(path, encoding="utf-8").read()
    for i, m in enumerate(re.finditer(r"python3 -c '([^']*)'", text), 1):
        compile(m.group(1), f"{path}:inline#{i}", "exec")
PY

# 2. Structural wiring in compose & deploy-hetzner.yml
grep -q 'path: ./pool-desktop.env' "$compose" || fail "compose missing optional pool-desktop.env"
grep -q 'path: ./pool-saas.env' "$compose"    || fail "compose missing optional pool-saas.env"
grep -q 'required: false' "$compose"          || fail "compose env_file missing required: false"
if grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED' "$compose"; then fail "compose must not add RESUME_UNCLAIMED directly"; fi
if grep -q 'TAMMA_MIGRATE_ONLY' "$compose"; then fail "compose must not hardcode TAMMA_MIGRATE_ONLY"; fi
if grep -q 'docker events' "$upgrade"; then fail "upgrade-cell-pool.sh must not use docker events"; fi
if grep -q '\.sha256' "$upgrade"; then fail "upgrade-cell-pool.sh must not create .sha256 files"; fi
if grep -q 'mktemp.*tok' "$remote" "$upgrade"; then fail "admin token must never be written to disk"; fi
grep -q 'deploy\.lock' "$upgrade"                                          || fail "upgrade-cell-pool.sh missing deploy.lock"
grep -q 'deploy\.lock' "$wf"                                               || fail "deploy-hetzner.yml missing deploy.lock"
grep -q 'a cell move is running, start this deploy again afterwards' "$wf" || fail "deploy-hetzner.yml missing lock message"
grep -q 'SAVED_ELSA_TAG_DESKTOP:' "$wf"                                    || fail "deploy-hetzner.yml missing SAVED_ELSA_TAG_DESKTOP"
grep -q 'need >= 2\.24\.0' "$wf"                                           || fail "deploy-hetzner.yml Compose preflight not >= 2.24.0"
grep -q 'pool_upgrade_accept_unclean_stop:' "$wf"                          || fail "deploy-hetzner.yml missing accept_unclean_stop"
grep -q 'pool_upgrade_accept_unexpected_runs:' "$wf"                       || fail "deploy-hetzner.yml missing accept_unexpected_runs"
grep -q 'invoke-pool-move.sh' "$wf"                                        || fail "deploy-hetzner.yml does not call invoke-pool-move.sh"
grep -q 'apply-pool-pins.sh' "$wf"                                         || fail "deploy-hetzner.yml does not call apply-pool-pins.sh"
grep -q 'POOLS_SKIPPED' "$wf"                                              || fail "deploy-hetzner.yml missing POOLS_SKIPPED"
grep -q 'unexpected-runs.sh' "$invoke"                                     || fail "invoke-pool-move.sh missing unexpected-runs.sh upload"
grep -q '9>&-' deploy/hetzner/unexpected-runs.sh                           || fail "unexpected-runs.sh missing 9>&-"
# Round 6 Point 6: stuck-runs.sh must run only once at end of deploy-hetzner.yml (no duplicate block).
[ "$(grep -c 'bash stuck-runs\.sh docker-compose\.cells\.yml desktop saas' "$wf")" -eq 1 ] \
  || fail "deploy-hetzner.yml has duplicate stuck-runs.sh block"

# Point 3 structural check: every background launch in roll-cells.sh and upgrade-cell-pool.sh closes FD 9.
grep -q '2>/dev/null 9>&- &' "$roll"    || fail "roll-cells.sh background docker events missing 9>&-"
# shellcheck disable=SC2016
grep -q '>>"\$DETAIL_LOG" 2>&1 9>&- &' "$upgrade" || fail "upgrade-cell-pool.sh background compose stop missing 9>&-"
# shellcheck disable=SC2016
grep -q 'wait_cell_ready "\$CELL1" 9>&- &' "$upgrade" || fail "upgrade-cell-pool.sh background wait_cell_ready missing 9>&-"

# Point 4 structural check: neither deploy-hetzner.yml nor invoke-pool-move.sh uploads directly to /opt/tamma-brain/deploy/<file>.
if grep -qE '"\$\{TARGET\}:/opt/tamma-brain/deploy/(docker-compose\.cells\.yml|roll-cells\.sh|apply-pool-pins\.sh|paused-runs\.sh|stuck-runs\.sh)"' "$wf"; then
  fail "deploy-hetzner.yml uploaded shared files directly outside deploy.lock"
fi
grep -q 'TAMMA_MIGRATE_ONLY=true' "$upgrade" || fail "upgrade-cell-pool.sh missing optional TAMMA_MIGRATE_ONLY=true hook"
grep -q 'pool_upgrade_migrate_only:' "$wf"   || fail "deploy-hetzner.yml missing pool_upgrade_migrate_only input"
# shellcheck disable=SC2016
grep -q '\.stage-\${OP_ID}-\${RUN_ATTEMPT}' "$invoke" || fail "invoke-pool-move.sh missing per-run staging dir"

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT

# Point 5 test: extract deploy-cells.txt read block from deploy-hetzner.yml and run with stub ssh.
# Fails before fix because `|| true` turned a failed ssh cat into an empty list!
mkdir -p "$stub/p5/bin"
p5_block="$(awk '
  /^          ALL_CELLS="\$CELLS"$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^          read -r -a CELL_LIST <<<"\$CELLS"$/ { exit }
' "$wf")"
grep -q 'deploy-cells.txt' <<<"$p5_block" || fail "Point 5: could not extract deploy-cells.txt block"
cat > "$stub/p5/bin/ssh" <<'STUB'
#!/usr/bin/env bash
case "${STUB_P5_MODE}" in
  fail)  exit 255 ;;
  empty) printf '' ;;
  none)  printf 'NONE\n' ;;
  ok)    printf 'desktop-cell-1=desktop saas-cell-1=saas\n' ;;
esac
STUB
chmod +x "$stub/p5/bin/ssh"
for bad_mode in fail empty; do
  rc=0
  PATH="$stub/p5/bin:$PATH" STUB_P5_MODE="$bad_mode" DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop" TARGET=h \
    bash -eo pipefail -c "SSH_OPTS=(); $p5_block" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 5: deploy-cells.txt mode=${bad_mode} silently succeeded instead of failing deploy"
done
p5_none="$(PATH="$stub/p5/bin:$PATH" STUB_P5_MODE=none DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop" TARGET=h \
  bash -eo pipefail -c "SSH_OPTS=(); $p5_block; printf 'n=%s skip=%s\n' \"\${#CELL_LIST[@]}\" \"\$POOLS_SKIPPED\"")"
[ "$p5_none" = "n=0 skip=1" ] || fail "Point 5: NONE mode got [$p5_none], want [n=0 skip=1]"
p5_ok="$(PATH="$stub/p5/bin:$PATH" STUB_P5_MODE=ok DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop saas-cell-1=saas" TARGET=h \
  bash -eo pipefail -c "SSH_OPTS=(); $p5_block; printf 'n=%s skip=%s\n' \"\${#CELL_LIST[@]}\" \"\${POOLS_SKIPPED:-0}\"")"
[ "$p5_ok" = "n=2 skip=0" ] || fail "Point 5: ok mode got [$p5_ok], want [n=2 skip=0]"

# 3. apply-pool-pins.sh: unfinished move, one-off tag keeps pin, saved var clears pin
mkdir -p "$stub/pins/state"
cat > "$stub/pins/old.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
ENV
cat > "$stub/pins/new.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
ENV

printf 'MOVE_ACTION=upgrade\n' > "$stub/pins/state/move-desktop.env"
cells_out="$(bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"$stub/pins/err")"
[ "$cells_out" = "saas-cell-1=saas saas-cell-2=saas" ] || fail "unfinished move not excluded"
grep -q 'unfinished whole-pool move' "$stub/pins/err" || fail "missing unfinished move notice"
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa$' "$stub/pins/new.env" || fail "unfinished move image overwritten"
rm -f "$stub/pins/state/move-desktop.env"

printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "one-off tag cleared pin while saved variable was still old"

cp "$stub/pins/old.env" "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc$' "$stub/pins/new.env" || fail "pin did not override old tag"

printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-ccccccc" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ ! -f "$stub/pins/state/pin-desktop.env" ] || fail "pin not cleared when saved variable matched"

# 4. Input guards in invoke-pool-move.sh (restore rejects typed tag)
mkdir -p "$stub/ssh"
touch "$stub/ssh/id" "$stub/ssh/known_hosts"
rc=0
ADMIN_TOKEN="tok" bash "$invoke" op1 restore desktop sha-abc1234 0 root@example 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "invoke-pool-move.sh allowed typed image tag for restore"

# 5. Fast stub tests for upgrade-cell-pool.sh + live Point 1/2/3/4 tests
mkdir -p "$stub/u/bin" "$stub/u/state"
touch "$stub/u/docker-compose.cells.yml"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

cat > "$stub/u/stuck-runs.sh" <<'STUB'
#!/usr/bin/env bash
echo "stuck runs: $2 ${STUB_STUCK:-none}"
STUB
cat > "$stub/u/unexpected-runs.sh" <<'STUB'
#!/usr/bin/env bash
nb="${STUB_UNEXP_NB:-none}"
db="${STUB_UNEXP_DB:-none}"
if [ -n "${STUB_UNEXP_REASON:-}" ]; then echo "unexpected runs reason: ${STUB_UNEXP_REASON}" >&2; fi
if [ -n "${STUB_UNEXP_RAW_ERR:-}" ]; then echo "${STUB_UNEXP_RAW_ERR}" >&2; fi
echo "unexpected runs (non-brain): $2 ${nb}"
if [ "$nb" = "some" ] && [ -n "${STUB_UNEXP_NB_DEFS:-}" ]; then echo "unexpected runs (non-brain) definitions: $2 ${STUB_UNEXP_NB_DEFS}"; fi
echo "unexpected runs (disabled-brain): $2 ${db}"
if [ "$db" = "some" ] && [ -n "${STUB_UNEXP_DB_DEFS:-}" ]; then echo "unexpected runs (disabled-brain) definitions: $2 ${STUB_UNEXP_DB_DEFS}"; fi
[ "$nb" = "none" ] && [ "$db" = "none" ] && exit 0
exit 1
STUB
chmod +x "$stub/u/stuck-runs.sh" "$stub/u/unexpected-runs.sh"

cat > "$stub/u/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
method="GET" url="" body=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    --data-binary) body="$2"; shift 2 ;;
    http://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
hdr="$(cat || true)"
grep -q 'Authorization: Bearer test-admin-secret' <<<"$hdr" || { echo "missing token" >&2; exit 22; }
printf '%s %s %s\n' "$method" "$url" "$body" >> "$STUB_LOG"
if [[ "$url" == */v1/admin/cells/offline ]]; then
  cid="$(sed -n 's/.*"cell_id": *"\([^"]*\)".*/\1/p' <<<"$body")"
  echo "offline" > "$STUB_DIR/status.$cid"
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells/register ]]; then
  cid="$(sed -n 's/.*"cell_id": *"\([^"]*\)".*/\1/p' <<<"$body")"
  if [ "${STUB_HALF_REOPEN:-0}" = "1" ] && [ "$cid" = "desktop-cell-2" ]; then exit 22; fi
  echo "active" > "$STUB_DIR/status.$cid"
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells ]]; then
  s1="$(cat "$STUB_DIR/status.desktop-cell-1" 2>/dev/null || echo active)"
  s2="$(cat "$STUB_DIR/status.desktop-cell-2" 2>/dev/null || echo active)"
  ss1="$(cat "$STUB_DIR/status.saas-cell-1" 2>/dev/null || echo "${STUB_SAAS_STATUS:-active}")"
  ss2="$(cat "$STUB_DIR/status.saas-cell-2" 2>/dev/null || echo "${STUB_SAAS_STATUS:-active}")"
  printf '{"cells":[{"cell_id":"desktop-cell-1","pool":"desktop","base_url":"http://desktop-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"saas-cell-1","pool":"saas","base_url":"http://saas-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"saas-cell-2","pool":"saas","base_url":"http://saas-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0}]}\n' "$s1" "$s2" "$ss1" "$ss2"
  exit 0
fi
printf '{"ok":true}\n'
STUB

cat > "$stub/u/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
cmd="${1:-}"; shift || true
case "$cmd" in
  ps) echo ""; exit 0 ;;
  image)
    if [[ "$*" == *"{{.Id}}"* ]]; then echo "sha256:stub-image-id"; fi
    exit 0 ;;
  inspect)
    fmt=""
    while [ "$#" -gt 0 ]; do
      case "$1" in --format|-f) fmt="$2"; shift 2 ;; *) shift ;; esac
    done
    case "$fmt" in
      "{{.Image}}") echo "sha256:stub-image-id" ;;
      *".State.Running"*) echo "exited false" ;;
      *) if [ "${STUB_UNCLEAN:-0}" = "1" ]; then echo "exited 137 false"; else echo "exited 0 false"; fi ;;
    esac
    exit 0 ;;
  exec)
    while [[ "${1:-}" == -* ]]; do shift; done
    shift
    case "${1:-}" in
      pg_isready) exit 0 ;;
      pg_dump) printf 'PGDMP-stub\n'; exit 0 ;;
      pg_restore) cat >/dev/null; exit 0 ;;
      df) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda 9999999 1000 9998999 1%% /var/lib/postgresql/data\n'; exit 0 ;;
      sh)
        sql="$(cat || true)"
        if grep -q "DROP DATABASE" <<<"$sql"; then printf 'db_drop\n' >> "$STUB_LOG"; fi
        if grep -q "pg_restore" <<<"$*"; then printf 'db_restore\n' >> "$STUB_LOG"; fi
        if grep -q "pg_database_size" <<<"$sql"; then echo "1048576"; fi
        exit 0 ;;
    esac
    exit 0 ;;
  compose)
    while [ "$#" -gt 0 ]; do
      case "$1" in -f|-p|--profile) shift 2 ;; *) break ;; esac
    done
    sub="${1:-}"; shift || true
    printf 'compose %s %s\n' "$sub" "$*" >> "$STUB_LOG"
    case "$sub" in
      config|stop|up|run) exit 0 ;;
      ps) echo "cid-stub"; exit 0 ;;
      exec)
        svc=""
        for a in "$@"; do
          if [[ "$a" =~ ^(desktop|saas)-cell-[12]$ ]]; then svc="$a"; break; fi
        done
        hc_fail=0
        if [ -n "${STUB_FAIL_HEALTH_AFTER:-}" ]; then
          hc_file="${STUB_DIR}/hc.count"
          printf x >> "$hc_file"
          hc_n="$(wc -c < "$hc_file" | tr -d ' ')"
          if [ "$hc_n" -gt "$STUB_FAIL_HEALTH_AFTER" ]; then hc_fail=1; fi
        fi
        if [ "$hc_fail" -eq 1 ] || [ "${STUB_UNHEALTHY:-0}" = "1" ] || { [ -n "${STUB_UNHEALTHY_CELL:-}" ] && [ "$svc" = "$STUB_UNHEALTHY_CELL" ]; }; then
          printf '{"ready":false}\n'
        else
          printf '{"ready":true}\n'
        fi
        exit 0 ;;
    esac
    ;;
esac
STUB
chmod +x "$stub/u/bin/curl" "$stub/u/bin/docker"
if ! command -v flock >/dev/null 2>&1; then
  printf '#!/usr/bin/env bash\nexit 0\n' > "$stub/u/bin/flock"
  chmod +x "$stub/u/bin/flock"
fi

run_u() {
  local op_id="$1" action="$2"; shift 2
  local pool="${STUB_POOL:-desktop}"
  printf '%s' "test-admin-secret" | env PATH="$stub/u/bin:$PATH" \
    OP_ID="$op_id" STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 WAIT_TIMEOUT=2 \
    "$@" bash "$upgrade" "$action" "$stub/u/docker-compose.cells.yml" -- "$pool"
}

if ! command -v flock >/dev/null 2>&1; then
  echo "SKIP: flock not installed on this host (live flock & upgrade-cell-pool.sh stub checks run on Linux/CI)"
else
  # Point 3 live test: background process started under FD 9 (roll-cells watch_events) MUST NOT hold lock after parent dies!
  mkdir -p "$stub/fd9/bin"
  cat > "$stub/fd9/bin/docker" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = "events" ]; then sleep 30; fi
STUB
  chmod +x "$stub/fd9/bin/docker"
  watch_fn="$(awk '/^watch_events\(\)/ { on=1 } on { print } on && /^}$/ { exit }' "$roll")"
  (
    exec 9>"$stub/fd9/deploy.lock"
    flock -n 9
    PATH="$stub/fd9/bin:$PATH"
    # shellcheck disable=SC2034
    stop_event_format='{{.Action}}'
    eval "$watch_fn"
    watch_events cid1 0
    # shellcheck disable=SC2154
    printf '%s' "$events_pid" > "$stub/fd9/ev.pid"
  )
  ev_pid="$(cat "$stub/fd9/ev.pid")"
  if ! flock -n "$stub/fd9/deploy.lock" true 2>/dev/null; then
    fail "Point 3: background docker events inherited FD 9 and kept deploy.lock held after parent exited!"
  fi
  kill "$ev_pid" 2>/dev/null || true

  # Point 4 live test: invoke-pool-move.sh while deploy.lock is held MUST NOT touch shared files and MUST remove staging dir!
  mkdir -p "$stub/p4/bin" "$stub/p4/deploy" "$stub/p4/state"
  printf 'SENTINEL-COMPOSE\n' > "$stub/p4/deploy/docker-compose.cells.yml"
  printf 'SENTINEL-SCRIPT\n'  > "$stub/p4/deploy/upgrade-cell-pool.sh"
  cat > "$stub/p4/bin/scp" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
args=("$@"); src="${args[$((${#args[@]}-2))]}"; dst="${args[$((${#args[@]}-1))]}"
dst_path="${dst#*:}"; mkdir -p "$(dirname "$dst_path")"; cp "$src" "$dst_path"
STUB
  cat > "$stub/p4/bin/ssh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
exec bash -c "${!#}"
STUB
  chmod +x "$stub/p4/bin/scp" "$stub/p4/bin/ssh"
  (
    exec 9>"$stub/p4/state/deploy.lock"
    flock -n 9
    rc=0
    ADMIN_TOKEN="tok" RUN_ATTEMPT="9" SSH_BIN="$stub/p4/bin/ssh" SCP_BIN="$stub/p4/bin/scp" \
      REMOTE_DEPLOY_DIR="$stub/p4/deploy" TAMMA_DEPLOY_DIR="$stub/p4/deploy" TAMMA_STATE_DIR="$stub/p4/state" \
      SKIP_DOCKER_PULL=1 bash "$invoke" op-p4 upgrade desktop sha-abcdef1 0 local@host 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
    [ "$rc" -ne 0 ] || echo "FAIL_LOCK" > "$stub/p4/err"
  )
  [ ! -f "$stub/p4/err" ] || fail "Point 4: invoke-pool-move.sh succeeded while deploy.lock was held"
  [ "$(cat "$stub/p4/deploy/docker-compose.cells.yml")" = "SENTINEL-COMPOSE" ] || fail "Point 4: shared compose file overwritten outside lock"
  [ "$(cat "$stub/p4/deploy/upgrade-cell-pool.sh")" = "SENTINEL-SCRIPT" ] || fail "Point 4: shared script overwritten outside lock"
  [ ! -d "$stub/p4/deploy/.stage-op-p4-9" ] || fail "Point 4: per-run staging dir was not removed afterwards"

  # 5a-migrate. Optional RUN_MIGRATE_ONLY=1 runs TAMMA_MIGRATE_ONLY=true once before starting cells.
  : > "$stub/u/log"
  out="$(run_u op-mig upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-mig1111" RUN_MIGRATE_ONLY=1 2>&1)" || fail "migrate-only move failed: $out"
  grep -q '^compose run --rm --no-deps -T -e TAMMA_MIGRATE_ONLY=true desktop-cell-1$' "$stub/u/log" || fail "migrate-only did not run"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-mig1111$' <<<"$out" || fail "migrate-only missing POOL_MOVE_DONE"

  # 5a. Happy move: stdin token, NO /drain, pool-desktop.env written, done file created, same OP_ID idempotent.
  : > "$stub/u/log"
  out="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "happy move failed: $out"
  if grep -q '/v1/admin/cells/drain' "$stub/u/log"; then fail "must NEVER call /drain"; fi
  grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "did not start both cells together"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$out" || fail "missing POOL_MOVE_DONE"
  grep -qE '^>>> \[desktop\] pool closed duration \(upgrade\): [0-9]+s \(drain=[0-9]+s stop=[0-9]+s backup=[0-9]+s check=[0-9]+s db=[0-9]+s start_health=[0-9]+s stuck=[0-9]+s reopen=[0-9]+s\); the gateway holds requests up to 45s while closed unless waiter limits are reached$' <<<"$out" \
    || fail "missing per-phase closed duration line (with stuck & 45s wording): $out"
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" || fail "pool-desktop.env not written"
  [ ! -f "$stub/u/state/move-desktop.env" ] && [ -f "$stub/u/state/done-desktop.env" ] || fail "move not renamed to done"
  : > "$stub/u/log"
  idem="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "same OP_ID failed: $idem"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$idem" || fail "same OP_ID missing final line"
  [ ! -s "$stub/u/log" ] || fail "same OP_ID should not have called gateway/docker again"

  # 5b. Refuse closing desktop while saas is closed (true state: was not closed).
  rc=0; out="$(run_u op-other upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_SAAS_STATUS=offline 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then fail "did not refuse while other pool closed: $out"; fi

  # 5c. Fix-forward takeover after bad target image (unhealthy) keeps the 1 checked backup!
  rc=0; run_u op-bad upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-bad0001" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "bad target image should fail health check"
  # shellcheck disable=SC1091
  bak_before="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  out="$(run_u op-fix upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-fix0002" 2>&1)" || fail "fix-forward takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-fix0002$' <<<"$out" || fail "fix-forward missing POOL_MOVE_DONE"
  # shellcheck disable=SC1091
  bak_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_before" = "$bak_after" ] || fail "fix-forward created a second backup"

  # Point 2 live test: interrupted restore OR reset_empty (DB_STATE set) MUST refuse upgrade, allow restore & reset_empty!
  for dirty in restore reset_empty; do
    cp "$stub/u/state/done-desktop.env" "$stub/u/state/move-desktop.env"
    sed -i.bak -e 's/^PHASE=.*/PHASE='\'''\''/' -e "s/^DB_STATE=.*/DB_STATE=${dirty}/" -e "s/^MOVE_ACTION=.*/MOVE_ACTION=${dirty}/" "$stub/u/state/move-desktop.env"
    rm -f "$stub/u/state/move-desktop.env.bak"
    rc=0; out="$(run_u "op-dirty-upg-${dirty}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-bad9999" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "db_unfinished" <<<"$out"; then
      fail "Point 2: upgrade was allowed while DB_STATE=${dirty} was unfinished! out=$out"
    fi
    if [ "$dirty" = "restore" ]; then
      out="$(run_u "op-dirty-fin-${dirty}" restore 2>&1)" || fail "Point 2: finishing restore failed: $out"
    else
      out="$(run_u "op-dirty-fin-${dirty}" reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-emp0004" 2>&1)" || fail "Point 2: finishing reset_empty failed: $out"
    fi
    grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "Point 2: finishing ${dirty} missing POOL_MOVE_DONE"
  done

  # 5e. Unclean stop fails closed by default; ACCEPT_UNCLEAN_STOP=1 finishes.
  rc=0; run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "unclean stop should fail closed"
  out="$(run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 ACCEPT_UNCLEAN_STOP=1 2>&1)" || fail "accept unclean failed: $out"
  grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "missing POOL_MOVE_DONE after accept unclean"

  # 5f. Stuck runs 'some', 'unknown', and missing stuck-runs.sh all report and reopen.
  for st in some unknown; do
    out="$(run_u "op-st-$st" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next333" STUB_STUCK="$st" 2>&1)" || fail "stuck=$st failed"
    grep -q "^stuck runs: desktop ${st}$" <<<"$out" || fail "missing stuck=$st"
  done
  out="$(run_u op-missing upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next334" STUCK_RUNS_SCRIPT="$stub/nope.sh" 2>&1)" || fail "missing stuck script failed"
  grep -q '^stuck runs: desktop unknown$' <<<"$out" || fail "missing stuck script did not report unknown"

  # Point 1 live test: half-failed reopen leaves PHASE=reopening; simulate desktop-cell-1 active (killed right after 1st register):
  # - restore & reset_empty are REFUSED once PHASE=reopening
  # - fix-forward with a DIFFERENT upgrade image MUST close offline AND run compose stop -t BEFORE compose up -d,
  #   while skipping backup and DB!
  rc=0; run_u op-half upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "half reopen should fail"
  echo "active" > "$stub/u/status.desktop-cell-1"
  rc=0; run_u op-r-refuse restore >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "restore should be refused once phase=reopening is set"
  rc=0; run_u op-e-refuse reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next445" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "reset_empty should be refused once phase=reopening is set"
  # shellcheck disable=SC1091
  bak_p1="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  # If fix-forward fails during stop (unclean), PHASE becomes fix_forward so a retry of the SAME
  # fix-forward image STILL closes and stops cleanly while keeping DB untouched and refusing restore.
  rc=0; out_ff_unc="$(run_u op-ff-unclean upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" STUB_UNCLEAN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1: unclean stop during fix-forward should fail closed"
  grep -q '^PHASE=fix_forward$' "$stub/u/state/move-desktop.env" || fail "Point 1: PHASE not persisted as fix_forward"
  if grep -q 'or run restore' <<<"$out_ff_unc"; then
    fail "Round 6 Point 6: fix_forward unclean_stop falsely advised running restore: $out_ff_unc"
  fi
  rc=0; out_ff_ref="$(run_u op-r-refuse2 restore 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1: restore must remain refused in PHASE=fix_forward"
  grep -q 'restore and reset_empty are refused' <<<"$out_ff_ref" || fail "Round 6 Point 6: fix_forward refusal missing clear advice: $out_ff_ref"
  : > "$stub/u/log"
  out="$(run_u op-ff-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" 2>&1)" || fail "Point 1: fix-forward during reopening failed: $out"
  grep -q '/v1/admin/cells/offline' "$stub/u/log" || fail "Point 1: fix-forward during reopening did NOT close pool offline!"
  grep -q '^compose stop -t 60 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "Point 1: fix-forward during reopening did NOT run verified 60s clean stop!"
  grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "Point 1: fix-forward during reopening did not start cells"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next446$' <<<"$out" || fail "Point 1: missing POOL_MOVE_DONE"
  # shellcheck disable=SC1091
  bak_p1_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_p1" = "$bak_p1_after" ] || fail "Point 1: fix-forward during reopening unexpectedly re-ran backup"

  # 5g. Unexpected unfinished runs check (while stopped, after backup, before start):
  #     - some of (a) non-brain stops move with cells stopped & backup kept, clear decision message
  #     - some of (b) disabled-brain stops move; explicit ACCEPT_UNEXPECTED_RUNS=1 continues with same backup
  #     - unknown (missing script) stops move; ACCEPT_UNEXPECTED_RUNS=1 continues
  #     - reset_empty skips the check even when unexpected runs exist
  : > "$stub/u/log"
  rc=0; out="$(run_u op-unexp-a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_NB=some STUB_UNEXP_NB_DEFS="create-issues" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "unexpected_runs" <<<"$out" || ! grep -q "pool_upgrade_accept_unexpected_runs=true" <<<"$out"; then
    fail "unexpected non-brain runs did not stop with clear decision message: $out"
  fi
  grep -q '^unexpected runs (non-brain): desktop some$' <<<"$out" || fail "missing non-brain=some line"
  grep -q '^unexpected runs (non-brain) definitions: desktop create-issues$' <<<"$out" || fail "missing non-brain definitions line: $out"
  grep -q '^unexpected runs (disabled-brain): desktop none$' <<<"$out" || fail "missing disabled-brain=none line"
  if grep -q '^compose up ' "$stub/u/log"; then fail "started new cells despite unexpected non-brain runs"; fi
  # shellcheck disable=SC1091
  bak_unexp="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ -n "$bak_unexp" ] && [ -f "$bak_unexp" ] || fail "backup was not kept when unexpected runs stopped move"

  rc=0; out="$(run_u op-unexp-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_DB=some STUB_UNEXP_DB_DEFS="research" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (disabled-brain): desktop some$' <<<"$out" \
     || ! grep -q '^unexpected runs (disabled-brain) definitions: desktop research$' <<<"$out"; then
    fail "unexpected disabled-brain runs did not stop move with definition list: $out"
  fi
  out="$(run_u op-unexp-acc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_DB=some ACCEPT_UNEXPECTED_RUNS=1 2>&1)" \
    || fail "explicit ACCEPT_UNEXPECTED_RUNS=1 did not allow continuing: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next340$' <<<"$out" || fail "missing POOL_MOVE_DONE after accepting unexpected runs"
  # shellcheck disable=SC1091
  bak_unexp_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_unexp" = "$bak_unexp_after" ] || fail "accepting unexpected runs created a second backup"

  rc=0; out="$(run_u op-unexp-reason upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" STUB_UNEXP_NB=unknown STUB_UNEXP_DB=unknown STUB_UNEXP_REASON="database" STUB_UNEXP_RAW_ERR="FATAL: secret_table" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs reason: database$' <<<"$out" || grep -q 'secret_table' <<<"$out"; then
    fail "fixed-word unknown reason not forwarded cleanly: $out"
  fi
  rc=0; out="$(run_u op-unexp-unk upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" UNEXPECTED_RUNS_SCRIPT="$stub/nope.sh" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop unknown$' <<<"$out"; then
    fail "missing unexpected-runs script did not stop with unknown: $out"
  fi
  out="$(run_u op-unexp-unk-acc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" UNEXPECTED_RUNS_SCRIPT="$stub/nope.sh" ACCEPT_UNEXPECTED_RUNS=1 2>&1)" \
    || fail "ACCEPT_UNEXPECTED_RUNS=1 did not allow continuing past unknown: $out"
  grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "missing POOL_MOVE_DONE after accepting unknown"

  out="$(run_u op-unexp-reset reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" STUB_UNEXP_NB=some STUB_UNEXP_DB=some 2>&1)" \
    || fail "reset_empty should skip unexpected-runs check: $out"
  if grep -q '^unexpected runs ' <<<"$out"; then fail "reset_empty ran unexpected-runs check"; fi
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-next342$' <<<"$out" || fail "reset_empty missing POOL_MOVE_DONE"
  # Round 6 Point 3: reset_empty onto a new engine MUST enable TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true!
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" \
    || fail "Round 6 Point 3: reset_empty did not turn on TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true"

  # Round 6 Point 3 (second half): restore after reset_empty from unset OLD_RESUME MUST keep OLD_RESUME (unset)!
  rm -f "$stub/u/pool-desktop.env"
  out="$(run_u op-r6-p3-reset reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next343" 2>&1)" || fail "r6-p3 reset failed: $out"
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" || fail "r6-p3 reset did not write resume=true"
  out="$(run_u op-r6-p3-rest restore 2>&1)" || fail "r6-p3 restore failed: $out"
  [ ! -f "$stub/u/pool-desktop.env" ] || fail "Round 6 Point 3: restore did not restore earlier unset resume switch"

  # Round 6 Point 1: repeating a restore after DB step completed (PHASE=db_done, e.g. killed after one cell
  # started or after pin) MUST NOT drop or reload the database again!
  : > "$stub/u/log"
  rc=0; run_u op-r6-p1-1 restore STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "r6-p1 restore with unhealthy cell should fail"
  grep -q '^PHASE=db_done$' "$stub/u/state/move-desktop.env" || fail "Round 6 Point 1: PHASE=db_done not saved before cells started!"
  grep -q '^db_drop$' "$stub/u/log" || fail "r6-p1 first restore did not drop DB"
  : > "$stub/u/log"
  out="$(run_u op-r6-p1-2 restore 2>&1)" || fail "Round 6 Point 1: repeated restore from db_done failed: $out"
  if grep -qE '^db_drop$|^db_restore$' "$stub/u/log"; then
    fail "Round 6 Point 1: repeated restore after db_done dropped/reloaded the database again!"
  fi
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "r6-p1 repeated restore missing POOL_MOVE_DONE"

  # Round 6 Point 2: saas MUST NOT move while desktop is unfinished or either desktop cell is offline/unhealthy!
  printf 'TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' >> "$stub/u/.env"
  # 2a: desktop killed with 1 cell registered (move-desktop.env exists, desktop-cell-1 active, desktop-cell-2 offline)
  cp "$stub/u/state/done-desktop.env" "$stub/u/state/move-desktop.env"
  echo "active" > "$stub/u/status.desktop-cell-1"
  echo "offline" > "$stub/u/status.desktop-cell-2"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then
    fail "Round 6 Point 2: saas started while desktop was unfinished (1 cell registered)! out=$out"
  fi
  # 2b: even without move-desktop.env, if desktop-cell-2 is offline -> saas refuses!
  rm -f "$stub/u/state/move-desktop.env"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Round 6 Point 2: saas started while desktop-cell-2 was offline!"
  # 2c: both desktop cells active, but desktop-cell-2 fails live health check -> saas refuses!
  echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-c upgrade STUB_UNHEALTHY_CELL=desktop-cell-2 TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Round 6 Point 2: saas started while desktop-cell-2 failed live health check!"
  # 2d: desktop never completed (done-desktop.env absent) -> saas refuses!
  mv "$stub/u/state/done-desktop.env" "$stub/u/state/done-desktop.env.bak"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-d upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Round 6 Point 2: saas started before desktop move completed (no done-desktop.env)!"
  mv "$stub/u/state/done-desktop.env.bak" "$stub/u/state/done-desktop.env"
  # 2e: desktop completed + both desktop cells active & healthy -> saas succeeds!
  out="$(STUB_POOL=saas run_u op-r6-p2-ok upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" \
    || fail "Round 6 Point 2: saas failed even though desktop is finished and healthy: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=saas tag=sha-next555$' <<<"$out" || fail "r6-p2 saas missing POOL_MOVE_DONE"

  # 5h. Restore from done file succeeds; backup retention keeps <= 2 and no .sha256 files exist.
  out="$(run_u op-rest restore 2>&1)" || fail "restore from done file failed: $out"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "restore missing POOL_MOVE_DONE"
  cnt="$(find "$stub/u/state" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')"
  [ "$cnt" -le 2 ] || fail "backup retention left $cnt backups (want <= 2)"
  [ "$(find "$stub/u/state" -maxdepth 1 -name '*.sha256' | wc -l | tr -d ' ')" -eq 0 ] || fail "unexpected .sha256 file created"

  # Final review Point 1: stale retry MUST be refused ("superseded by a later operation; nothing done")
  # for reset_empty, restore, upgrade, and an older finished op after a later move finished.
  # 1a. reset_empty interrupted as A -> finished by B -> stale retry of A MUST NOT drop DB or close pool!
  rc=0; run_u op-stale-reset-A reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next601" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1a: op-stale-reset-A should fail unhealthy"
  out="$(run_u op-stale-reset-B reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next601" 2>&1)" || fail "Point 1a: B takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-next601$' <<<"$out" || fail "Point 1a: B missing POOL_MOVE_DONE"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-stale-reset-A reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next601" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "superseded by a later operation; nothing done" <<<"$out"; then
    fail "Point 1a: stale reset_empty A was not refused as superseded! rc=$rc out=$out"
  fi
  if grep -qE 'db_drop|/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1a: stale reset_empty A touched pool or DB! log=$(cat "$stub/u/log")"
  fi

  # 1b. restore interrupted as A -> finished by B -> stale retry of A MUST NOT drop/reload DB or close pool!
  rc=0; run_u op-stale-rest-A restore STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1b: op-stale-rest-A should fail unhealthy"
  out="$(run_u op-stale-rest-B restore 2>&1)" || fail "Point 1b: B restore takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "Point 1b: B restore missing POOL_MOVE_DONE"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-stale-rest-A restore 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "superseded by a later operation; nothing done" <<<"$out"; then
    fail "Point 1b: stale restore A was not refused as superseded! rc=$rc out=$out"
  fi
  if grep -qE 'db_drop|db_restore|/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1b: stale restore A touched pool or DB! log=$(cat "$stub/u/log")"
  fi

  # 1c. upgrade interrupted as A -> finished by B -> stale retry of A refused; also older finished op (op-1) refused!
  rc=0; run_u op-stale-upg-A upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next602" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1c: op-stale-upg-A should fail unhealthy"
  out="$(run_u op-stale-upg-B upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next602" 2>&1)" || fail "Point 1c: B upgrade takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next602$' <<<"$out" || fail "Point 1c: B upgrade missing POOL_MOVE_DONE"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-stale-upg-A upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next602" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "superseded by a later operation; nothing done" <<<"$out"; then
    fail "Point 1c: stale upgrade A was not refused as superseded! rc=$rc out=$out"
  fi
  if grep -q '/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1c: stale upgrade A closed the pool!"
  fi
  : > "$stub/u/log"
  rc=0; out="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "superseded by a later operation; nothing done" <<<"$out"; then
    fail "Point 1d: older finished op-1 was not refused as superseded after later moves! rc=$rc out=$out"
  fi
  [ ! -s "$stub/u/log" ] || fail "Point 1d: older finished op-1 should not have touched gateway/docker"

  # Final review Point 2a: cell turns unhealthy AFTER initial wait_cell_ready (2 probes) and BEFORE register ->
  # MUST fail pre_reopen_health, open NOTHING (no /register call), and keep pool CLOSED!
  rm -f "$stub/u/hc.count"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-pre-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next603" STUB_FAIL_HEALTH_AFTER=2 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "pre_reopen_health" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "Point 2a: pre-reopen health failure did not stop cleanly closed! rc=$rc out=$out"
  fi
  if grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "Point 2a: pre-reopen health failure still registered a cell!"
  fi
  # Cleanly finish op-pre-reopen (same owner!) so pool is open again.
  rm -f "$stub/u/hc.count"
  out="$(run_u op-pre-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next603" 2>&1)" || fail "Point 2a cleanup failed: $out"

  # Final review Point 2b: both cells pass wait_cell_ready (2) AND pre-reopen check (2 -> total 4), then fail
  # post-reopen live health check (5th probe) -> MUST close both cells back offline and report CLOSED!
  rm -f "$stub/u/hc.count"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-post-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next604" STUB_FAIL_HEALTH_AFTER=4 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_reopen_health" <<<"$out" || ! grep -q "closed both cells again" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "Point 2b: post-reopen health failure did not close pool back! rc=$rc out=$out"
  fi
  [ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] \
    || fail "Point 2b: cells were not closed back offline after post-reopen health failure"
  rm -f "$stub/u/hc.count"
  out="$(run_u op-post-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next604" 2>&1)" || fail "Point 2b cleanup failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next604$' <<<"$out" || fail "Point 2b cleanup missing POOL_MOVE_DONE"
fi

if [ "$failures" -gt 0 ]; then echo "test-upgrade-cell-pool.sh: $failures failure(s)" >&2; exit 1; fi
echo "test-upgrade-cell-pool.sh: all checks passed"
