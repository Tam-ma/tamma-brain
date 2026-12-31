#!/usr/bin/env bash
# Feeds deploy/hetzner/cell-log-summary.sh the logs in tests/cell-logs/ and
# checks what it prints: skipped flows rebuilt from checked fields, error
# counts by fixed category, never any message text, workflow command or
# secret-looking string, and always exit 0. Then runs the deploy workflow's
# own summary block, with a stub ssh, to check it runs for every cell before
# the health decision and survives a hung or failed fetch.
#
# Runs on Linux (CI's Ubuntu runner) and macOS.
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/cell-log-summary.sh"
fixtures="tests/cell-logs"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

now_ms() {
  local ns
  ns="$(date +%s%N 2>/dev/null || true)"
  if [[ "$ns" =~ ^[0-9]+$ ]]; then
    echo $(( ns / 1000000 ))
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import time; print(int(time.time() * 1000))'
  else
    echo $(( $(date +%s) * 1000 ))
  fi
}

# Every fixture must be committed (.txt: .gitignore ignores *.log).
for f in skip platform-events secret-tail stack-trace empty inject categories http brain-cell poller exception-type restart exception-adversarial start-marker http-edge poller-restart start-errors; do
  if [ ! -f "$fixtures/$f.txt" ]; then
    echo "fixture missing: $fixtures/$f.txt" >&2
    exit 1
  fi
done

# Never in any output: synthetic secrets, message text, workflow commands
# taken from a log.
FORBIDDEN=(FAKE Bearer @example hunter2 key= must-not-print '##[' '::warning::' Runner.cs /internal GET POST 'in 1' secret_value Fake.Secret TokenException MyTask platform_events/ 'listening on: http' 'Unknown startup hiccup')

# run <name> <cell> <file> [env...]: prints and keeps the output in OUT.
run() {
  local name="$1" cell="$2" file="$3" status=0; shift 3
  OUT="$(env "$@" bash "$script" "$cell" < "$file" 2>&1)" || status=$?
  printf -- '--- %s (exit %s)\n%s\n' "$name" "$status" "$OUT"
  [ "$status" -eq 0 ] || fail "$name: exit $status, want 0"
  local s
  for s in "${FORBIDDEN[@]}"; do
    if grep -qF -- "$s" <<<"$OUT"; then fail "$name: printed \"$s\""; fi
  done
  # Only our own workflow command (allowed definition id or <other> and count; no version/hash/reason).
  if grep -n -- '::' <<<"$OUT" | grep -vqE '^[0-9]+:::warning title=Elsa flow skipped::[A-Za-z0-9._-]+: [0-9]+ x ([a-z0-9-]+|<other>)$'; then
    fail "$name: a \"::\" other than the skip warning"
  fi
}
# want <name> <exact expected output>
want() { [ "$OUT" = "$2" ] || fail "$1: unexpected output"; }

run "skip line (coloured)" desktop-cell-1 "$fixtures/skip.txt"
want "skip line (coloured)" "skipped: desktop-cell-1 1 x desktop-coding
::warning title=Elsa flow skipped::desktop-cell-1: 1 x desktop-coding
log summary: desktop-cell-1 skipped=1 errors=0 errors_since_start=0 last start not in window"
if grep -qE '@|38251d2f|loosened_floor' <<<"$OUT"; then
  fail "skip line printed version, hash, or reason text: [$OUT]"
fi

run "known platform_events errors" saas-cell-1 "$fixtures/platform-events.txt"
want "known platform_events errors" "errors (since last start): saas-cell-1 3 x platform_events (known)
log summary: saas-cell-1 skipped=0 errors=3 errors_since_start=3 last start not in window"

run "secret-looking text" desktop-cell-2 "$fixtures/secret-tail.txt"
want "secret-looking text" "errors (since last start): desktop-cell-2 4 x other (no type)
log summary: desktop-cell-2 skipped=0 errors=4 errors_since_start=4 last start not in window"

