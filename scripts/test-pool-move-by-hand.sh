#!/usr/bin/env bash
# The steps of the guide's section "If GitHub fails in the middle of a move", read out of the guide and run with
# stand-ins for Docker, the gateway, SSH and the move script. What starts the move script (invoke-pool-move.sh and
# run-pool-move-remote.sh) is the real one. The rehearsal (part "by_hand") runs the same steps on real cells, and
# test-upgrade-cell-pool.sh (O27) shows for the real move script what its stand-in does here: which action it refuses.
set -euo pipefail
cd "$(dirname "$0")/.."
repo="$PWD"
run_steps="$repo/tests/cell-upgrade/by_hand.py"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
t="$(mktemp -d)"
trap 'rm -rf "$t"' EXIT
mkdir "$t/bin"

# One stand-in for both: the gateway knows the hash of the .env it was last started with. Only the gateway is asked for.
cat > "$t/bin/docker" <<'STUB'
#!/usr/bin/env python3
import hashlib, json, os, re, sys
from pathlib import Path
box = Path(os.environ["HOME"]); args = sys.argv[1:]; me = Path(sys.argv[0]).name
world = json.loads((box / "world.json").read_text())
def save(): (box / "world.json").write_text(json.dumps(world))
def env(key):
    found = re.findall(rf"^{key}=(.*)$", (box / "deploy/.env").read_text(), flags=re.M)
    assert len(found) == 1, f"{key} is there {len(found)} times"
    return os.environ.get(key, found[0])  # as in Compose: a variable of the window counts more than .env
with open(box / "calls", "a") as f: f.write(me + " " + " ".join(args) + "\n")
if me == "docker" and {"DOCKER_HOST", "DOCKER_CONTEXT"} & set(os.environ): sys.exit("another Docker, which knows nothing of this")
if me == "curl":
    url = [x for x in args if x.startswith("http")][0]
    if url.endswith("/readyz"):
        print('{"status":"ready"}'); sys.exit(0)
    assert url == "http://127.0.0.1:8080/v1/admin/cells" and "POST" not in args, "the steps only read the list of cells"
    token = re.search(r"Bearer (\w+)", sys.stdin.read())[1]
    code = "200" if hashlib.sha256(token.encode()).hexdigest() == world["gateway_hash"] else "401"
    if world["no_list"] and "-w" not in args: sys.exit(22)
    if "-w" in args: sys.stdout.write(code)
    elif code == "200": print(json.dumps({"cells": [{"cell_id": k, "status": v} for k, v in world["gateway"].items()]}))
    sys.exit(22 if code != "200" and "-f" in args else 0)
if "up" in args:  # else it would read the lines that the person pastes next
    assert os.fstat(0).st_rdev == os.stat("/dev/null").st_rdev, "reads from the window"
    assert args[-1] == "gateway" and "--no-deps" in args and "never" in args, "only the gateway, on the image that is there"
    if world["gateway_fails"]: world["gateway_fails"] -= 1; save(); sys.exit(1)
    world["gateway_starts"] += 1
    if not world["gateway_stays"]: world["gateway_hash"] = env("TAMMA_BRAIN_ADMIN_TOKEN_SHA256")
    if env("TAMMA_BRAIN_REDIS_URL") != "redis://redis": world["gateway"] = {k: "active" for k in world["gateway"]}  # it knows of no closed pool
    save()
elif args[0] == "compose" and "ps" in args: print("gateway")
elif args[:2] == ["image", "inspect"]: print(world["images"][args[-1]])
elif args[0] == "inspect" and args[-1] == "gateway":
    print("TAMMA_BRAIN_ADMIN_TOKEN_SHA256=" + world["gateway_hash"] if ".Config.Env" in args[2] else world["gateway_image"])
