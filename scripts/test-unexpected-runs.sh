#!/usr/bin/env bash
# Tests deploy/hetzner/unexpected-runs.sh with a stub docker (and with real
# postgres:16-alpine when --postgres is passed in CI):
# - read-only psql over the pool's database container socket (no password)
# - hard timeout cap (25s SIGTERM, 5s SIGKILL)
# - reads Brain flow list & enabled/disabled flags from the flow store index
#   (live signed relay when host-reachable, or kept copy in "Elsa"."KeyValuePairs")
# - reports ONLY "unexpected runs (non-brain): <pool> none|some|unknown" and
#   "unexpected runs (disabled-brain): <pool> none|some|unknown" (no IDs, names,
#   counts, or DB/relay error text)
# - covers: none, some of (a) non-brain, some of (b) disabled-brain, switched-off
#   child under an unfinished enabled parent, both (a) & (b), unreadable DB,
#   unreadable flow list, live loopback relay HMAC auth.
#
#   test-unexpected-runs.sh [--postgres]
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/unexpected-runs.sh"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

stub="$(mktemp -d)"
trap 'rm -rf "$stub"' EXIT
mkdir -p "$stub/bin"

# Helper to build a valid signed-format tamma.signed-flow-index.v1 envelope JSON.
make_index() {
  local channel="$1" flows_json="$2"
  CHANNEL="$channel" FLOWS_JSON="$flows_json" python3 - <<'PY'
import base64, json, os
payload = {
    "schema": "tamma.flow-index.v1",
    "target": "brain",
    "channel": os.environ["CHANNEL"],
    "seq": 1,
    "commit": "0" * 40,
    "flows": json.loads(os.environ["FLOWS_JSON"]),
}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).rstrip(b"=").decode()
print(json.dumps({
    "schema": "tamma.signed-flow-index.v1",
    "payload": b64,
    "signatures": [{"key_id": "test-store", "sig": "stub"}],
}))
PY
}

GOOD_FLOWS='{"desktop-issue-cycle":{"active":"1.0.0","versions":{}},"desktop-subtask":{"active":"1.0.0","versions":{}},"desktop-coding":{"active":"1.0.0","versions":{}},"desktop-debug":{"active":"1.0.0","versions":{}},"desktop-requirements":{"active":"1.0.0","versions":{}},"desktop-triage":{"active":"1.0.0","versions":{}},"git-commit-push":{"enabled":false,"active":"1.0.0","versions":{}},"repo-hygiene":{"enabled":false,"active":"1.0.0","versions":{}},"plan":{"active":"1.0.0","versions":{}},"research":{"enabled":false,"active":"1.0.0","versions":{}}}'
GOOD_INDEX="$(make_index production "$GOOD_FLOWS")"

cat > "$stub/bin/docker" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$STUB_DIR/argv"
sql="$(cat)"
printf '%s' "$sql" > "$STUB_DIR/stdin"
if grep -q '"KeyValuePairs"' <<<"$sql"; then
  case "${STUB_KV:-}" in
    fail) echo "db error" >&2; exit 1 ;;
    hang) sleep 1; exit 124 ;;
    empty) exit 0 ;;
    *) printf '%s\n' "${STUB_KV:-}" ;;
  esac
else
  case "${STUB_RUNS:-}" in
    fail) echo "service elsa-desktop-db is not running" >&2; exit 1 ;;
    hang) sleep 1; exit 124 ;;
    ignore-term) trap '' TERM; exec sleep 60 ;;
    *) printf '%b' "${STUB_RUNS:-}" ;;
  esac
fi
STUB
cat > "$stub/bin/timeout" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$1" "$2" > "$STUB_DIR/timeout-argv"
shift 2
exec "$@"
STUB
chmod +x "$stub/bin/docker" "$stub/bin/timeout"
touch "$stub/docker-compose.cells.yml"
printf 'FLOWS_CHANNEL=production\n' > "$stub/.env"

run_case() {
  local label="$1" want_rc="$2" want_a="$3" want_b="$4" want_reason="$5" want_a_defs="$6" want_b_defs="$7"
  shift 7
  rm -f "$stub/argv" "$stub/stdin" "$stub/timeout-argv" "$stub/err"
  local rc=0 out="" err=""
  out="$(env PATH="$stub/bin:$PATH" STUB_DIR="$stub" "$@" bash "$script" "$stub/docker-compose.cells.yml" desktop 2>"$stub/err")" || rc=$?
  err="$(cat "$stub/err")"
  printf -- '--- %s\n%s\n' "$label" "$out"
  if [ -n "$err" ]; then printf '  stderr: %s\n' "$err"; fi
  if [ "$rc" -ne "$want_rc" ]; then
    fail "$label: exit $rc, want $want_rc"
  fi
  local expected="unexpected runs (non-brain): desktop ${want_a}"
  if [ -n "$want_a_defs" ]; then
    expected="${expected}"$'\n'"unexpected runs (non-brain) definitions: desktop ${want_a_defs}"
  fi
  expected="${expected}"$'\n'"unexpected runs (disabled-brain): desktop ${want_b}"
  if [ -n "$want_b_defs" ]; then
    expected="${expected}"$'\n'"unexpected runs (disabled-brain) definitions: desktop ${want_b_defs}"
  fi
  if [ "$out" != "$expected" ]; then
    fail "$label: stdout [$out] != expected [$expected]"
  fi
  if [ -n "$want_reason" ]; then
    local want_err="unexpected runs reason: ${want_reason}"
    if [ "$err" != "$want_err" ]; then
      fail "$label: stderr [$err] != expected [$want_err]"
    fi
  elif [ -n "$err" ]; then
    fail "$label: expected empty stderr, got [$err]"
  fi
  # Ensure zero leaks of enabled flow names, raw DB errors, run IDs, or counts.
  if grep -qE 'desktop-issue-cycle|is not running|KeyValuePairs|Secret Custom|[0-9]' <<<"$out"$'\n'"$err"; then
    fail "$label: output leaked forbidden detail: out=[$out] err=[$err]"
  fi
}

