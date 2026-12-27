#!/usr/bin/env bash
# Tests deploy/hetzner/cell-flow-lists.py and .github/workflows/cell-flow-lists.yml
# (both parser unit cases and end-to-end execution of the workflow's real shell blocks
# with local ssh/docker stand-ins).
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
sha_d="dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
all=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
failures=0

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
b64() { if [ -n "$1" ]; then printf '%s' "$1" | base64 | tr -d '\n'; else printf -- '-'; fi; }
row() {
  # row <cell> <pool> <image> <digest> <manifest_json> [status=ok] [image_id=$img_id]
  local st="${6:-ok}" iid="${7:-$img_id}"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$st" "$3" "$iid" "$4" "$(b64 "$5")"
}
row_raw_b64() {
  printf '%s\t%s\tok\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$img_id" "$4" "$5"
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

# Helper to run the real collect step with a local ssh + docker stand-in.
# Scenarios are configured via SCENARIO_DIR containing JSON/files read by fake docker/ssh.
run_workflow_scenario() {
  local name="$1" want="$2" pattern="$3" scenario_script="$4"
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
# Parse services with CELL_ID and CELL_POOL from deploy/docker-compose.cells.yml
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

  # On macOS, wrap base64 so -w0 works when running the Linux remote script locally.
  if ! printf 'x' | base64 -w0 >/dev/null 2>&1; then
    cat > "$fbin/base64" <<'B64'
#!/usr/bin/env bash
if [ "${1:-}" = "-w0" ]; then shift; /usr/bin/base64 "$@" | tr -d '\n'; else /usr/bin/base64 "$@"; fi
B64
    chmod +x "$fbin/base64"
  fi

  # Default state files for all 4 cells
  mkdir -p "$sdir/cells"
  printf '%s' "$desktop_manifest_1" > "$sdir/cells/desktop-cell-1.manifest"
  printf '%s' "$desktop_manifest_2" > "$sdir/cells/desktop-cell-2.manifest"
  printf '%s' "$saas_manifest_1" > "$sdir/cells/saas-cell-1.manifest"
  printf '%s' "$saas_manifest_2" > "$sdir/cells/saas-cell-2.manifest"
  for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    printf '%s\n' "cid-$c" > "$sdir/cells/$c.cid"
    printf '%s\n' "$image" > "$sdir/cells/$c.image"
    printf '%s\n' "$img_id" > "$sdir/cells/$c.imgid"
    printf '%s\n' "ghcr.io/tam-ma/tamma-elsa@$digest" > "$sdir/cells/$c.digests"
  done

  # Fake docker stand-in recording every call and supporting compose ps, inspect, image inspect, exec, compose exec
  cat > "$fbin/docker" <<'DOCKER'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$SCENARIO_DIR/docker.log"
if [ "${1:-}" = "compose" ]; then
  shift
  # Skip -f <file>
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
    # Record compose exec (used by f594caf)
    shift # -T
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
  if [[ "$fmt" == *"Config.Image"* ]]; then
    cat "$SCENARIO_DIR/cells/$cell.image"
  elif [[ "$fmt" == *".Image"* ]]; then
    cat "$SCENARIO_DIR/cells/$cell.imgid"
  fi
  exit 0
elif [ "${1:-}" = "image" ] && [ "${2:-}" = "inspect" ]; then
  shift 2
  fmt=""
  while [ "${1:-}" = "--format" ]; do fmt="$2"; shift 2; done
  iid="$1"
  # Find cell matching this image id (or fallback to desktop-cell-1)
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

  # Default fake ssh: runs the remote script locally with fake docker in PATH
  cat > "$fbin/ssh" <<'SSH'
#!/usr/bin/env bash
set -euo pipefail
if [ -f "$SCENARIO_DIR/ssh_hook" ]; then
  exec bash "$SCENARIO_DIR/ssh_hook" "$@"
fi
# Last argument is the remote command ("CELLS='...' bash -s")
remote_cmd="${!#}"
script="$(cat)"
script="${script//cd \/opt\/tamma-brain\/deploy/cd \"$SCENARIO_DIR/deploy\"}"
count_file="$SCENARIO_DIR/ssh_calls"
n=0
[ -f "$count_file" ] && n="$(cat "$count_file")"
n=$((n + 1))
echo "$n" > "$count_file"
export SSH_CALL_NUM="$n"
printf '%s\n' "$script" | eval "$remote_cmd"
SSH
  chmod +x "$fbin/ssh"

  # Apply scenario customization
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
    CELL_FLOW_LISTS_RETRY_SECS="1" \
    CELL_FLOW_LISTS_POLL_SECS="1" \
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

# --- Finding 7: Ref guard shell step actually runs (and reversing it fails) ---
echo "--- [workflow] Finding 7: ref guard execution"
if ! GITHUB_REF="refs/heads/main" bash "$STEP_REF_GUARD"; then
  fail "ref guard rejected refs/heads/main"
fi
if GITHUB_REF="refs/heads/ci/read-cell-flow-lists" bash "$STEP_REF_GUARD" >/dev/null 2>&1; then
  fail "ref guard accepted non-main branch"
fi
if env -u GITHUB_REF bash "$STEP_REF_GUARD" >/dev/null 2>&1; then
  fail "ref guard accepted unset GITHUB_REF"
fi

# --- Healthy end-to-end 4 cells via workflow shell block ---
run_workflow_scenario "healthy 4 cells end-to-end" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=$digest engine_version=27$" \
  ""
for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
  grep -qE "^cell=$c " <<<"$LAST_OUT" || fail "healthy e2e: missing $c"
done
# Finding 4: must use docker exec <cid>, never docker compose exec
grep -q '^DOCKER_EXEC:cid-desktop-cell-1:' "$LAST_SDIR/exec.log" \
  || fail "Finding 4: workflow did not run docker exec on resolved container id"
if grep -q '^COMPOSE_EXEC:' "$LAST_SDIR/exec.log"; then
  fail "Finding 4: workflow used docker compose exec instead of docker exec <cid>"
fi
# Finding 7: must request /internal/brain/v1/manifest, not /health
grep -q 'http://localhost:8080/internal/brain/v1/manifest' "$LAST_SDIR/exec.log" \
  || fail "Finding 7: workflow did not request /internal/brain/v1/manifest"
if grep -q '/internal/brain/v1/health' "$LAST_SDIR/exec.log"; then
  fail "Finding 7: workflow requested /health instead of /manifest"
fi
# Finding 6: must print scope note that output covers only what manifest reports
grep -qiE '^note:.*manifest' <<<"$LAST_OUT" \
  || fail "Finding 6: missing note explaining output covers only what manifest reports"

# --- Finding 1: SSH stderr must NOT reach public logs ---
run_workflow_scenario "Finding 1: failing ssh stderr suppressed" 255 \
  'SSH collection failed \(exit 255\)' \
  'cat > "$SCENARIO_DIR/ssh_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
echo "SSH_STDERR_SECRET_MARKER Permission denied (publickey)" >&2
exit 255
EOF
chmod +x "$SCENARIO_DIR/ssh_hook"'
if grep -qF 'SSH_STDERR_SECRET_MARKER' <<<"$LAST_OUT"; then
  fail "Finding 1: ssh stderr leaked into workflow output"
fi

# --- Finding 7: SSH non-zero exit with valid stdout still fails ---
run_workflow_scenario "Finding 7: ssh exit status not ignored even with 4 valid rows" 255 \
  'SSH collection failed \(exit 255\)' \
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
  fail "Finding 1/7: ssh stderr leaked when failing after stdout"
fi

# --- Finding 7: Parser non-zero exit with ssh exit 0 still fails ---
run_workflow_scenario "Finding 7: parser exit status not ignored when ssh succeeds" 1 \
  'flow_store\.last_failure is store_unreachable' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["last_failure"] = "store_unreachable"
open(p, "w").write(json.dumps(d))
PY'

# --- Finding 2: Private flow_id / call target / left_out -> <other>; unmasked comparison ---
run_workflow_scenario "Finding 2: private names masked as <other> (pass when cells agree)" 0 \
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
  "detail": "PRIVATE_DETAIL_NEVER_SHOWN"
}]
open(p, "w").write(json.dumps(d))
PY
done'
grep -qF '  left_out <other> 2.0.0 reason=needs_engine_above_caller' <<<"$LAST_OUT" \
  || fail "Finding 2: private left_out flow_id not masked as <other>"