run "stack trace" saas-cell-2 "$fixtures/stack-trace.txt"
want "stack trace" "errors (since last start): saas-cell-2 1 x other (System.InvalidOperationException)
log summary: saas-cell-2 skipped=0 errors=1 errors_since_start=1 last start not in window"

run "fixed categories" saas-cell-1 "$fixtures/categories.txt"
want "fixed categories" "errors (since last start): saas-cell-1 2 x DbCommand failed
errors (since last start): saas-cell-1 1 x Brain flow store
errors (since last start): saas-cell-1 1 x TenantCleanupRequestedTrigger
errors (since last start): saas-cell-1 1 x TenantDeleteRequestedTrigger
errors (since last start): saas-cell-1 1 x analytics rollup
errors (since last start): saas-cell-1 1 x other (no type)
log summary: saas-cell-1 skipped=0 errors=7 errors_since_start=7 last start not in window"

run "HTTP 5xx" c "$fixtures/http.txt"
want "HTTP 5xx" "errors (since last start): c 2 x HTTP 5xx health 503
errors (since last start): c 2 x HTTP not 5xx
errors (since last start): c 1 x HTTP 5xx other-route 500
errors (since last start): c 1 x HTTP 5xx other-route 502
log summary: c skipped=0 errors=6 errors_since_start=6 last start not in window"

run "Brain cell, sweeps, store and seeding" c "$fixtures/brain-cell.txt"
want "Brain cell, sweeps, store and seeding" "errors (since last start): c 2 x other (no type)
errors (since last start): c 1 x Brain cell cannot start
errors (since last start): c 1 x Brain cell fan-out
errors (since last start): c 1 x Brain cell faulted on resume
errors (since last start): c 1 x Brain cell start
errors (since last start): c 1 x Brain cell sub-flow start
errors (since last start): c 1 x Brain flow store check
errors (since last start): c 1 x JSON workflow seed
errors (since last start): c 1 x parked-run sweep
errors (since last start): c 1 x retention sweep
errors (since last start): c 1 x workflow seeding
log summary: c skipped=0 errors=12 errors_since_start=12 last start not in window"

# Start errors from background services and startup infrastructure: each gets
# its own fixed label; existing labels still win over new ones; malformed
# forms, unknown messages and non-anchored mentions stay "other (no type)"
# and never print text from the log.
run "cell start errors" saas-cell-1 "$fixtures/start-errors.txt"
want "cell start errors" "errors (before last start): saas-cell-1 1 x analytics rollup missing data seam
errors (before last start): saas-cell-1 1 x other (no type)
errors (since last start): saas-cell-1 2 x other (no type)
errors (since last start): saas-cell-1 1 x ADL loop rearm failed
errors (since last start): saas-cell-1 1 x ADL loop rearm skipped
errors (since last start): saas-cell-1 1 x ADL loop stalled
errors (since last start): saas-cell-1 1 x TenantCleanupRequestedTrigger
errors (since last start): saas-cell-1 1 x advisory lock connection string malformed
errors (since last start): saas-cell-1 1 x advisory lock lost
errors (since last start): saas-cell-1 1 x orphaned ADL cycle
errors (since last start): saas-cell-1 1 x orphaned cycle terminate failed
errors (since last start): saas-cell-1 1 x scheduled task failed
log summary: saas-cell-1 skipped=0 errors=13 errors_since_start=11"

# platform_events 3 lines after the poller's error, and 4 after the DbCommand
# one: known. Without it: their own labels.
run "poller" c "$fixtures/poller.txt"
want "poller" "errors (since last start): c 2 x platform_events (known)
errors (since last start): c 1 x DbCommand failed
errors (since last start): c 1 x exception while iterating
log summary: c skipped=0 errors=4 errors_since_start=4 last start not in window"

