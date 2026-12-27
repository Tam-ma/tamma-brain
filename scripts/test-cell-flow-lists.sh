#!/usr/bin/env bash
# Tests deploy/hetzner/cell-flow-lists.py and .github/workflows/cell-flow-lists.yml
# (both parser unit cases and end-to-end execution of the workflow's real shell blocks
# with local ssh/docker stand-ins).
# shellcheck disable=SC2016
set -euo pipefail
cd "$(dirname "$0")/.."

parser="deploy/hetzner/cell-flow-lists.py"
workflow=".github/workflows/cell-flow-lists.yml"
image="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
image_other="ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0"
img_id="sha256:1111111111111111111111111111111111111111111111111111111111111111"
img_id_other="sha256:2222222222222222222222222222222222222222222222222222222222222222"
digest="sha256:e6abfb55239ccaa9ab19aaa32368cd253ce4c24353e214c3e16ed7bc6a9c5f21"
digest_other="sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
commit="70cde46bb2544887a9ba0560e71319293adcf6bf"
sha_a="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha_b="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
sha_c="cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
all=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
failures=0

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
b64() { if [ -n "$1" ]; then printf '%s' "$1" | base64 | tr -d '\n'; else printf -- '-'; fi; }
row() {
  # row <cell> <pool> <image> <digest> <manifest_json> [status=ok] [image_id=$img_id] [manifest2_json=<same>] [read1_secs=0] [read2_secs=0]
  local st="${6:-ok}" iid="${7:-$img_id}" m1 m2 r1="${9:-0}" r2="${10:-0}"
  m1="$(b64 "$5")"
  if [ "$#" -ge 8 ]; then m2="$(b64 "$8")"; else m2="$m1"; fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$st" "$3" "$iid" "$4" "$m1" "$m2" "$r1" "$r2"
}
row_raw_b64() {
  local m2="${6:-$5}" r1="${7:-0}" r2="${8:-0}"
  printf '%s\t%s\tok\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$img_id" "$4" "$5" "$m2" "$r1" "$r2"
}

expect_parser() {
  local name="$1" want="$2" pattern="$3" input="$4"; shift 4
  local out status=0 cells=("$@")
  if [ "${#cells[@]}" -eq 0 ]; then
    while IFS=$'\t' read -r s p _; do [ -n "$s" ] && cells+=("$s=$p"); done <<<"$input"
  fi
  out="$(printf '%s\n' "$input" | python3 -I "$parser" "${cells[@]}" 2>&1)" || status=$?
  printf -- '--- %s (exit %s)\n%s\n' "$name" "$status" "$out"
  if [ "$status" -ne "$want" ]; then
    fail "$name: exit $status, want $want"
  elif [ -n "$pattern" ] && ! grep -qE -- "$pattern" <<<"$out"; then
    fail "$name: output does not match: $pattern"
  fi
  LAST_OUT="$out"
}

desktop_manifest_1="$(cat <<JSON
{
  "manifest_version": 1,
  "cell_version": "sha-7b9904a",
  "engine_version": 27,
  "protocol_versions": ["v2"],
  "flow_store": {
    "channel": "production",
    "seq": 173,
    "commit": "$commit",
    "checked_at": "2026-12-26T10:00:00.1234567+00:00",
    "last_failure": null,
    "left_out": []
  },
  "flows": [
    {
      "flow_id": "research",
      "version": "1.1.0",
      "requires_engine": 24,
      "pools": ["saas", "desktop"],
      "sha256": "$sha_b",
      "calls": {},
      "called_by": []
    },
    {
      "flow_id": "desktop-coding",
      "version": "1.0.0",
      "requires_engine": 25,
      "pools": ["desktop"],
      "sha256": "$sha_a",
      "calls": {"desktop-debug": "^1.0.0", "desktop-subtask": "1.0.0"},
      "called_by": ["desktop-issue-cycle@1.0.0"]
    }
  ]
}
JSON
)"

desktop_manifest_2="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["checked_at"] = "2026-12-26T10:01:05Z"
d["flows"] = list(reversed(d["flows"]))
print(json.dumps(d))
' "$desktop_manifest_1")"

saas_manifest_1="$(cat <<JSON
{
  "manifest_version": 1,
  "cell_version": "sha-7b9904a",
  "engine_version": 27,
  "protocol_versions": ["v2"],
  "flow_store": {
    "channel": "production",
    "seq": 173,
    "commit": "$commit",
    "checked_at": "2026-12-26T10:00:10+00:00",
    "last_failure": null,
    "left_out": []
  },
  "flows": [
    {
      "flow_id": "research",
      "version": "1.1.0",
      "requires_engine": 24,
      "pools": ["desktop", "saas"],
      "sha256": "$sha_b",
      "calls": {},
      "called_by": []
    }
  ]
}
JSON
)"

saas_manifest_2="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["checked_at"] = "2026-12-26T10:02:10+00:00"
print(json.dumps(d))
' "$saas_manifest_1")"

# ============================================================================
# Part 1: Workflow end-to-end harness (extracts & runs the REAL shell blocks
# from .github/workflows/cell-flow-lists.yml with local ssh & docker stand-ins)
# ============================================================================

extract_step_script() {
  local step_name="$1"
  python3 -I - "$workflow" "$step_name" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
want = sys.argv[2]
m = re.search(r"(?ms)^    steps:\n(.*)\Z", text)
assert m, "missing steps:"
blocks = re.split(r"(?m)^      - ", m.group(1))[1:]
for b in blocks:
    nm = re.search(r"(?m)^name:\s*(.+?)\s*$", b)
    if nm and nm.group(1) == want:
        rm = re.search(r"(?ms)^        run:\s*\|\n(.*)\Z", b)
        assert rm, f"step {want!r} has no run: | block"
        lines = rm.group(1).splitlines()
        out = [l[10:] if l.startswith("          ") else l for l in lines]
        print("\n".join(out))
        sys.exit(0)
raise SystemExit(f"step not found: {want}")
PY
}

STEP_REF_GUARD="$TMP_ROOT/step_ref_guard.sh"
STEP_COLLECT="$TMP_ROOT/step_collect.sh"
extract_step_script "Require main branch" > "$STEP_REF_GUARD"
extract_step_script "Read and print loaded flow lists" > "$STEP_COLLECT"

run_workflow_scenario() {
  local name="$1" want="$2" pattern="$3" scenario_script="$4"
  local retry_secs="${5:-15}" poll_secs="${6:-0}" step_budget="${7:-30}" call_max="${8:-15}"
  local sdir="$TMP_ROOT/sc_${RANDOM}_${RANDOM}"
  local fbin="$sdir/bin"
  local fdeploy="$sdir/deploy"
  mkdir -p "$fbin" "$fdeploy"

  # Provide a yq shim ONLY if real yq is not installed locally (CI has real yq).
  if ! command -v yq >/dev/null 2>&1; then
    cat > "$fbin/yq" <<'YQ'
#!/usr/bin/env python3
import re, sys
path = sys.argv[-1]
text = open(path, encoding="utf-8").read()
lines = text.splitlines()
in_services = False
cur_svc = None
in_env = False
cid = None
pool = None
def flush():
    if cur_svc and cid and pool:
        print(f"{cur_svc}={pool}")
for l in lines:
    if l == "services:":
        in_services = True
        continue
    if in_services and l and not l.startswith(" "):
        flush(); break
    if not in_services:
        continue
    m = re.match(r"^  ([a-z0-9-]+):\s*$", l)
    if m:
        flush()
        cur_svc, in_env, cid, pool = m.group(1), False, None, None
        continue
    if cur_svc and re.match(r"^    environment:\s*", l):
        in_env = True; continue
    if cur_svc and in_env and re.match(r"^    [a-z]", l):
        in_env = False; continue
    if in_env:
        m1 = re.match(r"^      CELL_ID:\s*(\S+)", l)
        m2 = re.match(r"^      CELL_POOL:\s*(\S+)", l)
        if m1: cid = m1.group(1)
        if m2: pool = m2.group(1)
flush()
YQ
    chmod +x "$fbin/yq"
  fi

  # Provide a timeout shim ONLY if real timeout is not installed locally (CI has GNU timeout).
  if ! command -v timeout >/dev/null 2>&1; then
    cat > "$fbin/timeout" <<'TIMEOUT'
#!/usr/bin/env python3
import os, signal, subprocess, sys
args = sys.argv[1:]
kill_after = 5.0
while args and args[0].startswith("-"):
    if args[0] == "-k":
        kill_after = float(args[1]); args = args[2:]
    elif args[0].startswith("--kill-after="):
        kill_after = float(args[0].split("=", 1)[1]); args = args[1:]
    else:
        args = args[1:]
dur = float(args[0])
cmd = args[1:]
proc = subprocess.Popen(cmd, start_new_session=True)

def _forward(signum, _frame):
    try:
        os.killpg(proc.pid, signum)
    except ProcessLookupError:
        pass

signal.signal(signal.SIGTERM, _forward)
signal.signal(signal.SIGINT, _forward)

try:
    sys.exit(proc.wait(timeout=dur))
except subprocess.TimeoutExpired:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=kill_after)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()
    sys.exit(124)
TIMEOUT
    chmod +x "$fbin/timeout"
  fi

  # On macOS, wrap base64 so -w0 works when running the Linux remote script locally.
  if ! printf 'x' | base64 -w0 >/dev/null 2>&1; then
    cat > "$fbin/base64" <<'B64'
#!/usr/bin/env bash
if [ "${1:-}" = "-w0" ]; then shift; /usr/bin/base64 "$@" | tr -d '\n'; else /usr/bin/base64 "$@"; fi
B64
    chmod +x "$fbin/base64"
  fi

  mkdir -p "$sdir/cells"
  printf '%s' "$desktop_manifest_1" > "$sdir/cells/desktop-cell-1.manifest"
  printf '%s' "$desktop_manifest_2" > "$sdir/cells/desktop-cell-2.manifest"
  printf '%s' "$saas_manifest_1" > "$sdir/cells/saas-cell-1.manifest"
  printf '%s' "$saas_manifest_2" > "$sdir/cells/saas-cell-2.manifest"
  for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    printf '%s\n' "cid-$c" > "$sdir/cells/$c.cid"
    printf '%s\n' "$image" > "$sdir/cells/$c.image"
    printf '%s\n' "$img_id" > "$sdir/cells/$c.imgid"
    printf '%s\n' "2026-12-26T09:00:00.000000000Z" > "$sdir/cells/$c.started"
    printf '%s\n' "ghcr.io/tam-ma/tamma-elsa@$digest" > "$sdir/cells/$c.digests"
  done

  cat > "$fbin/docker" <<'DOCKER'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$SCENARIO_DIR/docker.log"
