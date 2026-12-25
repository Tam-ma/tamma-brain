"""Writes the made-up flows of the real-cell contract test into this folder.

    python3 tests/cell-contract/flows/generate.py <Tamma checkout>

The Desktop flows are wired as Tamma's own sample flows are
(tests/Tamma.FlowRunner.Tests/SampleFlows.cs), from the ports in the checkout's
apps/tamma-elsa/flows/brain/catalog/activity-catalog.json; the catalog flows as
CatalogFlowPolicy.BuildFlowDefinitionJson writes one. None is a real flow: the ids
are ones the cell starts as roots, the content is made up. Check a change with
Tamma's flow runner: `Tamma.FlowRunner dry-run --definition <file> --flows <this folder>`.

../flows-next gets the versions of the store's second index (real_cell_disputes), which only
cells of engine 22 or later run: the flows here stay what every other case runs.
"""
import json, os, sys

OUT = os.path.dirname(os.path.abspath(__file__))
NEXT = os.path.join(os.path.dirname(OUT), "flows-next")
BACK = os.path.join(os.path.dirname(OUT), "flows-back")
CATALOG_FILE = os.path.join(sys.argv[1], "apps/tamma-elsa/flows/brain/catalog/activity-catalog.json")
STORAGE = "Elsa.Workflows.WorkflowInstanceStorageDriver, Elsa.Workflows.Core"

def var(i, t): return {"id": i, "name": i, "typeName": t, "storageDriverTypeName": STORAGE}
def out(t, v): return {"typeName": t, "memoryReference": {"id": v}}
def invar(t, v): return {"typeName": t, "expression": {"type": "Variable", "value": {"id": v, "name": v, "typeName": t}}}
def lit(t, v): return {"typeName": t, "expression": {"type": "Literal", "value": v}}
def conn(a, b, port=None):
    s = {"activity": a}
    if port: s["port"] = port
    return {"source": s, "target": {"activity": b}}

def write(flow, folder=OUT):
    d = os.path.join(folder, flow["definitionId"]); os.makedirs(d, exist_ok=True)
    version = flow["customProperties"]["tamma:flowVersion"]
    with open(os.path.join(d, version + ".json"), "w") as f:
        f.write(json.dumps(flow, indent=2, ensure_ascii=False) + "\n")

STEP_OUTCOMES = ["Succeeded", "NeedsRevision", "Failed", "Blocked", "NeedsApproval", "Denied", "Expired"]

# --- A Desktop flow, wired as Tamma's SampleFlows.Build wires one, from the catalog's ports --
CATALOG = {a["type"]: a for a in json.load(open(CATALOG_FILE))["activities"]}
HUMAN = "Tamma.BrainCell.WaitForHumanResponseActivity"
STEP = "Tamma.BrainCell.WaitForDesktopStepActivity"
HUMAN_WAIT_PORTS = {"reasonCode", "question", "optionsJson", "questionsJson", "actionKey", "timeoutSeconds", "assumed", "assumptionReason"}

def variable_of(activity, port):
    if port.endswith("StateJson") or port == "stateJson": return "state"
    if port.startswith("approval"): return "wait" + port[len("approval"):]
    if activity == HUMAN and port in HUMAN_WAIT_PORTS: return "wait" + port[0].upper() + port[1:]
    return port

