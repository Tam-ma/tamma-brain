#!/usr/bin/env bash
# Tests deploy/hetzner/roll-cells.sh with a stub docker (and with real Docker
# Compose when --docker is passed in CI):
# - checks Docker Compose version (>= 2.24.0) and fails clearly otherwise
# - uses `up -d -t 60 --wait --wait-timeout <N> <cell>` (NO `--no-deps`, so
#   Compose < 2.29.3 keeps the exact same config hash as full-project `up`)
# - detects replaced containers via id/start-time change and checks docker
#   events to log "stopped cleanly", warning "was killed", or warning
#   "unknown whether it stopped cleanly" when event history is missing/unreadable
# - distinguishes "no such container" from Docker ps/inspect failures and stops
#   before touching any cell in that pool on a Docker query error
# - repairs down/unhealthy cells in a pool before touching healthy neighbours,
#   and refuses to roll a cell if no neighbour is healthy
# - never changes a cell's image, and stops before touching its pool if it would
# - runs only with the deploy's lock on FD 9, never for a pool with an unfinished move, and takes the pools and their
#   database from the compose file
# - enforces one overall roll deadline (CELL_ROLL_BUDGET)
# - checks deploy/docker-compose.cells.yml, .github/workflows/deploy-hetzner.yml
#   (including preflight Compose check before modifying the host), and docs
#
#   test-roll-cells.sh [--docker [--no-database]]   (--no-database leaves out part F, which has nothing to do with
#                                                    the Compose version)
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/roll-cells.sh"
compose_repo="deploy/docker-compose.cells.yml"
wf=".github/workflows/deploy-hetzner.yml"
doc="docs/HETZNER-DEPLOYMENT.md"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin" "$stub/deploy" "$stub/upgrade-state"

# The rollout only runs inside the deploy, which holds the lock on FD 9. Here it runs as a copy whose state folder is
# this test's own, and this test holds the lock.
state_line='state_dir=/opt/tamma-brain/upgrade-state'
grep -qxF "$state_line" "$script" || fail "$script does not name the deploy's state folder"
grep -qxE ' +STATE_DIR=/opt/tamma-brain/upgrade-state' "$wf" || fail "$wf has another state folder than $script"
sed "s|^${state_line}\$|state_dir='$stub/upgrade-state'|" "$script" > "$stub/deploy/roll-cells.sh"
cp deploy/hetzner/apply-pool-pins.sh "$stub/deploy/"
script_repo="$script" script="$stub/deploy/roll-cells.sh"
lock="$stub/upgrade-state/deploy.lock"
exec 9>"$lock"
flock -n 9

cat > "$stub/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf 'sleep %s\n' "$*" >> "$STUB_DIR/events"
STUB

if ! command -v timeout >/dev/null 2>&1; then
cat > "$stub/bin/timeout" <<'STUB'
#!/usr/bin/env bash
kill_after=""
if [ "${1:-}" = "-k" ]; then kill_after="$2"; shift 2; fi
secs="$1"; shift
exec python3 -c '
import os, signal, subprocess, sys
secs = float(sys.argv[1])
kill_after = float(sys.argv[2])
p = subprocess.Popen(sys.argv[3:], start_new_session=True, close_fds=False)
def fwd(signum, _frame):
    try: os.killpg(p.pid, signum)
    except OSError: pass
for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(s, fwd)
try:
    sys.exit(p.wait(timeout=secs))
except subprocess.TimeoutExpired:
    try: os.killpg(p.pid, signal.SIGTERM)
    except OSError: pass
    try: p.wait(timeout=max(kill_after, 0.2))
    except subprocess.TimeoutExpired:
        try: os.killpg(p.pid, signal.SIGKILL)
        except OSError: pass
        p.wait()
    sys.exit(124)
' "$secs" "${kill_after:-0}" "$@"
STUB
chmod +x "$stub/bin/timeout"
fi

# Stub docker supporting:
#   compose version --short
#   compose -f <file> [--profile ...] ps -a -q <svc>
#   compose -f <file> [--profile ...] up --pull never -d -t <sec> --wait --wait-timeout <sec> <svc>
#   compose -f <file> [--profile ...] config --format json
#   image inspect --format {{.Id}} <ref>
#   inspect --format <fmt> <cid>
#   events --since ... --until ... --filter ... --format ...
#
# Per-service state files in $STUB_DIR/state/:
#   compose-ver         (default: "2.29.7"; "__FAIL__" => exit 1)
#   cid.<svc>           (current container id; empty/"missing" => none)
#   status.<svc>        (default: "running healthy")
#   started.<svc>       (default: "2026-12-25T20:00:00Z")
#   image.<svc>         (image id of the container; default "sha256:stub", the id of every image)
#   config-fail         ("1" => compose config exits 1)
#   ps-fail.<svc>       ("1" => ps exits 1)
#   inspect-fail.<svc>  ("daemon" => stderr daemon error + exit 1;
#                        "missing" => stderr "Error: No such object" + exit 1)
#   db-volume           (default: "vol"; empty => the pool has no database volume)
#   db-table.<db>       (what database <db> answers about its table of runs; default "present"; "fail" => exit 1)
#   db-exit             (exit code after that answer; default 0)
#   postgres-db         (POSTGRES_DB of the database container; default "elsa")
#   pool.<svc>          (CELL_POOL of the cell in the compose file; default: the pool in its name)
#   database.<pool>     (the database in the cells' connection string; default "elsa")
#   up-change.<svc>     ("0" => unchanged [default], "1" => replace with new cid/start)
#   up-after.<svc>      (status after an `up` that exits 0; default "running healthy")
#   up-breaks.<svc>     ("ps" or "inspect" => Docker stops answering after `up`)
#   up-fail.<svc>       ("always", or count of failures before succeeding)
#   live-events.<cid>   (output of the event stream opened before `up`; default none)
#   die-events.<cid>    (event history read afterwards; events output; "__FAIL__" => exit 1; "__EMPTY__" => empty)
cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail

read_state() {
  local f="$STUB_DIR/state/$1"
  if [ -f "$f" ]; then cat "$f"; else printf '%s' "$2"; fi
}

if [ "${1:-}" = "events" ]; then
  cid="" live=1
  shift
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --filter|-f)
        case "$2" in
          container=*) cid="${2#container=}" ;;
        esac
        shift 2 ;;
      --until) live=0; shift 2 ;;
      --since|--format) shift 2 ;;
      *) shift ;;
    esac
  done
  if [ "$live" -eq 1 ]; then
    # A live stream, started before `up`: prints and then stays open.
    ev="$(read_state "live-events.$cid" "")"
    [ -n "$ev" ] || exit 0
    printf '%s\n' "$ev"
    printf '%s' "$$" > "$STUB_DIR/state/live-pid"
    exec /bin/sleep 60
  fi
  printf 'events %s\n' "$cid" >> "$STUB_DIR/events"
  ev="$(read_state "die-events.$cid" $'kill  15\ndie 0 ')"
  if [ "$ev" = "__FAIL__" ]; then exit 1; fi
  if [ "$ev" = "__EMPTY__" ]; then exit 0; fi
  if [ -n "$ev" ]; then printf '%s\n' "$ev"; fi
  exit 0