for secret in private-customer-flow private-helper-flow private-left-out-flow PRIVATE_DETAIL_NEVER_SHOWN; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "Finding 2: private flow name or detail leaked: $secret"
  fi
done

run_workflow_scenario "Finding 2: masked <other> names still compared by original value" 1 \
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
    fail "Finding 2: differing private name leaked into output/error: $secret"
  fi
done

run_workflow_scenario "Finding 2: unknown channel, failure, and reason print <unknown code> and fail" 1 \
  'store channel=<unknown code> seq=173 .* last_failure=<unknown code>' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["channel"] = "canary-channel"
d["flow_store"]["last_failure"] = "made_up_failure_code"
d["flow_store"]["left_out"] = [{"flow_id": "research", "version": "1.0.0", "reason": "made_up_reason_code"}]
open(p, "w").write(json.dumps(d))
PY'
grep -qF '  left_out research 1.0.0 reason=<unknown code>' <<<"$LAST_OUT" \
  || fail "Finding 2: unknown left_out reason did not print <unknown code>"
for secret in canary-channel made_up_failure_code made_up_reason_code; do
  if grep -qF -- "$secret" <<<"$LAST_OUT"; then
    fail "Finding 2: unknown code leaked into output: $secret"
  fi
done

# --- Finding 3: Empty flows list & flow for other pool fail (both cells in pool, so pool-diff cannot mask it) ---
run_workflow_scenario "Finding 3: empty flows list fails" 1 \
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

