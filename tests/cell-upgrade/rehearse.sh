#!/usr/bin/env bash
# End-to-end CI rehearsal for PR A (whole-pool cell move) through the REAL
# workflow wrapper (invoke-pool-move.sh -> local ssh/scp stand-in ->
# run-pool-move-remote.sh -> upgrade-cell-pool.sh), PostgreSQL 16, Redis 7.4,
# real tamma-brain-server gateway, and two pools of two cells each.
#
# Kills the whole process group (and verifies PGID + flock are gone) at all 8
# required moments, retrying to completion while SaaS keeps working throughout.
# Prints one line per finished section; never dumps private logs or exact counts.
set -Eeuo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

# Mode:
# - Default (ELSA_LIVE_DIR & ELSA_NEXT_DIR set, ELSA_NEW_DIR unset): PR A whole-pool move
#   between live (sha-c9dc5e4) and next (sha-6ddd6c0) with real PGID kills, closed-pool 503s,
#   pin/lock, unclean stop, unexpected runs, restore, reset_empty, and 10s drain timings.
# - Elsa 3.5.3 -> 3.11.3 upgrade rehearsal (ELSA_OLD_DIR & ELSA_NEW_DIR set): seeds all 7
#   saved-run kinds on 3.5.3, upgrades desktop via real wrapper + TAMMA_MIGRATE_ONLY=true,
#   verifies every saved-run kind + 3.11 kill recovery, restores 3.5.3 backup on Postgres 16
#   + shared Redis and verifies every saved-run kind again, then tests reset_empty.
ELSA_UPGRADE_MODE=0
if [ -n "${ELSA_NEW_DIR:-}" ]; then
  ELSA_UPGRADE_MODE=1
  : "${ELSA_OLD_DIR:?ELSA_OLD_DIR is required when ELSA_NEW_DIR is set}"
  OLD_TAG="sha-6ddd6c0f"
  NEW_TAG="sha-5fd5159c"
  BUILD_OLD_DIR="$ELSA_OLD_DIR"
  BUILD_NEW_DIR="$ELSA_NEW_DIR"
else
  : "${ELSA_LIVE_DIR:?ELSA_LIVE_DIR is required}"
  : "${ELSA_NEXT_DIR:?ELSA_NEXT_DIR is required}"
  OLD_TAG="sha-c9dc5e4"
  NEW_TAG="sha-6ddd6c0"
  BUILD_OLD_DIR="$ELSA_LIVE_DIR"
  BUILD_NEW_DIR="$ELSA_NEXT_DIR"
fi
IMAGE_REPO="tamma-elsa"
OLD_IMAGE="${IMAGE_REPO}:${OLD_TAG}"
NEW_IMAGE="${IMAGE_REPO}:${NEW_TAG}"
PROJ="cell-pool-move-$$"

WORK_DIR="$(mktemp -d)"
STORE_DIR="$(mktemp -d)"
KEY_DIR="${WORK_DIR}/keys"
STATE_DIR="${WORK_DIR}/upgrade-state"
SSH_DIR="${WORK_DIR}/ssh"
BIN_DIR="${WORK_DIR}/bin"
RUNS_JSON="${WORK_DIR}/runs.json"
mkdir -p "${WORK_DIR}/build-info" "$STATE_DIR" "$SSH_DIR" "$BIN_DIR"
chmod 700 "$WORK_DIR" "$STATE_DIR" "$SSH_DIR"
touch "${SSH_DIR}/id" "${SSH_DIR}/known_hosts"

EXTRA_FILES="${REPO_ROOT}/tests/cell-upgrade/compose.yml:${REPO_ROOT}/tests/cell-contract/flow-store.yml"
dc() {
  docker compose -p "$PROJ" \
    -f "${WORK_DIR}/docker-compose.cells.yml" \
    -f "${REPO_ROOT}/tests/cell-upgrade/compose.yml" \
    -f "${REPO_ROOT}/tests/cell-contract/flow-store.yml" \
    --profile shared-stores "$@"
}

LAST_SECTION="init"
FAIL_LINE=""
FAIL_CMD=""
section_done() {
  LAST_SECTION="$1"
  echo "=== SECTION PASSED: $1 ==="
}

on_err() {
  local rc=$?
  FAIL_LINE="$1"
  FAIL_CMD="$2"
  echo "::error::rehearse.sh failed at line ${FAIL_LINE} (exit ${rc}): ${FAIL_CMD}" >&2
}
trap 'on_err "$LINENO" "$BASH_COMMAND"' ERR

cleanup() {
  local rc=$?
  if [ "$rc" -ne 0 ]; then
    if [ -f "${WORK_DIR}/last-move.log" ]; then
      local lbl
      lbl="$(cat "${WORK_DIR}/last-move.label" 2>/dev/null || echo "last move")"
      echo "--- last 40 lines of move output (${lbl}) ---" >&2
      tail -n 40 "${WORK_DIR}/last-move.log" >&2 || true
    fi
    echo "=== REHEARSAL FAILED after section '${LAST_SECTION}' (exit $rc${FAIL_LINE:+, line ${FAIL_LINE}}) ===" >&2
  fi
  dc down -v --remove-orphans >/dev/null 2>&1 || true
  docker image rm "$NEW_IMAGE" "$OLD_IMAGE" >/dev/null 2>&1 || true
  rm -rf "$WORK_DIR" "$STORE_DIR"
}
trap cleanup EXIT

# Local ssh/scp stand-ins only (the wrapper and remote script are the real ones).
cat > "${BIN_DIR}/scp" <<'STUB'
#!/usr/bin/env bash
set -Eeuo pipefail
args=("$@")
src="${args[$((${#args[@]}-2))]}"
dst="${args[$((${#args[@]}-1))]}"
dst_path="${dst#*:}"
mkdir -p "$(dirname "$dst_path")"
cp "$src" "$dst_path"
STUB
cat > "${BIN_DIR}/ssh" <<'STUB'
#!/usr/bin/env bash
set -Eeuo pipefail
cmd="${!#}"
exec bash -c "$cmd"
STUB
chmod +x "${BIN_DIR}/scp" "${BIN_DIR}/ssh"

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
export CLOSED_POOL_HOLD_SECONDS="${CLOSED_POOL_HOLD_SECONDS:-45}"

