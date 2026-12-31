#!/usr/bin/env bash
# End-to-end CI rehearsal for PR A (whole-pool cell move) through the REAL
# workflow wrapper (invoke-pool-move.sh -> local ssh/scp stand-in ->
# run-pool-move-remote.sh -> upgrade-cell-pool.sh), PostgreSQL 16, Redis 7.4,
# real tamma-brain-server gateway, and two pools of two cells each.
#
# Kills the whole process group (and verifies PGID + flock are gone) at all 8
# required moments, retrying to completion while SaaS keeps working throughout.
# Prints one line per finished section; never dumps private logs or exact counts.
set -euo pipefail
cd "$(dirname "$0")/../.."
REPO_ROOT="$PWD"

: "${ELSA_LIVE_DIR:?ELSA_LIVE_DIR is required}"
: "${ELSA_NEXT_DIR:?ELSA_NEXT_DIR is required}"

OLD_TAG="${OLD_TAG:-sha-$(git -C "$ELSA_LIVE_DIR" rev-parse --short=7 HEAD 2>/dev/null || echo 7b9904a)}"
NEW_TAG="${NEW_TAG:-sha-$(git -C "$ELSA_NEXT_DIR" rev-parse --short=7 HEAD 2>/dev/null || echo 2900001)}"
NEW2_TAG="${NEW2_TAG:-sha-abcdef2}"
# Validate image tags against invoke-pool-move.sh before building any images.
for _t in "$OLD_TAG" "$NEW_TAG" "$NEW2_TAG"; do
  if ! [[ "$_t" =~ ^(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    echo "::error::Invalid rehearsal image tag '${_t}' (expected sha-<hex> or X.Y.Z)" >&2
    exit 1
  fi
done
if [ "$NEW2_TAG" = "$OLD_TAG" ] || [ "$NEW2_TAG" = "$NEW_TAG" ]; then
  echo "::error::NEW2_TAG (${NEW2_TAG}) must be distinct from OLD_TAG and NEW_TAG" >&2
  exit 1
fi
IMAGE_REPO="tamma-elsa"
OLD_IMAGE="${IMAGE_REPO}:${OLD_TAG}"
NEW_IMAGE="${IMAGE_REPO}:${NEW_TAG}"
NEW2_IMAGE="${IMAGE_REPO}:${NEW2_TAG}"
PROJ="cell-pool-move-$$"

WORK_DIR="$(mktemp -d)"
STORE_DIR="$(mktemp -d)"
KEY_DIR="${WORK_DIR}/keys"
STATE_DIR="${WORK_DIR}/upgrade-state"
SSH_DIR="${WORK_DIR}/ssh"
BIN_DIR="${WORK_DIR}/bin"
RUNS_JSON="${WORK_DIR}/runs.json"
SEED_STATE_JSON="${WORK_DIR}/seed-state.json"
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
REHEARSAL_PART="${REHEARSAL_PART:-all}"
STUDIO_IMAGE=""
unset TAMMA_STUDIO_IMAGE  # .env has it, as on the host
case "$REHEARSAL_PART" in
  all|part1|part2|part3|stores) ;;
  # Not in "all": each has a machine of its own.
  studio) STUDIO_IMAGE="tamma-studio-rehearsal:${PROJ}" ;;  # a name only this run has, so it can remove it afterwards
  again|silent|by_hand) ;;
  *) echo "::error::Invalid REHEARSAL_PART='${REHEARSAL_PART}' (expected all, part1, part2, part3, stores, studio, again, silent, or by_hand)" >&2; exit 2 ;;
esac
REHEARSAL_SUMMARY_DIR="${REHEARSAL_SUMMARY_DIR:-}"
if [ -n "$REHEARSAL_SUMMARY_DIR" ]; then
  mkdir -p "$REHEARSAL_SUMMARY_DIR"
  : > "${REHEARSAL_SUMMARY_DIR}/sections.txt"
fi
section_done() {
  LAST_SECTION="$1"
  echo "=== SECTION PASSED: $1 ==="
  if [ -n "$REHEARSAL_SUMMARY_DIR" ]; then
    printf '%s\n' "${1%%. *}" >> "${REHEARSAL_SUMMARY_DIR}/sections.txt"
  fi
}

# What Docker says of each cell, and its last lines: a cell that stays unhealthy tells nobody else.
say_cells() {
  local cell cid
  for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    echo "--- ${cell} ---"
    cid="$(timeout -k 5 20 docker ps -a -q --no-trunc --filter "label=com.docker.compose.project=${PROJ}" \
      --filter "label=com.docker.compose.service=${cell}" </dev/null 2>/dev/null | head -n1)" || true
    [ -n "$cid" ] || continue
    timeout -k 5 20 docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{end}} restarts={{.RestartCount}} started={{.State.StartedAt}} ended={{.State.FinishedAt}} exit={{.State.ExitCode}}' "$cid" </dev/null 2>&1 || true
    timeout -k 5 20 docker logs --timestamps --tail 80 "$cid" </dev/null 2>&1 | cut -c1-400 || true
  done
}
HELD_PGID=""  # process group of the move that kill_pg_at has started and not ended yet
cleanup() {
  local rc=$?
  if [ -n "$HELD_PGID" ]; then kill -9 -- "-${HELD_PGID}" 2>/dev/null || true; fi
  if [ "$rc" -ne 0 ]; then
    if [ -f "${WORK_DIR}/last-move-output.log" ]; then
      echo "--- output of the last move command ---" >&2
      tail -n 40 "${WORK_DIR}/last-move-output.log" >&2 || true
    fi
    echo "=== REHEARSAL FAILED after section '${LAST_SECTION}' (exit $rc) ===" >&2
    say_cells >&2
    for dlog in "${STATE_DIR}/detail-desktop.log" "${STATE_DIR}/detail-saas.log"; do
      if [ -f "$dlog" ]; then
        echo "--- tail of $(basename "$dlog") ---" >&2
        tail -n 40 "$dlog" >&2 || true
      fi
    done
  fi
  dc --profile studio down -v --remove-orphans >/dev/null 2>&1 || true
  docker image rm "$NEW2_IMAGE" "$NEW_IMAGE" "$OLD_IMAGE" ${STUDIO_IMAGE:+"$STUDIO_IMAGE"} >/dev/null 2>&1 || true
  for ((step = 1; step <= ${GATEWAY_STEP:-0}; step++)); do docker image rm "${PROJ}-gateway:${step}" >/dev/null 2>&1 || true; done
  rm -rf "$WORK_DIR" "$STORE_DIR"
}
trap cleanup EXIT

# Local ssh/scp stand-ins only (the wrapper and remote script are the real ones).
cat > "${BIN_DIR}/scp" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
args=("$@")
src="${args[$((${#args[@]}-2))]}"
dst="${args[$((${#args[@]}-1))]}"
dst_path="${dst#*:}"
mkdir -p "$(dirname "$dst_path")"
cp "$src" "$dst_path"
STUB
cat > "${BIN_DIR}/ssh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
cmd="${!#}"
exec bash -c "$cmd"
STUB
chmod +x "${BIN_DIR}/scp" "${BIN_DIR}/ssh"

# Paused docker shim used only at during_stop / during_load kill points so the surviving
# bounded command is deterministically held under deploy.lock until both exact Deploy locked
# refusals have been observed, then released.
REAL_DOCKER="$(command -v docker)"
REAL_FLOCK="$(command -v flock)"
BARRIER_BIN="${WORK_DIR}/barrier-bin"
mkdir -p "$BARRIER_BIN"
cat > "${BARRIER_BIN}/docker" <<WRAP
#!/usr/bin/env bash
REAL_DOCKER="${REAL_DOCKER}"
if [ -n "\${REHEARSAL_HOLD_KIND:-}" ] && [ -n "\${REHEARSAL_HOLD_RELEASE:-}" ]; then
  hold=0
  case "\${REHEARSAL_HOLD_KIND}" in
    stop)
      if [[ " \$* " == *" compose "*" stop "* ]] && [ ! -f "\${REHEARSAL_HOLD_RELEASE}" ]; then hold=1; fi ;;
    load)
      if [[ " \$* " == *" exec "*" pg_restore "*" -d elsa "* ]] && [ ! -f "\${REHEARSAL_HOLD_RELEASE}" ]; then hold=1; fi ;;
    backup_dump)
      # REHEARSAL_HOLD_IF_FILE: hold only once that file is there (the move's own backup, not the trial one).
      if [[ " \$* " == *" exec "*" pg_dump "* ]] && [ ! -f "\${REHEARSAL_HOLD_RELEASE}" ] && { [ -z "\${REHEARSAL_HOLD_IF_FILE:-}" ] || [ -f "\${REHEARSAL_HOLD_IF_FILE}" ]; }; then hold=1; fi ;;
  esac
  if [ "\$hold" -eq 1 ]; then
    if [ -n "\${REHEARSAL_HOLD_STARTED:-}" ]; then : > "\${REHEARSAL_HOLD_STARTED}"; fi
    w_end=\$((SECONDS + 60))
    while [ ! -f "\${REHEARSAL_HOLD_RELEASE}" ] && [ "\$SECONDS" -lt "\$w_end" ]; do
      sleep 0.1 </dev/null 9>&-
    done
  fi
fi
if [ -n "\${REHEARSAL_BLOCK_MANIFEST_SVC:-}" ] && [ -n "\${REHEARSAL_BLOCK_MANIFEST_AFTER_FILE:-}" ] && [ -f "\${REHEARSAL_BLOCK_MANIFEST_AFTER_FILE}" ]; then
  if [[ " \$* " == *" exec "*" \${REHEARSAL_BLOCK_MANIFEST_SVC} "*"/internal/brain/v1/manifest"* ]]; then
    if [ -n "\${REHEARSAL_BLOCK_MANIFEST_HITS:-}" ]; then echo "hit" >> "\${REHEARSAL_BLOCK_MANIFEST_HITS}"; fi
    exit 28
  fi
fi
exec "\$REAL_DOCKER" "\$@"
WRAP
cat > "${BARRIER_BIN}/flock" <<WRAP
#!/usr/bin/env bash
REAL_FLOCK="${REAL_FLOCK}"
if [ -n "\${REHEARSAL_FLOCK_WAIT_MARKER:-}" ]; then
  # Prove the real flock actually hits contention before recording the waiting marker.
  lock_fd="\${*: -1}"
  if "\$REAL_FLOCK" -n "\$lock_fd"; then
    "\$REAL_FLOCK" -u "\$lock_fd" || true
    echo "::error::REHEARSAL_FLOCK_WAIT_MARKER: deploy.lock was NOT held when backup tried to lock" >&2
    exit 99
  fi
  : > "\${REHEARSAL_FLOCK_WAIT_MARKER}"
fi
exec "\$REAL_FLOCK" "\$@"
WRAP
chmod +x "${BARRIER_BIN}/docker" "${BARRIER_BIN}/flock"

# Direct psql helper: captures stderr so database error text never leaks to public CI output.
run_rehearsal_psql() {
  local db_svc="$1"; shift
  local rc=0
  dc exec -T "$db_svc" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa "$@" 2>/dev/null || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "::error::direct psql query on ${db_svc} failed (exit ${rc})" >&2
    return "$rc"
  fi
}

# Sample PostgreSQL max_connections, superuser_reserved_connections, and active client
# connections for a pool DB. Fails if client connections come within 20 of max_connections.
DB_PEAK_DESKTOP=0
DB_PEAK_SAAS=0
sample_db_conns() {
  local pool="$1" phase="$2" db_svc="elsa-${1}-db" row max_c res_c cur_c limit_c
  row="$(run_rehearsal_psql "$db_svc" -t -A -c "SELECT current_setting('max_connections')::int || '|' || current_setting('superuser_reserved_connections')::int || '|' || (SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend');")"
  IFS='|' read -r max_c res_c cur_c <<<"$row"
  if [ "$pool" = "desktop" ] && [ "$cur_c" -gt "$DB_PEAK_DESKTOP" ]; then DB_PEAK_DESKTOP="$cur_c"; fi
  if [ "$pool" = "saas" ] && [ "$cur_c" -gt "$DB_PEAK_SAAS" ]; then DB_PEAK_SAAS="$cur_c"; fi
  echo ">>> [db-conns] pool=${pool} phase=${phase} max_connections=${max_c} superuser_reserved=${res_c} client_connections=${cur_c}"
  limit_c=$((max_c - 20))
  if [ "$cur_c" -gt "$limit_c" ]; then
    echo "::error::[db-conns] pool=${pool} phase=${phase} client_connections=${cur_c} came within 20 of max_connections=${max_c}" >&2
    exit 1
  fi
}

# Assert no old cell sessions remain connected to the pool DB once both cells are stopped.
assert_no_cell_sessions() {
  local pool="$1" phase="$2" db_svc="elsa-${1}-db" rem
  rem="$(run_rehearsal_psql "$db_svc" -t -A -c "SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend' AND usename = 'elsa' AND pid <> pg_backend_pid();")"
  echo ">>> [db-conns] pool=${pool} phase=${phase} remaining_cell_sessions=${rem}"
  if [ "$rem" != "0" ]; then
    echo "::error::[db-conns] pool=${pool} phase=${phase}: ${rem} cell session(s) still connected after stop" >&2
    exit 1
  fi
}

# Age UpdatedAt of our own time-limit parity runs in elsa-desktop-db while desktop cells
# are stopped (same SQL for engine 27 and engine 29; no change to product settings).
# The gateway maps Elsa child instance IDs to opaque UUIDs on the wire, while in Elsa's DB
# every instance in a tree shares the root's CorrelationId. Roots are addressed by
# CorrelationId + ParentWorkflowInstanceId IS NULL; children are addressed by CorrelationId
# + ParentWorkflowInstanceId IS NOT NULL (and Status / deterministic ORDER BY "Id").
# Every UPDATE checks its exact row count and reads back Status/SubStatus/UpdatedAt age.
age_time_limit_runs() {
  local ctrl_key="$1" ret_ctrl_key="$2" tmp_out="${WORK_DIR}/age-check.out"
  python3 - "$RUNS_JSON" "$ctrl_key" "$ret_ctrl_key" <<'PY' | run_rehearsal_psql elsa-desktop-db -t -A > "$tmp_out"
import json, sys
runs = json.load(open(sys.argv[1]))
ctrl_key = sys.argv[2]
ret_ctrl_key = sys.argv[3]
def q(s): return "'" + s.replace("'", "''") + "'"

u_id = runs["tl_parent_under_run"]["run_id"]
rc_id = runs["tl_parent_recent_child_run"]["run_id"]
hc_id = runs["tl_parent_human_child_run"]["run_id"]
pc_id = runs["tl_partial_close_run"]["run_id"]

# (case_label, where_sql, interval_sql, expected_rows, expected_status, min_age_h, max_age_h)
# Protected runs meant to survive BOTH 24h parked-run AND 46h Desktop retention stay at 48h
# (a: open-ended person wait; b2: recently active child; b3: child waiting for person;
# d: recently finished child). Idle-sweep control is aged 30h (strictly between 24h and 46h)
# so retention cannot delete it before the parked-run sweep closes it as run_expired;
# retention has its own control aged 48h (>46h) which must be deleted on both versions.
specs = [
    ("a:tl_question_run:root", f'"CorrelationId" = {q(runs["tl_question_run"]["run_id"])} AND "ParentWorkflowInstanceId" IS NULL', "48 hours", 1, "Running", 47, 49),
    ("b1:tl_parent_under_run:root", f'"CorrelationId" = {q(u_id)} AND "ParentWorkflowInstanceId" IS NULL', "23 hours", 1, "Running", 22, 24),
    ("b1:tl_parent_under_run:children", f'"CorrelationId" = {q(u_id)} AND "ParentWorkflowInstanceId" IS NOT NULL', "23 hours", 2, "Running", 22, 24),
    ("b2:tl_parent_recent_child_run:root", f'"CorrelationId" = {q(rc_id)} AND "ParentWorkflowInstanceId" IS NULL', "48 hours", 1, "Running", 47, 49),
    ("b2:tl_parent_recent_child_run:child0_old", f'"Id" = (SELECT "Id" FROM "Elsa"."WorkflowInstances" WHERE "CorrelationId" = {q(rc_id)} AND "ParentWorkflowInstanceId" IS NOT NULL ORDER BY "Id" LIMIT 1 OFFSET 0)', "48 hours", 1, "Running", 47, 49),
    ("b2:tl_parent_recent_child_run:child1_recent", f'"Id" = (SELECT "Id" FROM "Elsa"."WorkflowInstances" WHERE "CorrelationId" = {q(rc_id)} AND "ParentWorkflowInstanceId" IS NOT NULL ORDER BY "Id" LIMIT 1 OFFSET 1)', "1 hour", 1, "Running", 0, 2),
    ("b3:tl_parent_human_child_run:root", f'"CorrelationId" = {q(hc_id)} AND "ParentWorkflowInstanceId" IS NULL', "48 hours", 1, "Running", 47, 49),
    ("b3:tl_parent_human_child_run:children", f'"CorrelationId" = {q(hc_id)} AND "ParentWorkflowInstanceId" IS NOT NULL', "48 hours", 2, "Running", 47, 49),
    ("c:tl_close_to_limit_run:root", f'"CorrelationId" = {q(runs["tl_close_to_limit_run"]["run_id"])} AND "ParentWorkflowInstanceId" IS NULL', "23 hours", 1, "Running", 22, 24),
    ("d:tl_partial_close_run:root", f'"CorrelationId" = {q(pc_id)} AND "ParentWorkflowInstanceId" IS NULL', "48 hours", 1, "Running", 47, 49),
    ("d:tl_partial_close_run:child_open", f'"CorrelationId" = {q(pc_id)} AND "ParentWorkflowInstanceId" IS NOT NULL AND "Status" = \'Running\'', "48 hours", 1, "Running", 47, 49),
    ("d:tl_partial_close_run:child_finished", f'"CorrelationId" = {q(pc_id)} AND "ParentWorkflowInstanceId" IS NOT NULL AND "Status" = \'Finished\'', "1 hour", 1, "Finished", 0, 2),
    (f"ctrl_idle:{ctrl_key}:root", f'"CorrelationId" = {q(runs[ctrl_key]["run_id"])} AND "ParentWorkflowInstanceId" IS NULL', "30 hours", 1, "Running", 29, 31),
    (f"ctrl_ret:{ret_ctrl_key}:root", f'"CorrelationId" = {q(runs[ret_ctrl_key]["run_id"])} AND "ParentWorkflowInstanceId" IS NULL', "48 hours", 1, "Finished", 47, 49),
]

stmts = ["BEGIN;"]
for label, where_sql, interval_sql, exp_rows, exp_st, min_h, max_h in specs:
    stmts.append(f"""
WITH upd AS (
  UPDATE "Elsa"."WorkflowInstances"
  SET "UpdatedAt" = NOW() - interval '{interval_sql}'
  WHERE {where_sql}
  RETURNING "Status", "SubStatus", EXTRACT(EPOCH FROM (NOW() - "UpdatedAt")) / 3600.0 AS age_h
)
SELECT {q(label)} || '|' || COUNT(*) || '|' || {exp_rows} || '|' ||
       COALESCE(string_agg(DISTINCT "Status", ','), 'NONE') || '|' || {q(exp_st)} || '|' ||
       COALESCE(string_agg(DISTINCT COALESCE("SubStatus", ''), ','), 'NONE') || '|' ||
       CASE WHEN COUNT(*) = {exp_rows}
             AND COUNT(*) FILTER (WHERE "Status" = {q(exp_st)} AND age_h >= {min_h} AND age_h <= {max_h}) = {exp_rows}
            THEN 'OK' ELSE 'FAIL' END
FROM upd;
""")
stmts.append("COMMIT;")
print("\n".join(stmts))
PY
  local lbl got_n exp_n got_st exp_st got_sub verdict age_failed=0
  while IFS='|' read -r lbl got_n exp_n got_st exp_st got_sub verdict; do
    [ -n "$lbl" ] || continue
    if [ "$verdict" != "OK" ]; then
      echo "::error::[age_time_limit_runs] case=${lbl} rows=${got_n} (expected ${exp_n}) status=${got_st} (expected ${exp_st}) sub_status=${got_sub}" >&2
      age_failed=1
      break
    fi
  done < "$tmp_out"
  rm -f "$tmp_out"
  [ "$age_failed" -eq 0 ] || exit 1
}

# Prove BOTH sweeps really ran:
#   - idle-sweep control (30h, between 24h and 46h) closed to Finished with reason run_expired;
#   - Desktop retention control (48h, > 46h) deleted (rows=0);
# and assert all 6 protected runs (a, b1, b2, b3, c, d) stayed Running (reporting rows=0 as deleted).
verify_time_limit_sweep() {
  local phase="$1" ctrl_key="$2" ret_ctrl_key="$3" ctrl_id ret_id ctrl_row ret_row ok=0
  ctrl_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]]["run_id"])' "$RUNS_JSON" "$ctrl_key")"
  ret_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]]["run_id"])' "$RUNS_JSON" "$ret_ctrl_key")"
  for _ in $(seq 1 60); do
    ctrl_row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$ctrl_id" <<'SQL'
SELECT COUNT(*) || '|' || COALESCE(MIN("Status"), 'NONE') || '|' || COALESCE(MIN("SubStatus"), 'NONE')
FROM "Elsa"."WorkflowInstances"
WHERE "CorrelationId" = :'run_id' AND "ParentWorkflowInstanceId" IS NULL;
SQL
)"
    ret_row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$ret_id" <<'SQL'
SELECT COUNT(*) || '|' || COALESCE(MIN("Status"), 'NONE') || '|' || COALESCE(MIN("SubStatus"), 'NONE')
FROM "Elsa"."WorkflowInstances"
WHERE "CorrelationId" = :'run_id' AND "ParentWorkflowInstanceId" IS NULL;
SQL
)"
    if [[ "$ctrl_row" == 1\|Finished\|* && "$ret_row" == 0\|NONE\|NONE ]]; then ok=1; break; fi
    sleep 1
  done
  if [ "$ok" -ne 1 ]; then
    IFS='|' read -r c_rows c_st c_sub <<<"$ctrl_row"
    IFS='|' read -r r_rows r_st r_sub <<<"$ret_row"
    echo "::error::[time-limit:${phase}] sweeps not confirmed within 60s (idle=${ctrl_key}: rows=${c_rows} status=${c_st} sub_status=${c_sub}; retention=${ret_ctrl_key}: rows=${r_rows} status=${r_st} sub_status=${r_sub})" >&2
    exit 1
  fi
  python3 tests/cell-upgrade/driver.py verify-run-expired "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "$ctrl_key"
  local check_key cid row r_cnt r_st r_sub r_fin
  for check_key in tl_question_run tl_parent_under_run tl_parent_recent_child_run tl_parent_human_child_run tl_close_to_limit_run tl_partial_close_run; do
    cid="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]]["run_id"])' "$RUNS_JSON" "$check_key")"
    row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$cid" <<'SQL'
SELECT COUNT(*) || '|' || COALESCE(MIN("Status"), 'NONE') || '|' || COALESCE(MIN("SubStatus"), 'NONE') || '|' || COALESCE(MIN("FinishedAt"::text), 'NULL')
FROM "Elsa"."WorkflowInstances"
WHERE "CorrelationId" = :'run_id' AND "ParentWorkflowInstanceId" IS NULL;
SQL
)"
    IFS='|' read -r r_cnt r_st r_sub r_fin <<<"$row"
    if [ "$r_cnt" = "0" ]; then
      echo "::error::[time-limit:${phase}] protected case=${check_key} was deleted (rows=0)" >&2
      exit 1
    fi
    if [ "$r_cnt" != "1" ] || [ "$r_st" != "Running" ] || [ "$r_fin" != "NULL" ]; then
      echo "::error::[time-limit:${phase}] protected case=${check_key} did not stay Running (rows=${r_cnt} status=${r_st} sub_status=${r_sub})" >&2
      exit 1
    fi
  done
  echo ">>> [time-limit:${phase}] sweeps confirmed (${ctrl_key}=Finished/run_expired, ${ret_ctrl_key}=deleted); all 6 protected runs (a, b1, b2, b3, c, d) stayed Running"
}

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

store_key="$(python3 tests/cell-upgrade/seed.py build-store \
  "$CELL_CONTRACT_RELAY_BIN" \
  tests/cell-contract/flows \
  tests/cell-contract/prompts \
  "$STORE_DIR" \
  "$FLOWS_CHANNEL" \
  28)"
chmod -R a+rX "$STORE_DIR"

docker build -q -t "$OLD_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${ELSA_LIVE_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${ELSA_LIVE_DIR}/apps/tamma-elsa"
if [ "$REHEARSAL_PART" = "studio" ]; then
  # The Studio of the released commit, built as its own workflow does.
  # No new cell starts in this part, so the image to move to only has to be another one.
  docker build -q -t "$STUDIO_IMAGE" -f "${ELSA_LIVE_DIR}/apps/tamma-elsa/src/Tamma.Studio/Dockerfile" "${ELSA_LIVE_DIR}/apps/tamma-elsa/src"
  printf 'FROM %s\nLABEL rehearsal.step=next\n' "$OLD_IMAGE" | docker build -q -t "$NEW_IMAGE" - >/dev/null
else
docker build -q -t "$NEW_IMAGE" \
  --build-arg "BRAIN_FLOWS_TEST_STORE_KEY=${store_key}" \
  -f "${ELSA_NEXT_DIR}/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "${ELSA_NEXT_DIR}/apps/tamma-elsa"
fi
old_img_id="$(docker image inspect --format '{{.Id}}' "$OLD_IMAGE")"
new_img_id="$(docker image inspect --format '{{.Id}}' "$NEW_IMAGE")"
[ "$old_img_id" != "$new_img_id" ] || { echo "::error::OLD_IMAGE and NEW_IMAGE must be distinct builds" >&2; exit 1; }
printf 'FROM %s\nLABEL rehearsal.step=next2\n' "$NEW_IMAGE" | docker build -q -t "$NEW2_IMAGE" - >/dev/null
new2_img_id="$(docker image inspect --format '{{.Id}}' "$NEW2_IMAGE")"
if [ "$new2_img_id" = "$old_img_id" ] || [ "$new2_img_id" = "$new_img_id" ]; then
  echo "::error::NEW2_IMAGE must be distinct from OLD_IMAGE and NEW_IMAGE" >&2
  exit 1
fi

# The gateway image: the binary from above with the user, health check and entrypoint of our own
# Dockerfile, so it starts and is watched as in production. One image per deploy, as every release has its own.
gateway_dir="${WORK_DIR}/gateway-image"
mkdir "$gateway_dir"
install -m 0555 "$TAMMA_BRAIN_SERVER_BIN" "${gateway_dir}/tamma-brain-server"
{
  # shellcheck disable=SC2016
  printf 'FROM ubuntu:24.04\nARG STEP\nLABEL rehearsal.step=$STEP\nCOPY --chown=0:0 --chmod=0555 tamma-brain-server /usr/local/bin/tamma-brain-server\n'
  awk '/^FROM / { on = 0 } /^FROM \$\{RUNTIME_IMAGE\}/ { on = 1 } on && /^(USER|ENV TAMMA_BRAIN_ADDR|HEALTHCHECK|  CMD|ENTRYPOINT)/' Dockerfile
} > "${gateway_dir}/Dockerfile"
for want in USER HEALTHCHECK '  CMD' ENTRYPOINT; do
  grep -q "^${want} " "${gateway_dir}/Dockerfile" || { echo "::error::could not take ${want} of the gateway from the Dockerfile" >&2; exit 1; }
done
# Builds the gateway image of one deploy and names it in .env, as the deploy does with its tag.
next_gateway_image() {
  GATEWAY_STEP=$((${GATEWAY_STEP:-0} + 1))
  docker build -q -t "${PROJ}-gateway:${GATEWAY_STEP}" --build-arg "STEP=${GATEWAY_STEP}" "$gateway_dir" >/dev/null || return 1
  sed -i.bak '/^TAMMA_BRAIN_IMAGE=/d' "${WORK_DIR}/.env" || return 1
  rm -f "${WORK_DIR}/.env.bak"
  echo "TAMMA_BRAIN_IMAGE=${PROJ}-gateway:${GATEWAY_STEP}" >> "${WORK_DIR}/.env"
}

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

# Part "stores" is only about the first deploy, with the engine that is live. The others begin with the one before a move.
START_IMAGE="$OLD_IMAGE"
if [ "$REHEARSAL_PART" = "stores" ]; then START_IMAGE="$NEW_IMAGE"; fi
cat > "${WORK_DIR}/.env" <<ENV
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
TAMMA_ELSA_DESKTOP_IMAGE=${START_IMAGE}
TAMMA_ELSA_SAAS_IMAGE=${START_IMAGE}
STUDIO_DESKTOP_SERVER_URL=http://desktop-cell-1:8080/elsa/api
TAMMA_STUDIO_IMAGE=${STUDIO_IMAGE}
ENV
chmod 600 "${WORK_DIR}/.env"
next_gateway_image || { echo "::error::could not build the gateway image" >&2; exit 1; }

