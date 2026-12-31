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
# - runs only with the deploy's lock on FD 9, never for a pool with an unfinished move, and takes the pools from the
#   compose file
# - never starts a pool without cells
# - enforces one overall roll deadline (CELL_ROLL_BUDGET)
# - checks deploy/docker-compose.cells.yml, .github/workflows/deploy-hetzner.yml
#   (including preflight Compose check before modifying the host), and docs
#
#   test-roll-cells.sh [--docker]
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
# Only Linux says which locks an open file holds. Elsewhere fd_locks writes down what it would say.
fd_line='fd_info=/proc/self/fdinfo/9'
grep -qxF "$fd_line" "$script" || fail "$script does not read the locks of FD 9 from the kernel"
if [ ! -e /proc/self/fdinfo ]; then
  sed "s|^${fd_line}\$|fd_info='$stub/fdinfo'|" "$stub/deploy/roll-cells.sh" > "$stub/deploy/r" && mv "$stub/deploy/r" "$stub/deploy/roll-cells.sh"
fi
fd_locks() { printf 'pos:\t0\nflags:\t0100001\nmnt_id:\t29\n%s' "${1:+lock:	1: FLOCK  ADVISORY  $1 4242 00:19:1234 0 EOF
}" > "$stub/fdinfo"; }
cp deploy/hetzner/apply-pool-pins.sh "$stub/deploy/"
script_repo="$script" script="$stub/deploy/roll-cells.sh"
lock="$stub/upgrade-state/deploy.lock"
exec 9>"$lock"
flock -n 9
fd_locks WRITE

cat > "$stub/bin/sleep" <<'STUB'
#!/usr/bin/env bash
printf 'sleep %s\n' "$*" >> "$STUB_DIR/events"
if [ -f "$STUB_DIR/state/on-sleep" ]; then . "$STUB_DIR/state/on-sleep"; fi
STUB

# With roll_clock set to this file, the script's own clock moves with its stubbed sleeps (bash reads it first).
cat > "$stub/clock" <<'STUB'
sleep() { command sleep "$@"; SECONDS=$((SECONDS + $1)); }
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
#   compose -f <file> [--profile ...] config --format json
#   ps -aq --no-trunc --filter label=com.docker.compose.<project|service|oneoff>=...
#   compose -f <file> [--profile ...] up --pull never -d -t <sec> --wait --wait-timeout <sec> <svc>
#   image inspect --format {{.Id}} <ref>
#   inspect --format <fmt> <cid>
#   events --since ... --until ... --filter ... --format ...
#
# Per-service state files in $STUB_DIR/state/:
#   compose-ver         (default: "2.29.7"; "__FAIL__" => exit 1)
#   cid.<svc>           (current container id; empty/"missing" => none)
#   oneoff.<svc>        (id of a one-off container of this service, left over from a `compose run`)
#   config-fail         ("1" => compose config exits 1)
#   project             (the project the containers belong to; default: "tamma-cells")
#   status.<svc>        (default: "running healthy")
#   started.<svc>       (default: "2026-12-25T20:00:00Z")
#   image.<svc>         (image id of the container; default "sha256:stub", the id of every image)
#   ps-fail.<svc>       ("1" => ps exits 1)
#   inspect-fail.<svc>  ("daemon" => stderr daemon error + exit 1;
#                        "missing" => stderr "Error: No such object" + exit 1)
#   pool.<svc>          (CELL_POOL of the cell in the compose file; default: the pool in its name)
#   configured.<svc>    (image of the cell in the compose file; default "stub:<pool>")
#   up-change.<svc>     ("0" => unchanged [default], "1" => replace with new cid/start)
#   up-after.<svc>      (status after an `up` that exits 0; default "running healthy")
#   up-breaks.<svc>     ("ps" or "inspect" => Docker stops answering after `up`)
#   up-fail.<svc>       ("always", or count of failures before succeeding)
#   on-up.<svc>         (run at the end of an `up` that works: what happens meanwhile)
#   slow                (seconds each question to Docker takes)
#   fail-once.<svc>     (the next `ps` for it fails)
#   live-events.<cid>   (output of the event stream opened before `up`; default none)
#   curl.<svc>          (what the cell's own health question ends with; default 22, an error status)
#   on-exec.<svc>       (run before a command starts inside its container)
#   on-curl             (run before every such question)
#   ticks.<svc>         (the start of process 1 as /proc shows it; default: follows started.<svc>; "none" => unreadable)
#   restart-fail.<svc>  ("1" => docker restart exits 1)
#   on-restart          (run before a restart)
#   restart-slow        (seconds a restart takes)
#   restart-late        ("1" => a restart that exits 1 starts the container all the same)
#   on-db-inspect       (run before the answer about a database)
#   restart-heals       (`up` works after a restart)
#   on-sleep            (run by every stubbed sleep: what happens while the script waits)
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

if [ -f "$STUB_DIR/state/slow" ] && [[ " $* " =~ \ (inspect|ps)\  ]]; then /bin/sleep "$(cat "$STUB_DIR/state/slow")"; fi

if [ "${1:-}" = "ps" ]; then
  [[ "$*" == *"label=com.docker.compose.project=$(read_state project tamma-cells) "* ]] || exit 0
  svc="$*"; svc="${svc#*com.docker.compose.service=}"; svc="${svc%% *}"
  if [ -f "$STUB_DIR/state/fail-once.$svc" ]; then rm -f "$STUB_DIR/state/fail-once.$svc"; exit 1; fi
  if [ "$(read_state "ps-fail.$svc" "0")" = "1" ]; then
    echo "Cannot connect to the Docker daemon" >&2
    exit 1
  fi
  cid="$(read_state "cid.$svc" "cid-$svc-v1")"
  if [ "$cid" != "missing" ] && [ -n "$cid" ]; then printf '%s\n' "$cid"; fi
  if [[ "$*" != *"label=com.docker.compose.oneoff=False"* ]] && [ -f "$STUB_DIR/state/oneoff.$svc" ]; then cat "$STUB_DIR/state/oneoff.$svc"; fi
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
  if [[ "$svc" == *-db ]] && [ -f "$STUB_DIR/state/on-db-inspect" ]; then . "$STUB_DIR/state/on-db-inspect"; fi
  ifail="$(read_state "inspect-fail.$svc" "0")"
  if [ "$ifail" = "hang" ]; then
    exec /bin/sleep 6
  elif [ "$ifail" = "hang-long" ]; then
    exec /bin/sleep 40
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
    '{{.Image}}') echo "$svc" >> "$STUB_DIR/image-asked"; printf '%s\n' "$(read_state "image.$svc" "sha256:stub")" ;;
    *) printf '%s\n' "$st" ;;
  esac
  exit 0
fi

if [ "${1:-}" = "exec" ]; then
  svc="${2#cid-}"; svc="${svc%-v*}"
  if [ -f "$STUB_DIR/state/on-exec.$svc" ]; then . "$STUB_DIR/state/on-exec.$svc"; fi
  # Runs the command as it is, with the container's own cat and curl.
  shift 2
  export CELL="$svc" PATH="$STUB_DIR/inside:$PATH"
  exec "$@"
fi

