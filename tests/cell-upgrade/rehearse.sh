#!/usr/bin/env bash
# End-to-end CI rehearsal for PR A (whole-pool cell move) using the REAL
# deploy/hetzner/upgrade-cell-pool.sh, deploy/hetzner/apply-pool-pins.sh,
# PostgreSQL 16, Redis 7.4, real tamma-brain-server gateway, and two pools of
# two cells each (`desktop` moved while `saas` keeps working throughout).
#
# Prints one line per finished section; never dumps whole service logs.
# Until Tam-ma/tamma#916 merges, both sides use the released cell image (c9dc5e4a).
set -euo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

: "${ELSA_RELEASED_DIR:?ELSA_RELEASED_DIR is required}"

OLD_IMAGE="tamma-elsa:sha-c9dc5e4"
NEW_IMAGE="tamma-elsa:sha-c9dc5e4-next"
PROJ="cell-pool-move-$$"

WORK_DIR="$(mktemp -d)"
STORE_DIR="$(mktemp -d)"
KEY_DIR="${WORK_DIR}/keys"
STATE_DIR="${WORK_DIR}/upgrade-state"
RUNS_JSON="${WORK_DIR}/runs.json"
ADMIN_TOK_FILE="${WORK_DIR}/admin.tok"
mkdir -p "${WORK_DIR}/build-info" "$STATE_DIR"
chmod 700 "$WORK_DIR" "$STATE_DIR"

EXTRA_FILES="${REPO_ROOT}/tests/cell-upgrade/compose.yml:${REPO_ROOT}/tests/cell-contract/flow-store.yml"
dc() {
  docker compose -p "$PROJ" \
    -f "${WORK_DIR}/docker-compose.cells.yml" \
    -f "${REPO_ROOT}/tests/cell-upgrade/compose.yml" \
    -f "${REPO_ROOT}/tests/cell-contract/flow-store.yml" \
    --profile shared-stores "$@"
}

LAST_SECTION="init"
section_done() {
  LAST_SECTION="$1"
  echo "=== SECTION PASSED: $1 ==="
}

cleanup() {
  local rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "=== REHEARSAL FAILED after section '${LAST_SECTION}' (exit $rc) ===" >&2
    dc ps -a >&2 || true
    if [ -f "${STATE_DIR}/detail-desktop.log" ]; then
      echo "--- last 25 lines of detail-desktop.log ---" >&2
      tail -n 25 "${STATE_DIR}/detail-desktop.log" >&2 || true
    fi
  fi
  dc down -v --remove-orphans >/dev/null 2>&1 || true
  docker image rm "$NEW_IMAGE" "$OLD_IMAGE" >/dev/null 2>&1 || true
  rm -rf "$WORK_DIR" "$STORE_DIR"
}
trap cleanup EXIT

# 1. Build gateway + relay binaries and released cell image.
if [ -z "${TAMMA_BRAIN_SERVER_BIN:-}" ] || [ -z "${CELL_CONTRACT_RELAY_BIN:-}" ]; then
  cargo build --release -p tamma-brain-server
  cargo build --release -p tamma-brain-lite --example cell_contract_store
  target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
  export TAMMA_BRAIN_SERVER_BIN="${TAMMA_BRAIN_SERVER_BIN:-${target_dir}/release/tamma-brain-server}"
  export CELL_CONTRACT_RELAY_BIN="${CELL_CONTRACT_RELAY_BIN:-${target_dir}/release/examples/cell_contract_store}"
fi
export CELL_CONTRACT_STORE_DIR="$STORE_DIR"
export FLOWS_CHANNEL=production

store_key="$("$CELL_CONTRACT_RELAY_BIN" build \
  --flows tests/cell-contract/flows \
  --out "$STORE_DIR" \
  --channel "$FLOWS_CHANNEL" \
  --disable research \
  --prompts tests/cell-contract/prompts \
  --max-engine 25)"
chmod -R a+rX "$STORE_DIR"