def desktop(flow_id, kind, init_inputs=None, subflows=(), has_apply=True, engine=1, version="1.0.0"):
    B = "Tamma.BrainCell." + kind
    acts = [("Init", B + "InitActivity"), ("Prepare", B + "PrepareStepActivity"), ("Step", STEP), ("Human", HUMAN),
            ("Advance", B + "AdvanceActivity"), ("Finish", B + "FinishActivity")]
    if has_apply: acts.append(("Apply", B + "ApplyHumanResponseActivity"))
    variables = {}
    for _, t in acts:
        for o in CATALOG[t]["outputs"]:
            variables.setdefault(variable_of(t, o["name"]), o["type"])
    literals = {"Init": init_inputs or {}}
    def activity(name, t):
        o = {"id": name, "type": t, "version": 1}
        for p in CATALOG[t]["outputs"]:
            o[p["name"]] = out(p["type"], variable_of(t, p["name"]))
        for p in CATALOG[t]["inputs"]:
            v = variable_of(t, p["name"])
            if p["name"] in literals.get(name, {}): o[p["name"]] = lit(p["type"], literals[name][p["name"]])
            # Init runs first: a variable it read could only be a later activity's output.
            # Its inputs are literals or the activity's own defaults; a bounded one
            # (BrainSafetyBounds) that is not a literal makes the cell skip the file.
            elif name != "Init" and v in variables: o[p["name"]] = invar(p["type"], v)
        return o
    conns = [conn("Init", "Prepare")]
    for port in CATALOG[B + "PrepareStepActivity"]["outcomes"]:
        conns.append(conn("Prepare", {"ExecuteStep": "Step", "Terminal": "Finish"}.get(port, "Human"), port))
    conns += [conn("Step", "Advance", p) for p in CATALOG[STEP]["outcomes"]]
    conns += [conn("Human", "Apply" if has_apply else "Advance", p) for p in CATALOG[HUMAN]["outcomes"]]
    conns.append(conn("Advance", "Prepare"))
    if has_apply: conns.append(conn("Apply", "Prepare"))
    conns.append(conn("Finish", "Done"))
    requires = {"engine": f">={engine}"}
    # One exact version each: 1.0.0, or the one a dict names.
    if subflows: requires["flows"] = dict(subflows) if isinstance(subflows, dict) else {s: "1.0.0" for s in subflows}
    return {"definitionId": flow_id, "name": "Contract test " + flow_id, "version": 1, "requires": requires,
            "customProperties": {"tamma:flowVersion": version, "tamma:pools": ["desktop", "saas"]},
            "variables": [var(k, v) for k, v in variables.items()],
            "root": {"id": "Flow", "type": "Elsa.Flowchart", "version": 1,
                     "activities": [activity(n, t) for n, t in acts] + [{"id": "Done", "type": "Elsa.Finish", "version": 1}],
                     "connections": conns}}

# --- A catalog flow, as CatalogFlowPolicy.BuildFlowDefinitionJson writes one ------------------
def catalog(flow_id, engine, spec, flows=None, subflow=None, pools=("desktop", "saas"), version="1.0.0"):
    B = "Tamma.BrainCell."
    requires = {"engine": f">={engine}"}
    if flows: requires["flows"] = flows
    props = {"tamma:flowVersion": version, "tamma:pools": list(pools), "tamma:catalogSpec": spec}
    if subflow is not None: props["tamma:subflow"] = subflow
    acts = [
        {"id": "Init", "type": B + "InitCatalogFlow", "version": 1, "stateJson": out("String", "state")},
        {"id": "Prepare", "type": B + "PrepareCatalogStep", "version": 1, "stateJson": invar("String", "state"),
         "stageId": out("String", "stageId"), "stepJson": out("String", "stepJson"), "waitId": out("String", "waitId"),
         "waitKind": out("String", "waitKind"), "waitReasonCode": out("String", "waitReasonCode"),
         "waitQuestion": out("String", "waitQuestion"), "waitOptionsJson": out("String", "waitOptionsJson"),
         "waitActionKey": out("String", "waitActionKey"), "waitTimeoutSeconds": out("Int32", "waitTimeoutSeconds")},
        {"id": "Step", "type": B + "WaitForDesktopStepActivity", "version": 1, "stageId": invar("String", "stageId"),
         "stepJson": invar("String", "stepJson"), "outcome": out("String", "outcome"), "receiptJson": out("String", "receiptJson")},
        {"id": "Human", "type": B + "WaitForHumanResponseActivity", "version": 1, "stageId": invar("String", "stageId"),
         "waitId": invar("String", "waitId"), "waitKind": invar("String", "waitKind"), "reasonCode": invar("String", "waitReasonCode"),
         "question": invar("String", "waitQuestion"), "optionsJson": invar("String", "waitOptionsJson"),
         "actionKey": invar("String", "waitActionKey"), "timeoutSeconds": invar("Int32", "waitTimeoutSeconds"),
         "choice": out("String", "choice"), "timedOut": out("Boolean", "timedOut")},
        {"id": "Advance", "type": B + "AdvanceCatalogFlow", "version": 1, "stateJson": invar("String", "state"),
         "outcome": invar("String", "outcome"), "receiptJson": invar("String", "receiptJson"), "choice": invar("String", "choice"),
         "timedOut": invar("Boolean", "timedOut"), "nextStateJson": out("String", "state")},
        {"id": "Finish", "type": B + "FinishCatalogFlow", "version": 1, "stateJson": invar("String", "state")},
        {"id": "Done", "type": "Elsa.Finish", "version": 1},
    ]
    conns = [conn("Init", "Prepare"), conn("Prepare", "Step", "ExecuteStep"), conn("Prepare", "Human", "AwaitHuman"),
             conn("Prepare", "Finish", "Terminal")]
    conns += [conn("Step", "Advance", p) for p in STEP_OUTCOMES]
    conns += [conn("Human", "Advance", "Responded"), conn("Human", "Advance", "Expired"), conn("Advance", "Prepare"),
              conn("Finish", "Done")]
    variables = [var("state", "String"), var("stageId", "String"), var("stepJson", "String"), var("outcome", "String"),
                 var("receiptJson", "String"), var("waitId", "String"), var("waitKind", "String"), var("waitReasonCode", "String"),
                 var("waitQuestion", "String"), var("waitOptionsJson", "String"), var("waitActionKey", "String"),
                 var("waitTimeoutSeconds", "Int32"), var("choice", "String"), var("timedOut", "Boolean")]
    return {"definitionId": flow_id, "name": "Contract test " + flow_id, "version": 1, "requires": requires,
            "customProperties": props, "variables": variables,
            "root": {"id": "CatalogFlowchart", "type": "Elsa.Flowchart", "version": 1, "activities": acts, "connections": conns}}