if [ "${1:-}" = "compose" ]; then
  shift
  while [ "${1:-}" = "-f" ]; do shift 2; done
  sub="${1:-}"; shift || true
  if [ "$sub" = "ps" ]; then
    mode=""
    cell=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --status) shift 2 ;;
        --format) mode="format:$2"; shift 2 ;;
        -q) mode="q"; shift ;;
        *) cell="$1"; shift ;;
      esac
    done
    if [ -f "$SCENARIO_DIR/cells/$cell.ps_hook" ]; then
      bash "$SCENARIO_DIR/cells/$cell.ps_hook" "$mode" "$cell"
      exit $?
    fi
    if [ "$mode" = "q" ]; then
      cat "$SCENARIO_DIR/cells/$cell.cid"
    elif [[ "$mode" == format:* ]]; then
      cat "$SCENARIO_DIR/cells/$cell.image"
    fi
    exit 0
  elif [ "$sub" = "exec" ]; then
    shift
    cell="$1"; shift
    echo "COMPOSE_EXEC:$cell:$*" >> "$SCENARIO_DIR/exec.log"
    if [ -f "$SCENARIO_DIR/cells/$cell.exec_hook" ]; then
      bash "$SCENARIO_DIR/cells/$cell.exec_hook" "$cell" "$@"
      exit $?
    fi
    cat "$SCENARIO_DIR/cells/$cell.manifest"
    exit 0
  fi
elif [ "${1:-}" = "inspect" ]; then
  shift
  fmt=""
  while [ "${1:-}" = "--format" ]; do fmt="$2"; shift 2; done
  cid="$1"
  cell="${cid#cid-}"
  if [ -f "$SCENARIO_DIR/cells/$cell.inspect_container_fail" ]; then
    echo "Error: No such container" >&2
    exit 1
  fi
  if [[ "$fmt" == *"Config.Image"* ]]; then
    cat "$SCENARIO_DIR/cells/$cell.image"
  elif [[ "$fmt" == *"State.StartedAt"* ]]; then
    if [ -f "$SCENARIO_DIR/cells/$cell.started_hook" ]; then
      bash "$SCENARIO_DIR/cells/$cell.started_hook" "$cell" "$cid"
      exit $?
    fi
    cat "$SCENARIO_DIR/cells/$cell.started"
  elif [[ "$fmt" == *".Image"* ]]; then
    cat "$SCENARIO_DIR/cells/$cell.imgid"
  fi
  exit 0
elif [ "${1:-}" = "image" ] && [ "${2:-}" = "inspect" ]; then
  shift 2
  fmt=""
  while [ "${1:-}" = "--format" ]; do fmt="$2"; shift 2; done
  iid="$1"
  target="desktop-cell-1"
  for f in "$SCENARIO_DIR/cells/"*.imgid; do
    if [ "$(cat "$f")" = "$iid" ]; then
      target="$(basename "$f" .imgid)"
      break
    fi
  done
  if [ -f "$SCENARIO_DIR/cells/$target.inspect_fail" ]; then
    echo "Error: No such image" >&2
    exit 1
  fi
  cat "$SCENARIO_DIR/cells/$target.digests"
  exit 0
elif [ "${1:-}" = "exec" ]; then
  shift
  while [[ "${1:-}" == -* ]]; do shift; done
  cid="$1"; shift
  cell="${cid#cid-}"
  echo "DOCKER_EXEC:$cid:$*" >> "$SCENARIO_DIR/exec.log"
  if [ -f "$SCENARIO_DIR/cells/$cell.exec_hook" ]; then
    bash "$SCENARIO_DIR/cells/$cell.exec_hook" "$cell" "$@"
    exit $?
  fi
  cat "$SCENARIO_DIR/cells/$cell.manifest"
  exit 0
fi
echo "unexpected fake docker call: $*" >&2
exit 99
DOCKER
  chmod +x "$fbin/docker"

  cat > "$fbin/ssh" <<'SSH'
#!/usr/bin/env bash
set -euo pipefail
count_file="$SCENARIO_DIR/ssh_calls"
n=0
[ -f "$count_file" ] && n="$(cat "$count_file")"
n=$((n + 1))
echo "$n" > "$count_file"
export SSH_CALL_NUM="$n"
if [ -f "$SCENARIO_DIR/ssh_hook" ]; then
  exec bash "$SCENARIO_DIR/ssh_hook" "$@"
fi
remote_cmd="${!#}"
script="$(cat)"
script="${script//cd \/opt\/tamma-brain\/deploy/cd \"$SCENARIO_DIR/deploy\"}"
printf '%s\n' "$script" | eval "$remote_cmd"
SSH
  chmod +x "$fbin/ssh"

  if [ -n "$scenario_script" ]; then
    SCENARIO_DIR="$sdir" bash -euo pipefail -c "$scenario_script"
  fi

  local out status=0
  out="$(
    PATH="$fbin:$PATH" \
    SCENARIO_DIR="$sdir" \
    HETZNER_HOST="127.0.0.1" \
    HETZNER_SSH_USER="deploy" \
    HETZNER_SSH_PORT="22" \
    HETZNER_SSH_PRIVATE_KEY="dummy-test-value" \
    HETZNER_SSH_HOST_KEY="127.0.0.1 ssh-ed25519 AAAA" \
    CELL_FLOW_LISTS_RETRY_SECS="$retry_secs" \
    CELL_FLOW_LISTS_POLL_SECS="$poll_secs" \
    CELL_FLOW_LISTS_STEP_BUDGET_SECS="$step_budget" \
    CELL_FLOW_LISTS_CALL_TIMEOUT_SECS="$call_max" \
    bash "$STEP_COLLECT" 2>&1
  )" || status=$?
  printf -- '--- [workflow] %s (exit %s)\n%s\n' "$name" "$status" "$out"
  if [ "$status" -ne "$want" ]; then
    fail "[workflow] $name: exit $status, want $want"
  elif [ -n "$pattern" ] && ! grep -qE -- "$pattern" <<<"$out"; then
    fail "[workflow] $name: output does not match: $pattern"
  fi
  LAST_OUT="$out"
  LAST_SDIR="$sdir"
}

# --- Ref guard execution (reversing check fails) ---
echo "--- [workflow] ref guard execution"
if ! GITHUB_REF="refs/heads/main" bash "$STEP_REF_GUARD"; then
  fail "ref guard rejected refs/heads/main"
fi
if GITHUB_REF="refs/heads/ci/read-cell-flow-lists" bash "$STEP_REF_GUARD" >/dev/null 2>&1; then
  fail "ref guard accepted non-main branch"
fi
if env -u GITHUB_REF bash "$STEP_REF_GUARD" >/dev/null 2>&1; then
  fail "ref guard accepted unset GITHUB_REF"
fi

# --- Healthy end-to-end 4 cells ---
run_workflow_scenario "healthy 4 cells end-to-end" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=$digest engine_version=27$" \
  ""
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  grep -qE "^cell=$c " <<<"$LAST_OUT" || fail "healthy e2e: missing $c"
done
grep -q '^DOCKER_EXEC:cid-desktop-cell-1:' "$LAST_SDIR/exec.log" \
  || fail "workflow did not run docker exec on resolved container id"
if grep -q '^COMPOSE_EXEC:' "$LAST_SDIR/exec.log"; then
  fail "workflow used docker compose exec instead of docker exec <cid>"
fi
grep -q 'http://localhost:8080/internal/brain/v1/manifest' "$LAST_SDIR/exec.log" \
  || fail "workflow did not request /internal/brain/v1/manifest"
grep -q -- '--max-time 30 ' "$LAST_SDIR/exec.log" \
  || fail "workflow did not pass --max-time 30 for manifest reads"
[ "$(grep -cE '^  read_secs first=[0-9]+ second=[0-9]+$' <<<"$LAST_OUT")" -eq 4 ] \
  || fail "healthy e2e: expected 4 read_secs lines, got: $LAST_OUT"

# --- A delayed read passes, and its seconds show in the right place ---
run_workflow_scenario "delayed first read passes and prints read_secs" 0 \
  '^  read_secs first=[1-9][0-9]* second=[0-9]+$' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then sleep 1; fi
cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'
if grep -q '/internal/brain/v1/health' "$LAST_SDIR/exec.log"; then
  fail "workflow requested /health instead of /manifest"
fi
grep -qiE '^note:.*one after the other.*state at the time of reading.*manifest' <<<"$LAST_OUT" \
  || fail "missing note explaining sequential read, state at time of reading, and manifest-only scope"

run_workflow_scenario "delayed second read is reported as the second one" 0 \
  '^  read_secs first=[0-9]+ second=[0-9]+$' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 2 ]; then sleep 3; fi
cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'
# Whole seconds: compare the two reads of the delayed cell, not exact values.
awk '/^cell=/{c=$1} c=="cell=saas-cell-1" && $1=="read_secs"{split($2,a,"="); split($3,b,"="); ok=(b[2]>=2 && b[2]+0>a[2]+0)} END{exit !ok}' \
  <<<"$LAST_OUT" || fail "the delayed second read of saas-cell-1 is not the longer one"

# --- A missing container gives a full row, judged by its own message ---
run_workflow_scenario "missing container keeps the row complete" 1 \
  'saas-cell-1: container is not running' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.ps_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.ps_hook"'
if grep -q 'row is malformed' <<<"$LAST_OUT"; then fail "missing container produced a malformed row"; fi

# --- The remote script ends by its own deadline when the connection is gone ---
run_workflow_scenario "remote script has its own deadline" 255 \
  '^::error::SSH collection failed \(exit 255\)\.$' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