# The type at the start of one of the next 5 lines (or after "---> "),
# within the same entry; never the message after it.
run "exception type" c "$fixtures/exception-type.txt"
want "exception type" "errors (since last start): c 3 x other (no type)
errors (since last start): c 1 x other (Microsoft.EntityFrameworkCore.DbUpdateException)
errors (since last start): c 1 x other (System.AggregateException)
errors (since last start): c 1 x other (System.InvalidOperationException)
log summary: c skipped=0 errors=6 errors_since_start=6 last start not in window"

# Split around the last start marker (the second "Now listening on:").
run "before and since the last start" c "$fixtures/restart.txt"
want "before and since the last start" "errors (before last start): c 3 x HTTP 5xx health 503
errors (before last start): c 1 x Brain cell cannot start
errors (since last start): c 1 x Brain cell start
errors (since last start): c 1 x retention sweep
log summary: c skipped=0 errors=6 errors_since_start=2"

# The skip phrase inside an ERR message, a bad id, version, prefix or
# reason, "##[error]" and "::warning::" in the text: counts only. Only the
# exact ERR-level skip line is printed.
run "injection and near misses" desktop-cell-1 "$fixtures/inject.txt"
want "injection and near misses" "skipped: desktop-cell-1 1 x desktop-coding
::warning title=Elsa flow skipped::desktop-cell-1: 1 x desktop-coding
skipped: desktop-cell-1 7 x skipped (unparsed)
errors (since last start): desktop-cell-1 2 x other (no type)
log summary: desktop-cell-1 skipped=8 errors=2 errors_since_start=2 last start not in window"

run "empty log" desktop-cell-1 "$fixtures/empty.txt"
want "empty log" "log summary: desktop-cell-1 skipped=0 errors=0 errors_since_start=0 last start not in window"

run "no log at all" desktop-cell-1 /dev/null
want "no log at all" "log summary: desktop-cell-1 skipped=0 errors=0 errors_since_start=0 last start not in window"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# No PUBLIC_DEFINITION_IDS_FILE environment override in cell-log-summary.sh.
if grep -q 'PUBLIC_DEFINITION_IDS_FILE' "$script"; then
  fail "cell-log-summary.sh must not allow PUBLIC_DEFINITION_IDS_FILE override"
fi

# Private-looking lowercase skipped flow name: not in the shared public allowlist -> <other>,
# and no version suffix, hash, or skip reason text!
cat > "$tmp/priv-skip.txt" <<'LOG'
desktop-cell-1  | [10:00:00 WRN] Brain flow acme-private-flow@1.0.0-beta.1 (38251d2f…) skipped: loosened_floor
desktop-cell-1  | [10:00:01 WRN] Brain flow acme-private-flow@2.0.0 (9999aaaa…) skipped: custom_reason
LOG
run "skip line (private lowercase id -> <other>, counts only)" desktop-cell-1 "$tmp/priv-skip.txt"
want "skip line (private lowercase id -> <other>, counts only)" "skipped: desktop-cell-1 2 x <other>
::warning title=Elsa flow skipped::desktop-cell-1: 2 x <other>
log summary: desktop-cell-1 skipped=2 errors=0 errors_since_start=0 last start not in window"
if grep -qE 'acme-private-flow|1\.0\.0|beta|38251d2f|loosened_floor|custom_reason' <<<"$OUT"; then
  fail "skip line leaked private name, version, hash, or reason!"
fi

# Missing allowlist file tested with an ISOLATED COPY of cell-log-summary.sh (no unexpected-runs.sh beside it).
mkdir -p "$tmp/isolated"
cp "$script" "$tmp/isolated/cell-log-summary.sh"
iso_out="$(bash "$tmp/isolated/cell-log-summary.sh" desktop-cell-1 < "$fixtures/skip.txt" 2>&1)"
printf -- '--- skip line (isolated copy without allowlist)\n%s\n' "$iso_out"
want_iso="skipped: desktop-cell-1 1 x <other>
::warning title=Elsa flow skipped::desktop-cell-1: 1 x <other>
log summary: desktop-cell-1 skipped=1 errors=0 errors_since_start=0 last start not in window"
[ "$iso_out" = "$want_iso" ] || fail "isolated copy without allowlist did not fail closed to <other>"