dc up -d --wait --wait-timeout 60 redis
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
  if skipped_lines="$(dc logs --no-color "$cell" 2>/dev/null | grep -E 'Brain flow [^ ]+ .*skipped' | grep -vE 'Brain flow engine28-notes@1\.0\.0 skipped: it needs cell engine 28; this cell runs engine 27' || true)" && [ -n "$skipped_lines" ]; then
    echo "::error::${cell} skipped an unexpected flow of the rehearsal store:" >&2
    echo "$skipped_lines" >&2
    exit 1
  fi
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
store_images() { dc config --format json | jq -r '.services | to_entries[] | select(.key == "redis" or (.key | endswith("-db"))) | .key + " " + .value.image'; }
db_ids() {
  local pool
  for pool in desktop saas; do
    run_rehearsal_psql "elsa-${pool}-db" -A -t -c "SELECT '${pool}', (SELECT system_identifier FROM pg_control_system()),
      (SELECT count(*) FROM information_schema.tables WHERE table_schema NOT IN ('pg_catalog', 'information_schema'))" </dev/null || return 1
  done
}
CELL_ENTRIES=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
# Docker as the deploy calls it, with one compose file; here the project has more.
as_deployed() { (cd "$WORK_DIR" && PATH="${WORK_DIR}/roll-bin:$PATH" "$@" </dev/null); }
prepare_as_deployed() {
  mkdir "${WORK_DIR}/roll-bin"
  {
    printf '#!/usr/bin/env bash\nset -euo pipefail\n'
    # shellcheck disable=SC2016
    printf 'if [ "${1:-}" = compose ] && [ "${2:-}" = -f ]; then shift 3; exec %q compose -p %q -f %q -f %q -f %q "$@"; fi\n' \
      "$(command -v docker)" "$PROJ" "${WORK_DIR}/docker-compose.cells.yml" \
      "${REPO_ROOT}/tests/cell-upgrade/compose.yml" "${REPO_ROOT}/tests/cell-contract/flow-store.yml"
    printf 'exec %q "$@"\n' "$(command -v docker)"
  } > "${WORK_DIR}/roll-bin/docker"
  chmod 700 "${WORK_DIR}/roll-bin/docker"
  # The rollout runs only under the deploy's lock. Here it is a copy that knows the state folder of this rehearsal.
  mkdir "${WORK_DIR}/roll-deploy"
  cp deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/roll-deploy/"
  sed "s|^state_dir=/opt/tamma-brain/upgrade-state\$|state_dir='${STATE_DIR}'|" deploy/hetzner/roll-cells.sh > "${WORK_DIR}/roll-deploy/roll-cells.sh"
  grep -qxF "state_dir='${STATE_DIR}'" "${WORK_DIR}/roll-deploy/roll-cells.sh" || { echo "::error::could not give roll-cells.sh the state folder of this rehearsal" >&2; exit 1; }
  # The deploy's own way to ask each cell, taken from its workflow, and its script that asks again.
  {
    printf 'PROFILES=(--profile shared-stores)\nFLOWS_ON=(desktop saas)\n'
    awk '/^          b64\(\) \{/ { on = 1 } on { sub(/^          /, ""); print } on && /^}$/ { exit }' .github/workflows/deploy-hetzner.yml
  } > "${WORK_DIR}/cell-collect.sh"
  if ! grep -q '^collect_cell() {$' "${WORK_DIR}/cell-collect.sh" || ! bash -n "${WORK_DIR}/cell-collect.sh"; then
    echo "::error::could not take collect_cell from the deploy workflow" >&2; exit 1
  fi
  sed "s|^cd /opt/tamma-brain/deploy$|cd '${WORK_DIR}'|" deploy/hetzner/cell-collect-again.sh > "${WORK_DIR}/cell-collect-again.sh"
  # The deploy asks up to 15 times for the first rows and once for the later ones.
  # shellcheck disable=SC2016
  sed 's|^  collect_cell "\$entry" 1$|  collect_cell "$entry" 15|' "${WORK_DIR}/cell-collect-again.sh" > "${WORK_DIR}/cell-collect-first.sh"
  # shellcheck disable=SC2016
  if ! grep -qF "cd '${WORK_DIR}'" "${WORK_DIR}/cell-collect-again.sh" || \
     ! grep -qF 'collect_cell "$entry" 15' "${WORK_DIR}/cell-collect-first.sh" || \
     ! grep -qF 'collect_cell "$entry" 15' .github/workflows/deploy-hetzner.yml; then
    echo "::error::could not prepare the deploy's check of the cells" >&2; exit 1
  fi
}
# Reads each cell in turn into CELL_STATES: always the container from before. Fails while one isn't running and healthy.
read_cells() {
  local label="$1" idx c cid state healthy=0
  CELL_STATES=""
  for idx in 0 1 2 3; do
    c="${CELL_ENTRIES[$idx]%%=*}"
    cid="$(dc ps -a -q "$c")" || { echo "::error::${label}: could not read ${c}" >&2; exit 1; }
    [ "$cid" = "${MAIN_CIDS[$idx]}" ] || { echo "::error::${label}: ${c} is not the container from before" >&2; exit 1; }
    state="$(docker inspect --format '{{.State.Status}} {{.State.Health.Status}} restarts={{.RestartCount}} started={{.State.StartedAt}}' "$cid")" \
      || { echo "::error::${label}: could not inspect ${c}" >&2; exit 1; }
    [[ "$state" == "running healthy "* ]] || healthy=1
    CELL_STATES+=">>> [stores ${label}] ${c}: ${state}"$'\n'
  done
  return "$healthy"
}
# Is the only thing wrong in this output of the deploy's check, which ended with status $2, that a cell's last read of its
# flows met the change of its database? The cell keeps its flows then and reads again a minute later: the deploy sets that
# (deploy/hetzner/flow-store-env.sh), and so does the rehearsal. The check has to have ended by itself: status 1, a line for
# each cell, and an error for each cell_error in them.
only_a_late_read() {
  local errors entry
  [ "$2" -eq 1 ] || return 1
  for entry in "${CELL_ENTRIES[@]}"; do [ "$(grep -c "^${entry%%=*} cell_id=" "$1")" -eq 1 ] || return 1; done
  errors="$(grep '^::error' "$1")" || return 1
  if grep -qvE '^::error title=Elsa cell health::[a-z0-9-]+: last read of the flow store failed: cell_error\. To go back ' <<<"$errors"; then return 1; fi
  [ "$(grep -c '"last_failure":"cell_error"' "$1")" -eq "$(wc -l <<<"$errors")" ]
}
# Says each cell_error in this output of the deploy's check, also one that is gone at the next look.
say_late_reads() {
  sed -n 's/^::error title=Elsa cell health::/deploy check: /p' "$2"
  echo ">>> [stores $1] a real deploy would be red here, $((SECONDS - STORES_START))s after the stores began to start again: a cell's last read of its flows failed, possibly because its database was just being replaced. A clean read has to follow."
}
# Did the last read of every cell in these rows end after the stores were up again? The cells run on this host and have
# its clock. Whole seconds are compared, so a read that ended in the very second of STORES_AT doesn't count.
read_after_the_stores() {
  jq -Rse --argjson since "$STORES_AT" --argjson cells "${#CELL_ENTRIES[@]}" '
    def body: if . == "-" then {} else @base64d | fromjson end;
    [split("\n")[] | select(. != "") | split("\t") | (.[5] | body | .flows) // (.[6] | body | .flow_store) | .checked_at
      | capture("^(?<s>[0-9-]{10}T[0-9:]{8})([.][0-9]+)?([+]00:00|Z)$") | .s + "Z" | fromdateiso8601]
    | length == $cells and all(.[]; . > $since)' "$1" >/dev/null 2>&1
}
# The deploy's own check of the cells, which also fails a cell whose last read of the flow store failed. That one failure
# makes a real deploy red too; here it is said each time, and a clean read of every cell from after the stores were up
# again has to follow. A cell can notice only after the roll that its database went, so then all four have to get healthy and stay
# as they are for 30s.
all_cells_as_before() {
  local label="$1" before="" since=0 healthy left asked status=0 out="${WORK_DIR}/cell-check.txt" deadline=$((SECONDS + 180))
  as_deployed env CELLS="${CELL_ENTRIES[*]}" bash "${WORK_DIR}/cell-collect-first.sh" > "${WORK_DIR}/cell-rows.tsv" \
    || { echo "::error::${label}: could not ask the cells" >&2; exit 1; }
  PATH="${WORK_DIR}/roll-bin:$PATH" bash deploy/hetzner/cell-health-wait.sh "${WORK_DIR}/cell-rows.tsv" "${WORK_DIR}/cell-collect-again.sh" "${CELL_ENTRIES[@]}" -- \
    env CELLS="${CELL_ENTRIES[*]}" timeout --kill-after=5s 30s bash -s > "$out" 2>&1 || status=$?
  if [ "$status" -eq 0 ]; then
    cat "$out"
    echo ">>> [stores ${label}] the deploy's own checks passed $((SECONDS - STORES_START))s after the stores began to start again"
  elif only_a_late_read "$out" "$status"; then
    grep -v '^::error' "$out" || true
    say_late_reads "$label" "$out"
  else
    cat "$out"; echo "::error::${label}: the deploy's check of the cells failed" >&2; exit 1
  fi
  while :; do
    healthy=0; read_cells "$label" || healthy=1
    left=$((deadline - SECONDS))
    if [ "$left" -le 0 ]; then
      printf '%s' "$CELL_STATES"; cat "$out"
      echo "::error::${label}: the cells did not get healthy and stay so, each with a clean read of its flows from after the stores were up again" >&2; exit 1
    fi
    if [ "$healthy" -ne 0 ]; then before=""
    elif [ "$CELL_STATES" != "$before" ]; then before="$CELL_STATES"; since=$SECONDS
    elif [ $((SECONDS - since)) -ge 30 ]; then
      # A cell that started late has read its flows anew: ask all once more, strictly, and nothing may have changed meanwhile.
      # They get the time that is left. What comes later doesn't count: the next look then ends this.
      asked=0
      as_deployed timeout -k 5 "$left" env CELLS="${CELL_ENTRIES[*]}" bash "${WORK_DIR}/cell-collect-again.sh" > "${WORK_DIR}/cell-rows.tsv" || asked=1
      if [ "$SECONDS" -lt "$deadline" ]; then
        [ "$asked" -eq 0 ] || { echo "::error::${label}: could not ask the cells again" >&2; exit 1; }
        status=0; bash deploy/hetzner/cell-health-check.sh "${CELL_ENTRIES[@]}" < "${WORK_DIR}/cell-rows.tsv" > "$out" 2>&1 || status=$?
        if [ "$status" -eq 0 ]; then
          if read_after_the_stores "${WORK_DIR}/cell-rows.tsv" && [ "$SECONDS" -lt "$deadline" ]; then break; fi
        elif only_a_late_read "$out" "$status"; then say_late_reads "$label" "$out"
        else cat "$out"; echo "::error::${label}: a cell is not all right after all were healthy for 30s" >&2; exit 1
        fi
      fi
    fi
    sleep 2
  done
  printf '%s' "$CELL_STATES"
  cat "$out"
  curl -fsS --max-time 5 "${GATEWAY_URL}/readyz" 2>/dev/null | grep -q '"status":"ready"' \
    || { echo "::error::${label}: the gateway is not ready any more" >&2; exit 1; }
  if ! read_cells "$label" || [ "$CELL_STATES" != "$before" ]; then
    echo "::error::${label}: a cell started again during the last check" >&2; exit 1
  fi
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "::error::${label}: the cells did not get healthy and stay so within three minutes, with the last questions" >&2; exit 1
  fi
  echo ">>> [stores ${label}] healthy together for 30s from second $((since - STORES_START)), all with a clean read from after the stores were up again at second $((SECONDS - STORES_START)) after they began to start"
}
# Our own check before a deploy, on the real containers: it must let the deploy through with every cell. Without its
# database a cell starts again and again and answers for a moment each time, so then it is asked up to ten times, must let
# the deploy through each time, and has to have met a cell without an answer at least once.
preflight() {
  local label="$1" out tries=1
  mkdir -p "${WORK_DIR}/pins-state"
  if [ "$label" = "back without a database" ]; then tries=10; fi
  while :; do
    cp "${WORK_DIR}/.env" "${WORK_DIR}/env.incoming"
    out="$(COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="" SAVED_ELSA_TAG_SAAS="" bash deploy/hetzner/apply-pool-pins.sh \
      "${WORK_DIR}/.env" "${WORK_DIR}/env.incoming" "${WORK_DIR}/pins-state" "${CELL_ENTRIES[*]}" 2>"${WORK_DIR}/preflight.err")" \
      || { cat "${WORK_DIR}/preflight.err" >&2; echo "::error::${label}: the check before a deploy refused it" >&2; exit 1; }
    cat "${WORK_DIR}/preflight.err" >&2
    [ "$out" = "${CELL_ENTRIES[*]}" ] || { echo "::error::${label}: the check before a deploy left out a cell" >&2; exit 1; }
    if [ "$label" != "back without a database" ] || grep -q '^Cell desktop-cell-[12] does not answer; ' "${WORK_DIR}/preflight.err"; then return 0; fi
    tries=$((tries - 1))
    if [ "$tries" -eq 0 ]; then echo "::error::${label}: the check before a deploy never met a cell without an answer" >&2; exit 1; fi
    sleep 2
  done
}
# The case in which the way back is needed: a database that is gone. Ends when each cell of its pool was found without an
# answer once. Not both at the same moment: without its database a cell starts again and again and answers in between.
lose_desktop_db() {
  local c silent=" " deadline=$((SECONDS + 120))
  docker stop -t 30 "$(dc ps -q elsa-desktop-db)" >/dev/null || return 1
  while :; do
    for c in desktop-cell-1 desktop-cell-2; do
      [[ "$silent" != *" $c "* ]] || continue
      dc exec -T "$c" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null >/dev/null 2>&1 || silent+="$c "
    done
    if [[ "$silent" == *" desktop-cell-1 "* && "$silent" == *" desktop-cell-2 "* ]]; then break; fi
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 2
  done
  echo ">>> [stores] the desktop database is stopped, and each of its cells was found without an answer"
}
# Marks in part "stores": a row in each database and a key in Redis have to be there after each deploy.
marks() {
  local pool
  for pool in desktop saas; do
    run_rehearsal_psql "elsa-${pool}-db" -A -t -c "SELECT '${pool}', mark FROM rehearsal_mark" </dev/null || return 1
  done
  # shellcheck disable=SC2016
  dc exec -T redis sh -c 'REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli GET rehearsal:mark' </dev/null || return 1
}
set_marks() {
  local pool
  for pool in desktop saas; do
    run_rehearsal_psql "elsa-${pool}-db" -c "CREATE TABLE rehearsal_mark (mark text); INSERT INTO rehearsal_mark VALUES ('kept')" </dev/null || return 1
  done
  # shellcheck disable=SC2016
  dc exec -T redis sh -c 'REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli SET rehearsal:mark kept' </dev/null >/dev/null || return 1
  [ "$(marks)" = $'desktop|kept\nsaas|kept\nkept' ]
}
store_containers() {
  local c id
  for c in redis elsa-desktop-db elsa-saas-db; do
    id="$(dc ps -a -q "$c")" || return 1
    [[ "$id" =~ ^[0-9a-f]+$ ]] || return 1
    echo "$c $id"
  done
}
# The deploy's own steps, in its order and with its limits, when the compose file names another
# image of a database or of Redis: pull, stores and the release's new gateway side by side, then
# roll-cells.sh, the gateway again, its /readyz and every cell. A cell ends when its database goes and Docker starts it again: its
# container has to stay the same, not its start time.
deploy_changed_stores() {
  local label="$1" ready=0 gateway_before gateway_after stores_before stores_after wanted c
  local compose=(docker compose -f docker-compose.cells.yml --profile shared-stores)
  gateway_before="$(dc ps -a -q gateway)"
  next_gateway_image || { echo "::error::could not build the gateway image: ${label}" >&2; exit 1; }
  preflight "$label"
  as_deployed timeout -k 10 600 "${compose[@]}" pull -q redis elsa-desktop-db elsa-saas-db
  stores_before="$(store_containers)" || { echo "::error::${label}: could not read the stores' containers" >&2; exit 1; }
  wanted="$(store_images)"
  if [ -z "$wanted" ] || [ "$(wc -l <<<"$wanted")" -ne 3 ]; then echo "::error::${label}: could not read the stores' images" >&2; exit 1; fi
  STORES_START=$SECONDS
  as_deployed timeout -k 10 600 "${compose[@]}" up --pull never -d --wait --wait-timeout 60 redis elsa-desktop-db elsa-saas-db gateway >/dev/null
  STORES_AT="$(date +%s)" # until here a cell can have read its flows from the database before
  gateway_after="$(dc ps -a -q gateway)"
  if [ -z "$gateway_before" ] || [ -z "$gateway_after" ] || [ "$gateway_after" = "$gateway_before" ]; then
    echo "::error::the gateway was not replaced together with the stores: ${label}" >&2; exit 1
  fi
  stores_after="$(store_containers)" || { echo "::error::${label}: could not read the stores' containers" >&2; exit 1; }
  for c in $(diff <(echo "$STORES_NOW") <(echo "$wanted") | sed -n 's/^> \([^ ]*\) .*/\1/p'); do
    if [ "$(grep "^$c " <<<"$stores_after")" = "$(grep "^$c " <<<"$stores_before")" ]; then
      echo "::error::${label}: ${c} has another image now, but is the container from before" >&2; exit 1
    fi
    echo ">>> [stores ${label}] ${c}: a new container"
  done
  STORES_NOW="$wanted"
  echo ">>> [stores ${label}] the deploy's first wait is over after $((SECONDS - STORES_START))s, $(docker inspect --format 'gateway restarts={{.RestartCount}}' "$gateway_after")"
  ( exec 9>"${STATE_DIR}/deploy.lock"; flock -n 9 || { echo "::error::the deploy lock is taken" >&2; exit 1; }
    as_deployed env CELL_FLOWS_ON="desktop saas" CELL_ROLL_BUDGET=900 \
      bash "${WORK_DIR}/roll-deploy/roll-cells.sh" docker-compose.cells.yml --profile shared-stores -- "${CELL_ENTRIES[@]}" ) \
    2>&1 | tee "${WORK_DIR}/roll.log" \
    || { echo "::error::roll-cells.sh did not get every cell healthy after the stores started again: ${label}" >&2; exit 1; }
  as_deployed timeout -k 10 600 "${compose[@]}" up --pull never -d --remove-orphans --wait --wait-timeout 60 gateway >/dev/null
  for _ in $(seq 1 30); do
    if curl -fsS --max-time 2 "${GATEWAY_URL}/readyz" 2>/dev/null | grep -q '"status":"ready"'; then ready=1; break; fi
    sleep 2
  done
  [ "$ready" -eq 1 ] || { echo "::error::gateway did not become ready after the stores started again: ${label}" >&2; exit 1; }
  all_cells_as_before "$label"
  # Only now: reading the logs takes time that a real deploy doesn't give the cells.
  if grep -q 'starting it again once' "${WORK_DIR}/roll.log"; then say_cells; fi
  # The same databases on their volumes, not new, empty ones.
  [ "$(db_ids)" = "$MAIN_DBS" ] || { echo "::error::a database is not the one from before the deploy: ${label}" >&2; exit 1; }
  if [ "$REHEARSAL_PART" = "stores" ]; then
    [ "$(marks)" = "$MAIN_MARKS" ] || { echo "::error::${label}: a mark set before the deploy is gone" >&2; exit 1; }
  fi
}
MAIN_STORES="$(store_images)"
STORES_NOW="$MAIN_STORES"
MAIN_MARKS=""
if [ "$REHEARSAL_PART" = "stores" ]; then
  set_marks || { echo "::error::could not set the marks before the first deploy" >&2; exit 1; }
  MAIN_MARKS="$(marks)"
fi
MAIN_DBS="$(db_ids)"
cp "${WORK_DIR}/docker-compose.cells.yml" "${WORK_DIR}/main.cells.yml"
cp deploy/docker-compose.cells.yml "${WORK_DIR}/docker-compose.cells.yml"
NEW_STORES="$(store_images)"
if [ -z "$MAIN_STORES" ] || [ -z "$NEW_STORES" ] || [ -z "$MAIN_DBS" ]; then
  echo "::error::could not read the stores before the first deploy" >&2; exit 1
fi
if [ "$NEW_STORES" = "$MAIN_STORES" ]; then
  STORES_CHANGE=0
  for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    dc up -d -t 60 --wait --wait-timeout 180 "$c" </dev/null >/dev/null
  done
else
  # This branch names another image of a database or of Redis, so the deploy starts that
  # store again, and its cells may start again, too.
  STORES_CHANGE=1
  echo ">>> [stores] this branch changes: $(diff <(echo "$MAIN_STORES") <(echo "$NEW_STORES") | sed -n 's/^> //p' | tr '\n' ' ')"
  prepare_as_deployed
  deploy_changed_stores "there"
  if [ "$REHEARSAL_PART" = "stores" ] || [ "$REHEARSAL_PART" = "all" ]; then
    # The way back is the same deploy with the compose file from before. Then there again, for the rest.
    cp "${WORK_DIR}/main.cells.yml" "${WORK_DIR}/docker-compose.cells.yml"
    [ "$(store_images)" = "$MAIN_STORES" ] || { echo "::error::the way back does not name the images from before" >&2; exit 1; }
    deploy_changed_stores "back"
    cp deploy/docker-compose.cells.yml "${WORK_DIR}/docker-compose.cells.yml"
    deploy_changed_stores "there again"
    # And the way back when it is really needed: a database is gone, and its cells don't answer.
    lose_desktop_db || { echo "::error::could not take the desktop database away" >&2; exit 1; }
    cp "${WORK_DIR}/main.cells.yml" "${WORK_DIR}/docker-compose.cells.yml"
    deploy_changed_stores "back without a database"
    cp deploy/docker-compose.cells.yml "${WORK_DIR}/docker-compose.cells.yml"
    deploy_changed_stores "there at the end"
  fi
fi
idx=0
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  cid_after="$(dc ps -q "$c" | head -n1)"
  st_after="$(docker inspect --format '{{.State.StartedAt}}' "$cid_after")"
  if [ "$cid_after" != "${MAIN_CIDS[$idx]}" ] || { [ "$STORES_CHANGE" -eq 0 ] && [ "$st_after" != "${MAIN_STARTS[$idx]}" ]; }; then
    echo "::error::first normal deploy with new compose file recreated/restarted ${c}!" >&2; exit 1
  fi
  idx=$((idx + 1))
done
if [ "$REHEARSAL_PART" = "stores" ]; then
  echo "=== SECTION PASSED: first deploy with this branch's compose file on ${NEW_TAG} ==="
  exit 0
fi

check_resume_env() {
  local svc="$1" want="$2" cid got
  cid="$(dc ps -q "$svc" | head -n1)"
  got="$(docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$cid" | sed -n 's/^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=//p')"
  [ "$got" = "$want" ] || { echo "::error::${svc}: TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=${got:-unset}, want ${want:-unset}" >&2; exit 1; }
}
# Check the distributed lock pool size in use for each cell (expected 50 on both 7b9904a and
# engine 29). Inspects ONLY the lock-pool settings in container env & appsettings plus any
# startup log line; prints no other setting so public logs stay clean.
check_lock_pool_size() {
  local phase="$1"; shift
  local c cid env_raw cfg_raw log_raw res
  for c in "$@"; do
    cid="$(dc ps -q "$c" | head -n1)"
    [ -n "$cid" ] || { echo "::error::[lock-pool] phase=${phase} cell=${c}: container not running" >&2; exit 1; }
    env_raw="$(docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$cid" \
      | grep -E '^(Elsa__DistributedLocking__MaxPoolSize|Elsa:DistributedLocking:MaxPoolSize|TAMMA_LOCK_MAX_POOL_SIZE)=' || true)"
    cfg_raw="$(
      {
        docker cp "${cid}:/app/appsettings.json" - 2>/dev/null | tar -xOf - appsettings.json 2>/dev/null || true
        printf '\n===SPLIT===\n'
        docker cp "${cid}:/app/appsettings.Production.json" - 2>/dev/null | tar -xOf - appsettings.Production.json 2>/dev/null || true
      } | python3 -c '
import json, sys
parts = sys.stdin.read().split("\n===SPLIT===\n")
found = {}
for idx, raw in enumerate(parts):
    raw = raw.strip()
    if not raw:
        continue
    try:
        doc = json.loads(raw)
    except Exception:
        continue
    if not isinstance(doc, dict):
        continue
    val = doc.get("Elsa", {}).get("DistributedLocking", {}).get("MaxPoolSize") if isinstance(doc.get("Elsa"), dict) and isinstance(doc.get("Elsa", {}).get("DistributedLocking"), dict) else None
    if val is not None:
        found["Elsa:DistributedLocking:MaxPoolSize"] = str(val)
    if "TAMMA_LOCK_MAX_POOL_SIZE" in doc and doc["TAMMA_LOCK_MAX_POOL_SIZE"] is not None:
        found["TAMMA_LOCK_MAX_POOL_SIZE"] = str(doc["TAMMA_LOCK_MAX_POOL_SIZE"])
for k, v in sorted(found.items()):
    print(f"{k}={v}")
'
    )"
    log_raw="$(dc logs --no-color "$c" 2>/dev/null | python3 -c '
import re, sys
pat = re.compile(r"(?:distributed\s+lock\s+pool|lock\s+pool\s+size|MaxPoolSize)[^0-9]{0,24}([0-9]{1,6})", re.I)
got = ""
for line in sys.stdin:
    m = pat.search(line)
    if m:
        got = m.group(1)
print(got)
')"
    res="$(python3 - "$phase" "$c" "$env_raw" "$cfg_raw" "$log_raw" <<'PY'
import sys
phase, cell, env_raw, cfg_raw, log_raw = sys.argv[1:6]
env_map = {}
for line in env_raw.splitlines():
    if "=" in line:
        k, v = line.split("=", 1)
        env_map[k] = v
cfg_map = {}
for line in cfg_raw.splitlines():
    if "=" in line:
        k, v = line.split("=", 1)
        cfg_map[k] = v
elsa_val = (
    env_map.get("Elsa__DistributedLocking__MaxPoolSize")
    or env_map.get("Elsa:DistributedLocking:MaxPoolSize")
    or cfg_map.get("Elsa:DistributedLocking:MaxPoolSize")
)
tamma_val = env_map.get("TAMMA_LOCK_MAX_POOL_SIZE") or cfg_map.get("TAMMA_LOCK_MAX_POOL_SIZE")
raw = elsa_val or tamma_val
if raw is not None and raw.isdigit() and int(raw) > 0:
    eff = int(raw)
    src = "override"
else:
    eff = 50
    src = "default"
env_state = "none" if not env_map else ",".join(sorted(env_map.keys()))
cfg_state = "none" if not cfg_map else ",".join(sorted(cfg_map.keys()))
log_val = log_raw.strip() or "none"
print(f">>> [lock-pool] phase={phase} cell={cell} max_pool_size={eff} source={src} env_override={env_state} appsettings_override={cfg_state} log_reported={log_val}")
if eff != 50:
    sys.exit(2)
if log_val != "none" and int(log_val) != 50:
    sys.exit(3)
PY
)" || { echo "::error::[lock-pool] phase=${phase} cell=${c}: lock pool size check failed (expected 50)" >&2; exit 1; }
    echo "$res"
  done
}
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do check_resume_env "$c" ""; done
check_lock_pool_size before desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2
# Proof on real Elsa DB: print KeyValuePairs column names and whether flow-index row exists (no values).
kv_cols="$(run_rehearsal_psql elsa-desktop-db -t -A \
  -c "SELECT string_agg(column_name, ',' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_schema='Elsa' AND table_name='KeyValuePairs';")"
kv_has="$(run_rehearsal_psql elsa-desktop-db -t -A \
  -c "SELECT CASE WHEN EXISTS (SELECT 1 FROM \"Elsa\".\"KeyValuePairs\" WHERE \"Id\" IN ('tamma:brain-flows:${FLOWS_CHANNEL}:index', 'tamma:brain-flows:test-store:${FLOWS_CHANNEL}:index')) THEN 'yes' ELSE 'no' END;")"
echo ">>> [proof] Elsa.KeyValuePairs columns=${kv_cols} flow_index_row=${kv_has}"
[ "$kv_has" = "yes" ] || { echo "::error::flow index row missing in Elsa.KeyValuePairs" >&2; exit 1; }
section_done "1. booted on main compose, applied new compose: all 4 container IDs unchanged, switch unset"

if [[ ! "$REHEARSAL_PART" =~ ^(studio|again|silent|by_hand)$ ]]; then
# 2. Seed Desktop runs (step, question, an interrupted resume, fan-out issue cycle,
#    nested sub-flow, read-notes, cancel parent/wide, time-limit parity, plus restore set) & SaaS live probe.
python3 tests/cell-upgrade/driver.py seed       "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
# Time-limit parity pre-move check on 7b9904a: age UpdatedAt while desktop cells are stopped,
# mark case (e) middle subtask finished normally while grandchild stays live, restart 7b9904a
# so its startup sweep runs, verify control closes and all 6 protected runs stay Running.
dc stop -t 30 desktop-cell-1 desktop-cell-2 >/dev/null
# Case (e): mark tree-mid Finished consistently in BOTH DB columns and serialized Data
# (with 0 bookmarks) while tree-root and contract-part stay Running, reading back both halves.
python3 tests/cell-upgrade/seed.py mark-3level-mid-finished "$PROJ" "$WORK_DIR" "$REPO_ROOT" "$RUNS_JSON"
age_time_limit_runs tl_control_pre_run tl_ret_control_pre_run
dc up -d --wait --wait-timeout 180 desktop-cell-1 desktop-cell-2 >/dev/null
verify_time_limit_sweep "pre-move-7b9904a" tl_control_pre_run tl_ret_control_pre_run
python3 tests/cell-upgrade/seed.py   seed-runs  "$PROJ" "$WORK_DIR" "$REPO_ROOT" "$RUNS_JSON" "$SEED_STATE_JSON"
sample_db_conns desktop "on-7b9904a"
sample_db_conns saas    "on-7b9904a"
# An interrupted resume: delete its bookmark row from Elsa.Bookmarks while WorkflowInstances stays Suspended.
resume_run_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["interrupted_resume_run"]["run_id"])' "$RUNS_JSON")"
deleted_bm="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$resume_run_id" <<'SQL' | wc -l | tr -d ' '
DELETE FROM "Elsa"."Bookmarks" b
USING "Elsa"."WorkflowInstances" w
WHERE b."WorkflowInstanceId" = w."Id"
  AND w."CorrelationId" = :'run_id'
  AND w."ParentWorkflowInstanceId" IS NULL