script="$(cat)"
script="${script//cd \/opt\/tamma-brain\/deploy/cd \"$SCENARIO_DIR/deploy\"}"
printf "%s\n" "$script" > "$SCENARIO_DIR/remote.sh"
REMOTE_CMD="${!#}" python3 -I -c "import os, subprocess; subprocess.Popen([\"bash\", \"-c\", \"eval \\\"\$REMOTE_CMD\\\"; echo \$? > \\\"\$SCENARIO_DIR/remote_ended\\\"\"], stdin=open(os.environ[\"SCENARIO_DIR\"] + \"/remote.sh\"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)"
exit 255
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf "#!/usr/bin/env bash\necho read >> \"\$SCENARIO_DIR/reads\"\nsleep 3\n" > "$SCENARIO_DIR/cells/$c.exec_hook"
  chmod +x "$SCENARIO_DIR/cells/$c.exec_hook"
done' \
  0 0 10 2
for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do [ -f "$LAST_SDIR/remote_ended" ] && break; sleep 0.5; done
[ "$(cat "$LAST_SDIR/remote_ended" 2>/dev/null)" = 124 ] || fail "remote script did not end by its own deadline"
[ "$(grep -c read "$LAST_SDIR/reads")" = 1 ] || fail "remote script went on reading after its deadline"

# --- Verify SSH key env vars are unset in the inner script environment ---
run_workflow_scenario "SSH key variables are absent in inner script environment" 0 \
  '^cell=desktop-cell-1 ' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
set -euo pipefail
if [ -n "${HETZNER_SSH_PRIVATE_KEY+x}" ] || [ -n "${HETZNER_SSH_HOST_KEY+x}" ]; then
  echo "KEY_ENV_VAR_STILL_SET" >&2
  exit 91
fi
remote_cmd="${!#}"
script="$(cat)"
script="${script//cd \/opt\/tamma-brain\/deploy/cd \"$SCENARIO_DIR/deploy\"}"
printf "%s\n" "$script" | eval "$remote_cmd"
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"'

# --- Second manifest read catches mid-read flow list updates without restart ---
run_workflow_scenario "second read: cell moves from seq 173 to 174 without restart while peer is read fails with changed_during_read and prints 174" 1 \
  'desktop-cell-1:.*changed_during_read' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
python3 -I - "$SCENARIO_DIR/cells/desktop-cell-1.manifest" "'"$sha_c"'" <<'"'"'PY'"'"'
import json, sys
p, sha_c = sys.argv[1], sys.argv[2]
d = json.loads(open(p).read())
d["flow_store"]["seq"] = 174
d["flow_store"]["checked_at"] = "2026-12-26T10:01:00+00:00"
d["flows"].append({
  "flow_id": "desktop-debug",
  "version": "1.0.0",
  "pools": ["desktop"],
  "sha256": sha_c,
  "calls": {},
})
open(p, "w").write(json.dumps(d))
PY
cat "$SCENARIO_DIR/cells/desktop-cell-2.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook"' \
  0 0 30 15
grep -qE '^  store channel=production seq=174 .* checked_at=2026-12-26T10:01:00\+00:00 ' <<<"$LAST_OUT" \
  || fail "second read: did not print the newest (second) reading seq=174 for desktop-cell-1"

run_workflow_scenario "second read: cell changes flow hash between first and second read without restart fails with changed_during_read" 1 \
  'desktop-cell-1:.*changed_during_read' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/desktop-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  cat "$SCENARIO_DIR/cells/desktop-cell-1.manifest"
else
  python3 -I - "$SCENARIO_DIR/cells/desktop-cell-1.manifest" "'"$sha_c"'" <<'"'"'PY'"'"'
import json, sys
d = json.loads(open(sys.argv[1]).read())
d["flows"][0]["sha256"] = sys.argv[2]
print(json.dumps(d))
PY
fi
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.exec_hook"' \
  0 0 30 15

run_workflow_scenario "second read: only checked_at changing between first and second read passes and prints second checked_at" 0 \
  'checked_at=2026-12-26T10:01:10\+00:00' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
else
  python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
d = json.loads(open(sys.argv[1]).read())
d["flow_store"]["checked_at"] = "2026-12-26T10:01:10+00:00"
print(json.dumps(d))
PY
fi
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

run_workflow_scenario "second read: transient flow list update retries and passes once pool settles on 174" 0 \
  'seq=174' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
if [ "${SSH_CALL_NUM:-1}" -eq 1 ]; then
  for c in desktop-cell-1 desktop-cell-2; do
    python3 -I - "$SCENARIO_DIR/cells/$c.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["seq"] = 174
open(p, "w").write(json.dumps(d))
PY
  done
fi
cat "$SCENARIO_DIR/cells/desktop-cell-2.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook"' \
  15 0 30 15
[ "$(cat "$LAST_SDIR/ssh_calls")" = "2" ] || fail "second read: expected 2 ssh attempts on transient mid-read flow list update"

run_workflow_scenario "second read: second manifest unreadable (exit 28) fails with changed_during_read" 1 \
  'saas-cell-1:.*changed_during_read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
else
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
  exit 28
fi
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

run_workflow_scenario "second read: second manifest oversized (>1 MiB) fails with changed_during_read" 1 \
  'saas-cell-1:.*changed_during_read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
else
  python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import os, sys
base = open(sys.argv[1], "rb").read()
chunk = b" " * 65536
try:
    for _ in range(20):
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
    sys.stdout.buffer.write(base)
    sys.stdout.buffer.flush()
except BrokenPipeError:
    devnull = os.open(os.devnull, os.O_WRONLY)
    os.dup2(devnull, 1)
    os.close(devnull)
PY
fi
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

run_workflow_scenario "second read: second manifest pending (checked_at null after non-null) fails with changed_during_read" 1 \
  'saas-cell-1:.*changed_during_read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/saas-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
else
  python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
d = json.loads(open(sys.argv[1]).read())
d["flow_store"]["checked_at"] = None
print(json.dumps(d))
PY
fi
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"' \
  15 0 30 15
[ "$(cat "$LAST_SDIR/ssh_calls")" = "1" ] || fail "second read: second manifest becoming pending should fail immediately without retry"

run_workflow_scenario "second read: container restarting during second manifest read fails with container_changed" 1 \
  'desktop-cell-1: container changed while reading' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/desktop-cell-1.exec_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 2 ]; then
  printf "2026-12-26T10:09:00.000000000Z\n" > "$SCENARIO_DIR/cells/desktop-cell-1.started"
fi
cat "$SCENARIO_DIR/cells/desktop-cell-1.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.exec_hook"'

# --- Stdin redirection and completion marker required for exit 0 ---
run_workflow_scenario "stdin guard: inventory command reading stdin does not consume the inner script" 0 \
  '^cell=desktop-cell-1 ' \
  'if [ -x "$SCENARIO_DIR/bin/yq" ]; then
  mv "$SCENARIO_DIR/bin/yq" "$SCENARIO_DIR/bin/yq.real"
  real_yq="$SCENARIO_DIR/bin/yq.real"
else
  real_yq="$(command -v yq)"
fi
cat > "$SCENARIO_DIR/bin/yq" <<EOF
#!/usr/bin/env bash
cat >/dev/null
exec "$real_yq" "\$@"
EOF
chmod +x "$SCENARIO_DIR/bin/yq"'
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  grep -qE "^cell=$c " <<<"$LAST_OUT" || fail "stdin guard: missing $c after stdin-reading inventory command"
done

run_workflow_scenario "completion guard: inner step exiting 0 without completion marker fails" 1 \
  '^::error::Elsa cell flow list step ended before completion\.$' \
  'cat > "$SCENARIO_DIR/bin/timeout" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$SCENARIO_DIR/bin/timeout"'

# --- Require exactly the four expected cells (2 desktop, 2 saas) at run time ---
run_workflow_scenario "inventory guard: inventory returning only two saas cells fails at run time" 1 \
  '^::error::Unexpected Elsa cell services in deploy/docker-compose\.cells\.yml\.$' \
  'cat > "$SCENARIO_DIR/bin/yq" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
printf "saas-cell-1=saas\nsaas-cell-2=saas\n"
EOF
chmod +x "$SCENARIO_DIR/bin/yq"'

run_workflow_scenario "inventory guard: inventory returning an extra fifth cell fails at run time" 1 \
  '^::error::Unexpected Elsa cell services in deploy/docker-compose\.cells\.yml\.$' \
  'cat > "$SCENARIO_DIR/bin/yq" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
printf "desktop-cell-1=desktop\ndesktop-cell-2=desktop\ndesktop-cell-3=desktop\nsaas-cell-1=saas\nsaas-cell-2=saas\n"
EOF
chmod +x "$SCENARIO_DIR/bin/yq"'

# --- Size checks: four ~62 KB manifests (both reads) and one manifest at exact 1 MiB ---
run_workflow_scenario "size check: four cells with ~62 KB manifests on both reads pass" 0 \
  '^cell=saas-cell-2 ' \
  'python3 -I - "$SCENARIO_DIR/cells" "'"$commit"'" <<'"'"'PY'"'"'
import hashlib, json, sys
from pathlib import Path
cdir, commit = Path(sys.argv[1]), sys.argv[2]
for pool, cells in [("desktop", ["desktop-cell-1", "desktop-cell-2"]), ("saas", ["saas-cell-1", "saas-cell-2"])]:
    flows = []
    # Build ~62 KB valid manifest (~300 flow entries)
    for i in range(300):
        sha = hashlib.sha256(f"{pool}:{i}".encode()).hexdigest()
        flows.append({
            "flow_id": f"size-flow-{i:03d}" if i > 0 else "research",
            "version": "1.0.0",
            "requires_engine": 24,
            "pools": [pool],
            "sha256": sha,
            "calls": {"desktop-coding": "^1.0.0"} if i % 5 == 0 else {},
        })
    doc = {
        "engine_version": 27,
        "flow_store": {
            "channel": "production",
            "seq": 173,
            "commit": commit,
            "checked_at": "2026-12-26T10:00:00+00:00",
            "last_failure": None,
            "left_out": [],
        },
        "flows": flows,
    }
    raw = json.dumps(doc)
    assert 55000 <= len(raw) <= 75000, f"unexpected size {len(raw)}"
    for c in cells:
        (cdir / f"{c}.manifest").write_text(raw, encoding="utf-8")