# At most 20 distinct skip labels shown; the rest counted in one summary line.
for id in acceptance-criteria-authoring add-logging adl-orchestrator adr-authoring ambiguity-scoring \
          assessment backlog-prioritization blocker-diagnosis branch-cleanup branch-creation \
          branch-sync ci-health ci-with-debug-retry clarifying-questions clean-up-failed-tenant \
          code-review code-review-panel context-gathering create-issues create-tenant \
          db debug-by-environment debug-diagnosis debug-without-data debugging; do
  echo "c  | [10:00:00 WRN] Brain flow ${id}@1.0.0 (0123abcd…) skipped: loosened_floor"
done > "$tmp/many-skips.txt"
run "25 distinct public skips" c "$tmp/many-skips.txt"
[ "$(grep -c '^skipped: c 1 x ' <<<"$OUT")" -eq 20 ] || fail "25 skips: not 20 shown"
[ "$(grep -c '^::warning ' <<<"$OUT")" -eq 20 ] || fail "25 skips: not 20 warnings"
grep -q '^skipped: c 5 x (5 more flows)$' <<<"$OUT" || fail "25 skips: rest not counted"
grep -q '^log summary: c skipped=25 errors=0 errors_since_start=0 last start not in window$' <<<"$OUT" || fail "25 skips: total"

# Exception types: only complete, exact names in the fixed allowlist, at the
# start of a continuation line or right after a leading "---> ". Any unlisted
# name (even under System. or Elsa.) becomes "<other exception>".
run "adversarial exception types" c "$fixtures/exception-adversarial.txt"
want "adversarial exception types" "errors (since last start): c 4 x other (<other exception>)
errors (since last start): c 2 x other (no type)
errors (since last start): c 1 x other (Npgsql.PostgresException)
errors (since last start): c 1 x other (TaskCanceledException)
log summary: c skipped=0 errors=8 errors_since_start=8 last start not in window"

# Private exception types inside Elsa.* or System.* namespaces must NOT pass
# through; only exact allowlisted names are printed.
cat > "$tmp/priv-exc.txt" <<'LOG'
c  | [10:00:00 ERR] Failed executing step
c  | Elsa.PrivateExampleException: secret details
c  | [10:00:01 ERR] Another failure
c  | System.PrivateExampleException: secret details
c  | [10:00:02 ERR] Inner private exception
c  |  ---> Elsa.Custom.InternalLeakException: secret details
LOG
run "private exception names under Elsa/System -> <other exception>" c "$tmp/priv-exc.txt"
want "private exception names under Elsa/System -> <other exception>" "errors (since last start): c 3 x other (<other exception>)
log summary: c skipped=0 errors=3 errors_since_start=3 last start not in window"
if grep -qE 'PrivateExampleException|InternalLeakException' <<<"$OUT"; then
  fail "private exception name leaked into cell-log-summary output: [$OUT]"
fi

# Only a full INF header starts the app: not a continuation line, not the
# text inside a message, not another level.
run "start marker" c "$fixtures/start-marker.txt"
want "start marker" "errors (before last start): c 1 x other (no type)
errors (since last start): c 2 x other (no type)
log summary: c skipped=0 errors=3 errors_since_start=2"

# HTTP first: platform_events in the path is still HTTP; whitespace in the
# path is not parsed.
run "HTTP edge cases" c "$fixtures/http-edge.txt"
want "HTTP edge cases" "errors (since last start): c 1 x HTTP 5xx health 503
errors (since last start): c 1 x HTTP 5xx other-route 502
errors (since last start): c 1 x HTTP unparsed
log summary: c skipped=0 errors=3 errors_since_start=3 last start not in window"

