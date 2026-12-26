#!/usr/bin/env bash
# Tests deploy/hetzner/roll-cells.sh with a stub docker (and with real Docker
# Compose when --docker is passed in CI):
# - checks Docker Compose version (>= 2.20.0) and fails clearly otherwise
# - uses `up -d --no-deps -t 60 --wait --wait-timeout <N> <cell>` so unchanged
#   containers are left untouched (same id and start time)
# - detects replaced containers via id/start-time change and checks docker
#   events to log only "stopped cleanly" or warning "was killed" (killed never
#   stops the deploy)
# - repairs down/unhealthy cells in a pool before touching healthy neighbours,
#   and refuses to roll a cell if no neighbour is healthy
# - never skips `-t 60` when `ps` or `inspect` fails
# - enforces one overall roll deadline (CELL_ROLL_BUDGET)
# - verifies stop_grace_period is omitted from deploy/docker-compose.cells.yml
#   with a comment explaining why, and checks deploy-hetzner.yml wiring
#
#   test-roll-cells.sh [--docker]
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/roll-cells.sh"
compose_repo="deploy/docker-compose.cells.yml"
wf=".github/workflows/deploy-hetzner.yml"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin"

cat > "$stub/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf 'sleep %s\n' "$*" >> "$STUB_DIR/events"
STUB

# Stub docker supporting:
#   compose version --short
#   compose -f <file> [--profile ...] ps -a -q <svc>
#   compose -f <file> [--profile ...] up -d --no-deps -t <sec> --wait --wait-timeout <sec> <svc>
#   inspect --format <fmt> <cid>
#   events --since ... --until ... --filter ... --format ...
#
# Per-service state files in $STUB_DIR/state/:
#   compose-ver         (default: "2.29.7"; "__FAIL__" => exit 1)
#   cid.<svc>           (current container id; empty/"missing" => none)
#   status.<svc>        (default: "running healthy")
#   started.<svc>       (default: "2026-12-25T20:00:00Z")
#   ps-fail.<svc>       ("1" => ps exits 1)
#   inspect-fail.<svc>  ("1" => inspect exits 1)
#   up-change.<svc>     ("0" => unchanged [default], "1" => replace with new cid/start)
#   up-fail.<svc>       ("always", or count of failures before succeeding)
#   die-events.<cid>    (events output for replaced cid; default: "kill  15\ndie 0 ")
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail

read_state() {
  local f="$STUB_DIR/state/$1"
  if [ -f "$f" ]; then cat "$f"; else printf '%s' "$2"; fi
}

if [ "${1:-}" = "events" ]; then
  cid=""
  shift
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --filter|-f)
        case "$2" in
          container=*) cid="${2#container=}" ;;
        esac
        shift 2 ;;
      --since|--until|--format) shift 2 ;;
      *) shift ;;
    esac
  done
  printf 'events %s\n' "$cid" >> "$STUB_DIR/events"
  ev="$(read_state "die-events.$cid" $'kill  15\ndie 0 ')"
  if [ "$ev" = "__FAIL__" ]; then exit 1; fi
  if [ -n "$ev" ]; then printf '%s\n' "$ev"; fi
  exit 0
fi

if [ "${1:-}" = "inspect" ]; then
  fmt="" cid=""
  shift
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --format|-f) fmt="$2"; shift 2 ;;
      *) cid="$1"; shift ;;
    esac
  done
  svc="${cid#cid-}"
  svc="${svc%-v*}"
  if [ "$(read_state "inspect-fail.$svc" "0")" = "1" ]; then exit 1; fi
  st="$(read_state "status.$svc" "running healthy")"
  sa="$(read_state "started.$svc" "2026-12-25T20:00:00Z")"
  case "$fmt" in
    *'StartedAt'*) printf '%s %s\n' "$st" "$sa" ;;
    *) printf '%s\n' "$st" ;;
  esac
  exit 0
fi