def stage(stage_id, kind="work", role="developer", **extra):
    s = {"stage_id": stage_id, "title": stage_id.replace("_", " ").capitalize(), "role": role, "kind": kind}
    s.update(extra); return s

write(desktop("desktop-issue-cycle", "DesktopCycle", {"isChild": False, "maxSteps": 100}, ["desktop-subtask", "desktop-coding"]))
write(desktop("desktop-subtask", "DesktopCycle", {"isChild": True, "maxSteps": 100}))
write(desktop("desktop-coding", "DesktopCoding"))
# The Desktop dev run and the requirements flow, made up in the shape of Tamma's: coded
# Desktop-only roots (BrainCellBridgeService DesktopOnlyRoots), so a start needs a run_context
# and the SaaS pool never runs them, whatever the file's pools; their stages are the cell's
# (DesktopDebug, DesktopRequirements). A store's cells have no version of a flow without a
# file and refuse its start (503 flow_unavailable).
write(desktop("desktop-debug", "DesktopDebug"))
write(desktop("desktop-requirements", "DesktopRequirements"))
# Switched off in the index ("enabled": false): a start is 409 WORKFLOW.NOT_AVAILABLE.
write(catalog("research", 2, {"stages": [stage("draft")]}))
# Engine 9: calls after the model's turn (exact_calls, after_calls), then a receipt with `calls`.
write(catalog("plan", 9, {"stages": [
    stage("tidy", after=[{"type": "verify_gate", "checks": ["tests", "lint"]}, {"type": "git_action", "key": "commit"}])]}))
# Engine 10: a panel of three seats that passes by majority.
write(catalog("spec", 10, {"stages": [
    stage("draft", role="architect"),
    stage("vote", kind="review_vote", role="reviewer", seats=["tester", "devops", "sre"], **{"pass": "majority"},
          routes={"pass": {"end": "completed"}, "revise": {"goto": "draft", "loop": "redo"}})],
    "loops": {"redo": {"max": 2}}}))
# Engine 11: one child flow per target the first step lists, in parallel, then fan-in.
write(catalog("contract-part", 2, {"stages": [stage("part")]}, subflow={"inputs": [], "outputs": [{"name": "status", "meaning": "How the part went", "codes": ["done"]}]}))
write(catalog("split-work", 11, {"stages": [
    stage("list", role="architect"),
    stage("parts", for_each={"from_stage": "list", "max": 2, "mode": "parallel", "on_error": "continue"},
          sub_flow={"workflow_id": "contract-part", "version": "1.0.0"})]},
    flows={"contract-part": "1.0.0"}))
