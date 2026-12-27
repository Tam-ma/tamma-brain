#!/usr/bin/env bash
# Tests deploy/hetzner/cell-flow-lists.py and .github/workflows/cell-flow-lists.yml.
set -euo pipefail
cd "$(dirname "$0")/.."

parser="deploy/hetzner/cell-flow-lists.py"
workflow=".github/workflows/cell-flow-lists.yml"
image="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
image_other="ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0"
digest="sha256:e6abfb55239ccaa9ab19aaa32368cd253ce4c24353e214c3e16ed7bc6a9c5f21"
digest_other="sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
commit="70cde46bb2544887a9ba0560e71319293adcf6bf"
sha_a="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha_b="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
sha_c="cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
sha_d="dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
all=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
failures=0

fail() { echo "FAIL: $1"; failures=$((failures + 1)); }
b64() { if [ -n "$1" ]; then printf '%s' "$1" | base64 | tr -d '\n'; else printf -- '-'; fi; }
row() { printf '%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$(b64 "$5")"; }
row_raw_b64() { printf '%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5"; }

expect() {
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

# Same desktop pool content, different checked_at timestamp.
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

healthy4="$(row desktop-cell-1 desktop "$image" "$digest" "$desktop_manifest_1")
$(row desktop-cell-2 desktop "$image" "$digest" "$desktop_manifest_2")
$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$saas_manifest_2")"

expect "all four cells healthy (different checked_at and pool lists)" 0 \
  "^cell=desktop-cell-1 pool=desktop image=ghcr\.io/tam-ma/tamma-elsa:sha-7b9904a digest=$digest engine_version=27$" \
  "$healthy4" "${all[@]}"
grep -qE "^  store channel=production seq=173 commit=$commit checked_at=2026-12-26T10:00:00\.1234567\+00:00 last_failure=null$" <<<"$LAST_OUT" \
  || fail "healthy4: store line mismatch"
grep -qE "^  flow desktop-coding 1\.0\.0 sha256=$sha_a pools=\[desktop\] calls=\{desktop-debug:\^1\.0\.0,desktop-subtask:1\.0\.0\}$" <<<"$LAST_OUT" \
  || fail "healthy4: desktop-coding flow line mismatch"
grep -qE "^  flow research 1\.1\.0 sha256=$sha_b pools=\[desktop,saas\] calls=\{\}$" <<<"$LAST_OUT" \
  || fail "healthy4: research flow line mismatch (pools should be sorted)"
grep -qE "^  left_out none$" <<<"$LAST_OUT" \
  || fail "healthy4: expected left_out none"
if grep -qE 'requires_engine|called_by|cell_version|manifest_version|protocol_versions' <<<"$LAST_OUT"; then
  fail "healthy4: disallowed manifest fields were printed"
fi

# Unknown fields anywhere in the manifest must never be printed.
extra_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["secret_top"] = "TOP_SECRET_VALUE"
d["flow_store"]["secret_store"] = "STORE_SECRET_VALUE"
d["flows"][0]["secret_flow"] = "FLOW_SECRET_VALUE"
d["flows"][0]["run_content"] = "PRIVATE_RUN_TEXT"
d["flow_store"]["left_out"] = [{
  "flow_id": "skipped-flow",
  "version": "2.0.0",
  "reason": "needs_engine_above_caller",
  "detail": "DETAIL_MUST_NOT_APPEAR",
  "secret_left": "LEFT_SECRET_VALUE"
}]
print(json.dumps(d))
' "$saas_manifest_1")"

expect "left_out present and unknown fields + detail never printed" 0 \
  '^  left_out skipped-flow 2\.0\.0 reason=needs_engine_above_caller$' \
  "$(row saas-cell-1 saas "$image" "$digest" "$extra_manifest")" saas-cell-1=saas
for forbidden in TOP_SECRET_VALUE STORE_SECRET_VALUE FLOW_SECRET_VALUE PRIVATE_RUN_TEXT DETAIL_MUST_NOT_APPEAR LEFT_SECRET_VALUE secret_top secret_store secret_flow run_content detail secret_left; do
  if grep -qF -- "$forbidden" <<<"$LAST_OUT"; then
    fail "unknown/disallowed field printed: $forbidden"
  fi
done

# Missing cell: prints what it safely could, then fails.
expect "missing cell" 1 'saas-cell-2: no answer was collected' \
  "$(head -n 3 <<<"$healthy4")" "${all[@]}"
grep -q '^cell=desktop-cell-1 ' <<<"$LAST_OUT" || fail "missing cell: did not print collected cells"

# Duplicate and unexpected cells.
expect "duplicate cell" 1 'desktop-cell-1: reported more than once' \
  "$healthy4
$(head -n 1 <<<"$healthy4")" "${all[@]}"
expect "unexpected cell" 1 'not an expected cell' \
  "$healthy4
$(row desktop-cell-9 desktop "$image" "$digest" "$desktop_manifest_1")" "${all[@]}"
expect "wrong pool" 1 'collected as pool desktop, expected saas' \
  "$(row saas-cell-1 desktop "$image" "$digest" "$saas_manifest_1")" saas-cell-1=saas

# Differing cells within the same pool.
diff_flow_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flows"][0]["sha256"] = sys.argv[2]
print(json.dumps(d))
' "$desktop_manifest_2" "$sha_c")"
expect "differing cells in same pool (flow hash)" 1 \
  'pool desktop: desktop-cell-1 and desktop-cell-2 differ \(flows\)' \
  "$(row desktop-cell-1 desktop "$image" "$digest" "$desktop_manifest_1")
$(row desktop-cell-2 desktop "$image" "$digest" "$diff_flow_manifest")" \
  desktop-cell-1=desktop desktop-cell-2=desktop
grep -q "sha256=$sha_c" <<<"$LAST_OUT" || fail "differing cells: both cells should be printed"

diff_seq_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["seq"] = 174
print(json.dumps(d))
' "$saas_manifest_2")"
expect "differing cells in same pool (seq)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(store\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$diff_seq_manifest")" \
  saas-cell-1=saas saas-cell-2=saas

expect "differing cells in same pool (image/digest)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(image, digest\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image_other" "$digest_other" "$saas_manifest_2")" \
  saas-cell-1=saas saas-cell-2=saas

expect "differing cells in same pool (left_out)" 1 \
  'pool saas: saas-cell-1 and saas-cell-2 differ \(left_out\)' \
  "$(row saas-cell-1 saas "$image" "$digest" "$saas_manifest_1")
$(row saas-cell-2 saas "$image" "$digest" "$extra_manifest")" \
  saas-cell-1=saas saas-cell-2=saas

# Malformed, truncated, or missing bodies: raw body never printed.
expect "empty manifest (-)" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" "")" saas-cell-1=saas
expect "invalid base64" 1 'saas-cell-1: manifest could not be read' \
  "$(row_raw_b64 saas-cell-1 saas "$image" "$digest" 'not!valid!b64!SECRET_RAW')" saas-cell-1=saas
if grep -qF 'SECRET_RAW' <<<"$LAST_OUT"; then fail "invalid base64 leaked raw text"; fi

expect "half / truncated JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '{"engine_version":27,"raw":"HALF_BODY_SECRET')" saas-cell-1=saas
if grep -qF 'HALF_BODY_SECRET' <<<"$LAST_OUT"; then fail "half JSON leaked raw body"; fi

expect "non-object JSON body" 1 'saas-cell-1: manifest could not be read' \
  "$(row saas-cell-1 saas "$image" "$digest" '["RAW_ARRAY_SECRET"]')" saas-cell-1=saas
if grep -qF 'RAW_ARRAY_SECRET' <<<"$LAST_OUT"; then fail "non-object JSON leaked raw body"; fi

expect "malformed TSV row (4 of 5 fields)" 1 'collected row is malformed' \
  "$(printf 'saas-cell-1\tsaas\t%s\t%s' "$image" "$digest")" saas-cell-1=saas

# last_failure not null & missing seq.
last_fail_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["last_failure"] = "store_unreachable"
print(json.dumps(d))
' "$saas_manifest_1")"
expect "last_failure set" 1 'saas-cell-1: flow_store\.last_failure is store_unreachable' \
  "$(row saas-cell-1 saas "$image" "$digest" "$last_fail_manifest")" saas-cell-1=saas
grep -q 'last_failure=store_unreachable' <<<"$LAST_OUT" || fail "last_failure not printed safely"

missing_seq_manifest="$(python3 -I -c '
import json, sys
d = json.loads(sys.argv[1])
d["flow_store"]["seq"] = None
print(json.dumps(d))
' "$saas_manifest_1")"
expect "missing seq (null)" 1 'saas-cell-1:.*flow_store\.seq' \
  "$(row saas-cell-1 saas "$image" "$digest" "$missing_seq_manifest")" saas-cell-1=saas
grep -q 'seq=<null>' <<<"$LAST_OUT" || fail "missing seq should print <null>"

# Hostile values: newline, ::error, %0A, very long, wrong types.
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
      "pools": ["desktop", "::notice::INJ_POOL"],
      "calls": {
        "bad\n::error::INJ_CALL_KEY": "^1.0.0",
        "desktop-debug": "%0A::error::INJ_CALL_VAL"
      }
    }
  ]
}
print(json.dumps(d))
' "$long_str")"

