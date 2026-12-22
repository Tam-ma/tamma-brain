#!/usr/bin/env bash
# Feeds deploy/hetzner/cell-log-summary.sh the logs in tests/cell-logs/ and
# checks what it prints: skipped flows in full, error counts by kind only
# (never a message body, a tail or a stack trace), the ending line, and that
# it always exits 0. Also checks that the deploy workflow runs it.
set -euo pipefail
cd "$(dirname "$0")/.."

script="deploy/hetzner/cell-log-summary.sh"
fixtures="tests/cell-logs"
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

# run <name> <cell> <file>: prints and keeps the output in OUT.
run() {
  local status=0
  OUT="$(bash "$script" "$2" < "$3" 2>&1)" || status=$?
  printf -- '--- %s (exit %s)\n%s\n' "$1" "$status" "$OUT"
  [ "$status" -eq 0 ] || fail "$1: exit $status, want 0"
}
# want <name> <exact expected output>
want() { [ "$OUT" = "$2" ] || fail "$1: unexpected output"; }
# absent <name> <fixed string>...
absent() {
  local name="$1"; shift
  for s in "$@"; do
    if grep -qF -- "$s" <<<"$OUT"; then fail "$name: printed \"$s\""; fi
  done
}

run "skip line" desktop-cell-1 "$fixtures/skip.log"
want "skip line" "skipped: desktop-cell-1 desktop-cell-1  | [10:00:02 WRN] Brain flow desktop-coding@1.0.0 (38251d2f…) skipped: loosened_floor
::warning title=Elsa flow skipped::desktop-cell-1: desktop-cell-1  | [10:00:02 WRN] Brain flow desktop-coding@1.0.0 (38251d2f…) skipped: loosened_floor
log summary: desktop-cell-1 skipped=1 errors=0"
grep -q $'\033' <<<"$OUT" && fail "skip line: escape sequence printed"

run "known platform_events errors" saas-cell-1 "$fixtures/platform-events.log"
want "known platform_events errors" "errors: saas-cell-1 3 x platform_events (known)
log summary: saas-cell-1 skipped=0 errors=3"

run "secret-looking tail" desktop-cell-2 "$fixtures/secret-tail.log"
want "secret-looking tail" "errors: desktop-cell-2 2 x Provider call failed
errors: desktop-cell-2 1 x Webhook rejected secret
log summary: desktop-cell-2 skipped=0 errors=3"
absent "secret-looking tail" FAKE Bearer hunter2 api_key status

run "stack trace" saas-cell-2 "$fixtures/stack-trace.log"
want "stack trace" "errors: saas-cell-2 1 x Unhandled exception in workflow runner
log summary: saas-cell-2 skipped=0 errors=1"
absent "stack trace" must-not-print InvalidOperationException Runner.cs " at "

run "empty log" desktop-cell-1 "$fixtures/empty.log"
want "empty log" "log summary: desktop-cell-1 skipped=0 errors=0"

run "no log at all" desktop-cell-1 /dev/null
want "no log at all" "log summary: desktop-cell-1 skipped=0 errors=0"

# More than 10 kinds: the 10 most frequent, then by name. Kinds are cut to
# 80 characters and keep only [A-Za-z0-9 ._-].
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
{
  for k in 01 02 03 04 05 06 07 08 09 10 11 12; do
    for _ in $(seq 1 "$((10#$k))"); do echo "c  | [10:00:00 ERR] Kind $k failed: body"; done
  done
  printf 'c  | [10:00:00 FTL] %s$ç;tail\n' "$(printf 'L%.0s' $(seq 1 100))"
} > "$tmp/many.log"
run "more than 10 kinds" c "$tmp/many.log"
[ "$(grep -c '^errors: ' <<<"$OUT")" -eq 10 ] || fail "more than 10 kinds: not 10 kinds"
[ "$(grep -m1 '^errors: ' <<<"$OUT")" = "errors: c 12 x Kind 12 failed" ] || fail "more than 10 kinds: not by count"
grep -q '^errors: c 3 x Kind 03 failed$' <<<"$OUT" || fail "more than 10 kinds: tenth kind missing"
grep -q '^log summary: c skipped=0 errors=79$' <<<"$OUT" || fail "more than 10 kinds: total"
awk 'BEGIN{s=sprintf("%080d",0);gsub(/0/,"L",s);print "c  | [10:00:00 FTL] " s "$x"}' > "$tmp/long.log"
run "long kind" c "$tmp/long.log"
want "long kind" "errors: c 1 x $(printf 'L%.0s' $(seq 1 80))
log summary: c skipped=0 errors=1"