if [ "${1:-}" = "restart" ]; then
  svc="${4#cid-}"; svc="${svc%-v*}"
  printf '%s\n' "$*" >> "$STUB_DIR/events"
  if [ -f "$STUB_DIR/state/on-restart" ]; then . "$STUB_DIR/state/on-restart"; fi
  if [ -f "$STUB_DIR/state/restart-slow" ]; then /bin/sleep "$(cat "$STUB_DIR/state/restart-slow")"; fi
  [ "$(read_state "restart-fail.$svc" "0")" = 0 ] || [ "$(read_state restart-late 0)" = 1 ] || exit 1
  printf 'running starting' > "$STUB_DIR/state/status.$svc"
  printf '2026-12-25T22:00:00Z' > "$STUB_DIR/state/started.$svc"
  if [ -f "$STUB_DIR/state/restart-heals" ]; then printf '0' > "$STUB_DIR/state/up-fail.$svc"; fi
  exit "$(read_state "restart-fail.$svc" "0")"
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
      printf '{"name":"%s","services":{' "${COMPOSE_PROJECT_NAME:-tamma-cells}"
      for p in desktop saas; do
        for n in 1 2; do
          printf '"%s-cell-%s":{"image":"%s","environment":{"CELL_POOL":"%s"}},' \
            "$p" "$n" "$(read_state "configured.$p-cell-$n" "stub:$p")" "$(read_state "pool.$p-cell-$n" "$p")"
        done
      done
      printf '"gateway":{}}}\n'
      ;;
    ps)
      svc=""
      for arg in "$@"; do svc="$arg"; done
      if [ -f "$STUB_DIR/state/fail-once.$svc" ]; then rm "$STUB_DIR/state/fail-once.$svc"; exit 1; fi
      if [ "$(read_state "ps-fail.$svc" "0")" = "1" ]; then
        echo "Cannot connect to the Docker daemon" >&2
        exit 1
      fi
      cid="$(read_state "cid.$svc" "cid-$svc-v1")"
      if [ "$cid" != "missing" ] && [ -n "$cid" ]; then
        printf '%s\n' "$cid"
      fi
      if [ -f "$STUB_DIR/state/oneoff.$svc" ]; then cat "$STUB_DIR/state/oneoff.$svc"; fi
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
      if [ -f "$STUB_DIR/state/on-up.$svc" ]; then . "$STUB_DIR/state/on-up.$svc"; fi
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
mkdir -p "$stub/inside"
cat > "$stub/inside/cat" <<'STUB'
#!/usr/bin/env bash
[ "$*" = /proc/1/stat ] || { echo "unexpected cat: $*" >&2; exit 2; }
ticks="$(/bin/cat "$STUB_DIR/state/ticks.$CELL" 2>/dev/null)" \
  || ticks="$( { /bin/cat "$STUB_DIR/state/started.$CELL" 2>/dev/null || echo 2026-12-25T20:00:00Z; } | tr -dc 0-9)"