expect "hostile values in manifest + image/digest" 1 \
  'cell=saas-cell-1 pool=saas image=<string> digest=<string> engine_version=<string>' \
  "$(row saas-cell-1 saas 'ghcr.io/x:tag%0A::error::INJ_IMG' 'sha256:bad::error::INJ_DIG' "$hostile_manifest")" saas-cell-1=saas
grep -qF 'store channel=<string> seq=<boolean> commit=<string> checked_at=<string> last_failure=<string>' <<<"$LAST_OUT" \
  || fail "hostile store values not replaced by type names"
grep -qF 'flow <string> <array> sha256=<string> pools=[<string>,desktop] calls={<string>:^1.0.0,desktop-debug:<string>}' <<<"$LAST_OUT" \
  || fail "hostile flow values not replaced by type names"
grep -qF 'left_out <string> <number> reason=<string>' <<<"$LAST_OUT" \
  || fail "hostile left_out values not replaced by type names"
for marker in INJ_NL INJ_CMD INJ_PCT INJ_FAIL INJ_DETAIL INJ_FLOW INJ_POOL INJ_CALL_KEY INJ_CALL_VAL INJ_IMG INJ_DIG "$long_str"; do
  if grep -qF -- "$marker" <<<"$LAST_OUT"; then
    fail "hostile value leaked into output: $marker"
  fi