RETURNING b."Id";
SQL
)"
[ "$deleted_bm" -ge 1 ] || { echo "::error::failed to delete bookmark row for interrupted_resume_run" >&2; exit 1; }
finished_run_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["finished_run"]["run_id"])' "$RUNS_JSON")"
pre_fin_row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$finished_run_id" <<'SQL'
SELECT COUNT(*) || '|' || COALESCE(MIN("Id"), '') || '|' || COALESCE(MIN("Status"), '') || '|' || COALESCE(MIN("FinishedAt"::text), '')
FROM "Elsa"."WorkflowInstances" WHERE "CorrelationId" = :'run_id' AND "ParentWorkflowInstanceId" IS NULL;
SQL
)"
[[ "$pre_fin_row" == 1\|*\|Finished\|* ]] \
  || { echo "::error::pre-move finished_run DB check failed (unexpected count or status)" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py verify-before-move "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas         "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "2. seeded desktop runs (incl. interrupted resume, fanout cycle, nested sub-flow), verified baseline responses & SaaS probe"
fi

# Stage a rehearsal copy of the move scripts alongside a rehearsal paused-runs.sh that lists
# the rehearsal tags (OLD_TAG=27, NEW_TAG=29, NEW2_TAG=29) with no production off-switches.
MOVE_SCRIPTS_DIR="${WORK_DIR}/move-scripts"
mkdir -p "$MOVE_SCRIPTS_DIR"
cp deploy/hetzner/invoke-pool-move.sh deploy/hetzner/upgrade-cell-pool.sh \
  deploy/hetzner/run-pool-move-remote.sh deploy/hetzner/stuck-runs.sh \
  deploy/hetzner/unexpected-runs.sh deploy/hetzner/paused-runs.sh "$MOVE_SCRIPTS_DIR/"
python3 - "${MOVE_SCRIPTS_DIR}/paused-runs.sh" "${OLD_TAG#sha-}" "${NEW_TAG#sha-}" "${NEW2_TAG#sha-}" <<'PY'
from pathlib import Path
import sys
p, old_s, new_s, new2_s = Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
txt = p.read_text(encoding="utf-8")
add = []
for sha, eng in ((old_s, 27), (new_s, 29), (new2_s, 29)):
    if f"  {sha}) " not in txt:
        add.append(f"  {sha}) echo {eng} ;;")
if add:
    txt = txt.replace("  esac\n}", "\n".join(add) + "\n  esac\n}", 1)
    p.write_text(txt, encoding="utf-8")
PY

# Run the REAL workflow wrapper (staged invoke-pool-move.sh -> ssh/scp stand-in ->
# run-pool-move-remote.sh -> upgrade-cell-pool.sh).
run_wrapper() {
  local op_id="$1" action="$2" tag="$3" accept="$4"; shift 4
  local pool="${MOVE_POOL:-desktop}"
  # The output is also kept in a file, so a failed drill shows what the move itself said.
  env \
    ADMIN_TOKEN="$ADMIN_TOK" \
    RUN_ATTEMPT="${RUN_ATTEMPT:-1}" \
    RESTORE_MOVE_ID="${RESTORE_MOVE_ID:-}" \
    SSH_BIN="${BIN_DIR}/ssh" \
    SCP_BIN="${BIN_DIR}/scp" \
    REMOTE_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_STATE_DIR="$STATE_DIR" \
    TAMMA_ELSA_IMAGE_REPO="$IMAGE_REPO" \
    SKIP_DOCKER_PULL=1 \
    CLOSED_WARN_SECONDS=90 \
    TEST_ALLOW_OPEN_RUNS=1 \
    GATEWAY_URL="$GATEWAY_URL" \
    COMPOSE_PROJECT="$PROJ" \
    EXTRA_COMPOSE_FILES="$EXTRA_FILES" \
    STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
    MIN_FREE_MIB=1 \
    DRAIN_WAIT="${DRAIN_WAIT:-10}" \
    WAIT_TIMEOUT=180 \
    "$@" \
    bash "${MOVE_SCRIPTS_DIR}/invoke-pool-move.sh" \
      "$op_id" "$action" "$pool" "$tag" "$accept" "rehearsal@local" 22 "$SSH_DIR" \
    2>&1 | tee "${WORK_DIR}/last-move-output.log"
}

# Launch wrapper in its own process group (setsid), wait for exact kill point,
# prove flock blocks a concurrent start, kill the WHOLE process group (-PGID),
# verify NO process in that group remains AND flock is released, and check SaaS.
kill_pg_at() {
  local point="$1" op_id="$2" action="$3" tag="$4"; shift 4
  local pool="${MOVE_POOL:-desktop}"
  local marker="${WORK_DIR}/kill-marker-${point}"
  local allowed_kind="" lock_deadline_s=0
  case "$point" in
    during_stop) allowed_kind="stop"; lock_deadline_s=$(( ${STOP_TIMEOUT:-60} + 60 + 10 )) ;;
    during_load) allowed_kind="load"; lock_deadline_s=$(( ${DUMP_TIMEOUT:-300} + 30 + 10 )) ;;
  esac
  local hold_started="${WORK_DIR}/hold-started-${point}"
  local hold_release="${WORK_DIR}/hold-release-${point}"
  local run_path="$PATH"
  rm -f "$marker" "$hold_started" "$hold_release"
  if [ -n "$allowed_kind" ]; then run_path="${BARRIER_BIN}:${PATH}"; fi
  setsid env \
    PATH="$run_path" \
    REHEARSAL_HOLD_KIND="$allowed_kind" \
    REHEARSAL_HOLD_STARTED="$hold_started" \
    REHEARSAL_HOLD_RELEASE="$hold_release" \
    ADMIN_TOKEN="$ADMIN_TOK" \
    RUN_ATTEMPT="${RUN_ATTEMPT:-1}" \
    RESTORE_MOVE_ID="${RESTORE_MOVE_ID:-}" \
    SSH_BIN="${BIN_DIR}/ssh" \
    SCP_BIN="${BIN_DIR}/scp" \
    REMOTE_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_STATE_DIR="$STATE_DIR" \
    TAMMA_ELSA_IMAGE_REPO="$IMAGE_REPO" \
    ALLOW_UNLISTED_TARGET_ENGINE="${ALLOW_UNLISTED_TARGET_ENGINE:-1}" \
    SKIP_DOCKER_PULL=1 \
    CLOSED_WARN_SECONDS=90 \
    TEST_ALLOW_OPEN_RUNS=1 \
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
    bash "${MOVE_SCRIPTS_DIR}/invoke-pool-move.sh" \
      "$op_id" "$action" "$pool" "$tag" 0 "rehearsal@local" 22 "$SSH_DIR" \
      > "${WORK_DIR}/bg-${point}.log" 2>&1 &
  local pgid=$!
  HELD_PGID="$pgid"

  local reached=0
  for _ in $(seq 1 600); do
    if [ -f "$marker" ] && { [ -z "$allowed_kind" ] || [ -f "$hold_started" ]; }; then reached=1; break; fi
    kill -0 "$pgid" 2>/dev/null || break
    sleep 0.2
  done
  if [ "$reached" -ne 1 ]; then
    : > "$hold_release"
    kill -9 -- "-${pgid}" 2>/dev/null || true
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
    : > "$hold_release"
    kill -9 -- "-${pgid}" 2>/dev/null || true
    echo "::error::deploy.lock was NOT held at kill point '${point}'" >&2
    exit 1
  fi
  if [ "$point" = "after_stop" ]; then
    # Another move, with an id of its own, while this one still runs.
    local lock_rc=0 dc_before dc_after second_id="${op_id}-second"
    snapshot_pool_state "$pool" "${WORK_DIR}/second-move.before"
    dc_before="$(sha256sum "${WORK_DIR}/docker-compose.cells.yml" | cut -d' ' -f1)"
    RUN_ATTEMPT=1 run_wrapper "$second_id" "$action" "$tag" 0 >"${WORK_DIR}/second-move.log" 2>&1 || lock_rc=$?
    { [ "$lock_rc" -ne 0 ] && grep -q '^::error title=Deploy locked::' "${WORK_DIR}/second-move.log"; } || { kill -9 -- "-${pgid}" 2>/dev/null || true; echo "::error::deploy.lock allowed 2nd move" >&2; exit 1; }
    dc_after="$(sha256sum "${WORK_DIR}/docker-compose.cells.yml" | cut -d' ' -f1)"
    if [ "$dc_before" != "$dc_after" ] || [ -d "${WORK_DIR}/.stage-${second_id}-1" ]; then
      kill -9 -- "-${pgid}" 2>/dev/null || true
      echo "::error::rejected 2nd move modified shared files or left staging dir" >&2
      exit 1
    fi
    snapshot_pool_state "$pool" "${WORK_DIR}/second-move.after"
    if ! diff -u "${WORK_DIR}/second-move.before" "${WORK_DIR}/second-move.after" >&2; then
      kill -9 -- "-${pgid}" 2>/dev/null || true
      echo "::error::rejected 2nd move changed the state of ${pool}" >&2
      exit 1
    fi
    echo ">>> [refusal-unchanged] second move ${second_id} while ${op_id} runs: refused, ${pool} as it was"

    # Point 8: normal deploy's lock step while a move holds deploy.lock must stop cleanly
    # with the exact message and leave .env untouched!
    local env_before env_after nd_rc=0 nd_out=""
    env_before="$(sha256sum "${WORK_DIR}/.env" | cut -d' ' -f1)"
    cp "${WORK_DIR}/.env" "${WORK_DIR}/incoming-lock-test.env"
    sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=tamma-elsa:sha-stale00|" "${WORK_DIR}/incoming-lock-test.env"
    nd_out="$(bash -euo pipefail -c '
      exec 9>"$1/deploy.lock"
      if ! flock -n 9; then
        echo "::error title=Deploy locked::Another deploy, backup, or cell move is still running after waiting up to 15 minutes; start this deploy again afterwards." >&2
        exit 1
      fi
      mv "$2/incoming-lock-test.env" "$2/.env"
    ' _ "$STATE_DIR" "$WORK_DIR" 2>&1)" || nd_rc=$?
    env_after="$(sha256sum "${WORK_DIR}/.env" | cut -d' ' -f1)"
    if [ "$nd_rc" -eq 0 ] || ! grep -q "Another deploy, backup, or cell move is still running" <<<"$nd_out" || [ "$env_before" != "$env_after" ]; then
      kill -9 -- "-${pgid}" 2>/dev/null || true
      echo "::error::normal deploy lock check failed while move held deploy.lock" >&2; exit 1
    fi
    rm -f "${WORK_DIR}/incoming-lock-test.env"
  fi

  # Kill the WHOLE process group and verify every process AND the lock are gone.
  kill -9 -- "-${pgid}" 2>/dev/null || true
  HELD_PGID=""
  wait "$pgid" 2>/dev/null || true

  local alive=1
  for _ in $(seq 1 50); do
    if ! ps -o pgid= -e 2>/dev/null | awk -v g="$pgid" '$1 == g { found=1 } END { exit !found }'; then
      alive=0; break
    fi
    sleep 0.2
  done
  [ "$alive" -eq 0 ] || { echo "::error::process group ${pgid} still has live processes after kill at '${point}'" >&2; exit 1; }

  # Verify deploy.lock release. At kill points where a bounded command runs under GNU timeout
  # with FD 9 kept on purpose (during_stop: compose stop; during_load: pg_restore), the barrier
  # shim holds that surviving command until BOTH exact Deploy locked refusals are observed;
  # if deploy.lock is NOT held at first look, FAIL immediately instead of skipping probes.
  if [ -n "$allowed_kind" ]; then
    if flock -n "${STATE_DIR}/deploy.lock" true 2>/dev/null; then
      : > "$hold_release"
      echo "::error::deploy.lock was NOT held by surviving ${allowed_kind} at first look after killing process group at '${point}'" >&2
      exit 1
    fi
    local holders_out="" holders_rc=0
    holders_out="$(python3 - "${STATE_DIR}/deploy.lock" "$allowed_kind" <<'PY'
import os, sys
lock_path = os.path.realpath(sys.argv[1])
allowed = sys.argv[2]
lock_st = os.stat(lock_path)
my_pid = os.getpid()
holders = []
if os.path.isdir("/proc"):
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        pid = int(name)
        if pid == my_pid:
            continue
        fd_dir = f"/proc/{pid}/fd"
        try:
            fds = os.listdir(fd_dir)
        except OSError:
            continue
        holds = False
        for fd in fds:
            try:
                st = os.stat(f"{fd_dir}/{fd}")
                if st.st_ino == lock_st.st_ino and st.st_dev == lock_st.st_dev:
                    holds = True
                    break
            except OSError:
                continue
        if holds:
            try:
                cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\x00", b" ").decode("utf-8", "replace").strip()
            except OSError:
                cmd = "<exited>"
            holders.append((pid, cmd))
if not holders:
    print("holders=none")
    sys.exit(2)
bad = []
for pid, cmd in holders:
    ok = False
    if allowed == "stop":
        ok = ("timeout" in cmd and "stop" in cmd) or ("docker" in cmd and "stop" in cmd)
    elif allowed == "load":
        ok = ("timeout" in cmd and "pg_restore" in cmd and "-d elsa" in cmd) or ("docker" in cmd and "pg_restore" in cmd and "-d elsa" in cmd)
    if not ok:
        bad.append(f"{pid}:{cmd}")
    print(f"holder pid={pid} cmd={cmd}")
if bad:
    print("unexpected=" + "; ".join(bad))
    sys.exit(2)