PY'
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  grep -qE "^cell=$c " <<<"$LAST_OUT" || fail "size check (62 KB): missing $c"
done

run_workflow_scenario "size check: manifest at exact 1 MiB limit (1048576 bytes) passes on both reads" 0 \
  '^cell=saas-cell-1 ' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import sys
p = sys.argv[1]
base = open(p, "rb").read()
pad_len = 1048576 - len(base)
assert pad_len > 0
open(p, "wb").write((b" " * pad_len) + base)
PY'

# --- Must 1: SSH failure discards stdout and stderr, prints ONLY fixed message, never exits 3 ---
run_workflow_scenario "Must 1: failing ssh discards stderr and stdout" 255 \
  '^::error::SSH collection failed \(exit 255\)\.$' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
printf "fixture-unlisted\tfixture-pool\tok\t-\t-\t-\t-\n"
echo "SSH_STDERR_SECRET_MARKER Permission denied (publickey)" >&2
exit 255
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"'
for forbidden in SSH_STDERR_SECRET_MARKER fixture-unlisted fixture-pool "no answer was collected"; do
  if grep -qF -- "$forbidden" <<<"$LAST_OUT"; then
    fail "Must 1: ssh failure leaked output: $forbidden"
  fi
done

run_workflow_scenario "Must 1: ssh exit 3 never leaves step as 3" 1 \
  '^::error::SSH collection failed \(exit 3\)\.$' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
exit 3
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"'

run_workflow_scenario "ssh exit status not ignored even with 4 valid rows" 255 \
  '^::error::SSH collection failed \(exit 255\)\.$' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
remote_cmd="${!#}"
script="$(cat)"
script="${script//cd \/opt\/tamma-brain\/deploy/cd \"$SCENARIO_DIR/deploy\"}"
printf "%s\n" "$script" | eval "$remote_cmd"
echo "SSH_DROPPED_AFTER_ROWS" >&2
exit 255
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"'
if grep -qF 'SSH_DROPPED_AFTER_ROWS' <<<"$LAST_OUT"; then
  fail "ssh stderr leaked when failing after stdout"
fi

# --- Must 2: Failed commands with plausible output MUST fail ---
run_workflow_scenario "Must 2: docker exec complete JSON + exit 18 fails" 1 \
  'saas-cell-1: manifest could not be read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
exit 18
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

run_workflow_scenario "Must 2: docker exec complete JSON + exit 28 fails" 1 \
  'saas-cell-1: manifest could not be read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
exit 28
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

run_workflow_scenario "Must 2: compose ps prints valid cid + exits 1 fails" 1 \
  'saas-cell-1: container state could not be read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.ps_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
echo "cid-saas-cell-1"
exit 1
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.ps_hook"'

# --- Must 3: Real timeout kills hanging ssh; crossing deadline while pending never exits 3 ---
run_workflow_scenario "Must 3: hanging ssh killed by timeout" 124 \
  '^::error::SSH collection failed \(exit 124\)\.$' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
sleep 4
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"' \
  1 0 2 1

run_workflow_scenario "Must 3: pending crossing retry deadline judged strictly (never exits 3)" 1 \
  'first flow store check has not finished' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["checked_at"] = None
open(p, "w").write(json.dumps(d))
PY
real_py="$(command -v python3)"
cat > "$SCENARIO_DIR/bin/python3" <<EOF
#!/usr/bin/env bash
sleep 2
exec "$real_py" "\$@"
EOF
chmod +x "$SCENARIO_DIR/bin/python3"' \
  1 0 15 10

# --- Must 4: RepoDigests repo matching, digest-pinned images, ambiguous digests ---
run_workflow_scenario "Must 4: picks RepoDigest matching configured repo, ignores other repo" 0 \
  "cell=desktop-cell-1 .* digest=sha256:$sha_b" \
  'for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf "other.registry/other/repo@sha256:%s\nghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_a"'" "'"$sha_b"'" > "$SCENARIO_DIR/cells/$c.digests"
done'

run_workflow_scenario "Must 4: RepoDigests only for another repo prints digest=<unknown> and passes" 0 \
  'cell=desktop-cell-1 .* digest=<unknown>' \
  'for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf "other.registry/other/repo@sha256:%s\n" "'"$sha_a"'" > "$SCENARIO_DIR/cells/$c.digests"
done'

run_workflow_scenario "Must 4: multiple distinct matching digests for same repo prints digest=<unknown> regardless of order" 0 \
  'cell=desktop-cell-1 .* digest=<unknown>' \
  'printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\nghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_a"'" "'"$sha_b"'" > "$SCENARIO_DIR/cells/desktop-cell-1.digests"
printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\nghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_b"'" "'"$sha_a"'" > "$SCENARIO_DIR/cells/desktop-cell-2.digests"'

run_workflow_scenario "Must 4: digest-pinned image matches its pinned digest in RepoDigests" 0 \
  "cell=desktop-cell-1 .* image=ghcr\.io/tam-ma/tamma-elsa@sha256:$sha_b digest=sha256:$sha_b" \
  'for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_b"'" > "$SCENARIO_DIR/cells/$c.image"
  printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\nghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_a"'" "'"$sha_b"'" > "$SCENARIO_DIR/cells/$c.digests"
done'

run_workflow_scenario "Must 4: digest-pinned image missing its pinned digest fails" 1 \
  'pinned digest does not match image RepoDigests' \
  'for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_b"'" > "$SCENARIO_DIR/cells/$c.image"
  printf "ghcr.io/tam-ma/tamma-elsa@sha256:%s\n" "'"$sha_a"'" > "$SCENARIO_DIR/cells/$c.digests"
done'

# --- Must 6: Cell 1 replaced while cell 2 is being read (caught by final re-check of all ids) ---
run_workflow_scenario "Must 6: first container replaced while peer cell is read fails" 1 \
  'desktop-cell-1: container changed while reading' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
printf "cid-desktop-cell-1-replaced\n" > "$SCENARIO_DIR/cells/desktop-cell-1.cid"
cat "$SCENARIO_DIR/cells/desktop-cell-2.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook"'

# --- Review 3 A: Restarted container (same id, new StartedAt) & missing/unreadable StartedAt ---
run_workflow_scenario "R3-A: same id with new StartedAt while peer is read fails without printing timestamp" 1 \
  'desktop-cell-1: container changed while reading' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
printf "2026-12-26T10:05:00.123456789Z\n" > "$SCENARIO_DIR/cells/desktop-cell-1.started"
cat "$SCENARIO_DIR/cells/desktop-cell-2.manifest"
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-2.exec_hook"'
for raw_ts in "2026-12-26T09:00:00.000000000Z" "2026-12-26T10:05:00.123456789Z"; do
  if grep -qF -- "$raw_ts" <<<"$LAST_OUT"; then
    fail "R3-A: raw StartedAt timestamp leaked into output: $raw_ts"
  fi
done

run_workflow_scenario "R3-A: same id with unreadable StartedAt in first pass fails" 1 \
  'desktop-cell-1: container state could not be read' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.started_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
echo "STARTED_FIRST_ERR_MARKER" >&2
exit 1
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.started_hook"'
if grep -qF 'STARTED_FIRST_ERR_MARKER' <<<"$LAST_OUT"; then
  fail "R3-A: unreadable first-pass StartedAt stderr leaked"
fi

run_workflow_scenario "R3-A: same id with empty StartedAt in first pass fails" 1 \
  'desktop-cell-1: container state could not be read' \
  ': > "$SCENARIO_DIR/cells/desktop-cell-1.started"'

run_workflow_scenario "R3-A: same id with unreadable StartedAt in final pass fails" 1 \
  'desktop-cell-1: container state could not be read' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.started_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/desktop-cell-1.started_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  echo "2026-12-26T09:00:00.000000000Z"
  exit 0
fi
echo "STARTED_FINAL_ERR_MARKER" >&2
exit 1
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.started_hook"'
if grep -qF 'STARTED_FINAL_ERR_MARKER' <<<"$LAST_OUT"; then
  fail "R3-A: unreadable final-pass StartedAt stderr leaked"
fi

run_workflow_scenario "R3-A: same id with empty StartedAt in final pass fails" 1 \
  'desktop-cell-1: container state could not be read' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.started_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/desktop-cell-1.started_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  echo "2026-12-26T09:00:00.000000000Z"
else
  printf ""
fi
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.started_hook"'

run_workflow_scenario "R3-A: hostile StartedAt value fails and is never printed raw" 1 \
  'desktop-cell-1: (container state could not be read|container changed while reading)' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.started_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
cfile="$SCENARIO_DIR/cells/desktop-cell-1.started_calls"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then
  echo "2026-12-26T09:00:00.000000000Z"
else
  echo "::error::INJ_STARTED_AT_MARKER"
fi
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.started_hook"'
if grep -qF 'INJ_STARTED_AT_MARKER' <<<"$LAST_OUT"; then
  fail "R3-A: hostile StartedAt value leaked into output"
fi

# --- Review 3 B1: Outer timeout cuts off slow parser and slow inventory query ---
run_workflow_scenario "R3-B1: slow parser is cut off by outer timeout and fails" 1 \
  '^::error::Timed out reading Elsa cell flow lists\.$' \
  'real_py="$(command -v python3)"
cat > "$SCENARIO_DIR/bin/python3" <<EOF
#!/usr/bin/env bash
sleep 4
exec "$real_py" "\$@"
EOF
chmod +x "$SCENARIO_DIR/bin/python3"' \
  1 0 2 2

run_workflow_scenario "R3-B1: slow inventory query is cut off by outer timeout and fails" 1 \
  '^::error::Timed out reading Elsa cell flow lists\.$' \
  'if [ -x "$SCENARIO_DIR/bin/yq" ]; then
  mv "$SCENARIO_DIR/bin/yq" "$SCENARIO_DIR/bin/yq.real"
  real_yq="$SCENARIO_DIR/bin/yq.real"