docker build -q -t "$OLD_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${ELSA_RELEASED_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${ELSA_RELEASED_DIR}/apps/tamma-elsa"
docker tag "$OLD_IMAGE" "$NEW_IMAGE"

cp deploy/docker-compose.cells.yml "${WORK_DIR}/docker-compose.cells.yml"
cp deploy/hetzner/stuck-runs.sh    "${WORK_DIR}/stuck-runs.sh"
chmod +x "${WORK_DIR}/stuck-runs.sh"

GW_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
GATEWAY_URL="http://127.0.0.1:${GW_PORT}"
SEAT_PUBKEYS="$(python3 tests/cell-upgrade/driver.py gen-keys "$KEY_DIR")"
ADMIN_TOK="$(openssl rand -hex 32)"
printf '%s' "$ADMIN_TOK" > "$ADMIN_TOK_FILE"
chmod 600 "$ADMIN_TOK_FILE"
ADMIN_SHA="$(printf '%s' "$ADMIN_TOK" | sha256sum | cut -d' ' -f1)"
REDIS_PASS="$(openssl rand -hex 16)"

cat > "${WORK_DIR}/.env" <<ENV
TAMMA_BRAIN_SERVER_BIN=${TAMMA_BRAIN_SERVER_BIN}
TAMMA_BRAIN_BUILD_INFO_HOST_DIR=${WORK_DIR}/build-info
TAMMA_BRAIN_HOST_BIND=127.0.0.1:${GW_PORT}
TAMMA_BRAIN_SEAT_ISSUER=tamma-desktop-id
TAMMA_BRAIN_SEAT_AUDIENCE=tamma-brain
TAMMA_BRAIN_SEAT_PUBKEYS=${SEAT_PUBKEYS}
TAMMA_BRAIN_TOKEN_KEYS=1:$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
TAMMA_BRAIN_WATERMARK_KEY=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
TAMMA_BRAIN_ADMIN_TOKEN_SHA256=${ADMIN_SHA}
REDIS_PASSWORD=${REDIS_PASS}
TAMMA_BRAIN_REDIS_URL=redis://:${REDIS_PASS}@redis:6379/
CLOUDFLARE_TUNNEL_TOKEN=unused
CELL_KEY_DESKTOP=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
CELL_KEY_SAAS=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
ELSA_DESKTOP_DB_PASSWORD=desktop_rehearsal
ELSA_SAAS_DB_PASSWORD=saas_rehearsal
ELSA_DESKTOP_SIGNING_KEY=$(openssl rand -hex 32)
ELSA_SAAS_SIGNING_KEY=$(openssl rand -hex 32)
ELSA_DESKTOP_ADMIN_PASSWORD=$(openssl rand -hex 16)
ELSA_SAAS_ADMIN_PASSWORD=$(openssl rand -hex 16)
CELL_CONTRACT_RELAY_BIN=${CELL_CONTRACT_RELAY_BIN}
CELL_CONTRACT_STORE_DIR=${STORE_DIR}
FLOWS_CHANNEL=${FLOWS_CHANNEL}
FLOWS_DESKTOP_RELAY_URL=http://flow-relay-desktop:8080/v1/lite/flow-store
FLOWS_DESKTOP_RELAY_KEY_ID=rehearsal-desktop
FLOWS_DESKTOP_RELAY_KEY=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
FLOWS_SAAS_RELAY_URL=http://flow-relay-saas:8080/v1/lite/flow-store
FLOWS_SAAS_RELAY_KEY_ID=rehearsal-saas
FLOWS_SAAS_RELAY_KEY=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)
TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}
TAMMA_ELSA_SAAS_IMAGE=${OLD_IMAGE}
ENV
chmod 600 "${WORK_DIR}/.env"

dc up -d --wait --wait-timeout 240 \
  redis elsa-desktop-db elsa-saas-db flow-relay-desktop flow-relay-saas dispatch-observer \
  gateway desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2

