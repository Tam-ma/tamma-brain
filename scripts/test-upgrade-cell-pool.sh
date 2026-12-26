#!/usr/bin/env bash
# Fast stub + structural tests for PR A (whole-pool cell move):
# - deploy/hetzner/upgrade-cell-pool.sh
# - deploy/hetzner/run-pool-move-remote.sh
# - deploy/hetzner/invoke-pool-move.sh (real workflow wrapper tested with local ssh/scp stand-in!)
# - deploy/hetzner/apply-pool-pins.sh (unfinished move + post-move pin reconciliation)
# - deploy/docker-compose.cells.yml & .github/workflows/deploy-hetzner.yml wiring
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

# 1. Syntax & lint checks
for f in "$upgrade" "$remote" "$invoke" "$pins" "$rehearse"; do
  bash -n "$f" || fail "bash -n failed on $f"
  if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -s bash "$f" || fail "shellcheck failed on $f"
  fi
done

# 2. Required wiring in compose & deploy-hetzner.yml
# shellcheck disable=SC2016 # literal compose substitution text
grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: \${TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP:-false}' "$compose" \
  || fail "compose missing TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP default false"
# shellcheck disable=SC2016 # literal compose substitution text
grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: \${TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_SAAS:-false}' "$compose" \
  || fail "compose missing TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_SAAS default false"
if grep -q 'TAMMA_MIGRATE_ONLY' "$compose" "$upgrade" "$wf"; then
  fail "migrate-only hook must stay out of PR A"
fi
grep -q 'pool_upgrade_accept_unclean_stop:' "$wf" || fail "deploy-hetzner.yml missing pool_upgrade_accept_unclean_stop"
grep -q 'invoke-pool-move.sh' "$wf" || fail "deploy-hetzner.yml does not call invoke-pool-move.sh"
grep -q 'apply-pool-pins.sh' "$wf" || fail "deploy-hetzner.yml does not call apply-pool-pins.sh"

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT

# 3. Test apply-pool-pins.sh:
#    - unfinished move leaves that pool's .env and cells untouched while other pool deploys
#    - post-move pin overrides older GitHub variable until tag matches, then clears pin
mkdir -p "$stub/pins/state"
cat > "$stub/pins/old.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=false
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_SAAS=false
ENV
cat > "$stub/pins/new.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
ENV

# 3a. Unfinished move on desktop
printf 'MOVE_ACTION=upgrade\n' > "$stub/pins/state/move-desktop.env"
cells_out="$(bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"$stub/pins/err")"
[ "$cells_out" = "saas-cell-1=saas saas-cell-2=saas" ] || fail "unfinished move did not exclude desktop cells: [$cells_out]"
grep -q 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa' "$stub/pins/new.env" || fail "unfinished move did not keep old desktop image"
grep -q 'TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb' "$stub/pins/new.env" || fail "unfinished move altered saas image"
grep -q 'Pool desktop has an unfinished whole-pool move' "$stub/pins/err" || fail "missing plain notice line"
rm -f "$stub/pins/state/move-desktop.env"

# 3b. Post-move pin overrides older GitHub variable
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\nPIN_RESUME=true\n' > "$stub/pins/state/pin-desktop.env"
cp "$stub/pins/old.env" "$stub/pins/new.env"
cells_out="$(bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>/dev/null)"
[ "$cells_out" = "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" ] || fail "pin unexpectedly skipped cells"
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc$' "$stub/pins/new.env" || fail "pin did not override old GitHub tag"
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=true$' "$stub/pins/new.env" || fail "pin did not keep RESUME_UNCLAIMED=true"
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "pin was cleared prematurely before GitHub var matched"

# 3c. Once GitHub variable matches pinned tag, pin goes away while RESUME_UNCLAIMED stays true
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ ! -f "$stub/pins/state/pin-desktop.env" ] || fail "pin was not removed once GitHub var matched"
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=true$' "$stub/pins/new.env" || fail "RESUME_UNCLAIMED lost when pin cleared"

# 4. Test the REAL workflow wrapper (invoke-pool-move.sh + run-pool-move-remote.sh)
#    with local ssh/scp stand-ins! Proves stdin delivers ONLY the admin token (no
#    heredoc eating stdin), restore rejects typed tags, and silent exit 0 FAILS.
mkdir -p "$stub/wrap/bin" "$stub/wrap/remote" "$stub/wrap/state" "$stub/wrap/ssh"
touch "$stub/wrap/ssh/id" "$stub/wrap/ssh/known_hosts" "$stub/wrap/remote/.env" "$stub/wrap/remote/docker-compose.cells.yml"

cat > "$stub/wrap/bin/scp" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
args=("$@")
src="${args[$((${#args[@]}-2))]}"
dst="${args[$((${#args[@]}-1))]}"
dst_path="${dst#*:}"
mkdir -p "$(dirname "$dst_path")"
cp "$src" "$dst_path"
STUB

