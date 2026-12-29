#!/usr/bin/env bash
# The steps of the guide's section "If GitHub fails in the middle of a move", read out of the guide and run with
# stand-ins for Docker, the gateway and the move script. The rehearsal (part "by_hand") runs the same steps on real cells.
set -euo pipefail
cd "$(dirname "$0")/.."
repo="$PWD"
run_steps="$repo/tests/cell-upgrade/by_hand.py"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
t="$(mktemp -d)"
trap 'rm -rf "$t"' EXIT
mkdir "$t/bin"

# One stand-in for both: the gateway knows the hash of the .env it was last started with; a cell has a state and an image.
cat > "$t/bin/docker" <<'STUB'
#!/usr/bin/env python3
import hashlib, json, os, re, sys
from pathlib import Path
box = Path(os.environ["BOX"]); args = sys.argv[1:]; me = Path(sys.argv[0]).name
world = json.loads((box / "world.json").read_text())
def save(): (box / "world.json").write_text(json.dumps(world))
def env(key):
    found = re.findall(rf"^{key}=(.*)$", (box / "deploy/.env").read_text(), flags=re.M)
    assert len(found) == 1, f"{key} is there {len(found)} times"
    return found[0]
with open(box / "calls", "a") as f: f.write(me + " " + " ".join(args) + "\n")
if me == "curl":
    url = [x for x in args if x.startswith("http")][0]
    if url.endswith("/readyz"):
        print('{"status":"ready"}'); sys.exit(0)
    token = re.search(r"Bearer (\w+)", sys.stdin.read())[1]
    code = "200" if hashlib.sha256(token.encode()).hexdigest() == world["gateway_hash"] else "401"
    if code == "200" and url.endswith(("/offline", "/register")):
        body = json.loads(args[args.index("--data-binary") + 1])
        world["gateway"][body["cell_id"]] = "offline" if url.endswith("/offline") else "active"; save()
    if "-w" in args: sys.stdout.write(code)
    elif code == "200": print(json.dumps({"cells": [{"cell_id": k, "status": v} for k, v in world["gateway"].items()]}))
    sys.exit(0 if code == "200" else 22)
cells = [x for x in args if x in world["cells"]]
if {"up", "stop", "exec", "start"} & set(args):  # else it would read the lines that the person pastes next
    assert os.fstat(0).st_rdev == os.stat("/dev/null").st_rdev, "reads from the window"
if args[0] == "compose":
    if "ps" in args: print("\n".join(cells or ["gateway"]))
    elif "stop" in args:
        for c in cells: world["cells"][c][0] = "exited"
        save()
    elif "up" in args and "gateway" in args:
        assert "--no-deps" in args and "never" in args
        world["gateway_hash"] = env("TAMMA_BRAIN_ADMIN_TOKEN_SHA256"); save()
    elif "up" in args:
        assert "--no-recreate" in args and "never" in args and env("TAMMA_ELSA_DESKTOP_IMAGE") == "elsa:old"
        assert "BACKUP_FILE=''\n" in (box / "state/move-desktop.env").read_text(), "the backup is still named"
        for c in cells: world["cells"][c][0] = "running"
        save()
    elif "exec" in args:
        assert world["cells"][cells[0]][0] == "running"
        print(json.dumps({"ready": True, "flows": {"channel": "production", "seq": world["seq"][cells[0]]}}))
    elif "start" in args: world["studio"] = args[args.index("start") + 1:]; save()
elif args[:2] == ["image", "inspect"]: print(world["images"][args[-1]])
elif args[0] == "tag": world["images"][args[2]] = args[1]; save()
elif args[0] == "inspect":
    for name in args[3:]:
        state, image = world["cells"].get(name, ["running", world["gateway_image"]])
        print(image if args[2] == "{{.Image}}" else f"{state} {image}")
STUB
cp "$t/bin/docker" "$t/bin/curl"
printf '#!/bin/sh\nexit 0\n' > "$t/bin/sleep"
# "Is the move script running?" is asked of this test's own list, not of the machine.
# shellcheck disable=SC2016
printf '#!/bin/sh\n[ -e "$BOX/script-runs" ]\n' > "$t/bin/pgrep"
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH"