else
  real_yq="$(command -v yq)"
fi
cat > "$SCENARIO_DIR/bin/yq" <<EOF
#!/usr/bin/env bash
sleep 4
exec "$real_yq" "\$@"
EOF
chmod +x "$SCENARIO_DIR/bin/yq"' \
  1 0 2 2

# --- Review 3 B2: Second matching digest behind 8192-byte cap is rejected ---
run_workflow_scenario "R3-B2: digest list exceeding 8192 bytes with second matching digest behind cap fails" 1 \
  'desktop-cell-1:.*digest' \
  'for c in desktop-cell-1 desktop-cell-2; do
  python3 -I - "$SCENARIO_DIR/cells/$c.digests" "'"$sha_a"'" "'"$sha_b"'" <<'"'"'PY'"'"'
import sys
p, sha_a, sha_b = sys.argv[1], sys.argv[2], sys.argv[3]
lines = [f"ghcr.io/tam-ma/tamma-elsa@sha256:{sha_a}"]
pad = f"other.registry/other/repo@sha256:{sha_a}"
while sum(len(l) + 1 for l in lines) <= 8192:
    lines.append(pad)
lines.append(f"ghcr.io/tam-ma/tamma-elsa@sha256:{sha_b}")
open(p, "w", encoding="utf-8").write("\n".join(lines) + "\n")
PY
done'
if grep -qF "digest=sha256:$sha_a" <<<"$LAST_OUT"; then
  fail "R3-B2: truncated digest list printed misleading digest=sha256:$sha_a"
fi

# --- Parser exit status not ignored ---
run_workflow_scenario "parser exit status not ignored when ssh succeeds" 1 \
  'flow_store\.last_failure is store_unreachable' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["last_failure"] = "store_unreachable"
open(p, "w").write(json.dumps(d))
PY'

# --- Private names masked as <other>, neutral note when multiple distinct names masked, unmasked comparisons ---
run_workflow_scenario "private names masked as <other> with neutral multi-other note" 0 \
  "  flow <other> 1\.0\.0 sha256=$sha_c pools=\[saas\] calls=\{<other>:\^1\.0\.0,research:\^1\.1\.0\}" \
  'for c in saas-cell-1 saas-cell-2; do
python3 -I - "$SCENARIO_DIR/cells/$c.manifest" "'"$sha_c"'" <<'"'"'PY'"'"'
import json, sys
p, sha_c = sys.argv[1], sys.argv[2]
d = json.loads(open(p).read())
d["flows"].append({
  "flow_id": "private-customer-flow",
  "version": "1.0.0",
  "pools": ["saas"],
  "sha256": sha_c,
  "calls": {"private-helper-flow": "^1.0.0", "research": "^1.1.0"},
})
d["flow_store"]["left_out"] = [{
  "flow_id": "private-left-out-flow",
  "version": "2.0.0",
  "reason": "needs_engine_above_caller",
  "detail": "DETAIL_NEVER_SHOWN"
}]
open(p, "w").write(json.dumps(d))
PY
done'
grep -qF '  left_out <other> 2.0.0 reason=needs_engine_above_caller' <<<"$LAST_OUT" \
  || fail "private left_out flow_id not masked as <other>"
grep -qF '  note: multiple distinct non-public flow ids were masked as <other> on this cell' <<<"$LAST_OUT" \
  || fail "missing neutral note when multiple distinct names print as <other>"
for secret in private-customer-flow private-helper-flow private-left-out-flow DETAIL_NEVER_SHOWN; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "private flow name or detail leaked: $secret"
  fi
done

run_workflow_scenario "masked flow_id still compared by original value" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(flows\)' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" "$SCENARIO_DIR/cells/saas-cell-2.manifest" "'"$sha_c"'" <<'"'"'PY'"'"'
import json, sys
p1, p2, sha_c = sys.argv[1], sys.argv[2], sys.argv[3]
for p, name in [(p1, "private-alpha-flow"), (p2, "private-beta-flow")]:
    d = json.loads(open(p).read())
    d["flows"].append({"flow_id": name, "version": "1.0.0", "pools": ["saas"], "sha256": sha_c, "calls": {}})
    open(p, "w").write(json.dumps(d))
PY'
for secret in private-alpha-flow private-beta-flow; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "differing private flow name leaked: $secret"
  fi
done

# Mutation killer: rawcall (masked call targets compared by original value)
run_workflow_scenario "masked call target still compared by original value" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(flows\)' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" "$SCENARIO_DIR/cells/saas-cell-2.manifest" <<'"'"'PY'"'"'
import json, sys
for p, target in [(sys.argv[1], "private-call-a"), (sys.argv[2], "private-call-b")]:
    d = json.loads(open(p).read())
    d["flows"][0]["calls"] = {target: "^1.0.0"}
    open(p, "w").write(json.dumps(d))
PY'
for secret in private-call-a private-call-b; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "differing private call target leaked: $secret"
  fi
done

# Mutation killer: rawleft (masked left_out flow_id compared by original value)
run_workflow_scenario "masked left_out flow_id still compared by original value" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(left_out\)' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" "$SCENARIO_DIR/cells/saas-cell-2.manifest" <<'"'"'PY'"'"'
import json, sys
for p, target in [(sys.argv[1], "private-skip-a"), (sys.argv[2], "private-skip-b")]:
    d = json.loads(open(p).read())
    d["flow_store"]["left_out"] = [{"flow_id": target, "version": "2.0.0", "reason": "invalid_sub_flow"}]
    open(p, "w").write(json.dumps(d))
PY'
for secret in private-skip-a private-skip-b; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "differing private left_out flow_id leaked: $secret"
  fi
done

run_workflow_scenario "unknown channel, failure, reason, and pool print <unknown code> and fail" 1 \
  'store channel=<unknown code> seq=173 .* last_failure=<unknown code>' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["channel"] = "canary-channel"
d["flow_store"]["last_failure"] = "made_up_failure_code"
d["flow_store"]["left_out"] = [{"flow_id": "research", "version": "2.0.0", "reason": "made_up_reason_code"}]
d["flows"][0]["pools"] = ["saas", "fixture-internal"]
open(p, "w").write(json.dumps(d))
PY'
grep -qF '  left_out research 2.0.0 reason=<unknown code>' <<<"$LAST_OUT" \
  || fail "unknown left_out reason did not print <unknown code>"
grep -qF 'pools=[<unknown code>,saas]' <<<"$LAST_OUT" \
  || fail "Must 1: unknown pool in flows[].pools did not print <unknown code>"
for secret in canary-channel made_up_failure_code made_up_reason_code fixture-internal; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "unknown code/pool leaked into output: $secret"
  fi
done

# --- Empty flows & missing own pool ---
run_workflow_scenario "empty flows list fails" 1 \
  'saas-cell-1:.*flows is empty' \
  'for c in saas-cell-1 saas-cell-2; do
python3 -I - "$SCENARIO_DIR/cells/$c.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flows"] = []
open(p, "w").write(json.dumps(d))
PY
done'

run_workflow_scenario "loaded flow missing cell own pool fails" 1 \
  'saas-cell-1:.*pools does not include pool saas' \
  'for c in saas-cell-1 saas-cell-2; do
python3 -I - "$SCENARIO_DIR/cells/$c.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flows"][0]["pools"] = ["desktop"]
open(p, "w").write(json.dumps(d))
PY
done'

# --- Container restarted mid-read & multiple containers ---
run_workflow_scenario "container restarted mid-read fails with fixed message" 1 \
  'desktop-cell-1: container changed while reading' \
  'cat > "$SCENARIO_DIR/cells/desktop-cell-1.ps_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
mode="$1"; cell="$2"
if [ "$mode" != "q" ]; then cat "$SCENARIO_DIR/cells/$cell.image"; exit 0; fi
cfile="$SCENARIO_DIR/cells/desktop-cell-1.ps_count"
n=0; [ -f "$cfile" ] && n="$(cat "$cfile")"; n=$((n + 1)); echo "$n" > "$cfile"
if [ "$n" -eq 1 ]; then echo "cid-desktop-cell-1"; else echo "cid-desktop-cell-1-new"; fi
EOF
chmod +x "$SCENARIO_DIR/cells/desktop-cell-1.ps_hook"'

run_workflow_scenario "multiple running containers fails with fixed message" 1 \
  'desktop-cell-1: multiple running containers' \
  'printf "cid-desktop-cell-1\ncid-desktop-cell-1-dup\n" > "$SCENARIO_DIR/cells/desktop-cell-1.cid"'

# --- Empty RepoDigests, image_id comparison, failed inspect, Int64 seq ---
run_workflow_scenario "empty RepoDigests prints digest=<unknown> and passes" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=<unknown> engine_version=27$" \
  'for c in desktop-cell-1 desktop-cell-2; do : > "$SCENARIO_DIR/cells/$c.digests"; done'

run_workflow_scenario "empty RepoDigests still catches differing image_id within pool" 1 \
  'pool desktop: desktop-cell-1 and desktop-cell-2 differ \(image_id\)' \
  'for c in desktop-cell-1 desktop-cell-2; do : > "$SCENARIO_DIR/cells/$c.digests"; done
printf "%s\n" "'"$img_id_other"'" > "$SCENARIO_DIR/cells/desktop-cell-2.imgid"'

run_workflow_scenario "failed docker image inspect fails" 1 \
  'saas-cell-1:.*digest' \
  'printf "%s\n" "'"$img_id_other"'" > "$SCENARIO_DIR/cells/saas-cell-1.imgid"
: > "$SCENARIO_DIR/cells/saas-cell-1.inspect_fail"'

run_workflow_scenario "positive Int64 max seq passes" 0 \
  'seq=9223372036854775807' \
  'for c in saas-cell-1 saas-cell-2; do
python3 -I - "$SCENARIO_DIR/cells/$c.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["seq"] = (1 << 63) - 1
open(p, "w").write(json.dumps(d))
PY
done'

# --- Must 7: Reliable retry test (generous budget, poll 0) + no retry when another error exists ---
run_workflow_scenario "checked_at null retries and passes when second attempt completes" 0 \
  'checked_at=2026-12-26T10:00:10\+00:00' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