# 1. None: enabled catalog + ALL coded Brain flows and child flows.
run_case "none (enabled catalog + coded Brain runs)" 0 none none "" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nD|desktop-subtask\nD|desktop-coding\nD|desktop-debug\nD|desktop-requirements\nD|desktop-triage\nD|plan\nEND|OK\n"
# Verify read-only PGOPTIONS, timeout flags, and no ParentWorkflowInstanceId filter!
grep -qx -- 'default_transaction_read_only=on' "$stub/argv" 2>/dev/null \
  || grep -q 'default_transaction_read_only=on' "$stub/argv" || fail "missing read-only transaction"
grep -q 'statement_timeout=15000' "$stub/argv" || fail "missing statement_timeout"
grep -q 'lock_timeout=5000' "$stub/argv" || fail "missing lock_timeout"
grep -q '^--kill-after=5s$' "$stub/timeout-argv" || fail "missing --kill-after=5s"
grep -q '^25s$' "$stub/timeout-argv" || fail "missing 25s timeout"
if grep -qi 'ParentWorkflowInstanceId' "$stub/stdin"; then
  fail "SQL must NOT filter out child instances (ParentWorkflowInstanceId)"
fi

# 2. None: empty database (0 unfinished runs -> END|OK only).
run_case "none (zero unfinished runs)" 0 none none "" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="END|OK\n"

# 3. Some of (a): unfinished non-Brain Elsa workflow (create-issues, triage-item-cycle),
#    non-slug IDs, AND private-looking lowercase IDs (not on the fixed public allowlist)
#    all map to <other> so private names never leak into public logs.
run_case "some of (a): non-brain workflow" 1 some none "" "create-issues" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nD|create-issues\nEND|OK\n"
run_case "some of (a): non-slug definition id sanitized to <other>" 1 some none "" "<other>,create-issues" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|create-issues\nD|Secret Custom Name\nEND|OK\n"
out_priv="" ; rc_priv=0
out_priv="$(env PATH="$stub/bin:$PATH" STUB_DIR="$stub" STUB_KV="$GOOD_INDEX" \
  STUB_RUNS="D|acme-private-workflow\nD|create-issues\nEND|OK\n" \
  bash "$script" "$stub/docker-compose.cells.yml" desktop 2>"$stub/priv.err")" || rc_priv=$?
err_priv="$(cat "$stub/priv.err")"
printf -- '--- some of (a): private lowercase definition id mapped to <other>\n%s\n' "$out_priv"
want_priv="$(printf 'unexpected runs (non-brain): desktop some\nunexpected runs (non-brain) definitions: desktop <other>,create-issues\nunexpected runs (disabled-brain): desktop none')"
if [ "$rc_priv" -ne 1 ] || [ "$out_priv" != "$want_priv" ] || [ -n "$err_priv" ]; then
  fail "private lowercase non-brain id: rc=$rc_priv out=[$out_priv] err=[$err_priv]"
fi
if grep -q 'acme-private-workflow' <<<"$out_priv"$'\n'"$err_priv"; then
  fail "private lowercase non-brain id leaked into output"
fi

# 3a2. Private lowercase disabled Brain flow also maps to <other> (never leaked).
PRIV_FLOWS='{"desktop-issue-cycle":{"active":"1.0.0","versions":{}},"acme-internal-flow":{"enabled":false,"active":"1.0.0","versions":{}}}'
PRIV_INDEX="$(make_index production "$PRIV_FLOWS")"
out_priv_b="" ; rc_priv_b=0
out_priv_b="$(env PATH="$stub/bin:$PATH" STUB_DIR="$stub" STUB_KV="$PRIV_INDEX" \
  STUB_RUNS="D|acme-internal-flow\nEND|OK\n" \
  bash "$script" "$stub/docker-compose.cells.yml" desktop 2>"$stub/priv-b.err")" || rc_priv_b=$?
err_priv_b="$(cat "$stub/priv-b.err")"
want_priv_b="$(printf 'unexpected runs (non-brain): desktop none\nunexpected runs (disabled-brain): desktop some\nunexpected runs (disabled-brain) definitions: desktop <other>')"
if [ "$rc_priv_b" -ne 1 ] || [ "$out_priv_b" != "$want_priv_b" ] || [ -n "$err_priv_b" ]; then
  fail "private lowercase disabled-brain id: rc=$rc_priv_b out=[$out_priv_b] err=[$err_priv_b]"
fi
if grep -q 'acme-internal-flow' <<<"$out_priv_b"$'\n'"$err_priv_b"; then
  fail "private lowercase disabled-brain id leaked into output"
fi

# 3a3. Direct bash -s stdin execution (the exact mode deploy-hetzner.yml uses over SSH).
out_stdin="" ; rc_stdin=0
out_stdin="$(env PATH="$stub/bin:$PATH" STUB_DIR="$stub" STUB_KV="$GOOD_INDEX" \
  STUB_RUNS="D|desktop-issue-cycle\nD|acme-private-workflow\nEND|OK\n" \
  bash -s -- "$stub/docker-compose.cells.yml" desktop < "$script" 2>"$stub/stdin.err")" || rc_stdin=$?
err_stdin="$(cat "$stub/stdin.err")"
want_stdin="$(printf 'unexpected runs (non-brain): desktop some\nunexpected runs (non-brain) definitions: desktop <other>\nunexpected runs (disabled-brain): desktop none')"
if [ "$rc_stdin" -ne 1 ] || [ "$out_stdin" != "$want_stdin" ] || [ -n "$err_stdin" ]; then
  fail "bash -s stdin mode: rc=$rc_stdin out=[$out_stdin] err=[$err_stdin]"
