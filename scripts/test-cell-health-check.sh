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
mid_image="ghcr.io/tam-ma/tamma-elsa:sha-89abcde"
old_image="ghcr.io/tam-ma/tamma-elsa:sha-65fa001"
digest="sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
hint="To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward\."
failures=0

b64() { if [ -n "$1" ]; then printf '%s' "$1" | base64 | tr -d '\n'; else printf -- '-'; fi; }
fx() { if [ -n "$1" ]; then tr -d '\n' < "$fixtures/$1"; fi; }
# fxc <fixture> <cell>: the fixture as answered by another cell of its pool.
fxc() { jq -c --arg c "$2" '.cell_id = $c' "$fixtures/$1"; }

# line <service> <pool> <image> <reads store> <health body> <manifest body> [digest]
# The digest is $digest unless given; "" stands for none collected ("-").
line() {
  local d="${7-$digest}"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${d:--}" "$4" "$(b64 "$5")" "$(b64 "$6")"
}

fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

# Options given to the check before the cells (--pending-ok).
OPTS=()

# expect <name> <want exit> <grep -E pattern on the output> <input> [expected cells...]
# With no expected cells, the cells are the services in the input.
expect() {
  local name="$1" want="$2" pattern="$3" input="$4"; shift 4
  local out status=0 cells=("$@")
  if [ "${#cells[@]}" -eq 0 ]; then
    while IFS=$'\t' read -r s p _; do [ -n "$s" ] && cells+=("$s=$p"); done <<<"$input"
  fi
  out="$(printf '%s' "$input" | bash "$check" ${OPTS[@]+"${OPTS[@]}"} ${cells[@]+"${cells[@]}"} 2>&1)" || status=$?
  printf -- '--- %s (exit %s)\n%s\n' "$name" "$status" "$out"
  if [ "$status" -ne "$want" ]; then
    fail "$name: exit $status, want $want"
  elif ! grep -qE -- "$pattern" <<<"$out"; then
    fail "$name: output does not match: $pattern"
  fi
  LAST_OUT="$out"
}

expect "new image, healthy" 0 \
  '^desktop-cell-1 cell_id=desktop-cell-1 pool=desktop ready=true image=ghcr\.io/tam-ma/tamma-elsa:sha-0123456 digest=sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef flows=\{"channel":"production","seq":42,"commit":"0123456789abcdef0123456789abcdef01234567","checked_at":"2026-12-22T10:00:00\+00:00","last_failure":null\}$' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")"

expect "rollback: sha-65fa001, ready, no flows, manifest without flow_store" 0 \
  '^saas-cell-1 cell_id=saas-cell-1 pool=saas ready=true image=ghcr\.io/tam-ma/tamma-elsa:sha-65fa001 digest=sha256:[0-9a-f]{64} flows: not reported \(old image\)$' \
  "$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "$(fx old-image-manifest.json)")"

expect "rollback: sha-65fa001 in a pool that reads the store" 1 \
  "^::error title=Elsa cell health::saas-cell-1: reports no flow store\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 1 "$(fx old-image-no-flows.json)" "$(fx old-image-manifest.json)")"

expect "intermediate image: no flows in health, manifest flow_store" 0 \
  '^saas-cell-1 .* flows: not reported \(old image\); manifest flow_store=\{"channel":"production","seq":41,.*"last_failure":null\}$' \
  "$(line saas-cell-1 saas "$mid_image" 1 "$(fx old-image-no-flows.json)" "$(fx intermediate-image-manifest.json)")"

expect "intermediate image, manifest reports a failed read" 1 \
  "saas-cell-1: last read of the flow store failed: store_unreachable\. $hint$" \
  "$(line saas-cell-1 saas "$mid_image" 1 "$(fx old-image-no-flows.json)" \
    "$(jq -c '.flow_store.last_failure = "store_unreachable"' "$fixtures/intermediate-image-manifest.json")")"