[ "$ticks" != none ] || { echo "cat: /proc/1/stat: Permission denied" >&2; exit 1; }
# Only the start stays the same from one look to the next; the name of the process can hold spaces and brackets.
used="$(wc -l 2>/dev/null < "$STUB_DIR/asked" || echo 0)"
printf '1 (a cell) 1) S 0 1 1 0 -1 4194560 %d 0 0 0 %d 5 0 0 20 0 %d 0 %s 274877906 5000\n' "$((used + 100))" "$((used + 7))" "$((used + 30))" "$ticks"
STUB
cat > "$stub/inside/curl" <<'STUB'
#!/usr/bin/env bash
[ "${!#}" = http://localhost:8080/internal/brain/v1/health ] || { echo "unexpected curl: $*" >&2; exit 2; }
printf 'ask %s\n' "$CELL" >> "$STUB_DIR/asked"
if [ -f "$STUB_DIR/state/on-curl" ]; then . "$STUB_DIR/state/on-curl"; fi
/bin/cat "$STUB_DIR/state/curl.$CELL" >/dev/null 2>&1 || exit 22
exit "$(/bin/cat "$STUB_DIR/state/curl.$CELL")"
STUB
chmod +x "$stub/bin/docker" "$stub/bin/sleep" "$stub/inside/cat" "$stub/inside/curl"

reset_stub() {
  rm -rf "$stub/state" "$stub/events" "$stub/image-asked" "$stub/asked" "$stub/new-start"
  mkdir -p "$stub/state"
  : > "$stub/events"
  roll_clock=""
}

run_roll() {
  local want_rc="$1"; shift
  local status=0
  OUT="$(STUB_DIR="$stub" BASH_ENV="$roll_clock" PATH="$stub/bin:$PATH" bash "$script" "$@" 2>&1)" || status=$?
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
fd_locks ""
reset_stub; run_roll 1 "${roll_both[@]}" 9>"$lock"; no_lock "somebody else holds the lock"
# The other holder lets go while the rollout looks: a lock that it could take now is not the deploy's.
mkdir "$stub/handover"
cat > "$stub/handover/flock" <<'STUB'
#!/usr/bin/env bash
if [ -e "$STUB_DIR/state/asked" ]; then exit 0; fi
touch "$STUB_DIR/state/asked"
exit 1
STUB
chmod +x "$stub/handover/flock"
reset_stub; PATH="$stub/handover:$PATH" run_roll 1 "${roll_both[@]}" 9>"$lock"; no_lock "the lock comes free meanwhile"
exec 9>&-
reset_stub; run_roll 1 "${roll_both[@]}" 9>"$lock"; no_lock "FD 9 is the lock file, but nobody holds the lock"
exec 9>"$lock"
flock -s -n 9
fd_locks READ
reset_stub; run_roll 1 "${roll_both[@]}"; no_lock "FD 9 holds only a shared lock"
flock -n 9
fd_locks WRITE
# Where the kernel doesn't say it, nothing is taken for granted.
sed "s|^fd_info=.*|fd_info='$stub/none'|" "$script" > "$stub/deploy/no-info.sh"
reset_stub; script="$stub/deploy/no-info.sh" run_roll 1 "${roll_both[@]}"; no_lock "the kernel does not list the locks"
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
printf '1' > "$stub/state/config-fail"
run_roll 1 "${roll_both[@]}"
early "unreadable compose file" "Could not read"
# The other cells of the pool are those with its CELL_POOL, whatever their names are.
for id in sha256:other sha256:stub; do
  reset_stub
  printf 'desktop' > "$stub/state/pool.saas-cell-1"
  printf 'stub:desktop' > "$stub/state/configured.saas-cell-1"
  printf '%s' "$id" > "$stub/state/image.saas-cell-1"
  want=1 ups=0
  if [ "$id" = sha256:stub ]; then want=0 ups=1; fi
  run_roll "$want" "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop
  grep -qx 'saas-cell-1' "$stub/image-asked" || fail "0b ($id): the image of a cell of the pool with another name was not asked for: [$OUT]"
  [ "$(grep -c '^up ' "$stub/events")" -eq "$ups" ] || fail "0b ($id): want $ups cells rolled: [$(cat "$stub/events")]"
done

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
#     Checked on a replaced cell and a repair.
for after in "running starting" "running unhealthy" "exited none" "ps" "inspect"; do
  for start in replace repair; do
    reset_stub
    first=desktop-cell-1 second=desktop-cell-2
    case "$start" in
      replace) printf '1' > "$stub/state/up-change.$first" ;;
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

# 8d. A pool without cells is never started, and the message names the way that is there for it. Docker is asked
#     nothing about a database or a volume: the stub fails for that.
reset_stub
printf 'missing' > "$stub/state/cid.desktop-cell-1"
printf 'missing' > "$stub/state/cid.desktop-cell-2"
run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas
grep -q 'pool_upgrade_action=start_again, pool_upgrade_pool=desktop' <<<"$OUT" || fail "8d: did not name the way back: [$OUT]"
if grep -q 'unexpected docker command' <<<"$OUT"; then fail "8d: asked Docker for something else: [$OUT]"; fi
[ ! -s "$stub/events" ] || fail "8d: cells were touched: [$(cat "$stub/events")]"

# 8e. The comparison is the normal deploy's own: without that script nothing is started.
mkdir -p "$stub/alone"; cp "$script" "$stub/alone/"
reset_stub
( script="$stub/alone/roll-cells.sh"; failures=0; run_roll 1 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop; [ "$failures" -eq 0 ] ) || fail "8e: rolled without apply-pool-pins.sh"
[ ! -s "$stub/events" ] || fail "8e: cells were touched: [$(cat "$stub/events")]"

# 8f. All questions of the comparison together get the time the rollout has left, not a time of their own.
mkdir -p "$stub/timed"; cp "$script" "$stub/timed/"
# shellcheck disable=SC2016 # expanded by the stub
printf '#!/usr/bin/env bash\necho "${PIN_BUDGET:-none}" >> "$STUB_DIR/pin-budget"\nexec bash "$STUB_DIR/deploy/apply-pool-pins.sh" "$@"\n' > "$stub/timed/apply-pool-pins.sh"
reset_stub; rm -f "$stub/pin-budget"
( script="$stub/timed/roll-cells.sh"; failures=0; CELL_ROLL_BUDGET=170 run_roll 0 "$stub/docker-compose.cells.yml" -- desktop-cell-1=desktop desktop-cell-2=desktop; [ "$failures" -eq 0 ] ) || fail "8f: cells not rolled"
awk '!/^[0-9]+$/ || $1 < 1 || $1 > 170 { exit 1 } END { if (!NR) exit 1 }' "$stub/pin-budget" || fail "8f: time for the comparison: [$(cat "$stub/pin-budget" 2>&1)], want at most the 170s of the rollout"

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
grep -qF 'A pool without running cells.' "$doc" || fail "$doc does not say how a pool without running cells starts again"
grep -qF 'A brand-new pool is not possible with the normal deploy, by design.' "$doc" || fail "$doc does not say that the normal deploy never starts a new pool"
grep -qi 'so a deploy can repair a cell that is down' "$doc" || fail "$doc missing note on what a deploy does when a cell does not answer"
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
# A database that was replaced: its cells end some seconds later and start again. Nothing is
# rolled before that has happened.
settle_case() {
  reset_stub
  roll_clock="$stub/clock"
  printf '2026-12-25T21:00:00Z' > "$stub/state/started.elsa-desktop-db"
}
# Both cells end at the third look, and are healthy when `up` has waited for them.
settle_case
cat > "$stub/state/on-sleep" <<'ONSLEEP'
if [ "$(grep -c '^sleep 2$' "$STUB_DIR/events")" = 3 ]; then
  for c in desktop-cell-1 desktop-cell-2; do
    printf 'running starting' > "$STUB_DIR/state/status.$c"
    printf '2026-12-25T21:00:09Z' > "$STUB_DIR/state/started.$c"
  done
fi
ONSLEEP
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(grep -c '^sleep 2$' "$stub/events")" = 3 ] || fail "replaced database: waited $(grep -c '^sleep 2$' "$stub/events") times, want 3"
[ "$(grep -v '^sleep' "$stub/events" | awk '{print $1, $NF}')" = $'up desktop-cell-1\nup desktop-cell-2' ] \
  || fail "replaced database: wrong order: $(cat "$stub/events")"
grep -q '^::warning' <<<"$OUT" && fail "replaced database: a warning though both cells started again: $OUT"
# One of them is still the old one: that isn't enough.
settle_case
cat > "$stub/state/on-sleep" <<'ONSLEEP'
n="$(grep -c '^sleep 2$' "$STUB_DIR/events")"
[ "$n" != 1 ] || printf '2026-12-25T21:00:05Z' > "$STUB_DIR/state/started.desktop-cell-1"
[ "$n" != 5 ] || printf '2026-12-25T21:00:12Z' > "$STUB_DIR/state/started.desktop-cell-2"
ONSLEEP
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(grep -c '^sleep 2$' "$stub/events")" = 5 ] || fail "replaced database: did not wait for the second cell: $(cat "$stub/events")"
# Cells that go on without a new start: the wait ends, and the rollout goes on.
settle_case
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
looks="$(grep -c '^sleep ' "$stub/events")" # what the questions take counts, too
if [ "$looks" -gt 31 ] || [ "$looks" -lt 15 ]; then fail "replaced database: the wait does not end after a minute: $looks looks"; fi
[ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "replaced database: the rollout did not go on after the wait"
# After the wait the old rule still counts: no healthy neighbour, no rolling.
settle_case
printf 'always' > "$stub/state/up-fail.desktop-cell-1"
cat > "$stub/state/on-sleep" <<'ONSLEEP'
printf 'exited none' > "$STUB_DIR/state/status.desktop-cell-1"
ONSLEEP
CELL_WAIT_TIMEOUT=1 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q ' desktop-cell-2$' "$stub/events" && fail "replaced database: the healthy cell was touched though its neighbour did not start"
# No wait: the database is older than its cells, there is none, or it can't be read.
for state in "started.elsa-desktop-db 2026-12-25T19:00:00Z" "cid.elsa-desktop-db missing" "ps-fail.elsa-desktop-db 1" "inspect-fail.elsa-desktop-db daemon"; do
  reset_stub
  printf '%s' "${state#* }" > "$stub/state/${state%% *}"
  run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
  grep -q '^sleep' "$stub/events" && fail "no replaced database (${state}): waited"
  [ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "no replaced database (${state}): the cells were not looked after"
done
# The checks before the first cell come before the wait: without the lock, with a wrong pool or an unfinished move
# nobody waits.
settle_case; run_roll 1 "${roll_both[@]}" 9>&-; no_lock "replaced database, FD 9 is closed"
settle_case; run_roll 1 compose.yml -- desktop-cell-1=saas
[ ! -s "$stub/events" ] || fail "replaced database, wrong pool: did more than refuse: $(cat "$stub/events")"
settle_case; : > "$stub/upgrade-state/move-desktop.env"
run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
rm "$stub/upgrade-state/move-desktop.env"
[ ! -s "$stub/events" ] || fail "replaced database, unfinished move: did more than refuse: $(cat "$stub/events")"
# The images are compared after the wait and before the first cell is touched.
settle_case
cat > "$stub/state/on-sleep" <<'ONSLEEP'
for c in desktop-cell-1 desktop-cell-2; do printf '2026-12-25T21:00:09Z' > "$STUB_DIR/state/started.$c"; done
printf 'sha256:other' > "$STUB_DIR/state/image.desktop-cell-2"
ONSLEEP
run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q 'would get another image' <<<"$OUT" || fail "replaced database, another image after the wait: not refused for that: $OUT"
grep -q '^up ' "$stub/events" && fail "replaced database, another image after the wait: a cell was touched"
# A cell that runs on but never gets healthy: Docker starts nothing that hasn't ended, and `up`
# leaves an unchanged container alone. It gets one clean start, and its neighbour only goes on after that.
stuck_case() {
  reset_stub
  printf 'running unhealthy' > "$stub/state/status.desktop-cell-1"
  printf 'always' > "$stub/state/up-fail.desktop-cell-1"
  # A stubbed sleep takes no time; here it takes a little, so that the wait doesn't spin.
  printf '/bin/sleep 0.2\n' > "$stub/state/on-sleep"
}
steps() { sed 's/ d=.* / /' "$stub/events" | grep -E '^(up|restart)' | uniq; }
no_restart() { if grep -q '^restart ' "$stub/events"; then fail "$1: started again: $(steps)"; fi; }
desktop=(compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop)
stuck_case
printf '1' > "$stub/state/restart-heals"
CELL_STUCK_AFTER=2 run_roll 0 "${desktop[@]}"
[ "$(steps)" = $'up desktop-cell-1\nrestart -t 60 cid-desktop-cell-1-v1\nup desktop-cell-1\nup desktop-cell-2' ] \
  || fail "stuck cell: wrong steps: $(cat "$stub/events")"
[ "$(wc -l < "$stub/asked")" -ge 2 ] || fail "stuck cell: started again after one question"
grep -q '^::warning title=Elsa cell rollout::desktop-cell-1 runs but does not answer' <<<"$OUT" || fail "stuck cell: not named: $OUT"
# Both cells of the pool are stuck: one after the other gets its new start.
stuck_case
printf 'running unhealthy' > "$stub/state/status.desktop-cell-2"; printf 'always' > "$stub/state/up-fail.desktop-cell-2"
printf '1' > "$stub/state/restart-heals"
CELL_STUCK_AFTER=1 run_roll 0 "${desktop[@]}"
[ "$(steps | grep '^restart ')" = $'restart -t 60 cid-desktop-cell-1-v1\nrestart -t 60 cid-desktop-cell-2-v1' ] || fail "two stuck cells: wrong steps: $(steps)"
# Only once: still not healthy, then it stops with the error, and the healthy cell stays as it is.
stuck_case
CELL_STUCK_AFTER=1 run_roll 1 "${desktop[@]}"
[ "$(grep -c '^restart ' "$stub/events")" = 1 ] || fail "stuck cell: started again $(grep -c '^restart ' "$stub/events") times"
grep -q 'desktop-cell-2$' "$stub/events" && fail "stuck cell: the healthy cell was touched"
grep -q 'desktop-cell-1 did not become healthy' <<<"$OUT" || fail "stuck cell: no error: $OUT"
# The command fails. Without a new start nothing is known, so it stops and says so; with one it goes on.
stuck_case
printf '1' > "$stub/state/restart-fail.desktop-cell-1"
CELL_STUCK_AFTER=1 run_roll 1 "${desktop[@]}"
[ "$(steps)" = $'up desktop-cell-1\nrestart -t 60 cid-desktop-cell-1-v1' ] || fail "restart fails: wrong steps: $(steps)"
grep -q 'desktop-cell-1 was told to start again, but Docker does not show that it did' <<<"$OUT" || fail "restart fails: not said: $OUT"
stuck_case
printf '1' > "$stub/state/restart-fail.desktop-cell-1"; printf '1' > "$stub/state/restart-late"; printf '1' > "$stub/state/restart-heals"
CELL_STUCK_AFTER=1 run_roll 0 "${desktop[@]}"
[ "$(grep -c '^restart ' "$stub/events")" = 1 ] || fail "restart that came late: wrong steps: $(steps)"
# The question about the database is slow, and the cell recovers meanwhile: the answer from before it doesn't count.
stuck_case
printf 'running starting' > "$stub/state/status.desktop-cell-2"
cat > "$stub/state/on-db-inspect" <<'ONDB'
if [ -f "$STUB_DIR/asked" ] && [ "$(wc -l < "$STUB_DIR/asked")" -ge 2 ] && [ ! -f "$STUB_DIR/state/curl.desktop-cell-1" ]; then
  /bin/sleep 4
  printf '0' > "$STUB_DIR/state/curl.desktop-cell-1"
fi
ONDB
cat >> "$stub/state/on-sleep" <<'ONSLEEP'
[ "$(wc -l < "$STUB_DIR/asked")" -lt 6 ] || printf '0' > "$STUB_DIR/state/up-fail.desktop-cell-1"
ONSLEEP
CELL_STUCK_AFTER=4 run_roll 0 "${desktop[@]}"
no_restart "recovered during a slow question"
# Docker doesn't answer once in between: the time begins anew.
for gap in ps-fail inspect-fail; do
  stuck_case
  cat >> "$stub/state/on-sleep" <<ONSLEEP
n="\$(wc -l < "\$STUB_DIR/asked")"
[ "\$n" -lt 2 ] || printf '0' > "\$STUB_DIR/state/$gap.desktop-cell-1"
if [ "\$n" -eq 1 ] && [ ! -f "\$STUB_DIR/state/$gap.desktop-cell-1" ]; then
  [ $gap = ps-fail ] && printf 1 > "\$STUB_DIR/state/$gap.desktop-cell-1" || printf daemon > "\$STUB_DIR/state/$gap.desktop-cell-1"
  /bin/sleep 3
elif [ -f "\$STUB_DIR/state/$gap.desktop-cell-1" ]; then
  printf 0 > "\$STUB_DIR/state/$gap.desktop-cell-1"
  [ "\$n" -lt 2 ] || printf 0 > "\$STUB_DIR/state/up-fail.desktop-cell-1"
fi
ONSLEEP
  CELL_FLOWS_ON=desktop CELL_STUCK_AFTER=3 run_roll 0 "${desktop[@]}"
  no_restart "a gap ($gap)"
done
# The cell answers again and Docker still has its old word, while the neighbour is only starting: it
# is the only one that works, so it stays as it is until Docker has seen it.
stuck_case
printf '0' > "$stub/state/curl.desktop-cell-1"; printf 'running starting' > "$stub/state/status.desktop-cell-2"
cat >> "$stub/state/on-sleep" <<'ONSLEEP'
[ "$(wc -l < "$STUB_DIR/asked")" -lt 8 ] || printf '0' > "$STUB_DIR/state/up-fail.desktop-cell-1"
ONSLEEP
CELL_STUCK_AFTER=1 run_roll 0 "${desktop[@]}"
no_restart "a cell that answers"
[ "$(grep -c 'desktop-cell-1 answers; waiting for Docker' <<<"$OUT")" = 1 ] || fail "a cell that answers: not said once: $OUT"
# It still loads its flows (an error status) and answers in between: every good answer begins the wait anew.
stuck_case
cat > "$stub/state/on-curl" <<'ONCURL'
n="$(wc -l < "$STUB_DIR/asked")"
printf '%s' "$(( n % 2 ? 22 : 0 ))" > "$STUB_DIR/state/curl.desktop-cell-1"
[ "$n" -lt 12 ] || printf '0' > "$STUB_DIR/state/up-fail.desktop-cell-1"
ONCURL
CELL_STUCK_AFTER=3 run_roll 0 "${desktop[@]}"
no_restart "a cell that recovers"
# So does a start of its own.
stuck_case
cat >> "$stub/state/on-sleep" <<'ONSLEEP'
printf '2026-12-25T21:00:%02dZ' "$(wc -l < "$STUB_DIR/asked")" > "$STUB_DIR/state/started.desktop-cell-1"
ONSLEEP
CELL_STUCK_AFTER=3 CELL_WAIT_TIMEOUT=8 run_roll 1 "${desktop[@]}"
no_restart "a cell that starts by itself"
# And so does one that comes after Docker's word about it and before the question: the new process doesn't listen yet.
stuck_case
printf 'running starting' > "$stub/state/status.desktop-cell-2"
printf '/bin/sleep 3\n' > "$stub/state/on-sleep"
cat > "$stub/state/on-exec.desktop-cell-1" <<'ONEXEC'
if [ -f "$STUB_DIR/asked" ] && [ "$(wc -l < "$STUB_DIR/asked")" -eq 1 ]; then
  : > "$STUB_DIR/new-start"
  printf 'running starting' > "$STUB_DIR/state/status.desktop-cell-1"
  printf '2026-12-25T21:00:01Z' > "$STUB_DIR/state/started.desktop-cell-1"
  printf 7 > "$STUB_DIR/state/curl.desktop-cell-1"
  printf 0 > "$STUB_DIR/state/up-fail.desktop-cell-1"
fi
ONEXEC
CELL_FLOWS_ON=desktop CELL_STUCK_AFTER=2 run_roll 0 "${desktop[@]}"
[ -f "$stub/new-start" ] || fail "a start right before the question: never came"
no_restart "a start right before the question"
# Nothing is known for sure: its database isn't healthy, the question didn't work, or the start can't be read.
for state in "ticks.desktop-cell-1 none" "ticks.desktop-cell-1 soon" "status.elsa-desktop-db running starting" "cid.elsa-desktop-db missing" "curl.desktop-cell-1 1" "curl.desktop-cell-1 124" "curl.desktop-cell-1 126"; do
  stuck_case
  printf '%s' "${state#* }" > "$stub/state/${state%% *}"
  CELL_FLOWS_ON=desktop CELL_STUCK_AFTER=1 CELL_WAIT_TIMEOUT=4 run_roll 1 "${desktop[@]}"
  no_restart "not known for sure (${state})"
done
# Docker's own word about the start has to be a time, too, also when the start of the process can be read.
stuck_case
printf 'soon' > "$stub/state/started.desktop-cell-1"; printf '1320000' > "$stub/state/ticks.desktop-cell-1"
CELL_FLOWS_ON=desktop CELL_STUCK_AFTER=1 CELL_WAIT_TIMEOUT=4 run_roll 1 "${desktop[@]}"
no_restart "Docker's start time can't be read"
if grep -q 'starting it again once' <<<"$OUT"; then fail "Docker's start time can't be read: a new start was announced: $OUT"; fi
# A one-off container of the service isn't the cell: it changes nothing.
stuck_case
printf 'cid-desktop-cell-1-run\n' > "$stub/state/oneoff.desktop-cell-1"; printf '1' > "$stub/state/restart-heals"
CELL_STUCK_AFTER=1 run_roll 0 "${desktop[@]}"
[ "$(grep '^restart ' "$stub/events")" = 'restart -t 60 cid-desktop-cell-1-v1' ] || fail "a one-off container beside the cell: wrong steps: $(steps)"
# Two containers of one cell: which one counts is unknown, so nothing in the pool is touched.
reset_stub
printf 'cid-desktop-cell-2-v1\ncid-desktop-cell-2-v2\n' > "$stub/state/cid.desktop-cell-2"
run_roll 1 "${desktop[@]}"
grep -q '^::error title=Elsa cell rollout::desktop-cell-2 has more than one container in pool desktop; stopping before touching any cell' <<<"$OUT" || fail "two containers of one cell: not said: $OUT"
[ ! -s "$stub/events" ] || fail "two containers of one cell: a cell was touched: $(cat "$stub/events")"
# Without the project's name the containers can't be looked up.
reset_stub
printf '1' > "$stub/state/config-fail"
run_roll 1 "${desktop[@]}"
grep -q "Could not read the cells and their pools from the compose file; no cell was touched" <<<"$OUT" || fail "no project name: not said: $OUT"
[ ! -s "$stub/events" ] || fail "no project name: a cell was touched: $(cat "$stub/events")"
# Docker doesn't answer any more after a failed start: that says nothing about the cell's health.
stuck_case
roll_clock="$stub/clock"
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf daemon > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-curl"
CELL_FLOWS_ON=desktop CELL_WAIT_TIMEOUT=25 run_roll 1 "${desktop[@]}"
grep -q 'desktop-cell-1 could not be checked after its start' <<<"$OUT" || fail "no answer after a failed start: not said: $OUT"
if grep -q 'did not become healthy' <<<"$OUT"; then fail "no answer after a failed start: called unhealthy: $OUT"; fi
# The pauses between the tries stay within the cell's time.
stuck_case
roll_clock="$stub/clock"
printf '1' > "$stub/state/curl.desktop-cell-1"
CELL_FLOWS_ON=desktop CELL_WAIT_TIMEOUT=15 run_roll 1 "${desktop[@]}"
[ "$(sed -n 's/^sleep //p' "$stub/events" | awk '{ s += $1 } END { print s + 0 }')" -le 15 ] || fail "the pauses are longer than the cell's time: $(cat "$stub/events")"
# The stop and the start have to fit into the time that is left: the whole rollout's, and the cell's own.
stuck_case
CELL_STUCK_AFTER=1 CELL_ROLL_BUDGET=135 CELL_WAIT_TIMEOUT=5 run_roll 1 "${desktop[@]}"
no_restart "too little time for the rollout"
[ "$(grep -c 'too short to start it again' <<<"$OUT")" = 1 ] || fail "too little time: not said once: $OUT"
stuck_case
printf '/bin/sleep 3\n' > "$stub/state/on-curl"
CELL_STUCK_AFTER=1 CELL_WAIT_TIMEOUT=4 run_roll 1 "${desktop[@]}"
no_restart "the cell's time is over"
# A stop that takes too long is cut off.
stuck_case
printf '40' > "$stub/state/restart-slow"
slow_start=$SECONDS
CELL_STUCK_AFTER=1 CELL_STOP_TIMEOUT=1 CELL_START_RESERVE=3 CELL_ROLL_BUDGET=60 run_roll 1 "${desktop[@]}"
[ "$(grep -c '^restart ' "$stub/events")" = 1 ] && [ $((SECONDS - slow_start)) -lt 35 ] || fail "slow stop: not cut off after $((SECONDS - slow_start))s: $(steps)"
# Without a clean end, the looks for a new start stay within the time of the rollout, and it says if that is over: with
# pauses that are longer than what is left, and with a Docker that hangs (15 seconds are left then, one question may take 30).
over='desktop-cell-1 was told to start again, but the time of the rollout is over before Docker showed a new start; it is not known whether it started again.'
stuck_case
roll_clock="$stub/clock"
printf '1' > "$stub/state/restart-fail.desktop-cell-1"
CELL_STUCK_AFTER=1 CELL_STOP_TIMEOUT=1 CELL_START_RESERVE=1 CELL_WAIT_RETRY_SLEEP=20 CELL_ROLL_BUDGET=60 run_roll 1 "${desktop[@]}"
[ "$(grep -c '^restart ' "$stub/events")" = 1 ] || fail "looks after a failed restart: wrong steps: $(steps)"
[ "$(sed -n 's/^sleep //p' "$stub/events" | awk '{ s += $1 } END { print s }')" -le 60 ] || fail "looks after a failed restart: paused beyond the budget: $(cat "$stub/events")"
grep -qF "$over" <<<"$OUT" || fail "looks after a failed restart: not said that the time is over: $OUT"
stuck_case
roll_clock="$stub/clock"
printf '40' > "$stub/state/restart-slow"
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf hang-long > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-restart"
hang_start=$SECONDS
CELL_STUCK_AFTER=1 CELL_STOP_TIMEOUT=1 CELL_START_RESERVE=1 CELL_WAIT_RETRY_SLEEP=35 CELL_ROLL_BUDGET=63 run_roll 1 "${desktop[@]}"
[ $((SECONDS - hang_start)) -lt 38 ] || fail "looks after a failed restart: a question took longer than the time that was left: $((SECONDS - hang_start))s"
[ "$(grep -c '^restart ' "$stub/events")" = 1 ] || fail "a Docker that hangs after the restart: wrong steps: $(steps)"
grep -qF "$over" <<<"$OUT" || fail "a Docker that hangs after the restart: not said that the time is over: $OUT"
# The new start is there, but the time is over with that very answer: seen, and not checked.
stuck_case
{ cat "$stub/clock"; cat <<'LATE'
set -T
trap 'if [ "${FUNCNAME[0]:-}" = cell_state ] && [ "${FUNCNAME[1]:-}" = start_again ]; then SECONDS=$roll_deadline; fi' RETURN
LATE
} > "$stub/clock-late"
roll_clock="$stub/clock-late"
printf '1' > "$stub/state/restart-fail.desktop-cell-1"; printf '1' > "$stub/state/restart-late"
CELL_STUCK_AFTER=1 run_roll 1 "${desktop[@]}"
grep -qF 'desktop-cell-1 started again, but the time of the rollout is over before it could be checked' <<<"$OUT" || fail "a new start without time to check it: not said: $OUT"
if grep -qE 'did not become healthy|not known whether it started' <<<"$OUT"; then fail "a new start without time to check it: wrong reason: $OUT"; fi
# A start time that can't be read isn't a new start.
stuck_case
printf '1' > "$stub/state/restart-fail.desktop-cell-1"
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf soon > "$STUB_DIR/state/started.desktop-cell-1"\n' > "$stub/state/on-restart"
CELL_STUCK_AFTER=1 run_roll 1 "${desktop[@]}"
grep -q 'desktop-cell-1 was told to start again, but Docker does not show that it did' <<<"$OUT" || fail "an unreadable start after a failed restart: taken for a new one: $OUT"
# Not for a cell this rollout has just replaced, and not for one that is still starting.
reset_stub
printf 'always' > "$stub/state/up-fail.desktop-cell-1"; printf '1' > "$stub/state/up-change.desktop-cell-1"
run_roll 1 "${desktop[@]}"
no_restart "a cell that was just replaced"
reset_stub
printf 'running starting' > "$stub/state/status.desktop-cell-1"; printf 'always' > "$stub/state/up-fail.desktop-cell-1"
run_roll 1 "${desktop[@]}"
no_restart "a cell that is still starting"
# Both together, with the usual times: the database was replaced and a cell hangs in its old container. The wait for a new
# start ends after its minute, the cell gets its one start, and after that the whole time to get healthy.
stuck_case
roll_clock="$stub/clock"
printf '2026-12-25T21:00:00Z' > "$stub/state/started.elsa-desktop-db"
printf '2026-12-25T21:00:09Z' > "$stub/state/started.desktop-cell-2"
printf '1' > "$stub/state/restart-heals"
run_roll 0 "${desktop[@]}"
[ "$(steps)" = $'up desktop-cell-1\nrestart -t 60 cid-desktop-cell-1-v1\nup desktop-cell-1\nup desktop-cell-2' ] \
  || fail "stuck after a replaced database: wrong steps: $(cat "$stub/events")"
grep -q 'not every cell is known to have started again; going on' <<<"$OUT" || fail "stuck after a replaced database: no end of the wait: $OUT"
[ "$(awk '/^restart/ { on = 1 } on && /^up/' "$stub/events" | sed -nE '1s/.* wt=([0-9]+) .*/\1/p')" -ge 235 ] || fail "stuck after a replaced database: too little time after the start: $(cat "$stub/events")"
# Another pool's database says nothing about this pool.
settle_case
run_roll 0 compose.yml -- saas-cell-1=saas saas-cell-2=saas
grep -q '^sleep' "$stub/events" && fail "waited for the other pool's database"

# The start times count to the last digit; Docker leaves out zeros at the end. <database> <cells> <1: waits>
for times in "00.975Z 00Z 1" "00.5Z 00.49Z 1" "00.123456789Z 00.123456788Z 1" "00.1Z 00.09Z 1" \
             "00Z 00.000000001Z 0" "00.5Z 00.50Z 0" "00.49Z 00.5Z 0" "00.09Z 00.1Z 0" "00.123456788Z 00.123456789Z 0"; do
  read -r db_at cell_at waits <<<"$times"
  reset_stub
  printf '2026-12-25T21:00:%s' "$db_at" > "$stub/state/started.elsa-desktop-db"
  for c in desktop-cell-1 desktop-cell-2; do printf '2026-12-25T21:00:%s' "$cell_at" > "$stub/state/started.$c"; done
  # shellcheck disable=SC2016 # expanded by the stub
  printf 'for c in 1 2; do printf 2026-12-25T21:00:09Z > "$STUB_DIR/state/started.desktop-cell-$c"; done\n' > "$stub/state/on-sleep"
  run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
  [ "$(grep -c '^sleep' "$stub/events")" = "$waits" ] || fail "start times ($times): wrong wait: $(cat "$stub/events")"
done
# A question that fails once is asked again, for the database and for a cell.
for svc in elsa-desktop-db desktop-cell-1; do
  settle_case
  : > "$stub/state/fail-once.$svc"
  # shellcheck disable=SC2016 # expanded by the stub
  printf 'for c in 1 2; do printf 2026-12-25T21:00:09Z > "$STUB_DIR/state/started.desktop-cell-$c"; done\n' > "$stub/state/on-sleep"
  run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
  [ "$(grep -c '^sleep' "$stub/events")" = 1 ] || fail "$svc could not be read once: no wait: $(cat "$stub/events")"
done
# A start time that nobody can read: no wait.
settle_case
printf 'soon' > "$stub/state/started.desktop-cell-1"
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
if grep -q '^sleep' "$stub/events"; then fail "an unreadable start time: waited"; fi
# Cells that don't run are repaired at once.
for st in "exited none" "restarting unhealthy"; do
  settle_case
  for c in desktop-cell-1 desktop-cell-2; do printf '%s' "$st" > "$stub/state/status.$c"; done
  run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
  if grep -q '^sleep' "$stub/events"; then fail "cells that are $st: waited before the repair"; fi
  [ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "cells that are $st: not repaired"
done
# The wait leaves a cell its whole time to get healthy, also when Docker is slow. Here it has 20 seconds.
settle_case
printf '0.3' > "$stub/state/slow"
CELL_WAIT_TIMEOUT=100 CELL_ROLL_BUDGET=120 run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
wt_used="$(sed -n 's/^up .* wt=\([0-9]*\) desktop-cell-1$/\1/p' "$stub/events")"
[ "${wt_used:-0}" -ge 95 ] || fail "slow Docker: the wait left the first cell only ${wt_used:-0}s"
grep -q '^sleep' "$stub/events" || fail "slow Docker: no wait at all"
settle_case
CELL_WAIT_TIMEOUT=100 CELL_ROLL_BUDGET=100 run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
if grep -q '^sleep' "$stub/events"; then fail "no time to spare: waited"; fi
# The questions between the wait and the first cell, and those after its start, have their time set aside, too.
settle_case
printf '0.7' > "$stub/state/slow"
CELL_WAIT_TIMEOUT=100 CELL_ROLL_BUDGET=145 run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
wt_used="$(sed -n 's/^up .* wt=\([0-9]*\) desktop-cell-1$/\1/p' "$stub/events")"
[ "${wt_used:-0}" -ge 98 ] || fail "slow Docker: the first cell got only ${wt_used:-0}s of 100"
grep -q '^sleep' "$stub/events" || fail "slow Docker, 45 seconds to spare: no wait at all"
# One question gets no more than is left: a Docker that hangs costs 3 seconds here, not 20.
settle_case
printf 'hang-long' > "$stub/state/inspect-fail.elsa-desktop-db"
t_hang=$SECONDS
CELL_WAIT_TIMEOUT=100 CELL_ROLL_BUDGET=103 run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
[ $((SECONDS - t_hang)) -lt 15 ] || fail "a question took longer than the time that was left: $((SECONDS - t_hang))s"

# A cell that starts once more while the last one is rolled: the pool is looked at again before it counts as done.
again_case() {
  reset_stub
  roll_clock="$stub/clock"
  # shellcheck disable=SC2016 # expanded by the stub
  printf 'printf "running starting" > "$STUB_DIR/state/status.desktop-cell-1"\n' > "$stub/state/on-up.desktop-cell-2"
}
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'n="$(grep -c "^sleep" "$STUB_DIR/events")"; [ "$n" != 3 ] || printf "running healthy" > "$STUB_DIR/state/status.desktop-cell-1"\n' > "$stub/state/on-sleep"
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(grep -c '^sleep' "$stub/events")" = 3 ] || fail "second restart: did not wait until the cell was healthy: $(cat "$stub/events")"
[ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "second restart: a cell was touched again: $(cat "$stub/events")"
again_case
CELL_WAIT_TIMEOUT=20 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas
grep -q '^::error title=Elsa cell rollout::desktop-cell-1 did not become healthy' <<<"$OUT" || fail "second restart without an end: missing error: $OUT"
[ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "second restart without an end: another cell was touched: $(cat "$stub/events")"
again_case
CELL_ROLL_BUDGET=20 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
[ "$(grep -c '^sleep' "$stub/events")" -le 11 ] || fail "second restart: waited beyond the budget: $(cat "$stub/events")"
# The last look counts only within its time: not when a cell gets healthy at the very end of it, and not when Docker is slow.
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'n="$(grep -c "^sleep" "$STUB_DIR/events")"; [ "$n" != 2 ] || printf "running healthy" > "$STUB_DIR/state/status.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_WAIT_TIMEOUT=4 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
again_case
roll_clock=""
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf 4 > "$STUB_DIR/state/slow"\n' > "$stub/state/on-up.desktop-cell-2"
t_slow=$SECONDS
CELL_ROLL_BUDGET=12 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -qE 'it is not known whether (it is|its cells are) healthy' <<<"$OUT" || fail "a slow last look: not said that it isn't known: $OUT"
# The two questions before the clock starts and the ones after its end are the test's own margin.
[ $((SECONDS - t_slow)) -lt 25 ] || fail "a slow last look: went on for $((SECONDS - t_slow))s"
# A last question that the end of the time cuts off leaves the cell's health unknown; the answer before it is named as that.
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf hang > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_WAIT_TIMEOUT=6 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q 'it is not known whether it is healthy. desktop-cell-1 was last seen unhealthy' <<<"$OUT" || fail "the last question is cut off: not said: $OUT"
# But a Docker that says nothing for the rest of the time leaves the cell's health unknown.
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf daemon > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_WAIT_TIMEOUT=60 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q 'it is not known whether it is healthy' <<<"$OUT" || fail "no answer from Docker for most of the time: not said: $OUT"
# Every cell is healthy, but the time is over with that very answer.
reset_stub
{ cat "$stub/clock"; cat <<'LATE'
set -T
trap 'if [ "${FUNCNAME[0]:-}" = check_cell_healthy ] && [ "${FUNCNAME[1]:-}" = check_pool_again ]; then SECONDS=$until; fi' RETURN
LATE
} > "$stub/clock-late"
roll_clock="$stub/clock-late"
run_roll 1 compose.yml -- desktop-cell-1=desktop
grep -q 'it is not known whether it is healthy' <<<"$OUT" || fail "healthy only when the time is over: not said: $OUT"
# The same after a missing cell was started, and when Docker doesn't answer the last look once.
again_case
printf 'missing' > "$stub/state/cid.desktop-cell-1"
CELL_WAIT_TIMEOUT=20 run_roll 1 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop
grep -q 'desktop-cell-1: not healthy any more after the rollout of its pool' <<<"$OUT" || fail "a missing cell that was started: no last look: $OUT"
reset_stub
# shellcheck disable=SC2016 # expanded by the stub
printf ': > "$STUB_DIR/state/fail-once.desktop-cell-1"\n' > "$stub/state/on-up.desktop-cell-2"
run_roll 0 compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop

# The last look names the cell it is about. What Docker said about another cell, or before it stopped answering, is no
# answer about this one; and it never sends anyone back to a backup.
last_look() {
  if grep -q 'restore' <<<"$OUT"; then fail "last look ($1): names a restore: $OUT"; fi
  grep -q "$2" <<<"$OUT" || fail "last look ($1): not said: $2: $OUT"
  if [ -n "${3:-}" ] && grep -q "$3" <<<"$OUT"; then fail "last look ($1): wrong: $3: $OUT"; fi
}
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf "running healthy" > "$STUB_DIR/state/status.desktop-cell-1"; printf daemon > "$STUB_DIR/state/inspect-fail.desktop-cell-2"\n' > "$stub/state/on-sleep"
CELL_WAIT_TIMEOUT=20 run_roll 1 "${desktop[@]}"
last_look "one cell recovers, no answer about the other" 'over without an answer about desktop-cell-2; it is not known whether it is healthy' 'desktop-cell-1 did not\|desktop-cell-1 was last seen'
again_case
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf daemon > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_WAIT_TIMEOUT=20 run_roll 1 "${desktop[@]}"
last_look "no answer any more" 'over without an answer about desktop-cell-1; it is not known whether it is healthy. desktop-cell-1 was last seen unhealthy' 'did not become healthy'
again_case
CELL_WAIT_TIMEOUT=20 run_roll 1 "${desktop[@]}"
last_look "not healthy to the end" 'desktop-cell-1 did not become healthy' 'not known'
reset_stub
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf daemon > "$STUB_DIR/state/inspect-fail.desktop-cell-1"\n' > "$stub/state/on-up.desktop-cell-2"
roll_clock="$stub/clock"
CELL_WAIT_TIMEOUT=20 run_roll 1 "${desktop[@]}"
last_look "never an answer" 'desktop-cell-1: no answer from Docker about it after the rollout of its pool' 'not healthy any more\|last seen'
# "Not healthy" counts only within the time, too.
again_case
{ cat "$stub/clock"; cat <<'LATE'
set -T
trap 'if [ "${FUNCNAME[0]:-}" = check_cell_healthy ] && [ "${FUNCNAME[1]:-}" = check_pool_again ]; then SECONDS=$until; fi' RETURN
LATE
} > "$stub/clock-late"
roll_clock="$stub/clock-late"
run_roll 1 "${desktop[@]}"
last_look "not healthy, but only when the time is over" 'not known whether it is healthy' 'did not become healthy'

# Before a cell is started once more, Docker has to say that it has no second container. Two, or no answer, end it.
again_ups() { [ "$(grep -c '^up .* desktop-cell-1$' "$stub/events")" = "$2" ] || fail "before another start ($1): want $2 starts: $(cat "$stub/events")"; }
for how in "two|printf 'cid-desktop-cell-1-v1\\\\ncid-desktop-cell-1-v2' > \"\$STUB_DIR/state/cid.desktop-cell-1\"|desktop-cell-1 has more than one container" \
           "silent|printf 1 > \"\$STUB_DIR/state/ps-fail.desktop-cell-1\"|Could not query Docker for desktop-cell-1"; do
  rest="${how#*|}"
  # After a start that failed.
  reset_stub
  roll_clock="$stub/clock"
  printf '1' > "$stub/state/up-fail.desktop-cell-1"
  printf '%b\n' "${rest%|*}" > "$stub/state/on-sleep"
  CELL_FLOWS_ON=desktop run_roll 1 "${desktop[@]}"
  again_ups "${how%%|*}" 1
  grep -q "${rest##*|}; it was not started again" <<<"$OUT" || fail "before another start (${how%%|*}): not said: $OUT"
  [ "$(grep -c '^sleep' "$stub/events")" -le 2 ] || fail "before another start (${how%%|*}): went on asking: $(cat "$stub/events")"
  # After the one new start of a cell that doesn't answer.
  stuck_case
  roll_clock="$stub/clock"
  printf '1' > "$stub/state/restart-heals"
  printf '%b\n' "${rest%|*}" > "$stub/state/on-restart"
  CELL_STUCK_AFTER=20 run_roll 1 "${desktop[@]}"
  [ "$(steps | tail -n1)" = 'restart -t 60 cid-desktop-cell-1-v1' ] || fail "before another start, after a restart (${how%%|*}): started: $(steps)"
done
# One question without an answer is asked again, and a container that is gone can't get a second one beside it.
reset_stub
roll_clock="$stub/clock"
printf '1' > "$stub/state/up-fail.desktop-cell-1"
# shellcheck disable=SC2016 # expanded by the stub
printf '[ "$(grep -c "^sleep" "$STUB_DIR/events")" != 1 ] || : > "$STUB_DIR/state/fail-once.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_FLOWS_ON=desktop run_roll 0 "${desktop[@]}"
again_ups "no answer once" 2
[ "$(grep -c '^sleep' "$stub/events")" = 2 ] || fail "before another start: an answer that failed once was not asked for again: $(cat "$stub/events")"
reset_stub
roll_clock="$stub/clock"
printf '1' > "$stub/state/up-fail.desktop-cell-1"
# shellcheck disable=SC2016 # expanded by the stub
printf 'printf missing > "$STUB_DIR/state/cid.desktop-cell-1"\n' > "$stub/state/on-sleep"
CELL_FLOWS_ON=desktop run_roll 0 "${desktop[@]}"
again_ups "the container is gone" 2

# A command that failed isn't a cell that failed.
reset_stub
printf 'always' > "$stub/state/up-fail.desktop-cell-1"
run_roll 1 "${desktop[@]}"
grep -q "::Docker Compose's last command for desktop-cell-1 failed (exit code 1), but Docker shows the cell healthy; its rollout is not confirmed" <<<"$OUT" || fail "failed command, healthy cell: not said: $OUT"
if grep -q 'did not become healthy' <<<"$OUT"; then fail "failed command, healthy cell: called unhealthy: $OUT"; fi
if grep -q 'desktop-cell-2$' "$stub/events"; then fail "failed command, healthy cell: went on: $(cat "$stub/events")"; fi
reset_stub
printf 'running starting' > "$stub/state/status.desktop-cell-1"; printf 'always' > "$stub/state/up-fail.desktop-cell-1"
run_roll 1 "${desktop[@]}"
grep -q "::desktop-cell-1 did not become healthy (Docker Compose's last command failed, exit code 1)" <<<"$OUT" || fail "failed command, unhealthy cell: not said: $OUT"
reset_stub
printf 'running starting' > "$stub/state/up-after.desktop-cell-1"
run_roll 1 "${desktop[@]}"
grep -q '::desktop-cell-1 did not become healthy;' <<<"$OUT" || fail "unhealthy cell after a command that worked: not said: $OUT"
reset_stub
printf 'running starting' > "$stub/state/up-after.desktop-cell-1"
# shellcheck disable=SC2016 # expanded by the stub
printf '[ ! -s "$STUB_DIR/events" ] || printf "running healthy" > "$STUB_DIR/state/status.desktop-cell-1"\n' > "$stub/state/on-db-inspect"
run_roll 1 "${desktop[@]}"
grep -q '::desktop-cell-1 was not healthy when its start had ended, and is now; its rollout is not confirmed' <<<"$OUT" || fail "healthy only at the last question: not said: $OUT"

# The time, with a clock that moves by $read_takes for each question and by $up_takes for each `up` (0: all it may take).
{ cat "$stub/clock"; cat <<'SIM'
set -T
trap 'case "${FUNCNAME[0]:-} ${FUNCNAME[1]:-}" in
  "run_bounded roll_one_cell") SECONDS=$((SECONDS + (up_takes > 0 ? up_takes : wt))) ;;
  "pool_keeps_image main") SECONDS=$((SECONDS + (2 * ${#pool_cells[@]} + 1) * read_takes)) ;;
esac' RETURN
SIM
} > "$stub/clock-sim"
awk '/^  read_count=/ { print "  SECONDS=$((SECONDS + read_takes))"; n++ } { print } END { exit n != 1 }' "$script" > "$stub/deploy/sim.sh" \
  || fail "the time of the questions is not measured"
sim() { # <rc> <seconds for a question> <seconds for an up> <arguments>...
  local rc="$1"; export read_takes="$2" up_takes="$3"; shift 3
  roll_clock="$stub/clock-sim"
  script="$stub/deploy/sim.sh" run_roll "$rc" "$@"
}
# A cell that needs all of its time is still confirmed within the rollout's: the questions after it have theirs.
for takes in 1 3 9; do
  reset_stub; CELL_ROLL_BUDGET=300 CELL_WAIT_TIMEOUT=900 sim 0 "$takes" 0 compose.yml -- desktop-cell-1=desktop
done
# With the times of a normal deploy: 4 cells, and what is left when it doesn't fit.
all_four=(compose.yml -- desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
reset_stub; sim 0 9 60 "${all_four[@]}"
reset_stub; sim 1 9 150 "${all_four[@]}"
grep -q 'The time of the rollout was over before saas-cell-1 could be checked after its start; it is not known' <<<"$OUT" || fail "too slow for four cells: not said: $OUT"
[ "$(grep -c '^up ' "$stub/events")" = 3 ] || fail "too slow for four cells: wrong starts: $(cat "$stub/events")"
# A deploy that ends there leaves one cell unknown and the last one as it was. The next one brings all four to the same
# version by itself, whatever became of the unknown one, and starts none anew that has it already.
for found in "running healthy" "running unhealthy" "exited none"; do
  reset_stub
  for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do printf '1' > "$stub/state/up-change.$cell"; done
  sim 1 9 150 "${all_four[@]}"
  printf '%s' "$found" > "$stub/state/status.saas-cell-1"
  has="$(cat "$stub/state/cid."*)"
  [ "$has" = "cid-desktop-cell-1-v2cid-desktop-cell-2-v2cid-saas-cell-1-v2" ] || fail "a deploy that ran out of time: new cells: $has"
  # Compose leaves alone what has the new version.
  for cell in desktop-cell-1 desktop-cell-2 saas-cell-1; do printf '0' > "$stub/state/up-change.$cell"; done
  : > "$stub/events"
  sim 0 1 40 "${all_four[@]}"
  [ "$(sed -n 's/^up .* saas/saas/p' "$stub/events" | xargs)" = "saas-cell-1 saas-cell-2" ] || fail "the deploy after it ($found): wrong order: $(cat "$stub/events")"
  [ "$(grep -v '^[a-z0-9-]*: unchanged$' <<<"$OUT")" = "saas-cell-2: stopped cleanly" ] || fail "the deploy after it ($found): not only the last cell is new: $OUT"
  for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    [ "$(cat "$stub/state/cid.$cell" "$stub/state/status.$cell")" = "cid-$cell-v2running healthy" ] || fail "the deploy after it ($found): $cell is not healthy on the new version"
  done
done
# No start without the time for the questions after it, and none is asked for when the time is over.
reset_stub; CELL_ROLL_BUDGET=130 sim 1 9 60 "${desktop[@]}"
grep -q 'Overall rollout budget (130s) exhausted before desktop-cell-1; ' <<<"$OUT" || fail "no time for the questions after a start: not said: $OUT"
[ ! -s "$stub/events" ] || fail "no time for the questions after a start: started all the same: $(cat "$stub/events")"
reset_stub; CELL_ROLL_BUDGET=12 sim 1 9 60 "${desktop[@]}"
grep -q 'The time of the rollout is over without an answer about desktop-cell-2 in pool desktop; stopping before touching any cell' <<<"$OUT" || fail "the time is over during the survey: not said: $OUT"
[ ! -s "$stub/events" ] || fail "the time is over during the survey: a cell was touched: $(cat "$stub/events")"
# `up` went on beyond the time: nobody knows how the cell is, and Docker isn't blamed.
reset_stub; CELL_ROLL_BUDGET=100 sim 1 1 130 compose.yml -- desktop-cell-1=desktop
grep -q 'The time of the rollout was over before desktop-cell-1 could be checked after its start; it is not known whether it is healthy' <<<"$OUT" || fail "the time is over after a start: not said: $OUT"

# A date that the calendar doesn't have isn't a start time: no wait for it.
for at in 2027-00-10T00:00:00Z 2027-13-01T00:00:00Z 2027-01-00T00:00:00Z 2027-01-32T00:00:00Z 2027-02-29T00:00:00Z 2100-02-29T00:00:00Z \
          2027-04-31T00:00:00Z 2027-01-01T24:00:00Z 2027-01-01T00:60:00Z 2027-01-01T00:00:60Z 2028-02-29T23:59:59.5Z 2027-08-31T08:09:09Z; do
  reset_stub
  printf '%s' "$at" > "$stub/state/started.elsa-desktop-db"
  # shellcheck disable=SC2016 # expanded by the stub
  printf 'for c in 1 2; do printf 2101-01-01T00:00:00Z > "$STUB_DIR/state/started.desktop-cell-$c"; done\n' > "$stub/state/on-sleep"
  run_roll 0 "${desktop[@]}"
  case "$at" in 2028-*|2027-08-*) waits=1 ;; *) waits=0 ;; esac
  [ "$(grep -c '^sleep' "$stub/events")" = "$waits" ] || fail "start time $at: want $waits waits: $(cat "$stub/events")"
done

# One project's name for the roller and for its question to apply-pool-pins.sh, whichever of the two settings names it.
for setting in COMPOSE_PROJECT COMPOSE_PROJECT_NAME; do
  reset_stub
  printf 'other' > "$stub/state/project"
  export "$setting=other"
  run_roll 0 "${desktop[@]}"
  unset "$setting"
  [ "$(grep -c '^up ' "$stub/events")" = 2 ] || fail "project named by $setting: cells not rolled: $(cat "$stub/events")"
done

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

  # F. A cell that runs on without a good answer (its curl gets an error status): started again once, in its own
  #    container. The start of process 1 is read from the real /proc here, and stays the same between the looks.
  d1_id="$(cid_of desktop-cell-1)"; d1_st="$(started_of desktop-cell-1)"
  d2_id="$(cid_of desktop-cell-2)"; d2_st="$(started_of desktop-cell-2)"
  docker exec "$d1_id" sh -c 'printf "#!/bin/sh\nexit 22\n" > /usr/bin/curl; chmod +x /usr/bin/curl; rm /tmp/healthy'
  for _ in $(seq 1 90); do
    [ "$(docker inspect --format '{{.State.Health.Status}}' "$d1_id")" != unhealthy ] || break
    sleep 1
  done
  stuck_rc=0
  OUT="$(CELL_STOP_TIMEOUT=5 CELL_STUCK_AFTER=3 CELL_WAIT_RETRY_SLEEP=1 CELL_START_RESERVE=5 roll_real 2>&1)" || stuck_rc=$?
  printf -- '--- real docker: a cell without a good answer (exit %s)\n%s\n' "$stuck_rc" "$OUT"
  [ "$stuck_rc" -eq 0 ] || fail "real docker: the cell without a good answer did not get healthy"
  [ "$(grep -c 'desktop-cell-1 runs but does not answer; starting it again once' <<<"$OUT")" = 1 ] \
    || fail "real docker: the cell without a good answer was not started again once"
  [ "$(cid_of desktop-cell-1)" = "$d1_id" ] && [ "$(started_of desktop-cell-1)" != "$d1_st" ] \
    || fail "real docker: the cell without a good answer has no new start in its own container"
  [ "$(cid_of desktop-cell-2)" = "$d2_id" ] && [ "$(started_of desktop-cell-2)" = "$d2_st" ] \
    || fail "real docker: the healthy cell was touched"
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all roll-cells checks passed"