PY
)" || holders_rc=$?
    if [ "$holders_rc" -ne 0 ]; then
      : > "$hold_release"
      echo "::error::deploy.lock held by unexpected or missing holder after killing process group at '${point}': ${holders_out}" >&2
      exit 1
    fi
    # While the barrier holds the surviving bounded command under deploy.lock, invoke
    # upgrade-cell-pool.sh directly with valid tag and valid move_id and require Deploy locked.
    local probe_move_id probe_tag c_upg_log c_rest_log c_upg_pid c_rest_pid c_upg_rc=0 c_rest_rc=0
    probe_move_id="$(grep -m1 '^MOVE_ID=' "${STATE_DIR}/move-${pool}.env" 2>/dev/null | cut -d= -f2- | tr -d "'" || true)"
    [ -n "$probe_move_id" ] || probe_move_id="$op_id"
    probe_tag="${tag:-$NEW_TAG}"
    c_upg_log="${WORK_DIR}/probe-upg-${point}.log"
    c_rest_log="${WORK_DIR}/probe-rest-${point}.log"
    ( printf '%s' "$ADMIN_TOK" | env \
        OP_ID="$op_id" RUN_ATTEMPT=2 TARGET_IMAGE="${IMAGE_REPO}:${probe_tag}" \
        GATEWAY_URL="$GATEWAY_URL" STATE_DIR="$STATE_DIR" COMPOSE_PROJECT="$PROJ" \
        EXTRA_COMPOSE_FILES="$EXTRA_FILES" STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
        bash "${MOVE_SCRIPTS_DIR}/upgrade-cell-pool.sh" upgrade \
          "${WORK_DIR}/docker-compose.cells.yml" --profile shared-stores -- "$pool" \
        >"$c_upg_log" 2>&1 ) &
    c_upg_pid=$!
    ( printf '%s' "$ADMIN_TOK" | env \
        OP_ID="${op_id}-lock-rest" RUN_ATTEMPT=1 RESTORE_MOVE_ID="$probe_move_id" \
        GATEWAY_URL="$GATEWAY_URL" STATE_DIR="$STATE_DIR" COMPOSE_PROJECT="$PROJ" \
        EXTRA_COMPOSE_FILES="$EXTRA_FILES" STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" \
        bash "${MOVE_SCRIPTS_DIR}/upgrade-cell-pool.sh" restore \
          "${WORK_DIR}/docker-compose.cells.yml" --profile shared-stores -- "$pool" \
        >"$c_rest_log" 2>&1 ) &
    c_rest_pid=$!
    wait "$c_upg_pid" || c_upg_rc=$?
    wait "$c_rest_pid" || c_rest_rc=$?
    : > "$hold_release"
    if [ "$c_upg_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' "$c_upg_log"; then
      echo "::error::concurrent upgrade probe did not fail with Deploy locked while surviving ${allowed_kind} held deploy.lock at '${point}' (rc=${c_upg_rc})" >&2
      tail -n 15 "$c_upg_log" >&2 || true
      exit 1
    fi
    if [ "$c_rest_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' "$c_rest_log"; then
      echo "::error::concurrent restore probe did not fail with Deploy locked while surviving ${allowed_kind} held deploy.lock at '${point}' (rc=${c_rest_rc})" >&2
      tail -n 15 "$c_rest_log" >&2 || true
      exit 1
    fi
    rm -f "$c_upg_log" "$c_rest_log"
    local lock_t0=$SECONDS lock_freed=0
    while [ $((SECONDS - lock_t0)) -le "$lock_deadline_s" ]; do
      if flock -n "${STATE_DIR}/deploy.lock" true 2>/dev/null; then
        lock_freed=1; break
      fi
      sleep 0.2
    done
    if [ "$lock_freed" -ne 1 ]; then
      echo "::error::deploy.lock remained held past ${lock_deadline_s}s limit at '${point}' (${holders_out})" >&2
      exit 1
    fi
    echo ">>> [kill_pg_at:${point}] surviving bounded ${allowed_kind} held deploy.lock behind barrier, refused concurrent upgrade/restore, released in $((SECONDS - lock_t0))s (limit ${lock_deadline_s}s)"
  elif ! flock -n "${STATE_DIR}/deploy.lock" true 2>/dev/null; then
    echo "::error::deploy.lock remained held after killing process group at '${point}'" >&2
    exit 1
  fi
  if [ "$pool" = "desktop" ]; then
    python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  fi
}

# A failure while the pool is closed and no new cell has started: the script opens it again itself
# on its previous image, proven by container image ID.
assert_went_back() {
  local what="$1" out="$2" want_img_id="$3" c cid got_img
  if ! grep -q "Pool 'desktop' is OPEN again on its old image; nothing was changed" <<<"$out" || [ -f "${STATE_DIR}/move-desktop.env" ]; then
    echo "::error::${what}: the pool was not opened again" >&2; exit 1
  fi
  for c in desktop-cell-1 desktop-cell-2; do
    cid="$(dc ps -q "$c" | head -n1)"
    if [ -z "$cid" ] || [ "$(docker inspect --format '{{.State.Health.Status}}' "$cid")" != "healthy" ]; then
      echo "::error::${what}: ${c} is not healthy" >&2
      exit 1
    fi
    got_img="$(docker inspect --format '{{.Image}}' "$cid")"
    [ "$got_img" = "$want_img_id" ] \
      || { echo "::error::${what}: ${c} runs image ${got_img}, want ${want_img_id}" >&2; exit 1; }
  done
  python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
}

# Terminate a cell container with SIGKILL directly (never SIGTERM) and assert exit code 137.
kill_cell_unclean() {
  local svc="$1" cid st
  cid="$(dc ps -q "$svc" | head -n1)"
  [ -n "$cid" ] || { echo "::error::kill_cell_unclean: ${svc} is not running" >&2; exit 1; }
  docker kill -s KILL "$cid" >/dev/null
  docker wait "$cid" >/dev/null
  st="$(docker inspect --format '{{.State.Status}} {{.State.ExitCode}}' "$cid")"
  [ "$st" = "exited 137" ] \
    || { echo "::error::kill_cell_unclean: ${svc} ended as '${st}', want 'exited 137'" >&2; exit 1; }
}

# Captures a pool's full observable state (containers & image IDs, .env, pin/move/done state files, gateway registrations,
# and DB table row counts + content digest) so refusal checks prove nothing changed.
# claims=outline (only while the database is half loaded): its id and its number of tables, not the rows.
# claims=stored (only where the cells themselves were restarted): the claims digest leaves out the
# lock counter and its time. The lock counter goes to <out>.locks, because a starting cell
# takes the lock of runs it looks at, and that counts up.
snapshot_pool_state() {
  local pool="$1" out="$2" claims="${3:-full}"
  local db_svc="elsa-${pool}-db"
  local claim_row="md5(t::text)"
  if [ "$claims" = "stored" ]; then
    claim_row="md5((to_jsonb(t) - 'generation' - 'updated_at')::text)"
    run_rehearsal_psql "$db_svc" -t -A \
      <<<'SELECT instance_id, generation FROM "Elsa"."tamma_brain_run_claims" ORDER BY instance_id COLLATE "C";' > "${out}.locks"
  fi
  {
    echo "=== CONTAINERS ==="
    docker ps -a --no-trunc --filter "label=com.docker.compose.project=${PROJ}" \
      --format '{{.Label "com.docker.compose.service"}} {{.ID}} {{.Image}} {{.State}}' \
      | grep -E '^(desktop|saas)-cell-[12] ' | sort
    echo "=== ENV_AND_STATE ==="
    for f in "${WORK_DIR}/.env" "${STATE_DIR}/pin-${pool}.env" "${STATE_DIR}/move-${pool}.env" "${STATE_DIR}/done-${pool}.env" "${WORK_DIR}/pool-${pool}.env"; do
      if [ -f "$f" ]; then
        printf '%s %s\n' "$(basename "$f")" "$(sha256sum "$f" | cut -d' ' -f1)"
      else
        printf '%s ABSENT\n' "$(basename "$f")"
      fi
    done
    echo "=== GATEWAY ==="
    printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" | curl -fsS -K - "${GATEWAY_URL}/v1/admin/cells" \
      | python3 -c 'import json,sys; keep=("cell_id","pool","status","base_url","region","weight","max_tenants"); [print(json.dumps({k: c.get(k) for k in keep})) for c in sorted(json.load(sys.stdin)["cells"], key=lambda c: c["cell_id"]) if c["pool"]==sys.argv[1]]' "$pool"
    echo "=== DB ==="
    if [ "$claims" = "outline" ]; then
      run_rehearsal_psql "$db_svc" -t -A <<<"SELECT (SELECT oid FROM pg_database WHERE datname = current_database()) || '|' || (SELECT COUNT(*) FROM pg_class);"
    else
    run_rehearsal_psql "$db_svc" -t -A -v claim_row="$claim_row" <<'SQL'
SELECT k || '|' || cnt || '|' || dig FROM (
  SELECT 1 AS ord, 'wi' AS k, COUNT(*) AS cnt,
    COALESCE(md5(string_agg("Id" || ':' || COALESCE("Status",'') || ':' || COALESCE("SubStatus",'') || ':' || COALESCE("UpdatedAt"::text,'') || ':' || COALESCE(md5("Data"),''), ',' ORDER BY "Id" COLLATE "C")), 'empty') AS dig
  FROM "Elsa"."WorkflowInstances"
  UNION ALL
  SELECT 2, 'bm', COUNT(*),
    COALESCE(md5(string_agg(md5(t::text), ',' ORDER BY t."Id" COLLATE "C")), 'empty')
  FROM "Elsa"."Bookmarks" t
  UNION ALL
  SELECT 3, 'claims', COUNT(*),
    COALESCE(md5(string_agg(:claim_row, ',' ORDER BY t.instance_id COLLATE "C")), 'empty')
  FROM "Elsa"."tamma_brain_run_claims" t
  UNION ALL
  SELECT 4, 'act', COUNT(*),
    COALESCE(md5(string_agg("Id", ',' ORDER BY "Id" COLLATE "C")), 'empty')
  FROM "Elsa"."ActivityExecutionRecords"
  UNION ALL
  SELECT 5, 'log', COUNT(*),
    COALESCE(md5(string_agg("Id", ',' ORDER BY "Id" COLLATE "C")), 'empty')
  FROM "Elsa"."WorkflowExecutionLogRecords"
) s ORDER BY ord;
SQL
    fi
  } > "$out"
}

assert_desktop_offline() {
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" | curl -fsS -K - "${GATEWAY_URL}/v1/admin/cells" \
    | python3 -c 'import json,sys; c={x["cell_id"]: x["status"] for x in json.load(sys.stdin)["cells"] if x["pool"]=="desktop"}; assert c=={"desktop-cell-1":"offline","desktop-cell-2":"offline"}, c' \
    || { echo "::error::desktop cells are not both offline after: $1" >&2; exit 1; }
}

REFUSAL_SUMMARY_FILE="${WORK_DIR}/refusal-summary.tsv"
REFUSAL_FAILURES=0
LAST_STATE_UNCHANGED=yes # result of the last state comparison, taken over by the next record_refusal
: > "$REFUSAL_SUMMARY_FILE"
record_refusal() {
  printf '%s\t%s\t%s\n' "$1" "$2" "${3:-$LAST_STATE_UNCHANGED}" >> "$REFUSAL_SUMMARY_FILE"
  LAST_STATE_UNCHANGED=yes
}

# The same runs hold a claim row before and after, and no lock counter went down.
assert_claim_locks_only_rose() {
  local label="$1" before="$2" after="$3"
  if ! awk -F'|' -v label="$label" '
      NR==FNR { was[$1]=$2; n++; next }
      { if (!($1 in was)) { print "new claim row " $1; bad=1; next }
        seen++
        if ($2+0 < was[$1]+0) { print "lock counter of " $1 " fell from " was[$1] " to " $2; bad=1 }
        else if ($2+0 > was[$1]+0) { rose++; print "lock counter of " $1 " rose from " was[$1] " to " $2 } }
      END { if (n==0 || seen!=n) { print "claim rows before=" n+0 " still there=" seen+0; bad=1 }
        print ">>> [claim-locks] " label ": rows=" n+0 " rose=" rose+0; exit bad+0 }' "$before" "$after"; then
    echo "::error::${label}: claim rows changed in more than a rising lock counter" >&2
    REFUSAL_FAILURES=$((REFUSAL_FAILURES + 1))
    LAST_STATE_UNCHANGED=no
  fi
}

# One refused move: the exact code, and the pool as it was. Prints nothing of its own; the output is in REFUSED_OUT.
# refused <case> <code> <pool> <claims> <run_wrapper arguments...>
REFUSED_OUT=""
refused() {
  local case_id="$1" code="$2" pool="$3" claims="$4" rc=0; shift 4
  snapshot_pool_state "$pool" "${WORK_DIR}/ref-${case_id}.before" "$claims"
  REFUSED_OUT="$(run_wrapper "$@" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(${code})" <<<"$REFUSED_OUT"; then
    echo "::error::refusal ${case_id}: expected (${code}), got rc=${rc}" >&2; tail -n 30 <<<"$REFUSED_OUT" >&2; exit 1
  fi
  snapshot_pool_state "$pool" "${WORK_DIR}/ref-${case_id}.after" "$claims"
  assert_pool_state_unchanged "refusal ${case_id}" "${WORK_DIR}/ref-${case_id}.before" "${WORK_DIR}/ref-${case_id}.after"
  record_refusal "$case_id" "$code"
}

assert_pool_state_unchanged() {
  local label="$1" before="$2" after="$3" case_id="${4:-}" code="${5:-}"
  if ! diff -u "$before" "$after" >&2; then
    echo "::error::${label}: observable state changed during refused command" >&2
    REFUSAL_FAILURES=$((REFUSAL_FAILURES + 1))
    LAST_STATE_UNCHANGED=no
    if [ -n "$case_id" ]; then record_refusal "$case_id" "${code:-unknown}" "no"; fi
    return 0
  fi
  echo ">>> [refusal-unchanged] ${label}: containers, image IDs, .env, pins, move state, and DB identical"
  if [ -n "$case_id" ]; then record_refusal "$case_id" "${code:-unknown}" "yes"; fi
}

wait_pool_flow_seq() {
  local pool="$1" want_seq="$2" cell ok
  for cell in "${pool}-cell-1" "${pool}-cell-2"; do
    ok=0
    for _ in $(seq 1 90); do
      if dc exec -T "$cell" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health \
        | python3 -c 'import json,sys; f=json.load(sys.stdin)["flows"]; sys.exit(0 if f.get("seq",0)>=int(sys.argv[1]) and f.get("last_failure") is None else 1)' "$want_seq" 2>/dev/null; then
        ok=1; break
      fi
      sleep 1
    done
    [ "$ok" -eq 1 ] || { echo "::error::${cell} did not load flow index ${want_seq}" >&2; exit 1; }
  done
}

# Shared by the rehearsal parts.
extract_timing() {
  local pool="$1" action="$2" out="$3" line
  line="$(grep -m1 -E "^>>> \[${pool}\] pool closed duration \(${action}\): [0-9]+s \(drain=[0-9]+s stop=[0-9]+s backup=[0-9]+s check=[0-9]+s db=[0-9]+s start_health=[0-9]+s stuck=[0-9]+s reopen=[0-9]+s\); the gateway holds requests up to 45s while closed unless waiter limits are reached$" <<<"$out" || true)"
  [ -n "$line" ] || { echo "::error::missing per-phase closed duration line for ${pool} ${action}" >&2; exit 1; }
  echo "$line"
}
total_of() { sed -nE 's/^>>> \[[^]]+\] pool closed duration \([^)]+\): ([0-9]+)s .*/\1/p' <<<"$1"; }

open_run_ids() { run_rehearsal_psql elsa-desktop-db -t -A -c "SELECT \"Id\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Status\" IS DISTINCT FROM 'Finished' ORDER BY 1;"; }

# Publish one of the prepared flow lists and wait until both pools have loaded it.
publish_flow_list() {
  local seq="$1"
  cp "${CELL_CONTRACT_STORE_DIR}/next/${seq}/${FLOWS_CHANNEL}/index.json" \
    "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
  wait_pool_flow_seq desktop "$seq"
  wait_pool_flow_seq saas "$seq"
}

# Time-limit parity check on restored 7b9904a: age UpdatedAt while stopped, restart 7b9904a,
# verify tl_control_restore_run closes and all 5 protected runs stay Running.
check_restored_desktop() {
  dc stop -t 30 desktop-cell-1 desktop-cell-2 >/dev/null
  age_time_limit_runs tl_control_restore_run tl_ret_control_restore_run
  dc up -d --wait --wait-timeout 180 desktop-cell-1 desktop-cell-2 >/dev/null
  verify_time_limit_sweep "after-restore-7b9904a" tl_control_restore_run tl_ret_control_restore_run
  python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore "$SEED_STATE_JSON"
}

# Parts 2 and 3 run on their own machine: bring it to the state the parts before them leave
# behind, with real moves only (nothing is written by hand).
prepare_move_to_new() {
  local pool="$1" op_id="$2" out
  out="$(MOVE_POOL="$pool" run_wrapper "$op_id" upgrade "$NEW_TAG" 0 2>&1)"
  grep -q "^POOL_MOVE_DONE action=upgrade pool=${pool} tag=${NEW_TAG}$" <<<"$out" \
    || { echo "::error::preparation: ${pool} did not finish its move to ${NEW_TAG}" >&2; tail -n 25 <<<"$out" >&2; exit 1; }
  check_resume_env "${pool}-cell-1" "true"
  check_resume_env "${pool}-cell-2" "true"
}

if [ "$REHEARSAL_PART" = "studio" ]; then
# S. A move that goes back, with a real Studio of this pool: one that ran is stopped and runs again, the command in the
#    log starts it when the move could not, and one that was off stays off. Each move goes back for the same reason: a
#    run is open again after the first count (from the report that the script reads in between).
publish_flow_list 6
python3 tests/cell-upgrade/driver.py register-devices "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py start-waiting "$GATEWAY_URL" "$KEY_DIR"
studio_run="$(run_rehearsal_psql elsa-desktop-db -t -A -c "SELECT \"Id\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Status\" IS DISTINCT FROM 'Finished';")"
[[ "$studio_run" =~ ^[A-Za-z0-9_-]+$ ]] || { echo "::error::expected exactly one open run" >&2; exit 1; }
set_studio_run() { run_rehearsal_psql elsa-desktop-db -c "UPDATE \"Elsa\".\"WorkflowInstances\" SET \"Status\" = '$1' WHERE \"Id\" = '${studio_run}';"; }
late_script="${WORK_DIR}/late-run.sh"
{
  echo '#!/usr/bin/env bash'
  declare -p PROJ WORK_DIR REPO_ROOT studio_run
  declare -f dc run_rehearsal_psql set_studio_run
  # shellcheck disable=SC2016
  echo 'set_studio_run Running; exec bash "${WORK_DIR}/stuck-runs.sh" "$@"'
} > "$late_script"
STUDIO_OUT=""
studio_move() {
  local rc=0
  set_studio_run Finished
  STUDIO_OUT="$(run_wrapper "$1" upgrade "$NEW_TAG" 0 TEST_ALLOW_OPEN_RUNS= DRAIN_WAIT=1 STUCK_RUNS_SCRIPT="$late_script" "${@:2}" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(open_runs)" <<<"$STUDIO_OUT"; then echo "::error::$1: the move did not stop at the open run (rc=${rc})" >&2; exit 1; fi
  assert_went_back "$1" "$STUDIO_OUT" "$old_img_id"
}
# Container, whether it runs, and since when: the same container with a later start was stopped in between.
studio_state() { docker inspect --format '{{.Id}} {{.State.Running}} {{.State.StartedAt}}' "$(dc --profile studio ps -aq studio-desktop)"; }
studio_fail() { echo "::error::Studio $1 (before: ${studio_before}; now: $(studio_state))" >&2; exit 1; }
# It answers with its own settings page, which its start script has filled in.
assert_studio_answers() {
  for _ in $(seq 1 20); do
    if dc --profile studio exec -T studio-desktop wget -qO- http://127.0.0.1/appsettings.json 2>/dev/null | grep -qF 'http://desktop-cell-1:8080/elsa/api'; then return 0; fi
    sleep 1
  done
  studio_fail "does not answer: $1"
}

dc --profile studio up -d --pull never studio-desktop
studio_before="$(studio_state)"
assert_studio_answers "before the first move"
studio_move "rehearsal-studio-on"
read -r id_0 _ since_0 <<<"$studio_before"; read -r id_1 on_1 since_1 <<<"$(studio_state)"
if [ "$id_1" != "$id_0" ] || [ "$on_1" != "true" ] || [ "$since_1" = "$since_0" ]; then studio_fail "was not stopped by the move and started again"; fi
if grep -q 'title=Studio not started' <<<"$STUDIO_OUT"; then studio_fail "started, but the log says it did not"; fi
assert_studio_answers "after going back"
echo ">>> [studio] ran before: stopped by the move, runs again"

# Docker refuses to start it: the pool opens all the same, and the command is taken from the log as it stands. Only the
# project has another name here than on the host.
mkdir "${WORK_DIR}/studio-bin"
printf '#!/usr/bin/env bash\nif [[ " $* " == *" compose "*" start "*studio-* ]]; then exit 1; fi\nexec "%s" "$@"\n' "$REAL_DOCKER" > "${WORK_DIR}/studio-bin/docker"
chmod +x "${WORK_DIR}/studio-bin/docker"
studio_before="$(studio_state)"
studio_move "rehearsal-studio-by-hand" PATH="${WORK_DIR}/studio-bin:${PATH}"
[[ "$(studio_state)" == *" false "* ]] || studio_fail "should be off"
by_hand="$(sed -n 's/^::warning title=Studio not started::.*Start it on the host: //p' <<<"$STUDIO_OUT")"
[ -n "$by_hand" ] || studio_fail "is off, but the log has no command to start it"
( cd "$WORK_DIR" && COMPOSE_PROJECT_NAME="$PROJ" bash -c "$by_hand" ) || studio_fail "was not started by the command in the log: ${by_hand}"
[[ "$(studio_state)" == "${studio_before%% *} true "* ]] || studio_fail "does not run after the command in the log: ${by_hand}"
assert_studio_answers "after the command in the log"
echo ">>> [studio] not started by the move: started by its command: ${by_hand}"

dc --profile studio stop studio-desktop
studio_before="$(studio_state)"
[[ "$studio_before" == *" false "* ]] || studio_fail "should be off"
studio_move "rehearsal-studio-off"
[ "$(studio_state)" = "$studio_before" ] || studio_fail "was off, and did not stay as it was"
echo ">>> [studio] off before: stays off"
section_done "S. a real Studio through three moves that went back: runs again, started by the printed command, stays off"
exit 0  # the refusal summary below is for the other parts
fi

if [ "$REHEARSAL_PART" = "by_hand" ]; then
# H. The guide's section "If GitHub fails in the middle of a move": its steps are read out of the guide (by_hand.py) and
#    run on a pool whose move was killed. What is different from a server: the folders, the gateway's port, the project
#    and the two extra Compose files; ssh and scp are the stand-ins from above, so no real connection is part of this.
publish_flow_list 6
python3 tests/cell-upgrade/driver.py register-devices "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py start-waiting "$GATEWAY_URL" "$KEY_DIR"
[ -n "$(open_run_ids)" ] || { echo "::error::no open run to look after" >&2; exit 1; }
checkout="${WORK_DIR}/checkout"
mkdir -p "$checkout"; cp -R deploy "$checkout/"
cp "${MOVE_SCRIPTS_DIR}/paused-runs.sh" "$checkout/deploy/hetzner/"  # it knows the engines of the images built here
( cd "$checkout"; git init -q .; git add -A; git -c user.name=rehearsal -c user.email=rehearsal@example.invalid -c commit.gpgsign=false commit -q -m rehearsal )
token_file="$(mktemp)"; before="${WORK_DIR}/by-hand.before"; now="${WORK_DIR}/by-hand.now"

by_hand() {
  env PATH="${BIN_DIR}:${PATH}" REMOTE_DEPLOY_DIR="$WORK_DIR" TAMMA_DEPLOY_DIR="$WORK_DIR" \
    TAMMA_STATE_DIR="$STATE_DIR" TAMMA_ELSA_IMAGE_REPO="$IMAGE_REPO" SKIP_DOCKER_PULL=1 GATEWAY_URL="$GATEWAY_URL" \
    COMPOSE_PROJECT="$PROJ" COMPOSE_PROJECT_NAME="$PROJ" EXTRA_COMPOSE_FILES="$EXTRA_FILES" STUCK_RUNS_SCRIPT="${WORK_DIR}/stuck-runs.sh" MIN_FREE_MIB=1 WAIT_TIMEOUT=180 \
    python3 -B tests/cell-upgrade/by_hand.py --computer-dir "$checkout" --token-file "$token_file" \
      --set pool=desktop --set "gateway address=${GATEWAY_URL}" --set "key file=${SSH_DIR}/id" \
      --set "known hosts file=${SSH_DIR}/known_hosts" --set "user and server=rehearsal@local" --set port=22 \
      --replace "/opt/tamma-brain/deploy=${WORK_DIR}" --replace "/opt/tamma-brain/upgrade-state=${STATE_DIR}" \
      --replace "http://127.0.0.1:8080=${GATEWAY_URL}" \
      --replace "docker compose -f docker-compose.cells.yml=docker compose -p ${PROJ} -f docker-compose.cells.yml -f ${EXTRA_FILES/:/ -f }" \
      "$@"
}
# What must be as before: the open runs, the database, the gateway's cells, the settings, and the list of both cells. The
# usual admin token reads the gateway's cells here, so it has to work, too. The lines of .env can have another order.
pool_as_it_is() {
  snapshot_pool_state desktop "$1" stored
  if [ "$2" = "same_containers" ]; then sed -i '/^\.env /d' "$1"; else sed -i '1,/^=== GATEWAY ===$/d' "$1"; fi
  { echo "=== OPEN RUNS, FLOWS, SETTINGS ==="; open_run_ids
    for c in desktop-cell-1 desktop-cell-2; do
      dc exec -T "$c" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null \
        | python3 -c 'import json,sys; f=json.load(sys.stdin)["flows"]; print(f["channel"], f["seq"])'
    done
    LC_ALL=C sort "${WORK_DIR}/.env" | sha256sum; cat "${WORK_DIR}/pool-desktop.env" 2>/dev/null || true; } >> "$1"
}
assert_by_hand_done() {
  local what="$1" how="$2" c code
  pool_as_it_is "$now" "$how"
  diff -u "$before" "$now" >&2 || { echo "::error::${what}: not as it was before the move" >&2; exit 1; }
  # No cell holds a claim on a run that only waits for its first step, so there may be none before. Then there is none now.
  if [ -s "${before}.locks" ]; then assert_claim_locks_only_rose "$what" "${before}.locks" "${now}.locks"
  elif [ -s "${now}.locks" ]; then echo "::error::${what}: a claim on a run that nobody has touched" >&2; exit 1; fi
  [ "$REFUSAL_FAILURES" -eq 0 ] || exit 1
  for c in desktop-cell-1 desktop-cell-2; do
    [ "$(docker inspect --format '{{.Image}} {{.State.Health.Status}}' "$(dc ps -q "$c")")" = "${old_img_id} healthy" ] \
      || { echo "::error::${what}: ${c} is not healthy on the old image" >&2; exit 1; }
  done
  [ ! -e "${STATE_DIR}/move-desktop.env" ] || { echo "::error::${what}: the move file is still there" >&2; exit 1; }
  flock -n "${STATE_DIR}/deploy.lock" true || { echo "::error::${what}: the lock is still held" >&2; exit 1; }
  code="$(printf 'header = "Authorization: Bearer %s"\n' "$(cat "$token_file")" | curl -sS -o /dev/null -w '%{http_code}' -K - "${GATEWAY_URL}/v1/admin/cells")"
  [ "$code" = "401" ] || { echo "::error::${what}: the gateway answers ${code} to the emergency token" >&2; exit 1; }
  if grep -rqF -f "$token_file" "$WORK_DIR"; then echo "::error::${what}: the emergency token is in a file" >&2; exit 1; fi
  python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
  python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
}
move_file="${STATE_DIR}/move-desktop.env"
kept="${WORK_DIR}/move-file.kept"

#    The run has just started: what its cell still writes down has to be there before this is compared with later.
for _ in $(seq 1 15); do
  pool_as_it_is "$before" same_containers; sleep 2; pool_as_it_is "$now" same_containers
  if cmp -s "$before" "$now"; then break; fi
done
kill_pg_at "after_stop" "rehearsal-by-hand-closed" upgrade "$NEW_TAG"
#    The same move file, but saying that reopening had begun: the steps stop where they first look, and change nothing.
#    Going on all the same stops, too, before the gateway is touched.
cp "$move_file" "$kept"
sed -i 's/^PHASE=.*/PHASE=reopening/' "$move_file"
snapshot_pool_state desktop "${WORK_DIR}/reopening.before"
gateway_was="$(docker inspect --format '{{.Id}} {{.State.StartedAt}}' "$(dc ps -q gateway)")"
by_hand --stops-at "there is only the way forward" server:1 server:2
by_hand --set "check sum=${ADMIN_SHA}" --stops-at "there is only the way forward" server:1 server:4
snapshot_pool_state desktop "${WORK_DIR}/reopening.after"
diff -u "${WORK_DIR}/reopening.before" "${WORK_DIR}/reopening.after" >&2 || { echo "::error::a step that stopped has changed something" >&2; exit 1; }
[ "$(docker inspect --format '{{.Id}} {{.State.StartedAt}}' "$(dc ps -q gateway)")" = "$gateway_was" ] || { echo "::error::a step that stopped has restarted the gateway" >&2; exit 1; }
cp "$kept" "$move_file"
section_done "H1. the move file says reopening: the steps stop at the first look, nothing changed"

by_hand_steps=(server:1 server:2 computer:3 server:4 computer:5 server:6 computer:7)
#    The action that this state does not allow: the script refuses it, the usual token comes back, and that is all.
by_hand_refused() {
  local said="$1" code="$2"
  snapshot_pool_state desktop "${WORK_DIR}/refused.before"; LC_ALL=C sort "${WORK_DIR}/.env" > "${WORK_DIR}/refused.env"
  by_hand --set "what step 2 said=OK: desktop ${said}" --stops-at "the pool may still be closed" --shows "(${code})" "${by_hand_steps[@]:0:5}"
  by_hand --first-may-stop server:1 server:6
  snapshot_pool_state desktop "${WORK_DIR}/refused.after"
  diff -u <(grep -v '^\.env ' "${WORK_DIR}/refused.before") <(grep -v '^\.env ' "${WORK_DIR}/refused.after") >&2 || { echo "::error::a refused ${said%% *} has changed something" >&2; exit 1; }
  LC_ALL=C sort "${WORK_DIR}/.env" | cmp - "${WORK_DIR}/refused.env" || { echo "::error::a refused ${said%% *} has changed .env" >&2; exit 1; }
  rm -f "${WORK_DIR}/refused.env"
  echo ">>> [by hand] ${said%% *} refused: ${code}, nothing changed"
}
by_hand_refused "restore rehearsal-by-hand-closed" restore_no_backup
#    Step 7 looks at the real gateway: it says STOP as long as that takes the emergency token.
by_hand --stops-at "got 200 instead of 401" "${by_hand_steps[@]:0:4}" computer:7
by_hand --first-may-stop server:1 server:6
#    With the database's container gone: it comes back on its own volume, before the cells.
hand_volume="$(docker inspect --format '{{range .Mounts}}{{.Name}}{{end}}' "$(dc ps -q elsa-desktop-db)")"
if [ -z "$hand_volume" ] || ! grep -q "^DB_VOLUME=${hand_volume}/[0-9]*\$" "$move_file"; then echo "::error::the move file does not name the volume of the database" >&2; exit 1; fi
dc stop -t 60 elsa-desktop-db >/dev/null; dc rm -f elsa-desktop-db >/dev/null
by_hand "${by_hand_steps[@]}"
[ "$(docker inspect --format '{{range .Mounts}}{{.Name}}{{end}}' "$(dc ps -q elsa-desktop-db)")" = "$hand_volume" ] || { echo "::error::the database is not back on its volume" >&2; exit 1; }
assert_by_hand_done "killed after the stop" same_containers
section_done "H2. killed after both cells stopped: restore refused with nothing changed, then start_again opens the old cells, also with the database's container gone"

#    Killed earlier: one cell offline and both running, and in the middle of the stop.
for at in after_one_offline during_stop; do
  kill_pg_at "$at" "rehearsal-by-hand-${at//_/-}" upgrade "$NEW_TAG"
  if [ "$at" = after_one_offline ] && [ "$(dc ps -q desktop-cell-1 desktop-cell-2 | grep -c .)" != "2" ]; then echo "::error::not both cells run after the kill" >&2; exit 1; fi
  by_hand "${by_hand_steps[@]}"
  assert_by_hand_done "killed at ${at}" same_containers
done
section_done "H3. killed with cells that still run: start_again opens the pool, runs and flow list as before"

pool_as_it_is "$before" new_containers
kill_pg_at "after_one_started" "rehearsal-by-hand-started" upgrade "$NEW_TAG"
#    restore is possible in this state. It is refused as soon as the move file says that reopening had begun, or can't
#    be read, or is gone: the pool stays closed.
cp "$move_file" "$kept"
for case_ in reopening:reopening_locked fix_forward:reopening_locked unreadable:move_file_unreadable gone:restore_no_unfinished_move; do
  snapshot_pool_state desktop "${WORK_DIR}/no-restore.before"
  case "${case_%%:*}" in
    unreadable) echo "(" >> "$move_file" ;;
    gone) rm -f "$move_file" ;;
    *) sed -i "s/^PHASE=.*/PHASE=${case_%%:*}/" "$move_file" ;;
  esac
  rc=0; no_restore="$(RESTORE_MOVE_ID="rehearsal-by-hand-started" run_wrapper "rehearsal-no-restore-${case_%%:*}" restore "" 0 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(${case_#*:})" <<<"$no_restore"; then echo "::error::restore with a move file that is ${case_%%:*}: rc=${rc}, want (${case_#*:})" >&2; exit 1; fi
  cp -p "$kept" "$move_file"
  snapshot_pool_state desktop "${WORK_DIR}/no-restore.after"
  diff -u "${WORK_DIR}/no-restore.before" "${WORK_DIR}/no-restore.after" >&2 || { echo "::error::a refused restore has changed something" >&2; exit 1; }
  echo ">>> [by hand] restore refused, move file ${case_%%:*}: ${case_#*:}"
done
by_hand_refused "start_again rehearsal-by-hand-started" other_action
section_done "H4. a new cell was started: start_again refused; restore refused when reopening had begun, or the move file can't be read or is gone"

by_hand "${by_hand_steps[@]}"
assert_by_hand_done "killed after the first new cell" new_containers
rm -f "$token_file"
section_done "H5. killed after the first new cell: restore opens the old cells, runs and flow list as before"
exit 0  # the refusal summary below is for the other parts
fi