run_workflow_scenario "Finding 3: loaded flow missing cell own pool fails" 1 \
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

# --- Finding 4: Container changes mid-read or multiple running containers ---
run_workflow_scenario "Finding 4: container restarted mid-read fails with fixed message" 1 \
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

run_workflow_scenario "Finding 4: multiple running containers fails with fixed message" 1 \
  'desktop-cell-1: multiple running containers' \
  'printf "cid-desktop-cell-1\ncid-desktop-cell-1-dup\n" > "$SCENARIO_DIR/cells/desktop-cell-1.cid"'

# --- Finding 5: Empty RepoDigests passes + compares image_id; failed inspect fails; checked_at null retries; Int64 seq ---
run_workflow_scenario "Finding 5: empty RepoDigests prints digest=<unknown> and passes" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=<unknown> engine_version=27$" \
  'for c in desktop-cell-1 desktop-cell-2; do : > "$SCENARIO_DIR/cells/$c.digests"; done'

run_workflow_scenario "Finding 5: empty RepoDigests still catches differing image_id within pool" 1 \
  'pool desktop: desktop-cell-1 and desktop-cell-2 differ \(image_id\)' \
  'for c in desktop-cell-1 desktop-cell-2; do : > "$SCENARIO_DIR/cells/$c.digests"; done
printf "%s\n" "'"$img_id_other"'" > "$SCENARIO_DIR/cells/desktop-cell-2.imgid"'

run_workflow_scenario "Finding 5: failed docker image inspect fails" 1 \
  'saas-cell-1:.*digest' \
  'printf "%s\n" "'"$img_id_other"'" > "$SCENARIO_DIR/cells/saas-cell-1.imgid"
: > "$SCENARIO_DIR/cells/saas-cell-1.inspect_fail"'

run_workflow_scenario "Finding 5: positive Int64 max seq passes" 0 \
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

run_workflow_scenario "Finding 5: checked_at null retries and passes when second attempt completes" 0 \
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
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'
[ "$(cat "$LAST_SDIR/ssh_calls")" = "2" ] || fail "Finding 5: expected 2 ssh attempts on transient checked_at null"

run_workflow_scenario "Finding 5: persistent checked_at null fails after retry limit" 1 \
  'first flow store check has not finished' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["flow_store"]["checked_at"] = None
open(p, "w").write(json.dumps(d))
PY'

# --- Finding 7: Pool comparison catches engine_version and calls differences ---
run_workflow_scenario "Finding 7: differing engine_version in same pool fails" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(engine_version\)' \
  'python3 -I - "$SCENARIO_DIR/cells/saas-cell-2.manifest" <<'"'"'PY'"'"'
import json, sys
p = sys.argv[1]
d = json.loads(open(p).read())
d["engine_version"] = 26
open(p, "w").write(json.dumps(d))
PY'

run_workflow_scenario "Finding 7: differing calls in same pool fails" 1 \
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

# --- Finding 8: Oversized manifest is capped by head -c before base64 and rejected as unreadable ---
run_workflow_scenario "Finding 8: oversized (>1 MiB) valid JSON manifest capped and rejected as unreadable" 1 \
  'saas-cell-1: manifest could not be read' \
  'cat > "$SCENARIO_DIR/cells/saas-cell-1.exec_hook" <<'"'"'EOF'"'"'