NEXT_FLOW_ARGS=()
if [ "$ELSA_UPGRADE_MODE" -eq 1 ]; then
  NEXT_FLOW_ARGS=(--next-flows tests/cell-contract/flows-next)
fi
store_key="$("$CELL_CONTRACT_RELAY_BIN" build \
  --flows tests/cell-contract/flows \
  --out "$STORE_DIR" \
  --channel "$FLOWS_CHANNEL" \
  --disable research \
  --prompts tests/cell-contract/prompts \
  --max-engine 25 \
  "${NEXT_FLOW_ARGS[@]+"${NEXT_FLOW_ARGS[@]}"}")"
chmod -R a+rX "$STORE_DIR"

docker build -q -t "$OLD_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${BUILD_OLD_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${BUILD_OLD_DIR}/apps/tamma-elsa"
docker build -q -t "$NEW_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${BUILD_NEW_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${BUILD_NEW_DIR}/apps/tamma-elsa"
old_img_id="$(docker image inspect --format '{{.Id}}' "$OLD_IMAGE")"
new_img_id="$(docker image inspect --format '{{.Id}}' "$NEW_IMAGE")"
[ "$old_img_id" != "$new_img_id" ] || { echo "::error::OLD_IMAGE and NEW_IMAGE must be distinct builds" >&2; exit 1; }

git fetch -q --depth=1 origin main 2>/dev/null || true
if git cat-file -e origin/main:deploy/docker-compose.cells.yml 2>/dev/null; then
  git show origin/main:deploy/docker-compose.cells.yml > "${WORK_DIR}/docker-compose.cells.yml"
else
  echo "::error::could not read origin/main:deploy/docker-compose.cells.yml" >&2; exit 1
fi
cp deploy/hetzner/stuck-runs.sh    "${WORK_DIR}/stuck-runs.sh"
chmod +x "${WORK_DIR}/stuck-runs.sh"

GW_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
GATEWAY_URL="http://127.0.0.1:${GW_PORT}"
SEAT_PUBKEYS="$(python3 tests/cell-upgrade/driver.py gen-keys "$KEY_DIR")"
# Keep admin token in memory only (never written to disk).
ADMIN_TOK="$(openssl rand -hex 32)"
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
  if curl -fsS --max-time 2 "${GATEWAY_URL}/readyz" 2>/dev/null | grep -q '"status":"ready"'; then ready=1; break; fi
  sleep 1
done
[ "$ready" -eq 1 ] || { echo "::error::gateway did not become ready" >&2; exit 1; }
for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  ok=0
  for _ in $(seq 1 60); do
    if dc logs --no-color "$cell" 2>/dev/null | grep -q 'Brain flows: index 1 in use'; then ok=1; break; fi
    sleep 1
  done
  [ "$ok" -eq 1 ] || { echo "::error::${cell} did not load flow index 1" >&2; exit 1; }
done

# Record all 4 cell container IDs & StartedAt on origin/main's compose file, then
# swap in this branch's compose file (with optional env_file: required: false and no
# pool-*.env) and apply it the way normal deploy does: all 4 container IDs must stay identical!
declare -a MAIN_CIDS=() MAIN_STARTS=()
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  cid="$(dc ps -q "$c" | head -n1)"
  MAIN_CIDS+=("$cid")
  MAIN_STARTS+=("$(docker inspect --format '{{.State.StartedAt}}' "$cid")")
done
cp deploy/docker-compose.cells.yml "${WORK_DIR}/docker-compose.cells.yml"
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  dc up -d -t 60 --wait --wait-timeout 180 "$c" </dev/null >/dev/null
done
idx=0
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  cid_after="$(dc ps -q "$c" | head -n1)"
  st_after="$(docker inspect --format '{{.State.StartedAt}}' "$cid_after")"
  if [ "$cid_after" != "${MAIN_CIDS[$idx]}" ] || [ "$st_after" != "${MAIN_STARTS[$idx]}" ]; then
    echo "::error::first normal deploy with new compose file recreated/restarted ${c}!" >&2; exit 1
  fi
  idx=$((idx + 1))
done

check_resume_env() {
  local svc="$1" want="$2" cid got
  cid="$(dc ps -q "$svc" | head -n1)"
  got="$(docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$cid" | sed -n 's/^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=//p')"
  [ "$got" = "$want" ] || { echo "::error::${svc}: TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=${got:-unset}, want ${want:-unset}" >&2; exit 1; }
}
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do check_resume_env "$c" ""; done
# Proof on real Elsa DB: print KeyValuePairs column names and whether flow-index row exists (no values).
kv_cols="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
  -c "SELECT string_agg(column_name, ',' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_schema='Elsa' AND table_name='KeyValuePairs';")"
kv_has="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
  -c "SELECT CASE WHEN EXISTS (SELECT 1 FROM \"Elsa\".\"KeyValuePairs\" WHERE \"Id\" IN ('tamma:brain-flows:${FLOWS_CHANNEL}:index', 'tamma:brain-flows:test-store:${FLOWS_CHANNEL}:index')) THEN 'yes' ELSE 'no' END;")"
echo ">>> [proof] Elsa.KeyValuePairs columns=${kv_cols} flow_index_row=${kv_has}"
[ "$kv_has" = "yes" ] || { echo "::error::flow index row missing in Elsa.KeyValuePairs" >&2; exit 1; }
section_done "1. booted on main compose, applied new compose: all 4 container IDs unchanged, switch unset"

# Run the REAL workflow wrapper (invoke-pool-move.sh -> ssh/scp stand-in ->
# run-pool-move-remote.sh -> upgrade-cell-pool.sh).
run_wrapper() {
  local op_id="$1" action="$2" tag="$3" accept="$4"; shift 4
  local pool="${MOVE_POOL:-desktop}"
  local log_file="${WORK_DIR}/last-move.log" rc=0
  printf '%s %s %s' "$action" "$pool" "$op_id" > "${WORK_DIR}/last-move.label"
  : > "$log_file"
  env \
    ADMIN_TOKEN="$ADMIN_TOK" \
    RUN_ATTEMPT="${RUN_ATTEMPT:-1}" \
    SSH_BIN="${BIN_DIR}/ssh" \
    SCP_BIN="${BIN_DIR}/scp" \
    REMOTE_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_STATE_DIR="$STATE_DIR" \
    TAMMA_ELSA_IMAGE_REPO="$IMAGE_REPO" \
    SKIP_DOCKER_PULL=1 \
    CLOSED_WARN_SECONDS=90 \
    GATEWAY_URL="$GATEWAY_URL" \
    COMPOSE_PROJECT="$PROJ" \
    EXTRA_COMPOSE_FILES="$EXTRA_FILES" \
    STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
    MIN_FREE_MIB=1 \
    DRAIN_WAIT="${DRAIN_WAIT:-10}" \
    WAIT_TIMEOUT=180 \
    "$@" \
    bash deploy/hetzner/invoke-pool-move.sh \
      "$op_id" "$action" "$pool" "$tag" "$accept" "rehearsal@local" 22 "$SSH_DIR" \
      > "$log_file" 2>&1 || rc=$?
  cat "$log_file"
  return "$rc"
}