done

# Wrong container types (flows/calls/pools/left_out/flow_store).
wrong_containers="$(cat <<'JSON'
{
  "engine_version": 27.5,
  "flow_store": ["not-an-object"],
  "flows": {"not": "an-array"}
}
JSON
)"
expect "wrong container types" 1 'engine_version=<number>' \
  "$(row saas-cell-1 saas "$image" "$digest" "$wrong_containers")" saas-cell-1=saas
grep -q '  store <array>' <<<"$LAST_OUT" || fail "wrong flow_store type not printed as <array>"
grep -q '  flows <object>' <<<"$LAST_OUT" || fail "wrong flows type not printed as <object>"

# Workflow structural checks.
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

# 2. Top-level permissions: {} and job-level permissions contents: read.
assert re.search(r"(?m)^permissions:\s*\{\}\s*$", text), "missing top-level permissions: {}"
assert re.search(r"(?ms)^    permissions:\n      contents:\s*read\s*$", text), "missing job permissions contents: read"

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

# 10. Remote host script is strictly read-only (no compose up/restart/pull, no locks, no file writes).
remote_match = re.search(r"<<'REMOTE'\n(.*?)\n\s*REMOTE", text, re.S)
assert remote_match, "missing REMOTE heredoc"
remote = remote_match.group(1)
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

# Compose file cell list check (matches deploy-hetzner.yml).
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