if [ "${SSH_CALL_NUM:-1}" -eq 1 ]; then
  python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
d = json.loads(open(sys.argv[1]).read())
d["flow_store"]["checked_at"] = None
print(json.dumps(d))
PY
else
  cat "$SCENARIO_DIR/cells/saas-cell-1.manifest"
fi
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"' \
  15 0 30 15
[ "$(cat "$LAST_SDIR/ssh_calls")" = "2" ] || fail "expected 2 ssh attempts on transient checked_at null"

# Mutation killer: pendingerrors (must NOT retry when another error also exists)
run_workflow_scenario "checked_at null with another error fails immediately without retry" 1 \
  'flow_store\.last_failure is store_empty' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["checked_at"] = None
d["flow_store"]["last_failure"] = "store_empty"
open(p, "w").write(json.dumps(d))
PY' \
  15 0 30 15
[ "$(cat "$LAST_SDIR/ssh_calls")" = "1" ] || fail "must not retry when another error exists alongside checked_at null"

# --- Pool comparison catches engine_version and calls differences ---
run_workflow_scenario "differing engine_version in same pool fails" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(engine_version\)' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-2.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["engine_version"] = 26
open(p, "w").write(json.dumps(d))
PY'

run_workflow_scenario "differing calls in same pool fails" 1 \
  'pool desktop: desktop-cell-1 and desktop-cell-2 differ \(flows\)' \
  'python3 -I - "$SCENARIO_DIR/cells/desktop-cell-2.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
for f in d["flows"]:
    if f["flow_id"] == "desktop-coding":
        f["calls"]["desktop-debug"] = "^1.1.0"
open(p, "w").write(json.dumps(d))
PY'

# --- Oversized manifest capped at 1 MiB + 1 byte before base64 (kills cap mutation) ---
run_workflow_scenario "oversized (>1 MiB) valid JSON manifest capped at 1048577 bytes and rejected" 1 \
  'saas-cell-1: manifest could not be read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" "$SCENARIO_DIR/bytes_written" <<'"'"'PY'"'"'
import os, sys
base = open(sys.argv[1], "rb").read()
out = open(sys.argv[2], "w")
chunk = b" " * 65536
written = 0
try:
    for _ in range(32):  # 2 MiB total
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
        written += len(chunk)
    sys.stdout.buffer.write(base)
    sys.stdout.buffer.flush()
    written += len(base)
except BrokenPipeError:
    devnull = os.open(os.devnull, os.O_WRONLY)
    os.dup2(devnull, 1)
    os.close(devnull)
finally:
    out.write(str(written))
    out.close()
PY
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'
# Verify remote head -c stopped reading well below 1.6 MiB (catches cap raised to 2000000)
if [ ! -f "$LAST_SDIR/bytes_written" ]; then
  fail "oversized response test did not record bytes_written"
else
  bw="$(cat "$LAST_SDIR/bytes_written")"
  if [[ ! "$bw" =~ ^[0-9]+$ ]] || [ "$bw" -le 0 ]; then
    fail "oversized response test recorded invalid bytes_written: '$bw'"
  elif [ "$bw" -gt 1400000 ]; then
    fail "remote size cap did not stop reading near 1 MiB (writer pushed $bw bytes)"
  fi
fi

# ============================================================================
# Part 2: Direct parser unit tests
# ============================================================================

healthy4="$(row desktop-cell-1 desktop "$image" "$digest" "$desktop_manifest_1")
$(row desktop-cell-2 desktop "$image" "$digest" "$desktop_manifest_2")
$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$saas_manifest_2")"

expect_parser "all four cells healthy" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=$digest engine_version=27$" \
  "$healthy4" "${all[@]}"
if grep -qE 'requires_engine|called_by|cell_version|manifest_version|protocol_versions' <<<"$LAST_OUT"; then
  fail "healthy4: disallowed manifest fields were printed"
fi

extra_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["extra_top"] = "EXTRA_TOP_VALUE"
d["flow_store"]["extra_store"] = "EXTRA_STORE_VALUE"
d["flows"][0]["extra_flow"] = "EXTRA_FLOW_VALUE"
d["flows"][0]["extra_field_a"] = "EXTRA_VALUE_A"
d["flow_store"]["left_out"] = [{
  "flow_id": "research",
  "version": "2.0.0",
  "reason": "needs_engine_above_caller",
  "detail": "DETAIL_MUST_NOT_APPEAR",
  "extra_left": "EXTRA_LEFT_VALUE"
}]
print(json.dumps(d))
' "$saas_manifest_1")"

expect_parser "left_out present and unknown fields + detail never printed" 0 \
  '^  left_out research 2\.0\.0 reason=needs_engine_above_caller$' \
  "$(row saas-cell-1 saas "$image" "$digest" "$extra_manifest")" saas-cell-1=saas
for forbidden in EXTRA_TOP_VALUE EXTRA_STORE_VALUE EXTRA_FLOW_VALUE EXTRA_VALUE_A DETAIL_MUST_NOT_APPEAR EXTRA_LEFT_VALUE extra_top extra_store extra_flow extra_field_a detail extra_left; do
  if grep -qF -- "$forbidden" <<<"$LAST_OUT"; then
    fail "unknown/disallowed field printed: $forbidden"
  fi
done

# Must 5: Contradictory lists fail (duplicate loaded flow@ver; loaded + left_out overlap);
# multiple reasons for one left_out version are allowed.
dup_loaded_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flows"].append(dict(d["flows"][0], sha256=sys.argv[2]))
print(json.dumps(d))
' "$saas_manifest_1" "$sha_c")"
expect_parser "Must 5: duplicate loaded flow@version fails" 1 \
  'duplicates a loaded flow version' \
  "$(row saas-cell-1 saas "$image" "$digest" "$dup_loaded_manifest")" saas-cell-1=saas

overlap_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["left_out"] = [{"flow_id": "research", "version": "1.1.0", "reason": "invalid_sub_flow"}]
print(json.dumps(d))
' "$saas_manifest_1")"
expect_parser "Must 5: same flow@version in both flows and left_out fails" 1 \
  'appears in both flows and left_out' \
  "$(row saas-cell-1 saas "$image" "$digest" "$overlap_manifest")" saas-cell-1=saas

overlap_masked_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flows"].append({"flow_id": "private-overlap", "version": "1.0.0", "pools": ["saas"], "sha256": sys.argv[2], "calls": {}})
d["flow_store"]["left_out"] = [{"flow_id": "private-overlap", "version": "1.0.0", "reason": "invalid_sub_flow"}]
print(json.dumps(d))
' "$saas_manifest_1" "$sha_c")"
expect_parser "Must 5: masked flow@version in both flows and left_out fails without leaking name" 1 \
  'appears in both flows and left_out' \
  "$(row saas-cell-1 saas "$image" "$digest" "$overlap_masked_manifest")" saas-cell-1=saas
if grep -qF 'private-overlap' <<<"$LAST_OUT"; then fail "Must 5: private overlap name leaked"; fi

multi_reason_left_out="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["left_out"] = [
  {"flow_id": "research", "version": "2.0.0", "reason": "invalid_sub_flow"},
  {"flow_id": "research", "version": "2.0.0", "reason": "needs_engine_above_caller"},
]
print(json.dumps(d))
' "$saas_manifest_1")"
expect_parser "Must 5: multiple reasons for one left_out version pass" 0 \
  'left_out research 2\.0\.0 reason=needs_engine_above_caller' \
  "$(row saas-cell-1 saas "$image" "$digest" "$multi_reason_left_out")" saas-cell-1=saas

# Small: malformed duplicate flow entry must NOT crash with Python traceback
malformed_dup_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flows"].append(dict(d["flows"][0], pools=None))
print(json.dumps(d))
' "$saas_manifest_1")"
expect_parser "malformed duplicate flow entry does not raise Python traceback" 1 \
  'flows\[1\]\.pools is invalid \(<null>\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$malformed_dup_manifest")" saas-cell-1=saas
if grep -qF 'Traceback' <<<"$LAST_OUT"; then fail "malformed duplicate raised Python traceback"; fi

# Must 1: unexpected cell & wrong pool errors must NOT print the unexpected cell or pool name
expect_parser "missing cell" 1 'saas-cell-2: no answer was collected' \
  "$(head -n 3 <<<"$healthy4")" "${all[@]}"
grep -q '^cell=desktop-cell-1 ' <<<"$LAST_OUT" || fail "missing cell: did not print collected cells"

expect_parser "duplicate cell" 1 'desktop-cell-1: reported more than once' \
  "$healthy4
$(head -n 1 <<<"$healthy4")" "${all[@]}"
expect_parser "Must 1: unexpected cell name not echoed in error" 1 'an unexpected cell \(row 5\)' \
  "$healthy4
$(row secret-unlisted-cell desktop "$image" "$digest" "$desktop_manifest_1")" "${all[@]}"
if grep -qF 'secret-unlisted-cell' <<<"$LAST_OUT"; then fail "Must 1: unexpected cell name echoed"; fi

expect_parser "Must 1: wrong pool name not echoed in error" 1 'saas-cell-1: collected pool does not match expected pool saas' \
  "$(row saas-cell-1 fixture-bad-pool "$image" "$digest" "$saas_manifest_1")" saas-cell-1=saas
if grep -qF 'fixture-bad-pool' <<<"$LAST_OUT"; then fail "Must 1: unexpected pool name echoed"; fi

diff_flow_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flows"][0]["sha256"] = sys.argv[2]
print(json.dumps(d))
' "$desktop_manifest_2" "$sha_c")"
expect_parser "differing cells in same pool (flow hash)" 1 \
  'pool desktop: desktop-cell-1 and desktop-cell-2 differ \(flows\)' \
  "$(row desktop-cell-1 desktop "$image" "$digest" "$desktop_manifest_1")
$(row desktop-cell-2 desktop "$image" "$digest" "$diff_flow_manifest")" \
  desktop-cell-1=desktop desktop-cell-2=desktop