else: sys.exit("not a command of these steps: " + " ".join(args))
STUB
cp "$t/bin/docker" "$t/bin/curl"
printf '#!/bin/sh\nexit 0\n' > "$t/bin/sleep"
# "Is the move script running?" is asked of this test's own list, not of the machine.
# shellcheck disable=SC2016
printf '#!/bin/sh\n[ -e "$BOX/script-runs" ]\n' > "$t/bin/pgrep"
# The server is this machine. A login needs the right key, the known hosts, the user and the port.
cat > "$t/bin/ssh" <<'STUB'
#!/usr/bin/env bash
echo "ssh $*" >> "$BOX/calls"
key="$(sed -n 's/.*-i \([^ ]*\) .*/\1/p' <<<"$*")"; hosts="$(sed -n 's/.*UserKnownHostsFile=\([^ ]*\) .*/\1/p' <<<"$*")"
[ "$(cat "$key")/$(cat "$hosts")" = "key/hosts" ] && [[ " $* " == *" -p 22 "*" BatchMode=yes "*" StrictHostKeyChecking=yes "*" person@server "* ]] || exit 255
exec bash -c "${!#}"
STUB
cat > "$t/bin/scp" <<'STUB'
#!/usr/bin/env bash
args=("$@"); to="${args[-1]}"
[[ "$to" == person@server:* ]] && cp "${args[-2]}" "${to#*:}"
STUB
# What the steps must not change when they stop.
cat > "$t/bin/snapshot" <<'STUB'
#!/usr/bin/env bash
cd "$BOX" && ls -A state deploy && cat world.json deploy/.env state/move-desktop.env state/admin-hash.before 2>&1
exit 0  # not every file is there in every case
STUB
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH"