# The poller lookahead stops at a start and at the next ERR/FTL entry.
run "poller lookahead bounds" c "$fixtures/poller-restart.txt"
want "poller lookahead bounds" "errors (before last start): c 1 x DbCommand failed
errors (since last start): c 1 x DbCommand failed
errors (since last start): c 1 x other (no type)
log summary: c skipped=0 errors=3 errors_since_start=2"

# More than 15 labels in a section: 14 labels, then the rest in one line.
for i in $(seq 500 517); do
  echo "c  | [10:00:00 ERR] HTTP GET /x responded $i in 1.0 ms"
done > "$tmp/many-labels.txt"
run "18 labels" c "$tmp/many-labels.txt"
[ "$(grep -c '^errors (since last start): ' <<<"$OUT")" -eq 15 ] || fail "18 labels: section not 15 lines"
grep -q '^errors (since last start): c 1 x HTTP 5xx other-route 513$' <<<"$OUT" || fail "18 labels: 14th label missing"
grep -q '^errors (since last start): c 4 x (4 more labels)$' <<<"$OUT" || fail "18 labels: rest not counted"
grep -q '^errors (since last start): c 1 x HTTP 5xx other-route 514$' <<<"$OUT" && fail "18 labels: 15th label shown"

# 10,000 unlisted System.Type<N>Exception entries over 20,000 lines: bounded work,
# well under 2.5s, and every unlisted name collapses into "<other exception>".
for i in $(seq 1 10000); do
  printf 'c  | [10:00:00 ERR] Distinct %s\nc  | System.Type%sException: x\n' "$i" "$i"
done > "$tmp/distinct.txt"
t0="$(now_ms)"
OUT="$(bash "$script" c < "$tmp/distinct.txt")"
ms=$(( $(now_ms) - t0 ))
printf -- '--- 10,000 unlisted exception entries (%sms)\n%s\n' "$ms" "$(tail -n 2 <<<"$OUT")"
[ "$ms" -lt 2500 ] || fail "10,000 unlisted exceptions: ${ms}ms"
[ "$(grep -c '^errors (since last start): ' <<<"$OUT")" -eq 1 ] || fail "10,000 unlisted exceptions: expected 1 collapsed line"
grep -q '^errors (since last start): c 10000 x other (<other exception>)$' <<<"$OUT" || fail "10,000 unlisted exceptions: missing <other exception>"
grep -q '^log summary: c skipped=0 errors=10000 errors_since_start=10000 last start not in window$' <<<"$OUT" || fail "10,000 unlisted exceptions: summary"

# 20k lines through a pipe under pipefail: the writer must not get SIGPIPE.
{
  for i in $(seq 1 20000); do
    case $((i % 1000)) in
      0) echo "c  | [10:00:00 ERR] Failed executing DbCommand (1ms) row $i" ;;
      500) echo "c  | [10:00:00 WRN] Brain flow bulk-$i@1.0.0 (deadbeef…) skipped: loosened_floor" ;;
      *) echo "c  | [10:00:00 INF] line $i of a long log with some padding to make it longer than a pipe buffer" ;;
    esac
  done
} > "$tmp/big.txt"
[ "$(wc -l < "$tmp/big.txt")" -eq 20000 ] || fail "big log: not 20000 lines"
status=0
OUT="$(cat "$tmp/big.txt" | bash "$script" c)" || status=$?
printf -- '--- 20k lines (exit %s)\n%s\n' "$status" "$(tail -n 3 <<<"$OUT")"
[ "$status" -eq 0 ] || fail "20k lines: pipeline exit $status"
grep -q '^log summary: c skipped=20 errors=20 errors_since_start=20 last start not in window$' <<<"$OUT" || fail "20k lines: wrong summary"
grep -q '^errors (since last start): c 20 x DbCommand failed$' <<<"$OUT" || fail "20k lines: wrong category"