expect "not ready" 1 \
  "^::error title=Elsa cell health::desktop-cell-2: not ready \(reason: seeding\)\. $hint$" \
  "$(line desktop-cell-2 desktop "$new_image" 1 "$(fx not-ready.json)" "")"
grep -qE '^desktop-cell-2 .* ready=false reason=seeding image=' <<<"$LAST_OUT" || fail "not ready: reason not on the cell line"

expect "old image, not ready" 1 \
  "saas-cell-1: not ready \(reason: none given\)\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 0 "$(jq -c '.ready = false' "$fixtures/old-image-no-flows.json")" "")"

expect "seq missing" 1 \
  "^::error title=Elsa cell health::saas-cell-2: no flows from the flow store \(no seq\); the first flow store check has not finished \(no checked_at\)\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "$(fx seq-missing.json)" "")"
expect "seq missing, checked" 1 \
  "^::error title=Elsa cell health::saas-cell-2: no flows from the flow store \(no seq\)\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "$(jq -c '.flows.checked_at = "2026-12-22T10:00:00+00:00"' "$fixtures/seq-missing.json")" "")"

# Right after a start a cell serves from its database index and is ready
# before its first flow store check ends: checked_at is null until then.
# Strict, that fails; with --pending-ok it exits 3, unless anything else
# is wrong (then 1).
pending="the first flow store check has not finished \(no checked_at\)"
expect "checked_at null" 1 \
  "^::error title=Elsa cell health::desktop-cell-1: $pending\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx checked-at-pending.json)" "")"
grep -qE '^desktop-cell-1 .* flows=\{"channel":"production","seq":42,.*"checked_at":null,"last_failure":null\}$' <<<"$LAST_OUT" \
  || fail "checked_at null: cell line"
expect "checked_at missing" 1 \
  "^::error title=Elsa cell health::desktop-cell-1: $pending\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(jq -c 'del(.flows.checked_at)' "$fixtures/checked-at-pending.json")" "")"
expect "manifest flow_store, checked_at null" 1 \
  "^::error title=Elsa cell health::saas-cell-1: $pending\. $hint$" \
  "$(line saas-cell-1 saas "$mid_image" 1 "$(fx old-image-no-flows.json)" "$(fx manifest-checked-at-pending.json)")"

OPTS=(--pending-ok)
expect "pending ok: checked_at null" 3 \
  "^desktop-cell-1: waiting: $pending$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx checked-at-pending.json)" "")"
if grep -q '::error' <<<"$LAST_OUT"; then fail "pending ok: checked_at null printed an error"; fi
expect "pending ok: manifest flow_store, checked_at null" 3 \
  "^saas-cell-1: waiting: $pending$" \
  "$(line saas-cell-1 saas "$mid_image" 1 "$(fx old-image-no-flows.json)" "$(fx manifest-checked-at-pending.json)")"
expect "pending ok: checked_at set" 0 '^desktop-cell-1 .*"checked_at":"2026-12-22T10:00:00\+00:00"' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")"
expect "pending ok: old image, no flows" 0 '^saas-cell-1 .* flows: not reported \(old image\)$' \
  "$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "$(fx old-image-manifest.json)")"
expect "pending ok: old image in a pool that reads the store" 1 \
  "^::error title=Elsa cell health::saas-cell-1: reports no flow store\. $hint$" \
  "$(line saas-cell-1 saas "$old_image" 1 "$(fx old-image-no-flows.json)" "$(fx old-image-manifest.json)")"
expect "pending ok: checked_at null and not ready" 1 \
  "^::error title=Elsa cell health::desktop-cell-1: not ready \(reason: none given\); $pending\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(jq -c '.ready = false' "$fixtures/checked-at-pending.json")" "")"
expect "pending ok: checked_at null and a failed read" 1 \
  "desktop-cell-1: last read of the flow store failed: store_unreachable; $pending\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(jq -c '.flows.last_failure = "store_unreachable"' "$fixtures/checked-at-pending.json")" "")"