fi

if [ "${1:-}" = "ps" ]; then
  [[ "$*" == *"label=com.docker.compose.project=tamma-cells "* ]] || exit 0
  svc="$*"; svc="${svc#*com.docker.compose.service=}"; svc="${svc%% *}"
  if [ "$(read_state "ps-fail.$svc" "0")" = "1" ]; then exit 1; fi
  cid="$(read_state "cid.$svc" "cid-$svc-v1")"
  if [ "$cid" != "missing" ] && [ -n "$cid" ]; then printf '%s\n' "$cid"; fi
  exit 0
fi

if [ "${1:-}" = "exec" ]; then
  cat >/dev/null
  db="$*"; db="${db##* -d }"; db="${db%% *}"
  case "$db" in *POSTGRES_DB*) db="$(read_state "postgres-db" "elsa")" ;; esac
  v="$(read_state "db-table.$db" "present")"
  if [ "$v" = "fail" ]; then exit 1; fi
  printf '%s\n' "$v"
  exit "$(read_state "db-exit" "0")"
fi

if [ "${1:-}" = "volume" ]; then
  v="$(read_state "db-volume" "vol")"
  if [ "$v" = "fail" ]; then exit 1; fi
  [ -z "$v" ] || printf '%s\n' "$v"
  exit 0
fi

if [ "${1:-}" = "image" ]; then echo "sha256:stub"; exit 0; fi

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
  ifail="$(read_state "inspect-fail.$svc" "0")"
  if [ "$ifail" = "hang" ]; then
    exec /bin/sleep 6
  elif [ "$ifail" = "daemon" ]; then
    echo "Cannot connect to the Docker daemon" >&2
    exit 1
  elif [ "$ifail" = "missing" ]; then
    echo "Error: No such object: $cid" >&2
    exit 1
  fi
  st="$(read_state "status.$svc" "running healthy")"
  sa="$(read_state "started.$svc" "2026-12-25T20:00:00Z")"
  case "$fmt" in
    *'StartedAt'*) printf '%s %s\n' "$st" "$sa" ;;
    '{{.Image}}') printf '%s\n' "$(read_state "image.$svc" "sha256:stub")" ;;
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
    config)
      if [ "$(read_state "config-fail" "0")" = "1" ]; then exit 1; fi
      printf '{"name":"tamma-cells","services":{'
      for p in desktop saas; do
        for n in 1 2; do
          printf '"%s-cell-%s":{"image":"stub:%s","environment":{"CELL_POOL":"%s","ConnectionStrings__DefaultConnection":"Host=elsa-%s-db;Database=%s;Username=elsa"}},' \
            "$p" "$n" "$p" "$(read_state "pool.$p-cell-$n" "$p")" "$p" "$(read_state "database.$p" "elsa")"
        done
        printf '"elsa-%s-db":{"volumes":[{"type":"volume","source":"elsa-%s-pg"}]},' "$p" "$p"
      done
      printf '"gateway":{}}}\n'
      ;;
    ps)
      svc=""
      for arg in "$@"; do svc="$arg"; done
      if [ "$(read_state "ps-fail.$svc" "0")" = "1" ]; then
        echo "Cannot connect to the Docker daemon" >&2
        exit 1
      fi
      cid="$(read_state "cid.$svc" "cid-$svc-v1")"
      if [ "$cid" != "missing" ] && [ -n "$cid" ]; then
        printf '%s\n' "$cid"
      fi
      ;;
    up)
      svc="" wt="" st="" no_deps=0 wait_flag=0 detach=0 pull_never=0
      while [ "$#" -gt 0 ]; do
        case "$1" in
          -d) detach=1; shift ;;
          --pull) [ "$2" = "never" ] || exit 9; pull_never=1; shift 2 ;;
          --no-deps) no_deps=1; shift ;;
          --wait) wait_flag=1; shift ;;
          --wait-timeout) wt="$2"; shift 2 ;;
          -t|--timeout) st="$2"; shift 2 ;;
          *) svc="$1"; shift ;;
        esac
      done
      [ "$pull_never" = 1 ] || { echo "up without --pull never" >&2; exit 9; }
      printf 'up d=%s no_deps=%s t=%s wait=%s wt=%s %s\n' "$detach" "$no_deps" "$st" "$wait_flag" "$wt" "$svc" >> "$STUB_DIR/events"
      if [ -f "$STUB_DIR/state/live-events.cid-$svc-v1" ]; then
        for _ in $(seq 1 100); do
          [ ! -f "$STUB_DIR/state/live-pid" ] || break
          /bin/sleep 0.05
        done
      fi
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
      if [ "$cur_cid" = "missing" ] || [ -z "$cur_cid" ] || [ "$(read_state "up-change.$svc" "0")" = "1" ] || [ "$(read_state "inspect-fail.$svc" "0")" = "missing" ]; then
        printf 'cid-%s-v2' "$svc" > "$STUB_DIR/state/cid.$svc"
        printf '0' > "$STUB_DIR/state/inspect-fail.$svc"
        printf '2026-12-25T20:05:00Z' > "$STUB_DIR/state/started.$svc"
      fi
      read_state "up-after.$svc" "running healthy" > "$STUB_DIR/state/status.$svc"
      case "$(read_state "up-breaks.$svc" "")" in
        ps) printf '1' > "$STUB_DIR/state/ps-fail.$svc" ;;
        inspect) printf 'daemon' > "$STUB_DIR/state/inspect-fail.$svc" ;;
      esac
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

