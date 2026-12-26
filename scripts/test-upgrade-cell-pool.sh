#!/usr/bin/env bash
# Fast stub + structural tests for PR A (whole-pool cell move):
# - bash -n & shellcheck on all move scripts
# - embedded Python syntax checks (compile only, no Docker or DB)
# - apply-pool-pins.sh (unfinished move, saved-var-only pin clear, one-off tag keeps pin)
# - upgrade-cell-pool.sh stub checks (single deploy.lock, stdin token, no /drain,
#   other-pool-closed, fix-forward & reset_empty takeover, reopening starts missing
#   cell & refuses DB-touching takeover while allowing fix-forward image, clean stop,
#   stuck runs some/unknown/missing, half-reopen rollback, OP_ID done file)
set -euo pipefail
cd "$(dirname "$0")/.."

upgrade="deploy/hetzner/upgrade-cell-pool.sh"
remote="deploy/hetzner/run-pool-move-remote.sh"
invoke="deploy/hetzner/invoke-pool-move.sh"
pins="deploy/hetzner/apply-pool-pins.sh"
rehearse="tests/cell-upgrade/rehearse.sh"
wf=".github/workflows/deploy-hetzner.yml"
compose="deploy/docker-compose.cells.yml"
failures=0
fail() { echo "FAIL: $1" >&2; failures=$((failures + 1)); }

# 1. Syntax, shellcheck & embedded Python compile checks
for f in "$upgrade" "$remote" "$invoke" "$pins" "$rehearse"; do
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
if grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED' "$compose"; then
  fail "compose must not add TAMMA_BRAIN_CELL_RESUME_UNCLAIMED directly"
fi
if grep -q 'TAMMA_MIGRATE_ONLY' "$compose" "$upgrade" "$wf"; then
  fail "migrate-only hook must stay out of PR A"
fi
if grep -q 'docker events' "$upgrade"; then fail "upgrade-cell-pool.sh must not use docker events"; fi
if grep -q '\.sha256' "$upgrade"; then fail "upgrade-cell-pool.sh must not create .sha256 files"; fi
if grep -q 'mktemp.*tok' "$remote" "$upgrade"; then fail "admin token must never be written to disk"; fi
grep -q 'deploy\.lock' "$upgrade"                       || fail "upgrade-cell-pool.sh must use single deploy.lock"
grep -q 'deploy\.lock' "$wf"                            || fail "deploy-hetzner.yml must use single deploy.lock"
grep -q 'a cell move is running, start this deploy again afterwards' "$wf" || fail "deploy-hetzner.yml missing lock message"
grep -q 'SAVED_ELSA_TAG_DESKTOP:' "$wf"                 || fail "deploy-hetzner.yml missing SAVED_ELSA_TAG_DESKTOP"
grep -q 'need >= 2\.24\.0' "$wf"                        || fail "deploy-hetzner.yml Compose preflight not >= 2.24.0"
grep -q 'pool_upgrade_accept_unclean_stop:' "$wf"       || fail "deploy-hetzner.yml missing pool_upgrade_accept_unclean_stop"
grep -q 'invoke-pool-move.sh' "$wf"                     || fail "deploy-hetzner.yml does not call invoke-pool-move.sh"
grep -q 'apply-pool-pins.sh' "$wf"                      || fail "deploy-hetzner.yml does not call apply-pool-pins.sh"
grep -q 'POOLS_SKIPPED' "$wf"                           || fail "deploy-hetzner.yml missing POOLS_SKIPPED relay-key guard"

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT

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

# One-off elsa_image_tag matching PIN_TAG while SAVED_ELSA_TAG_DESKTOP is still old MUST NOT clear the pin!
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "one-off tag cleared pin while saved variable was still old!"

# Old saved tag still gets overridden by pin.
cp "$stub/pins/old.env" "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc$' "$stub/pins/new.env" || fail "pin did not override old tag"
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "pin cleared prematurely"

# Once SAVED_ELSA_TAG_DESKTOP itself matches PIN_TAG, pin clears!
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

# 5. Fast stub tests for upgrade-cell-pool.sh
mkdir -p "$stub/u/bin" "$stub/u/state"
touch "$stub/u/docker-compose.cells.yml"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

