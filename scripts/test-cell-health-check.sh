#!/usr/bin/env bash
# Feeds deploy/hetzner/cell-health-check.sh the cell answers in
# tests/cell-health/ and checks which pass and what is printed. Also checks
# that the deploy finds the four cells and their pools in
# deploy/docker-compose.cells.yml.
set -euo pipefail
cd "$(dirname "$0")/.."

check="deploy/hetzner/cell-health-check.sh"
fixtures="tests/cell-health"
new_image="ghcr.io/tam-ma/tamma-elsa:sha-0123456"
old_image="ghcr.io/tam-ma/tamma-elsa:sha-65fa001"
hint="To go back, set the pool's previous image tag and deploy\."
failures=0

b64() { if [ -n "$1" ]; then printf '%s' "$1" | base64 | tr -d '\n'; else printf -- '-'; fi; }
fx() { if [ -n "$1" ]; then tr -d '\n' < "$fixtures/$1"; fi; }

# line <service> <pool> <image> <reads store> <health body> <manifest body>
line() { printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$(b64 "$5")" "$(b64 "$6")"; }

# expect <name> <want exit> <grep -E pattern on the output> <input>
expect() {
  local out status=0
  out="$(printf '%s' "$4" | bash "$check" 2>&1)" || status=$?
  printf -- '--- %s (exit %s)\n%s\n' "$1" "$status" "$out"
  if [ "$status" -ne "$2" ]; then
    echo "FAIL: $1: exit $status, want $2"; failures=$((failures + 1))
  elif ! grep -qE -- "$3" <<<"$out"; then
    echo "FAIL: $1: output does not match: $3"; failures=$((failures + 1))
  fi
}

expect "new image, healthy" 0 \
  '^desktop-cell-1 cell_id=desktop-cell-1 pool=desktop ready=true image=ghcr\.io/tam-ma/tamma-elsa:sha-0123456 flows=\{"channel":"production","seq":42,"commit":"0123456789abcdef0123456789abcdef01234567","checked_at":"2026-12-22T10:00:00\+00:00","last_failure":null\}$' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")"

expect "old image, no flows, pool without the store" 0 \
  '^saas-cell-1 cell_id=saas-cell-1 pool=saas ready=true image=ghcr\.io/tam-ma/tamma-elsa:sha-65fa001 flows: not reported \(old image\)$' \
  "$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "")"

expect "old image, no flows, manifest flow_store as the fallback" 0 \
  '^saas-cell-1 .* flows: not reported \(old image\); manifest flow_store=\{"channel":"production","seq":41,.*"last_failure":null\}$' \
  "$(line saas-cell-1 saas "$old_image" 1 "$(fx old-image-no-flows.json)" "$(fx old-image-manifest.json)")"

expect "old image, pool reads the store, manifest has none" 1 \
  "^::error title=Elsa cell health::saas-cell-1: reports no flow store\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 1 "$(fx old-image-no-flows.json)" "")"

expect "old image, manifest reports a failed read" 1 \
  "saas-cell-1: last read of the flow store failed: store_unreachable\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 1 "$(fx old-image-no-flows.json)" \
    "$(jq -c '.flow_store.last_failure = "store_unreachable"' "$fixtures/old-image-manifest.json")")"

expect "not ready" 1 \
  "^::error title=Elsa cell health::desktop-cell-2: not ready \(reason: seeding\)\. $hint$" \
  "$(line desktop-cell-2 desktop "$new_image" 1 "$(fx not-ready.json)" "")"

expect "old image, not ready" 1 \
  "saas-cell-1: not ready \(reason: none given\)\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 0 "$(jq -c '.ready = false' "$fixtures/old-image-no-flows.json")" "")"

expect "seq missing" 1 \
  "^::error title=Elsa cell health::saas-cell-2: no flows from the flow store \(no seq\)\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "$(fx seq-missing.json)" "")"

expect "last failure set" 1 \
  "^::error title=Elsa cell health::desktop-cell-1: last read of the flow store failed: bad_signature\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx last-failure.json)" "")"

expect "no answer, manifest still fetched" 1 \
  "^::error title=Elsa cell health::saas-cell-2 did not answer GET /internal/brain/v1/health with JSON\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "" "$(fx old-image-manifest.json)")"

expect "health not JSON" 1 \
  'desktop-cell-2 did not answer' \
  "$(line desktop-cell-2 desktop "$new_image" 1 '<html>' "")"

expect "no cells" 1 'no Elsa cells to check' ""

# One bad cell fails the step, but every cell is still printed.
expect "mixed pools" 1 \
  '^saas-cell-1 .*flows: not reported \(old image\)$' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")
$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "")
$(line desktop-cell-2 desktop "$new_image" 1 "$(fx not-ready.json)" "")"

# The workflow lists the cells from the compose file: each service with a
# CELL_ID, with its CELL_POOL.
if command -v yq >/dev/null 2>&1; then
  cells="$(yq -r '.services | to_entries | .[] | select(.value.environment.CELL_ID != null) | .key + "=" + .value.environment.CELL_POOL' \
    deploy/docker-compose.cells.yml | tr '\n' ' ')"
  echo "--- cells in the compose file: $cells"
  if [ "$cells" != "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas " ]; then
    echo "FAIL: compose cells: $cells"; failures=$((failures + 1))
  fi
elif [ -n "${CI:-}" ]; then
  echo "FAIL: yq is needed in CI"; failures=$((failures + 1))
else
  echo "--- yq not installed: the compose cell list is checked in CI only"
fi

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all cell health checks passed"