old_id="sha256:$(printf 'a%.0s' {1..64})"; new_id="sha256:$(printf 'b%.0s' {1..64})"
old_hash="$(printf 'c%.0s' {1..64})"; third="$(printf 'd%.0s' {1..64})"
# A pool that was closed by a move and left there. Arguments: lines of the move file that are different.
new_box() {
  export BOX="$d/box" HOME="$d/box"  # HOME: what Docker's stand-in still knows if a step takes all other variables away
  export REMOTE_DEPLOY_DIR="$BOX/deploy" TAMMA_DEPLOY_DIR="$BOX/deploy" TAMMA_STATE_DIR="$BOX/state"
  rm -rf "$BOX"; mkdir -p "$BOX/deploy" "$BOX/state" "$BOX/checkout/deploy/hetzner"
  printf '%s\n' "TAMMA_BRAIN_IMAGE=brain:1" "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" "TAMMA_BRAIN_REDIS_URL=redis://redis" "OTHER=a b=c" > "$BOX/deploy/.env"
  : > "$BOX/deploy/docker-compose.cells.yml"; : > "$BOX/state/deploy.lock"
  : > "$BOX/state/elsa-desktop-1.pgdump.gz"
  printf '%s\n' "OP_ID=1" "MOVE_ID=move-1" "MOVE_ACTION=upgrade" "OLD_IMAGE=elsa:old" "OLD_IMAGE_ID=$old_id" "NEW_IMAGE=elsa:new" \
    "FLOW_CHANNEL=production" "FLOW_SEQ=6" "OLD_RESUME=''" "BACKUP_FILE=$BOX/state/elsa-desktop-1.pgdump.gz" "BACKUP_SHA256=abc" \
    "PHASE=''" "DB_STATE=''" "CLOSED_AT=123" "CELLS_STARTED=no" 'STUDIO_STOPPED=cloudflared-studio-desktop\,studio-desktop' \
    "DB_VOLUME=vol-desktop/7412345678901234567" "STOP_GIVEN=yes" > "$BOX/state/move-desktop.env"
  local line
  for line in "$@"; do move_line "$line"; done
  cat > "$BOX/world.json" <<JSON
{"gateway_hash": "$old_hash", "gateway_image": "$old_id", "gateway_starts": 0, "gateway_fails": 0, "gateway_stays": 0, "no_list": 0, "images": {"brain:1": "$old_id"},
 "gateway": {"desktop-cell-1": "offline", "desktop-cell-2": "offline", "saas-cell-1": "active", "saas-cell-2": "active"}}
JSON
  cp deploy/hetzner/{invoke-pool-move,run-pool-move-remote,paused-runs,stuck-runs,unexpected-runs}.sh "$BOX/checkout/deploy/hetzner/"
  cp deploy/docker-compose.cells.yml "$BOX/checkout/deploy/"
  cat > "$BOX/checkout/deploy/hetzner/upgrade-cell-pool.sh" <<'STUB'
#!/usr/bin/env bash
# Stand-in of the move script, of a version that knows STOP_GIVEN. It says what it was asked for, and refuses as the real one does.
token="$(cat)"; file="$STATE_DIR/move-${!#}.env"
no() { echo "Move failed ($1): $2" >&2; exit 1; }
echo "$1 ${!#} id=$RESTORE_MOVE_ID attempt=$RUN_ATTEMPT unclean=$ACCEPT_UNCLEAN_STOP tag=$TARGET_IMAGE pull=$PULL_TARGET" >> "$BOX/moves"
exec 9>>"$STATE_DIR/deploy.lock"; flock -n 9 || no deploy_lock "a deploy, a backup or a move holds the lock"
[ "$(printf %s "$token" | openssl dgst -sha256 | sed 's/.* //')" = "$(sed -n 's/^TAMMA_BRAIN_ADMIN_TOKEN_SHA256=//p' .env)" ] || no admin_token "the token is not the one of .env"
if [ -f "$file" ]; then . "$file"
elif [ "$1" = restore ]; then no restore_no_unfinished_move "nothing to go back from"
# Without an unfinished move, start_again starts a pool whose last move has a record.
elif [ ! -f "$STATE_DIR/done-${!#}.env" ]; then no start_again_no_record "no record"
else PHASE='' DB_STATE='' CELLS_STARTED=no; fi
case "$1/$PHASE/$DB_STATE/$CELLS_STARTED" in
  start_again///no) ;;
  start_again/*) no other_action "this move may have changed the database already" ;;
  restore/reopening/* | restore/fix_forward/*) no reopening_locked "already started reopening" ;;
  restore/*) [ "$RESTORE_MOVE_ID" = "$MOVE_ID" ] || no restore_move_id_mismatch "another move"; [ -n "$BACKUP_FILE" ] || no restore_no_backup "no backup" ;;
esac
if [ -e "$BOX/unclean" ] && [ "$ACCEPT_UNCLEAN_STOP" != 1 ]; then no unclean_stop "a cell did not stop cleanly"; fi
python3 -c 'import json,sys; p,pool=sys.argv[1:]; w=json.load(open(p)); w["gateway"].update({pool+"-cell-1":"active",pool+"-cell-2":"active"}); json.dump(w,open(p,"w"))' "$BOX/world.json" "${!#}"
rm -f "$file"
echo "POOL_MOVE_DONE action=$1 pool=${!#} tag=old"
STUB
  echo key > "$BOX/key"; echo hosts > "$BOX/hosts"
  commit first
}
commit() { ( cd "$BOX/checkout"; git init -q .; git add -A; git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false commit -q --allow-empty -m "$1" ); }
move_line() { { grep -v "^${1%%=*}=" "$BOX/state/move-desktop.env"; echo "$1"; } > "$BOX/m"; mv "$BOX/m" "$BOX/state/move-desktop.env"; }
set_world() { python3 -c 'import json,sys; p=sys.argv[1]; w=json.load(open(p)); exec(sys.argv[2]); json.dump(w,open(p,"w"))' "$BOX/world.json" "$1"; }
steps() {
  python3 "$run_steps" --set pool=desktop --set "gateway address=http://127.0.0.1:8080" --set "key file=$BOX/key" \
    --set "known hosts file=$BOX/hosts" --set "user and server=person@server" --set port=22 --token-file "$BOX/token" \
    --replace "/opt/tamma-brain/deploy=$BOX/deploy" --replace "/opt/tamma-brain/upgrade-state=$BOX/state" \
    --computer-dir "$BOX/checkout" "$@"
}
want() { if ! "${@:2}" > "$d/out" 2>&1; then fail "$1"; cat "$d/out"; fi; }
all=(server:1 server:2 computer:3 server:4 computer:5 server:6 computer:7)
# The last of these steps must say STOP with this text, and change nothing: stops <what> <text> [options] <steps>
stops() {
  want "$1" steps "${@:3}" --also-before "${!#}=snapshot > '$BOX/before'" --stops-at "$2"
  snapshot > "$BOX/after"
  if ! cmp -s "$BOX/before" "$BOX/after"; then fail "$1: something was changed"; diff "$BOX/before" "$BOX/after" || true; fi
}
usual_token() { # and the emergency token is nowhere
  local key_dir
  if grep -rqF -f "$BOX/token" --exclude=token "$BOX"; then fail "$1: the token is in a file or a command line"; fi
  if ! grep -qx "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" "$BOX/deploy/.env" || [ -e "$BOX/state/admin-hash.before" ]; then fail "$1: the old hash is not back"; fi
  key_dir="$(sed -n 's/^ssh .*-i \(.*\)\/id .*mkdir -p.*/\1/p' "$BOX/calls" | tail -n 1)"
  if [ -n "$key_dir" ] && [ -e "$key_dir" ]; then fail "$1: the folder for the key's name is still there"; fi
  want "$1: the gateway takes the old hash" grep -q "\"gateway_hash\": \"$old_hash\"" "$BOX/world.json"
  grep -qx "OTHER=a b=c" "$BOX/deploy/.env" || fail "$1: another line of .env is gone"
}
pool_open() { if ! grep -qF '"desktop-cell-1": "active", "desktop-cell-2": "active"' "$BOX/world.json" || [ -e "$BOX/state/move-desktop.env" ]; then fail "$1: the pool is not open"; fi; }
asked_for() { [ "$(cat "$BOX/moves" 2>/dev/null)" = "$2" ] || fail "$1: the move script was asked for: $(cat "$BOX/moves" 2>/dev/null)"; }

