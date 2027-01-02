#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${TAMMA_CHECKOUT:=../Tamma}"
export TAMMA_ELSA_SERVER_IMAGE="tamma-elsa:contract-$$"
PRE_UPGRADE_IMAGE=""
PRE_UPGRADE_DIR=""
ROLLBACK_IMAGE=""
ROLLBACK_DIR=""
BASELINE_STORE=0

# Compose validates all substitutions, including unused gateway and tunnel services.
export TAMMA_BRAIN_SEAT_PUBKEYS=unused TAMMA_BRAIN_TOKEN_KEYS=unused TAMMA_BRAIN_WATERMARK_KEY=unused
export TAMMA_BRAIN_ADMIN_TOKEN_SHA256=unused CLOUDFLARE_TUNNEL_TOKEN=unused
export CLOUDFLARE_STUDIO_DESKTOP_TUNNEL_TOKEN=unused CLOUDFLARE_STUDIO_SAAS_TUNNEL_TOKEN=unused
export ELSA_DESKTOP_DB_PASSWORD=desktop_test ELSA_SAAS_DB_PASSWORD=saas_test
export CELL_KEY_DESKTOP="$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)"
export CELL_KEY_SAAS="$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)"
export ELSA_DESKTOP_SIGNING_KEY="$(openssl rand -hex 32)"
export ELSA_SAAS_SIGNING_KEY="$(openssl rand -hex 32)"
export ELSA_DESKTOP_ADMIN_PASSWORD="$(openssl rand -hex 16)"
export ELSA_SAAS_ADMIN_PASSWORD="$(openssl rand -hex 16)"
# Pin every cell to a free localhost port, so a restart (S7) or a swap of the cells'
# image (the rollback check) keeps the addresses the test's gateway uses.
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'; }
export DESKTOP_CELL_1_PORT="$(free_port)" DESKTOP_CELL_2_PORT="$(free_port)"
export SAAS_CELL_1_PORT="$(free_port)" SAAS_CELL_2_PORT="$(free_port)"

export CELL_CONTRACT_COMPOSE_PROJECT="cell-contract-$$"
compose_files=(deploy/docker-compose.cells.yml tests/cell-contract/compose.yml)

# A cell that reads its flows from a signed store (Tamma #809 and later) gets a store
# of its own: the made-up flows of tests/cell-contract/flows, signed with a key made
# for this run (its private half never leaves the build step), served by a relay per
# pool (flow-store.yml) that checks a relay key made for this run. The image trusts
# that store's key only. Older cells have their flows built in and get none of this.
BUILD_ARGS=()
STORE_DIR=""
# A Tamma source tree (the folder that holds apps/tamma-elsa) whose cell reads its
# flows from a signed store, and so can be built to trust this run's store.
reads_store() { grep -q BRAIN_FLOWS_TEST_STORE_KEY "$1/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile"; }
# What the cells of the Tamma source tree $1 mark a run they start with, or nothing for
# cells that do not mark it. Cells leave an open run with another mark than theirs as it is.
run_format() {
  sed -nE 's/^[[:space:]]*public const string RunFormat = "([^"]+)";.*/\1/p' \
    "$1/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellBridgeService.cs"
}
# Whether the cells under test leave the runs of the cells of source tree $1 as they are: 1 or 0.
leaves_runs_of() {
  local own; own="$(run_format "$TAMMA_CHECKOUT")"
  if [[ -n "$own" && "$own" != "$(run_format "$1")" ]]; then echo 1; else echo 0; fi
}
# The cell engine of the Tamma source tree $1 (commit $2): its one declaration
# `const int ApiVersion = N;` in BrainEngine.cs, read in one pass. Anything else (no
# file, no declaration, two, or N < 1) fails the run, except for the cells from
# before the engine was declared, named here: they are engine 1.
LEGACY_ENGINE_REFS=(
  65fa001f8d9cfbd868404bae371100c8ccb54d69 # sha-65fa001, the cells before dff2ab5
  e70a78934d640ea2d235313ca5e0bd35aa0a7965 # Tamma #587, the cell before #588
)
cell_engine() {
  local f="$1/apps/tamma-elsa/src/Tamma.ElsaServer/BrainFlows/BrainEngine.cs" n="" legacy
  if [[ -f "$f" ]] && n="$(awk '
      match($0, /const int ApiVersion = [0-9]+;/) { v = substr($0, RSTART, RLENGTH); gsub(/[^0-9]/, "", v); c++ }
      END { if (c == 1 && v + 0 >= 1) print v + 0; else exit 1 }' "$f")"; then
    echo "$n"
    return
  fi
  for legacy in "${LEGACY_ENGINE_REFS[@]}"; do
    if [[ "$2" == "$legacy" ]]; then
      echo 1
      return
    fi
  done
  echo "::error::no single engine declaration (const int ApiVersion = N;) in $f of '$2'" >&2
  return 1
}
# Cells with the cell's own catalog route (Tamma #811 and later): real_cell_contract
# runs the gateway's catalog cases on them; on older cells it checks the empty list.
if grep -q '"/workflows/catalog"' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/Endpoints/BrainCellEndpoints.cs"; then
  export CELL_CONTRACT_CATALOG=1
fi
# The engine of the cells under test. The store leaves out the flows that need a newer
# one, so these cells skip none of its flows (an older baseline or rollback cell may).
CELL_ENGINE="$(cell_engine "$TAMMA_CHECKOUT" "$(git -C "$TAMMA_CHECKOUT" rev-parse HEAD 2>/dev/null || echo unknown)")"
echo ">>> Cells under test: engine $CELL_ENGINE"
# real_cell_contract reads the store's flows from tests/cell-contract/flows with the
# same engine cap and the same switched-off flows as the store built below.
export CELL_CONTRACT_CELL_ENGINE="$CELL_ENGINE"
export CELL_CONTRACT_DISABLED_FLOWS="research"
# Cells that send a step's stored prompt in parts (Tamma #813, engine 13):
# real_cell_contract runs the prompt cases on them.
if grep -q 'StagePrompts = "stage_prompts"' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellDtos.cs"; then
  export CELL_CONTRACT_STAGE_PROMPTS=1
fi
# A cell version whose matrix entry requires the prompt case (REQUIRE_STAGE_PROMPTS=1)
# fails here when the source check above misses it, instead of skipping the case.
if [[ "${REQUIRE_STAGE_PROMPTS:-0}" == "1" && "${CELL_CONTRACT_STAGE_PROMPTS:-0}" != "1" ]]; then
  echo "::error::this cell version requires the stage prompt case, but its source does not declare stage_prompts where run.sh looks" >&2
  exit 1
fi
echo ">>> Stage prompt case: ${CELL_CONTRACT_STAGE_PROMPTS:-0} (required: ${REQUIRE_STAGE_PROMPTS:-0})"
# Cells whose flow files say where a catalog flow starts, and that refuse a client's
# start of a sub-flow (Tamma #817): real_cell_contract checks each pool's catalog
# against the files' pools. Older cells keep that list in code.
if grep -q 'public static bool MayStart' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellFlowRegistry.cs"; then
  export CELL_CONTRACT_FILE_POOLS=1