fi

  # 3b. Some of (a) in saas pool: unfinished hourly-analytics-rollup (timer-started old Elsa workflow).
  out_saas="" ; rc_saas=0
  out_saas="$(env PATH="$stub/bin:$PATH" STUB_DIR="$stub" STUB_KV="$GOOD_INDEX" STUB_RUNS="D|hourly-analytics-rollup\nEND|OK\n" \
    bash "$script" "$stub/docker-compose.cells.yml" saas 2>&1)" || rc_saas=$?
  printf -- '--- some of (a) in saas: hourly-analytics-rollup\n%s\n' "$out_saas"
  want_saas="$(printf 'unexpected runs (non-brain): saas some\nunexpected runs (non-brain) definitions: saas hourly-analytics-rollup\nunexpected runs (disabled-brain): saas none')"
  if [ "$rc_saas" -ne 1 ] || [ "$out_saas" != "$want_saas" ]; then
    fail "saas hourly-analytics-rollup: rc=$rc_saas out=[$out_saas]"
  fi
  if grep -qE '[0-9]' <<<"$out_saas"; then
    fail "saas hourly-analytics-rollup leaked digits/counts: [$out_saas]"
  fi

# 4. Some of (b): unfinished switched-off Brain flow (research, git-commit-push).
run_case "some of (b): disabled brain flow" 1 none some "" "" "research" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|research\nEND|OK\n"
run_case "some of (b): disabled coded repo.git flow" 1 none some "" "" "git-commit-push" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|git-commit-push\nEND|OK\n"

# 5. Some of (b): switched-off child under an unfinished enabled parent (both rows present).
run_case "some of (b): switched-off child under enabled parent" 1 none some "" "" "research" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nD|research\nEND|OK\n"

# 6. Both (a) and (b).
run_case "both (a) and (b)" 1 some some "" "triage-item-cycle" "research" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|triage-item-cycle\nD|research\nEND|OK\n"

# 6b. A caller can ask for the number of the list that was read.
env PATH="$stub/bin:$PATH" STUB_DIR="$stub" STUB_KV="$GOOD_INDEX" STUB_RUNS="END|OK\n" FLOW_SEQ_OUT="$stub/seq" \
  bash "$script" "$stub/docker-compose.cells.yml" desktop >/dev/null 2>&1 || true
[[ "$(cat "$stub/seq" 2>/dev/null)" =~ ^[0-9]+$ ]] || fail "the list number was not written for the caller"

# 7. Unreadable database / runs query cases -> unknown + exact fixed-word reason on stderr.
run_case "unreadable DB (runs query docker exec fails)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="fail"
run_case "unreadable DB (runs query timeout)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="hang"
run_case "unreadable DB (runs query empty output)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS=""
run_case "unreadable DB (runs query missing END|OK)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|plan\n"
run_case "unreadable DB (runs query SQL error on stdout)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="ERROR: relation does not exist\n"
run_case "unreadable DB (NULL/empty DefinitionId)" 1 unknown unknown "runs query" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|\nEND|OK\n"

# 8. Unreadable flow list cases -> unknown + exact fixed-word reason on stderr.
run_case "unreadable flow list (missing KV row)" 1 unknown unknown "flow list missing" "" "" \
  STUB_KV="empty" STUB_RUNS="END|OK\n"
run_case "unreadable flow list (KV query fails)" 1 unknown unknown "database" "" "" \
  STUB_KV="fail" STUB_RUNS="END|OK\n"
run_case "unreadable flow list (invalid JSON)" 1 unknown unknown "flow list unreadable" "" "" \
  STUB_KV="{not json" STUB_RUNS="END|OK\n"
run_case "unreadable flow list (wrong channel)" 1 unknown unknown "flow list unreadable" "" "" \
  STUB_KV="$(make_index staging "$GOOD_FLOWS")" STUB_RUNS="END|OK\n"
run_case "unreadable flow list (empty flows object)" 1 unknown unknown "flow list unreadable" "" "" \
  STUB_KV="$(make_index production '{}')" STUB_RUNS="END|OK\n"
run_case "unreadable flow list (non-bool enabled)" 1 unknown unknown "flow list unreadable" "" "" \
  STUB_KV="$(make_index production '{"plan":{"enabled":"no","active":"1.0.0","versions":{}}}')" STUB_RUNS="END|OK\n"

# 9. Live loopback relay read (HMAC-SHA256 signed tamma-flow-relay:v1):
#    verify script reads from host-reachable relay and fails closed if relay returns 500!
RELAY_KEY_B64="$(python3 -c 'import base64; print(base64.urlsafe_b64encode(b"k"*32).decode().rstrip("="))')"
RELAY_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
cat > "$stub/relay.py" <<'PY'
import base64, hashlib, hmac, http.server, os, sys
port = int(sys.argv[1])
key = base64.urlsafe_b64decode(sys.argv[2] + "=")
body = sys.argv[3].encode()
mode_file = sys.argv[4]
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        mode = open(mode_file).read().strip() if os.path.exists(mode_file) else "ok"
        if mode == "500":
            self.send_response(500); self.end_headers(); return
        kid = self.headers.get("x-tamma-flow-relay-kid", "")
        ts = self.headers.get("x-tamma-flow-relay-ts", "")
        sig = self.headers.get("x-tamma-flow-relay-sig", "")
        msg = f"tamma-flow-relay:v1\nGET\n{self.path}\n{ts}\n{kid}\n".encode()
        want = hmac.new(key, msg, hashlib.sha256).hexdigest()
        if kid != "kid-1" or not hmac.compare_digest(sig, want):
            self.send_response(403); self.end_headers(); return
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(open(os.path.join(os.path.dirname(mode_file), "big-index"), "rb").read() if mode == "big" else body)
    def log_message(self, *args): pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
printf 'ok\n' > "$stub/relay-mode"
python3 "$stub/relay.py" "$RELAY_PORT" "$RELAY_KEY_B64" "$GOOD_INDEX" "$stub/relay-mode" &
relay_pid=$!
trap 'kill "$relay_pid" 2>/dev/null || true; wait "$relay_pid" 2>/dev/null || true; rm -rf "$stub"' EXIT
for _ in $(seq 1 20); do
  if python3 -c "import socket; s=socket.create_connection(('127.0.0.1',$RELAY_PORT),0.2); s.close()" 2>/dev/null; then break; fi
  sleep 0.1