#!/usr/bin/env bash
python3 -I - "$SCENARIO_DIR/cells/saas-cell-1.manifest" <<'"'"'PY'"'"'
import sys
base = open(sys.argv[1]).read()
# Valid JSON padded with leading/trailing spaces past 1 MiB (1,200,000 bytes)
sys.stdout.write((" " * 1200000) + base)
PY
EOF
chmod +x "$SCENARIO_DIR/cells/saas-cell-1.exec_hook"'

# ============================================================================
# Part 2: Direct parser unit tests (hostile values, malformed rows/JSON, etc.)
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
d["secret_top"] = "TOP_SECRET_VALUE"
d["flow_store"]["secret_store"] = "STORE_SECRET_VALUE"
d["flows"][0]["secret_flow"] = "FLOW_SECRET_VALUE"
d["flows"][0]["run_content"] = "PRIVATE_RUN_TEXT"
d["flow_store"]["left_out"] = [{
  "flow_id": "research",
  "version": "2.0.0",
  "reason": "needs_engine_above_caller",
  "detail": "DETAIL_MUST_NOT_APPEAR",
  "secret_left": "LEFT_SECRET_VALUE"
}]
print(json.dumps(d))
' "$saas_manifest_1")"

expect_parser "left_out present and unknown fields + detail never printed" 0 \
  '^  left_out research 2\.0\.0 reason=needs_engine_above_caller$' \
  "$(row saas-cell-1 saas "$image" "$digest" "$extra_manifest")" saas-cell-1=saas
for forbidden in TOP_SECRET_VALUE STORE_SECRET_VALUE FLOW_SECRET_VALUE PRIVATE_RUN_TEXT DETAIL_MUST_NOT_APPEAR LEFT_SECRET_VALUE secret_top secret_store secret_flow run_content detail secret_left; do
  if grep -qF -- "$forbidden" <<<"$LAST_OUT"; then
    fail "unknown/disallowed field printed: $forbidden"
  fi
done

expect_parser "missing cell" 1 'saas-cell-2: no answer was collected' \
  "$(head -n 3 <<<"$healthy4")" "${all[@]}"
grep -q '^cell=desktop-cell-1 ' <<<"$LAST_OUT" || fail "missing cell: did not print collected cells"

expect_parser "duplicate cell" 1 'desktop-cell-1: reported more than once' \
  "$healthy4
$(head -n 1 <<<"$healthy4")" "${all[@]}"
expect_parser "unexpected cell" 1 'not an expected cell' \
  "$healthy4
$(row desktop-cell-9 desktop "$image" "$digest" "$desktop_manifest_1")" "${all[@]}"
expect_parser "wrong pool" 1 'collected as pool desktop, expected saas' \
  "$(row saas-cell-1 desktop "$image" "$digest" "$saas_manifest_1")" saas-cell-1=saas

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
  "$(row_raw_b64 saas-cell-1 saas "$image" "$digest" 'not!valid!b64!SECRET_RAW')" saas-cell-1=saas
if grep -qF 'SECRET_RAW' <<<"$LAST_OUT"; then fail "invalid base64 leaked raw text"; fi

expect_parser "half / truncated JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '{"engine_version":27,"raw":"HALF_BODY_SECRET')" saas-cell-1=saas
if grep -qF 'HALF_BODY_SECRET' <<<"$LAST_OUT"; then fail "half JSON leaked raw body"; fi

expect_parser "non-object JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '["RAW_ARRAY_SECRET"]')" saas-cell-1=saas
if grep -qF 'RAW_ARRAY_SECRET' <<<"$LAST_OUT"; then fail "non-object JSON leaked raw body"; fi

expect_parser "malformed TSV row (4 of 7 fields)" 1 'collected row is malformed' \
  "$(printf 'saas-cell-1\tsaas\tok\t%s' "$image")" saas-cell-1=saas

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
# Part 3: Workflow structural checks (strict YAML permission & secret checks)
# ============================================================================
echo "--- workflow structural checks"
python3 -I - "$workflow" <<'PY' || fail "workflow structural checks failed"
import re, sys

path = sys.argv[1]
text = open(path, encoding="utf-8").read()