fi
# Cells with calls on an earlier stage's list (Tamma #815, engine 14): real_cell_contract
# runs the data call case (the store's made-up `file-issues`) on them.
if grep -q 'DataCalls = "data_calls"' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellDtos.cs"; then
  export CELL_CONTRACT_DATA_CALLS=1
fi
# Cells with asks the client's Orchestrator may answer (Tamma #826, engine 15):
# real_cell_contract runs the Orchestrator ask cases (the store's made-up `sort-out`).
if grep -q 'SpecAskAnswers = "stages.routes.ask.answers"' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainFlows/BrainEngine.cs"; then
  export CELL_CONTRACT_ORCHESTRATOR_ASKS=1
fi
# Cells that let a step that edits name a later stage in reads_stages (Tamma #821):
# real_cell_contract runs the store's made-up `fix-and-check`. Older cells refuse it.
if grep -q 'static bool AsksFrom(CatalogRoute? route, string stage)' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/CatalogFlowPolicy.Fill.cs" 2>/dev/null; then
  export CELL_CONTRACT_LATER_READS=1
fi
# Cells with the call that publishes a release (Tamma #840, engine 16), which only a
# client that declares release_publish may get: real_cell_contract runs the release
# cases (the store's made-up `publish-release`, and `ship-release`, whose child
# `release-part` has the call).
if grep -q 'ReleasePublish = "release_publish"' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellDtos.cs"; then
  export CELL_CONTRACT_RELEASE_PUBLISH=1
fi
# Cells that say in /workflows/active what each unfinished child of every fan-out is
# doing (Tamma #846), not only of a sub_flow: real_cell_contract expects child_states
# on the store's made-up desktop-issue-cycle at its fan-out. Older cells send none there.
if grep -q '^ *ChildStates = childStates,$' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellBridgeService.cs"; then
  export CELL_CONTRACT_FAN_OUT_STATES=1
fi
# Cells whose catalog flows wait for the person with no deadline at a needs_approval or
# blocked the stage has no route for (Tamma #848); older cells end that wait after an
# hour (in a flow with routes; one without escalates on both). real_cell_contract checks
# the store's made-up `hold-notes` and `local-notes`.
if grep -q 'var waits = stage.TimeoutSeconds is not > 0;' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/CatalogFlowPolicy.Routes.cs" 2>/dev/null; then
  export CELL_CONTRACT_OPEN_APPROVAL_WAITS=1
fi
# Cells with stages that may only read (Tamma #849, engine 17), the pull request calls
# and the preview teardown (Tamma #853, engine 18), each for a client that declares its
# capability: real_cell_contract runs the store's made-up `look-first`,
# `merge-when-green` and `drop-preview`. The cases that need the gateway to take the
# capability from the header run only on one that does (REQUIRE_GATEWAY_<feature>=1
# requires it there).
dtos="$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellDtos.cs"
if grep -q 'ReadOnlySteps = "read_only_steps"' "$dtos"; then
  export CELL_CONTRACT_READ_ONLY_STEPS=1
fi
if grep -q 'PrDelivery = "pr_delivery"' "$dtos"; then
  export CELL_CONTRACT_PR_DELIVERY=1
fi
if grep -q 'PreviewTeardown = "preview_teardown"' "$dtos"; then
  export CELL_CONTRACT_PREVIEW_TEARDOWN=1
fi
# Cells with the call that runs a shared flow of the client (Tamma #854, engine 19), for a
# client that declares local_flows: real_cell_contract runs the store's made-up
# `sample-repositories`, whose child `sample-repository` has the call.
if grep -q 'LocalFlows = "local_flows"' "$dtos"; then
  export CELL_CONTRACT_LOCAL_FLOWS=1
fi
# Engine 20 cells: what Tamma assumed in the coded Desktop flows (Tamma #862), automatic
# answers only to options marked for the Orchestrator, for a client that declares
# marked_answers (#867), a run whose stored events cannot be read answered as an incomplete
# history (#869), and a step output's repair_turns (#869). real_cell_contract runs a made-up
# desktop-requirements run with assumptions, two with marked_answers, a hold-notes run whose
# event list it makes unreadable in the Desktop database, and the store's made-up
# `hosted-summary`.
engine_cs="$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainFlows/BrainEngine.cs"
if grep -q 'RuleAssumptions = "desktop cycles assumptions"' "$engine_cs"; then
  export CELL_CONTRACT_ASSUMPTIONS=1
fi
if grep -q 'MarkedAnswers = "marked_answers"' "$dtos"; then
  export CELL_CONTRACT_MARKED_ANSWERS=1
fi
if grep -q '\[JsonPropertyName("history_incomplete")\]' "$dtos"; then
  export CELL_CONTRACT_HISTORY_INCOMPLETE=1
fi
if grep -q 'SpecRepairTurns = "stages.output.repair_turns"' "$engine_cs"; then
  export CELL_CONTRACT_REPAIR_TURNS=1
fi
# Engine 21 cells: the calls that got their own type, each for a client that
# declares its own capability (#871: git_action git.branch.delete.local, forge_action
# forge.pr.comment and forge.pr.review.comment), the cell saying it ended a run itself
# (#874: ended_by_cell), and a change to the red tests with no reason asked about with its own
# question for a client that declares red_tests_edited (#876; #872's red_change_repeat leads to
# the same question). real_cell_contract runs the store's made-up `tidy-branches`,
# `answer-reviews` and `short-hold`, and made-up desktop-coding runs.
bridge_cs="$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellBridgeService.cs"
if grep -q 'SpecBranchDeleteLocal = "git_action git.branch.delete.local"' "$engine_cs" \
  && grep -q 'SpecForgeAction = "forge_action"' "$engine_cs" \
  && grep -q 'GitBranchDeleteLocal = "git_branch_delete_local"' "$dtos" \
  && grep -q 'ForgePrComment = "forge_pr_comment"' "$dtos" \
  && grep -q 'ForgePrReviewComment = "forge_pr_review_comment"' "$dtos"; then
  export CELL_CONTRACT_ENGINE_21_CALLS=1
fi
if grep -q '\[JsonPropertyName("ended_by_cell")\]' "$dtos" \
  && grep -q '"subflow_unavailable", Reason: reason' "$bridge_cs"; then
  export CELL_CONTRACT_ENDED_BY_CELL=1
fi
if grep -q 'RedTestsEdited = "red_tests_edited"' "$dtos" \
  && grep -q 'RuleRefusals = "desktop-coding refusals are not debugged"' "$engine_cs" \
  && grep -q 'RuleRedChangeRepeat = "desktop-coding red_change_repeat"' "$engine_cs"; then
  export CELL_CONTRACT_RED_TESTS_EDITED=1
fi
# Engine 22 cells (Tamma b1bd00b5): a disputed refusal of desktop-coding, for a client that
# declares refusal_dispute, and a desktop-debug start from a measured failure (#875, #877);
# the flows a settled dispute starts, for one that also declares refusal_flows (#878).
# real_cell_contract runs made-up desktop-debug, desktop-requirements and desktop-coding
# runs, and real_cell_disputes the disputes (real_engine22.rs).
if grep -q 'RefusalDispute = "refusal_dispute"' "$dtos"; then
  export CELL_CONTRACT_REFUSAL_DISPUTE=1