# 2. Seed Desktop runs + SaaS live probe.
if [ "$ELSA_UPGRADE_MODE" -eq 1 ]; then
  python3 tests/cell-upgrade/driver.py seed-elsa-runs "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "upgrade,restore,repair916"
  python3 tests/cell-upgrade/driver.py check-saas     "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  section_done "2. seeded all 7 saved-run kinds on Elsa 3.5.3 & verified SaaS probe"

  # Plant real kill-point states in 3.5.3 Postgres before upgrading:
  # (a) mid-step deleted-bookmark kill for upgrade + repair916 sets (verified >= 2 deleted!)
  bm_del="$(python3 tests/cell-upgrade/driver.py dump-kill-sql "$RUNS_JSON" "upgrade,repair916" \
    | dc exec -T elsa-desktop-db psql -X -q -t -A -v ON_ERROR_STOP=1 -U elsa -d elsa | wc -l | tr -d ' ')"
  [ "${bm_del:-0}" -ge 2 ] || { echo "::error::expected >= 2 bookmark rows deleted for kill targets, got ${bm_del:-0}" >&2; exit 1; }
  # (b) marked 3.11 Interrupted initial-snapshot row (exact shape written by
  #     TammaWorkflowStartPersistence + TryMarkInterruptedAsync; must be deleted at 3.11.3 startup
  #     by RecoverInterruptedWorkflowsStartupTask -> BrainCellWorkflowRestarter)
  dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "DefinitionId" = 'desktop-issue-cycle' LIMIT 1;
UPDATE _tpl SET
  "Id" = 'elsa311-marked-interrupted',
  "CorrelationId" = 'elsa311-marked-interrupted',
  "ParentWorkflowInstanceId" = NULL,
  "Status" = 'Running',
  "SubStatus" = 'Interrupted',
  "IsExecuting" = FALSE,
  "FinishedAt" = NULL,
  "IncidentCount" = 0,
  "UpdatedAt" = NOW() - INTERVAL '10 minutes',
  "DataCompressionAlgorithm" = 'None',
  "Data" = '{"id":"elsa311-marked-interrupted","executionLogSequence":0,"activityExecutionContexts":[],"bookmarks":[],"incidents":[],"completionCallbacks":[],"output":{},"properties":{"Tamma:BrainCell:TenantId":"rehearsal-tenant","Tamma:BrainCell:Pool":"desktop","Tamma:BrainCell:InitialStartSnapshot":"true"}}';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
  # Publish flow-store index 2 (desktop-requirements@1.1.0 active, 1.0.0 pinned) before 3.11.3 boots.
  mv "${STORE_DIR}/next/2/${FLOWS_CHANNEL}/index.json" "${STORE_DIR}/${FLOWS_CHANNEL}/index.json"
  chmod a+r "${STORE_DIR}/${FLOWS_CHANNEL}/index.json"
  section_done "3. planted kill-point states & published flow-store index 2 (1.1.0 active, 1.0.0 pinned)"

  # Upgrade desktop from Elsa 3.5.3 -> Elsa 3.11.3 through the REAL wrapper + TAMMA_MIGRATE_ONLY=true!
  # Use DRAIN_WAIT=2 here so the 30s overdue-timer runs never expire before 3.5.3 stops.
  upg_out="$(run_wrapper "elsa311-upg-1" upgrade "$NEW_TAG" 0 RUN_MIGRATE_ONLY=1 DRAIN_WAIT=2 2>&1)"
  grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$upg_out" \
    || { echo "::error::3.5.3 -> 3.11.3 upgrade did not finish" >&2; exit 1; }
  grep -q '^stuck runs: desktop some$' <<<"$upg_out" \
    || { echo "::error::stuck-runs did not detect deleted-bookmark kill runs on 3.11.3" >&2; exit 1; }
  check_resume_env desktop-cell-1 "true"
  check_resume_env desktop-cell-2 "true"
  check_resume_env saas-cell-1    ""
  check_resume_env saas-cell-2    ""
  for cell in desktop-cell-1 desktop-cell-2; do
    ok=0
    for _ in $(seq 1 60); do
      if dc logs --no-color "$cell" 2>/dev/null | grep -q 'Brain flows: index 2 in use'; then ok=1; break; fi
      sleep 1
    done
    [ "$ok" -eq 1 ] || { echo "::error::${cell} did not load flow index 2 on 3.11.3" >&2; exit 1; }
  done
  section_done "4. upgraded desktop 3.5.3 -> 3.11.3 via real wrapper + TAMMA_MIGRATE_ONLY=true (SaaS stayed on 3.5.3)"

  # Verify 3.11.3 coded definitions, marked initial-snapshot cleanup (bounded wait), all 7 saved-run kinds, and #916 pre-check.
  marked_left="1"
  for _ in $(seq 1 15); do
    marked_left="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
      -c "SELECT count(*) FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'elsa311-marked-interrupted';")"
    if [ "$marked_left" = "0" ]; then break; fi
    sleep 2
  done
  if [ "$marked_left" != "0" ]; then
    row_diag="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
      -c "SELECT \"Status\" || '/' || \"SubStatus\" || ' is_executing=' || \"IsExecuting\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'elsa311-marked-interrupted';" || true)"
    h1_amb="$(dc exec -T desktop-cell-1 curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null | python3 -c 'import json,sys; h=json.load(sys.stdin); r=h.get("ready"); a=h.get("ambiguous_runs"); print(f"ready={r} amb={a}")' 2>/dev/null || echo "unreadable")"
    h2_amb="$(dc exec -T desktop-cell-2 curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null | python3 -c 'import json,sys; h=json.load(sys.stdin); r=h.get("ready"); a=h.get("ambiguous_runs"); print(f"ready={r} amb={a}")' 2>/dev/null || echo "unreadable")"
    echo "::error::3.11.3 startup did not clean marked initial snapshot (count=${marked_left} state=${row_diag} cell1=[${h1_amb}] cell2=[${h2_amb}])" >&2
    exit 1
  fi
  for clr in desktop-issue-cycle desktop-coding desktop-requirements; do
    clr_ok="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
      -c "SELECT count(*) FROM \"Elsa\".\"WorkflowDefinitions\" WHERE \"DefinitionId\" = '${clr}';")"
    [ "${clr_ok:-0}" -ge 1 ] || { echo "::error::missing coded definition ${clr} after 3.11.3 upgrade" >&2; exit 1; }
  done
  python3 tests/cell-upgrade/driver.py verify-elsa-runs  "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" upgrade after-upgrade
  python3 tests/cell-upgrade/driver.py verify-916-repair "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" repair916 --expect-stuck
  python3 tests/cell-upgrade/driver.py check-saas        "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  section_done "5. verified all 7 saved-run kinds + CLR defs + marked initial-snapshot cleanup + 1.0.0/1.1.0 on Elsa 3.11.3"

  # Verify ambiguous initial-snapshot row (marked Interrupted but non-zero executionLogSequence, so
  # IsProvenUnstartedFirstSnapshot is false) is kept untouched and reported as ambiguous_runs >= 1 on /health.
  dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "DefinitionId" = 'desktop-issue-cycle' LIMIT 1;