if [ "$REHEARSAL_PART" = "again" ] || [ "$REHEARSAL_PART" = "silent" ]; then
# A. A pool without running cells: the normal deploy refuses it, start_again brings it back on the image it last ran. In
#    each case one run waits for a person: it is still there afterwards, takes its answer and goes to its end.
publish_flow_list 6
python3 tests/cell-upgrade/driver.py register-devices "$GATEWAY_URL" "$KEY_DIR"
prepare_move_to_new desktop "rehearsal-again-prepare"
again_done="${STATE_DIR}/done-desktop.env"
again_fail() { echo "::error::start_again ($1): $2" >&2; exit 1; }
# What must stay as it is: settings, pin, the record of the last finished move.
again_files() { sha256sum "${WORK_DIR}/.env" "${STATE_DIR}/pin-desktop.env" "${WORK_DIR}/pool-desktop.env" "$again_done"; }
# The database itself and its unfinished runs, by id.
again_runs() { run_rehearsal_psql elsa-desktop-db -t -A -c "SELECT 'db ' || oid FROM pg_database WHERE datname = current_database() UNION ALL SELECT 'run ' || \"Id\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Status\" IS DISTINCT FROM 'Finished' ORDER BY 1;"; }
AGAIN_FILES="" AGAIN_RUNS=""
again_begin() {
  python3 tests/cell-upgrade/driver.py start-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
  AGAIN_FILES="$(again_files)"
}
again_take_away() {
  case "$1" in
    removed) dc rm -sf desktop-cell-1 desktop-cell-2 >/dev/null ;;
    stopped) dc stop -t 60 desktop-cell-1 desktop-cell-2 >/dev/null ;;
    mixed) dc stop -t 60 desktop-cell-1 desktop-cell-2 >/dev/null; dc rm -f desktop-cell-2 >/dev/null ;;
  esac
  [ -z "$(dc ps -q desktop-cell-1 desktop-cell-2)" ] || again_fail "$1" "a cell still runs"
  AGAIN_RUNS="$(again_runs)"
  grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "$1" "no run is open"
}
# The pool is open on the recorded image with nothing lost, and the waiting run goes on to its end.
again_opened() {
  local what="$1" out="$2" c cid
  grep -q "^POOL_MOVE_DONE action=start_again pool=desktop tag=${NEW_TAG}$" <<<"$out" || again_fail "$what" "did not finish"
  [ ! -e "${STATE_DIR}/move-desktop.env" ] || again_fail "$what" "left a move file"
  for c in desktop-cell-1 desktop-cell-2; do
    cid="$(dc ps -q "$c")"
    [ -n "$cid" ] || again_fail "$what" "${c} does not run"
    [ "$(docker inspect --format '{{.Image}} {{.State.Health.Status}}' "$cid")" = "${new_img_id} healthy" ] || again_fail "$what" "${c} is not healthy on the recorded image"
  done
  [ "$(again_files)" = "$AGAIN_FILES" ] || again_fail "$what" "changed a setting, the pin or the record"
  [ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "$what" "the database does not have the same open runs"
  python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
  python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
  python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
  echo ">>> [start-again] ${what}: open on the recorded image, the waiting run was answered and ended"
}
# The normal deploy's own check, with the settings the pool has.
again_deploy_refuses() {
  local what="$1" rc=0 out
  cp "${WORK_DIR}/.env" "${WORK_DIR}/again-new.env"
  snapshot_pool_state desktop "${WORK_DIR}/again.before"
  out="$(COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$NEW_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
    bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/again-new.env" "$STATE_DIR" \
    "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
  if [ "$rc" -ne 3 ] || ! grep -q "Pool without cells.*pool_upgrade_action=start_again, pool_upgrade_pool=desktop" <<<"$out"; then again_fail "$what" "the normal deploy did not refuse (rc=${rc}): ${out}"; fi
  snapshot_pool_state desktop "${WORK_DIR}/again.after"
  diff -u "${WORK_DIR}/again.before" "${WORK_DIR}/again.after" >&2 || again_fail "$what" "the refused deploy changed something"
}
again_refused() {
  local what="$1" code="$2" rc=0 out
  snapshot_pool_state desktop "${WORK_DIR}/again.before"
  out="$(run_wrapper "rehearsal-again-refused" start_again "" 0 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(${code})" <<<"$out"; then again_fail "$what" "expected (${code}), got rc=${rc}"; fi
  snapshot_pool_state desktop "${WORK_DIR}/again.after"
  diff -u "${WORK_DIR}/again.before" "${WORK_DIR}/again.after" >&2 || again_fail "$what" "the refused start_again changed something"
  echo ">>> [start-again] ${what}: refused (${code}), nothing touched"
}

again_both_run() { [ "$(dc ps -q desktop-cell-1 desktop-cell-2 | grep -c .)" = "2" ] || again_fail "$1" "not both cells run after the kill"; }

if [ "$REHEARSAL_PART" = "again" ]; then
for again_case in removed stopped mixed; do
  again_begin
  again_take_away "$again_case"
  again_deploy_refuses "$again_case"
  again_out="$(run_wrapper "rehearsal-again-${again_case}" start_again "" 0 2>&1)"
  again_opened "$again_case" "$again_out"
done
section_done "A1. both cells removed, both stopped, one of each: the deploy refuses, start_again opens the pool with its open run"

again_begin
again_take_away removed
kill_pg_at "after_stop" "rehearsal-again-kill-1" start_again ""
kill_pg_at "after_one_registered" "rehearsal-again-kill-2" start_again ""
again_out="$(run_wrapper "rehearsal-again-kill-3" start_again "" 0 2>&1)"
again_opened "killed twice" "$again_out"
section_done "A2. start_again killed before the first cell starts and between the two registrations, then repeated"

again_refused "the cells run" start_again_cell_runs
again_begin
again_take_away removed
cp "${WORK_DIR}/.env" "${WORK_DIR}/again.env.keep"; cp "$again_done" "${WORK_DIR}/again.done.keep"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/.env"
again_refused "another tag in .env" start_again_other_tag
cp "${WORK_DIR}/again.env.keep" "${WORK_DIR}/.env"
rm "$again_done"
again_refused "no record" start_again_no_record
sed "s|${new_img_id}|sha256:$(printf '0%.0s' $(seq 1 64))|" "${WORK_DIR}/again.done.keep" > "$again_done"
again_refused "the recorded image is not on the host" start_again_image_gone
cp "${WORK_DIR}/again.done.keep" "$again_done"
# The same tag, published again: a container that was made from the other build, but never started.
docker tag "$NEW2_IMAGE" "$NEW_IMAGE"
dc create --pull never --no-recreate desktop-cell-1 >/dev/null
docker tag "$new_img_id" "$NEW_IMAGE"
[ "$(docker inspect --format '{{.Image}}' "$(dc ps -aq desktop-cell-1)")" = "$new2_img_id" ] || again_fail "other build" "the container was not made from the other build"
again_refused "a cell has another image under the same tag" start_again_other_image
dc rm -f desktop-cell-1 >/dev/null
again_out="$(run_wrapper "rehearsal-again-after" start_again "" 0 2>&1)"
again_opened "after the refusals" "$again_out"
section_done "A3. start_again refuses: cells run, another tag, no record, image gone, other build; then opens the pool"

# A stopped upgrade whose database container is gone, or stopped, as after a kill while Compose replaced it.
again_containers() { docker ps -a --no-trunc --filter "label=com.docker.compose.project=${PROJ}" --format '{{.ID}} {{.State}}' | sort; sha256sum "${STATE_DIR}/move-desktop.env" "${WORK_DIR}/.env"; }
printf 'volumes:\n  elsa-desktop-pg:\n    name: %s-not-there\n' "$PROJ" > "${WORK_DIR}/again-volume.yml"
for again_case in removed stopped; do
  again_begin
  kill_pg_at "after_stop" "rehearsal-again-down-${again_case}" upgrade "$NEW_TAG"
  AGAIN_RUNS="$(again_runs)"
  grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "database ${again_case}" "no run is open"
  dc stop -t 60 elsa-desktop-db >/dev/null
  if [ "$again_case" = "removed" ]; then dc rm -f elsa-desktop-db >/dev/null; fi
  [ -z "$(dc ps -q elsa-desktop-db)" ] || again_fail "database ${again_case}" "it still runs"
  again_containers > "${WORK_DIR}/again.before"
  rc=0; again_out="$(run_wrapper "rehearsal-again-volume-${again_case}" upgrade "$NEW_TAG" 0 EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-volume.yml" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(database_volume)" <<<"$again_out"; then tail -n 30 <<<"$again_out" >&2; again_fail "database ${again_case}" "a missing volume was not refused (rc=${rc})"; fi
  again_containers > "${WORK_DIR}/again.after"
  diff -u "${WORK_DIR}/again.before" "${WORK_DIR}/again.after" >&2 || again_fail "database ${again_case}" "the refusal changed something"
  if docker volume inspect "${PROJ}-not-there" >/dev/null 2>&1; then again_fail "database ${again_case}" "a new volume was made"; fi
  rc=0; again_out="$(run_wrapper "rehearsal-again-up-${again_case}" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
  if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
    tail -n 30 <<<"$again_out" >&2; again_fail "database ${again_case}" "the same action did not go on (rc=${rc})"
  fi
  [ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "database ${again_case}" "the database does not have the same open runs"
  python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
  python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
done
section_done "A4. a stopped upgrade starts its removed or stopped database on its volume and finishes; without the volume it is refused"

# A second real volume of the pool: a copy of its database with a run that waits. In the database that the cells use the
# same run has ended, so only the volume that nobody asks about has an open run. The Compose file names that second volume.
again_begin
second="${PROJ}-second"
second_db() { docker exec -i "$second" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa "$@"; }
docker volume create "$second" >/dev/null
docker run -d --name "$second" --network none -v "${second}:/var/lib/postgresql/data" -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa -e POSTGRES_HOST_AUTH_METHOD=trust \
  "$(docker inspect --format '{{.Config.Image}}' "$(dc ps -q elsa-desktop-db)")" >/dev/null
# With an address the server answers only once its own first start, which has none, is over.
for _ in $(seq 1 60); do if docker exec "$second" pg_isready -q -h 127.0.0.1 -U elsa -d elsa; then break; fi; sleep 1; done
dc exec -T elsa-desktop-db pg_dump -U elsa -d elsa | second_db >/dev/null
python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
if grep -q '^run ' <<<"$(again_runs)"; then again_fail "second volume" "the database of the cells still has an open run"; fi
second_runs() { second_db -t -A -c "SELECT \"Id\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Status\" IS DISTINCT FROM 'Finished' ORDER BY 1;"; }
SECOND_RUNS="$(second_runs)"
[ -n "$SECOND_RUNS" ] || again_fail "second volume" "no run is open on it"
docker stop -t 60 "$second" >/dev/null
printf 'volumes:\n  elsa-desktop-pg:\n    name: %s\n' "$second" > "${WORK_DIR}/again-second.yml"
again_all() { docker ps -a --no-trunc --filter "label=com.docker.compose.project=${PROJ}" --format '{{.ID}} {{.State}}' | sort; }
second_refused() { # <what> <code> <arguments of run_wrapper>...
  local what="$1" code="$2" rc=0 out; shift 2
  again_all > "${WORK_DIR}/again.before"; again_files >> "${WORK_DIR}/again.before"
  out="$(run_wrapper "$@" TEST_ALLOW_OPEN_RUNS= EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-second.yml" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -qF "(${code})" <<<"$out" || ! grep -qF "$second" <<<"$out"; then tail -n 30 <<<"$out" >&2; again_fail "second volume, ${what}" "expected (${code}), got rc=${rc}"; fi
  again_all > "${WORK_DIR}/again.after"; again_files >> "${WORK_DIR}/again.after"
  diff -u "${WORK_DIR}/again.before" "${WORK_DIR}/again.after" >&2 || again_fail "second volume, ${what}" "the refusal changed something"
  [ "$(docker ps -aq --filter "volume=${second}")" = "$(docker ps -aq --filter "name=^${second}\$")" ] || again_fail "second volume, ${what}" "a container of the pool got it"
}
snapshot_pool_state desktop "${WORK_DIR}/again.state"
second_refused "new move" preflight_db_volume "rehearsal-again-second" upgrade "$NEW_TAG" 0
snapshot_pool_state desktop "${WORK_DIR}/again.after"
diff -u "${WORK_DIR}/again.state" "${WORK_DIR}/again.after" >&2 || again_fail "second volume" "the refused move changed the pool, its database or its registrations"
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
# The normal deploy asks the same, about the same file and with the volume that is right.
again_deploy_volume() { COMPOSE_PROJECT="$PROJ" COMPOSE_PROJECT_NAME="$PROJ" bash deploy/hetzner/apply-pool-pins.sh --check-volume "$1" "${WORK_DIR}/.env" "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1; }
sed "s|^  elsa-desktop-pg: {}\$|  elsa-desktop-pg: {name: ${second}}|" "${WORK_DIR}/docker-compose.cells.yml" > "${WORK_DIR}/again-deploy.yml"
again_out="$(again_deploy_volume "${WORK_DIR}/docker-compose.cells.yml")" || again_fail "second volume" "the normal deploy refuses the right volume: ${again_out}"
rc=0; again_out="$(again_deploy_volume "${WORK_DIR}/again-deploy.yml")" || rc=$?
if [ "$rc" -ne 3 ] || ! grep -qF "$second" <<<"$again_out"; then again_fail "second volume" "the normal deploy does not refuse it (rc=${rc}): ${again_out}"; fi
# The same for a move that has begun: its own action stops, and with the right file it goes on.
kill_pg_at "after_stop" "rehearsal-again-second-begun" upgrade "$NEW_TAG"
second_refused "begun move" database_volume "rehearsal-again-second-2" upgrade "$NEW_TAG" 0
assert_desktop_offline "a move that was stopped because of its volume leaves the pool closed"
rc=0; again_out="$(run_wrapper "rehearsal-again-second-3" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "second volume" "the move did not go on with the right volume (rc=${rc})"
fi
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
docker start "$second" >/dev/null
for _ in $(seq 1 60); do if docker exec "$second" pg_isready -q -h 127.0.0.1 -U elsa -d elsa; then break; fi; sleep 1; done
[ "$(second_runs)" = "$SECOND_RUNS" ] || again_fail "second volume" "its open run is not as it was"
docker rm -f "$second" >/dev/null; docker volume rm "$second" >/dev/null
section_done "A4b. a second real volume that alone has an open run: a new move, a begun one and the normal deploy refuse it with nothing changed; with the right volume the move goes on"

# The Compose file names another image for the database by the time a stopped upgrade goes on, and it is not on the host.
again_begin
kill_pg_at "after_stop" "rehearsal-again-db" upgrade "$NEW_TAG"
AGAIN_RUNS="$(again_runs)"
grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "database image" "no run is open"
db_cid="$(dc ps -q elsa-desktop-db)"
for db_image in "localhost:9/postgres:16-alpine" "postgres:16.9-alpine"; do
  if docker image inspect "$db_image" >/dev/null 2>&1; then again_fail "database image" "${db_image} is on the host already"; fi
  printf 'services:\n  elsa-desktop-db:\n    image: %s\n' "$db_image" > "${WORK_DIR}/again-db.yml"
  if [[ "$db_image" != localhost:* ]]; then
    # Killed when Compose has replaced the database and one cell has started: the same action goes on.
    kill_pg_at "after_one_started" "rehearsal-again-db-kill" upgrade "$NEW_TAG" EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-db.yml"
    grep -qF "Pulling ${db_image}, the image of elsa-desktop-db" "${WORK_DIR}/bg-after_one_started.log" || again_fail "database image" "the image was not pulled"
    if [ "$(dc ps -q elsa-desktop-db)" = "$db_cid" ]; then again_fail "database image" "the database was not replaced before the kill"; fi
  fi
  snapshot_pool_state desktop "${WORK_DIR}/again.before"
  rc=0; again_out="$(run_wrapper "rehearsal-again-db-${db_image##*:}" upgrade "$NEW_TAG" 0 EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-db.yml" 2>&1)" || rc=$?
  if [[ "$db_image" == localhost:* ]]; then
    if [ "$rc" -eq 0 ] || ! grep -qF "(pull_db_image)" <<<"$again_out" || ! grep -qF "$db_image" <<<"$again_out"; then again_fail "database image" "a failed pull did not stop the move (rc=${rc})"; fi
    snapshot_pool_state desktop "${WORK_DIR}/again.after"
    diff -u "${WORK_DIR}/again.before" "${WORK_DIR}/again.after" >&2 || again_fail "database image" "a failed pull changed something"
    [ "$(dc ps -q elsa-desktop-db)" = "$db_cid" ] || again_fail "database image" "a failed pull touched the database"
  fi
done
if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "database image" "the repeated upgrade did not finish (rc=${rc})"
fi
[ "$(docker inspect --format '{{.Image}}' "$(dc ps -q elsa-desktop-db)")" = "$(docker image inspect --format '{{.Id}}' "$db_image")" ] || again_fail "database image" "the database does not run the pulled image"
[ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "database image" "the database does not have the same open runs"
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
section_done "A5. a stopped upgrade pulls the missing image of its database: refused unchanged while it can't, killed after the database was replaced, then finished with its data"

# The same kill, then restore. The database runs the image of A5; the Compose file goes back to its own in the middle of the move.
again_begin
db_cid="$(dc ps -q elsa-desktop-db)"
kill_pg_at "after_stop" "rehearsal-again-db-back" upgrade "$NEW_TAG" EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-db.yml"
AGAIN_RUNS="$(again_runs)"
grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "database image, restore" "no run is open"
kill_pg_at "after_one_started" "rehearsal-again-db-back-kill" upgrade "$NEW_TAG"
db_new_cid="$(dc ps -q elsa-desktop-db)"
if [ -z "$db_new_cid" ] || [ "$db_new_cid" = "$db_cid" ]; then again_fail "database image, restore" "the database was not replaced before the kill"; fi
rc=0; again_out="$(RESTORE_MOVE_ID="rehearsal-again-db-back" run_wrapper "rehearsal-again-db-restore" restore "" 0 2>&1)" || rc=$?
if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "database image, restore" "the restore did not finish (rc=${rc})"
fi
[ "$(docker inspect --format '{{.Image}}' "$(dc ps -q elsa-desktop-db)")" != "$(docker image inspect --format '{{.Id}}' "$db_image")" ] || again_fail "database image, restore" "the database still runs the other image"
# The backup is loaded into a new database (another number), with the same open runs.
again_after="$(again_runs)"
[ "$(grep '^db ' <<<"$again_after")" != "$(grep '^db ' <<<"$AGAIN_RUNS")" ] || again_fail "database image, restore" "the backup was not loaded"
[ "$(grep '^run ' <<<"$again_after")" = "$(grep '^run ' <<<"$AGAIN_RUNS")" ] || again_fail "database image, restore" "the database does not have the same open runs"
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
section_done "A6. killed after the database was replaced with another image, then restored from the backup: the waiting run is there and is answered"

# Both cells run, and their database has to be started or replaced when a killed attempt is repeated: the cells are stopped
# first, in a pool that is closed, so that none goes on that is older than its database.
again_started() { docker inspect --format '{{.State.StartedAt}}' "$(dc ps -q "$1")" | cut -c1-19; }
again_newer_cells() {
  local c db
  db="$(again_started elsa-desktop-db)"
  for c in desktop-cell-1 desktop-cell-2; do
    if [ -z "$db" ] || ! [[ "$(again_started "$c")" > "$db" ]]; then again_fail "$1" "${c} started before its database"; fi
  done
}
again_begin
again_take_away removed
kill_pg_at "after_one_registered" "rehearsal-again-old-db-1" start_again ""
again_both_run "database gone"
dc stop -t 60 elsa-desktop-db >/dev/null; dc rm -f elsa-desktop-db >/dev/null
kill_pg_at "after_stop_for_database" "rehearsal-again-old-db-2" start_again ""
if [ -n "$(dc ps -q desktop-cell-1 desktop-cell-2)" ] || [ -n "$(dc ps -q elsa-desktop-db)" ]; then again_fail "database gone" "the cells were not stopped before the database starts"; fi
assert_desktop_offline "both cells were stopped before their database starts"
again_out="$(run_wrapper "rehearsal-again-old-db-3" start_again "" 0 2>&1)"
again_opened "database gone while both cells run" "$again_out"
again_newer_cells "database gone"

# The database goes away and comes back without the script.
again_begin
again_take_away removed
kill_pg_at "after_one_registered" "rehearsal-again-old-db-6" start_again ""
again_both_run "database came back"
dc stop -t 60 elsa-desktop-db >/dev/null; dc start elsa-desktop-db >/dev/null
again_out="$(run_wrapper "rehearsal-again-old-db-7" start_again "" 0 2>&1)"
again_opened "database came back while both cells run" "$again_out"
again_newer_cells "database came back"

again_begin
AGAIN_RUNS="$(again_runs)"
grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "database replaced" "no run is open"
kill_pg_at "after_one_registered" "rehearsal-again-old-db-4" upgrade "$NEW_TAG"
again_both_run "database replaced"
db_cid="$(dc ps -q elsa-desktop-db)"
rc=0; again_out="$(run_wrapper "rehearsal-again-old-db-5" upgrade "$NEW_TAG" 0 EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/again-db.yml" 2>&1)" || rc=$?
if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "database replaced" "the reopening did not finish (rc=${rc})"
fi
[ "$(dc ps -q elsa-desktop-db)" != "$db_cid" ] || again_fail "database replaced" "the database was not replaced"
again_newer_cells "database replaced"
[ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "database replaced" "the database does not have the same open runs"
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
section_done "A7. both cells run and their database is gone, came back or gets another image: none runs on that is older than it, also after one more kill, and the waiting run is answered"
fi

if [ "$REHEARSAL_PART" = "silent" ]; then
# A cell that runs and doesn't answer, and doesn't end by itself: its process is held, so Docker calls it unhealthy, and a
# stop needs its whole time limit and then ends it hard.
again_state() { docker inspect --format '{{.State.Status}} {{.State.Health.Status}}' "$1"; }
again_hold() {
  local cid deadline=$((SECONDS + 300))
  cid="$(dc ps -q "$2")"
  docker kill --signal STOP "$cid" >/dev/null
  until [ "$(again_state "$cid")" = "running unhealthy" ]; do
    [ "$SECONDS" -lt "$deadline" ] || again_fail "$1" "Docker says '$(again_state "$cid")' of the held cell"
    sleep 2
  done
  if dc exec -T "$2" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null >/dev/null 2>&1; then again_fail "$1" "the held cell answers"; fi
}
# Holds the next start of service $1 as well, as soon as it runs.
again_hold_next() {
  local old="$2" cid now
  for _ in $(seq 1 1500); do
    cid="$(dc ps -q "$1" 2>/dev/null)" || cid=""
    now=""; [ -z "$cid" ] || now="$(docker inspect --format '{{.State.StartedAt}}' "$cid" 2>/dev/null)" || now=""
    if [ -n "$now" ] && [ "$now" != "$old" ]; then docker kill --signal STOP "$cid" >/dev/null; return 0; fi
    sleep 0.2
  done
  return 1
}
again_was_stuck() {
  local cell="$2"
  if ! grep -q "${cell}: runs, but gave no good answer" <<<"$again_out" || ! grep -q "Stopping desktop-cell-1 and desktop-cell-2 cleanly" <<<"$again_out"; then
    tail -n 30 <<<"$again_out" >&2; again_fail "$1" "the script did not stop the held cell"
  fi
}
again_begin
again_take_away removed
kill_pg_at "after_one_registered" "rehearsal-again-held-1" start_again ""
again_both_run "held cell"
again_hold "held cell" desktop-cell-1
again_out="$(run_wrapper "rehearsal-again-held-2" start_again "" 0 2>&1)"
again_was_stuck "held cell" desktop-cell-1
wait_pool_flow_seq desktop 6
again_opened "one cell runs and doesn't answer" "$again_out"

# It doesn't answer after the new start either: the pool stays closed, and the same action brings it back.
again_begin
AGAIN_RUNS="$(again_runs)"
grep -q '^run ' <<<"$AGAIN_RUNS" || again_fail "held again" "no run is open"
kill_pg_at "after_one_registered" "rehearsal-again-held-3" upgrade "$NEW_TAG"
again_both_run "held again"
again_hold "held again" desktop-cell-2
again_hold_next desktop-cell-2 "$(docker inspect --format '{{.State.StartedAt}}' "$(dc ps -q desktop-cell-2)")" & hold_pid=$!
rc=0; again_out="$(run_wrapper "rehearsal-again-held-4" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
wait "$hold_pid" || again_fail "held again" "the cell was not started again"
again_was_stuck "held again" desktop-cell-2
if [ "$rc" -eq 0 ] || ! grep -q "^Pool 'desktop' remains CLOSED" <<<"$again_out" || ! grep -q "^- Next step: .*pool_upgrade_action=upgrade, pool_upgrade_pool=desktop, pool_upgrade_image_tag=${NEW_TAG}" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "held again" "did not stop with the closed pool and the same action named (rc=${rc})"
fi
assert_desktop_offline "a cell did not answer after its new start"
[ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "held again" "the database does not have the same open runs"
rc=0; again_out="$(run_wrapper "rehearsal-again-held-5" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -ne 0 ] || ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$again_out"; then
  tail -n 30 <<<"$again_out" >&2; again_fail "held again" "the same action did not open the pool (rc=${rc})"
fi
again_was_stuck "held again, repeated" desktop-cell-2
wait_pool_flow_seq desktop 6
for c in desktop-cell-1 desktop-cell-2; do [ "$(again_state "$(dc ps -q "$c")")" = "running healthy" ] || again_fail "held again" "${c} is not healthy"; done
[ "$(again_runs)" = "$AGAIN_RUNS" ] || again_fail "held again" "the database does not have the same open runs"
python3 tests/cell-upgrade/driver.py check-pool-open "$GATEWAY_URL" "$KEY_DIR"
python3 tests/cell-upgrade/driver.py answer-question "$GATEWAY_URL" "$KEY_DIR" "${WORK_DIR}/question.json"
section_done "A8. a cell runs and doesn't answer: the script stops and starts it; if it still doesn't answer the pool stays closed, and the same action opens it with the waiting run"
fi
exit 0  # the refusal summary below is for the other parts
fi

if [ "$REHEARSAL_PART" = "all" ] || [ "$REHEARSAL_PART" = "part1" ]; then
# 2b. Real-cell pre-move refusal checks (while desktop is open on OLD_TAG=27, no pin):
#   - Refusal 1a: normal deploy (apply-pool-pins.sh) with newer engine image (29)
#   - Refusal 3:  move script (invoke-pool-move.sh) with unlisted engine image (sha-b1be75c)
#   - Refusal 4b: two cells of desktop on different images at start (extra container on NEW_IMAGE, sleep only, never touches DB)
#   - Refusal C:  non-empty newly-startable flow list (engine28-notes enabled at seq=2)
snapshot_pool_state desktop "${WORK_DIR}/ref-1a.before"
cp "${WORK_DIR}/.env" "${WORK_DIR}/ref-1a-new.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}|" "${WORK_DIR}/ref-1a-new.env"
rc=0; ref1a_out="$(COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$NEW_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/ref-1a-new.env" "$STATE_DIR" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
if [ "$rc" -ne 3 ] || ! grep -q "Engine change refused" <<<"$ref1a_out"; then
  echo "::error::Refusal 1a (normal deploy newer image) was not refused (rc=${rc}): ${ref1a_out}" >&2; exit 1
fi
echo ">>> [refusal-1a] normal deploy newer image (27->29): rc=${rc} $(grep 'Engine change refused' <<<"$ref1a_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-1a.after"
assert_pool_state_unchanged "refusal-1a (normal deploy newer image)" "${WORK_DIR}/ref-1a.before" "${WORK_DIR}/ref-1a.after"
record_refusal "1a" "engine_change_refused"

# Self-check of assert_pool_state_unchanged: prove a harmless change to a state file is detected.
printf '# self-check\n' > "${STATE_DIR}/pin-desktop.env"
snapshot_pool_state desktop "${WORK_DIR}/ref-1a.mutated"
rm -f "${STATE_DIR}/pin-desktop.env"
if diff -q "${WORK_DIR}/ref-1a.before" "${WORK_DIR}/ref-1a.mutated" >/dev/null 2>&1; then
  echo "::error::assert_pool_state_unchanged self-check did not detect pin file mutation" >&2; exit 1
fi
echo ">>> [self-check] assert_pool_state_unchanged detected state-file mutation"

snapshot_pool_state desktop "${WORK_DIR}/ref-3.before"
rc=0; ref3_out="$(run_wrapper "rehearsal-ref-3-unlisted" upgrade "sha-b1be75c" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "not in .*/paused-runs.sh" <<<"$ref3_out"; then
  echo "::error::Refusal 3 (unlisted sha-b1be75c) was not refused (rc=${rc}): ${ref3_out}" >&2; exit 1
fi
echo ">>> [refusal-3] unlisted engine image (sha-b1be75c): rc=${rc} $(grep 'paused-runs.sh' <<<"$ref3_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-3.after"
assert_pool_state_unchanged "refusal-3 (unlisted sha-b1be75c)" "${WORK_DIR}/ref-3.before" "${WORK_DIR}/ref-3.after"
record_refusal "3" "unlisted_target_engine"

# Refusal 4b (both variants: desktop-cell-2 and desktop-cell-1):
# Use a Compose override so Compose itself owns the container carrying NEW_IMAGE with
# `sleep 300` (no server running, never touches Postgres). Verify Compose lists exact 1
# container with NEW_IMAGE, then require preflight_old_image_mismatch and unchanged state.
for mixed_svc in desktop-cell-2 desktop-cell-1; do
  mixed_case="4b_${mixed_svc#desktop-}"
  mixed_case="${mixed_case//-/_}"
  mixed_ov="${WORK_DIR}/mixed-${mixed_svc}.yml"
  cat > "$mixed_ov" <<YML
services:
  ${mixed_svc}:
    image: ${NEW_IMAGE}
    entrypoint: ["/bin/sh", "-c", "sleep 300"]
    command: []
    healthcheck:
      disable: true
    restart: "no"
YML
  docker compose -p "$PROJ" \
    -f "${WORK_DIR}/docker-compose.cells.yml" \
    -f "${REPO_ROOT}/tests/cell-upgrade/compose.yml" \
    -f "${REPO_ROOT}/tests/cell-contract/flow-store.yml" \
    -f "$mixed_ov" \
    --profile shared-stores \
    up --pull never -d --no-deps --force-recreate "$mixed_svc" >/dev/null
  mixed_cids="$(dc ps -a -q "$mixed_svc")"
  mixed_cnt="$(printf '%s\n' "$mixed_cids" | grep -c . || true)"
  mixed_img="$(docker inspect --format '{{.Image}}' "$mixed_cids")"
  if [ "$mixed_cnt" -ne 1 ] || [ "$mixed_img" != "$new_img_id" ]; then
    echo "::error::Refusal ${mixed_case}: expected 1 Compose container for ${mixed_svc} on ${NEW_IMAGE}, got count=${mixed_cnt} img=${mixed_img}" >&2
    exit 1
  fi
  snapshot_pool_state desktop "${WORK_DIR}/ref-${mixed_case}.before"
  rc=0; ref4b_out="$(run_wrapper "rehearsal-ref-${mixed_case}" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
  snapshot_pool_state desktop "${WORK_DIR}/ref-${mixed_case}.after"
  if [ "$rc" -eq 0 ] || ! grep -q "preflight_old_image_mismatch" <<<"$ref4b_out"; then
    echo "::error::Refusal ${mixed_case} (mixed cell images at start) did not return preflight_old_image_mismatch (rc=${rc}): ${ref4b_out}" >&2
    exit 1
  fi
  echo ">>> [refusal-${mixed_case}] mixed cell images at start (${mixed_svc} carries ${NEW_TAG} only, no server running): rc=${rc} $(grep '::error' <<<"$ref4b_out" | head -n1)"
  assert_pool_state_unchanged "refusal-${mixed_case} (${mixed_svc} on ${NEW_TAG})" "${WORK_DIR}/ref-${mixed_case}.before" "${WORK_DIR}/ref-${mixed_case}.after"
  record_refusal "$mixed_case" "preflight_old_image_mismatch"
  dc up --pull never -d --no-deps --force-recreate --wait --wait-timeout 180 "$mixed_svc" >/dev/null
  wait_pool_flow_seq desktop 1
done

# Observation only (no pass/fail): whether a container created outside Compose with
# project/service/oneoff labels is listed by `docker compose ps`.
non_compose_cid="$(docker run -d --name "${PROJ}-non-compose-obs" \
  --label "com.docker.compose.project=${PROJ}" \
  --label "com.docker.compose.service=desktop-cell-2" \
  --label "com.docker.compose.oneoff=False" \
  --entrypoint /bin/sh "$NEW_IMAGE" -c 'sleep 30')"
obs_seen="no"
if dc ps -a -q desktop-cell-2 | grep -q "^${non_compose_cid:0:12}"; then obs_seen="yes"; fi
echo ">>> [observation] non-compose container with project/service labels visible to compose ps: ${obs_seen}"
docker stop -t 2 "$non_compose_cid" >/dev/null 2>&1 || true
docker rm -f "$non_compose_cid" >/dev/null 2>&1 || true

# Refusal C (preflight): publish seq=2 with engine28-notes enabled on engine 27, verify preflight refuses,
# then publish seq=3 with engine28-notes disabled again for the subsequent clean moves.
cp "${CELL_CONTRACT_STORE_DIR}/next/2/${FLOWS_CHANNEL}/index.json" "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
wait_pool_flow_seq desktop 2
snapshot_pool_state desktop "${WORK_DIR}/ref-c.before"
rc=0; refc_out="$(run_wrapper "rehearsal-ref-c-startable" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "newly_startable_flows" <<<"$refc_out" || ! grep -q "engine28-notes@1.0.0" <<<"$refc_out"; then
  echo "::error::Refusal C (non-empty newly-startable list) was not refused (rc=${rc}): ${refc_out}" >&2; exit 1
fi
echo ">>> [refusal-c] non-empty newly-startable list: rc=${rc} $(grep 'newly startable flows' <<<"$refc_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-c.after"
assert_pool_state_unchanged "refusal-c (non-empty newly-startable)" "${WORK_DIR}/ref-c.before" "${WORK_DIR}/ref-c.after"
record_refusal "start_list" "newly_startable_flows"
cp "${CELL_CONTRACT_STORE_DIR}/next/3/${FLOWS_CHANNEL}/index.json" "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
wait_pool_flow_seq desktop 3
wait_pool_flow_seq saas 3
section_done "2b. pre-move refusals verified (normal deploy newer, unlisted sha-b1be75c, mixed cell images, non-empty startable list)"

# 3. Point 6: Named unfinished-move restore drills (OLD -> NEW interrupted BEFORE reopening,
#    then restore back to OLD with RESTORE_MOVE_ID matching that exact unfinished move):
#    - missing/wrong RESTORE_MOVE_ID -> refused, DB untouched
#    - between_drop_and_create -> during_load -> after_one_started (marker row!) ->
#      after_pin (marker row!) -> after_one_registered (stop cell-2, verify marker survived!)
#    - restored 6ddd6c0 advances restore_step_run, restore_human_run, restore_nested_run
#    - finished move & preflight failure followed by restore -> refused, DB untouched!
OP_PRE_REST="rehearsal-upg-pre-rest"
OP_REST="rehearsal-rest-1"
kill_pg_at "after_one_started" "$OP_PRE_REST" upgrade "$NEW_TAG"
for bad_mid in "" "wrong-move-id"; do
  snapshot_pool_state desktop "${WORK_DIR}/ref-5-bad.before"
  rc=0; bad_rest_out="$(RESTORE_MOVE_ID="$bad_mid" run_wrapper "rehearsal-rest-bad" restore "" 0 2>&1)" || rc=$?
  if [ -z "$bad_mid" ]; then want_rc=2; want_txt="pool_upgrade_restore_move_id is required for restore"
  else want_rc=1; want_txt="(restore_move_id_mismatch)"; fi
  if [ "$rc" -ne "$want_rc" ] || ! grep -qF "$want_txt" <<<"$bad_rest_out"; then
    echo "::error::restore with bad RESTORE_MOVE_ID='${bad_mid}' was not refused for that reason (rc=${rc}): ${bad_rest_out}" >&2; exit 1
  fi
  echo ">>> [refusal-5-bad-id] RESTORE_MOVE_ID='${bad_mid}': rc=${rc} $(grep '::error' <<<"$bad_rest_out" | head -n1)"
  snapshot_pool_state desktop "${WORK_DIR}/ref-5-bad.after"
  assert_pool_state_unchanged "refusal-5 (wrong RESTORE_MOVE_ID=${bad_mid})" "${WORK_DIR}/ref-5-bad.before" "${WORK_DIR}/ref-5-bad.after"
  if [ -z "$bad_mid" ]; then record_refusal "5_empty" "restore_move_id_required"; else record_refusal "5_wrong" "restore_move_id_mismatch"; fi
done

kill_pg_at "between_drop_and_create" "$OP_REST" restore "" RESTORE_MOVE_ID="$OP_PRE_REST"
section_done "3a. restore kill #1 between_drop_and_create (named move_id=${OP_PRE_REST}): PGID & lock gone, SaaS OK"

kill_pg_at "during_load" "$OP_REST" restore "" RESTORE_MOVE_ID="$OP_PRE_REST"
refused db_unfinished other_action desktop outline "rehearsal-upg-mid-restore" upgrade "$NEW_TAG" 0
section_done "3b. restore kill #2 during_load: PGID & lock gone, upgrade refused, SaaS OK"

kill_pg_at "after_one_started" "$OP_REST" restore "" RESTORE_MOVE_ID="$OP_PRE_REST"
run_rehearsal_psql elsa-desktop-db \
  -c 'CREATE TABLE _restore_marker (v int); INSERT INTO _restore_marker VALUES (42);' >/dev/null
kill_pg_at "after_pin" "$OP_REST" restore "" RESTORE_MOVE_ID="$OP_PRE_REST"
m1="$(run_rehearsal_psql elsa-desktop-db -t -A -c 'SELECT v FROM _restore_marker;')"
[ "$m1" = "42" ] || { echo "::error::repeated restore after after_one_started dropped DB and lost marker!" >&2; exit 1; }
section_done "3c. restore kills (after_one_started + after_pin): PHASE=db_done preserved marker row"

# Addition A rehearsal check: publish seq=4 with local-notes switched off while flow-relay-desktop
# returns 503 via its mounted switch file (container stays up and healthy, no docker pause/stop).
# Restore must refuse (restore_flows_stale) and keep the pool closed; once unblocked, repeating
# restore succeeds with seq>=4 and local-notes cannot be started.
cp "${CELL_CONTRACT_STORE_DIR}/next/4/${FLOWS_CHANNEL}/index.json" \
  "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
relay_desk_cid_before="$(dc ps -q flow-relay-desktop | head -n1)"
[ -n "$relay_desk_cid_before" ] || { echo "::error::flow-relay-desktop container not running" >&2; exit 1; }
: > "${CELL_CONTRACT_STORE_DIR}/.block-desktop"
relay_probe() {
  local svc="$1" path="$2"
  # shellcheck disable=SC2016 # expanded by the shell in the container
  dc exec -T "$svc" bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080 && printf "GET %s HTTP/1.0\r\nHost: localhost\r\n\r\n" "$1" >&3 && head -n1 <&3' _ "$path" 2>/dev/null || true
}
h_before="$(relay_probe flow-relay-desktop /health)"
s_before="$(relay_probe flow-relay-desktop "/v1/lite/flow-store/${FLOWS_CHANNEL}/index.json")"
grep -q ' 200 ' <<<"$h_before" || { echo "::error::flow-relay-desktop /health not 200 while blocked: ${h_before}" >&2; exit 1; }
grep -q ' 503 ' <<<"$s_before" || { echo "::error::flow-relay-desktop store request not 503 while blocked: ${s_before}" >&2; exit 1; }
rc=0; blk_out="$(RESTORE_MOVE_ID="$OP_PRE_REST" run_wrapper "rehearsal-rest-blocked" restore "" 0 2>&1)" || rc=$?
relay_desk_cid_after="$(dc ps -q flow-relay-desktop | head -n1)"
relay_desk_health="$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$relay_desk_cid_after" 2>/dev/null || true)"
h_after="$(relay_probe flow-relay-desktop /health)"
s_after="$(relay_probe flow-relay-desktop "/v1/lite/flow-store/${FLOWS_CHANNEL}/index.json")"
rm -f "${CELL_CONTRACT_STORE_DIR}/.block-desktop"
# The probe is not signed: a relay that serves the store again answers it with 401.
s_unblocked="$(relay_probe flow-relay-desktop "/v1/lite/flow-store/${FLOWS_CHANNEL}/index.json")"
if [ "$relay_desk_cid_after" != "$relay_desk_cid_before" ] || [ "$relay_desk_health" != "healthy" ] \
   || ! grep -q ' 200 ' <<<"$h_after" || ! grep -q ' 503 ' <<<"$s_after" || ! grep -q ' 401 ' <<<"$s_unblocked"; then
  echo "::error::flow-relay-desktop block check failed (cid_same=$([ "$relay_desk_cid_after" = "$relay_desk_cid_before" ] && echo yes || echo no) health=${relay_desk_health} h_after=${h_after} s_after=${s_after} s_unblocked=${s_unblocked})" >&2
  exit 1
fi
if [ "$rc" -eq 0 ] || ! grep -q "restore_flows_stale" <<<"$blk_out"; then
  echo "::error::restore with blocked flow store did not fail with restore_flows_stale (rc=${rc}): ${blk_out}" >&2; exit 1
fi
echo ">>> [refusal-5-blocked-store] restore with blocked flow store (cid unchanged, healthy, 503->unblocked): rc=${rc} $(grep 'restore_flows_stale' <<<"$blk_out" | head -n1)"
# The pool must really be closed: both cells offline in the gateway, no answer for the app, not reopening.
if grep -q '^PHASE=reopening' "${STATE_DIR}/move-desktop.env"; then
  echo "::error::restore with blocked flow store began to reopen" >&2; exit 1
fi
assert_desktop_offline "refused restore"
python3 tests/cell-upgrade/driver.py check-pool-offline "$GATEWAY_URL" "$KEY_DIR"
record_refusal "5_blocked_store" "restore_flows_stale" "closed"

kill_pg_at "after_one_registered" "$OP_REST" restore "" RESTORE_MOVE_ID="$OP_PRE_REST"
snapshot_pool_state desktop "${WORK_DIR}/ref-5-reop.before"
rc=0; reopen_out="$(run_wrapper "rehearsal-reopen-refuse" reset_empty "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -qF "(other_action)" <<<"$reopen_out"; then
  echo "::error::reset_empty was not refused with other_action once phase=reopening was set (rc=${rc}): ${reopen_out}" >&2; exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-5-reop.after"
assert_pool_state_unchanged "refusal-5 (reset while a restore reopens)" "${WORK_DIR}/ref-5-reop.before" "${WORK_DIR}/ref-5-reop.after"
record_refusal "5_reopening" "other_action"
dc stop -t 10 desktop-cell-2 >/dev/null
rest_out="$(RUN_ATTEMPT=2 RESTORE_MOVE_ID="$OP_PRE_REST" run_wrapper "$OP_REST" restore "" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$rest_out" \
  || { echo "::error::restore did not finish after after_one_registered kill" >&2; exit 1; }
for cell in desktop-cell-1 desktop-cell-2; do
  dc exec -T "$cell" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health \
    | python3 -c 'import json,sys; f=json.load(sys.stdin)["flows"]; assert f["seq"]>=4 and f["last_failure"] is None and f["checked_at"]' \
    || { echo "::error::${cell} did not report fresh seq>=4 after restore" >&2; exit 1; }
done
python3 - "$GATEWAY_URL" "$KEY_DIR" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, "tests/cell-upgrade")
import driver
d = driver.build_clients(sys.argv[1], Path(sys.argv[2]))["desktop"]
st, _, body = d.request("POST", "/v1/workflows/start", {
    "workflow_id": "local-notes",
    "issue": driver.make_issue("Disabled after restore check", []),
    "protocol_version": "v2",
}, caps=driver.CAP_BY_RUN_ID)
if st != 409 or driver.err_code(body) != "WORKFLOW.NOT_AVAILABLE":
    raise SystemExit(f"local-notes switched off after backup: expected 409 WORKFLOW.NOT_AVAILABLE, got HTTP {st} {body}")
print(f">>> [restore-flows] disabled local-notes refused after restore (HTTP {st})")
PY
m2="$(run_rehearsal_psql elsa-desktop-db -t -A -c 'SELECT v FROM _restore_marker;')"
[ "$m2" = "42" ] || { echo "::error::repeated restore after after_pin/after_one_registered wiped DB!" >&2; exit 1; }
run_rehearsal_psql elsa-desktop-db -c 'DROP TABLE _restore_marker;' >/dev/null
check_resume_env desktop-cell-1 ""
check_resume_env desktop-cell-2 ""
check_restored_desktop
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# Point 6: finished move (done-desktop.env only) AND preflight failure followed by restore MUST be refused!
snapshot_pool_state desktop "${WORK_DIR}/ref-5-fin.before"
rc=0; fin_rest="$(RESTORE_MOVE_ID="$OP_PRE_REST" run_wrapper "rehearsal-rest-finished" restore "" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "restore_no_unfinished_move" <<<"$fin_rest"; then
  echo "::error::restore on finished move was not refused!" >&2; exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-5-fin.after"
assert_pool_state_unchanged "refusal-5 (restore after pool opened)" "${WORK_DIR}/ref-5-fin.before" "${WORK_DIR}/ref-5-fin.after"
record_refusal "5_post_open" "restore_no_unfinished_move"
# The Compose file names another image for the database than the one it runs, or one that is not on the host.
for db_image in "$OLD_IMAGE" "postgres:not-on-this-host"; do
  db_case="db_image"; if [ "$db_image" != "$OLD_IMAGE" ]; then db_case="db_image_missing"; fi
  printf 'services:\n  elsa-desktop-db:\n    image: %s\n' "$db_image" > "${WORK_DIR}/db-image.yml"
  refused "$db_case" preflight_db_image desktop full "rehearsal-${db_case}" upgrade "$NEW_TAG" 0 EXTRA_COMPOSE_FILES="${EXTRA_FILES}:${WORK_DIR}/db-image.yml"
done
refused low_disk preflight_disk desktop full "rehearsal-preflight-fail" upgrade "$NEW_TAG" 0 MIN_FREE_MIB=999999999
RESTORE_MOVE_ID="$OP_PRE_REST" refused 5_after_low_disk restore_no_unfinished_move desktop full "rehearsal-rest-after-pf" restore "" 0
section_done "3d. restore finished on real backup (${OLD_TAG}), saved runs advanced, finished & preflight-fail restores refused"

# 3e. Real-cell unreadable post-move manifest: block ONLY /internal/brain/v1/manifest on desktop-cell-1
#     after move-desktop.env is written (cell itself stays healthy on /health) -> move refuses with
#     post_move_manifest_unreadable, prints single restore step to stdout & GITHUB_STEP_SUMMARY,
#     pool stays closed (503 CELL.UNAVAILABLE) -> run the exact printed step -> old image live,
#     pre-move run still visible and answerable, pool open.
unread_run_id="$(python3 - "$GATEWAY_URL" "$KEY_DIR" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, "tests/cell-upgrade")
import driver
d = driver.build_clients(sys.argv[1], Path(sys.argv[2]))["desktop"]
st, _, body = d.request("POST", "/v1/workflows/start", {
    "workflow_id": "hold-notes",
    "issue": driver.make_issue("Unreadable manifest pre-move run", []),
    "protocol_version": "v2",
}, caps=driver.CAP_BY_RUN_ID)
if st != 200 or not body.get("run_id"):
    raise SystemExit(f"failed to start pre-move run for 3e: HTTP {st} {body}")
print(body["run_id"])
PY
)"
# The start that is sent again after a restore belongs to this short drill, not to the long one of section 3:
# the gateway keeps the answer to a start for 15 minutes only.
python3 tests/cell-upgrade/driver.py start-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
OP_UNREAD="rehearsal-upg-unread-manifest"
unread_sum="${WORK_DIR}/unread-summary.md"
unread_hits="${WORK_DIR}/unread-manifest.hits"
rm -f "$unread_sum" "$unread_hits"
: > "$unread_sum"
rc=0; unread_out="$(PATH="${BARRIER_BIN}:${PATH}" \
  GITHUB_STEP_SUMMARY="$unread_sum" \
  REHEARSAL_BLOCK_MANIFEST_SVC="desktop-cell-1" \
  REHEARSAL_BLOCK_MANIFEST_AFTER_FILE="${STATE_DIR}/move-desktop.env" \
  REHEARSAL_BLOCK_MANIFEST_HITS="$unread_hits" \
  run_wrapper "$OP_UNREAD" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
hit_cnt=0
if [ -f "$unread_hits" ]; then hit_cnt="$(wc -l < "$unread_hits" | tr -d ' ')"; fi
if [ "$hit_cnt" -lt 2 ]; then
  echo "::error::3e: manifest block did not intercept post-move reads (hits=${hit_cnt}, rc=${rc})" >&2; exit 1
fi
if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$unread_out" \
   || ! grep -q "desktop-cell-1" <<<"$unread_out" || ! grep -q "nothing was lost" <<<"$unread_out" \
   || ! grep -q "within 120s" <<<"$unread_out"; then
  echo "::error::3e: unreadable post-move manifest did not return post_move_manifest_unreadable (rc=${rc}): ${unread_out}" >&2; exit 1
fi
if ! grep -q "post_move_manifest_unreadable" "$unread_sum" \
   || ! grep -q "pool_upgrade_restore_move_id=${OP_UNREAD}" "$unread_sum" \
   || ! grep -q "restores saved tag ${OLD_TAG}" "$unread_sum" \
   || grep -qF "$ADMIN_TOK" "$unread_sum"; then
  echo "::error::3e: GITHUB_STEP_SUMMARY missing expected text or leaked secret: $(cat "$unread_sum")" >&2; exit 1
fi
# Pool must be closed (503 CELL.UNAVAILABLE)
python3 - "$GATEWAY_URL" "$KEY_DIR" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, "tests/cell-upgrade")
import driver
d = driver.build_clients(sys.argv[1], Path(sys.argv[2]))["desktop"]
st, _, body = d.request("POST", "/v1/workflows/active", {}, caps=driver.CAP_BY_RUN_ID,
                        timeout=driver.CLOSED_POOL_REQUEST_TIMEOUT)
if st != 503 or body.get("code") != "CELL.UNAVAILABLE":
    raise SystemExit(f"3e: expected 503 CELL.UNAVAILABLE while pool closed, got HTTP {st} {body}")
PY
# Parse and execute the exact printed restore step from the summary
parsed_act="$(sed -nE 's/.*pool_upgrade_action=([a-z_]+).*/\1/p' "$unread_sum" | head -n1)"
parsed_pool="$(sed -nE 's/.*pool_upgrade_pool=([a-z]+).*/\1/p' "$unread_sum" | head -n1)"
parsed_mid="$(sed -nE 's/.*pool_upgrade_restore_move_id=([A-Za-z0-9._-]+).*/\1/p' "$unread_sum" | head -n1)"
if [ "$parsed_act" != "restore" ] || [ "$parsed_pool" != "desktop" ] || [ "$parsed_mid" != "$OP_UNREAD" ]; then
  echo "::error::3e: could not parse exact next step from summary (act=${parsed_act} pool=${parsed_pool} mid=${parsed_mid})" >&2; exit 1
fi
unread_rest_out="$(MOVE_POOL="$parsed_pool" RESTORE_MOVE_ID="$parsed_mid" run_wrapper "rehearsal-rest-unread" "$parsed_act" "" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$unread_rest_out" \
  || { echo "::error::3e: printed restore step did not finish cleanly: ${unread_rest_out}" >&2; exit 1; }
for cell in desktop-cell-1 desktop-cell-2; do
  img_now="$(dc ps --format '{{.Image}}' "$cell" | head -n1)"
  [ "$img_now" = "${IMAGE_REPO}:${OLD_TAG}" ] \
    || { echo "::error::3e: ${cell} image after restore is ${img_now}, expected ${IMAGE_REPO}:${OLD_TAG}" >&2; exit 1; }
done
python3 tests/cell-upgrade/driver.py verify-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
python3 - "$GATEWAY_URL" "$KEY_DIR" "$unread_run_id" <<'PY'
from pathlib import Path
import sys
sys.path.insert(0, "tests/cell-upgrade")
import driver
d = driver.build_clients(sys.argv[1], Path(sys.argv[2]))["desktop"]
rid = sys.argv[3]
st, _, act = d.request("POST", "/v1/workflows/active", {}, caps=driver.CAP_BY_RUN_ID, retries=5)
if st != 200 or not any(r.get("run_id") == rid for r in (act.get("runs") or [])):
    raise SystemExit(f"3e: pre-move run {rid} not visible in /active after restore: HTTP {st} {act}")
st2, _, cont = d.request("POST", "/v1/workflows/continue", {"run_id": rid}, caps=driver.CAP_BY_RUN_ID, retries=5)
token = (cont.get("next") or {}).get("run_token")
if st2 != 200 or not token:
    raise SystemExit(f"3e: pre-move run {rid} not answerable via /continue after restore: HTTP {st2} {cont.get('code')} {cont.get('outcome')}")
st3, _, can = d.request("POST", "/v1/workflows/cancel", {"run_token": token}, caps=driver.CAP_BY_RUN_ID, retries=5)
if st3 != 200:
    raise SystemExit(f"3e: pre-move run {rid} cancel cleanup failed: HTTP {st3} {can}")
print(f">>> [3e-unread-manifest] restore from printed step succeeded; pre-move run {rid[:12]} visible, answerable, and cleaned up")
PY
section_done "3e_unread. unreadable post-move manifest (hits=${hit_cnt}): post_move_manifest_unreadable + summary + printed restore step -> old image live & run intact"

# Refusal 4a: one cell started again during the move (after compose stop, while backup runs).
# upgrade-cell-pool.sh must detect it at the second assert_pool_stopped (still_running) before
# starting any engine-29 container, and return cleanly to engine 27.
snapshot_pool_state desktop "${WORK_DIR}/ref-4a.before" stored
ref4a_log="${WORK_DIR}/ref-4a.log"
ref4a_held="${WORK_DIR}/ref-4a.held"
ref4a_go="${WORK_DIR}/ref-4a.go"
rm -f "$ref4a_log" "$ref4a_held" "$ref4a_go"
# The move's backup is held until the restarted cell really runs, so the check after it must see it.
run_wrapper "rehearsal-ref-4a-running" upgrade "$NEW_TAG" 0 \
  PATH="${BARRIER_BIN}:${PATH}" \
  REHEARSAL_HOLD_KIND="backup_dump" \
  REHEARSAL_HOLD_IF_FILE="${STATE_DIR}/move-desktop.env" \
  REHEARSAL_HOLD_STARTED="$ref4a_held" \
  REHEARSAL_HOLD_RELEASE="$ref4a_go" \
  >"$ref4a_log" 2>&1 &
ref4a_pid=$!
restarted_4a=0
for _ in $(seq 1 900); do
  if [ -f "$ref4a_held" ]; then
    dc start desktop-cell-1 >/dev/null 2>&1 || true
    if [ "$(docker inspect --format '{{.State.Running}}' "$(dc ps -aq desktop-cell-1 | head -n1)")" = "true" ]; then restarted_4a=1; fi
    break
  fi
  kill -0 "$ref4a_pid" 2>/dev/null || break
  sleep 0.2
done
: > "$ref4a_go"
ref4a_rc=0; wait "$ref4a_pid" || ref4a_rc=$?
if [ "$restarted_4a" -ne 1 ] || [ "$ref4a_rc" -eq 0 ] || ! grep -q "still_running" "$ref4a_log"; then
  echo "::error::Refusal 4a (cell restarted during move) did not refuse with still_running (restarted=${restarted_4a} rc=${ref4a_rc})" >&2
  tail -n 30 "$ref4a_log" >&2 || true
  exit 1
fi
if grep -q "Starting desktop-cell-1 and desktop-cell-2 together" "$ref4a_log"; then
  echo "::error::Refusal 4a: new cells were started while an old cell was still running" >&2
  exit 1
fi
for cell in desktop-cell-1 desktop-cell-2; do
  cid_4a="$(dc ps -q "$cell" | head -n1)"
  img_4a="$(docker inspect --format '{{.Image}}' "$cid_4a")"
  [ "$img_4a" = "$old_img_id" ] || { echo "::error::Refusal 4a: ${cell} image changed from old_img_id" >&2; exit 1; }
done
snapshot_pool_state desktop "${WORK_DIR}/ref-4a.after" stored
assert_pool_state_unchanged "refusal-4a (cell restarted during move)" "${WORK_DIR}/ref-4a.before" "${WORK_DIR}/ref-4a.after"
assert_claim_locks_only_rose "refusal-4a" "${WORK_DIR}/ref-4a.before.locks" "${WORK_DIR}/ref-4a.after.locks"
record_refusal "4a" "still_running"
echo ">>> [refusal-4a] cell restarted during move: rc=${ref4a_rc} $(grep 'still_running\|is still running' "$ref4a_log" | head -n1)"
section_done "3d1. Refusal 4a (cell restarted during move refused before new cells start; back on OLD image)"

# C-4 rehearsal check: plant a flow version (engine28-notes, requires >=28) that only the new
# engine can load, enabled AFTER preflight (while the pool is closed at after_stop) so the
# forecast could not see it. Resuming the upgrade MUST refuse (post_move_flows_changed) and
# keep the pool CLOSED; the printed step (publish a corrected, higher list, then restore) brings the pool back.
kill_pg_at "after_stop" "rehearsal-c4-planted" upgrade "$NEW_TAG"
: > "${CELL_CONTRACT_STORE_DIR}/.block-saas"
cp "${CELL_CONTRACT_STORE_DIR}/next/5/${FLOWS_CHANNEL}/index.json" \
  "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
rc=0; c4_out="$(run_wrapper "rehearsal-c4-planted" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
cp "${CELL_CONTRACT_STORE_DIR}/next/6/${FLOWS_CHANNEL}/index.json" \
  "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
rm -f "${CELL_CONTRACT_STORE_DIR}/.block-saas"
if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_changed" <<<"$c4_out"; then
  echo "::error::C-4 planted newly-startable version was not refused by post-move check (rc=${rc})" >&2; exit 1
fi
grep -q '^- Next step: publish a flow list with a higher number .*pool_upgrade_action=restore, .*pool_upgrade_restore_move_id=rehearsal-c4-planted$' <<<"$c4_out" \
  || { echo "::error::C-4 planted flow: the printed step does not name the corrected list and the restore" >&2; exit 1; }
assert_desktop_offline "refused planted flow"
c4_rest="$(RESTORE_MOVE_ID="rehearsal-c4-planted" run_wrapper "rehearsal-c4-restore" restore "" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$c4_rest" \
  || { echo "::error::C-4 cleanup restore did not finish" >&2; exit 1; }
section_done "3d2. C-4 planted newly-startable version kept pool closed; restore succeeded"

# 3e. Go-back drill (OLD -> NEW): Desktop runs OLD_IMAGE, starts moving to NEW_TAG,
#     fails with unclean_stop before any new cell starts, and proves by image ID that
#     both cells run OLD_IMAGE again (distinct from NEW_IMAGE).
kill_pg_at "after_one_offline" "rehearsal-unclean-old-to-new" upgrade "$NEW_TAG"
kill_cell_unclean desktop-cell-1
rc=0; unc_out="$(run_wrapper "rehearsal-unclean-old-to-new" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "unclean_stop" <<<"$unc_out"; then
  if [ "$rc" -eq 0 ]; then
    echo "::error::unclean stop (OLD->NEW) unexpectedly succeeded (rc=0)" >&2
  else
    echo "::error::unclean stop (OLD->NEW) failed without unclean_stop (rc=${rc})" >&2
  fi
  echo "--- last 25 lines of move output ---" >&2
  tail -n 25 <<<"$unc_out" >&2
  exit 1
fi
assert_went_back "unclean stop (OLD->NEW)" "$unc_out" "$old_img_id"
section_done "3e_unclean. OLD->NEW failure before new cells start went back to OLD image (verified by image ID)"

# 3f. Production move order (SaaS first, then Desktop):
#     clean SaaS OLD->NEW move -> read back (gateway + full-table clone verification) ->
#     one normal deploy with the SaaS pin protecting SaaS while Desktop stays on OLD_IMAGE.
saas_first_out="$(MOVE_POOL=saas run_wrapper "rehearsal-saas-first-upg" upgrade "$NEW_TAG" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=upgrade pool=saas tag=${NEW_TAG}$" <<<"$saas_first_out" \
  || { echo "::error::SaaS-first upgrade did not finish with POOL_MOVE_DONE" >&2; exit 1; }
saas_first_line="$(extract_timing saas upgrade "$saas_first_out")"
echo "$saas_first_line"
check_resume_env saas-cell-1 "true"
check_resume_env saas-cell-2 "true"
check_lock_pool_size after saas-cell-1 saas-cell-2
python3 tests/cell-upgrade/driver.py check-saas "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/seed.py verify-after-move saas "$PROJ" "$WORK_DIR" "$REPO_ROOT" "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "$SEED_STATE_JSON"

[ -f "${STATE_DIR}/pin-saas.env" ] || { echo "::error::pin-saas.env missing after SaaS-first move" >&2; exit 1; }
cp "${WORK_DIR}/.env" "${WORK_DIR}/saas-pin-old-gh.env"
sed -i "s|^TAMMA_ELSA_SAAS_IMAGE=.*|TAMMA_ELSA_SAAS_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/saas-pin-old-gh.env"
COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/saas-pin-old-gh.env" "$STATE_DIR" "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" >/dev/null
grep -q "^TAMMA_ELSA_SAAS_IMAGE=${NEW_IMAGE}$" "${WORK_DIR}/saas-pin-old-gh.env" \
  || { echo "::error::SaaS pin did not protect against old tag during normal deploy" >&2; exit 1; }
grep -q "^TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}$" "${WORK_DIR}/saas-pin-old-gh.env" \
  || { echo "::error::normal deploy changed Desktop image while only SaaS had moved" >&2; exit 1; }
[ -f "${STATE_DIR}/pin-saas.env" ] || { echo "::error::SaaS pin cleared prematurely while saved var was old" >&2; exit 1; }
section_done "3f. SaaS-first move (OLD->NEW), read back, and normal deploy with SaaS pin"
fi

if [ "$REHEARSAL_PART" = "all" ] || [ "$REHEARSAL_PART" = "part2" ]; then
if [ "$REHEARSAL_PART" = "part2" ]; then
  snapshot_pool_state desktop "${WORK_DIR}/ref-1a.before"
  # State part 1 leaves: flow list 6 (the same flows as list 4), one earlier Desktop move that was restored (its real
  # backup is still there) with the restored runs checked and finished, and SaaS on NEW with its pin.
  publish_flow_list 6
  OP_PRE_REST="rehearsal-upg-pre-rest"
  python3 tests/cell-upgrade/driver.py start-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
  kill_pg_at "after_one_started" "$OP_PRE_REST" upgrade "$NEW_TAG"
  prep_rest="$(RESTORE_MOVE_ID="$OP_PRE_REST" run_wrapper "rehearsal-rest-1" restore "" 0 2>&1)"
  grep -q "^POOL_MOVE_DONE action=restore pool=desktop tag=${OLD_TAG}$" <<<"$prep_rest" \
    || { echo "::error::preparation: Desktop restore did not finish" >&2; tail -n 25 <<<"$prep_rest" >&2; exit 1; }
  check_resume_env desktop-cell-1 ""
  check_resume_env desktop-cell-2 ""
  python3 tests/cell-upgrade/driver.py verify-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-restore
  check_restored_desktop
  prepare_move_to_new saas "rehearsal-saas-first-upg"
  section_done "prepared part 2: earlier Desktop move restored from its real backup, SaaS on ${NEW_TAG}"
fi
# 4. Full upgrade kill drills (OLD -> NEW) + Point 7 overdue timer + Point 8 finished-run cell read:
#    Use a generous rehearsal-only deadline (default 135s) covering 3 kill drills, 2x 10s drain,
#    and up to a 60s container stop on a slow runner so the deadline stays strictly after stop.
REHEARSAL_TIMER_SECONDS="${REHEARSAL_TIMER_SECONDS:-135}"
python3 tests/cell-upgrade/driver.py start-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move
python3 tests/cell-upgrade/driver.py seed-timer "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "$REHEARSAL_TIMER_SECONDS"
OP_UPG="rehearsal-upg-1"

kill_pg_at "after_one_offline" "$OP_UPG" upgrade "$NEW_TAG"
section_done "4a. upgrade kill #1 after_one_offline: PGID & lock gone, SaaS OK"

kill_pg_at "during_stop" "$OP_UPG" upgrade "$NEW_TAG"
kill_pg_at "after_stop" "$OP_UPG" upgrade "$NEW_TAG" RUN_ATTEMPT=2
# Point 7 (part 1): require BOTH old container IDs exist and report stopped (exited false),
# record stop_confirmed_ms, verify deadline has NOT passed yet and both the unfinished run and
# stored Elsa.Delay timer bookmark exist in Postgres BEFORE the deadline.
for old_c in desktop-cell-1 desktop-cell-2; do
  old_cid="$(dc ps -aq "$old_c" | head -n1)"
  [ -n "$old_cid" ] || { echo "::error::${old_c} container ID missing after after_stop!" >&2; exit 1; }
  old_state="$(docker inspect --format '{{.State.Status}} {{.State.Running}}' "$old_cid")"
  [ "$old_state" = "exited false" ] \
    || { echo "::error::${old_c} state was '${old_state}' (expected 'exited false') after after_stop!" >&2; exit 1; }
done
stop_confirmed_ms="$(python3 -c 'import time; print(int(time.time()*1000))')"
timer_run_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["timer_run"]["run_id"])' "$RUNS_JSON")"
timer_exp_ms="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["timer_run"]["expires_at_ms"])' "$RUNS_JSON")"
[ "$stop_confirmed_ms" -lt "$timer_exp_ms" ] \
  || { echo "::error::timer deadline (${timer_exp_ms}) already passed before old containers stopped (${stop_confirmed_ms})!" >&2; exit 1; }
check_timer_stopped_db() {
  local phase_lbl="$1" row
  row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$timer_run_id" <<'SQL'
SELECT COUNT(DISTINCT w."Id") || '|' || COALESCE(MIN(w."Status"), '') || '|' ||
       COALESCE(MIN(w."FinishedAt"::text), 'NULL') || '|' ||
       COUNT(b."Id") FILTER (WHERE b."Name" = 'Elsa.Delay')
FROM "Elsa"."WorkflowInstances" w
LEFT JOIN "Elsa"."Bookmarks" b ON b."WorkflowInstanceId" = w."Id"
WHERE w."CorrelationId" = :'run_id' AND w."ParentWorkflowInstanceId" IS NULL;
SQL
)"
  [ "$row" = "1|Running|NULL|1" ] \
    || { echo "::error::[timer ${phase_lbl}] timer_run stopped-DB check did not match expected running/bookmark state" >&2; exit 1; }
}
check_timer_stopped_db "before-deadline"
after_before_query_ms="$(python3 -c 'import time; print(int(time.time()*1000))')"
[ "$after_before_query_ms" -lt "$timer_exp_ms" ] \
  || { echo "::error::timer deadline (${timer_exp_ms}) already passed by the time before-deadline DB check finished (${after_before_query_ms})!" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py check-closed-pool "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
# Wait relative to the stored deadline until strictly past expires_at_ms while both old cells stay stopped.
python3 -c 'import sys,time; rem=(int(sys.argv[1])+2000-int(time.time()*1000))/1000.0; rem>0 and time.sleep(rem)' "$timer_exp_ms"
check_timer_stopped_db "after-deadline-still-stopped"
# Assert no old cell sessions remain before starting the first new cell, and age time-limit
# parity runs while desktop cells are stopped so the target's startup sweep checks them.
assert_no_cell_sessions desktop "after-stop-before-${NEW_TAG}"
age_time_limit_runs tl_control_move_run tl_ret_control_move_run
cp "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}|" "${WORK_DIR}/incoming.env"
filt_out="$(COMPOSE_PROJECT="$PROJ" bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/incoming.env" "$STATE_DIR" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"${WORK_DIR}/filt.err")" \
  || { echo "::error::normal deploy's pin step failed during an unfinished move: $(cat "${WORK_DIR}/filt.err")" >&2; exit 1; }