fi
if grep -q 'RefusalFlows = "refusal_flows"' "$dtos"; then
  export CELL_CONTRACT_REFUSAL_FLOWS=1
fi
# And a catalog flow's call stage may be named `review` (#887): the store's `review-changes`.
if [[ "$CELL_ENGINE" -ge 22 ]]; then
  export CELL_CONTRACT_REVIEW_CALL_STAGE=1
fi
# Engine 23 cells (Tamma #889): the hash of a missing tool on a fact (tool_sha256), a person's
# choice that accepts open findings (accepted_open_findings on the ending), and
# tool-availability ending with install_requested. real_cell_disputes runs them on the second
# index (real_engine23.rs).
if grep -q 'SpecAcceptsOpenFindings = "stages.routes.accepts_open_findings"' "$engine_cs" \
  && grep -q 'RuleInstallRequested = "desktop-coding install_requested"' "$engine_cs" \
  && grep -q '\[JsonPropertyName("accepted_open_findings")\]' "$dtos" \
  && grep -q '\[JsonPropertyName("tool_sha256")\]' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/RefusalDtos.cs"; then
  export CELL_CONTRACT_ENGINE_23=1
fi
# Cells that refuse a run they cannot read by name, and mark it in the active list (Tamma
# #888): real_cell_disputes makes a stored step and a stored wait unreadable in the Desktop
# database, and cancels such a run.
if grep -q '409, "run_unreadable"' "$bridge_cs" \
  && grep -q '\[JsonPropertyName("decision_unreadable")\]' "$dtos"; then
  export CELL_CONTRACT_RUN_UNREADABLE=1
fi
# Engine 24 cells (Tamma #892, #893): a wait's option says that it approves (approves), and a
# commit step says that it takes `nothing_to_do` (accepts_action_outcomes). real_cell_disputes
# runs them on the second index (real_engine24.rs).
if grep -q 'SpecNothingToDo = "stages.routes.nothing_to_do"' "$engine_cs" \
  && grep -q '\[JsonPropertyName("accepts_action_outcomes")\]' "$dtos" \
  && grep -q '\[JsonPropertyName("approves")\]' "$dtos"; then
  export CELL_CONTRACT_ENGINE_24=1
fi
# Engine 25 cells (Tamma #896): desktop-requirements without a limit on question rounds
# (untilAnswered), for a client that declares requirements_settled_by. real_cell_disputes runs
# it on the second index (real_engine25.rs).
if grep -q '".untilAnswered"\] = 25' "$engine_cs" \
  && grep -q '\[JsonPropertyName("settled_by")\]' "$dtos" \
  && grep -q 'RequirementsSettledBy = "requirements_settled_by"' "$dtos"; then
  export CELL_CONTRACT_ENGINE_25=1
fi
# Cells with a seat's runs by their run id (Tamma #902, #903, #904): the list of open runs,
# a step that waits for a person, and going on after a lost answer. No engine number says
# so. real_cell_disputes runs them in both pools (real_by_run_id.rs).
endpoints_cs="$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/Endpoints/BrainCellEndpoints.cs"
if grep -q '"/workflows/open"' "$endpoints_cs" && grep -q '"/workflows/continue"' "$endpoints_cs" \
  && grep -q '\[JsonPropertyName("step_waits_for_person")\]' "$dtos"; then
  export CELL_CONTRACT_BY_RUN_ID=1
fi
# Cells that also answer a continue for an issue cycle that waits for its subtasks. Those from
# before the fix (c9dc5e4a is one) answer it with 500, which the client gets as 502; nothing moves.
if grep -q 'FanOutEnvelopeAsync' "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/BrainCell/BrainCellBridgeService.cs"; then
  export CELL_CONTRACT_BY_RUN_ID_PARENT=1
fi
# Engine 26 cells (Tamma #909): "Change something first" at an approval (approval_changes,
# rework on steps, changed on work receipts). real_cell_disputes runs them on the second index
# (real_engine26.rs).
if grep -q 'RuleApprovalChanges = "desktop cycles request_changes"' "$engine_cs" \
  && grep -q 'ApprovalChanges = "approval_changes"' "$dtos" \
  && grep -q '\[JsonPropertyName("rework")\]' "$dtos"; then
  export CELL_CONTRACT_ENGINE_26=1
fi
# Engine 27 cells (Tamma #912): durable temporary-error retry (temporary_error_retry).
# Today's gateway does not declare or forward temporary_error_retry yet; real_cell_disputes
# checks that old clients and today's gateway keep today's behaviour (real_engine27.rs).
if grep -q 'EngineTemporaryErrorRetry = 27' "$engine_cs" \
  && grep -q 'SpecRetryBackoff' "$engine_cs" \
  && grep -q 'TemporaryErrorRetry = "temporary_error_retry"' "$dtos"; then
  export CELL_CONTRACT_ENGINE_27=1
fi
# Engine >= 28 feature floor (moved in engine 29 / release/engine-29: #933, #934, #935, #938, #939): verify accepts_checks_absent /
# checks_absent, desktop-debug settle_choices, stage-level action.outcome without declared action calls, and delivers_changes meaning
# landing code in the repository. real_cell_disputes runs them on the second index (real_engine28.rs).
if grep -q 'RuleChecksAbsent = "verify checks_absent"' "$engine_cs" \
  && grep -q 'SettleChoices = "settle_choices"' "$dtos" \
  && grep -q '\[JsonPropertyName("accepts_checks_absent")\]' "$dtos"; then
  export CELL_CONTRACT_ENGINE_28=1