diff_seq_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["seq"] = 174
print(json.dumps(d))
' "$saas_manifest_2")"
expect_parser "differing cells in same pool (seq)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(store\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$diff_seq_manifest")" \
  saas-cell-1=saas saas-cell-2=saas

expect_parser "differing cells in same pool (image/digest)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(image, digest\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image_other" "$digest_other" "$saas_manifest_2")" \
  saas-cell-1=saas saas-cell-2=saas

expect_parser "differing cells in same pool (left_out)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(left_out\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$extra_manifest")" \
  saas-cell-1=saas saas-cell-2=saas

expect_parser "empty manifest (-)" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" "")" saas-cell-1=saas
expect_parser "invalid base64" 1 'saas-cell-1: manifest could not be read' \
  "$(row_raw_b64 saas-cell-1 saas "$image" "$digest" 'not!valid!b64!RAW_MARKER')" saas-cell-1=saas
if grep -qF 'RAW_MARKER' <<<"$LAST_OUT"; then fail "invalid base64 leaked raw text"; fi

expect_parser "half / truncated JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '{"engine_version":27,"raw":"HALF_BODY_MARKER')" saas-cell-1=saas
if grep -qF 'HALF_BODY_MARKER' <<<"$LAST_OUT"; then fail "half JSON leaked raw body"; fi

expect_parser "non-object JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '["RAW_ARRAY_MARKER"]')" saas-cell-1=saas
if grep -qF 'RAW_ARRAY_MARKER' <<<"$LAST_OUT"; then fail "non-object JSON leaked raw body"; fi

expect_parser "malformed TSV row (4 of 10 fields)" 1 'collected row is malformed' \
  "$(printf 'saas-cell-1\tsaas\tok\t%s' "$image")" saas-cell-1=saas

expect_parser "valid read_secs numbers printed" 0 '^  read_secs first=12 second=30$' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1" ok "$img_id" "$saas_manifest_1" 12 30)" saas-cell-1=saas

for bad_sec in "-" "-1" "01" "1.5" "30s" "hostile-secret-val" "1000000"; do
  expect_parser "invalid read_secs ($bad_sec) rejected without echo" 1 'read1_secs is invalid \(<string>\)' \
    "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1" ok "$img_id" "$saas_manifest_1" "$bad_sec" 0)" saas-cell-1=saas
  if grep -qF "hostile-secret-val" <<<"$LAST_OUT"; then
    fail "invalid read_secs leaked raw hostile value"
  fi
  expect_parser "invalid second read_secs ($bad_sec) rejected without echo" 1 'read2_secs is invalid \(<string>\)' \
    "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1" ok "$img_id" "$saas_manifest_1" 0 "$bad_sec")" saas-cell-1=saas
  if grep -qF "hostile-secret-val" <<<"$LAST_OUT"; then
    fail "invalid second read_secs leaked raw hostile value"
  fi
done

expect_parser "unreadable manifest still prints validated read_secs" 1 '^  read_secs first=30 second=30$' \
  "$(row saas-cell-1 saas "$image" "$digest" "" ok "$img_id" "" 30 30)" saas-cell-1=saas

# Direct parser checks for first vs second manifest differences and validation
m2_engine="$(python3 -I -c 'import json,sys; d=json.loads(sys.argv[1]); d["engine_version"]=28; print(json.dumps(d))' "$saas_manifest_1")"
expect_parser "second read parser: engine_version change between reads fails" 1 'changed_during_read \(engine_version\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1" ok "$img_id" "$m2_engine")" saas-cell-1=saas

m2_leftout="$(python3 -I -c 'import json,sys; d=json.loads(sys.argv[1]); d["flow_store"]["left_out"]=[{"flow_id":"research","version":"2.0.0","reason":"invalid_sub_flow"}]; print(json.dumps(d))' "$saas_manifest_1")"
expect_parser "second read parser: left_out change between reads fails" 1 'changed_during_read \(left_out\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1" ok "$img_id" "$m2_leftout")" saas-cell-1=saas

m1_hostile="$(python3 -I -c 'import json,sys; d=json.loads(sys.argv[1]); d["flow_store"]["commit"]="::error::INJ_FIRST_READ"; print(json.dumps(d))' "$saas_manifest_1")"
expect_parser "second read parser: hostile first reading with valid second reading fails without leaking value" 1 'first reading invalid' \
  "$(row saas-cell-1 saas "$image" "$digest" "$m1_hostile" ok "$img_id" "$saas_manifest_1")" saas-cell-1=saas
if grep -qF 'INJ_FIRST_READ' <<<"$LAST_OUT"; then fail "second read parser: hostile first reading value leaked"; fi

missing_seq_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["seq"] = None
print(json.dumps(d))
' "$saas_manifest_1")"
expect_parser "missing seq (null)" 1 'saas-cell-1:.*flow_store\.seq' \
  "$(row saas-cell-1 saas "$image" "$digest" "$missing_seq_manifest")" saas-cell-1=saas
grep -q 'seq=<null>' <<<"$LAST_OUT" || fail "missing seq should print <null>"

overflow_seq_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["seq"] = 1 << 63
print(json.dumps(d))
' "$saas_manifest_1")"
expect_parser "overflow Int64 seq fails" 1 'saas-cell-1:.*flow_store\.seq' \
  "$(row saas-cell-1 saas "$image" "$digest" "$overflow_seq_manifest")" saas-cell-1=saas

long_str="$(python3 -I -c 'print("a" * 300)')"
hostile_manifest="$(python3 -I -c '
import json, sys
long_s = sys.argv[1]
d = {
  "engine_version": "27",
  "flow_store": {
    "channel": "prod\n::error::INJ_NL",
    "seq": True,
    "commit": "::error::INJ_CMD",
    "checked_at": "2026-12-26T10:00:00Z%0A::error::INJ_PCT",
    "last_failure": "::error::INJ_FAIL",
    "left_out": [
      {
        "flow_id": long_s,
        "version": 123,
        "reason": "bad\nreason",
        "detail": "INJ_DETAIL"
      }
    ]
  },
  "flows": [
    {
      "flow_id": "::warning::INJ_FLOW",
      "version": ["1.0.0"],
      "sha256": "not-a-sha%0A",
      "pools": ["saas", "::notice::INJ_POOL"],
      "calls": {
        "bad\n::error::INJ_CALL_KEY": "^1.0.0",
        "desktop-debug": "%0A::error::INJ_CALL_VAL"
      }
    }
  ]
}
print(json.dumps(d))
' "$long_str")"

expect_parser "hostile values in manifest + image/digest" 1 \
  'cell=saas-cell-1 pool=saas image=<string> digest=<string> engine_version=<string>' \
  "$(row saas-cell-1 saas 'ghcr.io/x:tag%0A::error::INJ_IMG' 'sha256:bad::error::INJ_DIG' "$hostile_manifest")" saas-cell-1=saas
grep -qF 'store channel=<string> seq=<boolean> commit=<string> checked_at=<string> last_failure=<string>' <<<"$LAST_OUT" \
  || fail "hostile store values not replaced by type names"
grep -qF 'flow <string> <array> sha256=<string> pools=[<string>,saas] calls={<string>:^1.0.0,desktop-debug:<string>}' <<<"$LAST_OUT" \
  || fail "hostile flow values not replaced by type names"
grep -qF 'left_out <string> <number> reason=<string>' <<<"$LAST_OUT" \
  || fail "hostile left_out values not replaced by type names"
for marker in INJ_NL INJ_CMD INJ_PCT INJ_FAIL INJ_DETAIL INJ_FLOW INJ_POOL INJ_CALL_KEY INJ_CALL_VAL INJ_IMG INJ_DIG "$long_str"; do
  if grep -qF -- "$marker" <<<"$LAST_OUT"; then
    fail "hostile value leaked into output: $marker"
  fi
done

wrong_containers="$(cat <<'JSON'
{
  "engine_version": 27.5,
  "flow_store": ["not-an-object"],
  "flows": {"not": "an-array"}
}
JSON
)"
expect_parser "wrong container types" 1 'engine_version=<number>' \
  "$(row saas-cell-1 saas "$image" "$digest" "$wrong_containers")" saas-cell-1=saas
grep -q '  store <array>' <<<"$LAST_OUT" || fail "wrong flow_store type not printed as <array>"
grep -q '  flows <object>' <<<"$LAST_OUT" || fail "wrong flows type not printed as <object>"

# ============================================================================
# Part 3: Allowlist completeness + strict PUBLIC_DEFINITION_IDS parser checks
# ============================================================================
echo "--- allowlist & PUBLIC_DEFINITION_IDS checks"
python3 -I - "$parser" "$TMP_ROOT" <<'PY' || fail "allowlist or PUBLIC_DEFINITION_IDS checks failed"
import runpy, shutil, sys
from pathlib import Path

parser_path = Path(sys.argv[1])
tmp_dir = Path(sys.argv[2]) / "id_check"
tmp_dir.mkdir(exist_ok=True)
mod = runpy.run_path(str(parser_path))

# Mutation killer: noreason (exact expected allowlists from engine 7b9904a13)
expected_pools = frozenset({"desktop", "saas"})
expected_channels = frozenset({"production", "staging"})
expected_failures = frozenset({
    "store_unreachable", "store_access_denied", "store_empty", "store_not_configured",
    "index_malformed", "bad_signature", "wrong_store", "index_went_back",
    "index_changed_without_new_number", "definition_missing", "wrong_hash",
    "cell_error", "store_not_checked_yet", "not_in_store", "no_valid_version",
})
expected_reasons = frozenset({
    "unreadable", "schema", "unknown_activity", "loosened_floor",
    "requires_engine_too_low", "needs_newer_engine", "requires_engine_mismatch",
    "invalid_catalog_spec", "invalid_refusal_routes", "invalid_until_answered",
    "invalid_sub_flow", "sub_flow_needs_higher_engine", "needs_engine_above_caller",
    "does_not_load",
})
assert mod.get("KNOWN_POOLS") == expected_pools, f"KNOWN_POOLS mismatch: {mod.get('KNOWN_POOLS')}"
assert mod["KNOWN_CHANNELS"] == expected_channels, f"KNOWN_CHANNELS mismatch: {mod['KNOWN_CHANNELS']}"
assert mod["KNOWN_FAILURE_CODES"] == expected_failures, f"KNOWN_FAILURE_CODES mismatch: {mod['KNOWN_FAILURE_CODES'] ^ expected_failures}"
assert mod["KNOWN_LEFT_OUT_REASONS"] == expected_reasons, f"KNOWN_LEFT_OUT_REASONS mismatch: {mod['KNOWN_LEFT_OUT_REASONS'] ^ expected_reasons}"

