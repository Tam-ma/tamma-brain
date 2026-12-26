#!/usr/bin/env bash
# Tests deploy/hetzner/roll-cells.sh with a stub docker:
# - stops each running cell with SIGTERM and a 60s timeout (-t 60)
# - checks exit code and state: logs only "stopped cleanly" or a warning
#   "was killed" (killed never stops the deploy)
# - within each pool, recreates and waits for the first cell to be healthy
#   before stopping the second
# - if the first cell does not become healthy, leaves the remaining cells
#   running and fails with a clear error
# - checks stop_grace_period in deploy/docker-compose.cells.yml and the
#   wiring and Elsa-upgrade comment in .github/workflows/deploy-hetzner.yml.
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

# Stub sleep: records sleeps without waiting.
cat > "$stub/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf 'sleep %s\n' "$*" >> "$STUB_DIR/events"
STUB

# Stub docker:
# - records every subcommand in $STUB_DIR/events (one line per call)
# - supports:
#     compose -f <file> [--profile ...] ps -a -q <svc>
#     compose -f <file> [--profile ...] stop -t <sec> <svc>
#     compose -f <file> [--profile ...] up -d --no-deps --wait --wait-timeout <sec> <svc>
#     inspect --format <fmt> <cid>
# - behavior controlled by files in $STUB_DIR/state/:
#     pre-status.<svc>   (default: running; "missing" => ps returns empty)
#     post-inspect.<svc> (default: "exited false 0")
#     stop-rc.<svc>      (default: 0)
#     up-fail.<svc>      (number of times `up` should fail before succeeding, or "always")
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail

read_state() {
  local f="$STUB_DIR/state/$1"
  if [ -f "$f" ]; then cat "$f"; else printf '%s' "$2"; fi
}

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
  if [ "$fmt" = '{{.State.Status}}' ]; then
    printf '%s\n' "$(read_state "pre-status.$svc" "running")"
  else
    printf 'inspect %s\n' "$svc" >> "$STUB_DIR/events"
    out="$(read_state "post-inspect.$svc" "exited false 0")"
    if [ "$out" = "__FAIL__" ]; then exit 1; fi
    printf '%s\n' "$out"
  fi
  exit 0
fi

if [ "${1:-}" = "compose" ]; then
  shift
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
      pre="$(read_state "pre-status.$svc" "running")"
      if [ "$pre" != "missing" ]; then
        printf 'cid-%s\n' "$svc"
      fi
      ;;
    stop)
      timeout_arg="" svc=""
      while [ "$#" -gt 0 ]; do
        case "$1" in
          -t|--timeout) timeout_arg="$2"; shift 2 ;;
          *) svc="$1"; shift ;;
        esac
      done
      printf 'stop -t %s %s\n' "$timeout_arg" "$svc" >> "$STUB_DIR/events"
      rc="$(read_state "stop-rc.$svc" "0")"
      exit "$rc"
      ;;
    up)
      svc="" wt="" no_deps=0 wait_flag=0 detach=0
      while [ "$#" -gt 0 ]; do
        case "$1" in
          -d) detach=1; shift ;;
          --no-deps) no_deps=1; shift ;;
          --wait) wait_flag=1; shift ;;
          --wait-timeout) wt="$2"; shift 2 ;;
          *) svc="$1"; shift ;;
        esac
      done
      printf 'up d=%s no_deps=%s wait=%s wt=%s %s\n' "$detach" "$no_deps" "$wait_flag" "$wt" "$svc" >> "$STUB_DIR/events"
      mode="$(read_state "up-fail.$svc" "0")"
      if [ "$mode" = "always" ]; then
        exit 1
      elif [ "$mode" -gt 0 ] 2>/dev/null; then
        printf '%s' "$((mode - 1))" > "$STUB_DIR/state/up-fail.$svc"
        exit 1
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

# 1. Clean stop: every cell exits in time, rolled one by one within each pool.
reset_stub
run_roll 0 "$stub/docker-compose.cells.yml" --profile shared-stores -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- clean rolling stop\n%s\n' "$OUT"
want_events='stop -t 60 desktop-cell-1
inspect desktop-cell-1
up d=1 no_deps=1 wait=1 wt=240 desktop-cell-1
stop -t 60 desktop-cell-2
inspect desktop-cell-2
up d=1 no_deps=1 wait=1 wt=240 desktop-cell-2
stop -t 60 saas-cell-1
inspect saas-cell-1
up d=1 no_deps=1 wait=1 wt=240 saas-cell-1
stop -t 60 saas-cell-2
inspect saas-cell-2
up d=1 no_deps=1 wait=1 wt=240 saas-cell-2'
[ "$(cat "$stub/events")" = "$want_events" ] || fail "clean rolling order wrong: got [$(cat "$stub/events")]"
want_out='desktop-cell-1: stopped cleanly
desktop-cell-2: stopped cleanly
saas-cell-1: stopped cleanly
saas-cell-2: stopped cleanly'
[ "$OUT" = "$want_out" ] || fail "clean rolling output wrong: got [$OUT]"

# 2. Interleaved input still rolls pool-by-pool, first cell healthy before second stops.
reset_stub
run_roll 0 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop saas-cell-1=saas desktop-cell-2=desktop saas-cell-2=saas
[ "$(cat "$stub/events")" = "$want_events" ] || fail "interleaved cells were not grouped by pool: [$(cat "$stub/events")]"