done
cat > "$stub/.env" <<ENV
FLOWS_CHANNEL=production
FLOWS_DESKTOP_RELAY_URL=http://127.0.0.1:${RELAY_PORT}/v1/lite/flow-store
FLOWS_DESKTOP_RELAY_KEY_ID=kid-1
FLOWS_DESKTOP_RELAY_KEY=${RELAY_KEY_B64}
ENV
# Relay succeeds (even if KV is empty -> proves relay was actually read!) and runs under timeout.
run_case "live loopback relay (HMAC ok, disabled detected)" 1 none some "" "" "research" \
  STUB_KV="empty" STUB_RUNS="D|research\nEND|OK\n"
grep -q '^--kill-after=5s$' "$stub/timeout-argv" || fail "relay call did not pass --kill-after=5s to timeout"
# Relay returns 500 -> fails closed to unknown (reason: relay) even if KV has a kept copy!
printf '500\n' > "$stub/relay-mode"
run_case "live loopback relay (HTTP 500 fails closed)" 1 unknown unknown "relay" "" "" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="END|OK\n"
# A flow list of nearly 1 MiB (what the script accepts at most). Linux takes no single
# argument or environment value over 128 KiB, so the list must reach Python another way.
GOOD_FLOWS="$GOOD_FLOWS" python3 - > "$stub/big-index" <<'PY'
import base64, json, os
payload = {"schema": "tamma.flow-index.v1", "target": "brain", "channel": "production",
           "flows": json.loads(os.environ["GOOD_FLOWS"]), "fill": "x" * 780000}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).rstrip(b"=").decode()
print(json.dumps({"schema": "tamma.signed-flow-index.v1", "payload": b64, "signatures": []}, indent=2))
PY
[ "$(wc -c < "$stub/big-index")" -gt 1000000 ] || fail "the big flow list is not big"
printf 'big\n' > "$stub/relay-mode"
run_case "live loopback relay (flow list of 1 MB, nothing unexpected)" 0 none none "" "" "" \
  STUB_KV="" STUB_RUNS="D|desktop-coding\nEND|OK\n"
run_case "live loopback relay (flow list of 1 MB, disabled detected)" 1 none some "" "" "research" \
  STUB_KV="" STUB_RUNS="D|research\nEND|OK\n"
kill "$relay_pid" 2>/dev/null || true
wait "$relay_pid" 2>/dev/null || true

# 9b. Normal deploy workflow wiring (.github/workflows/deploy-hetzner.yml):
#     - does NOT scp-upload or cp/mv-install unexpected-runs.sh in normal deploy
#       (pool move still stages its own copy in invoke-pool-move.sh)
#     - runs AFTER everything the deploy must do (paused-runs, stuck-runs, AND flow-relay-keys.sh finish)
#     - skips excluded pools (not in CELLS), tries host deploy.lock non-blocking, checks SSH exit code
#       (0 = clean none/none, 1 = valid some/unknown, anything else = unknown), and filters definitions
#       against the single fixed allowlist read from deploy/hetzner/unexpected-runs.sh
wf=".github/workflows/deploy-hetzner.yml"
if grep -q 'UNEXPECTED_RUNS_UPLOADED\|STAGE_DIR}/unexpected-runs\.sh' "$wf"; then
  fail "deploy-hetzner.yml must NOT upload unexpected-runs.sh in normal deploy"
fi
if grep -qE '^ +for sf in .*unexpected-runs\.sh' "$wf"; then
  fail "deploy-hetzner.yml must NOT install unexpected-runs.sh under set -e in normal deploy"
fi
grep -qF 'deploy/hetzner/unexpected-runs.sh' deploy/hetzner/invoke-pool-move.sh \
  || fail "invoke-pool-move.sh must keep staging its own copy of unexpected-runs.sh"
grep -qF 'paused-runs.sh' deploy/hetzner/invoke-pool-move.sh \
  || fail "invoke-pool-move.sh must stage paused-runs.sh"
paused_ln="$(grep -nF 'bash paused-runs.sh ' "$wf" | head -n1 | cut -d: -f1 || true)"
stuck_ln="$(grep -nF 'bash stuck-runs.sh ' "$wf" | head -n1 | cut -d: -f1 || true)"
relay_fin_ln="$(grep -nF 'bash deploy/hetzner/flow-relay-keys.sh finish' "$wf" | head -n1 | cut -d: -f1 || true)"
unexp_ln="$(grep -nF '< deploy/hetzner/unexpected-runs.sh' "$wf" | head -n1 | cut -d: -f1 || true)"
if [ -z "$paused_ln" ] || [ -z "$stuck_ln" ] || [ -z "$relay_fin_ln" ] || [ -z "$unexp_ln" ] \
   || [ "$unexp_ln" -le "$paused_ln" ] || [ "$unexp_ln" -le "$stuck_ln" ] || [ "$unexp_ln" -le "$relay_fin_ln" ]; then
  fail "deploy-hetzner.yml must run unexpected-runs.sh after paused-runs, stuck-runs, AND relay-key finish (paused=$paused_ln stuck=$stuck_ln relay=$relay_fin_ln unexp=$unexp_ln)"
fi

wf_block="$(awk '
  /^          # Read-only report per pool for unexpected unfinished runs / { seen = 1 }
  seen && /^          \{$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^          \} \|\| true$/ { exit }
' "$wf")"
grep -qF '< deploy/hetzner/unexpected-runs.sh' <<<"$wf_block" \
  || fail "extracted workflow block missing stdin stream of deploy/hetzner/unexpected-runs.sh"
grep -qF 'timeout --kill-after=5s' <<<"$wf_block" \
  || fail "extracted workflow block missing per-pool hard timeout"
grep -qF 'flock -n 9' <<<"$wf_block" \
  || fail "extracted workflow block missing non-blocking deploy.lock check"