UPDATE _tpl SET
  "Id" = 'elsa311-ambiguous-interrupted',
  "CorrelationId" = 'elsa311-ambiguous-interrupted',
  "ParentWorkflowInstanceId" = NULL,
  "Status" = 'Running',
  "SubStatus" = 'Interrupted',
  "IsExecuting" = FALSE,
  "FinishedAt" = NULL,
  "IncidentCount" = 0,
  "UpdatedAt" = NOW() - INTERVAL '10 minutes',
  "DataCompressionAlgorithm" = 'None',
  "Data" = '{"id":"elsa311-ambiguous-interrupted","executionLogSequence":1,"activityExecutionContexts":[],"bookmarks":[],"incidents":[],"completionCallbacks":[],"output":{},"properties":{"Tamma:BrainCell:TenantId":"rehearsal-tenant","Tamma:BrainCell:Pool":"desktop","Tamma:BrainCell:InitialStartSnapshot":"true"}}';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
  dc restart desktop-cell-1 >/dev/null
  amb_ok=0 last_amb="unreadable"
  for _ in $(seq 1 45); do
    hb="$(dc exec -T desktop-cell-1 curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null 2>/dev/null || true)"
    last_amb="$(printf '%s' "$hb" | python3 -c 'import json,sys; h=json.load(sys.stdin); r=h.get("ready"); a=h.get("ambiguous_runs"); print(f"ready={r} amb={a}")' 2>/dev/null || echo "unreadable")"
    if printf '%s' "$hb" | python3 -c 'import json,sys; h=json.load(sys.stdin); assert h.get("ambiguous_runs",0) >= 1' 2>/dev/null; then
      amb_ok=1; break
    fi
    sleep 2
  done
  unmarked_kept="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
    -c "SELECT count(*) FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'elsa311-ambiguous-interrupted';")"
  if [ "$amb_ok" -ne 1 ]; then
    row_diag="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa \
      -c "SELECT \"Status\" || '/' || \"SubStatus\" || ' is_executing=' || \"IsExecuting\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'elsa311-ambiguous-interrupted';" || true)"
    echo "::error::3.11.3 health did not report ambiguous_runs >= 1 (count=${unmarked_kept} state=${row_diag} cell1=[${last_amb}])" >&2
    exit 1
  fi
  [ "$unmarked_kept" = "1" ] || { echo "::error::3.11.3 deleted ambiguous Interrupted row instead of keeping it (count=${unmarked_kept})" >&2; exit 1; }
  dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
    -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'elsa311-ambiguous-interrupted';" >/dev/null
  section_done "6. verified ambiguous initial-snapshot row kept untouched & reported via ambiguous_runs >= 1"

  # Restore pre-upgrade 3.5.3 backup back onto 3.5.3 cells on PostgreSQL 16 + shared Redis through REAL wrapper!
  rest_out="$(run_wrapper "elsa311-rest-1" restore "" 0 RUN_MIGRATE_ONLY=0 2>&1)"
  grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$rest_out" \
    || { echo "::error::3.11.3 -> 3.5.3 restore did not finish" >&2; exit 1; }
  check_resume_env desktop-cell-1 ""
  check_resume_env desktop-cell-2 ""
  python3 tests/cell-upgrade/driver.py verify-elsa-runs "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" restore after-restore
  python3 tests/cell-upgrade/driver.py check-saas       "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  section_done "7. restored 3.5.3 backup through real deploy script on Postgres 16 + shared Redis; all saved runs advanced"

  # Start empty on 3.11.3 -> old run 404, fresh 3.11.3 run advances, SaaS still works.
  empty_out="$(run_wrapper "elsa311-empty-1" reset_empty "$NEW_TAG" 0 RUN_MIGRATE_ONLY=0 2>&1)"
  grep -q "^POOL_MOVE_DONE action=reset_empty pool=desktop tag=${NEW_TAG}$" <<<"$empty_out" \
    || { echo "::error::reset_empty on 3.11.3 did not finish" >&2; exit 1; }
  python3 tests/cell-upgrade/driver.py verify-empty "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  python3 tests/cell-upgrade/driver.py check-saas   "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  section_done "8. reset_empty onto 3.11.3: old run 404, fresh 3.11.3 run advanced, SaaS ok"
  exit 0
fi

python3 tests/cell-upgrade/driver.py seed       "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "2. seeded desktop runs & verified SaaS probe"