if [ "${1:-}" = "compose" ]; then
  shift
  if [ "${1:-}" = "version" ]; then
    v="$(read_state "compose-ver" "2.29.7")"
    if [ "$v" = "__FAIL__" ]; then exit 1; fi
    printf '%s\n' "$v"
    exit 0
  fi
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -f|--profile) shift 2 ;;
      *) break ;;
    esac
  done
  sub="${1:-}"; shift || true
  case "$sub" in
    ps)
      svc=""
      for arg in "$@"; do svc="$arg"; done
      if [ "$(read_state "ps-fail.$svc" "0")" = "1" ]; then exit 1; fi
      cid="$(read_state "cid.$svc" "cid-$svc-v1")"
      if [ "$cid" != "missing" ] && [ -n "$cid" ]; then
        printf '%s\n' "$cid"
      fi
      ;;
    up)
      svc="" wt="" st="" no_deps=0 wait_flag=0 detach=0
      while [ "$#" -gt 0 ]; do
        case "$1" in
          -d) detach=1; shift ;;
          --no-deps) no_deps=1; shift ;;
          --wait) wait_flag=1; shift ;;
          --wait-timeout) wt="$2"; shift 2 ;;
          -t|--timeout) st="$2"; shift 2 ;;
          *) svc="$1"; shift ;;
        esac
      done
      printf 'up d=%s no_deps=%s t=%s wait=%s wt=%s %s\n' "$detach" "$no_deps" "$st" "$wait_flag" "$wt" "$svc" >> "$STUB_DIR/events"
      mode="$(read_state "up-fail.$svc" "0")"
      if [ "$mode" = "always" ]; then
        if [ "$(read_state "up-change.$svc" "0")" = "1" ]; then
          printf 'cid-%s-v2' "$svc" > "$STUB_DIR/state/cid.$svc"
          printf 'running unhealthy' > "$STUB_DIR/state/status.$svc"
          printf '2026-12-25T20:05:00Z' > "$STUB_DIR/state/started.$svc"
        fi
        exit 1
      elif [ "$mode" -gt 0 ] 2>/dev/null; then
        printf '%s' "$((mode - 1))" > "$STUB_DIR/state/up-fail.$svc"
        exit 1
      fi
      cur_cid="$(read_state "cid.$svc" "cid-$svc-v1")"
      if [ "$cur_cid" = "missing" ] || [ -z "$cur_cid" ] || [ "$(read_state "up-change.$svc" "0")" = "1" ]; then
        printf 'cid-%s-v2' "$svc" > "$STUB_DIR/state/cid.$svc"
        printf 'running healthy' > "$STUB_DIR/state/status.$svc"
        printf '2026-12-25T20:05:00Z' > "$STUB_DIR/state/started.$svc"
      else
        printf 'running healthy' > "$STUB_DIR/state/status.$svc"
      fi
      exit 0
      ;;
    *)
      echo "unexpected compose subcommand: $sub" >&2
      exit 2
      ;;
  esac
  exit 0
fi

echo "unexpected docker command: $*" >&2
exit 2
STUB
chmod +x "$stub/bin/docker" "$stub/bin/sleep"

reset_stub() {
  rm -rf "$stub/state" "$stub/events"
  mkdir -p "$stub/state"
  : > "$stub/events"
}

run_roll() {
  local want_rc="$1"; shift
  local status=0
  OUT="$(STUB_DIR="$stub" PATH="$stub/bin:$PATH" bash "$script" "$@" 2>&1)" || status=$?
  if [ "$status" -ne "$want_rc" ]; then
    fail "exit $status (want $want_rc) for args: $* -- out: $OUT"
  fi
}

# 1. Compose version checks: fails clearly when old, unparseable, or missing.
for bad_v in "__FAIL__" "2.19.1" "1.29.2" "unknown"; do
  reset_stub
  printf '%s' "$bad_v" > "$stub/state/compose-ver"
  run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  grep -q '^::error title=Docker Compose version::' <<<"$OUT" \
    || fail "compose version '$bad_v' did not fail clearly: [$OUT]"
  [ ! -s "$stub/events" ] || fail "called up despite bad compose version '$bad_v'"
done
for good_v in "2.20.0" "v2.29.7" "5.6.1"; do
  reset_stub
  printf '%s' "$good_v" > "$stub/state/compose-ver"
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
done