ready=0
for _ in $(seq 1 40); do
  if curl -fsS --max-time 2 "${GATEWAY_URL}/readyz" 2>/dev/null | grep -q '"status":"ready"'; then
    ready=1; break
  fi
  sleep 1
done
[ "$ready" -eq 1 ] || { echo "::error::gateway did not become ready" >&2; exit 1; }
for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  ok=0
  for _ in $(seq 1 60); do
    if dc logs --no-color "$cell" 2>/dev/null | grep -q 'Brain flows: index 1 in use'; then
      ok=1; break
    fi
    sleep 1
  done
  [ "$ok" -eq 1 ] || { echo "::error::${cell} did not load flow index 1" >&2; exit 1; }
done

check_resume_env() {
  local svc="$1" want="$2" cid got
  cid="$(dc ps -q "$svc" | head -n1)"
  got="$(docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$cid" | sed -n 's/^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=//p')"
  [ "$got" = "$want" ] || { echo "::error::${svc}: TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=${got:-unset}, want ${want}" >&2; exit 1; }
}
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do check_resume_env "$c" "false"; done
section_done "1. stack booted & default RESUME_UNCLAIMED=false verified"

# 2. Seed Desktop runs + SaaS live probe.
python3 tests/cell-upgrade/driver.py seed       "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "2. seeded desktop runs & verified SaaS probe"

run_move() {
  local action="$1"; shift
  env \
    CLOSED_WARN_SECONDS=90 \
    GATEWAY_URL="$GATEWAY_URL" \
    ADMIN_TOKEN_FILE="$ADMIN_TOK_FILE" \
    STATE_DIR="$STATE_DIR" \
    COMPOSE_PROJECT="$PROJ" \
    EXTRA_COMPOSE_FILES="$EXTRA_FILES" \
    STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
    MIN_FREE_MIB=1 \
    DRAIN_WAIT=3 \
    WAIT_TIMEOUT=180 \
    "$@" \
    bash deploy/hetzner/upgrade-cell-pool.sh "$action" "${WORK_DIR}/docker-compose.cells.yml" --profile shared-stores -- desktop
}

# Helper: start upgrade-cell-pool.sh in background paused right after step $1,
# verify flock rejects a concurrent second run, then REALLY kill -9 it!
kill_at_step() {
  local step="$1" action="$2"; shift 2
  run_move "$action" TEST_PAUSE_AFTER_STEP="$step" "$@" > "${WORK_DIR}/bg-${step}.log" 2>&1 &
  local bg_pid=$!
  local reached=0
  for _ in $(seq 1 300); do
    if [ -f "${STATE_DIR}/move-desktop.env" ] && grep -q "^LAST_STEP=${step}$" "${STATE_DIR}/move-desktop.env" 2>/dev/null; then
      reached=1; break
    fi
    kill -0 "$bg_pid" 2>/dev/null || break
    sleep 0.2
  done
  if [ "$reached" -eq 1 ] && kill -0 "$bg_pid" 2>/dev/null; then
    # Prove flock keeps out a second script while the first is still running!
    local lock_rc=0
    run_move "$action" "$@" >/dev/null 2>&1 || lock_rc=$?
    [ "$lock_rc" -ne 0 ] || { kill -9 "$bg_pid" 2>/dev/null || true; echo "::error::flock allowed concurrent run at step ${step}" >&2; exit 1; }
    kill -9 "$bg_pid" 2>/dev/null || true
    wait "$bg_pid" 2>/dev/null || true
  else
    wait "$bg_pid" 2>/dev/null || true
    [ "$reached" -eq 1 ] || { echo "::error::script never reached step ${step}; log: $(tail -n 20 "${WORK_DIR}/bg-${step}.log")" >&2; exit 1; }
  fi
}