# Oversized input: "truncated", nothing else.
run "oversized input" c "$tmp/big.txt" CELL_LOG_MAX_BYTES=100000
want "oversized input" "log summary: c truncated"

# A command that hangs, fails, or prints a skip line.
status=0
SECONDS=0
OUT="$(CELL_LOG_TIMEOUT=2s bash "$script" c -- sleep 30)" || status=$?
printf -- '--- hung command (exit %s, %ss)\n%s\n' "$status" "$SECONDS" "$OUT"
[ "$status" -eq 0 ] && [ "$OUT" = "log summary: c unknown" ] || fail "hung command: $OUT"
[ "$SECONDS" -lt 10 ] || fail "hung command: took ${SECONDS}s"
OUT="$(bash "$script" c -- false)" || fail "failed command: exit status"
[ "$OUT" = "log summary: c unknown" ] || fail "failed command: $OUT"
OUT="$(bash "$script" c -- cat "$fixtures/skip.txt")" || fail "command: exit status"
grep -q '^log summary: c skipped=1 errors=0 errors_since_start=0 last start not in window$' <<<"$OUT" || fail "command: $OUT"

# No timeout/gtimeout/python3 in PATH: clear error on stderr, "unknown" on
# stdout, exit 0.
mkdir -p "$tmp/empty-bin"
status=0
OUT="$(PATH="$tmp/empty-bin" /bin/bash "$script" c -- true 2>"$tmp/no-timeout.err")" || status=$?
ERR="$(cat "$tmp/no-timeout.err")"
printf -- '--- no timeout tool (exit %s)\nstdout: %s\nstderr: %s\n' "$status" "$OUT" "$ERR"
[ "$status" -eq 0 ] && [ "$OUT" = "log summary: c unknown" ] || fail "no timeout tool: stdout=$OUT"
grep -q 'needs timeout' <<<"$ERR" || fail "no timeout tool: missing clear stderr message ($ERR)"

run "bad cell name" 'x;echo hi' "$fixtures/empty.txt"
want "bad cell name" "log summary: invalid-cell unknown"

# awk failing: "unknown", exit 0.
mkdir -p "$tmp/bin"
printf '#!/bin/sh\nexit 2\n' > "$tmp/bin/awk"
chmod +x "$tmp/bin/awk"
status=0
OUT="$(PATH="$tmp/bin:$PATH" bash "$script" c < "$fixtures/skip.txt")" || status=$?
printf -- '--- awk fails (exit %s)\n%s\n' "$status" "$OUT"
[ "$status" -eq 0 ] && [ "$OUT" = "log summary: c unknown" ] || fail "awk fails: $OUT"
rm -f "$tmp/bin/awk"

# The deploy workflow's own runner block, from asking whose files are on the host up to
# and including the health decision, run with stub ssh and health check: the
# summary must print for every cell before the health check runs, on the
# success and the failure path, whatever ssh does.
wf=".github/workflows/deploy-hetzner.yml"
block="$(awk '
  /^          HOST_FILES_OURS=""$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^              ssh .*timeout --kill-after=5s 30s bash -s"$/ { wait_seen = 1 }
  wait_seen && /^          fi$/ { exit }
' "$wf")"
grep -q 'cell-log-summary.sh' <<<"$block" || fail "workflow: no log summary in the runner block"
grep -q 'bash deploy/hetzner/cell-health-wait.sh ' <<<"$block" || fail "workflow: no health wait in the runner block"
cat > "$tmp/bin/ssh" <<'STUB'
#!/usr/bin/env bash
cmd="${*: -1}"
case "$cmd" in
  *"/deploy-attempt.txt") printf '%s\n' "$STUB_ATTEMPT" ;;
  *"/deploy-cells.txt" | *"/deploy-cells.txt 2>/dev/null") printf 'desktop-cell-1=desktop saas-cell-1=saas \n' ;;
  "cat "*) printf 'rows\n' ;;
  *" logs --no-color --since 30m --tail 20000 "*)
    case "$STUB_SSH" in
      ok) cat "$STUB_FIXTURE" ;;
      hang) sleep 30 ;;
      fail) exit 255 ;;
    esac ;;
  *) exit 2 ;;