fi
# A cell version whose matrix entry requires them (REQUIRE_FILE_POOLS=1,
# REQUIRE_DATA_CALLS=1, REQUIRE_ORCHESTRATOR_ASKS=1, REQUIRE_LATER_READS=1,
# REQUIRE_RELEASE_PUBLISH=1, REQUIRE_FAN_OUT_STATES=1, REQUIRE_OPEN_APPROVAL_WAITS=1,
# REQUIRE_READ_ONLY_STEPS=1, REQUIRE_PR_DELIVERY=1, REQUIRE_PREVIEW_TEARDOWN=1,
# REQUIRE_LOCAL_FLOWS=1, REQUIRE_ASSUMPTIONS=1, REQUIRE_MARKED_ANSWERS=1,
# REQUIRE_HISTORY_INCOMPLETE=1, REQUIRE_REPAIR_TURNS=1, REQUIRE_ENGINE_21_CALLS=1,
# REQUIRE_ENDED_BY_CELL=1, REQUIRE_RED_TESTS_EDITED=1, REQUIRE_REFUSAL_DISPUTE=1,
# REQUIRE_REFUSAL_FLOWS=1, REQUIRE_REVIEW_CALL_STAGE=1, REQUIRE_ENGINE_23=1,
# REQUIRE_RUN_UNREADABLE=1, REQUIRE_ENGINE_24=1, REQUIRE_ENGINE_25=1, REQUIRE_BY_RUN_ID=1,
# REQUIRE_BY_RUN_ID_PARENT=1, REQUIRE_ENGINE_26=1, REQUIRE_ENGINE_27=1,
# REQUIRE_ENGINE_28=1) fails here when
# the source check above misses one, instead of skipping its cases or checking the older catalog.
for feature in FILE_POOLS DATA_CALLS ORCHESTRATOR_ASKS LATER_READS RELEASE_PUBLISH FAN_OUT_STATES \
  OPEN_APPROVAL_WAITS READ_ONLY_STEPS PR_DELIVERY PREVIEW_TEARDOWN LOCAL_FLOWS \
  ASSUMPTIONS MARKED_ANSWERS HISTORY_INCOMPLETE REPAIR_TURNS ENGINE_21_CALLS ENDED_BY_CELL \
  RED_TESTS_EDITED REFUSAL_DISPUTE REFUSAL_FLOWS REVIEW_CALL_STAGE ENGINE_23 RUN_UNREADABLE \
  ENGINE_24 ENGINE_25 BY_RUN_ID BY_RUN_ID_PARENT ENGINE_26 ENGINE_27 ENGINE_28; do
  required="REQUIRE_$feature" found="CELL_CONTRACT_$feature"
  if [[ "${!required:-0}" == "1" && "${!found:-0}" != "1" ]]; then
    echo "::error::this cell version requires the $feature cases, but its source does not declare them where run.sh looks" >&2
    exit 1
  fi
