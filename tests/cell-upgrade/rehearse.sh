#!/usr/bin/env bash
# End-to-end CI rehearsal of whole-pool cell move, closed-pool gateway behavior
# (503 CELL.UNAVAILABLE + Retry-After on start, next-step, respond, continue,
# /active, /open), TAMMA_BRAIN_CELL_RESUME_UNCLAIMED activation, failure at each
# step, lost-connection retry, restore, and reset_empty using the REAL
# deploy/hetzner/upgrade-cell-pool.sh, PostgreSQL 16, Redis 7.4, real gateway,
# and two pools of two cells (`desktop` moved while `saas` keeps working).
#
# Until Tam-ma/tamma#916 is merged, both sides use the released cell image
# (ELSA_RELEASED_DIR, e.g. Tam-ma/tamma c9dc5e4a).
#
# Public-log safety: never prints secrets, bearer tokens, run tokens, or counts.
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

cleanup() {
  local rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "===== rehearsal failed (exit $rc); dumping container status =====" >&2
    dc ps -a >&2 || true
    for svc in gateway desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2 flow-relay-desktop flow-relay-saas; do
      echo "===== logs $svc (tail 80) =====" >&2
      dc logs --no-color --tail=80 "$svc" >&2 || true
    done
  fi
  dc down -v --remove-orphans >/dev/null 2>&1 || true
  docker image rm "$NEW_IMAGE" "$OLD_IMAGE" >/dev/null 2>&1 || true
  rm -rf "$WORK_DIR" "$STORE_DIR"
}
trap cleanup EXIT

# 1. Build gateway + flow-store relay binaries if not already provided.
if [ -z "${TAMMA_BRAIN_SERVER_BIN:-}" ] || [ -z "${CELL_CONTRACT_RELAY_BIN:-}" ]; then
  cargo build --release -p tamma-brain-server
  cargo build --release -p tamma-brain-lite --example cell_contract_store
  target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
  export TAMMA_BRAIN_SERVER_BIN="${TAMMA_BRAIN_SERVER_BIN:-${target_dir}/release/tamma-brain-server}"
  export CELL_CONTRACT_RELAY_BIN="${CELL_CONTRACT_RELAY_BIN:-${target_dir}/release/examples/cell_contract_store}"
fi
export CELL_CONTRACT_STORE_DIR="$STORE_DIR"
export FLOWS_CHANNEL=production

# 2. Build signed flow store and released cell image (tagged for both sides).
store_key="$("$CELL_CONTRACT_RELAY_BIN" build \
  --flows tests/cell-contract/flows \
  --out "$STORE_DIR" \
  --channel "$FLOWS_CHANNEL" \
  --disable research \
  --prompts tests/cell-contract/prompts \
  --max-engine 25)"
chmod -R a+rX "$STORE_DIR"

echo ">>> Building released Elsa cell image (${OLD_IMAGE}) and tagging target (${NEW_IMAGE})"
docker build -q -t "$OLD_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${ELSA_RELEASED_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${ELSA_RELEASED_DIR}/apps/tamma-elsa"
docker tag "$OLD_IMAGE" "$NEW_IMAGE"

# 3. Prepare production-like deploy directory in $WORK_DIR.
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

# 4. Boot real stack (Redis, both Postgres 16 DBs, relays, gateway, 2 cells per pool).
echo ">>> Starting real stack on ${OLD_IMAGE}"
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
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  check_resume_env "$c" "false"
done
echo ">>> Verified default TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=false on all 4 cells"