# Launch wrapper in its own process group (setsid), wait for exact kill point,
# prove flock blocks a concurrent start, kill the WHOLE process group (-PGID),
# verify NO process in that group remains AND flock is released, and check SaaS.
kill_pg_at() {
  local point="$1" op_id="$2" action="$3" tag="$4"; shift 4
  local marker="${WORK_DIR}/kill-marker-${point}"
  rm -f "$marker"
  setsid env \
    ADMIN_TOKEN="$ADMIN_TOK" \
    RUN_ATTEMPT="${RUN_ATTEMPT:-1}" \
    SSH_BIN="${BIN_DIR}/ssh" \
    SCP_BIN="${BIN_DIR}/scp" \
    REMOTE_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_STATE_DIR="$STATE_DIR" \
    TAMMA_ELSA_IMAGE_REPO="$IMAGE_REPO" \
    SKIP_DOCKER_PULL=1 \
    CLOSED_WARN_SECONDS=90 \
    GATEWAY_URL="$GATEWAY_URL" \
    COMPOSE_PROJECT="$PROJ" \
    EXTRA_COMPOSE_FILES="$EXTRA_FILES" \
    STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
    MIN_FREE_MIB=1 \
    DRAIN_WAIT="${DRAIN_WAIT:-10}" \
    WAIT_TIMEOUT=180 \
    TEST_KILL_AT="$point" \
    TEST_KILL_MARKER="$marker" \
    "$@" \
    bash deploy/hetzner/invoke-pool-move.sh \
      "$op_id" "$action" desktop "$tag" 0 "rehearsal@local" 22 "$SSH_DIR" \
      > "${WORK_DIR}/bg-${point}.log" 2>&1 &
  local pgid=$!

  local reached=0
  for _ in $(seq 1 600); do
    if [ -f "$marker" ]; then reached=1; break; fi
    kill -0 "$pgid" 2>/dev/null || break
    sleep 0.2
  done
  if [ "$reached" -ne 1 ]; then
    wait "$pgid" 2>/dev/null || true
    echo "::error::wrapper never reached kill point '${point}'" >&2
    if [ -f "${WORK_DIR}/bg-${point}.log" ]; then
      echo "--- last 40 lines of move output (${point}) ---" >&2
      tail -n 40 "${WORK_DIR}/bg-${point}.log" >&2 || true
    fi
    exit 1
  fi

  # Single server-wide deploy.lock MUST be held while process group is alive.
  if flock -n "${STATE_DIR}/deploy.lock" true 2>/dev/null; then
    kill -9 -- "-${pgid}" 2>/dev/null || true
    echo "::error::deploy.lock was NOT held at kill point '${point}'" >&2
    exit 1
  fi
  if [ "$point" = "during_stop" ]; then
    local lock_rc=0 dc_before dc_after
    dc_before="$(sha256sum "${WORK_DIR}/docker-compose.cells.yml" | cut -d' ' -f1)"
    RUN_ATTEMPT=2 run_wrapper "$op_id" "$action" "$tag" 0 >/dev/null 2>&1 || lock_rc=$?
    [ "$lock_rc" -ne 0 ] || { kill -9 -- "-${pgid}" 2>/dev/null || true; echo "::error::deploy.lock allowed 2nd move" >&2; exit 1; }
    dc_after="$(sha256sum "${WORK_DIR}/docker-compose.cells.yml" | cut -d' ' -f1)"
    [ "$dc_before" = "$dc_after" ] && [ ! -d "${WORK_DIR}/.stage-${op_id}-2" ] \
      || { kill -9 -- "-${pgid}" 2>/dev/null || true; echo "::error::rejected 2nd move modified shared files or left staging dir" >&2; exit 1; }

    # Point 8: normal deploy's lock step while a move holds deploy.lock must stop cleanly
    # with the exact message and leave .env untouched!
    local env_before env_after nd_rc=0 nd_out=""
    env_before="$(sha256sum "${WORK_DIR}/.env" | cut -d' ' -f1)"
    cp "${WORK_DIR}/.env" "${WORK_DIR}/incoming-lock-test.env"
    sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=tamma-elsa:sha-stale00|" "${WORK_DIR}/incoming-lock-test.env"
    nd_out="$(bash -euo pipefail -c '
      exec 9>"$1/deploy.lock"
      if ! flock -n 9; then
        echo "::error title=Cell move in progress::a cell move is running, start this deploy again afterwards" >&2
        exit 1
      fi
      mv "$2/incoming-lock-test.env" "$2/.env"
    ' _ "$STATE_DIR" "$WORK_DIR" 2>&1)" || nd_rc=$?
    env_after="$(sha256sum "${WORK_DIR}/.env" | cut -d' ' -f1)"
    if [ "$nd_rc" -eq 0 ] || ! grep -q "a cell move is running, start this deploy again afterwards" <<<"$nd_out" || [ "$env_before" != "$env_after" ]; then
      kill -9 -- "-${pgid}" 2>/dev/null || true
      echo "::error::normal deploy lock check failed while move held deploy.lock" >&2; exit 1
    fi
    rm -f "${WORK_DIR}/incoming-lock-test.env"
  fi

  # Kill the WHOLE process group and verify every process AND the lock are gone.
  kill -9 -- "-${pgid}" 2>/dev/null || true
  wait "$pgid" 2>/dev/null || true

  local alive=1
  for _ in $(seq 1 50); do
    if ! ps -o pgid= -e 2>/dev/null | awk -v g="$pgid" '$1 == g { found=1 } END { exit !found }'; then
      alive=0; break
    fi
    sleep 0.2
  done
  [ "$alive" -eq 0 ] || { echo "::error::process group ${pgid} still has live processes after kill at '${point}'" >&2; exit 1; }
  flock -n "${STATE_DIR}/deploy.lock" true \
    || { echo "::error::deploy.lock still held after killing process group at '${point}'" >&2; exit 1; }
  python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
}

# 3. Upgrade kill drills 1..5 through the real wrapper:
#    after_one_offline -> during_stop (check 6-endpoint 503 + normal deploy skip) ->
#    after_one_started -> after_pin -> before_final_line -> retry same OP_ID!
OP_UPG="rehearsal-upg-1"

kill_pg_at "after_one_offline" "$OP_UPG" upgrade "$NEW_TAG"
section_done "3a. kill #1 after_one_offline: PGID & lock gone, SaaS OK"