# 2. Unchanged deploy (gateway-only move): leaves all 4 cells untouched (no events check, no stop/recreate).
reset_stub
run_roll 0 "$stub/docker-compose.cells.yml" --profile shared-stores -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- unchanged deploy\n%s\n' "$OUT"
if grep -q '^events ' "$stub/events"; then
  fail "unchanged deploy checked die events: [$(cat "$stub/events")]"
fi
[ "$(grep -c '^up d=1 no_deps=1 t=60 wait=1 wt=240 ' "$stub/events")" -eq 4 ] \
  || fail "unchanged deploy did not run up -t 60 for all 4 cells: [$(cat "$stub/events")]"
want_unchanged='desktop-cell-1: unchanged
desktop-cell-2: unchanged
saas-cell-1: unchanged
saas-cell-2: unchanged'
[ "$OUT" = "$want_unchanged" ] || fail "unchanged output: got [$OUT]"

# 3. SaaS-only change: Desktop stays unchanged, SaaS rolls one by one with clean stops.
reset_stub
printf '1' > "$stub/state/up-change.saas-cell-1"
printf '1' > "$stub/state/up-change.saas-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop saas-cell-1=saas desktop-cell-2=desktop saas-cell-2=saas
printf -- '--- saas-only change\n%s\n' "$OUT"
want_saas_events='up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-1
up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-2
up d=1 no_deps=1 t=60 wait=1 wt=240 saas-cell-1
events cid-saas-cell-1-v1
up d=1 no_deps=1 t=60 wait=1 wt=240 saas-cell-2
events cid-saas-cell-2-v1'
[ "$(cat "$stub/events")" = "$want_saas_events" ] \
  || fail "saas-only order wrong: [$(cat "$stub/events")]"
want_saas_out='desktop-cell-1: unchanged
desktop-cell-2: unchanged
saas-cell-1: stopped cleanly
saas-cell-2: stopped cleanly'
[ "$OUT" = "$want_saas_out" ] || fail "saas-only output wrong: [$OUT]"

# 4. Killed cells (SIGKILL exit 137, OOM, kill signal 9, exit 143, events fail): warning only, deploy continues.
reset_stub
for s in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf '1' > "$stub/state/up-change.$s"
done
printf 'kill  15\nkill  9\ndie 137 ' > "$stub/state/die-events.cid-desktop-cell-1-v1"
printf 'oom  \ndie 137 ' > "$stub/state/die-events.cid-desktop-cell-2-v1"
printf 'die 143 ' > "$stub/state/die-events.cid-saas-cell-1-v1"
printf '__FAIL__' > "$stub/state/die-events.cid-saas-cell-2-v1"
run_roll 0 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- killed cells\n%s\n' "$OUT"
want_killed='::warning title=Elsa cell stop::desktop-cell-1: was killed
::warning title=Elsa cell stop::desktop-cell-2: was killed
::warning title=Elsa cell stop::saas-cell-1: was killed
::warning title=Elsa cell stop::saas-cell-2: was killed'
[ "$OUT" = "$want_killed" ] || fail "killed output wrong: [$OUT]"
[ "$(grep -c '^up ' "$stub/events")" -eq 4 ] || fail "killed cell stopped deploy"

# 5. First cell fails to become healthy: second cell and other pools are NEVER touched.
reset_stub
printf '1' > "$stub/state/up-change.desktop-cell-1"
printf 'always' > "$stub/state/up-fail.desktop-cell-1"
run_roll 1 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- first cell fails\n%s\n' "$OUT"
grep -q '^desktop-cell-1: stopped cleanly$' <<<"$OUT" || fail "missing clean-stop log before failure"
grep -q '^::error title=Elsa cell rollout::desktop-cell-1 did not become healthy' <<<"$OUT" \
  || fail "missing clear error: [$OUT]"
if grep -q 'desktop-cell-2\|saas-cell-1\|saas-cell-2' "$stub/events"; then
  fail "remaining cells were touched after first cell failed: [$(cat "$stub/events")]"