# 3. REALLY kill upgrade-cell-pool.sh after `closed`:
#    - verify flock blocked concurrent start
#    - verify ALL 6 Desktop endpoints return 503 CELL.UNAVAILABLE + Retry-After while closed
#    - verify SaaS stays 200 OK
#    - verify normal deploy (apply-pool-pins.sh) leaves desktop untouched & deploys saas
#    - verify another action (reset_empty) is refused while upgrade is unfinished
kill_at_step "closed" upgrade TARGET_IMAGE="$NEW_IMAGE"
python3 tests/cell-upgrade/driver.py check-closed-pool "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas        "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

cp "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}|" "${WORK_DIR}/incoming.env"
filtered="$(bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env" "$STATE_DIR" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1 >/dev/null || true)"
grep -q "unfinished whole-pool move" <<<"$filtered" || { echo "::error::normal deploy did not report unfinished move: $filtered" >&2; exit 1; }
rc=0; run_move reset_empty TARGET_IMAGE="$NEW_IMAGE" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || { echo "::error::reset_empty was allowed during unfinished upgrade" >&2; exit 1; }
section_done "3. killed after closed: flock, 6-endpoint 503/Retry-After, normal deploy skip, action conflict"

# 4. Resume from `closed`, REALLY kill after `backed_up`:
#    record BACKUP_FILE (and copy outside STATE_DIR for section 7 restore after retention test),
#    then resume to completion and verify NO second backup was created!
kill_at_step "backed_up" upgrade TARGET_IMAGE="$NEW_IMAGE"
# shellcheck disable=SC1091
FIRST_BACKUP="$(. "${STATE_DIR}/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
[ -f "$FIRST_BACKUP" ] || { echo "::error::backup missing after backed_up step" >&2; exit 1; }
SAVED_PRE_MOVE_BACKUP="${WORK_DIR}/saved-pre-move.pgdump.gz"
cp "$FIRST_BACKUP" "$SAVED_PRE_MOVE_BACKUP"

move_out="$(run_move upgrade TARGET_IMAGE="$NEW_IMAGE" 2>&1)"
printf '%s\n' "$move_out"
grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-c9dc5e4-next$' <<<"$move_out" \
  || { echo "::error::missing POOL_MOVE_DONE after resume" >&2; exit 1; }
grep -q '^stuck runs: desktop none$' <<<"$move_out" || { echo "::error::missing stuck runs none" >&2; exit 1; }
grep -qE '^>>> \[desktop\] pool closed duration: [0-9]+s$' <<<"$move_out" || { echo "::error::missing closed duration" >&2; exit 1; }
[ ! -f "${STATE_DIR}/move-desktop.env" ] || { echo "::error::move file remained after completion" >&2; exit 1; }
[ "$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')" -eq 1 ] \
  || { echo "::error::resumed move created a second backup!" >&2; exit 1; }

check_resume_env desktop-cell-1 "true"
check_resume_env desktop-cell-2 "true"
check_resume_env saas-cell-1    "false"
check_resume_env saas-cell-2    "false"
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "4. killed after backed_up & resumed: 1 backup, RESUME_UNCLAIMED=true, all 6 endpoints 200 OK"

# 5. Normal deploy after successful move:
#    - with old GitHub tag: pin keeps NEW_IMAGE + RESUME_UNCLAIMED=true
#    - once GitHub tag matches NEW_IMAGE: pin goes away, RESUME_UNCLAIMED=true stays
cp "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/old-gh.env"
bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
grep -q "^TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}$" "${WORK_DIR}/old-gh.env" || { echo "::error::pin did not protect against old GitHub tag" >&2; exit 1; }
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin removed too early" >&2; exit 1; }