if [ "$filt_out" != "saas-cell-1=saas saas-cell-2=saas" ] || ! grep -q "unfinished whole-pool move" "${WORK_DIR}/filt.err"; then
  echo "::error::normal deploy did not skip exactly the pool with the unfinished move (cells: ${filt_out}): $(cat "${WORK_DIR}/filt.err")" >&2; exit 1
fi
section_done "4b. upgrade kill #2 during_stop: both old cells stopped, timer verified before & after deadline while stopped, 6-endpoint 503"

# Note (Point 7): once the first new cell starts here, Elsa's startup scheduler MAY fire the
# overdue DelayFor timer before the gateway opens; the guarantee is one firing after stop_confirmed_ms.
kill_pg_at "after_one_started" "$OP_UPG" upgrade "$NEW_TAG" RUN_ATTEMPT=2
sample_db_conns desktop "during-move-half-started"
# Refusal 2a: lower-engine upgrades BEFORE the pool is opened (after engine 29 started):
#   - 2a_old:    to OLD_TAG (7b9904a) -> exact code upgrade_to_old_image
#   - 2a_engine: to another lower approved engine (sha-6ddd6c0 = engine 25) -> exact code downgrade_engine_refused
snapshot_pool_state desktop "${WORK_DIR}/ref-2a.before"
rc=0; ref2a_out="$(run_wrapper "rehearsal-ref-2a-down" upgrade "$OLD_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_old_image" <<<"$ref2a_out"; then
  echo "::error::Refusal 2a (lower engine OLD_TAG before open) did not return upgrade_to_old_image (rc=${rc}): ${ref2a_out}" >&2; exit 1