# 5. Seed Desktop runs (step, human, continue) + SaaS control run.
python3 tests/cell-upgrade/driver.py seed "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# 6. Closed-pool gateway contract check + lost-connection retry (Case 1):
#    Close desktop in gateway and stop both cells (simulating a connection lost
#    mid-move after closing/stopping); prove ALL 6 Desktop endpoints return
#    503 CELL.UNAVAILABLE + Retry-After while SaaS stays 200 OK.
echo ">>> Closing desktop pool to verify 503 CELL.UNAVAILABLE + Retry-After on all 6 endpoints"
for c in desktop-cell-1 desktop-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/offline" \
        -H 'content-type: application/json' -d "{\"cell_id\":\"${c}\"}" >/dev/null
done
dc stop -t 60 desktop-cell-1 desktop-cell-2 >/dev/null
python3 tests/cell-upgrade/driver.py check-closed-pool "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas        "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

run_move() {
  local action="$1" img="$2"; shift 2
  env \
    RUN_MIGRATE_ONLY=0 \
    TARGET_IMAGE="$img" \
    GATEWAY_URL="$GATEWAY_URL" \
    ADMIN_TOKEN_FILE="$ADMIN_TOK_FILE" \
    STATE_DIR="$STATE_DIR" \
    COMPOSE_PROJECT="$PROJ" \
    EXTRA_COMPOSE_FILES="$EXTRA_FILES" \
    STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
    DRAIN_WAIT=2 \
    WAIT_TIMEOUT=180 \
    "$@" \
    bash deploy/hetzner/upgrade-cell-pool.sh "$action" "${WORK_DIR}/docker-compose.cells.yml" --profile shared-stores -- desktop
}

# 7. Second start after lost connection: run REAL upgrade-cell-pool.sh upgrade while SaaS runs!
echo ">>> Running REAL upgrade-cell-pool.sh upgrade (resuming from closed/stopped pool)"
(
  for _ in 1 2 3; do
    sleep 3
    python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" >/dev/null
  done
) &
SAAS_BG=$!
move_out="$(run_move upgrade "$NEW_IMAGE" 2>&1)"
printf '%s\n' "$move_out"
wait "$SAAS_BG" || { echo "::error::SaaS failed during desktop move" >&2; exit 1; }
grep -q '^stuck runs: desktop none$' <<<"$move_out" \
  || { echo "::error::missing 'stuck runs: desktop none' in move output" >&2; exit 1; }

# Verify TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true on desktop cells, still false on saas cells.
check_resume_env desktop-cell-1 "true"
check_resume_env desktop-cell-2 "true"
check_resume_env saas-cell-1    "false"
check_resume_env saas-cell-2    "false"
echo ">>> Confirmed TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true on desktop, false on saas"

# Save verified pre-move backup before failure drills.
# shellcheck disable=SC1091
GOOD_BACKUP="$(. "${STATE_DIR}/state-desktop.env" && printf '%s' "$BACKUP_FILE")"
# shellcheck disable=SC1091
GOOD_SHA="$(. "${STATE_DIR}/state-desktop.env" && printf '%s' "$BACKUP_SHA256")"
[ -f "$GOOD_BACKUP" ] && [ -f "$GOOD_SHA" ] || { echo "::error::missing verified backup" >&2; exit 1; }

# 8. Verify ALL 6 Desktop requests now succeed with HTTP 200 after reopening!
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move

# 9. Real failure drills at each step (pool stays closed, SaaS keeps working):
#   9a. Backup failure (elsa-desktop-db stopped -> pg_dump fails closed).
echo ">>> Failure drill 9a: backup failure (DB stopped)"
dc stop elsa-desktop-db >/dev/null
rc=0; run_move upgrade "$NEW_IMAGE" || rc=$?
[ "$rc" -ne 0 ] || { echo "::error::backup failure did not exit non-zero" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py check-saas         "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
dc up -d --wait --wait-timeout 60 elsa-desktop-db >/dev/null

#   9b. Start / health failure (bad image tag -> fails closed, pool stays closed).
echo ">>> Failure drill 9b: cell start/health failure"
rc=0; run_move upgrade "tamma-elsa:does-not-exist-drill" WAIT_TIMEOUT=15 || rc=$?
[ "$rc" -ne 0 ] || { echo "::error::bad image did not fail closed" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py check-saas         "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

#   9c. Stuck-run check failure (missing bookmark row -> prints ONLY 'stuck runs: desktop some' & fails closed).
echo ">>> Failure drill 9c: stuck-run check reports 'some' and fails closed"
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
rc=0; stuck_out="$(run_move upgrade "$NEW_IMAGE" 2>&1)" || rc=$?
printf '%s\n' "$stuck_out"
[ "$rc" -ne 0 ] || { echo "::error::stuck run did not fail closed" >&2; exit 1; }
grep -q '^stuck runs: desktop some$' <<<"$stuck_out" || { echo "::error::missing 'stuck runs: desktop some'" >&2; exit 1; }
if grep -q 'drill-stuck-run' <<<"$stuck_out"; then
  echo "::error::public log leaked a run ID!" >&2; exit 1
fi
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py check-saas         "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

#   9d. Broken backup refuses restore before touching DB.
echo ">>> Failure drill 9d: broken backup refuses restore"
BAD_DUMP="${WORK_DIR}/broken.pgdump.gz"
printf 'corrupt-bytes' > "$BAD_DUMP"
printf '0000000000000000000000000000000000000000000000000000000000000000  %s\n' "$BAD_DUMP" > "${BAD_DUMP}.sha256"
rc=0; run_move restore "$OLD_IMAGE" BACKUP_FILE="$BAD_DUMP" BACKUP_SHA256="${BAD_DUMP}.sha256" || rc=$?
[ "$rc" -ne 0 ] || { echo "::error::broken backup did not fail restore" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# 10. Explicit RESTORE with pre-move backup + old image -> restores RESUME_UNCLAIMED=false & saved runs advance!
echo ">>> Running REAL upgrade-cell-pool.sh restore (pre-move backup + old image)"
run_move restore "$OLD_IMAGE" BACKUP_FILE="$GOOD_BACKUP" BACKUP_SHA256="$GOOD_SHA"
check_resume_env desktop-cell-1 "false"
check_resume_env desktop-cell-2 "false"
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# 11. Lost connection followed by a second start (Case 2 — interrupted DB swap resumed cleanly!).
echo ">>> Lost-connection drill: interrupted DB swap resumed cleanly on second restore"
dc stop -t 30 desktop-cell-1 desktop-cell-2 >/dev/null
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d postgres \
  -c 'CREATE DATABASE "elsa_restore_20261226T000000Z" OWNER elsa;'
gunzip -c "$GOOD_BACKUP" | dc exec -T elsa-desktop-db pg_restore -U elsa -d elsa_restore_20261226T000000Z --no-owner --exit-on-error
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d postgres <<'SQL'
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'elsa' AND pid <> pg_backend_pid();
ALTER DATABASE elsa RENAME TO "elsa_prev_20261226T000000Z";
SQL
printf 'PENDING_SWAP_NEW=elsa_restore_20261226T000000Z\nPENDING_SWAP_PREV=elsa_prev_20261226T000000Z\n' >> "${STATE_DIR}/state-desktop.env"
run_move restore "$OLD_IMAGE"
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# 12. Explicit RESET_EMPTY -> old run returns 404, fresh run works, SaaS keeps working!
echo ">>> Running REAL upgrade-cell-pool.sh reset_empty"
run_move reset_empty "$NEW_IMAGE"
python3 tests/cell-upgrade/driver.py verify-empty "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas   "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

echo ">>> ALL whole-pool move, closed-pool 503/Retry-After, failure, lost-connection, restore, and reset_empty checks PASSED!"