grep -qF 'exec timeout --kill-after=2s \${left}s bash -c' <<<"$wf_block" \
  || fail "extracted workflow block missing remote timeout wrapping deploy.lock"
grep -qF -- '-o ConnectTimeout=' <<<"$wf_block" \
  || fail "extracted workflow block missing per-call SSH ConnectTimeout bounded under pool_to"
grep -qF 'bash -s -- docker-compose.cells.yml \"\$1\" 9>&-' <<<"$wf_block" \
  || fail "extracted workflow block missing 9>&- to close deploy.lock FD in child processes"
grep -qF '^[1-9][0-9]{0,2}$' <<<"$wf_block" \
  || fail "extracted workflow block must refuse 0 and leading-zero timeouts (^[1-9][0-9]{0,2}$)"

mkdir -p "$stub/wf-bin"
# Use real timeout (or gtimeout, or a tiny Python fallback on macOS without coreutils)
# so the hang test truly enforces the wall-clock timeout.
real_timeout="$(command -v timeout 2>/dev/null || command -v gtimeout 2>/dev/null || true)"
if [ -n "$real_timeout" ]; then
  ln -sf "$real_timeout" "$stub/wf-bin/timeout"
else
  cat > "$stub/wf-bin/timeout" <<'PYTO'
#!/usr/bin/env python3
import os, signal, subprocess, sys
args = sys.argv[1:]
while args and args[0].startswith("--kill-after"):
    args.pop(0)
dur = float(args.pop(0).rstrip("s"))
p = subprocess.Popen(args, start_new_session=True)
try:
    sys.exit(p.wait(timeout=dur))
except subprocess.TimeoutExpired:
    os.killpg(p.pid, signal.SIGKILL)
    p.wait()
    sys.exit(124)
PYTO
  chmod +x "$stub/wf-bin/timeout"
fi

cat > "$stub/wf-bin/ssh" <<'WFSSH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/wf-ssh-argv"
cmd="${*: -1}"
case "$cmd" in
  *"'desktop'"*) pool="desktop" ;;
  *"'saas'"*)    pool="saas" ;;
  *) echo "unexpected ssh cmd: $cmd" >&2; exit 2 ;;
esac
printf '%s\n' "$pool" >> "$STUB_DIR/wf-ssh-pools"
case "${WF_SSH_MODE}" in
  slow-connect-lock)
    # The remote command really starts only after SLOW_START seconds, on its own
    # (the host does not notice that the runner is gone). The command's own part up
    # to `exec timeout` runs as written; what it starts holds the lock and ignores
    # SIGTERM. slow-remote.log says when it took the lock and when it was gone.
    cat >/dev/null
    head_part="${cmd%%bash -c *}"
    [ "$head_part" != "$cmd" ] || exit 2
    (
      sleep "${SLOW_START:-2}"
      rc=0
      bash -c "PATH=\"$STUB_DIR/wf-bin:\$PATH\"; ${head_part}bash \"$STUB_DIR/slow-holder.sh\"" || rc=$?
      echo "gone $(date +%s) rc=$rc" >> "$STUB_DIR/slow-remote.log"
    ) </dev/null >/dev/null 2>&1 &
    if [ "${SLOW_START:-2}" -gt 2 ]; then exec sleep 30; fi
    wait
    exit 137
    ;;
  real-script)
    # Run the streamed script from stdin against our stub docker & .env!
    (
      cd "$STUB_DIR"
      PATH="$STUB_DIR/bin:$PATH" bash -s -- docker-compose.cells.yml "$pool"
    )
    ;;
  raw-private-line)
    # Well-formed definitions line holding a private-looking lowercase name directly from host.
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} some"
    echo "unexpected runs (non-brain) definitions: ${pool} acme-private-workflow,create-issues"
    echo "unexpected runs (disabled-brain): ${pool} none"
    exit 1
    ;;
  none-then-124)
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} none"
    echo "unexpected runs (disabled-brain): ${pool} none"
    exit 124
    ;;
  none-then-255)
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} none"
    echo "unexpected runs (disabled-brain): ${pool} none"
    exit 255
    ;;
  none-with-rc1)
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} none"
    echo "unexpected runs (disabled-brain): ${pool} none"
    exit 1
    ;;
  lock-held)
    cat >/dev/null
    exit 75
    ;;
  crash-empty)
    cat >/dev/null
    echo "Connection closed by remote host" >&2
    exit 255
    ;;
  crash-partial)
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} none"
    exit 1
    ;;
  hang)
    cat >/dev/null
    exec sleep 30
    ;;
  rubbish)
    cat >/dev/null
    echo "FATAL: unexpected rubbish output with private-name"
    exit 0
    ;;
  unknown-reason)
    cat >/dev/null
    echo "Warning: private-name on the host" >&2
    echo "unexpected runs reason: relay" >&2
    echo "unexpected runs (non-brain): ${pool} unknown"
    echo "unexpected runs (disabled-brain): ${pool} unknown"
    exit 1
    ;;
  mixed-rubbish)
    cat >/dev/null
    echo "unexpected runs (non-brain): ${pool} none"
    echo "extra stray line that must invalidate output"
    echo "unexpected runs (disabled-brain): ${pool} none"
    exit 0
    ;;
esac
WFSSH
chmod +x "$stub/wf-bin/ssh"
cat > "$stub/slow-holder.sh" <<'HOLDER'
exec 9>"$STUB_DIR/slow-deploy.lock"
python3 -c "import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)" 9>&9
echo "locked $(date +%s)" >> "$STUB_DIR/slow-remote.log"
( trap "" TERM; exec sleep 8 ) 9>&- &
trap "" TERM
# As in the real command, what runs under the lock holder does not inherit the lock. It
# matters: uutils' timeout (Ubuntu 26.04) kills only the command itself, GNU's its group.
sleep 30 9>&-
HOLDER