# Small: strict PUBLIC_DEFINITION_IDS block checks (exactly one block, target name, no kwargs)
shutil.copy(parser_path, tmp_dir / "cell-flow-lists.py")
unexp_src = Path("deploy/hetzner/unexpected-runs.sh").read_text(encoding="utf-8")
unexp_dst = tmp_dir / "unexpected-runs.sh"
loader = runpy.run_path(str(tmp_dir / "cell-flow-lists.py"))["load_public_definition_ids"]

begin = "# BEGIN PUBLIC_DEFINITION_IDS\n"
end = "# END PUBLIC_DEFINITION_IDS\n"

unexp_dst.write_text(unexp_src, encoding="utf-8")
loaded = loader()
assert "research" in loaded and len(loaded) >= 100

bad_cases = [
    ("missing block", unexp_src.replace(begin, "")),
    ("missing end", unexp_src.replace(end, "")),
    ("wrong target", unexp_src.replace("PUBLIC_DEFINITION_IDS = frozenset", "OTHER_NAMES = frozenset")),
    ("duplicate block", begin + 'PUBLIC_DEFINITION_IDS = frozenset({"fixture-unlisted"})\n' + end + unexp_src),
    ("extra statement", unexp_src.replace(end, "x = 2\n" + end)),
    ("nonliteral", unexp_src.replace('"research",', '"research".upper(),')),
    ("extra keyword", unexp_src.replace("})\n" + end, "}, invalid=True)\n" + end)),
]
for label, content in bad_cases:
    unexp_dst.write_text(content, encoding="utf-8")
    try:
        loader()
    except Exception:
        pass
    else:
        raise AssertionError(f"PUBLIC_DEFINITION_IDS loader wrongly accepted: {label}")

print("allowlist and PUBLIC_DEFINITION_IDS checks passed")
PY

# ============================================================================
# Part 4: Workflow structural checks (strict YAML permission & secret checks)
# ============================================================================
echo "--- workflow structural checks"
python3 -I - "$workflow" <<'PY' || fail "workflow structural checks failed"
import re, sys

path = sys.argv[1]
text = open(path, encoding="utf-8").read()

on_match = re.search(r"(?ms)^on:\n(.*?)(?=^\S|\Z)", text)
assert on_match, "missing on: block"
on_lines = [l for l in on_match.group(1).splitlines() if l.strip() and not l.strip().startswith("#")]
assert on_lines == ["  workflow_dispatch:"], f"unexpected on: block: {on_lines!r}"

assert re.search(r"(?m)^permissions:\s*\{\}\s*$", text), "missing top-level permissions: {}"
perm_blocks = re.findall(r"(?ms)^([ ]*)permissions:(.*?)(?=^\1\S|\Z)", text)
assert len(perm_blocks) == 2, f"expected exactly 2 permissions blocks (workflow + job), got {len(perm_blocks)}"
top_p = perm_blocks[0][1].strip()
assert top_p == "{}", f"top-level permissions must be {{}}, got {top_p!r}"
job_p_lines = [l.strip() for l in perm_blocks[1][1].splitlines() if l.strip() and not l.strip().startswith("#")]
assert job_p_lines == ["contents: read"], f"job permissions must be ONLY contents: read, got {job_p_lines!r}"
assert not re.search(r"(?i):\s*write\b", text), "write permission is forbidden anywhere in workflow"

assert re.search(r"(?ms)^concurrency:\n  group:\s*cell-flow-lists\n  cancel-in-progress:\s*false\s*$", text), "missing concurrency block"
assert re.search(r"(?m)^    environment:\s*production\s*$", text), "missing environment: production"
assert re.search(r"(?m)^    timeout-minutes:\s*[0-9]+\s*$", text), "missing timeout-minutes"
tm_m = re.search(r"(?m)^    timeout-minutes:\s*([0-9]+)\s*$", text)
assert tm_m, "missing timeout-minutes"
job_timeout_min = int(tm_m.group(1))
m_try = re.search(r'(?m)^\s*manifest_max_time=([0-9]+)\s*$', text)
assert m_try and int(m_try.group(1)) == 30, f"expected manifest_max_time=30, got {m_try.group(1) if m_try else None}"
manifest_max_time = int(m_try.group(1))
m_call = re.search(r'CELL_FLOW_LISTS_CALL_TIMEOUT_SECS:-([0-9]+)\}', text)
m_retry = re.search(r'CELL_FLOW_LISTS_RETRY_SECS:-([0-9]+)\}', text)
m_poll = re.search(r'CELL_FLOW_LISTS_POLL_SECS:-([0-9]+)\}', text)
m_step = re.search(r'CELL_FLOW_LISTS_STEP_BUDGET_SECS:-([0-9]+)\}', text)
assert all((m_call, m_retry, m_poll, m_step)), "missing budget defaults in workflow"
call_max, retry_secs, poll_secs, step_budget = (int(m.group(1)) for m in (m_call, m_retry, m_poll, m_step))
worst_single_call = 4 * 2 * manifest_max_time + 30
assert call_max >= worst_single_call, f"call_max ({call_max}s) < 4 cells x 2 reads x {manifest_max_time}s + 30s overhead ({worst_single_call}s)"
worst_step = call_max + retry_secs + poll_secs
assert step_budget >= worst_step, f"step_budget ({step_budget}s) < call_max + retry_secs + poll_secs ({worst_step}s)"
assert job_timeout_min * 60 >= step_budget + 5 + 60, f"job timeout-minutes ({job_timeout_min}m) too small for step_budget ({step_budget}s) + grace + margin"
assert re.search(r"(?m)^    if:\s*github\.ref == 'refs/heads/main'\s*$", text), "missing job ref guard"
assert not re.search(r"(?m)^    env:\s*$", text), "job-wide env: is not allowed"

steps_match = re.search(r"(?ms)^    steps:\n(.*)\Z", text)
assert steps_match, "missing steps:"
step_blocks = re.split(r"(?m)^      - ", steps_match.group(1))[1:]
assert len(step_blocks) >= 3, f"expected >= 3 steps, got {len(step_blocks)}"
first_step = step_blocks[0]
assert "refs/heads/main" in first_step and "GITHUB_REF" in first_step, "first step must check GITHUB_REF == refs/heads/main"
assert "secrets." not in first_step, "first step must not reference any secret"
assert "actions/checkout" not in first_step, "first step must run before checkout"

checkout_steps = [b for b in step_blocks if "actions/checkout@" in b]
assert len(checkout_steps) == 1, f"expected 1 checkout step, got {len(checkout_steps)}"
assert re.search(r"actions/checkout@[0-9a-f]{40}\b", checkout_steps[0]), "actions/checkout must be pinned by full 40-hex SHA"
assert re.search(r"persist-credentials:\s*false\b", checkout_steps[0]), "checkout must set persist-credentials: false"

for m in re.finditer(r"uses:\s*([^\s#]+)", text):
    ref = m.group(1)
    assert re.search(r"@[0-9a-f]{40}\Z", ref), f"unpinned action: {ref}"

expected_secrets = {
    "HETZNER_HOST",
    "HETZNER_SSH_USER",
    "HETZNER_SSH_PORT",
    "HETZNER_SSH_PRIVATE_KEY",
    "HETZNER_SSH_HOST_KEY",
}
found_secrets = set(re.findall(r"secrets\.([A-Z0-9_]+)", text))
assert found_secrets == expected_secrets, f"secrets mismatch: got {sorted(found_secrets)}, want {sorted(expected_secrets)}"
steps_with_secrets = [i for i, b in enumerate(step_blocks) if "secrets." in b]
assert len(steps_with_secrets) == 1, f"secrets must appear in only one step, found in steps {steps_with_secrets}"

assert "select(.value.environment.CELL_ID != null)" in text, "workflow must discover all cells via CELL_ID inventory expression"
assert len(re.findall(r"\btimeout\s+-k\s+[0-9]+\b", text)) >= 3, "workflow must wrap the step, ssh and the remote script in timeout with kill grace"
assert "timeout -k 5 $call_timeout bash -s" in text, "the remote script must have its own deadline"
remote_match = re.search(r"<<'REMOTE'[^\n]*\n(.*?)\n\s*REMOTE", text, re.S)
assert remote_match, "missing REMOTE heredoc"
remote = remote_match.group(1)
assert re.search(r"\bhead\s+-c\s+1048577\b", remote), "REMOTE script must cap manifest size at 1048577 bytes with head -c before base64"
assert re.search(r"\bhead\s+-c\s+8193\b", remote), "REMOTE script must cap digest list size at 8193 bytes with head -c before base64"
for forbidden in [
    r"\bcompose\b.*\b(up|down|restart|stop|start|pull|rm|build)\b",
    r"\bflock\b",
    r"\bdeploy\.lock\b",
    r"\b(tee|mv|cp|rm|chmod|chown|mkdir|touch)\b",
    r"(^|[^0-9&])>(?!&|/dev/null)",
]:
    assert not re.search(forbidden, remote), f"forbidden write/mutating pattern in REMOTE script: {forbidden}"

print("workflow structural checks passed")
PY

if command -v yq >/dev/null 2>&1; then
  listed="$(yq -r '.services | to_entries | .[] | select(.value.environment.CELL_ID != null) | .key + "=" + .value.environment.CELL_POOL' \
    deploy/docker-compose.cells.yml | tr '\n' ' ')"
  echo "--- cells in the compose file: $listed"
  [ "$listed" = "${all[*]} " ] || fail "compose cells: $listed"
elif [ -n "${CI:-}" ]; then
  fail "yq is needed in CI"
else
  echo "--- yq not installed: the compose cell list is checked in CI only"
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all cell flow list checks passed"