fi

# 6. Interrupted deploy: neighbour (cell-2) is down while cell-1 is healthy -> repair cell-2 FIRST!
reset_stub
printf 'exited none' > "$stub/state/status.desktop-cell-2"
printf '1' > "$stub/state/up-change.desktop-cell-1"
printf '1' > "$stub/state/up-change.desktop-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
printf -- '--- repair down neighbour first\n%s\n' "$OUT"
want_repair='up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-2
up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-1
events cid-desktop-cell-1-v1'
[ "$(cat "$stub/events")" = "$want_repair" ] \
  || fail "did not repair down cell-2 before touching healthy cell-1: [$(cat "$stub/events")]"

# 7. Interrupted deploy: down neighbour CANNOT be made healthy -> stop there, healthy cell-1 untouched!
reset_stub
printf 'exited none' > "$stub/state/status.desktop-cell-2"
printf 'always' > "$stub/state/up-fail.desktop-cell-2"
printf '1' > "$stub/state/up-change.desktop-cell-1"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q '^::error title=Elsa cell rollout::desktop-cell-2 did not become healthy' <<<"$OUT" \
  || fail "missing clear error when down neighbour cannot be repaired: [$OUT]"
if grep -q 'desktop-cell-1' "$stub/events"; then
  fail "healthy cell-1 was touched when down cell-2 failed repair: [$(cat "$stub/events")]"
fi

# 8. Failed `ps` or `inspect` must NOT skip `-t 60`.
reset_stub
printf '1' > "$stub/state/ps-fail.desktop-cell-1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
grep -q '^up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-1$' "$stub/events" \
  || fail "failed ps skipped -t 60: [$(cat "$stub/events")]"

reset_stub
printf '1' > "$stub/state/inspect-fail.desktop-cell-1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
grep -q '^up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-1$' "$stub/events" \
  || fail "failed inspect skipped -t 60: [$(cat "$stub/events")]"

# 9. Fresh installation (no containers yet): brings up every cell one by one with -t 60.
reset_stub
printf 'missing' > "$stub/state/cid.desktop-cell-1"
printf 'missing' > "$stub/state/cid.desktop-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(grep -c '^up d=1 no_deps=1 t=60 wait=1 wt=240 ' "$stub/events")" -eq 2 ] \
  || fail "fresh install did not bring up both cells: [$(cat "$stub/events")]"

# 10. Overall deadline (CELL_ROLL_BUDGET) clamps --wait-timeout and stops clearly when exhausted.
reset_stub
CELL_ROLL_BUDGET=90 CELL_WAIT_TIMEOUT=240 run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
wt_used="$(sed -n 's/^up .* wt=\([0-9]*\) desktop-cell-1$/\1/p' "$stub/events")"
[ -n "$wt_used" ] && [ "$wt_used" -le 90 ] || fail "wait timeout ($wt_used) exceeded CELL_ROLL_BUDGET=90"

# 11. Flow-store retry: retries up when pool is in CELL_FLOWS_ON, does not retry otherwise.
reset_stub
printf '1' > "$stub/state/up-fail.desktop-cell-1"
CELL_FLOWS_ON="desktop" CELL_WAIT_RETRY_SLEEP=1 run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ "$(grep -c '^up .* desktop-cell-1$' "$stub/events")" -eq 2 ] \
  || fail "flow-store pool did not retry up: [$(cat "$stub/events")]"

reset_stub
printf '1' > "$stub/state/up-fail.desktop-cell-1"
CELL_FLOWS_ON="saas" CELL_WAIT_RETRY_SLEEP=1 run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ "$(grep -c '^up .* desktop-cell-1$' "$stub/events")" -eq 1 ] \
  || fail "non-flow-store pool retried up: [$(cat "$stub/events")]"

# 12. Invalid timeouts fall back to defaults; invalid cell names rejected before docker runs.
reset_stub
CELL_STOP_TIMEOUT="bad" CELL_WAIT_TIMEOUT="1;rm" CELL_ROLL_BUDGET="0" \
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
grep -q '^up d=1 no_deps=1 t=60 wait=1 wt=240 desktop-cell-1$' "$stub/events" \
  || fail "bad env timeouts were used: [$(cat "$stub/events")]"