expect "pending ok: seq missing" 1 \
  "saas-cell-2: no flows from the flow store \(no seq\); $pending\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "$(fx seq-missing.json)" "")"
# One cell waiting and another failing: the failure wins.
expect "pending ok: one waiting, one not ready" 1 \
  "^::error title=Elsa cell health::desktop-cell-2: not ready \(reason: seeding\)\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx checked-at-pending.json)" "")
$(line desktop-cell-2 desktop "$new_image" 1 "$(fx not-ready.json)" "")"
grep -q '^desktop-cell-1: waiting: ' <<<"$LAST_OUT" || fail "one waiting, one not ready: waiting cell not printed"
expect "pending ok: one waiting, one missing" 1 \
  "^::error title=Elsa cell health::desktop-cell-2: no answer was collected\." \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx checked-at-pending.json)" "")" desktop-cell-1=desktop desktop-cell-2=desktop
expect "pending ok: one waiting, one healthy" 3 '^desktop-cell-1: waiting: ' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx checked-at-pending.json)" "")
$(line desktop-cell-2 desktop "$new_image" 1 "$(fxc new-image-healthy.json desktop-cell-2)" "")"
expect "pending ok: no cells expected" 1 'no Elsa cells to check' ""
OPTS=()

expect "last failure set" 1 \
  "^::error title=Elsa cell health::desktop-cell-1: last read of the flow store failed: bad_signature\. $hint$" \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx last-failure.json)" "")"

expect "no answer" 1 \
  "^::error title=Elsa cell health::saas-cell-2 did not answer GET /internal/brain/v1/health with JSON\. $hint$" \
  "$(line saas-cell-2 saas "$new_image" 1 "" "$(fx intermediate-image-manifest.json)")"

expect "health not JSON" 1 \
  'desktop-cell-2 did not answer' \
  "$(line desktop-cell-2 desktop "$new_image" 1 '<html>' "")"

# Only the allowed fields are printed, whatever else a cell sends.
expect "unexpected fields are not printed" 0 '^desktop-cell-1 .*flows=\{"channel":"production","seq":42,' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-extra-fields.json)" "")"
if grep -q secret <<<"$LAST_OUT"; then fail "unexpected field printed (health)"; fi
expect "unexpected fields in the manifest are not printed" 1 \
  'saas-cell-1: reports cell_id <array>, pool saas; not ready \(reason: <object>\)' \
  "$(line saas-cell-1 saas "$mid_image" 1 \
    "$(jq -c '.ready = false | .reason = {"secret":"x"} | .cell_id = ["secret"]' "$fixtures/old-image-no-flows.json")" \
    "$(jq -c '.secret = "x" | .flow_store.secret = "x" | .flow_store.commit = {"secret":"x"}' "$fixtures/intermediate-image-manifest.json")")"
if grep -q secret <<<"$LAST_OUT"; then fail "unexpected field printed (manifest, non-scalar values)"; fi

# The collection must hold every expected cell exactly once.
all=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
healthy4="$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")
$(line desktop-cell-2 desktop "$new_image" 1 "$(fxc new-image-healthy.json desktop-cell-2)" "")
$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "")
$(line saas-cell-2 saas "$old_image" 0 "$(fxc old-image-no-flows.json saas-cell-2)" "")"

expect "all four cells" 0 '^saas-cell-2 ' "$healthy4" "${all[@]}"

expect "missing cell" 1 '^::error title=Elsa cell health::saas-cell-2: no answer was collected\.' \
  "$(head -n 3 <<<"$healthy4")" "${all[@]}"

expect "only one healthy row" 1 '^::error title=Elsa cell health::desktop-cell-2: no answer was collected\.' \
  "$(head -n 1 <<<"$healthy4")" "${all[@]}"

expect "duplicated cell" 1 '^::error title=Elsa cell health::desktop-cell-1: reported more than once\.' \
  "$healthy4