ways() {
want "the guide's steps can be read" python3 "$run_steps" --list
[ "$(tr '\n' ' ' < "$d/out")" = "$(printf '%s ' "${all[@]#*:}")" ] || fail "not every step of the guide is run here"
local line act
while read -r act line; do
  # shellcheck disable=SC2086 # several lines of the move file
  new_box $line; want "$act, $line" steps "${all[@]}"; usual_token "$act, $line"; pool_open "$act, $line"
  case "$act" in start_again) asked_for "$line" "start_again desktop id= attempt=1 unclean=0 tag= pull=1" ;; *) asked_for "$line" "restore desktop id=move-1 attempt=1 unclean=0 tag= pull=1" ;; esac
done <<'CASES'
start_again CELLS_STARTED=no
start_again BACKUP_FILE='' BACKUP_SHA256=''
start_again MOVE_ACTION=restore
start_again MOVE_ACTION=reset_empty
start_again MOVE_ACTION=start_again
restore CELLS_STARTED=yes
restore MOVE_ACTION=restore CELLS_STARTED=yes
restore MOVE_ACTION=restore DB_STATE=restore
restore MOVE_ACTION=reset_empty DB_STATE=reset_empty
restore MOVE_ACTION=restore PHASE=db_done CELLS_STARTED=yes
CASES
new_box; set_world "w['gateway']['desktop-cell-2']='active'"; want "start_again with one open cell" steps "${all[@]}"; pool_open "one open cell"
new_box CELLS_STARTED=yes; : > "$BOX/unclean"
want "a cell did not stop cleanly: stops" steps --shows "(unclean_stop)" --stops-at "may still be closed" "${all[@]:0:5}"
want "a cell did not stop cleanly: accepted" steps --first-may-stop --replace "0   # 1 only after=1   # 1 only after" server:1 server:6 "${all[@]}"
usual_token "unclean"; pool_open "unclean"
asked_for "unclean" "$(for w in 0 1; do echo "restore desktop id=move-1 attempt=1 unclean=$w tag= pull=1"; done)"
# What the guide says: every STOP names the next thing to do, and the times are the script's.
want "every STOP says what to do next" python3 - "$run_steps" <<'PY'
import importlib.util, re, sys
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("by_hand", sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
found = [(n, x) for n, b in m.read_steps().items() for x in re.findall(r'"STOP: ([^"]*)"', b)]
bad = [f"step {n}: {x}" for n, x in found if not re.search(r"[;.] .*\b(paste|do steps?|close|wait|log in)\b", x, re.I)]
print("\n".join(bad)); sys.exit(bool(bad) or len(found) < 20)
PY
longest="$(sed -n 's/.*RUN_DEADLINE_SECONDS + FINAL_REPORT_BUDGET = \([0-9]*\)s.*/\1/p' deploy/hetzner/upgrade-cell-pool.sh)"
grep -q "It can go on for up to $(( (longest + 59) / 60 )) minutes" docs/HETZNER-DEPLOYMENT.md || fail "the guide does not name the $(( (longest + 59) / 60 )) minutes that a move can take"
}

states() {
local line
while IFS='|' read -r text line; do
  # shellcheck disable=SC2086 # several lines of the move file
  new_box $line
  stops "$line: step 2 stops" "$text" server:1 server:2
  stops "$line: step 4 all the same" "$text" --set "check sum=$old_hash" server:1 server:4
done <<'CASES'
only the way forward|PHASE=reopening CELLS_STARTED=yes
only the way forward|PHASE=reopening
only the way forward|PHASE=fix_forward CELLS_STARTED=yes
not a state|PHASE=db_done MOVE_ACTION=reset_empty CELLS_STARTED=yes
not a state|PHASE=other
not a state|CELLS_STARTED=''
can't be read|NEW_IMAGE=$(touch
no backup|CELLS_STARTED=yes BACKUP_FILE=''
which volume|DB_VOLUME=''
which volume|CELLS_STARTED=yes DB_VOLUME=vol-desktop
flow list|FLOW_SEQ=''
flow list|FLOW_CHANNEL=''
flow list|CELLS_STARTED=yes FLOW_SEQ=''
CASES
new_box; head -c 60 "$BOX/state/move-desktop.env" > "$BOX/m"; mv "$BOX/m" "$BOX/state/move-desktop.env"
stops "half a move file" "can't be read" server:1 server:2
new_box; : > "$BOX/script-runs"; stops "the script runs" "still runs" server:1
new_box; mv "$BOX/deploy/.env" "$BOX/m"; stops "another folder or user" "deploy user" server:1
new_box; ( exec 8>"$BOX/state/deploy.lock"; flock -n 8; stops "lock held" "still runs" server:1; exit "$failures" ) || failures=$((failures + 1))
new_box; stops "not a pool" "desktop or saas" --set pool=nothing server:1
new_box; sed "s/^TAMMA_BRAIN_REDIS_URL=.*/TAMMA_BRAIN_REDIS_URL=/" "$BOX/deploy/.env" > "$BOX/m"; mv "$BOX/m" "$BOX/deploy/.env"
stops "no Redis" "forget" "${all[@]:0:4}"
new_box; set_world "w['images']['brain:1']='$new_id'"; stops "another gateway image" "another image" "${all[@]:0:4}"
new_box; set_world "w['images']={}; w['gateway_image']=''"; stops "neither image can be read" "another image" "${all[@]:0:4}"
for line in DOCKER_HOST=tcp://127.0.0.1:1 DOCKER_CONTEXT=other; do
  new_box; want "$line in the window" steps --also-before "server:1=export $line" "${all[@]}"; usual_token "$line in the window"; pool_open "$line in the window"
done
}

# The usual token can't be lost, and the emergency token doesn't stay by accident.
tokens() {
  local how
  for how in half two empty alone; do
    new_box
    case "$how" in
      half) printf 'TAMMA_BRAIN_ADMIN_TOKEN_SHA256=ccccc' ;;
      two) printf 'TAMMA_BRAIN_ADMIN_TOKEN_SHA256=%s\n' "$old_hash" "$old_hash" ;;
      empty) : ;;
      alone) echo "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" ;;
    esac > "$BOX/kept"
    stops "a kept line that is $how, step 4" "do step 6" --also-before "server:4=cp '$BOX/kept' '$BOX/state/admin-hash.before'" "${all[@]:0:4}"
    stops "a kept line that is $how, step 6" "not whole" --first-may-stop server:1 server:6
  done
  for how in two none short; do
    new_box
    case "$how" in
      two) echo "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" >> "$BOX/deploy/.env" ;;
      *) grep -v '^TAMMA_BRAIN_ADMIN' "$BOX/deploy/.env" > "$BOX/m"; mv "$BOX/m" "$BOX/deploy/.env"; if [ "$how" = short ]; then echo "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=cc" >> "$BOX/deploy/.env"; fi ;;
    esac
    stops "$how whole line in .env" "nothing was changed" "${all[@]:0:4}"
  done
  # A second line without a value would be the one that counts.
  new_box; echo "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=" >> "$BOX/deploy/.env"; stops "a second, empty line, step 4" "one whole line" "${all[@]:0:4}"
  new_box; stops "a second, empty line, step 6" "one whole line" --also-before "server:6=echo TAMMA_BRAIN_ADMIN_TOKEN_SHA256= >> .env" "${all[@]:0:5}" server:6
  # A new window leads to the token first, whatever became of the move in between.
  for how in PHASE=reopening CELLS_STARTED=yes gone; do
    new_box; want "up to step 4" steps "${all[@]:0:4}"
    if [ "$how" = gone ]; then rm "$BOX/state/move-desktop.env"; else move_line "$how"; fi
    stops "a new window, $how: the token first" "do step 6" server:1
    want "a new window, $how: the token back" steps --first-may-stop server:1 server:6; usual_token "a new window, $how"
  done
  # Only .env counts for the gateway, not what the window has.
  new_box; want "variables of the window" steps --also-before "server:1=export TAMMA_BRAIN_REDIS_URL= TAMMA_BRAIN_IMAGE=brain:2 TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$third" "${all[@]:0:4}"
  grep -qF '"desktop-cell-1": "offline", "desktop-cell-2": "offline"' "$BOX/world.json" || fail "variables of the window: the gateway has forgotten that the pool is closed"
  want "variables of the window, step 6" steps --first-may-stop --also-before "server:1=export TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$third" server:1 server:6; usual_token "variables of the window"
  # The kept line stays until the gateway runs with the usual one.
  new_box; want "up to step 4" steps "${all[@]:0:4}"; set_world "w['gateway_stays']=1"
  want "the gateway keeps the emergency token: stops" steps --first-may-stop --stops-at "not back" server:1 server:6
  [ -e "$BOX/state/admin-hash.before" ] || fail "the gateway keeps the emergency token: the kept line is gone"
  set_world "w['gateway_stays']=0"; want "then step 6 again" steps --first-may-stop server:1 server:6; usual_token "the gateway kept the emergency token"
  # A deploy has written a newer usual token between steps 4 and 6; its gateway runs with that one, or did not start.
  for how in 1 0; do
    new_box; want "up to step 5" steps "${all[@]:0:5}"
    sed "s/^\(TAMMA_BRAIN_ADMIN_TOKEN_SHA256=\).*/\1$third/" "$BOX/deploy/.env" > "$BOX/m"; mv "$BOX/m" "$BOX/deploy/.env"
    if [ "$how" = 1 ]; then set_world "w['gateway_hash']='$third'"; fi
    want "a newer usual token ($how)" steps --first-may-stop server:1 server:6
    if ! grep -qx "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$third" "$BOX/deploy/.env" || ! grep -qF "\"gateway_hash\": \"$third\"" "$BOX/world.json"; then fail "a newer usual token ($how): it is not there any more"; fi
    [ ! -e "$BOX/state/admin-hash.before" ] || fail "a newer usual token ($how): the kept line is still there"
  done
  new_box; stops "step 7 while the token works" "got 200" "${all[@]:0:4}" computer:7
  new_box; set_world "w['gateway_fails']=1"
  want "the gateway does not start in step 4: stops" steps --stops-at "do step 6 now" "${all[@]:0:4}"
  want "then step 6" steps --first-may-stop server:1 server:6; usual_token "the gateway did not start"
  new_box; want "up to step 5" steps "${all[@]:0:5}"; set_world "w['gateway_fails']=1"
  want "the gateway does not start in step 6: stops" steps --first-may-stop --stops-at "not back" server:1 server:6
  want "step 6 again" steps --first-may-stop server:1 server:6; usual_token "step 6 again"
}