old_id="sha256:$(printf 'a%.0s' {1..64})"; new_id="sha256:$(printf 'b%.0s' {1..64})"
old_hash="$(printf 'c%.0s' {1..64})"
# A pool that was closed by a move and left there. Arguments: lines of the move file that are different.
new_box() {
  export BOX="$t/box"
  rm -rf "$BOX"; mkdir -p "$BOX/deploy" "$BOX/state" "$BOX/checkout/deploy/hetzner"
  printf '%s\n' "TAMMA_BRAIN_IMAGE=brain:1" "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" "TAMMA_BRAIN_REDIS_URL=redis://redis" \
    "TAMMA_ELSA_DESKTOP_IMAGE=elsa:new" "OTHER=a b=c" > "$BOX/deploy/.env"
  echo "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true" > "$BOX/deploy/pool-desktop.env"
  : > "$BOX/deploy/docker-compose.cells.yml"
  : > "$BOX/state/elsa-desktop-1.pgdump.gz"
  printf '%s\n' "OP_ID=1" "MOVE_ID=move-1" "MOVE_ACTION=upgrade" "OLD_IMAGE=elsa:old" "OLD_IMAGE_ID=$old_id" "NEW_IMAGE=elsa:new" \
    "FLOW_CHANNEL=production" "FLOW_SEQ=6" "OLD_RESUME=''" "BACKUP_FILE=$BOX/state/elsa-desktop-1.pgdump.gz" "BACKUP_SHA256=abc" \
    "PHASE=''" "DB_STATE=''" "CLOSED_AT=123" "CELLS_STARTED=no" 'STUDIO_STOPPED=cloudflared-studio-desktop\,studio-desktop' > "$BOX/state/move-desktop.env"
  local line
  for line in "$@"; do
    { grep -v "^${line%%=*}=" "$BOX/state/move-desktop.env"; echo "$line"; } > "$BOX/m"; mv "$BOX/m" "$BOX/state/move-desktop.env"
  done
  echo '[{"cell_id":"desktop-cell-1"},{"cell_id":"desktop-cell-2"}]' > "$BOX/state/cells-desktop.json"
  cat > "$BOX/world.json" <<JSON
{"gateway_hash": "$old_hash", "gateway_image": "$old_id", "studio": [],
 "gateway": {"desktop-cell-1": "offline", "desktop-cell-2": "offline", "saas-cell-1": "active", "saas-cell-2": "active"},
 "cells": {"desktop-cell-1": ["exited", "$old_id"], "desktop-cell-2": ["running", "$old_id"]},
 "seq": {"desktop-cell-1": 6, "desktop-cell-2": 6}, "images": {"brain:1": "$old_id", "elsa:old": "$new_id"}}
JSON
  cat > "$BOX/checkout/deploy/hetzner/invoke-pool-move.sh" <<'STUB'
#!/usr/bin/env bash
[ "$2/$3/$4/$5/$6/$7" = "restore/desktop//0/person@server/22" ] && [ -e "$8/id" ] && [ -e "$8/known_hosts" ] || exit 3
[ "$RUN_ATTEMPT/$RESTORE_MOVE_ID" = "1/move-1" ] || exit 4
[ "$(printf %s "$ADMIN_TOKEN" | openssl dgst -sha256 | sed 's/.* //')" = "$(sed -n 's/^TAMMA_BRAIN_ADMIN_TOKEN_SHA256=//p' "$BOX/deploy/.env")" ] || exit 5
flock -n "$BOX/state/deploy.lock" true || exit 6
echo restored > "$BOX/restored"
STUB
  : > "$BOX/key"
}
set_world() { python3 -c 'import json,sys; p=sys.argv[1]; w=json.load(open(p)); exec(sys.argv[2]); json.dump(w,open(p,"w"))' "$BOX/world.json" "$1"; }
steps() {
  python3 "$run_steps" --set pool=desktop --set "gateway address=http://127.0.0.1:8080" --set "key file=$BOX/key" \
    --set "known hosts file=$BOX/key" --set "user and server=person@server" --set port=22 --token-file "$BOX/token" \
    --replace "/opt/tamma-brain/deploy=$BOX/deploy" --replace "/opt/tamma-brain/upgrade-state=$BOX/state" \
    --computer-dir "$BOX/checkout" "$@"
}
want() { if ! "${@:2}" > "$t/out" 2>&1; then fail "$1"; cat "$t/out"; fi; }
way_a=(server:1 server:2 server:3 server:4 server:5 server:6 server:7 server:8 server:9 server:10 server:11 server:15 server:16)
way_b=(server:1 server:2 computer:3 server:4 computer:12 server:13 computer:14 server:15 computer:16)
all_as_before() { # but for what the case itself changed
  local now
  now="$(cat "$BOX/deploy/.env" "$BOX/state/move-desktop.env" "$BOX/deploy/pool-desktop.env"; cat "$BOX/world.json")"
  if [ "$now" != "$before" ] || [ -e "$BOX/state/admin-hash.before" ]; then fail "$1: something was changed"; fi
}
remember() { before="$(cat "$BOX/deploy/.env" "$BOX/state/move-desktop.env" "$BOX/deploy/pool-desktop.env"; cat "$BOX/world.json")"; }
no_token_left() {
  if grep -rqF -f "$BOX/token" --exclude=token "$BOX"; then fail "$1: the token is in a file or a command line"; fi
  if ! grep -qx "TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$old_hash" "$BOX/deploy/.env" || [ -e "$BOX/state/admin-hash.before" ]; then fail "$1: the old hash is not back"; fi
  grep -qx "OTHER=a b=c" "$BOX/deploy/.env" || fail "$1: another line of .env is gone"
}