reset_stub
run_roll 2 "$stub/docker-compose.cells.yml" -- 'desktop-cell-1;rm=desktop'
[ ! -s "$stub/events" ] || fail "called docker for invalid service name"

# 13. Compose file omits stop_grace_period in this PR (with comment explaining why),
#     so the next gateway-only deploy does not recreate cells.
if grep -qE '^[[:space:]]*stop_grace_period:' "$compose_repo"; then
  fail "$compose_repo must omit stop_grace_period in this PR so gateway deploys do not recreate all cells"
fi
grep -qi 'stop_grace_period' "$compose_repo" \
  || fail "$compose_repo missing comment explaining why stop_grace_period is omitted for now"

# 14. Deploy workflow wiring: uploads roll-cells.sh, runs after paused-runs.sh,
#     final --remove-orphans targets only gateway (never cells), job timeout matches budget,
#     and documents why the later Elsa upgrade cannot use rolling order.
grep -qE '^ +deploy/hetzner/roll-cells\.sh "\$\{TARGET\}:/opt/tamma-brain/deploy/roll-cells\.sh"$' "$wf" \
  || fail "$wf does not upload deploy/hetzner/roll-cells.sh"
paused_line="$(grep -nF 'bash paused-runs.sh docker-compose.cells.yml desktop saas </dev/null || true' "$wf" | cut -d: -f1 || true)"
roll_line="$(grep -n 'bash roll-cells\.sh docker-compose\.cells\.yml' "$wf" | head -n1 | cut -d: -f1 || true)"
orphan_line="$(grep -n 'up -d --remove-orphans --wait' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$roll_line" ]; then
  fail "$wf does not run roll-cells.sh"
elif [ -z "$paused_line" ] || [ "$paused_line" -ge "$roll_line" ]; then
  fail "$wf runs roll-cells.sh before paused-runs.sh"
elif [ -z "$orphan_line" ] || [ "$roll_line" -ge "$orphan_line" ]; then
  fail "$wf runs --remove-orphans before roll-cells.sh"
fi
# Final --remove-orphans must name gateway (--no-deps gateway), never all services.
grep -qE 'up -d --remove-orphans --wait --wait-timeout [0-9]+ --no-deps gateway$' "$wf" \
  || fail "$wf final --remove-orphans may touch cells (expected --no-deps gateway)"
# Job timeout must exceed the 15-minute roll budget with room for post-checks (>= 25 min).
job_min="$(sed -nE 's/^    timeout-minutes: ([0-9]+)$/\1/p' "$wf" | head -n1)"
[ -n "$job_min" ] && [ "$job_min" -ge 25 ] || fail "$wf job timeout-minutes ($job_min) too small for roll budget + post-checks"
grep -qi 'Elsa upgrade' "$wf" || fail "$wf missing comment about the later Elsa upgrade"
grep -qi 'Elsa upgrade' "$script" || fail "$script missing comment about the later Elsa upgrade"