fi
echo ">>> [refusal-2a-old] lower engine OLD_TAG before pool opened (29->27): rc=${rc} $(grep '::error' <<<"$ref2a_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-2a.after"
assert_pool_state_unchanged "refusal-2a-old (OLD_TAG before open)" "${WORK_DIR}/ref-2a.before" "${WORK_DIR}/ref-2a.after"
record_refusal "2a_old" "upgrade_to_old_image"

docker tag "$NEW2_IMAGE" "${IMAGE_REPO}:sha-6ddd6c0"
snapshot_pool_state desktop "${WORK_DIR}/ref-2a-eng.before"
rc=0; ref2ae_out="$(run_wrapper "rehearsal-ref-2a-eng25" upgrade "sha-6ddd6c0" 0 2>&1)" || rc=$?
docker rmi "${IMAGE_REPO}:sha-6ddd6c0" >/dev/null 2>&1 || true
if [ "$rc" -eq 0 ] || ! grep -q "downgrade_engine_refused" <<<"$ref2ae_out"; then
  echo "::error::Refusal 2a_engine (engine 25 before open) did not return downgrade_engine_refused (rc=${rc}): ${ref2ae_out}" >&2; exit 1
fi
echo ">>> [refusal-2a-engine] lower engine 25 before pool opened (29->25): rc=${rc} $(grep '::error' <<<"$ref2ae_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-2a-eng.after"
assert_pool_state_unchanged "refusal-2a-engine (engine 25 before open)" "${WORK_DIR}/ref-2a-eng.before" "${WORK_DIR}/ref-2a-eng.after"
record_refusal "2a_engine" "downgrade_engine_refused"

# Refusal 5 (another move's real backup ID): take the newest Desktop backup that is not this move's.
other_backup="$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz' ! -name "elsa-desktop-${OP_UPG}.pgdump.gz" -printf '%T@ %f\n' | sort -rn | head -n1 | cut -d' ' -f2-)"
[ -n "$other_backup" ] || { echo "::error::no backup of an earlier Desktop move to try" >&2; exit 1; }
other_move_id="${other_backup#elsa-desktop-}"
other_move_id="${other_move_id%.pgdump.gz}"
snapshot_pool_state desktop "${WORK_DIR}/ref-5-other.before"
rc=0; ref5o_out="$(RESTORE_MOVE_ID="$other_move_id" run_wrapper "rehearsal-ref-5-other-mid" restore "" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "restore_move_id_mismatch" <<<"$ref5o_out"; then
  echo "::error::Refusal 5 (another move's backup ID) was not refused (rc=${rc}): ${ref5o_out}" >&2; exit 1
fi
echo ">>> [refusal-5-other-move] restore with earlier move ID (${other_move_id}): rc=${rc} $(grep '::error' <<<"$ref5o_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-5-other.after"
assert_pool_state_unchanged "refusal-5 (another move's backup ID)" "${WORK_DIR}/ref-5-other.before" "${WORK_DIR}/ref-5-other.after"
record_refusal "5_other_move" "restore_move_id_mismatch"
section_done "4c. upgrade kill #3 after_one_started (attempt 2 continuation, half-started pool) + Refusal 2a & 5: PGID & lock gone, SaaS OK"

kill_pg_at "after_pin" "$OP_UPG" upgrade "$NEW_TAG"
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin file missing at after_pin" >&2; exit 1; }
section_done "4d. upgrade kill #4 after_pin: PGID & lock gone, pin present, SaaS OK"

kill_pg_at "after_one_registered" "$OP_UPG" upgrade "$NEW_TAG"
# Point 6: restore once PHASE=reopening has begun MUST be refused (even with matching RESTORE_MOVE_ID)!
snapshot_pool_state desktop "${WORK_DIR}/ref-5-uprop.before"
rc=0; reop_rest="$(RESTORE_MOVE_ID="$OP_UPG" run_wrapper "rehearsal-rest-reopening" restore "" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "reopening_locked" <<<"$reop_rest"; then
  echo "::error::restore during PHASE=reopening was not refused!" >&2; exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-5-uprop.after"
assert_pool_state_unchanged "refusal-5 (restore while an upgrade reopens)" "${WORK_DIR}/ref-5-uprop.before" "${WORK_DIR}/ref-5-uprop.after"
record_refusal "5_upgrade_reopening" "reopening_locked"
# Round 6 Point 2: desktop killed after 1 cell registered -> saas MUST refuse!
snapshot_pool_state desktop "${WORK_DIR}/ref-other-unf.desktop.before"
snapshot_pool_state saas "${WORK_DIR}/ref-other-unf.saas.before"
rc=0; saas_early="$(MOVE_POOL=saas run_wrapper "rehearsal-saas-early" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "(other_pool_unfinished)" <<<"$saas_early"; then
  echo "::error::saas move was not refused with other_pool_unfinished while desktop was unfinished (1 cell registered)!" >&2; exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-other-unf.desktop.after"
snapshot_pool_state saas "${WORK_DIR}/ref-other-unf.saas.after"
assert_pool_state_unchanged "other pool unfinished (desktop)" "${WORK_DIR}/ref-other-unf.desktop.before" "${WORK_DIR}/ref-other-unf.desktop.after"
assert_pool_state_unchanged "other pool unfinished (saas)" "${WORK_DIR}/ref-other-unf.saas.before" "${WORK_DIR}/ref-other-unf.saas.after"
record_refusal "other_unfinished" "other_pool_unfinished"
section_done "4d2. kill after_one_registered on desktop: restore refused (reopening_locked) & saas refused"

kill_pg_at "before_final_line" "$OP_UPG" upgrade "$NEW_TAG"
if [ -f "${STATE_DIR}/move-desktop.env" ] || [ ! -f "${STATE_DIR}/done-desktop.env" ]; then
  echo "::error::expected done-desktop.env after before_final_line kill" >&2
  exit 1
fi

# Re-run with the SAME OP_ID as attempt 2: done file prints final line and does nothing!
idem_out="$(RUN_ATTEMPT=2 run_wrapper "$OP_UPG" upgrade "$NEW_TAG" 0 2>&1)"
grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$idem_out" \
  || { echo "::error::same OP_ID retry did not print POOL_MOVE_DONE" >&2; exit 1; }
if grep -q "Closing pool" <<<"$idem_out"; then
  echo "::error::same OP_ID retry re-closed the pool instead of using done file" >&2; exit 1
fi
[ "$(find "$STATE_DIR" -maxdepth 1 -name "elsa-desktop-${OP_UPG}.pgdump.gz" | wc -l | tr -d ' ')" -eq 1 ] \
  || { echo "::error::expected exactly 1 backup for ${OP_UPG}" >&2; exit 1; }

check_resume_env desktop-cell-1 "true"
check_resume_env desktop-cell-2 "true"
check_resume_env saas-cell-1    "true"
check_resume_env saas-cell-2    "true"
check_lock_pool_size after desktop-cell-1 desktop-cell-2

# Point 7 (part 2): read /v1/workflows/events FIRST (WITHOUT /continue!) and verify DB state.
python3 tests/cell-upgrade/driver.py verify-timer "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "$stop_confirmed_ms"
timer_db="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$timer_run_id" <<'SQL'
SELECT COUNT(DISTINCT w."Id") || '|' || COALESCE(MIN(w."Status"), '') || '|' ||
       COALESCE(CAST(FLOOR(EXTRACT(EPOCH FROM MIN(w."FinishedAt")) * 1000) AS bigint)::text, '0') || '|' ||
       COUNT(b."Id")
FROM "Elsa"."WorkflowInstances" w
LEFT JOIN "Elsa"."Bookmarks" b ON b."WorkflowInstanceId" = w."Id"
WHERE w."CorrelationId" = :'run_id' AND w."ParentWorkflowInstanceId" IS NULL;
SQL
)"
IFS='|' read -r t_cnt t_st t_fin_ms t_bms <<<"$timer_db"
if [ "$t_cnt" != "1" ] || [ "$t_st" != "Finished" ] || [ "$t_bms" != "0" ] || [ "$t_fin_ms" -lt "$stop_confirmed_ms" ]; then
  echo "::error::timer_run post-move DB check did not match expected Finished state with 0 bookmarks" >&2; exit 1
fi

# Time-limit parity check on target: verify startup sweep closed tl_control_move_run and
# left all 6 protected runs (a, b1, b2, b3, c, d) Running before verify-reopened finishes (a) & (c).
verify_time_limit_sweep "after-move-${NEW_TAG}" tl_control_move_run tl_ret_control_move_run
sample_db_conns desktop "on-${NEW_TAG}"
sample_db_conns saas    "on-${NEW_TAG}"

python3 tests/cell-upgrade/driver.py verify-repeat "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move
python3 tests/cell-upgrade/driver.py verify-reopened "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" after-move "$SEED_STATE_JSON"
python3 tests/cell-upgrade/seed.py verify-3level-after-cancel "$PROJ" "$WORK_DIR" "$REPO_ROOT" "$RUNS_JSON"

# Cancel widest fan-out run on target while sampling DB connections.
python3 tests/cell-upgrade/driver.py cancel-wide "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" &
cw_pid=$!
while kill -0 "$cw_pid" 2>/dev/null; do
  sample_db_conns desktop "on-${NEW_TAG}-cancel-wide"
  sleep 0.2
done
wait "$cw_pid"
sample_db_conns desktop "on-${NEW_TAG}-after-cancel-wide"
echo ">>> [db-conns] PEAK client_connections desktop=${DB_PEAK_DESKTOP} saas=${DB_PEAK_SAAS}"

# Addition 3: after runs started/advanced on target following reopening, restore MUST be refused!
RESTORE_MOVE_ID="$OP_UPG" refused 5_after_new_runs restore_no_unfinished_move desktop full "rehearsal-rest-post-reopen" restore "" 0
echo ">>> [after-move] restore after post-reopen ${NEW_TAG} runs refused (restore_no_unfinished_move)"

# Point 8: prove finished_run read actually hits the upgraded 7b9904a cell (not Redis alone!),
# returns the exact same instance & complete ending, and nothing new started in Postgres.
ev_hits_before="$(dc logs --no-color desktop-cell-1 desktop-cell-2 2>/dev/null | grep -c 'HTTP POST /internal/brain/v1/workflows/events responded 200' || true)"
python3 tests/cell-upgrade/driver.py verify-finished-cell "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
ev_hits_after="$(dc logs --no-color desktop-cell-1 desktop-cell-2 2>/dev/null | grep -c 'HTTP POST /internal/brain/v1/workflows/events responded 200' || true)"
[ "$ev_hits_after" -eq $((ev_hits_before + 1)) ] \
  || { echo "::error::finished_run /events did not hit upgraded desktop cell (before=${ev_hits_before} after=${ev_hits_after})" >&2; exit 1; }
post_fin_row="$(run_rehearsal_psql elsa-desktop-db -t -A -v run_id="$finished_run_id" <<'SQL'
SELECT COUNT(*) || '|' || COALESCE(MIN("Id"), '') || '|' || COALESCE(MIN("Status"), '') || '|' || COALESCE(MIN("FinishedAt"::text), '')
FROM "Elsa"."WorkflowInstances" WHERE "CorrelationId" = :'run_id' AND "ParentWorkflowInstanceId" IS NULL;
SQL
)"
[ "$post_fin_row" = "$pre_fin_row" ] \
  || { echo "::error::post-move finished_run DB check failed (row changed after replay/read)" >&2; exit 1; }
python3 tests/cell-upgrade/driver.py check-saas      "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/seed.py verify-after-move desktop "$PROJ" "$WORK_DIR" "$REPO_ROOT" "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON" "$SEED_STATE_JSON"
section_done "4e. upgrade done + idempotency, Point 7 overdue timer (/events first, no /continue), Point 8 finished replay + upgraded-cell hit proof"

# 4f. Explicit check (#167): requests sent while the pool is closed just before reopening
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
section_done "4f. closed-pool hold: requests sent before reopen were held and returned HTTP 200 on reopen"

# 4g. Engine-28 run after going back to 7b9904a:
#     (a) Real restore of OP_UPG's pre-move backup after starting an engine-28 run on NEW_IMAGE:
#         verify gateway answers on /open, /active, /continue, /cancel, /open/cancel are clear
#         and non-repeating (no 5xx).
#     (b) Separately, 7b9904a on a DB that still contains engine-28 runs aged past:
#         - 24h parked-run sweep (UpdatedAt = -25h)
#         - 46h Desktop retention idle limit (UpdatedAt = -48h, CreatedAt = -50h)
#         - 166h Desktop retention max-age cap (CreatedAt = -170h, UpdatedAt = -1h)
#         With hold-notes control runs proving both sweeps really ran on 7b9904a: all three
#         engine-28 runs must stay open & visible, return 409 needs_newer_cell on /continue,
#         and answer a cancel the same way.
cp "${CELL_CONTRACT_STORE_DIR}/next/7/${FLOWS_CHANNEL}/index.json" \
  "${CELL_CONTRACT_STORE_DIR}/${FLOWS_CHANNEL}/index.json"
wait_pool_flow_seq desktop 7
python3 tests/cell-upgrade/driver.py seed-engine28 "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
e28_dump="${WORK_DIR}/e28-db.pgdump"
dc exec -T elsa-desktop-db pg_dump -U elsa -d elsa -Fc > "$e28_dump"