cp "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env"
bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
[ ! -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin not removed when GitHub tag matched" >&2; exit 1; }
grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED_DESKTOP=true$' "${WORK_DIR}/new-gh.env" || { echo "::error::RESUME_UNCLAIMED lost after pin cleared" >&2; exit 1; }
section_done "5. post-move pin protected against old GitHub tag and cleared on match"

# 6. Failure drills:
#    6a. Preflight missing image fails BEFORE closing pool.
rc=0; pre_out="$(run_move upgrade TARGET_IMAGE="tamma-elsa:does-not-exist-drill" 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "was NOT closed" <<<"$pre_out"; then
  echo "::error::missing image did not fail preflight before closing" >&2; exit 1
fi

#    6b. Unclean stop (forced SIGKILL via stop -t 0 -> exit 137) fails closed; ACCEPT_UNCLEAN_STOP=1 finishes.
dc stop -t 0 desktop-cell-1 >/dev/null
rc=0; unc_out="$(run_move upgrade TARGET_IMAGE="$NEW_IMAGE" 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "unclean_stop" <<<"$unc_out"; then
  echo "::error::unclean stop did not fail closed: $unc_out" >&2; exit 1
fi
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
run_move upgrade TARGET_IMAGE="$NEW_IMAGE" ACCEPT_UNCLEAN_STOP=1 >/dev/null

#    6c. Stuck run ('some') reports ONLY 'stuck runs: desktop some' (no IDs/counts) AND REOPENS!
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" LIMIT 1;
UPDATE _tpl SET
  "Id" = 'drill-stuck-run',
  "Status" = 'Running',
  "SubStatus" = 'Suspended',
  "IsExecuting" = FALSE,
  "FinishedAt" = NULL,
  "DataCompressionAlgorithm" = 'None',
  "Data" = '{"id":"drill-stuck-run","bookmarks":[{"id":"bm-gone-1","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:TenantId":"rehearsal-tenant","Tamma:BrainCell:Pool":"desktop","Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"bookmarkId\":\"bm-gone-1\"}"}}';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
stuck_out="$(run_move upgrade TARGET_IMAGE="$NEW_IMAGE" 2>&1)"
grep -q '^stuck runs: desktop some$' <<<"$stuck_out" || { echo "::error::missing 'stuck runs: desktop some'" >&2; exit 1; }
grep -q '^POOL_MOVE_DONE ' <<<"$stuck_out" || { echo "::error::stuck runs=some should still reopen when cells are healthy" >&2; exit 1; }
if grep -q 'drill-stuck-run' <<<"$stuck_out"; then
  echo "::error::public log leaked a run ID!" >&2; exit 1
fi
# Also verify backup retention kept <= 2 backups after 3 successful upgrades!
[ "$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')" -le 2 ] \
  || { echo "::error::backup retention did not prune old backups" >&2; exit 1; }
section_done "6. preflight, unclean-stop fail-closed + override, stuck-runs reopen, backup retention"

# 7. Restore (NO image typed in!) — REALLY kill during restore after `db_ready`, then re-run to completion!
cat > "${STATE_DIR}/last-backup-desktop.env" <<LB
OLD_IMAGE=${OLD_IMAGE}
OLD_RESUME=false
BACKUP_FILE=${SAVED_PRE_MOVE_BACKUP}
BACKUP_SHA256=$(sha256sum "$SAVED_PRE_MOVE_BACKUP" | cut -d' ' -f1)
LB
kill_at_step "db_ready" restore
rest_out="$(run_move restore 2>&1)"
grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-c9dc5e4$' <<<"$rest_out" \
  || { echo "::error::restore did not finish cleanly: $rest_out" >&2; exit 1; }
check_resume_env desktop-cell-1 "false"
check_resume_env desktop-cell-2 "false"
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "7. restore killed mid-run & resumed (no typed tag), RESUME_UNCLAIMED=false, saved runs advanced"

# 8. reset_empty (backs up & verifies first, drops/recreates elsa, reopens) -> 404 on old run, fresh run works!
empty_out="$(run_move reset_empty TARGET_IMAGE="$NEW_IMAGE" 2>&1)"
grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-c9dc5e4-next$' <<<"$empty_out" \
  || { echo "::error::reset_empty did not finish: $empty_out" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py verify-empty "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas   "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "8. reset_empty backed up, dropped/recreated elsa, 404 old run, fresh run ok, SaaS ok"
