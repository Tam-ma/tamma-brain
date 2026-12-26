#!/usr/bin/env bash
# Fast stub + structural tests for PR A (whole-pool cell move):
# - bash -n & shellcheck on all move scripts
# - embedded Python syntax checks (compile only, no Docker or DB)
# - optional --docker-hash: verifies docker compose config --hash for all 4 cells
#   matches origin/main when pool-*.env is absent, and pool-desktop.env toggles
#   TAMMA_BRAIN_CELL_RESUME_UNCLAIMED on desktop cells only
# - apply-pool-pins.sh (locked pool, unfinished move, post-move pin override & clear)
# - upgrade-cell-pool.sh stub checks (stdin token, no /drain, other-pool-closed,
#   clean stop, stuck runs some/unknown/missing, half-reopen rollback, OP_ID done file)
set -euo pipefail
cd "$(dirname "$0")/.."

DOCKER_HASH=0
if [ "${1:-}" = "--docker-hash" ]; then DOCKER_HASH=1; fi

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
        compile(m.group(1), f"{path}:snippet#{i}", "exec")
PY

# 2. Structural wiring in compose & deploy-hetzner.yml
grep -q 'path: ./pool-desktop.env' "$compose" || fail "compose missing optional pool-desktop.env"
grep -q 'path: ./pool-saas.env' "$compose"    || fail "compose missing optional pool-saas.env"
grep -q 'required: false' "$compose"          || fail "compose env_file missing required: false"
if grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED' "$compose"; then
  fail "compose must not add TAMMA_BRAIN_CELL_RESUME_UNCLAIMED directly (changes config hash)"
fi
grep -q 'TAMMA_MIGRATE_ONLY=true' "$upgrade" || fail "upgrade-cell-pool.sh missing optional TAMMA_MIGRATE_ONLY=true hook"
grep -q 'pool_upgrade_migrate_only:' "$wf"   || fail "deploy-hetzner.yml missing pool_upgrade_migrate_only input"
if grep -q 'docker events' "$upgrade"; then
  fail "upgrade-cell-pool.sh must not look back at docker events"
fi
if grep -q '\.sha256' "$upgrade"; then
  fail "upgrade-cell-pool.sh must not create extra .sha256 files"
fi
if grep -q 'mktemp.*tok' "$remote" "$upgrade"; then
  fail "admin token must never be written to disk"
fi
grep -q 'pool_upgrade_accept_unclean_stop:' "$wf" || fail "deploy-hetzner.yml missing pool_upgrade_accept_unclean_stop"
grep -q 'invoke-pool-move.sh' "$wf"               || fail "deploy-hetzner.yml does not call invoke-pool-move.sh"
grep -q 'apply-pool-pins.sh' "$wf"                || fail "deploy-hetzner.yml does not call apply-pool-pins.sh"
grep -q 'POOLS_SKIPPED' "$wf"                     || fail "deploy-hetzner.yml missing POOLS_SKIPPED relay-key guard"

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT

# 2b. Optional real Docker Compose config --hash parity check against origin/main
if [ "$DOCKER_HASH" -eq 1 ]; then
  mkdir -p "$stub/hash-main" "$stub/hash-head"
  git fetch -q --depth=1 origin main 2>/dev/null || true
  if git cat-file -e origin/main:deploy/docker-compose.cells.yml 2>/dev/null; then
    git show origin/main:deploy/docker-compose.cells.yml > "$stub/hash-main/docker-compose.cells.yml"
  else
    fail "could not read origin/main:deploy/docker-compose.cells.yml for hash comparison"
  fi
  cp "$compose" "$stub/hash-head/docker-compose.cells.yml"
  cat > "$stub/hash.env" <<'ENV'
TAMMA_BRAIN_SEAT_PUBKEYS=k:pub
TAMMA_BRAIN_TOKEN_KEYS=1:tok
TAMMA_BRAIN_WATERMARK_KEY=wm
TAMMA_BRAIN_ADMIN_TOKEN_SHA256=sha
CELL_KEY_DESKTOP=dk
CELL_KEY_SAAS=sk
ELSA_DESKTOP_DB_PASSWORD=dp
ELSA_SAAS_DB_PASSWORD=sp
ELSA_DESKTOP_SIGNING_KEY=dsk
ELSA_SAAS_SIGNING_KEY=ssk
ELSA_DESKTOP_ADMIN_PASSWORD=dap
ELSA_SAAS_ADMIN_PASSWORD=sap
CLOUDFLARE_TUNNEL_TOKEN=cf
ENV
  cp "$stub/hash.env" "$stub/hash-main/.env"
  cp "$stub/hash.env" "$stub/hash-head/.env"
  for svc in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    h_main="$(docker compose -f "$stub/hash-main/docker-compose.cells.yml" config --hash "$svc")"
    h_head="$(docker compose -f "$stub/hash-head/docker-compose.cells.yml" config --hash "$svc")"
    if [ "$h_main" != "$h_head" ]; then
      fail "compose config --hash changed for ${svc}: main=[${h_main}] head=[${h_head}]"
    fi
  done
  # With pool-desktop.env present, desktop cells get RESUME_UNCLAIMED=true and saas cells stay untouched.
  printf 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true\n' > "$stub/hash-head/pool-desktop.env"
  cfg="$(docker compose -f "$stub/hash-head/docker-compose.cells.yml" config)"
  python3 - "$cfg" <<'PY' || fail "pool-desktop.env did not apply cleanly to desktop cells only"