run_wf_case() {
  local label="$1" mode="$2" want="$3"
  shift 3
  rm -f "$stub/wf-ssh-pools" "$stub/wf-ssh-argv"
  local out="" rc=0 t0=$SECONDS
  out="$(env PATH="$stub/wf-bin:$PATH" STUB_DIR="$stub" WF_SSH_MODE="$mode" \
    UNEXPECTED_RUNS_SSH_TIMEOUT=6s UNEXPECTED_RUNS_BUDGET=30 \
    CELLS="desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" \
    "$@" \
    bash -euo pipefail -c 'SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=15); TARGET="u@h"; '"$wf_block" 2>&1)" || rc=$?
  local elapsed=$((SECONDS - t0))
  printf -- '--- [wf] %s (%ss, rc=%s)\n%s\n' "$label" "$elapsed" "$rc" "$out"
  if [ "$rc" -ne 0 ]; then
    fail "[wf] $label: workflow block exited $rc (must never fail deploy!)"
  fi
  if [ "$out" != "$want" ]; then
    fail "[wf] $label: got [$out] != want [$want]"
  fi
  if [ "$mode" = "hang" ] && [ "$elapsed" -ge 18 ]; then
    fail "[wf] $label: hang was not killed by per-pool timeout (${elapsed}s)"
  fi
}

UNKNOWN_BOTH="$(printf 'unexpected runs (non-brain): desktop unknown\nunexpected runs (disabled-brain): desktop unknown\nunexpected runs (non-brain): saas unknown\nunexpected runs (disabled-brain): saas unknown')"
NONE_BOTH="$(printf 'unexpected runs (non-brain): desktop none\nunexpected runs (disabled-brain): desktop none\nunexpected runs (non-brain): saas none\nunexpected runs (disabled-brain): saas none')"
PRIV_BOTH="$(printf 'unexpected runs (non-brain): desktop some\nunexpected runs (non-brain) definitions: desktop <other>,create-issues\nunexpected runs (disabled-brain): desktop none\nunexpected runs (non-brain): saas some\nunexpected runs (non-brain) definitions: saas <other>,create-issues\nunexpected runs (disabled-brain): saas none')"
DESK_NONE_SAAS_UNK="$(printf 'unexpected runs (non-brain): desktop none\nunexpected runs (disabled-brain): desktop none\nunexpected runs (non-brain): saas unknown\nunexpected runs (disabled-brain): saas unknown')"

# Reset stub .env back to DB-backed index for real-script workflow tests.
printf 'FLOWS_CHANNEL=production\n' > "$stub/.env"
run_wf_case "normal none via bash -s" real-script "$NONE_BOTH" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nEND|OK\n"
run_wf_case "private lowercase name via bash -s -> <other>, never leaked" real-script "$PRIV_BOTH" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|acme-private-workflow\nD|create-issues\nEND|OK\n"
run_wf_case "runner filter blocks well-formed line with private lowercase name" raw-private-line "$PRIV_BOTH"
run_wf_case "valid none output followed by timeout exit 124 -> unknown" none-then-124 "$UNKNOWN_BOTH"
run_wf_case "valid none output followed by lost-connection exit 255 -> unknown" none-then-255 "$UNKNOWN_BOTH"
run_wf_case "none/none with exit 1 mismatch -> unknown" none-with-rc1 "$UNKNOWN_BOTH"
run_wf_case "host deploy.lock held (exit 75) -> unknown without waiting" lock-held "$UNKNOWN_BOTH"
run_wf_case "excluded pool (saas not in CELLS) -> not queried, prints unknown" real-script "$DESK_NONE_SAAS_UNK" \
  CELLS="desktop-cell-1=desktop desktop-cell-2=desktop" \
  STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nEND|OK\n"
if grep -qx 'saas' "$stub/wf-ssh-pools" 2>/dev/null; then
  fail "[wf] excluded pool saas was queried over ssh!"
fi
run_wf_case "budget exhausted skips remaining pool -> unknown" real-script "$UNKNOWN_BOTH" \
  UNEXPECTED_RUNS_BUDGET=1 STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nEND|OK\n"
if [ -s "$stub/wf-ssh-pools" ]; then
  fail "[wf] exhausted budget still called ssh!"
fi
REASON_BOTH="$(for p in desktop saas; do printf 'unexpected runs (non-brain): %s unknown\nunexpected runs (disabled-brain): %s unknown\nunexpected runs reason: relay\n' "$p" "$p"; done)"
run_wf_case "unknown says why, with the fixed line only" unknown-reason "$REASON_BOTH"
run_wf_case "script/ssh crashes (empty output) -> unknown" crash-empty "$UNKNOWN_BOTH"
run_wf_case "script crashes halfway (missing 2nd verdict) -> unknown" crash-partial "$UNKNOWN_BOTH"
run_wf_case "script/ssh hangs -> killed by timeout, prints unknown" hang "$UNKNOWN_BOTH"
run_wf_case "script prints rubbish (exit 0) -> filtered out, prints unknown" rubbish "$UNKNOWN_BOTH"
run_wf_case "script prints valid + stray rubbish -> filtered out, prints unknown" mixed-rubbish "$UNKNOWN_BOTH"

# Point 5: refuse 0 and leading-zero values (like 08, which breaks bash octal arithmetic)
# without EVER failing the deploy; also missing script file must exit 0 with unknown!
for bad_env in "UNEXPECTED_RUNS_BUDGET=0" "UNEXPECTED_RUNS_BUDGET=08" \
               "UNEXPECTED_RUNS_SSH_TIMEOUT=0" "UNEXPECTED_RUNS_SSH_TIMEOUT=08" \
               "UNEXPECTED_RUNS_BUDGET=abc" "UNEXPECTED_RUNS_SSH_TIMEOUT=00s"; do
  run_wf_case "invalid timeout ${bad_env} falls back safely (never fails deploy)" real-script "$NONE_BOTH" \
    "$bad_env" STUB_KV="$GOOD_INDEX" STUB_RUNS="D|desktop-issue-cycle\nEND|OK\n"