# 0. Only the deploy rolls cells: without its lock on FD 9 nothing is touched, whatever FD 9 is.
no_lock() {
  grep -q 'use the workflow "Deploy Hetzner Docker Compose"' <<<"$OUT" || fail "0 ($1): did not name the workflow: [$OUT]"
  [ ! -s "$stub/events" ] || fail "0 ($1): cells were touched: [$(cat "$stub/events")]"
}
roll_both=("$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop)
reset_stub; run_roll 1 "${roll_both[@]}" 9>&-; no_lock "FD 9 is closed"
reset_stub; run_roll 1 "${roll_both[@]}" 9>"$stub/other-file"; no_lock "FD 9 is another file"
reset_stub; run_roll 1 "${roll_both[@]}" 9>"$lock"; no_lock "somebody else holds the lock"
exec 9>&-
reset_stub; run_roll 1 "${roll_both[@]}" 9>"$lock"; no_lock "FD 9 is the lock file, but nobody holds the lock"
exec 9>"$lock"
flock -n 9
reset_stub; run_roll 0 "${roll_both[@]}"

# 0b. What is named must be what the compose file has, and no named pool may have an unfinished move. All of it is
#     checked before the first cell of any pool is touched.
early() {
  grep -qF "$2" <<<"$OUT" || fail "0b ($1): did not stop with its reason: [$OUT]"
  [ ! -s "$stub/events" ] || fail "0b ($1): cells were touched: [$(cat "$stub/events")]"
}
for bad in desktop-cell-1=deskotp desktop-cell-1=saas gateway=desktop desktop-cell-3=desktop; do
  reset_stub
  printf 'missing' > "$stub/state/cid.desktop-cell-1"
  printf 'sha256:other' > "$stub/state/image.desktop-cell-2"
  run_roll 1 "$stub/docker-compose.cells.yml" -- saas-cell-1=saas "$bad"
  early "$bad" "is not a cell of pool"
done
reset_stub
printf 'x' > "$stub/upgrade-state/move-desktop.env"
run_roll 1 "$stub/docker-compose.cells.yml" -- saas-cell-1=saas desktop-cell-1=desktop
early "unfinished move" "unfinished move"
run_roll 0 "$stub/docker-compose.cells.yml" -- saas-cell-1=saas
rm "$stub/upgrade-state/move-desktop.env"
reset_stub
printf 'other' > "$stub/state/database.desktop"
run_roll 1 "$stub/docker-compose.cells.yml" -- saas-cell-1=saas desktop-cell-1=desktop
early "another database" "which database"
reset_stub
printf '1' > "$stub/state/config-fail"
run_roll 1 "${roll_both[@]}"
early "unreadable compose file" "Could not read"
# The other cells of the pool are those with its CELL_POOL, whatever their names are.
reset_stub
printf 'desktop' > "$stub/state/pool.saas-cell-1"
printf 'sha256:other' > "$stub/state/image.saas-cell-1"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ ! -s "$stub/events" ] || fail "0b: a cell of the pool with another name was not looked at: [$(cat "$stub/events")]"

# 1. Compose version checks: fails clearly when old, unparseable, or missing.
for bad_v in "__FAIL__" "2.23.9" "2.19.1" "1.29.2" "unknown"; do
  reset_stub
  printf '%s' "$bad_v" > "$stub/state/compose-ver"
  run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  grep -q '^::error title=Docker Compose version::' <<<"$OUT" \
    || fail "compose version '$bad_v' did not fail clearly: [$OUT]"
  [ ! -s "$stub/events" ] || fail "called up despite bad compose version '$bad_v'"
done
for good_v in "2.24.0" "2.29.2" "v2.29.7" "5.6.1"; do
  reset_stub
  printf '%s' "$good_v" > "$stub/state/compose-ver"
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
done

# Accept a remaining wait timeout in 230..240s on default-budget checks (so a
# clock tick across sequential cells cannot flake while wrong values like 60 or
# empty still fail). Every other field and line order stays an exact match.
wt_range_re='(23[0-9]|240)'
normalize_wt_events() {
  sed -E "s/(^up d=1 no_deps=0 t=60 wait=1 )wt=${wt_range_re}( [a-z0-9-]+)$/\1wt=230..240\3/"
}
# Self-test the matcher: 230..240 pass; 60, empty, 229, and 241 must fail.
for ok_wt in 230 239 240; do
  got_norm="$(printf 'up d=1 no_deps=0 t=60 wait=1 wt=%s saas-cell-2\n' "$ok_wt" | normalize_wt_events)"
  [ "$got_norm" = "up d=1 no_deps=0 t=60 wait=1 wt=230..240 saas-cell-2" ] \
    || fail "wt matcher rejected valid wt=${ok_wt}: [$got_norm]"
done
for bad_wt in "" "60" "229" "241"; do
  got_norm="$(printf 'up d=1 no_deps=0 t=60 wait=1 wt=%s saas-cell-2\n' "$bad_wt" | normalize_wt_events)"
  [ "$got_norm" != "up d=1 no_deps=0 t=60 wait=1 wt=230..240 saas-cell-2" ] \
    || fail "wt matcher accepted invalid wt='${bad_wt}'"
done

# 2. Unchanged deploy: no `--no-deps` (keeps Compose < 2.29.3 config hash identical),
#    leaves all 4 cells untouched (no events check, no stop/recreate).
reset_stub
run_roll 0 "$stub/docker-compose.cells.yml" --profile shared-stores -- \
  desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
printf -- '--- unchanged deploy\n%s\n' "$OUT"
if grep -q '^events ' "$stub/events"; then
  fail "unchanged deploy checked die events: [$(cat "$stub/events")]"
fi
[ "$(normalize_wt_events < "$stub/events" | grep -c '^up d=1 no_deps=0 t=60 wait=1 wt=230\.\.240 ')" -eq 4 ] \
  || fail "unchanged deploy must run up WITHOUT --no-deps and WITH -t 60 and wt in 230..240: [$(cat "$stub/events")]"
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
want_saas_events='up d=1 no_deps=0 t=60 wait=1 wt=230..240 desktop-cell-1
up d=1 no_deps=0 t=60 wait=1 wt=230..240 desktop-cell-2
up d=1 no_deps=0 t=60 wait=1 wt=230..240 saas-cell-1
events cid-saas-cell-1-v1
up d=1 no_deps=0 t=60 wait=1 wt=230..240 saas-cell-2
events cid-saas-cell-2-v1'
[ "$(normalize_wt_events < "$stub/events")" = "$want_saas_events" ] \
  || fail "saas-only order wrong: [$(cat "$stub/events")]"
want_saas_out='desktop-cell-1: unchanged
desktop-cell-2: unchanged
saas-cell-1: stopped cleanly
saas-cell-2: stopped cleanly'
[ "$OUT" = "$want_saas_out" ] || fail "saas-only output wrong: [$OUT]"

# 4. Killed cells vs unreadable/missing event history:
#    - SIGKILL / OOM / non-zero exit => warning "was killed"
#    - docker events failure / empty / no die event => warning "unknown whether it stopped cleanly"
#    Neither stops the deploy.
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
printf -- '--- killed and unknown stop events\n%s\n' "$OUT"
want_killed='::warning title=Elsa cell stop::desktop-cell-1: was killed
::warning title=Elsa cell stop::desktop-cell-2: was killed
::warning title=Elsa cell stop::saas-cell-1: was killed
::warning title=Elsa cell stop::saas-cell-2: unknown whether it stopped cleanly'
[ "$OUT" = "$want_killed" ] || fail "killed/unknown output wrong: [$OUT]"
[ "$(grep -c '^up ' "$stub/events")" -eq 4 ] || fail "killed/unknown warning stopped deploy"

reset_stub
printf '1' > "$stub/state/up-change.desktop-cell-1"
printf '__EMPTY__' > "$stub/state/die-events.cid-desktop-cell-1-v1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ "$OUT" = "::warning title=Elsa cell stop::desktop-cell-1: unknown whether it stopped cleanly" ] \
  || fail "empty event history did not log unknown: [$OUT]"

# 4b. Docker keeps only its last 256 events and every health probe makes three, so the
#     stop can be gone from the history once the new cell is healthy. The stream opened
#     before `up` still has it, and it must not be left running.
for case in "clean|die 0 |desktop-cell-1: stopped cleanly" \
            "killed|kill  9
