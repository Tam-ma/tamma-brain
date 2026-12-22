#!/usr/bin/env bash
# Runs the router contract (the command after --) and runs it again, with
# backoff, only while it fails the way a Lite version still on its way to an
# edge machine fails: one assertion that got a 401 whose body is exactly
# {"code":"unauthorized","message":"unauthorized: invalid bearer"} (an edge
# still serving the previous Lite version, which does not trust this run's
# contract seat key). Any other failure is returned as it is.
#
# Everything happens within CONTRACT_RETRY_BUDGET seconds (default 120) of
# the start: each attempt runs under `timeout` set to the time left, no
# attempt starts once it is spent, and an attempt that ends past it fails,
# even if it passed. LOG holds the last attempt's output (stdout and stderr).
#
#   contract-retry.sh LOG -- cargo test ... router_over_http ...
#
# CONTRACT_RETRY_CLOCK, CONTRACT_RETRY_SLEEP and CONTRACT_RETRY_TIMEOUT
# replace `date +%s`, `sleep` and `timeout` (tests).
set -uo pipefail

log="${1:-}"
[ -n "$log" ] && [ "${2:-}" = "--" ] && [ $# -ge 3 ] || {
  echo "usage: contract-retry.sh LOG -- COMMAND..." >&2; exit 2; }
shift 2

budget="${CONTRACT_RETRY_BUDGET:-120}"
clock="${CONTRACT_RETRY_CLOCK:-date +%s}"
nap="${CONTRACT_RETRY_SLEEP:-sleep}"
limit="${CONTRACT_RETRY_TIMEOUT:-timeout}"
now() { $clock; }

BODY='{"code":"unauthorized","message":"unauthorized: invalid bearer"}'

# The one failure worth waiting out: a single panic, an equality assertion
# whose message ends in exactly BODY, and the status it got was 401.
edge_lag() {
  [ "$(grep -c 'panicked at ' "$log")" = 1 ] || return 1
  grep -qxE '[[:space:]]*left: 401' "$log" || return 1
  grep -F "$BODY" "$log" | grep -qE "^assertion .left == right. failed: [^{}]*: \\{\"code\":\"unauthorized\",\"message\":\"unauthorized: invalid bearer\"\\}\$"
}

deadline=$(( $(now) + budget ))
wait_s=5
attempt=0
while :; do
  left=$(( deadline - $(now) ))
  if [ "$left" -le 0 ]; then
    echo "::error::router contract: still 401 invalid bearer after ${budget}s ($attempt attempts)"
    exit 1
  fi
  attempt=$((attempt + 1))
  $limit --kill-after=5s "${left}s" "$@" 2>&1 | tee "$log"
  status="${PIPESTATUS[0]}"
  if [ "$(( deadline - $(now) ))" -lt 0 ] || [ "$status" = 124 ] || [ "$status" = 137 ]; then
    echo "::error::router contract: attempt $attempt ran past the ${budget}s budget (exit $status)"
    [ "$status" = 0 ] && exit 124
    exit "$status"
  fi
  if [ "$status" = 0 ]; then
    [ "$attempt" = 1 ] || echo "router contract passed on attempt $attempt"
    exit 0
  fi
  if ! edge_lag; then exit "$status"; fi
  left=$(( deadline - $(now) ))
  if [ "$left" -le "$wait_s" ]; then
    echo "::error::router contract: still 401 invalid bearer after ${budget}s ($attempt attempts)"
    exit "$status"
  fi
  echo "::warning::router contract: 401 invalid bearer on attempt $attempt (an edge still on the previous Lite version?); again in ${wait_s}s"
  $nap "$wait_s"
  wait_s=$((wait_s * 2))
done