# Engine 13: a step with a stored prompt (tests/cell-contract/prompts/contract_role/), and the
# brief of its own that ends the prompt. run.sh leaves it out of the store of an older cell.
write(catalog("spike", 13, {"stages": [
    stage("probe", prompt={"role": "contract_role", "action": "probe"},
          brief="Input: the made-up issue. Output: one short note. Done when the note names the issue.")]}))
# Tamma #817: a catalog flow starts in the pools its own file names, and nowhere else. One
# flow for each pool alone; the cell of the other pool neither lists nor starts it.
write(catalog("local-notes", 2, {"stages": [stage("note")]}, pools=["desktop"]))
write(catalog("hosted-notes", 2, {"stages": [stage("note")]}, pools=["saas"]))
# Engine 14: a call on the list an earlier stage's reply holds ({"from": "<stage>.<field>"}),
# which only the client has. Only a client that declares data_calls starts it.
write(catalog("file-issues", 14, {"stages": [
    stage("draft"),
    stage("create", kind="bookkeeping", reads_stages=["draft"],
          call={"type": "tracker_action", "key": "tracker.issue.create", "params": {"items": {"from": "draft.issues"}}})]}))
# Engine 15 (Tamma #826): an ask the client's Orchestrator may answer ("answers": "orchestrator").
# When `try` fails, its wait marks the choice that keeps the run going ("retry") for the
# Orchestrator; "escalate" stays the person's. When `tidy` fails, a plain ask: no mark at all.
write(catalog("sort-out", 15, {"stages": [
    stage("try", max_retries=0, routes={"failed": {"ask": {
        "answers": "orchestrator", "timeout": "none", "choices": {"again": "retry", "stop": "escalate"}}}}),
    stage("tidy", max_retries=0, routes={"failed": {"ask": {
        "timeout": "none", "choices": {"again": "retry", "stop": "escalate"}}}})]}))
# Tamma #821: a step that edits (`bash` is not a read-only tool) names a later stage in
# reads_stages, the check that sends the run back to it. The first time round the step
# does not read it (it has not run); after the check sent the run back, it does.
write(catalog("fix-and-check", 5, {"stages": [
    stage("fix", max_retries=0, allowed_tools=["read", "bash"], reads_stages=["check"]),
    stage("check", max_retries=0, routes={"revise": {"goto": "fix", "loop": "redo"}})],
    "loops": {"redo": {"max": 2}}}))
# Engine 16 (Tamma #840): git.release.publish, a call on the list an earlier stage's reply
# holds. Only a client that declares data_calls and release_publish starts it. It changes
# something, so the step never runs twice by itself (max_retries 3 here, 0 on the wire),
# and a "no" takes the stage's `denied` route, here to the only_on_fail `hold`.
RELEASE_STAGES = [
    stage("draft"),
    stage("publish", kind="bookkeeping", reads_stages=["draft"], max_retries=3,
          call={"type": "tracker_action", "key": "git.release.publish", "params": {"items": {"from": "draft.releases"}}},
          routes={"denied": {"goto": "hold"}}),
    stage("hold", only_on_fail=True)]
write(catalog("publish-release", 16, {"stages": RELEASE_STAGES}))
# The same call in a child flow only: the client still needs release_publish to start the parent.
write(catalog("release-part", 16, {"stages": RELEASE_STAGES},
              subflow={"inputs": [], "outputs": [{"name": "status", "meaning": "How the release went", "codes": ["done"]}]}))
write(catalog("ship-release", 16, {"stages": [
    stage("prepare"),
    stage("ship", sub_flow={"workflow_id": "release-part", "version": "1.0.0", "inputs": {}})]},
    flows={"release-part": "1.0.0"}))
# Tamma #848, as its BrainCellOpenWaitTests: a flow with routes, whose stages have no route for
# `blocked`. A blocked step (with action_outcome needs_approval: approval_missing) asks the person:
# on `open` (no timeout_seconds) for an hour before #848 and with no deadline from #848 on, on
# `timed` for its 120 seconds on both. A flow without routes (local-notes) escalates instead.
write(catalog("hold-notes", 5, {"stages": [
    stage("open", routes={"pass": "next"}),
    stage("timed", timeout_seconds=120, routes={"pass": "next"})]}))