die 137 |::warning title=Elsa cell stop::desktop-cell-1: was killed"; do
  reset_stub
  rest="${case#*|}"
  printf '1' > "$stub/state/up-change.desktop-cell-1"
  printf '%s' "${rest%|*}" > "$stub/state/live-events.cid-desktop-cell-1-v1"
  printf '__EMPTY__' > "$stub/state/die-events.cid-desktop-cell-1-v1"
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  [ "$OUT" = "${rest##*|}" ] || fail "stop only in the live stream (${case%%|*}): [$OUT]"
  if [ ! -f "$stub/state/live-pid" ]; then
    fail "no event stream was opened before up (${case%%|*})"
  elif kill -0 "$(cat "$stub/state/live-pid")" 2>/dev/null; then
    fail "the event stream was left running (${case%%|*})"
    kill "$(cat "$stub/state/live-pid")" 2>/dev/null || true
  fi
done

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

# 5b. `up --wait` exits 0 although the cell isn't healthy (Compose 2.29.2 does this on
#     one timeout path), or Docker stops answering after it: never go on to the next cell.
#     Checked on a replaced cell, a fresh install and a repair.
for after in "running starting" "running unhealthy" "exited none" "ps" "inspect"; do
  for start in replace fresh repair; do
    reset_stub
    first=desktop-cell-1 second=desktop-cell-2
    case "$start" in
      replace) printf '1' > "$stub/state/up-change.$first" ;;
      fresh) printf 'missing' > "$stub/state/cid.$first"; printf 'missing' > "$stub/state/cid.$second"; printf 'missing' > "$stub/state/db-table.elsa" ;;
      repair) first=desktop-cell-2 second=desktop-cell-1; printf 'exited none' > "$stub/state/status.$first" ;;
    esac
    case "$after" in
      ps|inspect) printf '%s' "$after" > "$stub/state/up-breaks.$first"; want_err="could not be checked after its start" ;;
      *) printf '%s' "$after" > "$stub/state/up-after.$first"; want_err="did not become healthy" ;;
    esac
    run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas
    grep -q "^::error title=Elsa cell rollout::$first $want_err" <<<"$OUT" \
      || fail "up exits 0 but '$after' ($start): missing error: [$OUT]"
    if grep -q "^up .* \($second\|saas-cell-1\)\$" "$stub/events"; then
      fail "up exits 0 but '$after' ($start): next cell was touched: [$(cat "$stub/events")]"
    fi
  done
done

# 6. Interrupted deploy: neighbour (cell-2) is down while cell-1 is healthy -> repair cell-2 FIRST!
reset_stub
printf 'exited none' > "$stub/state/status.desktop-cell-2"
printf '1' > "$stub/state/up-change.desktop-cell-1"
printf '1' > "$stub/state/up-change.desktop-cell-2"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
printf -- '--- repair down neighbour first\n%s\n' "$OUT"
want_repair='up d=1 no_deps=0 t=60 wait=1 wt=230..240 desktop-cell-2
up d=1 no_deps=0 t=60 wait=1 wt=230..240 desktop-cell-1
events cid-desktop-cell-1-v1'
[ "$(normalize_wt_events < "$stub/events")" = "$want_repair" ] \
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

# 8. Docker ps or inspect error (Docker didn't answer): MUST stop with error BEFORE touching ANY cell in pool!
reset_stub
printf '1' > "$stub/state/ps-fail.desktop-cell-2"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
printf -- '--- ps fails on cell-2\n%s\n' "$OUT"
grep -q '^::error title=Elsa cell rollout::Could not query Docker for desktop-cell-2' <<<"$OUT" \
  || fail "ps failure did not stop with clear error: [$OUT]"
[ ! -s "$stub/events" ] || fail "ps failure touched cells in pool: [$(cat "$stub/events")]"

reset_stub
printf 'daemon' > "$stub/state/inspect-fail.desktop-cell-2"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
printf -- '--- inspect daemon error on cell-2\n%s\n' "$OUT"
grep -q '^::error title=Elsa cell rollout::Could not inspect desktop-cell-2' <<<"$OUT" \
  || fail "inspect daemon failure did not stop with clear error: [$OUT]"
[ ! -s "$stub/events" ] || fail "inspect daemon failure touched cells in pool: [$(cat "$stub/events")]"

# Inspect returning "No such object" is NOT a daemon error: treated as missing container and repaired first!
reset_stub
printf 'missing' > "$stub/state/inspect-fail.desktop-cell-2"
printf '1' > "$stub/state/up-change.desktop-cell-1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(normalize_wt_events < "$stub/events")" = "$want_repair" ] \
  || fail "No-such-object container was not repaired before healthy cell-1: [$(cat "$stub/events")]"

# 8b. Another image: stops before any cell of the pool is touched.
reset_stub
printf 'sha256:other' > "$stub/state/image.desktop-cell-2"
printf '1' > "$stub/state/up-change.desktop-cell-1"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q 'Only a pool move changes the engine' <<<"$OUT" || fail "another image did not stop with its reason: [$OUT]"
[ ! -s "$stub/events" ] || fail "another image: cells were touched: [$(cat "$stub/events")]"

# 8c. The same for a cell of the pool that is not named, whether the named one exists or not, and for a second container.
for named in cid-desktop-cell-1-v1 missing; do
  reset_stub
  printf '%s' "$named" > "$stub/state/cid.desktop-cell-1"
  printf 'sha256:other' > "$stub/state/image.desktop-cell-2"
  run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  grep -q 'Only a pool move changes the engine' <<<"$OUT" || fail "8c ($named): the other cell of the pool was not looked at: [$OUT]"
  [ ! -s "$stub/events" ] || fail "8c ($named): cells were touched: [$(cat "$stub/events")]"
done
reset_stub
printf 'cid-desktop-cell-1-v1\ncid-old-v1' > "$stub/state/cid.desktop-cell-1"
printf 'sha256:other' > "$stub/state/image.old"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
[ ! -s "$stub/events" ] || fail "8c: a second container with another image was not looked at: [$(cat "$stub/events")]"
# One cell is gone and the other one has the image: the missing one is started.
reset_stub
printf 'missing' > "$stub/state/cid.desktop-cell-1"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
[ "$(grep -c '^up .* desktop-cell-1$' "$stub/events")" -eq 1 ] || fail "8c: the missing cell was not started: [$(cat "$stub/events")]"

# 8d. A database but no cell to compare with: nothing is started, also when the database can't be asked.
for bad in db-table.elsa=present db-table.elsa=fail db-table.elsa=other db-volume=fail cid.elsa-desktop-db=missing; do
  reset_stub
  printf 'missing' > "$stub/state/cid.desktop-cell-1"
  printf 'missing' > "$stub/state/cid.desktop-cell-2"
  printf '%s' "${bad#*=}" > "$stub/state/${bad%%=*}"
  run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
  grep -qE "has a database but no cells|could not be asked whether it has a database" <<<"$OUT" || fail "8d ($bad): did not stop with its reason: [$OUT]"
  [ ! -s "$stub/events" ] || fail "8d ($bad): cells were touched: [$(cat "$stub/events")]"