# 15. Real Docker Compose integration test (CI): small alpine dummy services.
if [ "${1:-}" = "--docker" ]; then
  proj="roll-cells-test-$$"
  dc_dir="$stub/dc"
  mkdir -p "$dc_dir"
  dc_file="$dc_dir/compose.yml"
  dc_env="$dc_dir/.env"
  cleanup_dc() {
    docker compose -p "$proj" -f "$dc_file" --env-file "$dc_env" down -v --remove-orphans >/dev/null 2>&1 || true
    rm -rf "$stub"
  }
  trap cleanup_dc EXIT

  write_compose() {
    local with_orphan="${1:-0}"
    cat > "$dc_file" <<'YAML'
x-cell: &cell
  image: alpine:3.20
  healthcheck:
    test: ["CMD", "test", "-f", "/tmp/healthy"]
    interval: 1s
    timeout: 1s
    retries: 20
    start_period: 1s
  command:
    - sh
    - -c
    - |
      if [ "$CELL_MODE" = "hang" ]; then
        trap '' TERM
      else
        trap 'sleep 1; exit 0' TERM
      fi
      if [ "$CELL_MODE" != "unhealthy" ]; then
        touch /tmp/healthy
      fi
      while true; do sleep 1 & wait $!; done

services:
  gateway:
    image: alpine:3.20
    environment:
      GW_TAG: ${GW_TAG:-v1}
    command: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1 & wait $!; done"]
  desktop-cell-1:
    <<: *cell
    environment:
      CELL_TAG: ${DESKTOP_TAG:-v1}
      CELL_MODE: ${DESKTOP_C1_MODE:-clean}
  desktop-cell-2:
    <<: *cell
    environment:
      CELL_TAG: ${DESKTOP_TAG:-v1}
      CELL_MODE: ${DESKTOP_C2_MODE:-clean}
  saas-cell-1:
    <<: *cell
    environment:
      CELL_TAG: ${SAAS_TAG:-v1}
      CELL_MODE: ${SAAS_C1_MODE:-clean}
  saas-cell-2:
    <<: *cell
    environment:
      CELL_TAG: ${SAAS_TAG:-v1}
      CELL_MODE: ${SAAS_C2_MODE:-clean}
YAML
    if [ "$with_orphan" = "1" ]; then
      cat >> "$dc_file" <<'YAML'
  old-orphan:
    image: alpine:3.20
    command: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1 & wait $!; done"]
YAML
    fi
  }

  dc() { docker compose -p "$proj" -f "$dc_file" --env-file "$dc_env" "$@"; }
  cid_of() { dc ps -a -q "$1" | head -n1; }
  started_of() { docker inspect --format '{{.State.StartedAt}}' "$(cid_of "$1")"; }
  roll_real() {
    COMPOSE_PROJECT_NAME="$proj" CELL_WAIT_TIMEOUT=30 CELL_ROLL_BUDGET=180 \
      bash "$script" "$dc_file" -- \
      desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
  }

  printf 'GW_TAG=v1\nDESKTOP_TAG=v1\nSAAS_TAG=v1\n' > "$dc_env"
  write_compose 1
  dc up -d --wait --wait-timeout 30 gateway old-orphan >/dev/null
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: initial install\n%s\n' "$OUT"

  # Record initial container IDs and start times of all 4 cells.
  d1_id="$(cid_of desktop-cell-1)"; d1_st="$(started_of desktop-cell-1)"
  d2_id="$(cid_of desktop-cell-2)"; d2_st="$(started_of desktop-cell-2)"
  s1_id="$(cid_of saas-cell-1)";    s1_st="$(started_of saas-cell-1)"
  s2_id="$(cid_of saas-cell-2)";    s2_st="$(started_of saas-cell-2)"

  # A. Unchanged cells (gateway changes + old-orphan removed from compose):
  #    all 4 cells keep exact container IDs and StartedAt, orphan is removed.
  write_compose 0
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v1\n' > "$dc_env"
  dc up -d --wait --wait-timeout 30 gateway >/dev/null
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: gateway-only deploy\n%s\n' "$OUT"
  dc up -d --remove-orphans --wait --wait-timeout 30 --no-deps gateway >/dev/null
  [ "$(cid_of desktop-cell-1)" = "$d1_id" ] && [ "$(started_of desktop-cell-1)" = "$d1_st" ] || fail "real docker: desktop-cell-1 changed on gateway deploy"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ] && [ "$(started_of desktop-cell-2)" = "$d2_st" ] || fail "real docker: desktop-cell-2 changed on gateway deploy"
  [ "$(cid_of saas-cell-1)" = "$s1_id" ] && [ "$(started_of saas-cell-1)" = "$s1_st" ] || fail "real docker: saas-cell-1 changed on gateway deploy"
  [ "$(cid_of saas-cell-2)" = "$s2_id" ] && [ "$(started_of saas-cell-2)" = "$s2_st" ] || fail "real docker: saas-cell-2 changed on gateway deploy"
  if docker ps -a --format '{{.Names}}' | grep -q "${proj}-old-orphan"; then
    fail "real docker: orphan container was not removed"
  fi

  # B. SaaS-only move: Desktop untouched, SaaS cells replaced one after the other and stopped cleanly.
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v2\n' > "$dc_env"
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: saas-only move\n%s\n' "$OUT"
  [ "$(cid_of desktop-cell-1)" = "$d1_id" ] && [ "$(started_of desktop-cell-1)" = "$d1_st" ] || fail "real docker: desktop-cell-1 changed on saas-only move"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ] && [ "$(started_of desktop-cell-2)" = "$d2_st" ] || fail "real docker: desktop-cell-2 changed on saas-only move"
  s1_id2="$(cid_of saas-cell-1)"; s2_id2="$(cid_of saas-cell-2)"
  [ "$s1_id2" != "$s1_id" ] || fail "real docker: saas-cell-1 was not recreated"
  [ "$s2_id2" != "$s2_id" ] || fail "real docker: saas-cell-2 was not recreated"
  grep -q '^saas-cell-1: stopped cleanly$' <<<"$OUT" || fail "real docker: saas-cell-1 did not log stopped cleanly: [$OUT]"
  grep -q '^saas-cell-2: stopped cleanly$' <<<"$OUT" || fail "real docker: saas-cell-2 did not log stopped cleanly: [$OUT]"

  # C. Cell ignores SIGTERM: -t 3 applies to the old container being replaced, and logs "was killed" warning.
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v2\nSAAS_C1_MODE=hang\n' > "$dc_env"
  roll_real >/dev/null 2>&1
  t0=$SECONDS
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v3\nSAAS_C1_MODE=clean\n' > "$dc_env"
  OUT="$(COMPOSE_PROJECT_NAME="$proj" CELL_STOP_TIMEOUT=3 CELL_WAIT_TIMEOUT=30 CELL_ROLL_BUDGET=180 \
    bash "$script" "$dc_file" -- \
    desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas 2>&1)"
  took=$((SECONDS - t0))
  printf -- '--- real docker: killed cell (%ss)\n%s\n' "$took" "$OUT"
  [ "$took" -ge 3 ] || fail "real docker: -t 3 did not apply to replaced container (took ${took}s)"
  grep -q '^::warning title=Elsa cell stop::saas-cell-1: was killed$' <<<"$OUT" \
    || fail "real docker: hung saas-cell-1 did not warn killed: [$OUT]"

  # D. First cell fails to become healthy: second cell keeps running untouched.
  printf 'GW_TAG=v2\nDESKTOP_TAG=bad\nDESKTOP_C1_MODE=unhealthy\nSAAS_TAG=v3\n' > "$dc_env"
  bad_rc=0
  OUT="$(COMPOSE_PROJECT_NAME="$proj" CELL_STOP_TIMEOUT=3 CELL_WAIT_TIMEOUT=5 CELL_ROLL_BUDGET=60 \
    bash "$script" "$dc_file" -- \
    desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas 2>&1)" || bad_rc=$?
  printf -- '--- real docker: first cell unhealthy (exit %s)\n%s\n' "$bad_rc" "$OUT"
  [ "$bad_rc" -ne 0 ] || fail "real docker: unhealthy first cell did not fail"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ] && [ "$(started_of desktop-cell-2)" = "$d2_st" ] \
    || fail "real docker: desktop-cell-2 was touched when desktop-cell-1 failed"

  # E. Interrupted deploy recovery: desktop-cell-1 is unhealthy, desktop-cell-2 is healthy.
  #    Fixing Desktop repairs desktop-cell-1 FIRST, then rolls desktop-cell-2.
  printf 'GW_TAG=v2\nDESKTOP_TAG=v2\nDESKTOP_C1_MODE=clean\nSAAS_TAG=v3\n' > "$dc_env"
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: repair unhealthy cell-1 first\n%s\n' "$OUT"
  grep -q '^desktop-cell-2: stopped cleanly$' <<<"$OUT" \
    || fail "real docker: desktop-cell-2 did not roll cleanly after cell-1 repair: [$OUT]"
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all roll-cells checks passed"