# Engine 17 (Tamma #849, and #853's read tools): a stage that may only read. The step says
# "read_only": true, and only a client that declares read_only_steps starts the flow. Its
# shell does not count as a change, so the flow does not deliver changes.
write(catalog("look-first", 17, {"stages": [
    stage("inspect", role="devops", read_only=True,
          allowed_tools=["read", "grep", "bash", "git_read", "forge_read", "tracker_read"]),
    stage("note")]}))
# Engine 18 (Tamma #853): wait for the checks of the run's own pull request (no `pr`), at most
# 30 minutes, then merge it. Each result has its route, as in Tamma's flow README. Only a
# client that declares pr_delivery (and calls_and_fill) starts it.
write(catalog("merge-when-green", 18, {"stages": [
    stage("change"),
    stage("checks", kind="bookkeeping", role="devops",
          call={"type": "tracker_action", "key": "forge.pr.checks.wait", "params": {"deadline_minutes": 30}},
          result=["passed", "checks_failed", "still_running"],
          routes={"passed": "next", "checks_failed": "escalate", "still_running": "ask"}),
    stage("merge", kind="bookkeeping", role="devops", call={"type": "git_action", "key": "merge_pull_request"})]}))
# Engine 18 (Tamma #853): take down the preview an earlier stage handed back (a field of its
# output.local, which only the client has). Only a client that declares preview_teardown (and
# calls_and_fill) starts it.
write(catalog("drop-preview", 18, {"stages": [
    stage("preview", role="devops", output={"local": {"environment": {"max_chars": 100}}}),
    stage("remove", kind="bookkeeping", role="devops", reads_stages=["preview"],
          call={"type": "tracker_action", "key": "preview.teardown",
                "params": {"environment_id": {"fill": "{preview.environment}"}}})]}))
# Engine 19 (Tamma #854): a stage that runs a small shared flow of the client
# (`local_flow.run`, flow `run.worktrees.prepare`), as Tamma's flow README has it: the parent lists
# the repositories and runs `sample-repository` for each; the child prepares its checkout (its
# `repository` is the target's) and works on its branch. Only a client that declares local_flows
# (and calls_and_fill, for_each_flows) starts the parent.
write(catalog("sample-repository", 19, {"stages": [
    stage("prepare", kind="bookkeeping", role="devops",
          call={"type": "tracker_action", "key": "local_flow.run", "params": {"flow": "run.worktrees.prepare"}},
          output={"local": {"branch": {"max_chars": 200}}}),
    stage("change", reads_stages=["prepare"], brief={"fill": "Make the change on {prepare.branch}."})]},
    subflow={"inputs": [], "outputs": [{"name": "status", "meaning": "How the change went", "codes": ["done"]}]}))
write(catalog("sample-repositories", 19, {"stages": [
    stage("list", role="architect"),
    stage("each", for_each={"from_stage": "list", "max": 8},
          sub_flow={"workflow_id": "sample-repository", "version": "1.0.0"},
          routes={"completed": "next", "escalated": "escalate", "halted": "halt"})]},
    flows={"sample-repository": "1.0.0"}))
# Engine 20 (Tamma #869): how often the client may ask the model to correct an output that does
# not fit (`output.repair_turns`, 0 to 3; left out means 1). The cell passes it on in the step's
# `output`, and only the client counts the turns; no capability gates it (an older client does
# one turn). In the SaaS pool only, so the Desktop clients' catalogs are the same on every cell.
write(catalog("hosted-summary", 20, {"stages": [
    stage("summary", output={"local": {"summary": {"max_chars": 500}}, "repair_turns": 2})]}, pools=["saas"]))
# Engine 21 (Tamma #871): the keys that got their own call type, on an earlier stage's list as
# in Tamma's flow README: `git_action git.branch.delete.local` here, the two `forge_action`
# pull request comments in `answer-reviews`. Each needs its own capability (and
# calls_and_fill, data_calls), which the run token does not keep: a client declares it on each
# later call too, or the gateway holds the step back.
# `post_review` is not called `review`: engine 21 at a24fdbf5 wrongly applies the coded flows'
# rule for a stage of that name to catalog flows too (a succeeded receipt without
# `review_approved` is a failure). Tamma #887 fixed it in engine 22: `review-changes` below.
write(catalog("tidy-branches", 21, {"stages": [
    stage("pick"),
    stage("remove", kind="bookkeeping", reads_stages=["pick"],
          call={"type": "git_action", "key": "git.branch.delete.local", "params": {"items": {"from": "pick.branches"}}})]}))