import re, sys
cfg = sys.argv[1]
for svc, want in [("desktop-cell-1", True), ("desktop-cell-2", True), ("saas-cell-1", False), ("saas-cell-2", False)]:
    m = re.search(rf"^  {svc}:\n(.*?)(?=^  [a-z0-9-]+:|\Z)", cfg, re.M | re.S)
    assert m, f"missing service {svc}"
    has = 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: "true"' in m.group(1) or "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: 'true'" in m.group(1) or "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED: true" in m.group(1)
    assert has == want, f"{svc}: has={has}, want={want}"
PY
  echo "docker compose config --hash parity with main verified ($(docker compose version --short))"
fi

# 3. apply-pool-pins.sh: locked pool, unfinished move, post-move pin override & clear
mkdir -p "$stub/pins/state"
cat > "$stub/pins/old.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
ENV
cat > "$stub/pins/new.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
ENV

cells_out="$(LOCKED_POOLS="desktop" bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"$stub/pins/err")"
[ "$cells_out" = "saas-cell-1=saas saas-cell-2=saas" ] || fail "locked pool not excluded: [$cells_out]"
grep -q 'Pool desktop is locked' "$stub/pins/err" || fail "missing locked pool notice"
grep -q 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa' "$stub/pins/new.env" || fail "locked pool image overwritten"

printf 'MOVE_ACTION=upgrade\n' > "$stub/pins/state/move-desktop.env"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb\n' > "$stub/pins/new.env"
cells_out="$(bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"$stub/pins/err")"
[ "$cells_out" = "saas-cell-1=saas saas-cell-2=saas" ] || fail "unfinished move not excluded"
grep -q 'unfinished whole-pool move' "$stub/pins/err" || fail "missing unfinished move notice"
rm -f "$stub/pins/state/move-desktop.env"

printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
cp "$stub/pins/old.env" "$stub/pins/new.env"
bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc$' "$stub/pins/new.env" || fail "pin did not override old tag"
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "pin cleared prematurely"

printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ ! -f "$stub/pins/state/pin-desktop.env" ] || fail "pin not cleared on tag match"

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
      config|stop|up|run) exit 0 ;;
      ps) echo "cid-stub"; exit 0 ;;
      exec) printf '{"ready":true}\n'; exit 0 ;;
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

# 5a. Happy move: stdin token, NO /drain, pool-desktop.env written, done file created, same OP_ID idempotent.
: > "$stub/u/log"
out="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "happy move failed: $out"
if grep -q '/v1/admin/cells/drain' "$stub/u/log"; then fail "must NEVER call /drain"; fi
if grep -q 'TAMMA_MIGRATE_ONLY=true' "$stub/u/log"; then fail "migrate-only ran when RUN_MIGRATE_ONLY=0"; fi
grep -q '^compose up -d --wait --wait-timeout 2 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "did not start both cells together"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$out" || fail "missing POOL_MOVE_DONE"
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" || fail "pool-desktop.env not written"
[ ! -f "$stub/u/state/move-desktop.env" ] && [ -f "$stub/u/state/done-desktop.env" ] || fail "move not renamed to done"
: > "$stub/u/log"
idem="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "same OP_ID failed: $idem"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$idem" || fail "same OP_ID missing final line"
[ ! -s "$stub/u/log" ] || fail "same OP_ID should not have called gateway/docker again"

# 5a2. RUN_MIGRATE_ONLY=1 runs one-shot TAMMA_MIGRATE_ONLY=true before starting cells on upgrade.
: > "$stub/u/log"
out="$(run_u op-mig upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next112" RUN_MIGRATE_ONLY=1 2>&1)" || fail "migrate-only move failed: $out"
grep -q '^compose run --rm --no-deps -T -e TAMMA_MIGRATE_ONLY=true desktop-cell-1$' "$stub/u/log" || fail "migrate-only did not run"

# 5b. Refuse closing desktop while saas is closed (true state: was not closed).
rc=0; out="$(run_u op-other upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_SAAS_STATUS=offline 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then fail "did not refuse while other pool closed: $out"; fi

# 5c. Unclean stop fails closed by default; ACCEPT_UNCLEAN_STOP=1 finishes.
rc=0; run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "unclean stop should fail closed"
out="$(run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 ACCEPT_UNCLEAN_STOP=1 2>&1)" || fail "accept unclean failed: $out"
grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "missing POOL_MOVE_DONE after accept unclean"

# 5d. Stuck runs 'some', 'unknown', and missing stuck-runs.sh all report and reopen.
for st in some unknown; do
  out="$(run_u "op-st-$st" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next333" STUB_STUCK="$st" 2>&1)" || fail "stuck=$st failed"
  grep -q "^stuck runs: desktop ${st}$" <<<"$out" || fail "missing stuck=$st"
done
out="$(run_u op-missing upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next334" STUCK_RUNS_SCRIPT="$stub/nope.sh" 2>&1)" || fail "missing stuck script failed"
grep -q '^stuck runs: desktop unknown$' <<<"$out" || fail "missing stuck script did not report unknown"

# 5e. Half-failed reopen closes BOTH cells again; restore takes over unfinished move and removes pool-desktop.env.
rc=0; run_u op-half upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "half reopen should fail"
[ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] || fail "half reopen did not close both"
out="$(run_u op-rest restore 2>&1)" || fail "restore takeover failed: $out"
grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "restore missing POOL_MOVE_DONE"

# 5f. Backup retention keeps <= 2 newest and no .sha256 files exist.
cnt="$(find "$stub/u/state" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')"
[ "$cnt" -le 2 ] || fail "backup retention left $cnt backups (want <= 2)"
[ "$(find "$stub/u/state" -maxdepth 1 -name '*.sha256' | wc -l | tr -d ' ')" -eq 0 ] || fail "unexpected .sha256 file created"

if [ "$failures" -gt 0 ]; then echo "test-upgrade-cell-pool.sh: $failures failure(s)" >&2; exit 1; fi
echo "test-upgrade-cell-pool.sh: all checks passed"