done
echo ">>> Pools from the flow files: ${CELL_CONTRACT_FILE_POOLS:-0} (required: ${REQUIRE_FILE_POOLS:-0}); data call case: ${CELL_CONTRACT_DATA_CALLS:-0} (required: ${REQUIRE_DATA_CALLS:-0})"
echo ">>> Orchestrator ask cases: ${CELL_CONTRACT_ORCHESTRATOR_ASKS:-0} (required: ${REQUIRE_ORCHESTRATOR_ASKS:-0}); later stage read case: ${CELL_CONTRACT_LATER_READS:-0} (required: ${REQUIRE_LATER_READS:-0})"
echo ">>> Release publish cases: ${CELL_CONTRACT_RELEASE_PUBLISH:-0} (required: ${REQUIRE_RELEASE_PUBLISH:-0})"
echo ">>> Fan-out child states: ${CELL_CONTRACT_FAN_OUT_STATES:-0} (required: ${REQUIRE_FAN_OUT_STATES:-0}); open approval waits (#848): ${CELL_CONTRACT_OPEN_APPROVAL_WAITS:-0} (required: ${REQUIRE_OPEN_APPROVAL_WAITS:-0})"
echo ">>> Read-only steps: ${CELL_CONTRACT_READ_ONLY_STEPS:-0} (required: ${REQUIRE_READ_ONLY_STEPS:-0}, gateway required: ${REQUIRE_GATEWAY_READ_ONLY_STEPS:-0}); PR delivery: ${CELL_CONTRACT_PR_DELIVERY:-0} (required: ${REQUIRE_PR_DELIVERY:-0}, gateway required: ${REQUIRE_GATEWAY_PR_DELIVERY:-0}); preview teardown: ${CELL_CONTRACT_PREVIEW_TEARDOWN:-0} (required: ${REQUIRE_PREVIEW_TEARDOWN:-0}, gateway required: ${REQUIRE_GATEWAY_PREVIEW_TEARDOWN:-0})"
echo ">>> Local flows: ${CELL_CONTRACT_LOCAL_FLOWS:-0} (required: ${REQUIRE_LOCAL_FLOWS:-0}, gateway required: ${REQUIRE_GATEWAY_LOCAL_FLOWS:-0})"
echo ">>> Engine 20: assumptions: ${CELL_CONTRACT_ASSUMPTIONS:-0} (required: ${REQUIRE_ASSUMPTIONS:-0}); marked answers: ${CELL_CONTRACT_MARKED_ANSWERS:-0} (required: ${REQUIRE_MARKED_ANSWERS:-0}, gateway required: ${REQUIRE_GATEWAY_MARKED_ANSWERS:-0}); history_incomplete: ${CELL_CONTRACT_HISTORY_INCOMPLETE:-0} (required: ${REQUIRE_HISTORY_INCOMPLETE:-0}); repair turns: ${CELL_CONTRACT_REPAIR_TURNS:-0} (required: ${REQUIRE_REPAIR_TURNS:-0})"
echo ">>> Engine 21: calls: ${CELL_CONTRACT_ENGINE_21_CALLS:-0} (required: ${REQUIRE_ENGINE_21_CALLS:-0}, gateway required: ${REQUIRE_GATEWAY_ENGINE_21_CALLS:-0}); ended_by_cell: ${CELL_CONTRACT_ENDED_BY_CELL:-0} (required: ${REQUIRE_ENDED_BY_CELL:-0}, gateway required: ${REQUIRE_GATEWAY_ENDED_BY_CELL:-0}); red_tests_edited: ${CELL_CONTRACT_RED_TESTS_EDITED:-0} (required: ${REQUIRE_RED_TESTS_EDITED:-0}, gateway required: ${REQUIRE_GATEWAY_RED_TESTS_EDITED:-0})"
echo ">>> Engine 22: refusal disputes: ${CELL_CONTRACT_REFUSAL_DISPUTE:-0} (required: ${REQUIRE_REFUSAL_DISPUTE:-0}, gateway required: ${REQUIRE_GATEWAY_REFUSAL_DISPUTE:-0}); refusal flows: ${CELL_CONTRACT_REFUSAL_FLOWS:-0} (required: ${REQUIRE_REFUSAL_FLOWS:-0}, gateway required: ${REQUIRE_GATEWAY_REFUSAL_FLOWS:-0}); call stage 'review': ${CELL_CONTRACT_REVIEW_CALL_STAGE:-0} (required: ${REQUIRE_REVIEW_CALL_STAGE:-0})"
echo ">>> Engine 23: ${CELL_CONTRACT_ENGINE_23:-0} (required: ${REQUIRE_ENGINE_23:-0}); run_unreadable: ${CELL_CONTRACT_RUN_UNREADABLE:-0} (required: ${REQUIRE_RUN_UNREADABLE:-0}); engine 24: ${CELL_CONTRACT_ENGINE_24:-0} (required: ${REQUIRE_ENGINE_24:-0}); engine 25: ${CELL_CONTRACT_ENGINE_25:-0} (required: ${REQUIRE_ENGINE_25:-0}); runs by run id: ${CELL_CONTRACT_BY_RUN_ID:-0} (required: ${REQUIRE_BY_RUN_ID:-0}); a waiting parent too: ${CELL_CONTRACT_BY_RUN_ID_PARENT:-0} (required: ${REQUIRE_BY_RUN_ID_PARENT:-0})"
echo ">>> Engine 26 (approval_changes): ${CELL_CONTRACT_ENGINE_26:-0} (required: ${REQUIRE_ENGINE_26:-0}, gateway required: ${REQUIRE_GATEWAY_APPROVAL_CHANGES:-0}); engine 27 (temporary_error_retry): ${CELL_CONTRACT_ENGINE_27:-0} (required: ${REQUIRE_ENGINE_27:-0}); engine 28 (checks_absent/settle_choices/delivers_changes): ${CELL_CONTRACT_ENGINE_28:-0} (required: ${REQUIRE_ENGINE_28:-0}, gateway settle_choices required: ${REQUIRE_GATEWAY_SETTLE_CHOICES:-0})"
if reads_store "$TAMMA_CHECKOUT"; then
  cargo build -p tamma-brain-lite --example cell_contract_store
  target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
  export CELL_CONTRACT_RELAY_BIN="$target_dir/debug/examples/cell_contract_store"
  STORE_DIR="$(mktemp -d)"
  export CELL_CONTRACT_STORE_DIR="$STORE_DIR"
  export FLOWS_CHANNEL=production
  # `research` is listed with "enabled": false: a start of it is 409 WORKFLOW.NOT_AVAILABLE.
  # The made-up prompts are listed under the index's `prompts` (a cell before engine 13
  # reads past them); a flow that needs a newer engine than CELL_ENGINE is left out.
  # Cells with disputes get a second index too (tests/cell-contract/flows-next), which no
  # relay serves until real_cell_disputes publishes it: every check before that runs on the
  # first one, with the flows every other cell version has.
  NEXT_FLOWS=()
  if [[ "${CELL_CONTRACT_REFUSAL_DISPUTE:-0}" == 1 && "${CELL_CONTRACT_REFUSAL_FLOWS:-0}" == 1 ]]; then
    NEXT_FLOWS=(--next-flows tests/cell-contract/flows-next)
    # And three that take a version back (real_way_back.rs): the version before is the active one,
    # then the newer one again, and then a new version that is a copy of the one before.
    if [[ "${CELL_CONTRACT_ENGINE_25:-0}" == 1 ]]; then
      NEXT_FLOWS+=(--next-active desktop-requirements@1.0.0 --next-active desktop-requirements@1.1.0 --next-flows tests/cell-contract/flows-back)
    fi
  fi
  store_key="$("$CELL_CONTRACT_RELAY_BIN" build --flows tests/cell-contract/flows --out "$STORE_DIR" \
    --channel "$FLOWS_CHANNEL" $(printf -- '--disable %s ' $CELL_CONTRACT_DISABLED_FLOWS) --prompts tests/cell-contract/prompts \
    --max-engine "$CELL_ENGINE" ${NEXT_FLOWS[@]+"${NEXT_FLOWS[@]}"})"
  BUILD_ARGS=(--build-arg "BRAIN_FLOWS_TEST_STORE_KEY=$store_key")
  # The store holds the signed index (and the next one), the flow files and the prompt files, nothing else: the signing key
  # never leaves the build step's memory, and the relay keys reach the relays only
  # through their environment. So the relay container's user may read all of it
  # (mktemp -d makes the folder 0700, owned by the runner's user).
  unexpected="$(cd "$STORE_DIR" && find . -type f ! -path "./$FLOWS_CHANNEL/index.json" \
    ! -path "./next/[2-7]/$FLOWS_CHANNEL/index.json" \
    ! -path "./$FLOWS_CHANNEL/flows/*/*.json" ! -path "./$FLOWS_CHANNEL/prompts/*/*/*.md" -print)"
  if [[ -n "$unexpected" ]]; then
    echo "::error::the flow store holds files it should not: $unexpected" >&2
    exit 1
  fi
  chmod -R a+rX "$STORE_DIR"
  for pool in desktop saas; do
    upper="$(tr '[:lower:]' '[:upper:]' <<<"$pool")"
    export "FLOWS_${upper}_RELAY_URL=http://flow-relay-$pool:8080/v1/lite/flow-store"
    export "FLOWS_${upper}_RELAY_KEY_ID=contract-$pool"
    export "FLOWS_${upper}_RELAY_KEY=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d =)"
  done
  compose_files+=(tests/cell-contract/flow-store.yml)
  # The store's own cases in real_cell_contract run only then.
  export CELL_CONTRACT_FLOW_STORE=1
fi
# The test restarts cells with the same files.
export CELL_CONTRACT_COMPOSE_FILES="$(IFS=:; echo "${compose_files[*]}")"
dc=(docker compose -p "$CELL_CONTRACT_COMPOSE_PROJECT")
for f in "${compose_files[@]}"; do dc+=(-f "$f"); done
# A service's log, read whole before anything greps it. Under pipefail,
# `logs | grep -q` fails on a long log: grep stops at the first match and
# `docker compose logs` dies of SIGPIPE.
service_log() { "${dc[@]}" logs --no-color "$1" 2>/dev/null || true; }
# One query in the Desktop pool's database, unaligned (counts and names only).
db_query() { "${dc[@]}" exec -T elsa-desktop-db psql -U elsa -d elsa -tA -F ' ' -c "$1"; }
# Elsa's workflow definitions table, schema-qualified, wherever its migrations put it.
definitions_table() {
  local schema
  schema="$(db_query "SELECT table_schema FROM information_schema.tables WHERE table_name = 'WorkflowDefinitions' LIMIT 1" 2>/dev/null || true)"
  [[ -n "$schema" ]] && echo "\"$schema\".\"WorkflowDefinitions\""
}
definition_rows() {
  local table
  table="$(definitions_table)" || true
  if [[ -z "$table" ]]; then echo "no WorkflowDefinitions table"; return; fi
  db_query "SELECT count(*) FROM $table" 2>/dev/null || echo "query failed"
}

cleanup() {
  local status=$?
  # On failure, every container's log before the containers go. The gateway
  # runs inside the test process: its log is in the test output above.
  if [[ $status -ne 0 ]]; then
    services=(desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2 elsa-desktop-db elsa-saas-db dispatch-observer)
    if [[ -n "$STORE_DIR" ]]; then services+=(flow-relay-desktop flow-relay-saas); fi
    for svc in "${services[@]}"; do
      echo "===== docker compose logs $svc ====="
      "${dc[@]}" logs --no-color --timestamps "$svc" 2>&1 || true
    done
  fi
  "${dc[@]}" down -v || true
  docker image rm "$TAMMA_ELSA_SERVER_IMAGE" >/dev/null 2>&1 || true
  if [[ -n "$PRE_UPGRADE_IMAGE" ]]; then
    docker image rm "$PRE_UPGRADE_IMAGE" >/dev/null 2>&1 || true
  fi
  if [[ -n "$STORE_DIR" && -d "$STORE_DIR" ]]; then
    rm -rf "$STORE_DIR"
  fi
  if [[ -n "$PRE_UPGRADE_DIR" && -d "$PRE_UPGRADE_DIR" ]]; then
    rm -rf "$PRE_UPGRADE_DIR"
  fi
  if [[ -n "$ROLLBACK_IMAGE" ]]; then
    docker image rm "$ROLLBACK_IMAGE" >/dev/null 2>&1 || true
  fi
  if [[ -n "$ROLLBACK_DIR" && -d "$ROLLBACK_DIR" ]]; then
    rm -rf "$ROLLBACK_DIR"
  fi
}
trap cleanup EXIT

docker build -t "$TAMMA_ELSA_SERVER_IMAGE" ${BUILD_ARGS[@]+"${BUILD_ARGS[@]}"} \
  -f "$TAMMA_CHECKOUT/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
  "$TAMMA_CHECKOUT/apps/tamma-elsa"

# The relays first, before any cell (an S1 baseline that reads the store needs them
# too): a relay that cannot serve its store fails the run here, with its log (from
# the cleanup trap), instead of leaving the cells waiting for flows.
if [[ -n "$STORE_DIR" ]]; then
  "${dc[@]}" up -d flow-relay-desktop flow-relay-saas
  for relay in flow-relay-desktop flow-relay-saas; do
    for _ in $(seq 1 30); do
      if grep -q 'flow relay: listening' <<<"$(service_log "$relay")"; then
        continue 2
      fi
      state="$("${dc[@]}" ps -a --format '{{.State}}' "$relay")"
      if [[ "$state" != running && "$state" != created && "$state" != restarting ]]; then
        echo "::error::$relay stopped ($state) before it served its store; its log follows" >&2
        exit 1
      fi
      sleep 1
    done
    echo "::error::$relay did not start serving its store within 30s" >&2
    exit 1
  done
fi

# S1 upgrade check: seed elsa-desktop-db with an older cell first, so the cells under
# test upgrade an existing Postgres DB (read-only CLR workflow rows and all) instead of
# a fresh one. UPGRADE_BASE_REF names that older Tamma commit (CI sets one per cell
# version); without it, `main` or `origin/main` in TAMMA_CHECKOUT if there is one.
# The run says why whenever the check does not run; a baseline that is named but
# cannot be fetched fails the run.
BASE_REF="${UPGRADE_BASE_REF:-}"
if [[ -z "$BASE_REF" ]]; then
  if git -C "$TAMMA_CHECKOUT" rev-parse --verify main >/dev/null 2>&1; then
    BASE_REF="main"
  elif git -C "$TAMMA_CHECKOUT" rev-parse --verify origin/main >/dev/null 2>&1; then
    BASE_REF="origin/main"
  fi
fi

if [[ "${SKIP_UPGRADE_CHECK:-0}" == "1" ]]; then
  echo ">>> S1 upgrade check NOT RUN: SKIP_UPGRADE_CHECK=1"
elif [[ -z "$BASE_REF" ]]; then
  echo ">>> S1 upgrade check NOT RUN: no UPGRADE_BASE_REF, and no main or origin/main in $TAMMA_CHECKOUT"
else
  if ! git -C "$TAMMA_CHECKOUT" rev-parse --verify --quiet "$BASE_REF^{commit}" >/dev/null; then
    if ! git -C "$TAMMA_CHECKOUT" fetch --quiet --depth=1 origin "$BASE_REF"; then
      echo "::error::S1 upgrade check: cannot fetch baseline '$BASE_REF' into $TAMMA_CHECKOUT" >&2
      exit 1
    fi
    BASE_REF="$(git -C "$TAMMA_CHECKOUT" rev-parse FETCH_HEAD)"
  fi
  echo ">>> S1 upgrade check: seeding elsa-desktop-db from baseline ref '$BASE_REF'..."
  PRE_UPGRADE_DIR="$(mktemp -d)"
  PRE_UPGRADE_IMAGE="tamma-elsa:pre-upgrade-$$"
  git -C "$TAMMA_CHECKOUT" archive "$BASE_REF" apps/tamma-elsa | tar -x -C "$PRE_UPGRADE_DIR"
  # A baseline that reads its flows from a store (as production's dff2ab5 cells do)
  # trusts this run's store and gets its settings, as production gives it its own.
  BASELINE_BUILD_ARGS=()
  if [[ -n "$STORE_DIR" ]] && reads_store "$PRE_UPGRADE_DIR"; then
    BASELINE_STORE=1
    BASELINE_BUILD_ARGS=(${BUILD_ARGS[@]+"${BUILD_ARGS[@]}"})
    echo ">>> S1 upgrade check: the baseline reads its flows from a store: it gets this run's store"
  fi
  docker build -t "$PRE_UPGRADE_IMAGE" ${BASELINE_BUILD_ARGS[@]+"${BASELINE_BUILD_ARGS[@]}"} \
    -f "$PRE_UPGRADE_DIR/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
    "$PRE_UPGRADE_DIR/apps/tamma-elsa"
  TAMMA_ELSA_SERVER_IMAGE="$PRE_UPGRADE_IMAGE" "${dc[@]}" up -d --wait --wait-timeout 180 desktop-cell-1
  # Some baselines answer health before they have seeded, so the check is the
  # database itself: the baseline's workflow definition rows (counts only).
  # Without them S1 would only be a fresh seed, not an upgrade.
  rows=0
  for _ in $(seq 1 60); do
    rows="$(definition_rows)"
    [[ "$rows" =~ ^[0-9]+$ && "$rows" -gt 0 ]] && break
    sleep 1
  done
  if ! [[ "$rows" =~ ^[0-9]+$ && "$rows" -gt 0 ]]; then
    echo "::error::S1 upgrade check: baseline '$BASE_REF' left no workflow definition rows in elsa-desktop-db (got '$rows')" >&2
    exit 1
  fi
  echo ">>> S1 upgrade check: baseline seeded $rows workflow definition rows, by materializer:"
  db_query 'SELECT "MaterializerName", count(*) FROM '"$(definitions_table)"' GROUP BY 1 ORDER BY 1' | sed 's/^/>>>   /' \
    || echo ">>>   (no breakdown: the table has no MaterializerName column)"
  "${dc[@]}" rm -sf desktop-cell-1
  echo ">>> Baseline '$BASE_REF' seeded; upgrading DB with two #588 Desktop cells + two SaaS cells..."
fi

# Paused runs across the upgrade (UPGRADE_RUNS=1): all four cells first run the S1
# baseline image, as production runs it (with this run's flow store if it reads one,
# else without flow store settings); real_cell_upgrade
# leaves a run at a person's answer and one at a client step on them, puts the cells
# under test in their place on the same databases, and carries both runs on.
if [[ "${UPGRADE_RUNS:-0}" == "1" ]]; then
  if [[ -z "$PRE_UPGRADE_IMAGE" ]]; then
    echo "::error::Upgrade check: UPGRADE_RUNS needs the S1 baseline image, and the S1 check did not run" >&2
    exit 1
  fi
  if [[ "$BASELINE_STORE" == 1 ]]; then
    echo ">>> Upgrade check: the four cells on the baseline '$BASE_REF', with this run's flow store"
    TAMMA_ELSA_SERVER_IMAGE="$PRE_UPGRADE_IMAGE" \
      "${dc[@]}" up -d --wait --wait-timeout 180 dispatch-observer desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2
  else
    baseline_files=()
    for f in "${compose_files[@]}"; do
      [[ "$f" == tests/cell-contract/flow-store.yml ]] || baseline_files+=("$f")
    done
    baseline_dc=(docker compose -p "$CELL_CONTRACT_COMPOSE_PROJECT")
    for f in "${baseline_files[@]}"; do baseline_dc+=(-f "$f"); done
    echo ">>> Upgrade check: the four cells on the baseline '$BASE_REF', without flow store settings"
    env -u FLOWS_DESKTOP_RELAY_URL -u FLOWS_DESKTOP_RELAY_KEY_ID -u FLOWS_DESKTOP_RELAY_KEY \
      -u FLOWS_SAAS_RELAY_URL -u FLOWS_SAAS_RELAY_KEY_ID -u FLOWS_SAAS_RELAY_KEY \
      TAMMA_ELSA_SERVER_IMAGE="$PRE_UPGRADE_IMAGE" \
      "${baseline_dc[@]}" up -d --wait --wait-timeout 180 dispatch-observer desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2
  fi
  export CELL_CONTRACT_BASELINE_STORE="$BASELINE_STORE"
  CELL_CONTRACT_BASELINE_RUNS_LEFT="$(leaves_runs_of "$PRE_UPGRADE_DIR")"
  export CELL_CONTRACT_BASELINE_RUNS_LEFT
  echo ">>> Upgrade check: the new cells leave the baseline's runs as they are: $CELL_CONTRACT_BASELINE_RUNS_LEFT"
  export DESKTOP_CELL_URL="http://127.0.0.1:$DESKTOP_CELL_1_PORT"
  export DESKTOP_CELL_2_URL="http://127.0.0.1:$DESKTOP_CELL_2_PORT"
  export SAAS_CELL_URL="http://127.0.0.1:$SAAS_CELL_1_PORT"
  export SAAS_CELL_2_URL="http://127.0.0.1:$SAAS_CELL_2_PORT"
  export CELL_CONTRACT_FORWARD_IMAGE="$TAMMA_ELSA_SERVER_IMAGE"
  RUST_LOG="${RUST_LOG:-warn,tamma_brain_server=info}" \
    scripts/run-one-test.sh cargo test -p tamma-brain-server --test elsa_cells real_cell_upgrade -- --ignored --exact --nocapture
  echo ">>> Upgrade check: passed"
fi

# S2 multi-cell check: start BOTH cells per pool concurrently against the shared pool DBs.
"${dc[@]}" up -d --wait --wait-timeout 180 dispatch-observer desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2

# A cell skips a store version that breaks one of its rules (schema, safety floors,
# engine...), and every run that needs it then fails later with a 503. Every flow in
# the store is one the test runs, so a skip fails the run here, with the cell's line.
if [[ -n "$STORE_DIR" ]]; then
  skipped=0
  for cell in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    # The cell reads the store once it is up: wait for the index it took.
    for _ in $(seq 1 60); do
      grep -q 'Brain flows: index .* in use' <<<"$(service_log "$cell")" && break
      sleep 1
    done
    log="$(service_log "$cell")"
    if ! grep -q 'Brain flows: index .* in use' <<<"$log"; then
      echo "::error::$cell did not take the contract store's index within 60s" >&2
      skipped=1
    fi
    if lines="$(grep -E 'Brain flow [^ ]+ .*skipped' <<<"$log")"; then
      echo "::error::$cell skipped a flow of the contract store:" >&2
      echo "$lines" >&2
      skipped=1
    fi
  done
  [[ "$skipped" == 0 ]] || exit 1
fi

export DESKTOP_CELL_URL="http://$("${dc[@]}" port desktop-cell-1 8080)"
export DESKTOP_CELL_2_URL="http://$("${dc[@]}" port desktop-cell-2 8080)"
export SAAS_CELL_URL="http://$("${dc[@]}" port saas-cell-1 8080)"
export SAAS_CELL_2_URL="http://$("${dc[@]}" port saas-cell-2 8080)"

# The gateway's warnings (why a cell answer was a 502: status, body size,
# decode error kind and path; never a body) reach the test output.
RUST_LOG="${RUST_LOG:-warn,tamma_brain_server=info}" \
  scripts/run-one-test.sh cargo test -p tamma-brain-server --test elsa_cells real_cell_contract -- --ignored --exact --nocapture

# The Desktop clients case (tests/desktop_clients.rs), with fixed answers: Tamma
# Desktop 0.1.69's capabilities, Desktop main's, and Desktop #1099's (as it is, and
# with the seven on every start), each on a seat of its own; every capability
# before engine 17 runs as well, with no fixed answers. The test keeps a transcript
# of every answer (ids, times, tokens and the brief's watermark replaced). It runs
# twice, on tenants of its own: the two transcripts must be the same (the noise
# check: nothing the normalising keeps may vary from run to run), and the same as
# the answers checked in for this cell build,
# tests/cell-contract/desktop-clients/<the cell commit, 7 digits>.txt. The
# transcript is left in DESKTOP_CLIENTS_TRANSCRIPTS (CI uploads it), so a new cell
# build's answers can be checked in from its first run.
desktop_clients() {
  local run="$1"
  echo ">>> Desktop clients: run '$run'"
  CELL_CONTRACT_TENANT="desktop-clients-$run" CELL_CONTRACT_TRANSCRIPT="$transcripts/$run.txt" \
    RUST_LOG="${RUST_LOG:-warn,tamma_brain_server=info}" \
    scripts/run-one-test.sh cargo test -p tamma-brain-server --test desktop_clients real_cell_desktop_clients -- --ignored --exact --nocapture
}
# The lines two transcripts differ on, per variant (the first field of a line).
differing_per_variant() {
  diff "$1" "$2" | sed -n 's/^[<>] \([^|]*\) |.*/\1/p' | sort | uniq -c | sed 's/^/>>>   /' || true
  echo ">>>   total: $(diff "$1" "$2" | grep -c '^[<>]' || true) lines"
}
# A difference fails the run at its end, after the checks below: a new cell build has no
# fixed answers yet, and its first run must still show whether everything else holds.
transcripts="${DESKTOP_CLIENTS_TRANSCRIPTS:-$(mktemp -d)}"
mkdir -p "$transcripts"
desktop_clients first
desktop_clients second
cell_commit="$(git -C "$TAMMA_CHECKOUT" rev-parse --short=7 HEAD)"
fixed="tests/cell-contract/desktop-clients/$cell_commit.txt"
cp "$transcripts/first.txt" "$transcripts/$cell_commit.txt"
echo ">>> Desktop clients: the two runs, differing lines per variant (noise check):"
differing_per_variant "$transcripts/first.txt" "$transcripts/second.txt"
clients_failed=0
if ! diff -u "$transcripts/first.txt" "$transcripts/second.txt" >"$transcripts/noise.diff"; then
  echo "::error::Desktop clients: the gateway answers differently on two runs (the transcript keeps noise)" >&2
  echo ">>> Desktop clients: the first run against the second:"
  cat "$transcripts/noise.diff"
  clients_failed=1
