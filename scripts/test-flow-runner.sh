#!/usr/bin/env bash
# Run the sample playbooks through `tamma-brain-flows run` on the real Lite Worker
# in workerd, on this computer only (docs/FLOW-RUNNER.md).
#
#   scripts/test-flow-runner.sh
#
# Needs the built Worker: (cd crates/tamma-brain-lite-worker && worker-build --release)
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -q -p tamma-brain-flows
bin=${CARGO_TARGET_DIR:-target}/debug/tamma-brain-flows
# The runs below start together. On an empty npm cache they would all install
# wrangler at once, and one could start a binary another is still writing.
wrangler=$(sed -n 's/^pub const WRANGLER: &str = "\(.*\)";$/\1/p' crates/tamma-brain-flows/src/run/gateway.rs)
[ -n "$wrangler" ] || { echo "FAIL: no WRANGLER in gateway.rs" >&2; exit 1; }
$wrangler --version >/dev/null </dev/null
packs=crates/tamma-brain-core/tests/sample-packs
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
die() { echo "FAIL: $*" >&2; exit 1; }
# run <name> <expected exit code> <args...>
run() {
  local name=$1 want=$2 got=0; shift 2
  "$bin" run "$@" >"$tmp/$name.jsonl" </dev/null || got=$?
  [ "$got" = "$want" ] || { tail -3 "$tmp/$name.jsonl"; die "$name: exit $got, not $want"; }
}
# has <name> <jq condition on the array of lines>
has() { jq -es "$2" "$tmp/$1.jsonl" >/dev/null || { tail -3 "$tmp/$1.jsonl"; die "$1: $2"; }; }

cat >"$tmp/receipts.json" <<'JSON'
{"schema": "tamma.flow-receipts.v1",
 "stages": {"verify": [{"outcome": "fail"}], "push": [{"outcome": "needs_approval"}]},
 "waits": {"push": [{"choice": "deny"}]}}
JSON

dry() {
  run dry 0 dry-run --packs "$packs" --definition sample@1.1.1 --workflow sample-main
  has dry '.[-1].type == "run.finished" and .[-1].outcome == "succeeded"'
  has dry 'map(select(.type == "stage.started").stage_id) | index("push") != null'
  echo "ok: dry run"
}
sandbox() {
  run sandbox 0 sandbox --packs "$packs" --definition sample@1.1.1 --workflow sample-main --receipts "$tmp/receipts.json"
  has sandbox 'map(select(.type == "stage.started").stage_id) | index("repair") != null and index("merge_local") != null'
  has sandbox '.[-1].unused_receipts == []'
  # The gateway's own log of the run, for the replays.
  jq -cs 'map(select(.type == "engine.event").event)' "$tmp/sandbox.jsonl" >"$tmp/events.json"
  echo "ok: sandbox run"
}
aborted() {
  run aborted 3 dry-run --packs "$packs" --definition sample@1.1.0 --workflow sample-quick --engine 1 --break fix
  has aborted 'any(.[]; .type == "stage.paused" and .stage_id == "fix") and .[-1].reason_code == "cancelled"'
  has aborted 'all(.[]; .engine == 1)'
  echo "ok: an older engine, a breakpoint, and an abort"
}
replay() {
  run replay 0 replay --events "$tmp/events.json" --packs "$packs" --definition sample@1.1.0
  has replay '.[-1].type == "replay.finished" and .[-1].differences == 0 and .[-1].flow_version == "1.1.0"'
  echo "ok: replay on another version"
}
edited() {
  jq '(.workflows[0].stages[] | select(.stage_id == "verify").on_fail) = {"goto": "implement"}
      | .workflows[0].stages |= map(select(.stage_id != "repair"))' \
    "$packs/sample/1.1.1.json" >"$tmp/edited.json"
  run edited 1 replay --events "$tmp/events.json" --packs "$packs" --definition "$tmp/edited.json"
  has edited 'any(.[]; .type == "replay.difference" and .event.to_stage == "implement")'
  echo "ok: replay on an edited playbook reports the differences"
}
# Each run has its own gateway and directory, so they can go side by side.
together() {
  local pids=() p failed=0
  for t in "$@"; do "$t" & pids+=($!); done
  for p in "${pids[@]}"; do wait "$p" || failed=1; done
  [ "$failed" = 0 ]
}
together dry sandbox aborted
together replay edited