done
# Missing deploy/hetzner/unexpected-runs.sh in cwd must still exit 0 and print unknown.
mkdir -p "$stub/empty-cwd"
out_miss=""; rc_miss=0
out_miss="$(cd "$stub/empty-cwd" && env PATH="$stub/wf-bin:$PATH" STUB_DIR="$stub" WF_SSH_MODE=real-script \
  UNEXPECTED_RUNS_SSH_TIMEOUT=6s UNEXPECTED_RUNS_BUDGET=30 \
  CELLS="desktop-cell-1=desktop saas-cell-1=saas" \
  bash -euo pipefail -c 'SSH_OPTS=(-o BatchMode=yes); TARGET="u@h"; '"$wf_block" 2>&1)" || rc_miss=$?
if [ "$rc_miss" -ne 0 ] || [ "$out_miss" != "$UNKNOWN_BOTH" ]; then
  fail "[wf] missing unexpected-runs.sh failed deploy or wrong output: rc=$rc_miss out=[$out_miss]"
fi

# Point 5: slow SSH connection (2s connect + SIGTERM-ignoring remote lock holder with 9>&- child)
# with pool_to=6s: ConnectTimeout=2 + remote_to=1 + kill_after=2 = 5s < 6s, so remote kills &
# releases deploy.lock strictly before runner SSH timeout, and block exits 0!
: > "$stub/slow-deploy.lock"
: > "$stub/slow-remote.log"
run_wf_case "slow SSH connection releases deploy.lock before runner timeout" slow-connect-lock "$UNKNOWN_BOTH" \
  CELLS="desktop-cell-1=desktop desktop-cell-2=desktop" UNEXPECTED_RUNS_SSH_TIMEOUT=6s UNEXPECTED_RUNS_BUDGET=20
grep -q -- '-o ConnectTimeout=2 -o BatchMode=yes -o ConnectTimeout=15' "$stub/wf-ssh-argv" \
  || fail "[wf] slow connection did not override ConnectTimeout before SSH_OPTS: $(cat "$stub/wf-ssh-argv" 2>/dev/null || true)"
if ! python3 -c 'import fcntl, sys; fd=open(sys.argv[1],"r+"); fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)' "$stub/slow-deploy.lock" 2>/dev/null; then
  fail "[wf] deploy.lock remained held after slow SSH connection timed out!"
fi
grep -q '^locked ' "$stub/slow-remote.log" || fail "[wf] slow connection case never held the lock (it proves nothing)"
# A remote command that starts later than ConnectTimeout allows for (login, a busy host)
# finds its time over: it never takes the lock, also not after the runner has gone.
: > "$stub/slow-remote.log"
run_wf_case "remote command starts too late: lock never taken" slow-connect-lock "$UNKNOWN_BOTH" \
  CELLS="desktop-cell-1=desktop desktop-cell-2=desktop" UNEXPECTED_RUNS_SSH_TIMEOUT=6s UNEXPECTED_RUNS_BUDGET=20 SLOW_START=5
for _ in $(seq 1 20); do grep -q '^gone ' "$stub/slow-remote.log" && break; sleep 0.5; done
grep -q '^gone [0-9]* rc=75$' "$stub/slow-remote.log" || fail "[wf] late remote command did not refuse: $(cat "$stub/slow-remote.log")"
if grep -q '^locked ' "$stub/slow-remote.log"; then fail "[wf] late remote command took deploy.lock"; fi

# Point 4: hanging remote query holding deploy.lock MUST be killed by the remote timeout
# (shorter than the runner SSH limit) and MUST NOT leave deploy.lock held!
lock_file="$stub/remote-deploy.lock"
: > "$lock_file"
t0=$SECONDS
rc_hang=0
"$stub/wf-bin/timeout" --kill-after=2s 2s bash -c '
  exec 9>"$1"
  python3 -c "import fcntl, os; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)" 9>&9
  trap "" TERM
  sleep 30
' _ "$lock_file" >/dev/null 2>&1 || rc_hang=$?
hang_s=$((SECONDS - t0))
if [ "$rc_hang" -eq 0 ] || [ "$hang_s" -ge 10 ]; then
  fail "[wf] remote lock-holding hang was not killed promptly (rc=$rc_hang, ${hang_s}s)"
fi
if ! python3 -c 'import fcntl, sys; fd=open(sys.argv[1],"r+"); fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)' "$lock_file" 2>/dev/null; then
  fail "[wf] deploy.lock remained held after hanging remote query timed out!"
fi
printf -- '--- [wf] hanging remote query released deploy.lock after %ss (rc=%s)\n' "$hang_s" "$rc_hang"

# The check a deploy runs on the host, here with this system's own `timeout`.
if command -v timeout >/dev/null && command -v flock >/dev/null; then
  tl="$(bash deploy/hetzner/time-limit-check.sh)"
  echo "$tl"
  [[ "$tl" =~ ^time\ limit\ on\ the\ host:\ (gnu|uutils),\ lock\ let\ go:\ yes$ ]] || fail "time-limit-check.sh: [$tl]"
fi