fi
if [[ ! -f "$fixed" ]]; then
  echo "::error::Desktop clients: no fixed answers for cell build $cell_commit ($fixed): check in this run's transcript (artifact desktop-clients-transcript-$(git -C "$TAMMA_CHECKOUT" rev-parse HEAD), $cell_commit.txt) after reading it" >&2
  clients_failed=1
else
  echo ">>> Desktop clients: the fixed answers ($fixed) against this run, differing lines per variant:"
  differing_per_variant "$fixed" "$transcripts/first.txt"
  if diff -u "$fixed" "$transcripts/first.txt" >"$transcripts/fixed.diff"; then
    echo ">>> Desktop clients: the answers are the fixed answers ($(wc -l <"$fixed") answers)"
  else
    echo "::error::Desktop clients: the gateway's answers differ from the fixed answers for cell build $cell_commit" >&2
    echo ">>> Desktop clients: the fixed answers, then this run's:"
    cat "$transcripts/fixed.diff"
    clients_failed=1
  fi
fi

# Rollback check (ROLLBACK_REF, the cells in production): the cells of that commit
# start on the databases the cells above have just used, answer a new run and the
# runs the cells above left, and then the cells above take those runs on again
# (real_cell_rollback). Rollback cells that read their flows from a store get this
# run's (production gives them its own); older ones get no flow store settings, as
# production gave them none. The test reads their engine to know which left runs
# they can carry on.
if [[ -n "${ROLLBACK_REF:-}" ]]; then
  rollback_sha="$ROLLBACK_REF"
  if ! git -C "$TAMMA_CHECKOUT" rev-parse --verify --quiet "$rollback_sha^{commit}" >/dev/null; then
    if ! git -C "$TAMMA_CHECKOUT" fetch --quiet --depth=1 origin "$ROLLBACK_REF"; then
      echo "::error::Rollback check: cannot fetch '$ROLLBACK_REF' into $TAMMA_CHECKOUT" >&2
      exit 1
    fi
    rollback_sha="$(git -C "$TAMMA_CHECKOUT" rev-parse FETCH_HEAD)"
  fi
  echo ">>> Rollback check: building the cells of '$rollback_sha'..."
  ROLLBACK_DIR="$(mktemp -d)"
  ROLLBACK_IMAGE="tamma-elsa:rollback-$$"
  git -C "$TAMMA_CHECKOUT" archive "$rollback_sha" apps/tamma-elsa | tar -x -C "$ROLLBACK_DIR"
  ROLLBACK_BUILD_ARGS=()
  export CELL_CONTRACT_ROLLBACK_STORE=0
  if [[ -n "$STORE_DIR" ]] && reads_store "$ROLLBACK_DIR"; then
    CELL_CONTRACT_ROLLBACK_STORE=1
    ROLLBACK_BUILD_ARGS=(${BUILD_ARGS[@]+"${BUILD_ARGS[@]}"})
  fi
  CELL_CONTRACT_ROLLBACK_ENGINE="$(cell_engine "$ROLLBACK_DIR" "$rollback_sha")"
  export CELL_CONTRACT_ROLLBACK_ENGINE
  CELL_CONTRACT_ROLLBACK_RUNS_LEFT="$(leaves_runs_of "$ROLLBACK_DIR")"
  export CELL_CONTRACT_ROLLBACK_RUNS_LEFT
  echo ">>> Rollback check: the new cells leave the rollback cells' runs as they are: $CELL_CONTRACT_ROLLBACK_RUNS_LEFT"
  echo ">>> Rollback check: the rollback cells are engine $CELL_CONTRACT_ROLLBACK_ENGINE, flow store: $CELL_CONTRACT_ROLLBACK_STORE"
  docker build -t "$ROLLBACK_IMAGE" ${ROLLBACK_BUILD_ARGS[@]+"${ROLLBACK_BUILD_ARGS[@]}"} \
    -f "$ROLLBACK_DIR/apps/tamma-elsa/src/Tamma.ElsaServer/Dockerfile" \
    "$ROLLBACK_DIR/apps/tamma-elsa"
  rollback_files=()
  for f in "${compose_files[@]}"; do
    if [[ "$f" != tests/cell-contract/flow-store.yml || "$CELL_CONTRACT_ROLLBACK_STORE" == 1 ]]; then
      rollback_files+=("$f")
    fi
  done
  export CELL_CONTRACT_ROLLBACK_IMAGE="$ROLLBACK_IMAGE"
  export CELL_CONTRACT_FORWARD_IMAGE="$TAMMA_ELSA_SERVER_IMAGE"
  export CELL_CONTRACT_ROLLBACK_COMPOSE_FILES="$(IFS=:; echo "${rollback_files[*]}")"
  RUST_LOG="${RUST_LOG:-warn,tamma_brain_server=info}" \
    scripts/run-one-test.sh cargo test -p tamma-brain-server --test elsa_cells real_cell_rollback -- --ignored --exact --nocapture
  echo ">>> Rollback check: passed"