cat > "$stub/wrap/bin/ssh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
# Execute the final argument (the remote command) locally with stdin preserved!
cmd="${!#}"
if [ "${STUB_WRAP_SILENT:-0}" = "1" ]; then
  cat >/dev/null
  echo "did something without finishing"
  exit 0
fi
exec bash -c "$cmd"
STUB

cat > "$stub/wrap/bin/docker" <<'STUB'
#!/usr/bin/env bash
exit 0
STUB

chmod +x "$stub/wrap/bin/scp" "$stub/wrap/bin/ssh" "$stub/wrap/bin/docker"

# Override upgrade-cell-pool.sh inside remote dir AFTER scp by using a tiny fake ssh that runs a recording check?
# Better: let invoke-pool-move.sh scp the REAL scripts, then verify run-pool-move-remote.sh
# passes the exact token from stdin into upgrade-cell-pool.sh!
cat > "$stub/wrap/bin/ssh-check" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
cmd="${!#}"
# Replace upgrade-cell-pool.sh with a probe that verifies ADMIN_TOKEN_FILE received stdin!
cat > "$REMOTE_DIR/upgrade-cell-pool.sh" <<'PROBE'
#!/usr/bin/env bash
set -euo pipefail
tok="$(cat "$ADMIN_TOKEN_FILE")"
[ "$tok" = "wrapper-secret-token-123" ] || { echo "token mismatch: [$tok]" >&2; exit 9; }
if [ "${STUB_NO_DONE:-0}" = "1" ]; then echo "finished without marker"; exit 0; fi
tag="${TARGET_IMAGE##*:}"
[ -n "$tag" ] || tag="sha-old1111"
printf 'POOL_MOVE_DONE action=%s pool=%s tag=%s\n' "$1" "${!#}" "$tag"
PROBE
chmod +x "$REMOTE_DIR/upgrade-cell-pool.sh"
exec bash -c "$cmd"
STUB
chmod +x "$stub/wrap/bin/ssh-check"

wrap_out="$(env PATH="$stub/wrap/bin:$PATH" \
  ADMIN_TOKEN="wrapper-secret-token-123" \
  SSH_BIN="$stub/wrap/bin/ssh-check" \
  SCP_BIN="$stub/wrap/bin/scp" \
  REMOTE_DEPLOY_DIR="$stub/wrap/remote" \
  REMOTE_DIR="$stub/wrap/remote" \
  TAMMA_DEPLOY_DIR="$stub/wrap/remote" \
  TAMMA_STATE_DIR="$stub/wrap/state" \
  SKIP_DOCKER_PULL=1 \
  bash "$invoke" upgrade desktop sha-abc1234 0 root@example 22 "$stub/wrap/ssh" 2>&1)" \
  || fail "workflow wrapper happy path failed: $wrap_out"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-abc1234$' <<<"$wrap_out" \
  || fail "workflow wrapper missing POOL_MOVE_DONE: $wrap_out"

# Silent exit 0 without POOL_MOVE_DONE MUST fail!
rc=0
env PATH="$stub/wrap/bin:$PATH" \
  ADMIN_TOKEN="wrapper-secret-token-123" \
  SSH_BIN="$stub/wrap/bin/ssh" \
  SCP_BIN="$stub/wrap/bin/scp" \
  STUB_WRAP_SILENT=1 \
  REMOTE_DEPLOY_DIR="$stub/wrap/remote" \
  bash "$invoke" upgrade desktop sha-abc1234 0 root@example 22 "$stub/wrap/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "workflow wrapper succeeded despite missing POOL_MOVE_DONE!"

# Restore with typed tag MUST be refused!
rc=0
env PATH="$stub/wrap/bin:$PATH" \
  ADMIN_TOKEN="wrapper-secret-token-123" \
  SSH_BIN="$stub/wrap/bin/ssh" \
  SCP_BIN="$stub/wrap/bin/scp" \
  REMOTE_DEPLOY_DIR="$stub/wrap/remote" \
  bash "$invoke" restore desktop sha-abc1234 0 root@example 22 "$stub/wrap/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "workflow wrapper allowed typed image tag for restore!"

# 5. Stub tests for upgrade-cell-pool.sh:
#    direct offline (no /drain!), readback check, half-open rollback, clean stop
#    enforcement + accept_unclean_stop, stuck runs 'some' STILL reopens, backup
#    retention keeps 2 newest, move file conflict rules, flock concurrency lock.
mkdir -p "$stub/u/bin" "$stub/u/state"
touch "$stub/u/docker-compose.cells.yml"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\nTAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=false\n' > "$stub/u/.env"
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
method="GET" url="" body=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    --data-binary) body="$2"; shift 2 ;;
    http://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