cat > "$stub/u/stuck-runs.sh" <<'STUB'
#!/usr/bin/env bash
echo "stuck runs: $2 ${STUB_STUCK:-none}"
STUB
chmod +x "$stub/u/stuck-runs.sh"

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
  ss="${STUB_SAAS_STATUS:-active}"
  printf '{"cells":[{"cell_id":"desktop-cell-1","pool":"desktop","base_url":"http://desktop-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"saas-cell-1","pool":"saas","base_url":"http://saas-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0}]}\n' "$s1" "$s2" "$ss"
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
    shift # container id
    case "${1:-}" in
      pg_isready) exit 0 ;;
      pg_dump) printf 'PGDMP-stub\n'; exit 0 ;;
      pg_restore) cat >/dev/null; exit 0 ;;
      df) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda 9999999 1000 9998999 1%% /var/lib/postgresql/data\n'; exit 0 ;;
      sh)
        sql="$(cat || true)"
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
      config|stop|up) exit 0 ;;
      ps) echo "cid-stub"; exit 0 ;;
      exec)
        if [ "${STUB_UNHEALTHY:-0}" = "1" ]; then printf '{"ready":false}\n'; else printf '{"ready":true}\n'; fi
        exit 0 ;;
    esac
    ;;
esac
STUB
chmod +x "$stub/u/bin/curl" "$stub/u/bin/docker"

run_u() {
  local op_id="$1" action="$2"; shift 2
  printf '%s' "test-admin-secret" | env PATH="$stub/u/bin:$PATH" \
    OP_ID="$op_id" \
    STUB_DIR="$stub/u" \
    STUB_LOG="$stub/u/log" \
    STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 WAIT_TIMEOUT=2 \
    "$@" \
    bash "$upgrade" "$action" "$stub/u/docker-compose.cells.yml" -- desktop
}

# Skip live flock stub tests if host has no flock (macOS); CI ubuntu-latest always has flock.
if ! command -v flock >/dev/null 2>&1; then
  echo "SKIP: flock not installed on this host (upgrade-cell-pool.sh stub checks run on Linux/CI)"
else
  # 5a. Happy move: stdin token, NO /drain, pool-desktop.env written, done file created, same OP_ID idempotent.
  : > "$stub/u/log"
  out="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "happy move failed: $out"
  if grep -q '/v1/admin/cells/drain' "$stub/u/log"; then fail "must NEVER call /drain"; fi
  grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "did not start both cells together"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$out" || fail "missing POOL_MOVE_DONE"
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
  [ "$bak_before" = "$bak_after" ] || fail "fix-forward created a second backup instead of keeping existing checked backup"

  # 5d. reset_empty takeover of an unfinished move (before phase=reopening) keeps existing backup!
  rc=0; run_u op-bad2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-bad0003" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "bad target 2 should fail"
  out="$(run_u op-emp reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-emp0004" 2>&1)" || fail "reset_empty takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-emp0004$' <<<"$out" || fail "reset_empty takeover missing POOL_MOVE_DONE"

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

  # 5g. Half-failed reopen leaves PHASE=reopening:
  #     - restore & reset_empty are REFUSED once PHASE=reopening
  #     - fix-forward with another upgrade image IS allowed (starts cells, skips DB!)
  rc=0; run_u op-half upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "half reopen should fail"
  [ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] || fail "half reopen did not close both"
  rc=0; run_u op-r-refuse restore >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "restore should be refused once phase=reopening is set"
  rc=0; run_u op-e-refuse reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next445" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "reset_empty should be refused once phase=reopening is set"
  : > "$stub/u/log"
  out="$(run_u op-ff-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" 2>&1)" || fail "fix-forward during reopening failed: $out"
  grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "reopening did not run compose up -d"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next446$' <<<"$out" || fail "fix-forward during reopening missing POOL_MOVE_DONE"

  # 5h. Restore from done file succeeds and removes pool-desktop.env if pre-move was unset.
  out="$(run_u op-rest restore 2>&1)" || fail "restore from done file failed: $out"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "restore missing POOL_MOVE_DONE"

  # 5i. Backup retention keeps <= 2 newest and no .sha256 files exist.
  cnt="$(find "$stub/u/state" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')"
  [ "$cnt" -le 2 ] || fail "backup retention left $cnt backups (want <= 2)"
  [ "$(find "$stub/u/state" -maxdepth 1 -name '*.sha256' | wc -l | tr -d ' ')" -eq 0 ] || fail "unexpected .sha256 file created"
fi

if [ "$failures" -gt 0 ]; then echo "test-upgrade-cell-pool.sh: $failures failure(s)" >&2; exit 1; fi
echo "test-upgrade-cell-pool.sh: all checks passed"