# What step 3 needs, before anything has changed; and a list of cells that can't be read changes nothing.
computer() {
  local what
  for what in "key file=$PWD/none" "known hosts file=$PWD/none" "user and server=other@server" port=23; do
    new_box; stops "no login: ${what%%=*}" "could not log in" --set "$what" "${all[@]:0:3}"
  done
  for what in nothing "OK: this window" "desktop start_again move-1" "OK: other restore move-1" "OK: desktop upgrade move-1"; do
    new_box; stops "'$what' filled in at step 3" "not the OK line" --set "what step 2 said=$what" "${all[@]:0:3}"
  done
  new_box; grep -v STOP_GIVEN "$BOX/checkout/deploy/hetzner/upgrade-cell-pool.sh" > "$BOX/m"; mv "$BOX/m" "$BOX/checkout/deploy/hetzner/upgrade-cell-pool.sh"
  stops "an older checkout" "older than the move" "${all[@]:0:3}"
  new_box; rm "$BOX/checkout/deploy/hetzner/invoke-pool-move.sh"; stops "another folder" "folder of the checkout" "${all[@]:0:3}"
  new_box; echo >> "$BOX/checkout/deploy/docker-compose.cells.yml"; stops "local changes" "local changes" "${all[@]:0:3}"
  # The same folder, commit and files in step 5 as in step 3.
  for what in "echo >> deploy/docker-compose.cells.yml" "git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false commit -q --allow-empty -m second" "cp -R '$BOX/checkout' '$BOX/second'; cd '$BOX/second'"; do
    new_box; stops "another checkout in step 5 (${what%% -*})" "of step 3" --also-before "computer:5=$what" "${all[@]:0:5}"; asked_for "another checkout in step 5" ""
  done
  # Git can't say whether files were changed: that is no "no".
  new_box; stops "no answer from git in step 3" "no git checkout" --also-before "computer:3=echo > .git/index" "${all[@]:0:3}"
  new_box; stops "no answer from git in step 5" "of step 3" --also-before "computer:5=echo > .git/index" "${all[@]:0:5}"; asked_for "no answer from git in step 5" ""
  # A folder that the window's KEYS names is none of the steps' business.
  for what in 5 3; do
    new_box; mkdir "$BOX/mine"; : > "$BOX/mine/file"
    if [ "$what" = 5 ]; then want "KEYS in the window" steps --also-before "computer:3=export KEYS='$BOX/mine'" "${all[@]}"; usual_token "KEYS in the window"
    else want "KEYS in the window, step 7 after step 3" steps --also-before "computer:3=export KEYS='$BOX/mine'" "${all[@]:0:3}" computer:7; fi
    [ "$(ls "$BOX/mine")" = file ] || fail "KEYS in the window, up to step $what: a folder of someone else was changed"
  done
  for what in CELLS_STARTED=no CELLS_STARTED=yes; do
    new_box "$what"; stops "the list can't be read, $what" "nothing was changed" --also-before "server:4=python3 -c 'import json; p=\"$BOX/world.json\"; w=json.load(open(p)); w[\"no_list\"]=1; json.dump(w,open(p,\"w\"))'" "${all[@]:0:5}"
    asked_for "the list can't be read" ""
    new_box "$what"; set_world "w['gateway']['desktop-cell-1']=w['gateway']['desktop-cell-2']='active'"
    stops "the pool is open, $what" "is open" "${all[@]:0:5}"; asked_for "the pool is open" ""
  done
  new_box CELLS_STARTED=yes; set_world "w['gateway']['desktop-cell-2']='active'"
  stops "restore with an open cell" "a cell is open" "${all[@]:0:5}"; asked_for "restore with an open cell" ""
}