write(catalog("answer-reviews", 21, {"stages": [
    stage("draft"),
    stage("reply", kind="bookkeeping", reads_stages=["draft"],
          call={"type": "forge_action", "key": "forge.pr.comment", "params": {"items": {"from": "draft.comments"}}}),
    stage("post_review", kind="bookkeeping", reads_stages=["draft"],
          call={"type": "forge_action", "key": "forge.pr.review.comment", "params": {"items": {"from": "draft.reviews"}}})]}))
# Engine 21 (Tamma #874): a wait the cell's timer ends, which the cell then says it ended
# (`ended_by_cell`). The gate `hold` waits 60 seconds (the least a stage may ask for), and its
# expiry ends the run as `unanswered`: an ending of the flow's own, which nothing but the flag
# tells from one a person's answer made (a pause at a blocked step always ends as
# `wait_expired`, which the gateway knows by itself). In the SaaS pool only, so the Desktop
# clients' catalogs are the same on every cell.
write(catalog("short-hold", 21, {
    "outcomes": {"unanswered": "escalate"},
    "stages": [
        stage("note"),
        stage("hold", kind="gate", role="product_owner", timeout_seconds=60,
              routes={"timed_out": {"end": "unanswered"}})]}, pools=["saas"]))
# Engine 22 (Tamma #887): a call stage named `review`, as in real flows. Its plain `succeeded`
# receipt, without `review_approved`, takes the run on. It says engine 22, so no older cell,
# which would fail that receipt, loads it.
write(catalog("review-changes", 22, {"stages": [
    stage("draft"),
    stage("review", kind="bookkeeping", reads_stages=["draft"],
          call={"type": "forge_action", "key": "forge.pr.review.comment", "params": {"items": {"from": "draft.reviews"}}})]}))

# --- ../flows-next: the store's second index (engine 22, Tamma #875, #877, #880) --------------
# `desktop-coding` with `refusalRoutes`, which is what turns disputes on, and with the two flows
# a settled dispute may start; the issue cycle that starts that version as a child. The routes
# are those of Tamma's flow README. `refusalRoutes` makes the version need engine 22.
REFUSAL_FLOWS = ["requirement-question", "tool-availability"]
REFUSAL_ROUTES = {"refusalRoutes": json.dumps({
    "refusal_wrong": "continue", "refusal_agreed": "same_stage", "real_bug": "flow:desktop-debug",
    "tests_change": "stage:red_review", "design_change": "stage:design",
    "requirement_unclear": "flow:requirement-question", "tool_missing": "flow:tool-availability"},
    separators=(",", ":"))}
write(desktop("desktop-coding", "DesktopCoding", REFUSAL_ROUTES, REFUSAL_FLOWS, engine=22, version="1.1.0"), NEXT)
write(desktop("desktop-issue-cycle", "DesktopCycle", {"isChild": False, "maxSteps": 100},
              {"desktop-subtask": "1.0.0", "desktop-coding": "1.1.0"}, engine=22, version="1.1.0"), NEXT)

def refusal_flow(flow_id, codes, inputs):
    """One step whose result is how the flow ends."""
    return catalog(flow_id, 22, {
        "outcomes": {c: "complete" for c in codes},
        "stages": [stage("look", max_retries=0, result=codes, routes={c: {"end": c} for c in codes})]},
        subflow={"inputs": [{"name": i, "meaning": "Made up: a code of the cell.", "required": True} for i in inputs],
                 "outputs": [{"name": "result", "meaning": "How it ended.", "codes": codes}]})

write(refusal_flow("requirement-question", ["answered", "declined"], ["question_code", "from_run_id"]), NEXT)
write(refusal_flow("tool-availability", ["available", "alternative", "not_available", "proceed_without", "stopped_by_person"],
                   ["needed_for", "missing_code", "from_run_id"]), NEXT)