else
  echo ">>> Rollback check NOT RUN: no ROLLBACK_REF for this cell version"
fi

# Disputed refusals (engine 22) and the engine 23 to 25 cases, last: real_cell_disputes publishes the
# store's second index, starts the cells above again on it, walks its cases, and with a rollback
# image of an older engine leaves runs for those cells too, then takes them on again.
if [[ -n "$STORE_DIR" && "${#NEXT_FLOWS[@]}" -gt 0 ]]; then
  export CELL_CONTRACT_FORWARD_IMAGE="$TAMMA_ELSA_SERVER_IMAGE"
  # The cells it starts look at the store every minute: a version is taken back while they run.
  export FLOWS_DESKTOP_REFRESH_MINUTES=1 FLOWS_SAAS_REFRESH_MINUTES=1
  RUST_LOG="${RUST_LOG:-warn,tamma_brain_server=info}" \
    scripts/run-one-test.sh cargo test -p tamma-brain-server --test elsa_cells real_engine22::real_cell_disputes -- --ignored --exact --nocapture
  echo ">>> Refusal dispute check: passed"
elif [[ "${REQUIRE_REFUSAL_DISPUTE:-0}" == 1 || "${REQUIRE_ENGINE_23:-0}" == 1 || "${REQUIRE_RUN_UNREADABLE:-0}" == 1 || "${REQUIRE_ENGINE_24:-0}" == 1 || "${REQUIRE_ENGINE_25:-0}" == 1 || "${REQUIRE_ENGINE_26:-0}" == 1 || "${REQUIRE_ENGINE_27:-0}" == 1 || "${REQUIRE_ENGINE_28:-0}" == 1 ]]; then
  echo "::error::this cell version requires the refusal dispute, engine 23 to 28 or run_unreadable cases, but there is no second index for it (it needs the flow store and refusal_flows)" >&2
  exit 1
else
  echo ">>> Refusal dispute check NOT RUN: these cells have no disputed refusals"
fi

# nginx writes every access to stdout. Any request to the dispatch mediator is a failure.
access_log=$("${dc[@]}" logs dispatch-observer)
if grep -E '"[A-Z]+ /' <<<"$access_log"; then
  exit 1
fi

if [[ "$clients_failed" != 0 ]]; then
  echo "::error::Desktop clients: see the errors above; every other check passed" >&2
  exit 1
fi