# 10. Real PostgreSQL 16 test (CI: --postgres).
if [ "${1:-}" = "--postgres" ]; then
  pg="unexpected-runs-pg-$$"
  docker run -d --name "$pg" -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa -e POSTGRES_PASSWORD=test postgres:16-alpine >/dev/null
  trap 'docker rm -f "$pg" >/dev/null 2>&1 || true; rm -rf "$stub"' EXIT
  pg_ready=0
  for _ in $(seq 1 30); do
    if docker exec -e PGPASSWORD=test "$pg" psql -h 127.0.0.1 -X -q -U elsa -d elsa -c 'SELECT 1' >/dev/null 2>&1; then
      pg_ready=1
      break
    fi
    sleep 1
  done
  if [ "$pg_ready" -ne 1 ]; then
    echo "FAIL: postgres container did not become ready on database 'elsa' over TCP within 30s" >&2
    exit 1
  fi
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<SQL
CREATE SCHEMA "Elsa";
CREATE TABLE "Elsa"."WorkflowInstances" (
  "Id" text PRIMARY KEY,
  "DefinitionId" text NOT NULL,
  "Status" text NOT NULL,
  "SubStatus" text NOT NULL,
  "ParentWorkflowInstanceId" text NULL
);
CREATE TABLE "Elsa"."KeyValuePairs" (
  "Id" text NOT NULL,
  "SerializedValue" text NOT NULL,
  "TenantId" text NULL,
  CONSTRAINT "PK_KeyValuePairs" PRIMARY KEY ("Id")
);
INSERT INTO "Elsa"."KeyValuePairs" ("Id", "SerializedValue", "TenantId")
VALUES ('tamma:brain-flows:production:index', '${GOOD_INDEX}', NULL);
SQL

  mkdir -p "$stub/pgbin"
  cat > "$stub/pgbin/docker" <<PGWRAP
#!/usr/bin/env bash
if [ "\$1" = "compose" ]; then
  shift
  while [ "\$#" -gt 0 ] && [ "\$1" != "exec" ]; do shift; done
  shift # exec
  args=()
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      -T) shift ;;
      -e) args+=(-e "\$2"); shift 2 ;;
      elsa-desktop-db) shift; break ;;
      *) args+=("\$1"); shift ;;
    esac
  done
  exec "$(command -v docker)" exec -i "\${args[@]}" "$pg" "\$@"
fi
exec "$(command -v docker)" "\$@"
PGWRAP
  chmod +x "$stub/pgbin/docker"
  printf 'FLOWS_CHANNEL=production\n' > "$stub/.env"

  run_pg() {
    local label="$1" want_rc="$2" want_a="$3" want_b="$4" want_reason="${5:-}" want_a_defs="${6:-}" want_b_defs="${7:-}"
    local rc=0 out="" err=""
    rm -f "$stub/pg-err"
    out="$(PATH="$stub/pgbin:$PATH" bash "$script" "$stub/docker-compose.cells.yml" desktop 2>"$stub/pg-err")" || rc=$?
    err="$(cat "$stub/pg-err")"
    printf -- '--- [pg] %s\n%s\n' "$label" "$out"
    [ "$rc" -eq "$want_rc" ] || fail "[pg] $label: exit $rc, want $want_rc"
    local expected="unexpected runs (non-brain): desktop ${want_a}"
    if [ -n "$want_a_defs" ]; then expected="${expected}"$'\n'"unexpected runs (non-brain) definitions: desktop ${want_a_defs}"; fi
    expected="${expected}"$'\n'"unexpected runs (disabled-brain): desktop ${want_b}"
    if [ -n "$want_b_defs" ]; then expected="${expected}"$'\n'"unexpected runs (disabled-brain) definitions: desktop ${want_b_defs}"; fi
    [ "$out" = "$expected" ] || fail "[pg] $label: [$out] != [$expected]"
    if [ -n "$want_reason" ]; then
      [ "$err" = "unexpected runs reason: ${want_reason}" ] || fail "[pg] $label: stderr [$err] != [unexpected runs reason: ${want_reason}]"
    elif [ -n "$err" ]; then
      fail "[pg] $label: expected empty stderr, got [$err]"
    fi
  }

  # Enabled Brain run + finished non-Brain + finished disabled-Brain -> none / none!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
INSERT INTO "Elsa"."WorkflowInstances" VALUES
  ('r-enabled', 'desktop-issue-cycle', 'Running', 'Suspended', NULL),
  ('r-fin-a',   'create-issues',       'Finished', 'Finished', NULL),
  ('r-fin-b',   'research',            'Finished', 'Finished', NULL);
SQL
  run_pg "enabled + finished old/disabled" 0 none none "" "" ""

  # Switched-off child under unfinished enabled parent -> none / some!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
INSERT INTO "Elsa"."WorkflowInstances" VALUES
  ('r-child-off', 'research', 'Running', 'Suspended', 'r-enabled');
SQL
  run_pg "switched-off child under enabled parent" 1 none some "" "" "research"

  # Add unfinished non-Brain workflow -> some / some!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa <<'SQL'
INSERT INTO "Elsa"."WorkflowInstances" VALUES
  ('r-nonbrain', 'create-issues', 'Running', 'Suspended', NULL);
SQL
  run_pg "non-brain + switched-off child" 1 some some "" "create-issues" "research"

  # Delete disabled child, keep only non-Brain -> some / none!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
    -c "DELETE FROM \"Elsa\".\"WorkflowInstances\" WHERE \"Id\" = 'r-child-off';"
  run_pg "non-brain only" 1 some none "" "create-issues" ""

  # Running-pool safety: hold row-level FOR UPDATE locks on WorkflowInstances in a live
  # transaction and prove MVCC read-only unexpected-runs.sh completes immediately without blocking!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
    -c 'BEGIN; SELECT * FROM "Elsa"."WorkflowInstances" FOR UPDATE; SELECT pg_sleep(6); COMMIT;' >/dev/null 2>&1 &
  lock_pid=$!
  sleep 1
  t0=$SECONDS
  run_pg "running pool with active FOR UPDATE row locks" 1 some none "" "create-issues" ""
  elapsed=$((SECONDS - t0))
  [ "$elapsed" -lt 4 ] || fail "[pg] unexpected-runs.sh blocked on FOR UPDATE row lock (${elapsed}s)"
  wait "$lock_pid" 2>/dev/null || true

  # Delete KeyValuePairs row -> flow list missing -> unknown / unknown!
  docker exec -i "$pg" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa \
    -c 'DELETE FROM "Elsa"."KeyValuePairs";'
  run_pg "missing flow index in KeyValuePairs" 1 unknown unknown "flow list missing" "" ""
fi

if [ "$failures" -gt 0 ]; then
  echo "test-unexpected-runs.sh: $failures failure(s)" >&2
  exit 1
fi
echo "all unexpected-runs checks passed"