# 1. Trigger must be workflow_dispatch only, with no inputs.
on_match = re.search(r"(?ms)^on:\n(.*?)(?=^\S|\Z)", text)
assert on_match, "missing on: block"
on_lines = [l for l in on_match.group(1).splitlines() if l.strip() and not l.strip().startswith("#")]
assert on_lines == ["  workflow_dispatch:"], f"unexpected on: block: {on_lines!r}"

# 2. Strict permissions check: top-level permissions: {}, job permissions ONLY contents: read, NO write anywhere.
assert re.search(r"(?m)^permissions:\s*\{\}\s*$", text), "missing top-level permissions: {}"
perm_blocks = re.findall(r"(?ms)^([ ]*)permissions:(.*?)(?=^\1\S|\Z)", text)
assert len(perm_blocks) == 2, f"expected exactly 2 permissions blocks (workflow + job), got {len(perm_blocks)}"
top_p = perm_blocks[0][1].strip()
assert top_p == "{}", f"top-level permissions must be {{}}, got {top_p!r}"
job_p_lines = [l.strip() for l in perm_blocks[1][1].splitlines() if l.strip() and not l.strip().startswith("#")]
assert job_p_lines == ["contents: read"], f"job permissions must be ONLY contents: read, got {job_p_lines!r}"
assert not re.search(r"(?i):\s*write\b", text), "write permission is forbidden anywhere in workflow"

# 3. Concurrency group of its own, environment: production, timeout-minutes.
assert re.search(r"(?ms)^concurrency:\n  group:\s*cell-flow-lists\n  cancel-in-progress:\s*false\s*$", text), "missing concurrency block"
assert re.search(r"(?m)^    environment:\s*production\s*$", text), "missing environment: production"
assert re.search(r"(?m)^    timeout-minutes:\s*[0-9]+\s*$", text), "missing timeout-minutes"

# 4. Job guard if: github.ref == 'refs/heads/main'.
assert re.search(r"(?m)^    if:\s*github\.ref == 'refs/heads/main'\s*$", text), "missing job ref guard"

# 5. No job-wide env: block (4-space indented env:).
assert not re.search(r"(?m)^    env:\s*$", text), "job-wide env: is not allowed"

# 6. First step checks refs/heads/main before checkout or any secret.
steps_match = re.search(r"(?ms)^    steps:\n(.*)\Z", text)
assert steps_match, "missing steps:"
step_blocks = re.split(r"(?m)^      - ", steps_match.group(1))[1:]
assert len(step_blocks) >= 3, f"expected >= 3 steps, got {len(step_blocks)}"
first_step = step_blocks[0]
assert "refs/heads/main" in first_step and "GITHUB_REF" in first_step, "first step must check GITHUB_REF == refs/heads/main"
assert "secrets." not in first_step, "first step must not reference any secret"
assert "actions/checkout" not in first_step, "first step must run before checkout"

# 7. Checkout pinned by full 40-hex commit SHA with persist-credentials: false.
checkout_steps = [b for b in step_blocks if "actions/checkout@" in b]
assert len(checkout_steps) == 1, f"expected 1 checkout step, got {len(checkout_steps)}"
assert re.search(r"actions/checkout@[0-9a-f]{40}\b", checkout_steps[0]), "actions/checkout must be pinned by full 40-hex SHA"
assert re.search(r"persist-credentials:\s*false\b", checkout_steps[0]), "checkout must set persist-credentials: false"

# 8. Every action uses: must be pinned by full 40-hex SHA.
for m in re.finditer(r"uses:\s*([^\s#]+)", text):
    ref = m.group(1)
    assert re.search(r"@[0-9a-f]{40}\Z", ref), f"unpinned action: {ref}"

# 9. Exactly the expected SSH secrets, and only in one step.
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

# 10. Remote host script is strictly read-only and caps answer size with head -c before base64.
assert "select(.value.environment.CELL_ID != null)" in text, "workflow must discover all cells via CELL_ID inventory expression"
remote_match = re.search(r"<<'REMOTE'[^\n]*\n(.*?)\n\s*REMOTE", text, re.S)
assert remote_match, "missing REMOTE heredoc"
remote = remote_match.group(1)
assert re.search(r"\bhead\s+-c\s+[0-9]+\b", remote), "REMOTE script must cap manifest size with head -c before base64"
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

# Compose file cell list check (uses real yq in CI).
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