# 3. Cell must be killed (SIGKILL exit 137): logs warning "was killed", deploy continues.
reset_stub
printf 'exited false 137' > "$stub/state/post-inspect.desktop-cell-1"
printf 'exited true 137' > "$stub/state/post-inspect.desktop-cell-2"
printf 'exited false 143' > "$stub/state/post-inspect.saas-cell-1"
printf 'exited false 0' > "$stub/state/post-inspect.saas-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- killed cells\n%s\n' "$OUT"
want_killed='::warning title=Elsa cell stop::desktop-cell-1: was killed
::warning title=Elsa cell stop::desktop-cell-2: was killed
::warning title=Elsa cell stop::saas-cell-1: was killed
saas-cell-2: stopped cleanly'
[ "$OUT" = "$want_killed" ] || fail "killed output wrong: got [$OUT]"
# All 4 cells still got recreated.
[ "$(grep -c '^up ' "$stub/events")" -eq 4 ] || fail "killed cell stopped the deploy: [$(cat "$stub/events")]"

# 4. Inspect failure or non-zero exit code or still running also counts as "was killed".
for bad in "__FAIL__" "running false 0" "exited false 1" ""; do
  reset_stub
  printf '%s' "$bad" > "$stub/state/post-inspect.desktop-cell-1"
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  [ "$OUT" = "::warning title=Elsa cell stop::desktop-cell-1: was killed" ] \
    || fail "inspect '$bad' did not warn killed: [$OUT]"
done

# 5. If docker compose stop itself returns non-zero, still logs "was killed" and continues to recreate.
reset_stub
printf '1' > "$stub/state/stop-rc.desktop-cell-1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ "$OUT" = "::warning title=Elsa cell stop::desktop-cell-1: was killed" ] \
  || fail "stop failure did not warn killed: [$OUT]"
grep -q '^up .* desktop-cell-1$' "$stub/events" || fail "stop failure skipped up"

# 6. First cell fails to become healthy: second cell and other pools are NEVER stopped or recreated.
reset_stub
printf 'always' > "$stub/state/up-fail.desktop-cell-1"
run_roll 1 "$stub/docker-compose.cells.yml" -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- first cell fails\n%s\n' "$OUT"
grep -q '^desktop-cell-1: stopped cleanly$' <<<"$OUT" || fail "first cell stop not logged"
grep -q '^::error title=Elsa cell rollout::desktop-cell-1 did not become healthy' <<<"$OUT" \
  || fail "missing clear error when first cell fails: [$OUT]"
if grep -q 'desktop-cell-2\|saas-cell-1\|saas-cell-2' "$stub/events"; then
  fail "remaining cells were touched after first cell failed: [$(cat "$stub/events")]"
fi

# 7. Fresh host (no container yet) or already exited container: skips stop, recreates cleanly.
reset_stub
printf 'missing' > "$stub/state/pre-status.desktop-cell-1"
printf 'exited' > "$stub/state/pre-status.desktop-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
if grep -q '^stop ' "$stub/events"; then
  fail "stopped non-running containers: [$(cat "$stub/events")]"
fi
[ "$(grep -c '^up ' "$stub/events")" -eq 2 ] || fail "did not start non-running containers"
[ -z "$OUT" ] || fail "unexpected stop output for non-running containers: [$OUT]"

# 8. Flow-store retry: retries up when pool is in CELL_FLOWS_ON, does not retry otherwise.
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

# 9. Invalid timeouts fall back to defaults (60 / 240); invalid service/pool names are rejected.
reset_stub
CELL_STOP_TIMEOUT="bad" CELL_WAIT_TIMEOUT="1;rm" run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
grep -q '^stop -t 60 desktop-cell-1$' "$stub/events" || fail "bad stop timeout was used"
grep -q '^up d=1 no_deps=1 wait=1 wt=240 desktop-cell-1$' "$stub/events" || fail "bad wait timeout was used"

reset_stub
run_roll 2 "$stub/docker-compose.cells.yml" -- 'desktop-cell-1;rm=desktop'
[ ! -s "$stub/events" ] || fail "called docker for invalid service name"

# 10. Compose file sets stop_grace_period: 60s for every cell.
grep -qE '^  stop_grace_period: 60s$' "$compose_repo" \
  || fail "$compose_repo does not set stop_grace_period: 60s on x-cell"
if command -v yq >/dev/null 2>&1; then
  for svc in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    gp="$(yq -r ".services.\"$svc\".stop_grace_period" "$compose_repo")"
    [ "$gp" = "60s" ] || fail "$svc stop_grace_period is [$gp], want 60s"
  done
elif [ -n "${CI:-}" ]; then
  fail "yq is needed in CI"
else
  echo "--- yq not installed: per-service stop_grace_period checked in CI only"
fi

# 11. Deploy workflow uploads and runs roll-cells.sh after paused-runs.sh and before --remove-orphans,
#     and documents that the later Elsa upgrade cannot use rolling per-cell recreation.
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
grep -qi 'Elsa upgrade' "$wf" || fail "$wf missing comment about the later Elsa upgrade"
grep -qi 'Elsa upgrade' "$script" || fail "$script missing comment about the later Elsa upgrade"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all roll-cells checks passed"