# Every step of the guide belongs to a way that is run here.
want "the guide's steps can be read" python3 "$run_steps" --list
[ "$(sort -n "$t/out" | tr '\n' ' ')" = "$(printf '%s\n' "${way_a[@]#*:}" "${way_b[@]#*:}" | sort -nu | tr '\n' ' ')" ] || fail "not every step of the guide is run here"

new_box; want "way A" steps "${way_a[@]}"; no_token_left "way A"
want "way A: pool open, old image, Studio on" python3 -c '
import json,sys
w=json.load(open(sys.argv[1])); assert set(w["gateway"].values())=={"active"}, w
assert all(c==["running", sys.argv[2]] for c in w["cells"].values()), w
assert w["images"]["elsa:old"]==sys.argv[2] and w["studio"]==["cloudflared-studio-desktop","studio-desktop"], w' "$BOX/world.json" "$old_id"
if [ -e "$BOX/state/move-desktop.env" ] || [ -e "$BOX/deploy/pool-desktop.env" ]; then fail "way A: the move file or the new resume setting is still there"; fi
grep -qx "TAMMA_ELSA_DESKTOP_IMAGE=elsa:old" "$BOX/deploy/.env" || fail "way A: .env does not name the old image"

new_box "OLD_RESUME=false"; want "way A, window lost before the start" steps "${way_a[@]:0:7}"
want "way A, from step 1 again" steps "${way_a[@]}"; no_token_left "way A again"
grep -qx "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=false" "$BOX/deploy/pool-desktop.env" || fail "way A: the old resume setting is not back"
new_box; want "window lost after the pool is open" steps "${way_a[@]:0:11}"
want "the old hash from a new window" steps --stops-at "no unfinished move" server:1 server:2
want "the old hash from a new window" steps server:1 server:15; no_token_left "new window"

for line in PHASE=reopening PHASE=fix_forward; do
  new_box "$line"; remember
  want "$line: stops" steps --stops-at "only the way forward" server:1 server:2; all_as_before "$line"
  want "$line: step 4 all the same" steps --set "check sum=$old_hash" --stops-at "step 2" server:1 server:4; all_as_before "$line, step 4"
done
new_box "PHASE=db_done" "MOVE_ACTION=reset_empty" "CELLS_STARTED=yes"; remember
want "emptied on purpose: stops" steps --stops-at "not a state" server:1 server:2; all_as_before "emptied"
# shellcheck disable=SC2016
new_box 'NEW_IMAGE=$(touch /tmp/no)'; remember; want "strange move file: stops" steps --stops-at "can't be read" server:1 server:2; all_as_before "strange file"
new_box; head -c 60 "$BOX/state/move-desktop.env" > "$BOX/m"; mv "$BOX/m" "$BOX/state/move-desktop.env"; remember
want "half a move file: stops" steps --stops-at "can't be read" server:1 server:2; all_as_before "half a file"
new_box; : > "$BOX/script-runs"; remember; want "the script runs: stops" steps --stops-at "still runs" server:1; all_as_before "script runs"
new_box; mv "$BOX/deploy/.env" "$BOX/m"; want "another folder or user: stops" steps --stops-at "deploy user" server:1
new_box; remember; ( exec 8>"$BOX/state/deploy.lock"; flock -n 8; want "lock held: stops" steps --stops-at "still runs" server:1; exit "$failures" ) || failures=$((failures + 1)); all_as_before "lock held"

new_box; sed "s/^TAMMA_BRAIN_REDIS_URL=.*/TAMMA_BRAIN_REDIS_URL=/" "$BOX/deploy/.env" > "$BOX/m"; mv "$BOX/m" "$BOX/deploy/.env"; remember
want "no Redis: stops" steps --stops-at "forget" "${way_a[@]:0:4}"; all_as_before "no Redis"
new_box; set_world "w['images']['brain:1']='$new_id'"; remember
want "another gateway image: stops" steps --stops-at "another image" "${way_a[@]:0:4}"; all_as_before "gateway image"
new_box; set_world "w['gateway']['desktop-cell-1']=w['gateway']['desktop-cell-2']='active'"
want "pool open: stops" steps --stops-at "is open" "${way_a[@]:0:5}"
new_box; set_world "w['cells']['desktop-cell-1'][1]='$new_id'"
want "a cell has another image: stops" steps --stops-at "old image" "${way_a[@]:0:6}"
new_box; set_world "w['seq']['desktop-cell-2']=5"
want "different flow lists: stops" steps --stops-at "flow list" "${way_a[@]:0:9}"

for state in "CELLS_STARTED=yes" "DB_STATE=restore" "DB_STATE=reset_empty"; do
  new_box "$state"; want "way B, $state" steps "${way_b[@]}"; no_token_left "way B, $state"
  [ -e "$BOX/restored" ] || fail "way B, $state: restore did not run"
done
new_box "CELLS_STARTED=yes" "BACKUP_FILE=''"; remember; want "no backup: stops" steps --stops-at "no backup" server:1 server:2; all_as_before "no backup"
new_box "CELLS_STARTED=yes"; set_world "w['gateway']['desktop-cell-2']='active'"
want "way B, a cell is open: stops" steps --stops-at "not both offline" "${way_b[@]:0:5}"
[ ! -e "$BOX/restored" ] || fail "restore ran although a cell was open"

if [ "$failures" -ne 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "pool move by hand: all steps of the guide passed"