done

# An answer counts only if the command that gave it ended well.
for rc_db in 1 124; do
  reset_stub
  printf 'missing' > "$stub/state/cid.desktop-cell-1"
  printf 'missing' > "$stub/state/cid.desktop-cell-2"
  printf 'missing' > "$stub/state/db-table.elsa"
  printf '%s' "$rc_db" > "$stub/state/db-exit"
  run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
  [ ! -s "$stub/events" ] || fail "8d: an answer that ended with $rc_db was taken: [$(cat "$stub/events")]"
done
# The database that is asked is the one the cells use, also when its container was made with another default one.
reset_stub
printf 'missing' > "$stub/state/cid.desktop-cell-1"
printf 'missing' > "$stub/state/cid.desktop-cell-2"
printf 'postgres' > "$stub/state/postgres-db"
printf 'missing' > "$stub/state/db-table.postgres"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
[ ! -s "$stub/events" ] || fail "8d: another database than the cells' was asked: [$(cat "$stub/events")]"
printf 'present' > "$stub/state/db-table.postgres"
printf 'missing' > "$stub/state/db-table.elsa"
run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop

# 8e. The comparison is the normal deploy's own: without that script nothing is started.
mkdir -p "$stub/alone"; cp "$script" "$stub/alone/"
reset_stub
( script="$stub/alone/roll-cells.sh"; failures=0; run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop; [ "$failures" -eq 0 ] ) || fail "8e: rolled without apply-pool-pins.sh"
[ ! -s "$stub/events" ] || fail "8e: cells were touched: [$(cat "$stub/events")]"

# 9. Fresh installation (no containers yet): brings up every cell one by one with -t 60. The deploy has started the
#    databases by then, so there may be one already, still without the table of runs.
for new in db-volume= db-table.elsa=missing; do
  reset_stub
  printf 'missing' > "$stub/state/cid.desktop-cell-1"
  printf 'missing' > "$stub/state/cid.desktop-cell-2"
  printf '%s' "${new#*=}" > "$stub/state/${new%%=*}"
  run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop
  [ "$(normalize_wt_events < "$stub/events" | grep -c '^up d=1 no_deps=0 t=60 wait=1 wt=230\.\.240 ')" -eq 2 ] \
    || fail "fresh install ($new) did not bring up both cells: [$(cat "$stub/events")]"
done

# 10. Overall deadline (CELL_ROLL_BUDGET) clamps --wait-timeout.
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
normalize_wt_events < "$stub/events" | grep -q '^up d=1 no_deps=0 t=60 wait=1 wt=230\.\.240 desktop-cell-1$' \
  || fail "bad env timeouts were used: [$(cat "$stub/events")]"

reset_stub
run_roll 2 "$stub/docker-compose.cells.yml" -- 'desktop-cell-1;rm=desktop'
[ ! -s "$stub/events" ] || fail "called docker for invalid service name"

# 12b. Bounded calls: hanging docker inspect is cut short by timeout -k helper.
grep -q '^run_bounded()' "$script" || fail "roll-cells.sh missing run_bounded helper"
reset_stub
printf 'hang' > "$stub/state/inspect-fail.desktop-cell-1"
t_hang=$SECONDS
CELL_CMD_TIMEOUT=1 run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
hang_elapsed=$((SECONDS - t_hang))
[ "$hang_elapsed" -lt 5 ] || fail "hanging docker inspect took ${hang_elapsed}s (unbounded)"

# 13. Compose file omits stop_grace_period in this PR (with comment explaining why),
#     and gateway has no depends_on (so `up ... gateway` never pulls in cells).
if grep -qE '^[[:space:]]*stop_grace_period:' "$compose_repo"; then
  fail "$compose_repo must omit stop_grace_period in this PR so gateway deploys do not recreate all cells"
fi
grep -qi 'stop_grace_period' "$compose_repo" \
  || fail "$compose_repo missing comment explaining why stop_grace_period is omitted for now"

# 14. Deploy workflow wiring:
#     - preflight Compose version check right after bootstrap, BEFORE uploads/.env/tunnel
#     - uploads roll-cells.sh, runs after paused-runs.sh
#     - final --remove-orphans targets `gateway` WITHOUT `--no-deps` (never cells)
#     - job timeout >= 25m and documents why the later Elsa upgrade cannot use rolling order
bootstrap_end="$(grep -n '::endgroup::' "$wf" | head -n1 | cut -d: -f1 || true)"
preflight_line="$(grep -n 'docker compose version --short' "$wf" | head -n1 | cut -d: -f1 || true)"
upload_line="$(grep -n 'deploy/docker-compose\.cells\.yml' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$preflight_line" ]; then
  fail "$wf missing preflight docker compose version check"
elif [ -z "$bootstrap_end" ] || [ "$preflight_line" -le "$bootstrap_end" ]; then
  fail "$wf preflight compose check does not run after bootstrap"
elif [ -z "$upload_line" ] || [ "$preflight_line" -ge "$upload_line" ]; then
  fail "$wf preflight compose check runs after host files are modified"
fi
grep -qE '^ +deploy/hetzner/roll-cells\.sh "\$\{TARGET\}:(\$\{STAGE_DIR\}|/opt/tamma-brain/deploy)/roll-cells\.sh"$' "$wf" \
  || fail "$wf does not upload deploy/hetzner/roll-cells.sh"
paused_line="$(grep -nF 'bash paused-runs.sh docker-compose.cells.yml desktop saas </dev/null || true' "$wf" | cut -d: -f1 || true)"
roll_line="$(grep -n 'bash roll-cells\.sh docker-compose\.cells\.yml' "$wf" | head -n1 | cut -d: -f1 || true)"
orphan_line="$(grep -nE 'up (--pull never )?-d --remove-orphans --wait' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$roll_line" ]; then
  fail "$wf does not run roll-cells.sh"
elif [ -z "$paused_line" ] || [ "$paused_line" -ge "$roll_line" ]; then
  fail "$wf runs roll-cells.sh before paused-runs.sh"
elif [ -z "$orphan_line" ] || [ "$roll_line" -ge "$orphan_line" ]; then
  fail "$wf runs --remove-orphans before roll-cells.sh"
fi
grep -qE 'up (--pull never )?-d --remove-orphans --wait --wait-timeout [0-9]+ gateway(; then)?$' "$wf" \
  || fail "$wf final --remove-orphans must target gateway without --no-deps"
job_min="$(sed -nE 's/^    timeout-minutes: ([0-9]+)$/\1/p; s/^    timeout-minutes: \$\{\{.*\|\| ([0-9]+) \}\}$/\1/p' "$wf" | head -n1)"
[ -n "$job_min" ] && [ "$job_min" -ge 25 ] || fail "$wf job timeout-minutes ($job_min) too small for roll budget + post-checks"
grep -qi 'Elsa upgrade' "$wf" || fail "$wf missing comment about the later Elsa upgrade"
grep -qi 'Elsa upgrade' "$script_repo" || fail "$script_repo missing comment about the later Elsa upgrade"