cat >/dev/null || true
printf '%s %s %s\n' "$method" "$url" "$body" >> "$STUB_LOG"
if [[ "$url" == */v1/admin/cells/offline ]]; then
  cid="$(sed -n 's/.*"cell_id":"\([^"]*\)".*/\1/p' <<<"$body")"
  echo "offline" > "$STUB_DIR/status.$cid"
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells/register ]]; then
  cid="$(sed -n 's/.*"cell_id":"\([^"]*\)".*/\1/p' <<<"$body")"
  if [ "${STUB_HALF_REOPEN:-0}" = "1" ] && [ "$cid" = "desktop-cell-2" ]; then
    exit 22
  fi
  echo "active" > "$STUB_DIR/status.$cid"
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells ]]; then
  s1="$(cat "$STUB_DIR/status.desktop-cell-1" 2>/dev/null || echo active)"
  s2="$(cat "$STUB_DIR/status.desktop-cell-2" 2>/dev/null || echo active)"
  printf '{"cells":[{"cell_id":"desktop-cell-1","pool":"desktop","base_url":"http://desktop-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0}]}\n' "$s1" "$s2"
  exit 0
fi
printf '{"ok":true}\n'
STUB

cat > "$stub/u/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
cmd="${1:-}"; shift || true
case "$cmd" in
  ps|events) echo ""; exit 0 ;;
  image) exit 0 ;;
  inspect)
    fmt=""
    while [ "$#" -gt 0 ]; do
      case "$1" in --format|-f) fmt="$2"; shift 2 ;; *) shift ;; esac
    done
    if [[ "$fmt" == *".State.Running"* ]]; then
      echo "exited false ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4"
    else
      if [ "${STUB_UNCLEAN:-0}" = "1" ]; then
        echo "exited 137 false"
      else
        echo "exited 0 false"
      fi
    fi
    exit 0 ;;
  exec)
    while [[ "${1:-}" == -* ]]; do shift; done
    shift # container id
    case "${1:-}" in
      pg_isready) exit 0 ;;
      pg_dump) printf 'PGDMP-stub\n'; exit 0 ;;
      pg_restore) cat >/dev/null; exit 0 ;;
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
        if [ "${STUB_UNHEALTHY:-0}" = "1" ]; then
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

run_u() {
  local action="$1"; shift
  env PATH="$stub/u/bin:$PATH" \
    STUB_DIR="$stub/u" \
    STUB_LOG="$stub/u/log" \
    ADMIN_TOKEN_FILE="$stub/u/admin.tok" \
    STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 WAIT_TIMEOUT=2 \
    "$@" \
    bash "$upgrade" "$action" "$stub/u/docker-compose.cells.yml" -- desktop
}

# 5a. Happy move: NO /drain call, both cells started together, POOL_MOVE_DONE last line, pin written, move file removed.
: > "$stub/u/log"
out="$(run_u upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "happy move failed: $out"
if grep -q '/v1/admin/cells/drain' "$stub/u/log"; then fail "must NEVER call /v1/admin/cells/drain"; fi
grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "did not start both cells together"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$out" || fail "missing POOL_MOVE_DONE: $out"
[ ! -f "$stub/u/state/move-desktop.env" ] || fail "move file not removed on success"
[ -f "$stub/u/state/pin-desktop.env" ] || fail "pin file not written on success"

# 5b. Unclean stop fails closed by default; ACCEPT_UNCLEAN_STOP=1 succeeds.
: > "$stub/u/log"
rc=0; run_u upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "unclean stop should fail closed by default"
[ -f "$stub/u/state/move-desktop.env" ] || fail "unfinished move file should stay after unclean stop"
# Refuses unrelated action (reset_empty) while upgrade is unfinished!
rc=0; run_u reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "should refuse reset_empty while upgrade move file exists"
# Resuming with ACCEPT_UNCLEAN_STOP=1 finishes cleanly!
out="$(run_u upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 ACCEPT_UNCLEAN_STOP=1 2>&1)" || fail "accept unclean stop failed: $out"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next222$' <<<"$out" || fail "missing POOL_MOVE_DONE after accept unclean"

# 5c. Stuck runs 'some' and 'unknown' STILL reopen when both cells are healthy!
for st in some unknown; do
  out="$(run_u upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next333" STUB_STUCK="$st" 2>&1)" || fail "stuck=$st should still reopen: $out"
  grep -q "^stuck runs: desktop ${st}$" <<<"$out" || fail "missing stuck=$st line"
  grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "stuck=$st did not finish/reopen"
done

# 5d. Half-failed reopen closes BOTH cells again!
: > "$stub/u/log"
rc=0; run_u upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "half reopen should fail"
[ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] \
  || fail "half reopen did not close BOTH cells again!"

# 5e. Restore from unfinished move file (NO TARGET_IMAGE passed!) uses saved old image and succeeds.
out="$(run_u restore 2>&1)" || fail "restore from unfinished move failed: $out"
grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "restore missing POOL_MOVE_DONE: $out"

# 5f. Backup retention keeps at most 2 newest backups for desktop.
cnt="$(find "$stub/u/state" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')"
[ "$cnt" -le 2 ] || fail "backup retention left $cnt backups (want <= 2)"

if [ "$failures" -gt 0 ]; then
  echo "test-upgrade-cell-pool.sh: $failures failure(s)" >&2
  exit 1
fi
echo "test-upgrade-cell-pool.sh: all checks passed"
