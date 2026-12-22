#!/usr/bin/env bash
# Run the sample playbooks through `tamma-brain-flows run` on the real Lite Worker
# in workerd, on this computer only (docs/FLOW-RUNNER.md).
#
#   scripts/test-flow-runner.sh [<the built Worker>]
#
# Needs the built Worker: (cd crates/tamma-brain-lite-worker && worker-build --release)
# On Windows it runs in Git Bash.
set -euo pipefail
cd "$(dirname "$0")/.."

worker=${1:-crates/tamma-brain-lite-worker/build}
cargo build -q -p tamma-brain-flows
bin=${CARGO_TARGET_DIR:-target}/debug/tamma-brain-flows
packs=crates/tamma-brain-core/tests/sample-packs
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
die() { echo "FAIL: $*" >&2; exit 1; }
# run <name> <expected exit code> <args...>
run() {
  local name=$1 want=$2 got=0; shift 2
  "$bin" run "$@" --worker "$worker" >"$tmp/$name.jsonl" || got=$?
  [ "$got" = "$want" ] || { tail -3 "$tmp/$name.jsonl"; die "$name: exit $got, not $want"; }
}
# The same, and leaves <name>.end, however it went.
run_to_end() { local ok=0; (run "$@") || ok=1; : >"$tmp/$1.end"; return $ok; }
# has <name> <jq condition on the array of lines>
has() { jq -es "$2" "$tmp/$1.jsonl" >/dev/null || { tail -3 "$tmp/$1.jsonl"; die "$1: $2"; }; }

cat >"$tmp/receipts.json" <<'JSON'
{"schema": "tamma.flow-receipts.v1",
 "stages": {"probe": [{"outcome": "fail"}], "send": [{"outcome": "needs_approval"}]},
 "waits": {"send": [{"choice": "deny"}]}}
JSON

dry() {
  run dry 0 dry-run --packs "$packs" --definition sample@1.1.1 --workflow sample-main
  has dry '.[-1].type == "run.finished" and .[-1].outcome == "succeeded"'
  has dry 'map(select(.type == "stage.started").stage_id) | index("send") != null'
  echo "ok: dry run"
}
sandbox() {
  run sandbox 0 sandbox --packs "$packs" --definition sample@1.1.1 --workflow sample-main --receipts "$tmp/receipts.json"
  has sandbox 'map(select(.type == "stage.started").stage_id) | index("fold") != null and (map(select(. == "build")) | length) == 2'
  has sandbox '.[-1].unused_receipts == []'
  # The gateway's own log of the run, for the replays.
  jq -cs 'map(select(.type == "engine.event").event)' "$tmp/sandbox.jsonl" >"$tmp/events.json"
  echo "ok: sandbox run"
}
aborted() {
  # The input closes once the run has paused, which aborts it.
  : >"$tmp/aborted.jsonl"
  until grep -q stage.paused "$tmp/aborted.jsonl" || [ -e "$tmp/aborted.end" ]; do sleep 0.2; done |
    run_to_end aborted 3 dry-run --packs "$packs" --definition sample@1.1.0 --workflow sample-quick --engine 1 --break mend
  has aborted 'any(.[]; .type == "stage.paused" and .stage_id == "mend") and .[-1].reason_code == "cancelled"'
  has aborted 'all(.[]; .engine == 1)'
  echo "ok: an older engine, a breakpoint, and an abort"
}
replay() {
  run replay 0 replay --events "$tmp/events.json" --packs "$packs" --definition sample@1.1.0
  has replay '.[-1].type == "replay.finished" and .[-1].differences == 0 and .[-1].flow_version == "1.1.0"'
  echo "ok: replay on another version"
}
edited() {
  jq '(.workflows[0].stages[] | select(.stage_id == "probe").on_fail) = {"goto": "outline"}' \
    "$packs/sample/1.1.1.json" >"$tmp/edited.json"
  run edited 1 replay --events "$tmp/events.json" --packs "$packs" --definition "$tmp/edited.json"
  has edited 'any(.[]; .type == "replay.difference" and .event.to_stage == "outline")'
  echo "ok: replay on an edited playbook reports the differences"
}
# A workflow turned off in the signed index: refused with 409
# WORKFLOW.NOT_AVAILABLE, starting nothing, and listed as unavailable, while
# the one beside it starts (crates/tamma-brain-flows/tests/runner.rs).
switched_off() {
  local w=$worker
  if command -v cygpath >/dev/null; then w=$(cygpath -w "$w"); fi
  TAMMA_LITE_WORKER=$w cargo test -q -p tamma-brain-flows --test runner -- \
    --ignored --exact a_workflow_turned_off_in_the_index_starts_nowhere_on_workerd \
    >"$tmp/switched_off.log" 2>&1 || { tail -30 "$tmp/switched_off.log"; die "switched_off"; }
  grep -q '^test result: ok. 1 passed' "$tmp/switched_off.log" || { tail -30 "$tmp/switched_off.log"; die "switched_off: did not run"; }
  echo "ok: a workflow turned off in the index starts nowhere; the other starts"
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
switched_off