# Every block that changes something (4, 5 and 6), pasted where it doesn't belong: STOP, and nothing is changed.
wrong_place() {
  local w file="move-desktop.env"
  # In a new window, and in the window of the other machine.
  new_box; stops "step 4 in a new window" "do step 1 first" server:1 server:2 computer:3 server2:4
  new_box; stops "step 5 in a new window" "has not done step 3" "${all[@]:0:4}" computer2:5
  new_box; stops "step 6 in a new window" "do step 1 first" "${all[@]:0:5}" server2:6
  new_box; stops "step 1 on the computer" "not the server" --replace "$BOX/deploy=$BOX/none" computer:1
  new_box; stops "step 3 on the server" "window of the server" server:1 server:2 server:3
  new_box; stops "step 4 on the computer" "do step 1 first" "${all[@]:0:3}" computer:4
  new_box; stops "step 5 on the server" "has not done step 3" "${all[@]:0:4}" server:5
  new_box; stops "step 6 on the computer" "do step 1 first" "${all[@]:0:5}" computer:6
  # A step before it left out.
  new_box; stops "step 4 without step 1" "do step 1 first" --set "check sum=$old_hash" server:4
  new_box; stops "step 4 without step 3" "not the check sum" --set "check sum=nothing" server:1 server:2 server:4
  new_box; stops "step 5 without step 3" "has not done step 3" computer:5
  new_box; stops "step 5 without step 4" "Do step 4" "${all[@]:0:3}" computer:5; asked_for "step 5 without step 4" ""
  new_box; stops "step 6 without step 4" "nothing to put back" "${all[@]:0:3}" server:6
  new_box; stops "step 7 without step 3" "no emergency token" computer:7
  # Pasted twice.
  new_box; stops "step 4 twice" "do step 6" "${all[@]:0:4}" server:4
  new_box; stops "step 5 twice" "is open" "${all[@]:0:5}" computer:5
  new_box; stops "step 6 twice" "nothing to put back" "${all[@]:0:6}" server:6
  # After all is done.
  for w in server:4 computer:5 server:6; do
    new_box; stops "$w after the last step" "" "${all[@]}" "$w"; usual_token "$w after the last step"
  done
  new_box; stops "step 5 after step 6" "nothing was changed" "${all[@]:0:6}" computer:5
  # The other pool, which has no unfinished move.
  new_box; stops "step 4 for the other pool" "no unfinished move of saas" --set pool=saas --set "check sum=$old_hash" server:1 server:4
  for w in "start_again" "restore"; do
    new_box; stops "step 5 for the other pool, $w" "is open" --set "what step 2 said=OK: saas $w move-1" "${all[@]:0:5}"; asked_for "the other pool, $w" ""
    new_box; : > "$BOX/state/done-saas.env"; set_world "w['gateway']['saas-cell-1']=w['gateway']['saas-cell-2']='offline'"
    stops "step 5 for the other pool, offline, $w" "does not have the unfinished move" --set "what step 2 said=OK: saas $w move-1" "${all[@]:0:5}"
  done
  # The other action, and a move file that has become another one: the script decides.
  new_box CELLS_STARTED=yes; stops "start_again after a new cell" "may still be closed" --shows "(other_action)" --set "what step 2 said=OK: desktop start_again move-1" "${all[@]:0:5}"
  new_box "BACKUP_FILE=''"; stops "restore without a backup" "may still be closed" --shows "(restore_no_backup)" --set "what step 2 said=OK: desktop restore move-1" "${all[@]:0:5}"
  for w in start_again restore; do new_box; stops "$w of another move" "does not have the unfinished move" --set "what step 2 said=OK: desktop $w move-2" "${all[@]:0:5}"; done
  for w in PHASE=reopening DB_STATE=restore PHASE=db_done CELLS_STARTED=yes gone; do
    new_box; echo "$w" > "$BOX/line"
    if [ "$w" = gone ]; then w="rm '$BOX/state/$file'"; else w="sed -i.bak 's/^${w%%=*}=.*/$w/' '$BOX/state/$file'"; fi
    case "$(cat "$BOX/line")" in PHASE=reopening | gone) stops "step 4, by then $(cat "$BOX/line")" "close the window" --also-before "server:4=$w" "${all[@]:0:4}" ;; esac
    new_box; stops "step 5, by then $w" "$(case "$w" in rm*) echo "does not have the unfinished move" ;; *) echo "may still be closed" ;; esac)" --also-before "computer:5=$w" "${all[@]:0:5}"
  done
  # While something else holds the lock, or the script still runs after a lost connection.
  new_box; stops "step 5 while a backup runs" "may still be closed" --shows "(deploy_lock)" --also-before "computer:5=exec 8>>'$BOX/state/deploy.lock'; flock -n 8" "${all[@]:0:5}"
  new_box; stops "step 6 while the script runs" "still runs" --also-before "server:6=: > '$BOX/script-runs'" "${all[@]:0:4}" server:6
}

# Side by side, each in a folder of its own.
pids=()
for group in ways states tokens computer wrong_place; do
  mkdir "$t/$group"
  ( d="$t/$group"; "$group"; echo "all cases ran"; [ "$failures" -eq 0 ] ) > "$t/$group.log" 2>&1 & pids+=("$!")
done
for pid in "${pids[@]}"; do wait "$pid" || failures=$((failures + 1)); done
for log in "$t/"*.log; do tail -n 1 "$log" | grep -qx 'all cases ran' || fail "the group $(basename "$log" .log) ended before its last case"; done
cat "$t/"*.log | grep -vx "all cases ran" || true
if [ "$failures" -ne 0 ]; then echo "pool move by hand: failed"; exit 1; fi
echo "pool move by hand: all steps of the guide passed"