# Helper to switch desktop cells to a specific image and re-register them cleanly.
switch_desktop_cells() {
  local target_img="$1" c want_id got_id
  for c in desktop-cell-1 desktop-cell-2; do
    printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
      | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/offline" -H 'content-type: application/json' --data-binary "{\"cell_id\":\"${c}\"}" >/dev/null || true
  done
  dc stop -t 30 desktop-cell-1 desktop-cell-2 >/dev/null
  if [ "$target_img" != "STOP_ONLY" ]; then
    sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${target_img}|" "${WORK_DIR}/.env"
    dc up -d --wait --wait-timeout 180 desktop-cell-1 desktop-cell-2 >/dev/null
    want_id="$(docker image inspect --format '{{.Id}}' "$target_img")"
    for c in desktop-cell-1 desktop-cell-2; do
      got_id="$(docker inspect --format '{{.Image}}' "$(dc ps -q "$c" | head -n1)")"
      if [ -z "$want_id" ] || [ "$got_id" != "$want_id" ]; then
        echo "::error::switch_desktop_cells: ${c} runs ${got_id}, expected ${target_img} (${want_id})" >&2; exit 1
      fi
    done
    echo ">>> [switch] both Desktop cells run ${target_img}"
    for c in desktop-cell-1 desktop-cell-2; do
      printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
        | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/register" -H 'content-type: application/json' \
            --data-binary "{\"cell_id\":\"${c}\",\"pool\":\"desktop\",\"base_url\":\"http://${c}:8080\",\"region\":\"\",\"weight\":100,\"max_tenants\":0}" >/dev/null
    done
  fi
}

# Helper: count (root_runs, answers_given, steps_finished) in elsa-desktop-db so a restore
# rehearsal can print the exact loss counts per kind without leaking any IDs.
count_desktop_progress() {
  run_rehearsal_psql elsa-desktop-db -t -A <<'SQL'
WITH roots AS (
  SELECT "Id", "Data", "DataCompressionAlgorithm"
  FROM "Elsa"."WorkflowInstances"
  WHERE "ParentWorkflowInstanceId" IS NULL
),
ev_counts AS (
  SELECT
    COUNT(*) AS root_cnt,
    COALESCE(SUM(
      CASE WHEN "DataCompressionAlgorithm" = 'None' AND "Data" LIKE '{%' THEN
        (SELECT COUNT(*) FROM jsonb_array_elements(
          COALESCE(("Data"::jsonb -> 'properties' ->> 'Tamma:BrainCell:Events')::jsonb, '[]'::jsonb)
        ) e WHERE e ->> 'kind' = 'run.resumed')
      ELSE 0 END
    ), 0) AS ans_cnt,
    COALESCE(SUM(
      CASE WHEN "DataCompressionAlgorithm" = 'None' AND "Data" LIKE '{%' THEN
        (SELECT COUNT(*) FROM jsonb_array_elements(
          COALESCE(("Data"::jsonb -> 'properties' ->> 'Tamma:BrainCell:Events')::jsonb, '[]'::jsonb)
        ) e WHERE (e ->> 'kind' = 'stage.changed' AND COALESCE((e ->> 'seq')::int, 0) > 2)
               OR e ->> 'kind' = 'run.finished')
      ELSE 0 END
    ), 0) AS step_cnt
  FROM roots
)
SELECT root_cnt || '|' || ans_cnt || '|' || step_cnt FROM ev_counts;
SQL
}

# 4g(a): Restore OP_UPG's real pre-move backup onto elsa-desktop-db and run 7b9904a.
switch_desktop_cells "STOP_ONLY"
pre_restore_counts="$(count_desktop_progress)"
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d postgres \
  -c "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='elsa' AND pid <> pg_backend_pid();" \
  -c "DROP DATABASE elsa;" -c "CREATE DATABASE elsa OWNER elsa;" >/dev/null 2>&1
gzip -dc "${STATE_DIR}/elsa-desktop-${OP_UPG}.pgdump.gz" \
  | dc exec -T elsa-desktop-db pg_restore -U elsa -d elsa --no-owner --no-privileges >/dev/null 2>&1
post_restore_counts="$(count_desktop_progress)"
IFS='|' read -r pre_r pre_a pre_s <<<"$pre_restore_counts"
IFS='|' read -r post_r post_a post_s <<<"$post_restore_counts"
lost_r=$((pre_r - post_r)); [ "$lost_r" -lt 0 ] && lost_r=0
lost_a=$((pre_a - post_a)); [ "$lost_a" -lt 0 ] && lost_a=0
lost_s=$((pre_s - post_s)); [ "$lost_s" -lt 0 ] && lost_s=0
echo ">>> [restore-loss] runs_begun=${lost_r} answers_given=${lost_a} steps_finished=${lost_s}"
switch_desktop_cells "$OLD_IMAGE"
python3 tests/cell-upgrade/driver.py verify-engine28-after-restore "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# 4g(b): Load DB that still contains the engine-28 runs, age them past 24h / 46h idle / 166h age,
#        and start 7b9904a so both parked-run and Desktop retention sweeps run.
switch_desktop_cells "STOP_ONLY"
dc exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d postgres \
  -c "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='elsa' AND pid <> pg_backend_pid();" \
  -c "DROP DATABASE elsa;" -c "CREATE DATABASE elsa OWNER elsa;" >/dev/null 2>&1
dc exec -T elsa-desktop-db pg_restore -U elsa -d elsa --no-owner --no-privileges < "$e28_dump" >/dev/null 2>&1

e28_age_out="${WORK_DIR}/e28-age.out"
python3 - "$RUNS_JSON" <<'PY' | run_rehearsal_psql elsa-desktop-db -t -A > "$e28_age_out"
import json, sys
runs = json.load(open(sys.argv[1]))
def q(s): return "'" + s.replace("'", "''") + "'"
specs = [
    ("e28_24h", runs["e28_24h_run"]["run_id"], "26 hours", "25 hours", "Running", 24, 26),
    ("e28_ctrl_24h", runs["e28_ctrl_24h_run"]["run_id"], "26 hours", "25 hours", "Running", 24, 26),
    ("e28_ret_idle", runs["e28_ret_idle_run"]["run_id"], "50 hours", "48 hours", "Running", 47, 49),
    ("e28_ctrl_ret_idle", runs["e28_ctrl_ret_idle_run"]["run_id"], "50 hours", "48 hours", "Finished", 47, 49),
    ("e28_ret_age", runs["e28_ret_age_run"]["run_id"], "170 hours", "1 hour", "Running", 0, 2),
    ("e28_ctrl_ret_age", runs["e28_ctrl_ret_age_run"]["run_id"], "170 hours", "1 hour", "Running", 0, 2),
]
stmts = ["BEGIN;"]
for lbl, rid, c_int, u_int, exp_st, umin, umax in specs:
    stmts.append(f"""
WITH upd AS (
  UPDATE "Elsa"."WorkflowInstances"
  SET "CreatedAt" = NOW() - interval '{c_int}', "UpdatedAt" = NOW() - interval '{u_int}'
  WHERE "CorrelationId" = {q(rid)} AND "ParentWorkflowInstanceId" IS NULL
  RETURNING "Status", EXTRACT(EPOCH FROM (NOW() - "UpdatedAt")) / 3600.0 AS u_h
)
SELECT {q(lbl)} || '|' || COUNT(*) || '|' || COALESCE(MIN("Status"), 'NONE') || '|' ||
       CASE WHEN COUNT(*) = 1 AND MIN("Status") = {q(exp_st)} AND MIN(u_h) >= {umin} AND MIN(u_h) <= {umax} THEN 'OK' ELSE 'FAIL' END
FROM upd;
""")
stmts.append("COMMIT;")
print("\n".join(stmts))
PY
e28_age_failed=0
while IFS='|' read -r lbl cnt st v; do
  [ -n "$lbl" ] || continue
  if [ "$v" != "OK" ]; then
    echo "::error::[engine28-age] case=${lbl} rows=${cnt} status=${st} verdict=${v}" >&2
    e28_age_failed=1
    break
  fi
done < "$e28_age_out"
rm -f "$e28_age_out"
[ "$e28_age_failed" -eq 0 ] || exit 1

switch_desktop_cells "$OLD_IMAGE"
e28_sw_ok=0
for _ in $(seq 1 90); do
  e28_sw="$(python3 - "$RUNS_JSON" <<'PY' | run_rehearsal_psql elsa-desktop-db -t -A
import json, sys
runs = json.load(open(sys.argv[1]))
def q(s): return "'" + s.replace("'", "''") + "'"
for lbl, key in (
    ("ctrl_24h", "e28_ctrl_24h_run"),
    ("ctrl_ret_idle", "e28_ctrl_ret_idle_run"),
    ("ctrl_ret_age", "e28_ctrl_ret_age_run"),
    ("e28_24h", "e28_24h_run"),
    ("e28_ret_idle", "e28_ret_idle_run"),
    ("e28_ret_age", "e28_ret_age_run"),
):
    rid = runs[key]["run_id"]
    print(f"SELECT {q(lbl)} || '|' || COUNT(*) || '|' || COALESCE(MIN(\"Status\"), 'GONE') || '|' || COALESCE(MIN(\"SubStatus\"), 'GONE') FROM \"Elsa\".\"WorkflowInstances\" WHERE \"CorrelationId\" = {q(rid)} AND \"ParentWorkflowInstanceId\" IS NULL;")
PY
)"
  if grep -q '^ctrl_24h|1|Finished|' <<<"$e28_sw" \
     && grep -q '^ctrl_ret_idle|0|GONE|GONE$' <<<"$e28_sw" \
     && grep -q '^ctrl_ret_age|0|GONE|GONE$' <<<"$e28_sw"; then
    e28_sw_ok=1
    break
  fi
  sleep 1
done
if [ "$e28_sw_ok" -ne 1 ]; then
  echo "::error::[engine28-old-cell] 7b9904a sweeps did not complete on control runs:" >&2
  echo "$e28_sw" >&2
  exit 1
fi
for e28_lbl in e28_24h e28_ret_idle e28_ret_age; do
  if ! grep -q "^${e28_lbl}|1|Running|Suspended$" <<<"$e28_sw"; then
    echo "::error::[engine28-old-cell] ${e28_lbl} did not stay Running/Suspended on 7b9904a:" >&2
    echo "$e28_sw" >&2
    exit 1
  fi
done
echo ">>> [engine28-old-cell] 7b9904a sweeps proved: ctrl_24h=Finished, ctrl_ret_idle=deleted, ctrl_ret_age=deleted; e28_24h/e28_ret_idle/e28_ret_age all stayed Running/Suspended"
python3 tests/cell-upgrade/driver.py verify-engine28-on-old-cell "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"

# Restore NEW_IMAGE on Desktop before sections 5-9.
switch_desktop_cells "$NEW_IMAGE"
rm -f "$e28_dump"
section_done "4g. engine-28 run rollback (real pre-move backup restore + 7b9904a >24h/>46h/>166h retention & cancel)"

# 5. Normal deploy after successful move:
#    - one-off elsa_image_tag matching PIN_TAG while saved var is old MUST keep pin
#    - old GitHub var gets overridden by pin
#    - saved var matching PIN_TAG clears pin; pool-desktop.env persists
cp "${WORK_DIR}/.env" "${WORK_DIR}/oneoff-gh.env"
COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/oneoff-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::one-off tag cleared pin while saved var was old" >&2; exit 1; }

cp "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/old-gh.env"
COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$OLD_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/old-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
grep -q "^TAMMA_ELSA_DESKTOP_IMAGE=${NEW_IMAGE}$" "${WORK_DIR}/old-gh.env" || { echo "::error::pin did not protect against old tag" >&2; exit 1; }
[ -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin cleared prematurely" >&2; exit 1; }

cp "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env"
COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$NEW_TAG" SAVED_ELSA_TAG_SAAS="$NEW_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/new-gh.env" "$STATE_DIR" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null
[ ! -f "${STATE_DIR}/pin-desktop.env" ] || { echo "::error::pin-desktop not cleared when saved var matched" >&2; exit 1; }
[ ! -f "${STATE_DIR}/pin-saas.env" ] || { echo "::error::pin-saas not cleared when saved var matched" >&2; exit 1; }
[ -f "${WORK_DIR}/pool-desktop.env" ] || { echo "::error::pool-desktop.env disappeared" >&2; exit 1; }
[ -f "${WORK_DIR}/pool-saas.env" ] || { echo "::error::pool-saas.env disappeared" >&2; exit 1; }
section_done "5. pin kept on one-off tag, protected old tag & cleared when saved var matched (desktop & saas)"

# 5b. Post-open refusal checks (desktop open on NEW_TAG=29, pin cleared):
#   - Refusal 1b: normal deploy (apply-pool-pins.sh) with older engine image (7b9904a)
#   - Refusal 2b: move script (invoke-pool-move.sh) with lower engine image (7b9904a) after pool opened
snapshot_pool_state desktop "${WORK_DIR}/ref-1b.before"
cp "${WORK_DIR}/.env" "${WORK_DIR}/ref-1b-old.env"
sed -i "s|^TAMMA_ELSA_DESKTOP_IMAGE=.*|TAMMA_ELSA_DESKTOP_IMAGE=${OLD_IMAGE}|" "${WORK_DIR}/ref-1b-old.env"
rc=0; ref1b_out="$(COMPOSE_PROJECT="$PROJ" SAVED_ELSA_TAG_DESKTOP="$OLD_TAG" SAVED_ELSA_TAG_SAAS="$NEW_TAG" \
  bash deploy/hetzner/apply-pool-pins.sh "${WORK_DIR}/.env" "${WORK_DIR}/ref-1b-old.env" "$STATE_DIR" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
if [ "$rc" -ne 3 ] || ! grep -q "Engine change refused" <<<"$ref1b_out"; then
  echo "::error::Refusal 1b (normal deploy older image) was not refused (rc=${rc}): ${ref1b_out}" >&2; exit 1
fi
echo ">>> [refusal-1b] normal deploy older image (29->27): rc=${rc} $(grep 'Engine change refused' <<<"$ref1b_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-1b.after"
assert_pool_state_unchanged "refusal-1b (normal deploy older image)" "${WORK_DIR}/ref-1b.before" "${WORK_DIR}/ref-1b.after"
record_refusal "1b" "engine_change_refused"

# Self-check of DB digest sensitivity: DB snapshot before section 3 vs after section 5 must differ.
if diff -q <(sed -n '/^=== DB ===/,$p' "${WORK_DIR}/ref-1a.before") <(sed -n '/^=== DB ===/,$p' "${WORK_DIR}/ref-1b.before") >/dev/null 2>&1; then
  echo "::error::assert_pool_state_unchanged self-check did not detect DB change between sections 2b and 5b" >&2; exit 1
fi
echo ">>> [self-check] assert_pool_state_unchanged detected DB digest change"

snapshot_pool_state desktop "${WORK_DIR}/ref-2b.before"
rc=0; ref2b_out="$(run_wrapper "rehearsal-ref-2b-down" upgrade "$OLD_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -q "downgrade_engine_refused" <<<"$ref2b_out"; then
  echo "::error::Refusal 2b (lower engine after open) did not return downgrade_engine_refused (rc=${rc}): ${ref2b_out}" >&2; exit 1
fi
echo ">>> [refusal-2b] lower engine after pool opened (29->27): rc=${rc} $(grep '::error' <<<"$ref2b_out" | head -n1)"
snapshot_pool_state desktop "${WORK_DIR}/ref-2b.after"
assert_pool_state_unchanged "refusal-2b (lower engine after open)" "${WORK_DIR}/ref-2b.before" "${WORK_DIR}/ref-2b.after"
record_refusal "2b" "downgrade_engine_refused"
section_done "5b. post-open refusals verified (normal deploy older image 29->27, move script lower engine 29->27)"
fi

if [ "$REHEARSAL_PART" = "all" ] || [ "$REHEARSAL_PART" = "part3" ]; then
if [ "$REHEARSAL_PART" = "part3" ]; then
  # State parts 1 and 2 leave: SaaS moved first, then Desktop, then flow list 7.
  publish_flow_list 6
  prepare_move_to_new saas "rehearsal-saas-first-upg"
  prepare_move_to_new desktop "rehearsal-upg-1"
  publish_flow_list 7
  section_done "prepared part 3: SaaS and Desktop on ${NEW_TAG}, flow list 7 loaded"
fi
# 6. Clean uninterrupted Desktop upgrade timing & unfinished-move restore timing (10s drain).
desk_upg_out="$(run_wrapper "rehearsal-time-desk-upg" upgrade "$NEW_TAG" 0 2>&1)"
desk_upg_line="$(extract_timing desktop upgrade "$desk_upg_out")"
echo "$desk_upg_line"
kill_pg_at "after_one_started" "rehearsal-time-desk-seed" upgrade "$NEW_TAG"
desk_rest_out="$(RESTORE_MOVE_ID="rehearsal-time-desk-seed" run_wrapper "rehearsal-time-desk-rest" restore "" 0 2>&1)"
desk_rest_line="$(extract_timing desktop restore "$desk_rest_out")"
echo "$desk_rest_line"
echo "DOWNTIME_SUMMARY pool=desktop upgrade=$(total_of "$desk_upg_line")s restore=$(total_of "$desk_rest_line")s (the gateway holds requests up to 45s while closed unless waiter limits are reached)"
section_done "6. clean desktop upgrade & unfinished-move restore timings with 10s drain"

# 7. Failure drills + unexpected unfinished runs drills (Desktop & SaaS) + clean SaaS timings.
for c in saas-cell-1 saas-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/offline" -H 'content-type: application/json' --data-binary "{\"cell_id\":\"${c}\"}" >/dev/null
done
snapshot_pool_state desktop "${WORK_DIR}/ref-other-closed.desktop.before"
snapshot_pool_state saas "${WORK_DIR}/ref-other-closed.saas.before"
rc=0; other_out="$(run_wrapper "rehearsal-other-closed" upgrade "$NEW_TAG" 0 2>&1)" || rc=$?
snapshot_pool_state desktop "${WORK_DIR}/ref-other-closed.desktop.after"
snapshot_pool_state saas "${WORK_DIR}/ref-other-closed.saas.after"
for c in saas-cell-1 saas-cell-2; do
  printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOK" \
    | curl -fsS -K - -X POST "${GATEWAY_URL}/v1/admin/cells/register" -H 'content-type: application/json' \
        --data-binary "{\"cell_id\":\"${c}\",\"pool\":\"saas\",\"base_url\":\"http://${c}:8080\",\"region\":\"\",\"weight\":100,\"max_tenants\":0}" >/dev/null
done
if [ "$rc" -eq 0 ] || ! grep -q "(preflight_gateway)" <<<"$other_out"; then
  echo "::error::did not refuse closing desktop with preflight_gateway while saas was closed" >&2; exit 1
fi
assert_pool_state_unchanged "other pool closed (desktop)" "${WORK_DIR}/ref-other-closed.desktop.before" "${WORK_DIR}/ref-other-closed.desktop.after"
assert_pool_state_unchanged "other pool closed (saas)" "${WORK_DIR}/ref-other-closed.saas.before" "${WORK_DIR}/ref-other-closed.saas.after"
record_refusal "other_closed" "preflight_gateway"

# Point 4: fresh move with a stopped cell MUST be refused at preflight before closing anything.
dc stop -t 10 desktop-cell-1 >/dev/null
refused stopped_cell preflight_old_image desktop stored "rehearsal-fresh-stopped" upgrade "$NEW_TAG" 0
[ ! -f "${STATE_DIR}/move-desktop.env" ] || { echo "::error::refused fresh move left a move file" >&2; exit 1; }
dc up -d --wait --wait-timeout 120 desktop-cell-1 >/dev/null
# Resumed move with an uncleanly stopped cell proceeds when ACCEPT_UNCLEAN_STOP=1.
# (The go-back path on unclean_stop runs in 3e for OLD -> NEW.)
kill_pg_at "after_one_offline" "rehearsal-unclean-acc" upgrade "$NEW_TAG"
kill_cell_unclean desktop-cell-1
run_wrapper "rehearsal-unclean-acc" upgrade "$NEW_TAG" 1 >/dev/null

run_rehearsal_psql elsa-desktop-db <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" LIMIT 1;
UPDATE _tpl SET
  "Id" = 'drill-stuck-run', "Status" = 'Running', "SubStatus" = 'Suspended',
  "IsExecuting" = FALSE, "FinishedAt" = NULL, "DataCompressionAlgorithm" = 'None',
  "Data" = '{"id":"drill-stuck-run","bookmarks":[{"id":"bm-gone-1","name":"tamma-brain-step"}],"properties":{"Tamma:BrainCell:TenantId":"rehearsal-tenant","Tamma:BrainCell:Pool":"desktop","Tamma:BrainCell:Directive":"{\"kind\":\"execute\",\"bookmarkId\":\"bm-gone-1\"}"}}';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
kept_before="$(find "$STATE_DIR" -maxdepth 1 -name 'elsa-desktop-*.pgdump.gz')"
[ -n "$kept_before" ] || { echo "::error::no backup of an earlier move" >&2; exit 1; }
stuck_out="$(run_wrapper "rehearsal-stuck" upgrade "$NEW_TAG" 0 2>&1)"
grep -q '^stuck runs: desktop some$' <<<"$stuck_out" || { echo "::error::missing 'stuck runs: desktop some'" >&2; exit 1; }
grep -q '^POOL_MOVE_DONE ' <<<"$stuck_out" || { echo "::error::stuck runs=some did not reopen" >&2; exit 1; }
if grep -q 'drill-stuck-run' <<<"$stuck_out"; then echo "::error::public log leaked a run ID" >&2; exit 1; fi

miss_out="$(run_wrapper "rehearsal-nostuck" upgrade "$NEW_TAG" 0 STUCK_RUNS_SCRIPT="${WORK_DIR}/missing.sh" 2>&1)"
grep -q '^stuck runs: desktop unknown$' <<<"$miss_out" || { echo "::error::missing script did not report unknown" >&2; exit 1; }
while IFS= read -r kept; do
  [ -f "$kept" ] || { echo "::error::a move removed an earlier backup" >&2; exit 1; }
done <<<"$kept_before"
section_done "7a. other-pool-closed refusal, unclean-stop, stuck-runs some/unknown, earlier backups kept"

# 7a2. As in production, where nothing lets open runs go along: the seeded ones stop the move, before
#      anything is closed and also when the pool is closed already. They are all still there afterwards.
#      Compared by their ids, in private files: nothing of them is printed.
same_open_runs() { open_run_ids > "$1.now"; [ -s "$1" ] && cmp -s "$1" "$1.now"; }
open_run_ids > "${WORK_DIR}/open-runs.ids"
[ -s "${WORK_DIR}/open-runs.ids" ] || { echo "::error::no open run to try the refusal with" >&2; exit 1; }
refused open_desktop open_runs desktop full "rehearsal-open-early" upgrade "$NEW2_TAG" 0 TEST_ALLOW_OPEN_RUNS=
if ! grep -q '^open runs: desktop some$' <<<"$REFUSED_OUT" || ! grep -q "was not closed" <<<"$REFUSED_OUT" || [ -f "${STATE_DIR}/move-desktop.env" ]; then
  echo "::error::open runs did not refuse the move before closing" >&2; exit 1
fi
kill_pg_at "after_stop" "rehearsal-open-closed" upgrade "$NEW2_TAG"
rc=0; open_closed="$(run_wrapper "rehearsal-open-closed-2" upgrade "$NEW2_TAG" 0 TEST_ALLOW_OPEN_RUNS= 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -qF "(open_runs)" <<<"$open_closed"; then
  echo "::error::open runs did not stop a move that had closed the pool" >&2; exit 1
fi
assert_went_back "open runs with the pool closed (NEW->NEW2)" "$open_closed" "$new_img_id"
same_open_runs "${WORK_DIR}/open-runs.ids" || { echo "::error::the refused move changed the open runs" >&2; exit 1; }
section_done "7a2. open runs refuse a move, before closing and after it, and stay as they are"

# 7b. Unexpected unfinished runs on Desktop: (a) create-issues, (b) switched-off research child.
run_rehearsal_psql elsa-desktop-db <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "Status" = 'Running' LIMIT 1;
UPDATE _tpl SET "Id" = 'drill-nonbrain-1', "DefinitionId" = 'create-issues', "Status" = 'Running', "SubStatus" = 'Suspended', "ParentWorkflowInstanceId" = NULL;
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
refused unexpected_desktop unexpected_runs desktop full "rehearsal-unexp-a" upgrade "$NEW_TAG" 0
unexp_a="$REFUSED_OUT"
if ! grep -q '^unexpected runs (non-brain): desktop some$' <<<"$unexp_a" \
   || ! grep -q '^unexpected runs (non-brain) definitions: desktop create-issues$' <<<"$unexp_a" \
   || ! grep -q '^unexpected runs (disabled-brain): desktop none$' <<<"$unexp_a" \
   || ! grep -q 'pool_upgrade_accept_unexpected_runs=true' <<<"$unexp_a"; then
  echo "::error::unexpected non-brain drill did not fail closed as expected" >&2; exit 1
fi
if ! grep -q "was not closed" <<<"$unexp_a" || [ -f "${STATE_DIR}/move-desktop.env" ]; then
  echo "::error::unexpected runs found before closing did not refuse the move" >&2; exit 1
fi
if grep -q 'drill-nonbrain-1' <<<"$unexp_a"; then
  echo "::error::public log leaked non-brain run ID" >&2; exit 1
fi
run_rehearsal_psql elsa-desktop-db \
  -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'drill-nonbrain-1';" >/dev/null
# (b) appears only once the pool is closed and its cells are stopped.
# Desktop runs NEW_IMAGE here and moves toward NEW2_TAG (a distinct newer image; OLD_TAG is
# refused: its engine is lower) so go-back proves NEW -> NEW2 returns to NEW_IMAGE.
refused prior_engine downgrade_engine_refused desktop full "rehearsal-prior-old" upgrade "$OLD_TAG" 0
grep -q "was not closed" <<<"$REFUSED_OUT" || { echo "::error::upgrade back to ${OLD_TAG} was not refused at preflight" >&2; exit 1; }
kill_pg_at "after_stop" "rehearsal-unexp-b" upgrade "$NEW2_TAG"
run_rehearsal_psql elsa-desktop-db <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" WHERE "Status" = 'Running' AND "ParentWorkflowInstanceId" IS NULL LIMIT 1;
UPDATE _tpl SET "ParentWorkflowInstanceId" = "Id", "Id" = 'drill-disabled-child-1', "DefinitionId" = 'research', "Status" = 'Running', "SubStatus" = 'Suspended';
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
rc=0; unexp_b="$(run_wrapper "rehearsal-unexp-b" upgrade "$NEW2_TAG" 0 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -qF "(unexpected_runs)" <<<"$unexp_b" || ! grep -q '^unexpected runs (non-brain): desktop none$' <<<"$unexp_b" \
   || ! grep -q '^unexpected runs (disabled-brain): desktop some$' <<<"$unexp_b" \
   || ! grep -q '^unexpected runs (disabled-brain) definitions: desktop research$' <<<"$unexp_b"; then
  echo "::error::unexpected disabled-brain child drill did not fail closed as expected" >&2; exit 1
fi
assert_went_back "unexpected runs after closing (NEW->NEW2)" "$unexp_b" "$new_img_id"
if grep -q 'drill-disabled-child-1' <<<"$unexp_b"; then
  echo "::error::public log leaked disabled-brain run ID" >&2; exit 1
fi
[ "$(run_rehearsal_psql elsa-desktop-db -t -A -c "SELECT COUNT(*) FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'drill-disabled-child-1';")" = "1" ] \
  || { echo "::error::the unfinished run found after closing is gone after going back" >&2; exit 1; }
unexp_acc="$(run_wrapper "rehearsal-unexp-acc" upgrade "$NEW_TAG" 0 ACCEPT_UNEXPECTED_RUNS=1 2>&1)"
grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" <<<"$unexp_acc" \
  || { echo "::error::explicit ACCEPT_UNEXPECTED_RUNS=1 did not complete upgrade" >&2; exit 1; }
run_rehearsal_psql elsa-desktop-db \
  -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'drill-disabled-child-1';" >/dev/null
section_done "7b. desktop unexpected runs: (a) non-brain & (b) switched-off child: refused before closing, went back after closing, explicit accept continued"

# 7c. SaaS pool: clean SaaS upgrade & unfinished-move restore timings FIRST (on a clean DB),
#     then (a) hourly-analytics-rollup drill so the drill row is never restored from an earlier backup!
saas_upg_out="$(MOVE_POOL=saas run_wrapper "rehearsal-time-saas-upg" upgrade "$NEW_TAG" 0 2>&1)"
saas_upg_line="$(extract_timing saas upgrade "$saas_upg_out")"
echo "$saas_upg_line"
MOVE_POOL=saas kill_pg_at "after_one_started" "rehearsal-time-saas-seed" upgrade "$NEW_TAG"
saas_rest_out="$(MOVE_POOL=saas RESTORE_MOVE_ID="rehearsal-time-saas-seed" run_wrapper "rehearsal-time-saas-rest" restore "" 0 2>&1)"
saas_rest_line="$(extract_timing saas restore "$saas_rest_out")"
echo "$saas_rest_line"
echo "DOWNTIME_SUMMARY pool=saas upgrade=$(total_of "$saas_upg_line")s restore=$(total_of "$saas_rest_line")s (the gateway holds requests up to 45s while closed unless waiter limits are reached)"

run_rehearsal_psql elsa-saas-db <<'SQL'
CREATE TEMP TABLE _tpl AS SELECT * FROM "Elsa"."WorkflowInstances" LIMIT 1;
UPDATE _tpl SET "Id" = 'drill-saas-analytics-1', "DefinitionId" = 'hourly-analytics-rollup', "Status" = 'Running', "SubStatus" = 'Suspended', "ParentWorkflowInstanceId" = NULL;
INSERT INTO "Elsa"."WorkflowInstances" SELECT * FROM _tpl;
SQL
MOVE_POOL=saas refused unexpected_saas unexpected_runs saas full "rehearsal-saas-unexp" upgrade "$NEW_TAG" 0
saas_unexp="$REFUSED_OUT"
if ! grep -q '^unexpected runs (non-brain): saas some$' <<<"$saas_unexp" \
   || ! grep -q '^unexpected runs (non-brain) definitions: saas hourly-analytics-rollup$' <<<"$saas_unexp" \
   || ! grep -q '^unexpected runs (disabled-brain): saas none$' <<<"$saas_unexp"; then
  echo "::error::saas hourly-analytics-rollup drill did not fail closed with non-brain=some" >&2; exit 1
fi
if grep -q 'drill-saas-analytics-1' <<<"$saas_unexp"; then
  echo "::error::public log leaked saas analytics run ID" >&2; exit 1
fi
run_rehearsal_psql elsa-saas-db \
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

# 8b. The database is empty: the first count finds no open run. One starts between it and the closing of the
#     pool (from the report that the script reads in between), so only the second count can see it.
[ -z "$(open_run_ids)" ] || { echo "::error::the emptied database has open runs" >&2; exit 1; }
late_script="${WORK_DIR}/late-run.sh"; late_ids="${WORK_DIR}/late-run.ids"
{
  echo '#!/usr/bin/env bash'
  declare -p PROJ WORK_DIR REPO_ROOT GATEWAY_URL KEY_DIR late_ids
  declare -f dc run_rehearsal_psql open_run_ids
  cat <<'LATE'
if [ ! -f "$late_ids" ]; then
  python3 "${REPO_ROOT}/tests/cell-upgrade/driver.py" start-waiting "$GATEWAY_URL" "$KEY_DIR" >/dev/null && open_run_ids > "$late_ids"
fi
exec bash "${WORK_DIR}/stuck-runs.sh" "$@"
LATE
} > "$late_script"
rc=0; late_out="$(run_wrapper "rehearsal-open-late" upgrade "$NEW2_TAG" 0 TEST_ALLOW_OPEN_RUNS= STUCK_RUNS_SCRIPT="$late_script" 2>&1)" || rc=$?
if [ "$rc" -eq 0 ] || ! grep -qF "(open_runs)" <<<"$late_out" \
   || [ "$(grep '^open runs: desktop ' <<<"$late_out" | tr '\n' ' ')" != "open runs: desktop none open runs: desktop some " ]; then
  echo "::error::a run that started between the two counts did not stop the move" >&2; exit 1
fi
assert_went_back "a run that started between the two counts (NEW->NEW2)" "$late_out" "$new_img_id"
same_open_runs "$late_ids" || { echo "::error::the refused move changed the open run" >&2; exit 1; }
#     The same when all that is open is a part of another run.
run_rehearsal_psql elsa-desktop-db -c "UPDATE \"Elsa\".\"WorkflowInstances\" SET \"ParentWorkflowInstanceId\" = 'rehearsal-parent' WHERE \"Status\" IS DISTINCT FROM 'Finished';"
refused open_child open_runs desktop full "rehearsal-open-child" upgrade "$NEW2_TAG" 0 TEST_ALLOW_OPEN_RUNS=
grep -q '^open runs: desktop some$' <<<"$REFUSED_OUT" || { echo "::error::a single open child run was not counted" >&2; exit 1; }
run_rehearsal_psql elsa-desktop-db -c "UPDATE \"Elsa\".\"WorkflowInstances\" SET \"ParentWorkflowInstanceId\" = NULL WHERE \"ParentWorkflowInstanceId\" = 'rehearsal-parent';"
section_done "8b. a run that starts between the two counts stops the move, and stays as it is"

python3 tests/cell-upgrade/driver.py verify-empty "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
RUN_ATTEMPT=2 refused stale_retry retry_refused desktop full "$OP_EMPTY_A" reset_empty "$NEW_TAG" 0
python3 tests/cell-upgrade/driver.py verify-post-empty-survived "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
python3 tests/cell-upgrade/driver.py check-saas                 "$GATEWAY_URL" "$KEY_DIR" "$RUNS_JSON"
section_done "8. reset_empty A killed -> B finished -> fresh run started -> stale retry A refused -> fresh run survived"

# 9. Backup / move lock coordination with real containers, real deploy.lock, and real backup-stores.sh:
#    (1) backup running (paused at pg_dump barrier) -> move refuses (Deploy locked), backup finishes & is readable;
#    (2) move running (paused at stop barrier) -> backup waits on flock -w (barrier), then runs & is readable.
if ! command -v age >/dev/null 2>&1 || ! command -v age-keygen >/dev/null 2>&1; then
  sudo apt-get update -qq </dev/null >/dev/null
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq age </dev/null >/dev/null
fi
bk_key="${WORK_DIR}/backup-rehearsal.key"
rm -f "$bk_key"
age-keygen -o "$bk_key" 2>/dev/null
bk_recip="$(age-keygen -y "$bk_key")"

verify_backup_manifest() {
  local mf="$1" b_dir p age_cnt dir_cnt
  age_cnt="$(grep -c '\.age ' "$mf" || true)"
  if [ "$age_cnt" != "3" ]; then
    echo "::error::backup manifest did not list 3 encrypted files (got ${age_cnt})" >&2
    exit 1
  fi
  if ! grep -qE '^TAKEN_AT_MS [0-9]{13}$' "$mf"; then
    echo "::error::backup manifest missing TAKEN_AT_MS line" >&2
    exit 1
  fi
  dir_cnt="$(grep -c '^DIR ' "$mf" || true)"
  b_dir="$(sed -n 's/^DIR //p' "$mf")"
  if [ "$dir_cnt" != "1" ] || [ -z "$b_dir" ] || [ ! -d "$b_dir" ]; then
    echo "::error::backup manifest missing unique output directory (count=${dir_cnt})" >&2
    exit 1
  fi
  for p in desktop saas; do
    if ! age -d -i "$bk_key" "${b_dir}/elsa-${p}.pgdump.gz.age" \
      | gunzip -c \
      | dc exec -T "elsa-${p}-db" pg_restore -f /dev/null >/dev/null; then
      rm -rf -- "$b_dir"
      echo "::error::decrypted ${p} backup archive could not be read by pg_restore" >&2
      exit 1
    fi
  done
  # Read the entire decompressed Redis RDB stream to EOF (no head -c under pipefail).
  if ! age -d -i "$bk_key" "${b_dir}/redis.rdb.gz.age" \
    | gunzip -c \
    | python3 -c 'import sys; d = sys.stdin.buffer.read(); assert d.startswith(b"REDIS"), "bad rdb header"'; then
    rm -rf -- "$b_dir"
    echo "::error::decrypted redis backup archive did not start with REDIS header" >&2
    exit 1
  fi
  rm -rf -- "$b_dir"
}

# 9a: Backup running -> move refuses with Deploy locked -> backup finishes and is readable.
rm -f "${WORK_DIR}/bk1.started" "${WORK_DIR}/bk1.release" "${WORK_DIR}/bk1.manifest" "${WORK_DIR}/bk1.err"
env PATH="${BARRIER_BIN}:${PATH}" \
  AGE_RECIPIENT="$bk_recip" \
  BACKUP_COMPOSE_PROJECT="$PROJ" \
  TAMMA_STATE_DIR="$STATE_DIR" \
  BACKUP_LOCK_WAIT=60 \
  REHEARSAL_HOLD_KIND="backup_dump" \
  REHEARSAL_HOLD_STARTED="${WORK_DIR}/bk1.started" \
  REHEARSAL_HOLD_RELEASE="${WORK_DIR}/bk1.release" \
  bash deploy/hetzner/backup-stores.sh > "${WORK_DIR}/bk1.manifest" 2> "${WORK_DIR}/bk1.err" &
bk1_pid=$!
bk1_ok=0
for _ in $(seq 1 600); do
  if [ -f "${WORK_DIR}/bk1.started" ]; then bk1_ok=1; break; fi
  kill -0 "$bk1_pid" 2>/dev/null || break
  sleep 0.2
done
if [ "$bk1_ok" -ne 1 ]; then
  : > "${WORK_DIR}/bk1.release"; wait "$bk1_pid" 2>/dev/null || true
  echo "::error::backup-stores.sh never reached pg_dump barrier in section 9a" >&2
  tail -n 20 "${WORK_DIR}/bk1.err" >&2 || true
  exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-backup-runs.before"
bk1_mv_rc=0; bk1_mv_out="$(run_wrapper "rehearsal-bk1-upg" upgrade "$NEW_TAG" 0 DRAIN_WAIT=0 2>&1)" || bk1_mv_rc=$?
: > "${WORK_DIR}/bk1.release"
if [ "$bk1_mv_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$bk1_mv_out"; then
  wait "$bk1_pid" 2>/dev/null || true
  echo "::error::move was not refused with Deploy locked while backup ran (rc=${bk1_mv_rc})" >&2
  exit 1
fi
snapshot_pool_state desktop "${WORK_DIR}/ref-backup-runs.after"
assert_pool_state_unchanged "move while a backup runs" "${WORK_DIR}/ref-backup-runs.before" "${WORK_DIR}/ref-backup-runs.after"
record_refusal "backup_runs" "deploy_locked"
bk1_rc=0; wait "$bk1_pid" || bk1_rc=$?
if [ "$bk1_rc" -ne 0 ]; then
  echo "::error::backup-stores.sh failed after move refusal in section 9a (rc=${bk1_rc})" >&2
  tail -n 20 "${WORK_DIR}/bk1.err" >&2 || true
  exit 1
fi
verify_backup_manifest "${WORK_DIR}/bk1.manifest"

# 9b: Move running -> backup waits on deploy.lock -> move finishes -> backup runs and is readable.
rm -f "${WORK_DIR}/bk2-mv.started" "${WORK_DIR}/bk2-mv.release" "${WORK_DIR}/bk2-mv.log" \
  "${WORK_DIR}/bk2-flock.waiting" "${WORK_DIR}/bk2.manifest" "${WORK_DIR}/bk2.err"
run_wrapper "rehearsal-bk2-upg" upgrade "$NEW_TAG" 0 \
  DRAIN_WAIT=0 \
  PATH="${BARRIER_BIN}:${PATH}" \
  REHEARSAL_HOLD_KIND="stop" \
  REHEARSAL_HOLD_STARTED="${WORK_DIR}/bk2-mv.started" \
  REHEARSAL_HOLD_RELEASE="${WORK_DIR}/bk2-mv.release" \
  > "${WORK_DIR}/bk2-mv.log" 2>&1 &
mv2_pid=$!
mv2_ok=0
for _ in $(seq 1 600); do
  if [ -f "${WORK_DIR}/bk2-mv.started" ]; then mv2_ok=1; break; fi
  kill -0 "$mv2_pid" 2>/dev/null || break
  sleep 0.2
done
if [ "$mv2_ok" -ne 1 ]; then
  : > "${WORK_DIR}/bk2-mv.release"; wait "$mv2_pid" 2>/dev/null || true
  echo "::error::move never reached stop barrier in section 9b" >&2
  tail -n 25 "${WORK_DIR}/bk2-mv.log" >&2 || true
  exit 1
fi
env PATH="${BARRIER_BIN}:${PATH}" \
  AGE_RECIPIENT="$bk_recip" \
  BACKUP_COMPOSE_PROJECT="$PROJ" \
  TAMMA_STATE_DIR="$STATE_DIR" \
  BACKUP_LOCK_WAIT=180 \
  REHEARSAL_FLOCK_WAIT_MARKER="${WORK_DIR}/bk2-flock.waiting" \
  bash deploy/hetzner/backup-stores.sh > "${WORK_DIR}/bk2.manifest" 2> "${WORK_DIR}/bk2.err" &
bk2_pid=$!
bk2_wait_ok=0
for _ in $(seq 1 300); do
  if [ -f "${WORK_DIR}/bk2-flock.waiting" ]; then bk2_wait_ok=1; break; fi
  kill -0 "$bk2_pid" 2>/dev/null || break
  sleep 0.1
done
if [ "$bk2_wait_ok" -ne 1 ] || ! kill -0 "$bk2_pid" 2>/dev/null || [ -s "${WORK_DIR}/bk2.manifest" ]; then
  : > "${WORK_DIR}/bk2-mv.release"
  wait "$mv2_pid" 2>/dev/null || true
  wait "$bk2_pid" 2>/dev/null || true
  echo "::error::backup did not wait on deploy.lock while move was running in section 9b" >&2
  tail -n 20 "${WORK_DIR}/bk2.err" >&2 || true
  exit 1
fi
: > "${WORK_DIR}/bk2-mv.release"
mv2_rc=0; wait "$mv2_pid" || mv2_rc=$?
bk2_rc=0; wait "$bk2_pid" || bk2_rc=$?
if [ "$mv2_rc" -ne 0 ]; then
  echo "::error::move failed after release in section 9b (rc=${mv2_rc})" >&2
  tail -n 25 "${WORK_DIR}/bk2-mv.log" >&2 || true
  exit 1
fi
if ! grep -q "^POOL_MOVE_DONE action=upgrade pool=desktop tag=${NEW_TAG}$" "${WORK_DIR}/bk2-mv.log"; then
  echo "::error::move missing POOL_MOVE_DONE in section 9b" >&2
  tail -n 25 "${WORK_DIR}/bk2-mv.log" >&2 || true
  exit 1
fi
if [ "$bk2_rc" -ne 0 ]; then
  echo "::error::backup-stores.sh failed after move finished in section 9b (rc=${bk2_rc})" >&2
  tail -n 20 "${WORK_DIR}/bk2.err" >&2 || true
  exit 1
fi
verify_backup_manifest "${WORK_DIR}/bk2.manifest"
rm -f "$bk_key"
section_done "9. backup/move lock coordination: move refused during backup, backup waited for move, both backups readable"
fi

# Final refusal summary & self-check: every refusal case of this part ran once, with its exact code and result.
if [ -n "$REHEARSAL_SUMMARY_DIR" ]; then
  cp "$REFUSAL_SUMMARY_FILE" "${REHEARSAL_SUMMARY_DIR}/refusals.tsv"
fi
python3 tests/cell-upgrade/check_summaries.py part "$REHEARSAL_PART" "$REFUSAL_SUMMARY_FILE" \
  || REFUSAL_FAILURES=$((REFUSAL_FAILURES + 1))
if [ "$REFUSAL_FAILURES" -gt 0 ]; then
  echo "::error::Refusal self-check recorded ${REFUSAL_FAILURES} failure(s)" >&2
  exit 1
fi