kill_pg_at "during_stop" "$OP_UPG" upgrade "$NEW_TAG"
python3 tests/cell-upgrade/driver.py check-closed-pool "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
cp "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}|" "${WORK_DIR}/incoming.env"
filt_err="$(bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env" "$STATE_DIR" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1 >/dev/null || true)"
grep -q "unfinished whole-pool move" <<<"$filt_err" || { echo "::error::normal deploy did not skip unfinished move" >&2; exit 1; }
section_done "3b. kill #2 during_stop: deploy.lock blocked normal deploy, 6-endpoint 503/Retry-After, unfinished skip"

kill_pg_at "after_one_started" "$OP_UPG" upgrade "$NEW_TAG" RUN_ATTEMPT=2
section_done "3c. kill #3 after_one_started (attempt 2 continuation, half-started pool): PGID & lock gone, SaaS OK"

kill_pg_at "after_pin" "$OP_UPG" upgrade "$NEW_TAG"
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin file missing at after_pin" >&2; exit 1; }
section_done "3d. kill #4 after_pin: PGID & lock gone, pin present, SaaS OK"

kill_pg_at "after_one_registered" "$OP_UPG" upgrade "$NEW_TAG"
# Round 6 Point 2: desktop killed after 1 cell registered -> saas MUST refuse!
rc=0; saas_early="$(MOVE_POOL=saas run_wrapper "rehearsal-saas-early" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$saas_early"; then
  echo "::error::saas move started while desktop was unfinished (1 cell registered)!" >&2; exit 1
fi
section_done "3d2. kill after_one_registered on desktop: saas move refused while desktop unfinished"

kill_pg_at "before_final_line" "$OP_UPG" upgrade "$NEW_TAG"
[ ! -f "${STATE_DIR}/move-desktop.env" ] && [ -f "${STATE_DIR}/done-desktop.env" ] \
  || { echo "::error::expected done-desktop.env after before_final_line kill" >&2; exit 1; }

# Re-run with the SAME OP_ID as attempt 2: done file prints final line and does nothing!
idem_out="$(RUN_ATTEMPT=2 run_wrapper "$OP_UPG" upgrade "$NEW_TAG" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$idem_out" \
  || { echo "::error::same OP_ID retry did not print POOL_MOVE_DONE" >&2; exit 1; }
if grep -q "Closing pool" <<<"$idem_out"; then
  echo "::error::same OP_ID retry re-closed the pool instead of using done file" >&2; exit 1
fi
[ "$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')" -eq 1 ] \
  || { echo "::error::retries created more than 1 backup" >&2; exit 1; }

check_resume_env desktop-cell-1 "true"
check_resume_env desktop-cell-2 "true"
check_resume_env saas-cell-1    ""
check_resume_env saas-cell-2    ""
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "3e. kill #5 before_final_line + same OP_ID idempotency, 1 backup, switch=true, 6 endpoints 200 OK"