# A skip line is cut to 300 characters.
{ printf 'c  | [10:00:00 WRN] Brain flow x@1.0.0 (0123abcd…) skipped: '; printf 'r%.0s' $(seq 1 400); echo; } > "$tmp/long-skip.log"
run "long skip line" c "$tmp/long-skip.log"
line="$(grep -m1 '^skipped: c ' <<<"$OUT")"
[ "${#line}" -le $((300 + 11)) ] || fail "long skip line: ${#line} characters"

# 20k lines through a pipe under pipefail: the writer must not get SIGPIPE.
{
  for i in $(seq 1 20000); do
    case $((i % 1000)) in
      0) echo "c  | [10:00:00 ERR] Bulk failure: row $i" ;;
      500) echo "c  | [10:00:00 WRN] Brain flow bulk-$i@1.0.0 (deadbeef…) skipped: loosened_floor" ;;
      *) echo "c  | [10:00:00 INF] line $i of a long log with some padding to make it longer than a pipe buffer" ;;
    esac
  done
} > "$tmp/big.log"
[ "$(wc -l < "$tmp/big.log")" -eq 20000 ] || fail "big log: not 20000 lines"
status=0
OUT="$(cat "$tmp/big.log" | bash "$script" c)" || status=$?
printf -- '--- 20k lines (exit %s)\n%s\n' "$status" "$(tail -n 3 <<<"$OUT")"
[ "$status" -eq 0 ] || fail "20k lines: pipeline exit $status"
grep -q '^log summary: c skipped=20 errors=20$' <<<"$OUT" || fail "20k lines: wrong summary"
grep -q '^errors: c 20 x Bulk failure$' <<<"$OUT" || fail "20k lines: wrong kind"

# A cell name that is not one: nothing of it printed.
run "bad cell name" 'x;echo hi' "$fixtures/empty.log"
want "bad cell name" "log summary: invalid-cell unknown"

# awk failing: "unknown", exit 0.
mkdir -p "$tmp/bin"
printf '#!/bin/sh\nexit 2\n' > "$tmp/bin/awk"
chmod +x "$tmp/bin/awk"
status=0
OUT="$(PATH="$tmp/bin:$PATH" bash "$script" c < "$fixtures/skip.log")" || status=$?
printf -- '--- awk fails (exit %s)\n%s\n' "$status" "$OUT"
[ "$status" -eq 0 ] || fail "awk fails: exit $status"
[ "$OUT" = "log summary: c unknown" ] || fail "awk fails: $OUT"

# The deploy runs it for every cell, after the health rows are collected,
# and never fails on it.
wf=".github/workflows/deploy-hetzner.yml"
grep -qF 'bash deploy/hetzner/cell-log-summary.sh "$svc" <<<"$LOG" || echo "log summary: $svc unknown"' "$wf" \
  || fail "deploy workflow does not run the log summary"
grep -qF 'logs --no-color --since 30m' "$wf" || fail "deploy workflow: logs command"
ln_rows="$(grep -n 'ROWS="$(ssh' "$wf" | head -n1 | cut -d: -f1)"
ln_sum="$(grep -n 'cell-log-summary.sh' "$wf" | head -n1 | cut -d: -f1)"
[ -n "$ln_rows" ] && [ -n "$ln_sum" ] && [ "$ln_sum" -gt "$ln_rows" ] || fail "deploy workflow: summary not after the health rows"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all cell log summary checks passed"