# Deploy README notes.
grep -qi 'Start a stopped cell again' "$doc" || fail "$doc missing note that a stopped cell must be started again before the next deploy"
grep -qi 'waiting for health' "$doc" || fail "$doc missing note that the rollout budget limits waiting for health"
grep -qi 'locked at both' "$doc" || fail "$doc missing note that a run locked at both samples can be missed"

# 15. Real Docker Compose integration test (CI):
#     - Production-like DB services with healthchecks and cell `depends_on: condition: service_healthy`
#     - Starts with OLD full-project `docker compose up -d --wait`
#     - Verifies gateway-only deploy leaves all 4 cells AND both DBs untouched (same ID & StartedAt)
#     - Verifies single-pool move restarts only that pool, one cell after the other
#     - Verifies 13s slow-shutdown cell (> Docker's 10s default!) exits cleanly ("stopped cleanly")
#     - Verifies hung cell with `-t 3` is killed ("was killed") with event-measured stop time < 10s
#     - Verifies unhealthy first cell fails while leaving second cell and DB untouched
#     - Verifies interrupted-deploy recovery repairs unhealthy cell first
if [ "${1:-}" = "--docker" ]; then
  echo "--- real docker compose version: $(docker compose version --short)"
  proj="roll-cells-test-$$"
  dc_dir="$stub/dc"
  mkdir -p "$dc_dir"
  dc_file="$dc_dir/compose.yml"
  dc_env="$dc_dir/.env"
  stop_events_pid=""
  cleanup_dc() {
    [ -z "$stop_events_pid" ] || kill "$stop_events_pid" 2>/dev/null || true
    docker compose -p "$proj" -f "$dc_file" --env-file "$dc_env" down -v --remove-orphans >/dev/null 2>&1 || true
    [ ! -d "$dc_dir/cells" ] || dcells down -v >/dev/null 2>&1 || true
    rm -rf "$stub"
  }
  trap cleanup_dc EXIT

  write_compose() {
    local with_orphan="${1:-0}"
    # NOTE: Every shell variable inside `command` MUST be escaped as `$$` so
    # Docker Compose does not interpolate it at parse time!
    cat > "$dc_file" <<'YAML'
x-db: &db
  image: alpine:3.20
  healthcheck:
    test: ["CMD", "test", "-f", "/tmp/db-ready"]
    interval: 1s
    timeout: 1s
    retries: 20
    start_period: 1s
  command:
    - sh
    - -c
    - |
      trap 'exit 0' TERM
      touch /tmp/db-ready
      while true; do sleep 1 & wait $$!; done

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
      if [ "$$CELL_MODE" = "hang" ]; then
        trap '' TERM
      else
        trap 'sleep "$${CELL_STOP_DELAY:-1}"; exit 0' TERM
      fi
      if [ "$$CELL_MODE" != "unhealthy" ]; then
        touch /tmp/healthy
      fi
      while true; do sleep 1 & wait $$!; done

services:
  gateway:
    image: alpine:3.20
    environment:
      GW_TAG: ${GW_TAG:-v1}
    command: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1 & wait $$!; done"]
  elsa-desktop-db:
    <<: *db
    volumes: [elsa-desktop-pg:/data]
  elsa-saas-db:
    <<: *db
    volumes: [elsa-saas-pg:/data]
  desktop-cell-1:
    <<: *cell
    depends_on:
      elsa-desktop-db:
        condition: service_healthy
    environment:
      CELL_TAG: ${DESKTOP_TAG:-v1}
      CELL_POOL: desktop
      ConnectionStrings__DefaultConnection: Host=elsa-desktop-db;Database=elsa
      CELL_MODE: ${DESKTOP_C1_MODE:-clean}
      CELL_STOP_DELAY: ${DESKTOP_C1_DELAY:-1}
  desktop-cell-2:
    <<: *cell
    depends_on:
      elsa-desktop-db:
        condition: service_healthy
    environment:
      CELL_TAG: ${DESKTOP_TAG:-v1}
      CELL_POOL: desktop
      ConnectionStrings__DefaultConnection: Host=elsa-desktop-db;Database=elsa
      CELL_MODE: ${DESKTOP_C2_MODE:-clean}
      CELL_STOP_DELAY: ${DESKTOP_C2_DELAY:-1}
  saas-cell-1:
    <<: *cell
    depends_on:
      elsa-saas-db:
        condition: service_healthy
    environment:
      CELL_TAG: ${SAAS_TAG:-v1}
      CELL_POOL: saas
      ConnectionStrings__DefaultConnection: Host=elsa-saas-db;Database=elsa
      CELL_MODE: ${SAAS_C1_MODE:-clean}
      CELL_STOP_DELAY: ${SAAS_C1_DELAY:-1}
  saas-cell-2:
    <<: *cell
    depends_on:
      elsa-saas-db:
        condition: service_healthy
    environment:
      CELL_TAG: ${SAAS_TAG:-v1}
      CELL_POOL: saas
      ConnectionStrings__DefaultConnection: Host=elsa-saas-db;Database=elsa
      CELL_MODE: ${SAAS_C2_MODE:-clean}
      CELL_STOP_DELAY: ${SAAS_C2_DELAY:-1}
volumes:
  elsa-desktop-pg: {}
  elsa-saas-pg: {}
YAML
    if [ "$with_orphan" = "1" ]; then
      python3 - "$dc_file" <<'PY'
import sys
text = open(sys.argv[1]).read()
orphan = """  old-orphan:
    image: alpine:3.20
    command: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1 & wait $$!; done"]
"""
open(sys.argv[1], "w").write(text.replace("\nvolumes:\n", "\n" + orphan + "volumes:\n"))
PY
    fi
  }

  dc() { docker compose -p "$proj" -f "$dc_file" --env-file "$dc_env" "$@"; }
  cid_of() { dc ps -a -q "$1" | head -n1; }
  started_of() { docker inspect --format '{{.State.StartedAt}}' "$(cid_of "$1")"; }
  # Record container $1's events live: Docker keeps only its last 256 events, and with
  # a health probe every second they are gone before a roll ends.
  record_stop() {
    stop_events="$dc_dir/stop-events"
    docker events --since "$(( $(date +%s) - 1 ))" \
      --filter "type=container" --filter "container=$1" \
      --format '{{.TimeNano}} {{.Action}} {{index .Actor.Attributes "signal"}}' \
      </dev/null > "$stop_events" 2>&1 &
    stop_events_pid=$!
  }
  end_record_stop() {
    kill "$stop_events_pid" 2>/dev/null || true
    wait "$stop_events_pid" 2>/dev/null || true
    stop_events_pid=""
  }
  # Stop duration in ms of the recorded container, from SIGTERM (kill 15) to die.
  stop_duration_ms() {
    python3 -c '
import sys
term_ns = None
die_ns = None
for line in sys.stdin:
    parts = line.strip().split()
    if len(parts) < 2 or not parts[0].isdigit(): continue
    ts, act = int(parts[0]), parts[1]
    sig = parts[2] if len(parts) >= 3 else ""
    if act == "kill" and sig == "15" and term_ns is None:
        term_ns = ts
    elif act == "die":
        die_ns = ts
if term_ns is None or die_ns is None or die_ns < term_ns:
    print(-1)
else:
    print((die_ns - term_ns) // 1_000_000)
' < "$stop_events"
  }
  roll_real() {
    COMPOSE_PROJECT_NAME="$proj" CELL_WAIT_TIMEOUT=30 CELL_ROLL_BUDGET=180 \
      bash "$script" "$dc_file" -- \
      desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas
  }

  # Starting state created with the OLD full-project `docker compose up -d --wait`,
  # matching production before this PR.
  printf 'GW_TAG=v1\nDESKTOP_TAG=v1\nSAAS_TAG=v1\n' > "$dc_env"
  write_compose 1
  init_out="$(dc up -d --wait --wait-timeout 30 2>&1)"
  if grep -q 'variable is not set' <<<"$init_out"; then
    fail "real docker: compose interpolated an unset variable in test compose: $init_out"
  fi

  db_d_id="$(cid_of elsa-desktop-db)"; db_d_st="$(started_of elsa-desktop-db)"
  db_s_id="$(cid_of elsa-saas-db)";    db_s_st="$(started_of elsa-saas-db)"
  d1_id="$(cid_of desktop-cell-1)";    d1_st="$(started_of desktop-cell-1)"
  d2_id="$(cid_of desktop-cell-2)";    d2_st="$(started_of desktop-cell-2)"
  s1_id="$(cid_of saas-cell-1)";       s1_st="$(started_of saas-cell-1)"
  s2_id="$(cid_of saas-cell-2)";       s2_st="$(started_of saas-cell-2)"

  # A. First gateway deploy after old full-project `up` (gateway changes + orphan removed):
  #    ALL 4 cells AND BOTH DBs must keep exact container IDs and StartedAt!
  write_compose 0
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v1\n' > "$dc_env"
  dc up -d --wait --wait-timeout 30 elsa-desktop-db elsa-saas-db gateway >/dev/null
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: gateway-only deploy (from old full-project up)\n%s\n' "$OUT"
  if grep -q 'variable is not set' <<<"$OUT"; then fail "real docker: unset var warning in gateway deploy"; fi
  dc up -d --remove-orphans --wait --wait-timeout 30 gateway >/dev/null
  [ "$(cid_of elsa-desktop-db)" = "$db_d_id" ] && [ "$(started_of elsa-desktop-db)" = "$db_d_st" ] || fail "real docker: elsa-desktop-db changed"
  [ "$(cid_of elsa-saas-db)" = "$db_s_id" ]    && [ "$(started_of elsa-saas-db)" = "$db_s_st" ]    || fail "real docker: elsa-saas-db changed"
  [ "$(cid_of desktop-cell-1)" = "$d1_id" ]    && [ "$(started_of desktop-cell-1)" = "$d1_st" ]    || fail "real docker: desktop-cell-1 recreated on gateway deploy"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ]    && [ "$(started_of desktop-cell-2)" = "$d2_st" ]    || fail "real docker: desktop-cell-2 recreated on gateway deploy"
  [ "$(cid_of saas-cell-1)" = "$s1_id" ]       && [ "$(started_of saas-cell-1)" = "$s1_st" ]       || fail "real docker: saas-cell-1 recreated on gateway deploy"
  [ "$(cid_of saas-cell-2)" = "$s2_id" ]       && [ "$(started_of saas-cell-2)" = "$s2_st" ]       || fail "real docker: saas-cell-2 recreated on gateway deploy"
  if docker ps -a --format '{{.Names}}' | grep -q "${proj}-old-orphan"; then
    fail "real docker: orphan container was not removed"
  fi

  # B. SaaS-only move (also sets SAAS_C1_DELAY=13 for the next step):
  #    Desktop & DBs untouched; SaaS cells replaced one after the other and stopped cleanly.
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v2\nSAAS_C1_DELAY=13\n' > "$dc_env"
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: saas-only move\n%s\n' "$OUT"
  [ "$(cid_of desktop-cell-1)" = "$d1_id" ] && [ "$(started_of desktop-cell-1)" = "$d1_st" ] || fail "real docker: desktop-cell-1 changed on saas-only move"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ] && [ "$(started_of desktop-cell-2)" = "$d2_st" ] || fail "real docker: desktop-cell-2 changed on saas-only move"
  [ "$(cid_of elsa-saas-db)" = "$db_s_id" ] && [ "$(started_of elsa-saas-db)" = "$db_s_st" ] || fail "real docker: elsa-saas-db changed on saas-only move"
  s1_slow_id="$(cid_of saas-cell-1)"
  [ "$s1_slow_id" != "$s1_id" ] || fail "real docker: saas-cell-1 was not recreated"
  [ "$(cid_of saas-cell-2)" != "$s2_id" ] || fail "real docker: saas-cell-2 was not recreated"
  grep -q '^saas-cell-1: stopped cleanly$' <<<"$OUT" || fail "real docker: saas-cell-1 did not log stopped cleanly"
  grep -q '^saas-cell-2: stopped cleanly$' <<<"$OUT" || fail "real docker: saas-cell-2 did not log stopped cleanly"

  # C1. Slow clean stop (~13s, > Docker's 10s default!) with `-t 20`:
  #     proves `-t` actually overrides Docker's 10s default on the replaced container!
  record_stop "$s1_slow_id"
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v3\nSAAS_C1_MODE=hang\nSAAS_C1_DELAY=1\n' > "$dc_env"
  OUT="$(COMPOSE_PROJECT_NAME="$proj" CELL_STOP_TIMEOUT=20 CELL_WAIT_TIMEOUT=30 CELL_ROLL_BUDGET=180 \
    bash "$script" "$dc_file" -- \
    desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas 2>&1)"
  end_record_stop
  slow_ms="$(stop_duration_ms)"
  printf -- '--- real docker: 13s slow clean stop (event stop time: %sms)\n%s\n' "$slow_ms" "$OUT"
  grep -q '^saas-cell-1: stopped cleanly$' <<<"$OUT" \
    || fail "real docker: 13s clean-stop cell was killed instead of stopped cleanly: [$OUT]"
  [ "$slow_ms" -ge 12000 ] || fail "real docker: 13s cell stop duration was ${slow_ms}ms (expected >= 12000ms); recorded: $(tail -n 20 "$stop_events")"

  # C2. Hung cell (ignores SIGTERM) with `-t 3`:
  #     proves `-t 3` bounds that cell's own stop time (measured from its events: 2.5s..8s, < 10s default!).
  s1_hang_id="$(cid_of saas-cell-1)"
  record_stop "$s1_hang_id"
  printf 'GW_TAG=v2\nDESKTOP_TAG=v1\nSAAS_TAG=v4\nSAAS_C1_MODE=clean\nSAAS_C1_DELAY=1\n' > "$dc_env"
  OUT="$(COMPOSE_PROJECT_NAME="$proj" CELL_STOP_TIMEOUT=3 CELL_WAIT_TIMEOUT=30 CELL_ROLL_BUDGET=180 \
    bash "$script" "$dc_file" -- \
    desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas 2>&1)"
  end_record_stop
  hang_ms="$(stop_duration_ms)"
  printf -- '--- real docker: hung cell with -t 3 (event stop time: %sms)\n%s\n' "$hang_ms" "$OUT"
  grep -q '^::warning title=Elsa cell stop::saas-cell-1: was killed$' <<<"$OUT" \
    || fail "real docker: hung saas-cell-1 did not warn killed: [$OUT]"
  [ "$hang_ms" -ge 2500 ] && [ "$hang_ms" -le 8000 ] \
    || fail "real docker: hung cell stop duration was ${hang_ms}ms (expected 2500..8000ms for -t 3); recorded: $(tail -n 20 "$stop_events")"

  # D. First cell fails to become healthy: second cell and DB stay untouched!
  printf 'GW_TAG=v2\nDESKTOP_TAG=bad\nDESKTOP_C1_MODE=unhealthy\nSAAS_TAG=v4\n' > "$dc_env"
  bad_rc=0
  OUT="$(COMPOSE_PROJECT_NAME="$proj" CELL_STOP_TIMEOUT=3 CELL_WAIT_TIMEOUT=6 CELL_ROLL_BUDGET=60 \
    bash "$script" "$dc_file" -- \
    desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas 2>&1)" || bad_rc=$?
  printf -- '--- real docker: first cell unhealthy (exit %s)\n%s\n' "$bad_rc" "$OUT"
  [ "$bad_rc" -ne 0 ] || fail "real docker: unhealthy first cell did not fail"
  grep -q '^::error title=Elsa cell rollout::desktop-cell-1 did not become healthy' <<<"$OUT" \
    || fail "real docker: missing unhealthy error message"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ]    && [ "$(started_of desktop-cell-2)" = "$d2_st" ]    || fail "real docker: desktop-cell-2 was touched when desktop-cell-1 failed"
  [ "$(cid_of elsa-desktop-db)" = "$db_d_id" ] && [ "$(started_of elsa-desktop-db)" = "$db_d_st" ] || fail "real docker: elsa-desktop-db was touched when desktop-cell-1 failed"

  # E. Interrupted deploy recovery: desktop-cell-1 is unhealthy, desktop-cell-2 is healthy.
  #    Fixing Desktop repairs desktop-cell-1 FIRST, then rolls desktop-cell-2 cleanly.
  printf 'GW_TAG=v2\nDESKTOP_TAG=v2\nDESKTOP_C1_MODE=clean\nSAAS_TAG=v4\n' > "$dc_env"
  OUT="$(roll_real 2>&1)"
  printf -- '--- real docker: repair unhealthy cell-1 first\n%s\n' "$OUT"
  grep -q '^desktop-cell-2: stopped cleanly$' <<<"$OUT" \
    || fail "real docker: desktop-cell-2 did not roll cleanly after cell-1 repair: [$OUT]"
  [ "$(cid_of elsa-desktop-db)" = "$db_d_id" ] && [ "$(started_of elsa-desktop-db)" = "$db_d_st" ] \
    || fail "real docker: elsa-desktop-db changed during recovery"

  # F. A pool without cells is new only if its database answers that it has no table of runs. The question goes to the
  #    PostgreSQL of deploy/docker-compose.cells.yml itself, so the image, the labels and the volume are those of a
  #    deploy; only the project name and the values in .env are made up. No cell and no gateway is started.
  dcells() { docker compose -p "${proj}-cells" -f "$dc_dir/cells/docker-compose.cells.yml" "$@"; }
  db_sql() { dcells exec -T elsa-desktop-db psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa -c "$1" >/dev/null; }
  ask_image() {
    local want="$1" what="$2" rc=0 t0=$SECONDS
    OUT="$(COMPOSE_PROJECT="${proj}-cells" PIN_CMD_TIMEOUT=5 bash deploy/hetzner/apply-pool-pins.sh \
      --check-image desktop stub:none "desktop-cell-1=desktop desktop-cell-2=desktop" 2>&1)" || rc=$?
    echo "--- real database, $what: exit $rc after $((SECONDS - t0))s"
    [ "$rc" -eq "$want" ] || fail "real database, $what: exit $rc, want $want: [$OUT]"
    if [ "$want" -ne 0 ] && ! grep -q 'has a database but no cells' <<<"$OUT"; then fail "real database, $what: refused for another reason: [$OUT]"; fi
  }
  if [ "${2:-}" != "--no-database" ]; then
    mkdir "$dc_dir/cells"
    cp "$compose_repo" "$dc_dir/cells/"
    grep -oE '\$\{[A-Z0-9_]+:\?' "$compose_repo" | tr -d '${:?' | sort -u | sed 's/$/=made-up/' > "$dc_dir/cells/.env"
    dcells up -d --wait --wait-timeout 120 elsa-desktop-db >/dev/null
    db_cid="$(dcells ps -q elsa-desktop-db)"
    ask_image 0 "new and empty"
    # Still empty, but it takes the connection and does not answer. Then it does not run at all.
    docker kill -s STOP "$db_cid" >/dev/null
    ask_image 3 "empty, does not answer"
    docker kill -s CONT "$db_cid" >/dev/null
    dcells stop elsa-desktop-db >/dev/null 2>&1
    ask_image 3 "empty, stopped"
    # Once it runs again the answer is as before: only the missing answer was refused.
    dcells up -d --wait --wait-timeout 120 elsa-desktop-db >/dev/null
    ask_image 0 "empty, started again"
    db_sql 'CREATE SCHEMA "Elsa"; CREATE TABLE "Elsa"."WorkflowInstances" ("Id" text PRIMARY KEY);'
    ask_image 3 "table of runs without a row"
    # The rollout gets the same answer through its own way of asking, and starts nothing.
    rc=0; OUT="$(COMPOSE_PROJECT_NAME="${proj}-cells" bash "$script" "$dc_dir/cells/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop 2>&1)" || rc=$?
    if [ "$rc" -ne 1 ] || ! grep -q 'has a database but no cells' <<<"$OUT" || [ -n "$(dcells ps -aq desktop-cell-1 desktop-cell-2)" ]; then
      fail "real database: the rollout did not stop before the first cell (exit $rc): [$OUT]"
    fi
    db_sql "INSERT INTO \"Elsa\".\"WorkflowInstances\" VALUES ('run');"
    ask_image 3 "table of runs with a row"
    # The same volume behind a container whose default database is another, empty one: the cells' own one counts.
    python3 - "$dc_dir/cells/docker-compose.cells.yml" <<'PY'
import sys
text = open(sys.argv[1]).read()
assert "POSTGRES_DB: elsa\n" in text
open(sys.argv[1], "w").write(text.replace("POSTGRES_DB: elsa\n", "POSTGRES_DB: postgres\n"))
PY
    dcells up -d --wait --wait-timeout 120 elsa-desktop-db >/dev/null
    ask_image 3 "another default database"
  fi
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all roll-cells checks passed"