esac
STUB
mkdir -p "$tmp/wf/deploy/hetzner"
cp "$script" deploy/hetzner/unexpected-runs.sh "$tmp/wf/deploy/hetzner/"
cat > "$tmp/wf/deploy/hetzner/cell-health-check.sh" <<'STUB'
#!/usr/bin/env bash
cat >/dev/null
echo "HEALTH CHECK"
exit "${STUB_HEALTH:-0}"
STUB
# The wait (deploy/hetzner/cell-health-wait.sh) ends with the strict check:
# its stub gets the rows the block read, and the ssh command to collect with.
cat > "$tmp/wf/deploy/hetzner/cell-health-wait.sh" <<'STUB'
#!/usr/bin/env bash
[ "$(cat "$1")" = "rows" ] || { echo "wait: rows $(cat "$1")"; exit 9; }
[ "$2" = deploy/hetzner/cell-collect-again.sh ] || { echo "wait: stdin $2"; exit 9; }
shift 2
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
[ "${2-}" = ssh ] || { echo "wait: command ${2-}"; exit 9; }
echo "HEALTH CHECK"
exit "${STUB_HEALTH:-0}"
STUB
chmod +x "$tmp/bin/ssh"
mkdir -p "$tmp/ssh-dir"
root="$PWD"
for mode in ok hang fail; do
  for deploy_status in 0 1; do
    status=0
    OUT="$(cd "$tmp/wf" && PATH="$tmp/bin:$PATH" STUB_SSH="$mode" STUB_FIXTURE="$root/$fixtures/skip.txt" \
      CELL_LOG_TIMEOUT=2s CELLS="desktop-cell-1=desktop saas-cell-1=saas " DEPLOY_STATUS="$deploy_status" \
      STAGE_DIR=this-attempt STUB_ATTEMPT=this-attempt TARGET=host SSH_DIR="$tmp/ssh-dir" bash -eo pipefail -c "SSH_OPTS=(); $block")" || status=$?
    name="workflow block, ssh $mode, deploy status $deploy_status"
    printf -- '--- %s (exit %s)\n%s\n' "$name" "$status" "$OUT"
    [ "$status" -eq "$deploy_status" ] || fail "$name: exit $status"
    [ "$(tail -n1 <<<"$OUT")" = "HEALTH CHECK" ] || fail "$name: health check not last"
    for c in desktop-cell-1 saas-cell-1; do
      if [ "$mode" = ok ]; then
        grep -q "^log summary: $c skipped=1 errors=0 errors_since_start=0 last start not in window$" <<<"$OUT" || fail "$name: no summary for $c"
      else
        grep -q "^log summary: $c unknown$" <<<"$OUT" || fail "$name: no unknown for $c"
      fi
    done
  done
done

# Files that an earlier deploy left on the host: their health rows don't reach the health check.
status=0
OUT="$(cd "$tmp/wf" && PATH="$tmp/bin:$PATH" STUB_SSH=ok STUB_FIXTURE="$root/$fixtures/skip.txt" \
  CELL_LOG_TIMEOUT=2s CELLS="desktop-cell-1=desktop saas-cell-1=saas " DEPLOY_STATUS=0 \
  STAGE_DIR=this-attempt STUB_ATTEMPT=earlier-attempt TARGET=host SSH_DIR="$tmp/ssh-dir" bash -eo pipefail -c "SSH_OPTS=(); $block")" || status=$?
[ "$status" -eq 9 ] && grep -qx 'wait: rows ' <<<"$OUT" || fail "rows of an earlier deploy were used (exit $status): $OUT"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all cell log summary checks passed"