$(head -n 1 <<<"$healthy4")" "${all[@]}"

expect "truncated row" 1 '^::error title=Elsa cell health::a collected row is malformed \(row 4, 6 of 7 fields\)' \
  "$(head -n 3 <<<"$healthy4")
$(printf 'saas-cell-2\tsaas\t%s\t%s\t0\t%s' "$old_image" "$digest" "$(b64 "$(fx old-image-no-flows.json)")")" "${all[@]}"
grep -q '::error title=Elsa cell health::saas-cell-2: no answer was collected' <<<"$LAST_OUT" \
  || fail "truncated row: the cell should count as missing"

expect "row cut inside the health field" 1 'a collected row is malformed \(row 1, 5 of 7 fields\)' \
  "$(printf 'desktop-cell-1\tdesktop\t%s\t%s\t1\t' "$new_image" "$digest")" desktop-cell-1=desktop

expect "row in the old six-field form" 1 'a collected row is malformed \(row 1, 6 of 7 fields\)' \
  "$(printf 'saas-cell-1\tsaas\t%s\t0\t%s\t-' "$old_image" "$(b64 "$(fx old-image-no-flows.json)")")" saas-cell-1=saas

# The digest is printed only as sha256:<64 lowercase hex>; anything else is
# "unknown", and never fails the cell.
expect "no digest collected" 0 '^saas-cell-1 .* image=ghcr\.io/tam-ma/tamma-elsa:sha-65fa001 digest=unknown flows: ' \
  "$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "" "")"
for bad in "ghcr.io/tam-ma/tamma-elsa@sha256:${digest#sha256:}" "sha256:${digest#sha256:}0" "sha256:ABCDEF${digest:13}" \
  "sha512:${digest#sha256:}" "sha256:\$(secret)" "<no value>"; do
  expect "digest not allowed: $bad" 0 '^desktop-cell-1 .* digest=unknown flows=' \
    "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "" "$bad")"
  if grep -qF -- "$bad" <<<"$LAST_OUT"; then fail "digest not allowed, but printed: $bad"; fi
done
expect "no digest on a cell with no health" 1 '^saas-cell-2 pool=saas image=.* digest=unknown health: no JSON answer$' \
  "$(line saas-cell-2 saas "$new_image" 1 "" "" "")"

expect "unexpected cell" 1 '^::error title=Elsa cell health::a collected row is for desktop-cell-9, not an expected cell' \
  "$healthy4
$(line desktop-cell-9 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")" "${all[@]}"

expect "cell in the wrong pool" 1 'saas-cell-1: collected as pool desktop, expected saas' \
  "$(line saas-cell-1 desktop "$old_image" 0 "$(fx old-image-no-flows.json)" "")" saas-cell-1=saas

# An answer from another cell, or another pool, is not this cell's health.
expect "health from another cell" 1 '^::error title=Elsa cell health::desktop-cell-2: reports cell_id desktop-cell-1, pool desktop\.' \
  "$(line desktop-cell-2 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")"
expect "health from another pool" 1 'saas-cell-1: reports cell_id saas-cell-1, pool desktop\.' \
  "$(line saas-cell-1 saas "$old_image" 0 "$(jq -c '.pool = "desktop"' "$fixtures/old-image-no-flows.json")" "")"

expect "no cells expected" 1 'no Elsa cells to check' "" 

# One bad cell fails the step, but every cell is still printed.
expect "mixed pools" 1 \
  '^saas-cell-1 .*flows: not reported \(old image\)$' \
  "$(line desktop-cell-1 desktop "$new_image" 1 "$(fx new-image-healthy.json)" "")
$(line saas-cell-1 saas "$old_image" 0 "$(fx old-image-no-flows.json)" "")
$(line desktop-cell-2 desktop "$new_image" 1 "$(fx not-ready.json)" "")"

# The workflow lists the cells from the compose file: each service with a
# CELL_ID, with its CELL_POOL.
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
echo "all cell health checks passed"