# 3f. Explicit check (#167): requests sent while the pool is closed just before reopening
#     are held by the gateway and return HTTP 200 as soon as the pool opens again.
for c in desktop-cell-1 desktop-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/offline" -H 'content-type: application/json' --data-binary "{\"cell_id\":\"${c}\"}" >/dev/null
done
python3 tests/cell-upgrade/driver.py check-hold-succeeds "$GATEWAY_URL" "$KEY_DIR" &
hold_pid=$!
sleep 3
for c in desktop-cell-1 desktop-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/register" -H 'content-type: application/json' \
        --data-binary "{\"cell_id\":\"${c}\",\"pool\":\"desktop\",\"base_url\":\"http://${c}:8080\",\"region\":\"\",\"weight\":100,\"max_tenants\":0}" >/dev/null
done
wait "$hold_pid"
section_done "3f. closed-pool hold: requests sent before reopen were held and returned HTTP 200 on reopen"

# 4. Normal deploy after successful move:
#    - one-off elsa_image_tag matching PIN_TAG while saved var is old MUST keep pin
#    - old GitHub var gets overridden by pin
#    - saved var matching PIN_TAG clears pin; pool-desktop.env persists
cp "${WORK_DIR}/.env" "${WORK_DIR}/oneoff-gh.env"
SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/oneoff-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::one-off tag cleared pin while saved var was old" >&2; exit 1; }

cp "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/old-gh.env"
SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
grep -q "^TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}$" "${WORK_DIR}/old-gh.env" || { echo "::error::pin did not protect against old tag" >&2; exit 1; }
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin cleared prematurely" >&2; exit 1; }

cp "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env"
SAVED_ELSA_TAG_DESKTOP="$NEW_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
[ ! -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin not cleared when saved var matched" >&2; exit 1; }
[ -f "${WORK_DIR}/pool-desktop.env" ] || { echo "::error::pool-desktop.env disappeared" >&2; exit 1; }
section_done "4. pin kept on one-off tag, protected old tag & cleared when saved var matched"

# 5. Restore kill drills using the REAL done-desktop.env created by Section 3 (NEVER hand-crafted!):
#    between_drop_and_create -> during_load -> after_one_started (marker row!) ->
#    after_pin (marker row!) -> after_one_registered (stop cell-2, verify marker survived!)
OP_REST="rehearsal-rest-1"
kill_pg_at "between_drop_and_create" "$OP_REST" restore ""
section_done "5a. kill #6 between_drop_and_create: PGID & lock gone, SaaS OK"

kill_pg_at "during_load" "$OP_REST" restore ""
rc=0; bad_upg="$(run_wrapper "rehearsal-upg-mid-restore" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "db_unfinished" <<<"$bad_upg"; then
  echo "::error::upgrade was allowed after interrupted pg_restore!" >&2; exit 1
fi
section_done "5b. kill #7 during_load (live pg_restore killed): PGID & lock gone, upgrade refused, SaaS OK"

# Round 6 Point 1: kill restore at after_one_started AND after_pin; plant a marker row in elsa
# after_one_started and prove it SURVIVES both repeated restores (PHASE=db_done never re-drops DB!).
kill_pg_at "after_one_started" "$OP_REST" restore ""
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
  -c 'CREATE TABLE _restore_marker (v int); INSERT INTO _restore_marker VALUES (42);' >/dev/null
kill_pg_at "after_pin" "$OP_REST" restore ""
m1="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa -c 'SELECT v FROM _restore_marker;')"
[ "$m1" = "42" ] || { echo "::error::repeated restore after after_one_started dropped DB and lost marker!" >&2; exit 1; }
section_done "5c. Round 6 Point 1 kills (after_one_started + after_pin): PHASE=db_done preserved marker row"

kill_pg_at "after_one_registered" "$OP_REST" restore ""
rc=0; run_wrapper "rehearsal-reopen-refuse" reset_empty "$NEW_TAG" 0 >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || { echo "::error::reset_empty was allowed once phase=reopening was set" >&2; exit 1; }
dc stop -t 10 desktop-cell-2 >/dev/null
rest_out="$(RUN_ATTEMPT=2 run_wrapper "$OP_REST" restore "" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$rest_out" \
  || { echo "::error::restore did not finish after after_one_registered kill" >&2; exit 1; }
m2="$(dc exec -T elsa-desktop-db psql -X -q -t -A -U elsa -d elsa -c 'SELECT v FROM _restore_marker;')"
[ "$m2" = "42" ] || { echo "::error::repeated restore after after_pin/after_one_registered wiped DB!" >&2; exit 1; }
check_resume_env desktop-cell-1 ""
check_resume_env desktop-cell-2 ""
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "5d. restore finished on real backup from done-desktop.env: marker survived, switch unset, saved runs advanced on ${OLD_TAG}"

# 6. Clean uninterrupted Desktop upgrade (OLD -> NEW) and Desktop restore (NEW -> OLD),
#    using the real 10s drain, measuring per-phase & total downtime on one line.
extract_timing() {
  local pool="$1" action="$2" out="$3" line
  line="$(grep -m1 -E "^>>> \[${pool}\] pool closed duration \(${action}\): [0-9]+s \(drain=[0-9]+s stop=[0-9]+s backup=[0-9]+s check=[0-9]+s db=[0-9]+s start_health=[0-9]+s stuck=[0-9]+s reopen=[0-9]+s\); the gateway holds requests up to 45s while closed unless waiter limits are reached$" <<<"$out" || true)"
  [ -n "$line" ] || { echo "::error::missing per-phase closed duration line for ${pool} ${action}" >&2; exit 1; }
  echo "$line"
}
total_of() { sed -nE 's/^>>> \[[^]]+\] pool closed duration \([^)]+\): ([0-9]+)s .*/\1/p' <<<"$1"; }

desk_upg_out="$(run_wrapper "rehearsal-time-desk-upg" upgrade "$NEW_TAG" 0 2>&1)"
desk_upg_line="$(extract_timing desktop upgrade "$desk_upg_out")"
echo "$desk_upg_line"
desk_rest_out="$(run_wrapper "rehearsal-time-desk-rest" restore "" 0 2>&1)"
desk_rest_line="$(extract_timing desktop restore "$desk_rest_out")"
echo "$desk_rest_line"
echo "DOWNTIME_SUMMARY pool=desktop upgrade=$(total_of "$desk_upg_line")s restore=$(total_of "$desk_rest_line")s (the gateway holds requests up to 45s while closed unless waiter limits are reached)"
# Upgrade desktop back onto NEW_TAG so desktop is finished on NEW_TAG before SaaS drills.
run_wrapper "rehearsal-desk-final-upg" upgrade "$NEW_TAG" 0 >/dev/null
section_done "6. clean desktop upgrade (${OLD_TAG}->${NEW_TAG}) & restore timings with 10s drain"

# 7. Failure drills + unexpected unfinished runs drills (Desktop & SaaS) + clean SaaS timings.
for c in saas-cell-1 saas-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/offline" -H 'content-type: application/json' --data-binary "{\"cell_id\":\"${c}\"}" >/dev/null
done
rc=0; other_out="$(run_wrapper "rehearsal-other-closed" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
for c in saas-cell-1 saas-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/register" -H 'content-type: application/json' \
        --data-binary "{\"cell_id\":\"${c}\",\"pool\":\"saas\",\"base_url\":\"http://${c}:8080\",\"region\":\"\",\"weight\":100,\"max_tenants\":0}" >/dev/null
done
if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$other_out"; then
  echo "::error::did not refuse closing desktop while saas was closed" >&2; exit 1
fi

dc stop -t 0 desktop-cell-1 >/dev/null
rc=0; unc_out="$(run_wrapper "rehearsal-unclean" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "unclean_stop" <<<"$unc_out"; then
  echo "::error::unclean stop did not fail closed" >&2; exit 1
fi
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
run_wrapper "rehearsal-unclean" upgrade "$NEW_TAG" 1 >/dev/null

dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" LIMIT 1;
UPDATE _tpl SET
  "Id" = 'drill-stuck-run', "Status" = 'Running', "SubStatus" = 'Suspended',
  "IsExecuting" = FALSE, "FinishedAt" = NULL, "DataCompressionAlgorithm" = 'None',
  "Data" = '{"id":"drill-stuck-run","bookmarks":[{"id":"bm-gone-1","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:TenantId":"rehearsal-tenant","Tamma:BrainCell:Pool":"desktop","Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"bookmarkId\":\"bm-gone-1\"}"}}';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
stuck_out="$(run_wrapper "rehearsal-stuck" upgrade "$NEW_TAG" 0 2>&1)"
grep -q '^stuck runs: desktop some$' <<<"$stuck_out" || { echo "::error::missing 'stuck runs: desktop some'" >&2; exit 1; }
grep -q '^POOL_MOVE_DONE ' <<<"$stuck_out" || { echo "::error::stuck runs=some did not reopen" >&2; exit 1; }
if grep -q 'drill-stuck-run' <<<"$stuck_out"; then echo "::error::public log leaked a run ID" >&2; exit 1; fi

miss_out="$(run_wrapper "rehearsal-nostuck" upgrade "$NEW_TAG" 0 STUCK_RUNS_SCRIPT="${WORK_DIR}/missing.sh" 2>&1)"
grep -q '^stuck runs: desktop unknown$' <<<"$miss_out" || { echo "::error::missing script did not report unknown" >&2; exit 1; }
[ "$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' | wc -l | tr -d ' ')" -le 2 ] \
  || { echo "::error::backup retention kept >2 backups" >&2; exit 1; }
section_done "7a. other-pool-closed refusal, unclean-stop, stuck-runs some/unknown, backup retention <=2"

# 7b. Unexpected unfinished runs on Desktop: (a) create-issues, (b) switched-off research child.
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "Status" = 'Running' LIMIT 1;
UPDATE _tpl SET "Id" = 'drill-nonbrain-1', "DefinitionId" = 'create-issues', "Status" = 'Running', "SubStatus" = 'Suspended', "ParentWorkflowInstanceId" = NULL;
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
rc=0; unexp_a="$(run_wrapper "rehearsal-unexp-a" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop some$' <<<"$unexp_a" \
   || ! grep -q '^unexpected runs (non-brain) definitions: desktop create-issues$' <<<"$unexp_a" \
   || ! grep -q '^unexpected runs (disabled-brain): desktop none$' <<<"$unexp_a" \
   || ! grep -q 'pool_upgrade_accept_unexpected_runs=true' <<<"$unexp_a"; then
  echo "::error::unexpected non-brain drill did not fail closed as expected" >&2; exit 1
fi
if grep -q 'drill-nonbrain-1' <<<"$unexp_a"; then
  echo "::error::public log leaked non-brain run ID" >&2; exit 1
fi
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
DELETE FROM "Elsa"."WorkflowInstances" WHERE "Id" = 'drill-nonbrain-1';
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "Status" = 'Running' AND "ParentWorkflowInstanceId" IS NULL LIMIT 1;
UPDATE _tpl SET "ParentWorkflowInstanceId" = "Id", "Id" = 'drill-disabled-child-1', "DefinitionId" = 'research', "Status" = 'Running', "SubStatus" = 'Suspended';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
rc=0; unexp_b="$(run_wrapper "rehearsal-unexp-b" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop none$' <<<"$unexp_b" \
   || ! grep -q '^unexpected runs (disabled-brain): desktop some$' <<<"$unexp_b" \
   || ! grep -q '^unexpected runs (disabled-brain) definitions: desktop research$' <<<"$unexp_b"; then
  echo "::error::unexpected disabled-brain child drill did not fail closed as expected" >&2; exit 1
fi
if grep -q 'drill-disabled-child-1' <<<"$unexp_b"; then
  echo "::error::public log leaked disabled-brain run ID" >&2; exit 1
fi
unexp_acc="$(run_wrapper "rehearsal-unexp-acc" upgrade "$NEW_TAG" 0 ACCEPT_UNEXPECTED_RUNS=1 2>&1)"
grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$unexp_acc" \
  || { echo "::error::explicit ACCEPT_UNEXPECTED_RUNS=1 did not complete upgrade" >&2; exit 1; }
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
  -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'drill-disabled-child-1';" >/dev/null
section_done "7b. desktop unexpected runs: (a) non-brain & (b) switched-off child stopped move, explicit accept continued"

# 7c. SaaS pool: clean SaaS upgrade (OLD->NEW) & restore (NEW->OLD) timings FIRST (on a clean DB),
#     then (a) hourly-analytics-rollup drill so the drill row is never restored from an earlier backup!
saas_upg_out="$(MOVE_POOL=saas run_wrapper "rehearsal-time-saas-upg" upgrade "$NEW_TAG" 0 2>&1)"
saas_upg_line="$(extract_timing saas upgrade "$saas_upg_out")"
echo "$saas_upg_line"
saas_rest_out="$(MOVE_POOL=saas run_wrapper "rehearsal-time-saas-rest" restore "" 0 2>&1)"
saas_rest_line="$(extract_timing saas restore "$saas_rest_out")"
echo "$saas_rest_line"
echo "DOWNTIME_SUMMARY pool=saas upgrade=$(total_of "$saas_upg_line")s restore=$(total_of "$saas_rest_line")s (the gateway holds requests up to 45s while closed unless waiter limits are reached)"

dc exec -T elsa-saas-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" LIMIT 1;
UPDATE _tpl SET "Id" = 'drill-saas-analytics-1', "DefinitionId" = 'hourly-analytics-rollup', "Status" = 'Running', "SubStatus" = 'Suspended', "ParentWorkflowInstanceId" = NULL;
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
rc=0; saas_unexp="$(MOVE_POOL=saas run_wrapper "rehearsal-saas-unexp" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): saas some$' <<<"$saas_unexp" \
   || ! grep -q '^unexpected runs (non-brain) definitions: saas hourly-analytics-rollup$' <<<"$saas_unexp" \
   || ! grep -q '^unexpected runs (disabled-brain): saas none$' <<<"$saas_unexp"; then
  echo "::error::saas hourly-analytics-rollup drill did not fail closed with non-brain=some" >&2; exit 1
fi
if grep -q 'drill-saas-analytics-1' <<<"$saas_unexp"; then
  echo "::error::public log leaked saas analytics run ID" >&2; exit 1
fi
dc exec -T elsa-saas-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
  -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'drill-saas-analytics-1';" >/dev/null
MOVE_POOL=saas run_wrapper "rehearsal-saas-unexp" upgrade "$NEW_TAG" 0 >/dev/null
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "7c. clean saas upgrade & restore timings printed, hourly-analytics-rollup blocked as (a)"

# 8. reset_empty onto NEW_TAG with full stale-retry sequence (Final Review Point 1):
#    A starts reset_empty and is killed after one cell started -> fresh dispatch B finishes it ->
#    fresh post-reset run starts -> stale "Re-run failed jobs" on A is REFUSED as superseded ->
#    fresh post-B run is STILL THERE (DB was not dropped again)!
rm -f "${WORK_DIR}/pool-desktop.env"
OP_EMPTY_A="rehearsal-empty-A"
OP_EMPTY_B="rehearsal-empty-B"
kill_pg_at "after_one_started" "$OP_EMPTY_A" reset_empty "$NEW_TAG"
empty_out="$(run_wrapper "$OP_EMPTY_B" reset_empty "$NEW_TAG" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=reset_empty pool=desktop tag=${NEW_TAG}$" <<<"$empty_out" \
  || { echo "::error::reset_empty B did not finish after A was killed" >&2; exit 1; }
check_resume_env desktop-cell-1 "true"
check_resume_env desktop-cell-2 "true"
python3 tests/cell-upgrade/driver.py verify-empty "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
rc=0; stale_out="$(RUN_ATTEMPT=2 run_wrapper "$OP_EMPTY_A" reset_empty "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$stale_out"; then
  echo "::error::stale retry of reset_empty A was not refused!" >&2; exit 1
fi
python3 tests/cell-upgrade/driver.py verify-post-empty-survived "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas                 "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "8. reset_empty A killed -> B finished -> fresh run started -> stale retry A refused -> fresh run survived"