# Engine 23 (Tamma #889), and engines 24 and 25. The same `desktop-coding`, whose own `requires.engine`
# turns the two rules about a missing tool on: a person may end `tool-availability` with
# `install_requested`, and a tool an agent said can be used, missing again, is the person's to
# decide. Cells below a version's engine skip it and run the one before. Engines 24 and 25
# change nothing in these flows: their versions are for the runs real_cell_disputes leaves on the cells
# under test, which the cells before them must refuse (`needs_newer_cell`). So the newest version
# of each needs the newest engine: a new engine gets a line in this list.
TOOL_CODES = ["available", "alternative", "not_available", "proceed_without", "stopped_by_person", "install_requested"]
for engine, coding, tool, findings in [(23, "1.2.0", "1.1.0", "1.0.0"), (24, "1.3.0", "1.2.0", "1.1.0"),
                                       (25, "1.4.0", "1.3.0", "1.2.0")]:
    write(desktop("desktop-coding", "DesktopCoding", REFUSAL_ROUTES,
                  {"requirement-question": "1.0.0", "tool-availability": tool}, engine=engine, version=coding), NEXT)
    # `tool-availability` with that ending, by a person's choice (`ask_person`) and by a step's
    # own result, which must not count as one.
    write(catalog("tool-availability", engine, {
        "outcomes": {c: "complete" for c in TOOL_CODES},
        "stages": [stage("look", max_retries=0, result=TOOL_CODES + ["ask_person"], routes={
            **{c: {"end": c} for c in TOOL_CODES},
            "ask_person": {"ask": {"timeout": "none", "choices": {
                "install": {"end": "install_requested"}, "stop": {"end": "stopped_by_person"}}}}})]},
        subflow={"inputs": [{"name": i, "meaning": "Made up: a code of the cell.", "required": True}
                            for i in ["needed_for", "missing_code", "from_run_id"]],
                 "outputs": [{"name": "result", "meaning": "How it ended.", "codes": TOOL_CODES}]},
        version=tool), NEXT)
    # A choice that goes on, or finishes, with something found still open
    # (`accepts_open_findings`): the person's alone, though the Orchestrator may answer the ask
    # (`skip`).
    write(catalog("accept-findings", engine, {"stages": [
        stage("check", max_retries=0, routes={"failed": {"ask": {"answers": "orchestrator", "timeout": "none", "choices": {
            "leave": {"goto": "report", "accepts_open_findings": True},
            "finish": {"end": "completed", "accepts_open_findings": True},
            "skip": {"goto": "report"}}}}}),
        stage("report")]}, version=findings), NEXT)

# Engine 24 (Tamma #892, #893): a gate about an action, whose choice that goes on is an approval
# (`approves`), and a commit that may have nothing to commit (`nothing_to_do`). `commit-notes`
# has the route for it, which needs engine 24; `commit-plain` has none, so older cells run it
# too, and there it is a failure.
def commit_flow(flow_id, engine, **routes):
    return catalog(flow_id, engine, {"stages": [
        stage("draft"),
        stage("ask", kind="gate", role="product_owner", human_approval_action="sample.post", timeout="none",
              choices={"post": "Post it", "skip": "Go on without"},
              routes={"post": "next", "skip": {"goto": "report"}}),
        stage("commit", kind="bookkeeping", max_retries=0, call={"type": "git_action", "key": "commit"},
              **({"routes": routes} if routes else {})),
        stage("record"),
        stage("report")]})
write(commit_flow("commit-plain", 22), NEXT)
write(commit_flow("commit-notes", 24, nothing_to_do={"goto": "report"}), NEXT)

# Engine 25 (Tamma #896): requirements without a limit on question rounds, and one automatic
# change at the approval. Only a client that declares `requirements_settled_by` gets it; every
# other one, and every older cell, keeps 1.0.0.
write(desktop("desktop-requirements", "DesktopRequirements", {"untilAnswered": True, "maxChangeRounds": 1},
              engine=25, version="1.1.0"), NEXT)

# --- ../flows-back: a version is taken back (real_way_back.rs) ---------------------------------
# 1.1.0 of the requirements flow, taken back as the flows repo does it: a new version with exactly
# what 1.0.0 has, which says so.
back = desktop("desktop-requirements", "DesktopRequirements", version="1.1.1")
back["customProperties"]["tamma:rollbackOf"] = "1.0.0"
write(back, BACK)
