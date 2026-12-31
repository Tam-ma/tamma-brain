# Tamma Desktop client: what to call

Tamma Desktop talks to one host, `https://brain.tamma.dev`, for both Tamma AI engines.
The edge router there picks the engine (`docs/LITE-CLOUDFLARE.md`, "Router rules").
Cells are internal: Desktop never calls a cell URL. The gateway picks the Desktop pool from
the signed seat token.

Request and response shapes are the JSON Schemas in `schemas/v1/` (Rust clients can use
`tamma-brain-protocol` directly). Every seat call carries:

- `Authorization: Bearer <seat JWT>` (from tamma-desktop-web).
- `x-tamma-dpop: <proof>`: `b64url(payload).b64url(Ed25519 signature)` by the registered device
  key. The payload is JSON with these fields:
  - `htm`: the method;
  - `htu`: the request **path**;
  - `iat_ms`: milliseconds since epoch, within ±60 s;
  - `jti`: a single-use id, 16 to 128 chars;
  - `device_id`;
  - `ath` = base64url(SHA-256(bearer)).

  Every request needs a fresh proof, including a retry: a proof sent twice is refused as a
  replay.
- `x-tamma-protocol-version: v2`, or `"protocol_version": "v2"` on `start`. Pause and resume
  need v2.

## What this gateway takes (`x-tamma-gateway-capabilities`)

The gateway refuses a request with a field it does not know (`400`), and a gateway can be
older than the client: during a rollout, or after a rollback. So **a new field that a client
may send has a name in this response header**:

```
x-tamma-gateway-capabilities: refusal_tool_hash,requirements_settled_by,open_runs,step_waits_for_person,continue_run,approval_changes
```

- **Where.** On every answer the full Brain's gateway gives under `/v1/workflows/`: successes,
  errors, replays, and also `401`, `404`, `405`, `408`, `413` and `429`. It describes the
  gateway answering now, not the cells, and not the gateway that first gave a replayed answer.
- **Format.** Names separated by commas, each `[a-z0-9_]+`, none twice, at most 32 names and
  1 KiB. Allow spaces around a comma. Ignore names you don't know.
- **When to send a field.** Decide once, when you first build the request: send the field only
  if the latest `/v1/workflows/*` answer for that seat from that gateway lists its name. No
  header, or an empty one, means none. Keep Full and Lite apart: Lite sends no such header
  today, and neither do the edge router's own errors (when it cannot reach the gateway). Don't
  keep the list for long, such as across restarts.
- **A retry is the same request, unchanged.** Never add or drop the field on a retry, whatever
  the header says by then: a later answer without the header counts only for requests you build
  after it. The gateway knows a repeated receipt by its whole content. If the first one was
  taken and only its answer was lost, the same receipt gets that answer again, but a changed
  one gets `409` (`conflict: a different receipt was already submitted for this step`), which
  counts as an out-of-order request.

| Name | The client may send |
|---|---|
| `refusal_tool_hash` | `tool_sha256` on a fact of a `verification` (see "Which tool is missing") |
| `requirements_settled_by` | `settled_by` on `requirements` of an `ask` receipt (see "Requirements runs") |
| `step_waits_for_person` | `step_waits_for_person` on a resume (see "A step that waits for the person") |
| `open_runs` | the calls `/v1/workflows/open` and `/v1/workflows/open/cancel` (see "Every open run") |
| `continue_run` | the call `/v1/workflows/continue` (see "Going on after a lost answer") |
| `approval_changes` | `changed` on the receipt of a step with `rework` (see "Change something first") |
| `blocks_v1` | the calls `/v1/runs/*`, and `blocks_v1` with `computer` on `/v1/workflows/active` (see "Runs of `blocks.v1`"). Listed only where they are switched on; in production they are off |

**If a receipt is refused all the same.** The gateway can change between two requests. When a
receipt with `tool_sha256` gets `400` with `code: "bad_request"` and a `message` that contains
``unknown field `tool_sha256` ``, send it once more without that field, and keep to that
receipt from then on. Nothing was recorded for the refused one. The same goes for `settled_by`
and ``unknown field `settled_by` ``.

The same goes for `action_outcome: nothing_to_do` (Tamma #893), which has no name in the
header. Send it only at a step whose `accepts_action_outcomes` lists it: the values the cell
takes for that step beyond `done`, `needs_approval` and `denied`. Ignore names you don't know;
no list means no other value. The receipt is `failed` with the note
`git_action.nothing_to_commit`. A gateway from before it answers `400` with
`code: "bad_request"` and a `message` that contains ``unknown variant `nothing_to_do` ``. Then
send the receipt once more, with the same `run_token` and `step_seq`, without `action_outcome`.

These are the only reasons to change a receipt you have sent. Any other `400` is not about
this.

**Absent project checks (`checks_absent`, `accepts_checks_absent`).** A step whose checks ask
for `build` or `lint` lists those names in `accepts_checks_absent` (left out when empty;
`typecheck` stays a legal value of the closed set though no engine step asks for it today).
A Lite gate can name `lint` without requiring it; then `lint` is not listed. Report only names
that the step lists. When a project does not define one of those checks, report it in the receipt's
`checks_absent` list (only `build`, `lint`, `typecheck`; duplicates ignored, at most 16 entries,
`null` treated as empty) and leave its pass flag out — never report it as passed.
`checks_absent` is only for a check the project does not define. A check that is defined but
whose command is missing or cannot run is failed, or a missing tool; it is not absent. Any
other value or shape, `tests` included, returns `400` with `invalid_checks_absent`.
`/evaluate` validates `checks_absent` the same way without changing scores or verdicts.
Combining `lint_passed: true` with `lint` in `checks_absent` counts as failed, and
`lint_passed: false` still fails verification. Missing or failing tests stay strict.

**If that second receipt gets the `409` above**, an earlier try with the field or value had been taken
before the gateway was rolled back, and its answer was lost. The body is contract, exactly:

```json
{"code": "conflict", "message": "conflict: a different receipt was already submitted for this step"}
```

Match it **only as the answer to your own resend without the field or value**. Anywhere else it means
that two different receipts were sent for one step, which is a fault in the client.
The stored answer is kept for 15 minutes. After that, the resend gets `409` `stale_step` if the
run is still going (treat it like the `409` above), or the ending if the run has ended (on Lite,
`401` once the step's token has expired).

Don't send more changed receipts. Send one resume, `respond {run_token, resume_state}`, with the step's token:

- The run has ended: the resume answers with its ending. Done.
- `409` `stale_step`: the run went on, and you don't have its new token. For a **child run**,
  resume its parent, which gives the child's token where the child is now (if the child is at a
  step; a child that waits for a person or for its own children is listed without a token).
- For a **root run** nothing gives a newer token: a resume does not, and
  `/v1/workflows/active` and `events` carry none. They still show where the run is. Only the
  first receipt, unchanged and with the field or value, gets the lost answer, from a gateway that knows
  it, within 15 minutes of the first try. So try that one again now and then during
  that time. After it, tell the person; the run can still be cancelled with the token you have.

**Adding a field later** (for this repository): add its name to `GATEWAY_CAPABILITIES`
(`crates/tamma-brain-protocol/src/v1.rs`) in the change that makes the gateway take the field,
never before, and a row to the table above. A name is contract once released: it is not
renamed or used for something else, and it goes only when the gateway stops taking the field.
Lite lists a name only once Lite really takes the field.

## Choosing the engine

| Seat | Default (`/v1/workflows/start`, `/v1/devices/register`) | Explicit Lite (`/v1/lite/workflows/start`, `/v1/lite/devices/register`) |
|---|---|---|
| `free` | Lite | Lite |
| `pro`, `team`, `enterprise` | Full Brain (Hetzner, Elsa cells) | Lite |

- **Signed choice.** The engine choice is the path. The DPoP proof binds the path, so the
  device key signs the choice. A proof made for `/v1/workflows/start` does not open
  `/v1/lite/workflows/start`, and the reverse is also true.
- **Who may use Lite.** Lite accepts any seat with `tamma_ai_enabled`. The full Brain still
  refuses `free` seats, so a seat can always choose its own tier or a lower one.
- **Register on Lite first.** Lite has its own device registry. Before a seat's first
  explicit-Lite start, register the device once with `POST /v1/lite/devices/register`, using
  the same body as `/v1/devices/register`.
- **No fallback.** Explicit-Lite requests never fall back to the full Brain. If Lite is down,
  they get `503 CELL.UNAVAILABLE`. Retry after the body's `retry_after_ms`, or after the
  `Retry-After` header when it is present.
- **Rest of the run.** All later calls of a run (`next-step`, `respond`, `events`,
  `evaluate`, `orc/decide`) use the ordinary paths. The router sends them to the engine that
  sealed the `run_token`.
- **Workflows.** Lite serves the packs of its flow store (`GET /v1/lite/flows` says which; today
  `reference@1.1.0`:
  `issue-to-pr`, `bugfix-fast`). The full Brain serves the Elsa cell workflows
  (`desktop-issue-cycle`, `desktop-subtask`, `git-commit-push`, `repo-hygiene`,
  `desktop-triage`, and so on).
- **Workflows turned off.** A Lite workflow the flow index turns off (`enabled: false`),
  or one that spawns such a workflow at any depth, answers `start` with `409 WORKFLOW.NOT_AVAILABLE` and the neutral message "This workflow
  is not available right now.", and the catalog lists it with `available: false`. Don't
  retry it and don't start another flow in its place. Runs already going are not affected
  (`docs/FLOWS.md`).
- **A flow the cell has no version of.** On the full Brain, a `start` the Elsa cell refuses
  because its flow store has no valid version of the flow answers the same `409
  WORKFLOW.NOT_AVAILABLE` with no `retry_after_ms`. It won't pass until the flow store
  changes or the cell next checks it, so don't retry it in a loop. A start the cell
  refuses for a reason that may pass (its store not read yet, the store unreachable, the
  cell's own error) is `503 CELL.UNAVAILABLE`: retry after `retry_after_ms`. Later calls
  of a run (`next-step`, `respond`, `cancel`) that the cell refuses this way are always
  `503 CELL.UNAVAILABLE`. The cell's reason is not in the answer, except for a flow that the
  run's flow runs itself: from cell engine 21 that `503` may carry `reason`, one of the
  cell's fixed codes (such as `store_unreachable`, `store_not_checked_yet`, `not_in_store`
  or `no_valid_version`). Retry it like any other `503`. Use `reason` only to say or log
  why; it is left out when the cell gives none or one the gateway does not know, and new
  values may come. The `409` of a start never has it.
- **Lite limits.** 2 devices per seat and 2 requests/s (burst 20), whatever the seat's tier.
  There is no daily cap on run starts (`DAILY_RUN_STARTS = 0`); setting it above 0 restores
  a per-seat cap per UTC day.

- **Revoking.** A device can be registered on both engines. Revoke it with `/v1/devices/revoke`
  from any device of the seat: the router sends the revoke to both engines. Lite applies a
  revoke signed by a device it does not know: it checks the seat bearer and the proof's
  binding, because it cannot check the signature. It also keeps a tombstone for a revoked id
  it never saw, so a device revoked on the full Brain cannot enrol on Lite later.

## Endpoints

All are `POST` with a JSON body.

| Path | Body → answer |
|---|---|
| `/v1/devices/register` (or `/v1/lite/devices/register`) | `{device_id, public_key, label?}` → `201 {device_id, key_thumbprint, registered_at_ms}`. The proof must be signed by the key being registered. |
| `/v1/devices/revoke` | `{device_id}` → `{revoked}`. The router sends it to both engines. |
| `/v1/workflows/start` (or `/v1/lite/workflows/start`) | `{workflow_id, issue:{title, summary?, labels?, language?, assumptions?}, client_request_id?, protocol_version:"v2", run_context?, capabilities?}` → `{protocol_version, run_id, pack_version, workflow_version, run_token, directive, run_context?}`. Where the Desktop pool's `GET /v1/workflows/catalog` says `start_without_text: true`, the `title` or the whole `issue` may be left out too; read the list again after a `400`. |
| `/v1/workflows/next-step` | `{run_token, step_seq, stage_id, receipt}` → `{protocol_version, run_token, decision}` |
| `/v1/workflows/respond` | `{run_token, wait_id?, choice?, answer?, answered_by?: auto\|user, resume_state?: suspended\|interrupted, step_waits_for_person?, client_request_id?}` → `{protocol_version, run_token, decision}` |
| `/v1/workflows/events` | `{run_token, after_seq}` → `{protocol_version, run_id, workflow_version, events:[{seq, at_ms, kind, stage_id?, from_stage?, to_stage?, action_key?, action_outcome?, wait_id?, choice?, answered_by?, outcome?, reason_code?}], history_incomplete?: true}` |
| `/v1/workflows/active` | `{device_id?, thread_id?, project_id?}` → `{protocol_version, runs:[{run_id, workflow_id, workflow_version, stage_id, stage_label, waiting_for: human\|step\|children, step_waits_since_ms?, wait?, decision_unreadable?, decision_unreadable_reason?, children, round, run_context?, started_at_ms, updated_at_ms}], more}`. Full Brain only. |
| `/v1/workflows/cancel` | `{run_token}` → `{protocol_version, run_token, decision}` with `halt`, code `cancelled`. Full Brain only. |
| `/v1/workflows/open` | `{after?: {waiting_since_ms, run_id}}` → `{protocol_version, runs:[{run_id, workflow_id, workflow_version, flow_id?, stage_id, stage_label, waiting_for: human\|step\|children, waits_for_person, wait_kind?, reason_code?, action_key?, wait_id?, waiting_since_ms, started_at_ms, run_context?}], more, incomplete?: true}`. Full Brain only. |
| `/v1/workflows/open/cancel` | `{run_id}` → `{protocol_version, run_id, outcome: cancelled\|already_ended, ended?: complete\|not_delivered\|escalate\|halt, ended_code?, done_actions?, open_actions?}`. Full Brain only. |
| `/v1/workflows/continue` (Lite: `/v1/lite/workflows/continue`) | `{run_id}` → `{protocol_version, run_id, outcome: continued\|already_ended, next?: {protocol_version, run_token, decision}, ended?, ended_code?}` |
| `/v1/workflows/evaluate`, `/v1/orc/decide` | see `schemas/v1/` |

`decision` is `{kind, body}`, where `kind` is one of:

- `execute`: a `StepDirective`. Its `reads_stages` (engine 5, optional) lists earlier
  stages of the run, in order, whose output the client adds to this step's provider
  turns from its own run history. For each stage, it adds the latest completed attempt.
  Brain sends only the ids, never step output. A stage with no output, or truncated
  output, must be said so in the step's input. A step that changes anything stops
  instead with a `blocked` receipt, which escalates. Where the workflow's receipts
  allow notes, add the closed note `inputs.stage_missing` or `inputs.stage_truncated`.
  Triage, `repo-hygiene` and `git-commit-push` receipts take no such note.
  A client that honours the field declares the `reads_stages` capability at start (in
  `capabilities` or `x-tamma-client-capabilities`). Lite refuses, with `426`, to start
  a workflow that reads stages for a client without it. Elsa cells receive the
  capabilities and must do the same.
  A step may also say `read_only: true` (Elsa engine 17): the client refuses every action
  above a read in the model's turn; the calls counted by `after_calls` keep their own rules.
  It is only ever `true`, and left out otherwise. A client that keeps to it declares
  `read_only_steps` at start (in `capabilities` or `x-tamma-client-capabilities`); without it
  a start of a flow with such a step, or a child flow with one, gets
  `422 client_update_required`, and the catalog leaves the flow out.
  **Send `x-tamma-client-capabilities` on next-step and respond too** (the same
  comma-separated value as on start, e.g. `optional_max_turns, read_only_steps`; exact,
  lower-case names). The cell checks capabilities only at start, so the gateway checks
  continued runs, in two ways:
  - **Up front.** A run whose start declared `read_only_steps`, `pr_delivery`,
    `preview_teardown` or `local_flows` keeps them in its run token (children inherit them).
    A next-step, an answer or a resume for it without one of them in this request's header
    is refused before anything is looked up, stored or sent to the cell: the run stays where
    it is, and the same request, or a resume, from a client that declares them carries it on
    at any later time (a resume gives a fresh step token once the step's has run out). A run
    whose start declared none of them is moved on by any client, as before; so is every run
    started before this.
  - **On the step.** A step that needs a capability this request does not declare
    (`STEP_CAPABILITY_RULES`: `read_only: true` needs `read_only_steps`; a
    `merge_pull_request` or `forge.pr.checks.wait` call needs `pr_delivery`; a
    `preview.teardown` call needs `preview_teardown`; a `local_flow.run` call needs the
    capability of its `params.flow`, `local_flows` for `run.worktrees.prepare`, and one with
    another, a missing or a non-text `flow` is held back from every client; from engine 21,
    a `git_action` `git.branch.delete.local` needs `git_branch_delete_local`, a
    `forge_action` `forge.pr.comment` needs `forge_pr_comment` and `forge.pr.review.comment`
    `forge_pr_review_comment`, and a `forge_action` with any other `action` is held back
    from every client) is held back. The engine 21 call capabilities are checked on the
    step only: the run token has no room left to keep them.
    This covers runs that kept no capability (started before the up-front check). Here the
    cell has already applied the receipt or answer: the answer is kept, and the same
    request with the capability gets the same bytes only within the replay window
    (15 minutes). After it, such a run cannot be carried on (`409`).

  Both refusals are `422` with code `PROTOCOL.UPDATE_REQUIRED` (the code a start refusal
  has, which every Desktop reads) and their own message:
  `step_needs_client_update: this step needs a Tamma Desktop that declares <capability>;
  update Tamma Desktop`, or, for a `flow` no capability names, `step_needs_client_update:
  this step needs a newer Tamma Desktop; update Tamma Desktop`. A start refusal's message
  starts with `client_update_required:` instead. Match on the code and the
  `step_needs_client_update:` prefix. The body also names the capability lacking,
  `"missing_capability": "<capability>"`; it is left out (read it as `null`) when no capability
  names the step, and on every other error. These calls have no `capabilities` body field;
  only the header counts.
  `/v1/workflows/active` carries no step, so it lists every run as before.
- `complete`: a run summary. A `desktop-requirements` or `desktop-debug` run adds
  `stage_id`, `document?`, `assumed` and `next_workflow_id?`; `desktop-debug` also adds
  `fix` and `regression_test?`; `desktop-coding` adds `coding` (the coding result). A v2 `desktop-triage` run that names `desktop-debug` adds
  only `assumed` and `next_workflow_id`. Any run that assumed something (Elsa engine 20) adds
  `assumptions` (see [Assumptions](#assumptions-and-marked-answers-tamma-engine-20)).
- `escalate`.
- `halt`: `{code, message, reason_code?, open_actions?}`; `code` is `step_budget_exhausted`, `run_expired`,
  `policy_violation`, `wait_expired` or `cancelled`.
- `spawn_sub_workflows`.
- `await_human`, with body `{wait_id, step_seq, stage_id, kind: question|plan_decision|action_approval|escalation, reason_code?, question, options:[{id, label, orchestrator?: true, approves?: true, action_key?}], purpose?: approval|technical_stop|question, questions?:[{id?, text, options:[string]}], action_key?, assumptions?, expires_at_ms}`. `assumptions` (Elsa engine 20) sits on the wait, never inside a question object. An option with `orchestrator: true` (Elsa engine 15) may be picked automatically with `answered_by: auto`; one without it is the person's, and the cell refuses an `auto` answer to it with `400 approval_requires_user`. An option with `approves: true` (Tamma #892) approves what the wait asks about when it is picked; one without it is not an approval, whatever its id. A cell from before the field never sends it. A missing `approves` alone is no reason to refuse a later step: the run may go on after a refusal. An option's `action_key` is the action of Desktop's matrix that picking it stands for, such as `git.push` on "Approve push" and `git.merge.local` on "Skip push and merge locally"; it can differ from the wait's own `action_key`. `purpose` says what the wait is for, beside its `kind`. It never lowers what an option's key requires: a `technical_stop` can offer to accept something, and that option is judged by its own key; one that accepts something and has no key is the person's. Without either of the two, or with a value Desktop does not know, the person answers. An older cell and Lite send neither. Lite sends `approves` on `approve` of an action approval and of a `review_approval_unknown` wait, and on nothing else. Lite's waits never flag `orchestrator`. On Lite, an explicit `answered_by: auto` answer is judged by what it does: it may not approve, decline, fall back, end a run, or reset or go past a limit the run has spent. It may not pick `abort` on any wait, nor answer an action approval (`kind: action_approval`) either way (`approve` or `deny`), nor pick `use_fallback`, nor a review escalation's `approve` (`reason_code: review_approval_unknown`). Nor may it pick `retry` on a `retries_exhausted` wait (it resets the retry count) or a `loop_budget_exhausted` one (it lowers the loop count), `repair` on a `done_checks_failed` wait or `reverify` on a `change_unverified` one (each a round past `max_loops`). Lite refuses each with the same `400` (`{"code": "bad_request", "message": "bad request: approval_requires_user"}`), leaving the run at the wait. This is a safety floor for every Lite run and pack, whatever the engine. Nor may it send the run round past `max_loops` or try a stage again past `max_retries`. Lite reads the choice's route as it would take it, through a retry's `on_exhausted` fallback and a fan-out's `on_depth_limit`. Once the run has used the loops its flow allows, any choice whose route goes back to the same or an earlier stage is refused the same way, whatever its id. That covers a review escalation's `request_changes`, and a question's `answer`, `skip` or `needs-human` where the flow sends them back. A choice whose route tries the stage again (such as `request_changes` on a review whose `on_fail` is `retry`) adds to the stage's retry count, and once that count has reached `max_retries` it is refused too. Nor may `auto` end the run by a choice's route, as it may not `abort`: a route that halts, or an escalation that ends the run (on Lite an answer's escalation is always a new wait, which `auto` may give). Nor may it finish the work with known open findings: a route to `complete` from a `review_approval_unknown`, `done_checks_failed` or `change_unverified` wait. A route to `complete` from any other wait stays automatic. `auto` may pick any other option of any wait: `retry` and `resume` on a wait not raised because a limit is spent (such as `blocked`), and, within those budgets, a review escalation's `request_changes` and a question's `answer`, `skip` or `needs-human`. A refused answer changes nothing: no decision is recorded, no count moves, and the run stays at the wait. The same answers with `answered_by: user`, or with `answered_by` left out, are taken, as the cells take them. An automatic `retry` or `resume` at a `blocked`, `review_approval_unknown` or other escalation adds to the stage's retry count, as a failed attempt does, and gets an attempt only while the count is below the stage's `max_retries`. Otherwise Lite answers with the person's `retries_exhausted` wait instead of the attempt (on a deliver stage with a fallback it also offers `use_fallback`). The run waits there and does not end. The count can already be past `max_retries` when a stage with no non-terminal fallback has retried failed attempts, and then `auto` gets no attempt at all. A failure after `auto` spent the budget follows the stage's `on_exhausted`: its `goto` fallback if it has one, else the same wait. An automatic attempt counts like any other: the brief's attempt number goes up and `orc_decide` moves the model one tier up. A fan-out stage allows no retries, so an automatic `retry` there always goes to the person. The same answer from a person (`answered_by: user`, or left out) gives a fresh attempt and resets the count.

## Runs of `blocks.v1`

In this form a run stays on the client's computer; the server knows a run's flow and version,
the open block with its number, and a few plain values. It is switched off
(`TAMMA_BRAIN_BLOCKS_V1`) unless `blocks_v1` is in the gateway's capabilities. Full Brain,
Tamma Desktop only.

| Path | Body |
|---|---|
| `/v1/runs/start` | `{run_id, computer, flow, inputs}` |
| `/v1/runs/report` | `{run_id, computer, flow, version, block, number, result, state}` |
| `/v1/runs/where`, `/v1/runs/end` | `{run_id}` |
| `/v1/runs/copy` | `{flow}`; answers `409 not_built_yet` for now |

- Every field is needed, once, and no other is taken. The ids are UUIDs in small letters.
  `inputs` and `state` have as many members as the flow declares. Write a message plainly: no
  spaces, and no escapes, which nothing in it needs. Written so, the biggest `start` or
  `report` of a flow has at most 32,768 bytes: no other flow is published. A message of more
  than 256 KiB, or nested more than 64 deep, gets `400` with `invalid_state`.
- A refusal of the message is its status and `{"code": "…"}`, nothing else. What is refused for
  every call (`401`, `426`, `429`, `503`) has the usual error body.
- **`503`, `408` or no answer: send the same message again.** It isn't known whether it was
  done. A repeated message never moves a run twice.
- One gateway works on at most 40 of these messages at once, and on 8 of one person. One more
  waits up to 2 seconds and then gets `503` with `Retry-After`, before anything of it was read:
  send it again after that time. Of the 40, 30 are for people with the subscription and 10 for
  all others (4 of one person), and an answer that isn't read within 30 seconds breaks off, so
  read it at once.
- **`500` with `{}`:** the server can't read what it keeps of the run, and guesses nothing. If
  `where` says so again and again, the run can only be ended: `end` still works. A list (below)
  that can't be read gets the same; keep what you knew before.
- `end` answers `{run_id, ended}`, nothing else.
- Take a run as ended only from an answer with `ended`, and once a `start` was sent, go the
  old way only after `404 no_block_version`. No other refusal, no error and no missing entry of
  a list says so.
- `where`, `end` and the list of open runs (below) also answer after the subscription has ended;
  `start` and `report` then get `403` with `ENTITLEMENT.TAMMA_AI_REQUIRED`.
- `start` and `report` of a client below the minimum version get `426`, after the sign-in and
  before the message is read. Nothing else gets it: `where`, `end` and the list still answer.
  Keep the report and send it after the update.
- While it is switched off, `start` of a run that isn't there gets `503`, never
  `404 no_block_version`: the same start may still be on its way through another gateway. Send
  it again, or let the person end it, and don't begin the same work the old way meanwhile. Work
  for which no such `start` was sent begins the old way, since `blocks_v1` isn't in the
  capabilities. A run that is there still answers every message. The five paths exist then too,
  on purpose, so that nobody loses a run that is open.
- **The list of flows.** With `blocks_v1` in the request's `x-tamma-client-capabilities`,
  `/v1/workflows/catalog` has an entry of its own for every version in this form that isn't
  withdrawn, beside the entry the flow has today, so an `id` can be there more than once. Such
  an entry also has `flow`, `version`, `form_version` and `piece`, and no `workflow_version`.
  `available` is true only for the version that a start takes. For about 5 minutes after a
  flow gets its first version in this form that is false, and a new `start` of it gets `503`:
  send it again as always. `withdrawn_versions` lists every withdrawn version. A title of such
  an entry has at most 256 characters: a longer one is cut and ends with `…`, a control
  character in it is a space, and if nothing to read is left it is the flow's name. Without
  the name in the header the list is as before. With it, a list that can't say this is an
  error (`500` with `{}`, or `503`), never the list of before.
- **The open runs.** `/v1/workflows/active` with `blocks_v1` in the same header and
  `{"blocks_v1": true, "computer": "…"}`, both or neither, adds `blocks_v1_runs`:
  `{run_id, flow, version, block, on_this_computer}`, or `{run_id}` alone for one that can't be
  read whole. `more` stands for both lists. After the subscription has ended, and for a client
  below the minimum version, the request is answered too, but without `runs`: that says nothing
  about them. Never take it for an empty list. A server that can't say yet which of these runs
  are open answers `503`. Without the name in the header the two fields aren't looked at, and the
  answer is the one of today.

## Pause and resume (protocol v2)

1. A `next-step` answer of `await_human` pauses the run. Keep the returned `run_token`. Show
   `question` and `options`, or answer automatically within the user's automation level.
2. Answer with `respond {run_token, wait_id, choice, answered_by}`. The decision that comes
   back continues the run as `next-step` would. Send `answered_by: user` to approve or
   deny an action approval, to sign off a missing review, to fall back, to grant a round or
   attempt past a spent limit (`retry` on `retries_exhausted` or `loop_budget_exhausted`,
   `repair` on `done_checks_failed`, `reverify`), to send the run back once its loops are
   spent or try a stage again once its retries are, or to abort: Lite refuses an explicit `auto` one; see `await_human` above.
3. To resume a run the client suspended or lost, with no active wait, send
   `respond {run_token, resume_state}` while the run is still within its time limit.
   A resume carries no answer. On the cells (Full) it gives back the step the run is at,
   with the same step sequence, and takes nothing. It is safe to repeat, and it is never a replay: every
   resume, with or without a `client_request_id`, gives the current answer (for a parent,
   each child where it is now). If the run has ended, the resume gets its ending, as
   `next-step` answers one: `200` with the terminal `decision` (`halt` with `run_expired`,
   `wait_expired` or `cancelled`, a `complete`, an `escalate`, ...) and the run's
   `run_token` (its one proof). Any token of the run that is not at a wait gets it; a
   wait's token gets it too when the gateway has recorded the ending, or (from cell engine
   21) when the cell ended the run itself, such as a wait that ran out of time or a cancel
   whose answer you lost. While the wait is open, on an older cell with no ending on record,
   and while the cell cannot be asked, it is refused with the same `409` ("supply wait_id and
   choice"). On a cell that cannot read the run, or is too old for it, it gets
   `conflict: run_unreadable` or `conflict: needs_newer_cell`, as any other request does. The
   first `409` does not say the run is still going: a later resume asks again, and a
   late answer to the wait gets the ending too. A resume at a wait can still get a `503` with
   `retry_after_ms`, when the gateway's own store cannot answer: retry it. Every request
   that finds the run ended gets the same bytes; tell the person how it ended.
   A `409` with `code: "instance_finished"` and no token means the run has ended but no
   ending is on record here (on a cell before engine 21, for example a flow that ended on
   the cell's side, such as a `not_delivered` after its time ran out; from engine 21 the
   cell says so and the resume gets that ending). Do not retry it: read the run's `events` to
   see how it ended. If the run is still going at a later step (another device answered
   the step), it is `409` with no token: ask again with the newest token you hold, or
   read the run's `events`.
   A `next-step` receipt for a run that has ended gets the same ending, whatever the
   token's age on a full (cell) run. On a full run, an open step's token does not expire on
   age (`next-step`, `evaluate`, and `orc/decide` accept it past `expires_at_ms`;
   the last two answer `409` `stale_step` once the run has ended; and
   `respond {run_token, resume_state}` still renews it for clients that ask). On Lite, a
   token past its expiry gets `401`. Another receipt for a step that was already answered is
   still `409` within the replay window, as before.
   On Lite, a resume of a run that is not at a wait re-issues the step it is at, with a
   higher `step_seq` and a new token, and is cached like an answer (a repeat with the same
   token replays it). On Lite, a resume of a run stopped at a wait (the Desktop after a restart) gives back
   that same wait: the same `await_human` with the same `wait_id`, `step_seq`, question and
   options, and the token you sent. It takes no step, is never cached and records no event,
   so the person's answer with that token still continues the run. Once the wait is answered,
   a resume with its token is stale (`409`). The cells still answer such a resume with
   `409` ("supply wait_id and choice").
4. To follow a run, poll `events {run_token, after_seq}` with the highest `seq` seen.
   **Incomplete history (Tamma engine 20, #869).** When the cell cannot read a run's saved
   events, `events` answers `200` with `"history_incomplete": true`. Until the cell has
   replaced the unreadable list, `events` is empty: read the flag, not the empty list, and
   don't take it as "nothing happened yet". Once the cell has set the list aside and gone on
   in a new one, the new list starts with an event of kind `run.history_incomplete`, and its
   `seq` goes on from the last event that can still be seen. Show the person that earlier
   events are missing; the run itself goes on. The gateway passes the flag and the events on
   unchanged, on v2 and v1, with an empty list too. Without the flag (the usual case) the
   history is complete, and the answer is as before. A cell from before #869 (such as
   `sha-bb8d481`, after a rollback) answers such a read with an empty list and no flag, until
   the run's next event. It may look like an empty history; the run is not affected.
5. `start`, `next-step` and `respond` return a new `run_token`; always send the latest one.
   The exception is a resume at a wait on Lite (see 3), which returns the token you sent.
   `events` returns none, so keep the current token. Repeating one of those three calls,
   with a fresh proof and the same `client_request_id` or the same `next-step` receipt,
   replays the original answer and sets `x-tamma-idempotent-replay: true` (except a
   resume on the cells and a resume at a wait on Lite, see 3). A replayed answer to a wait is the answer as it was, child tokens
   included; keep any newer tokens you have. The same
   receipt for the same step, sent again within the replay window (15 min), is answered
   even if its token has expired since (`next-step` has no request id: the step and the
   receipt are the key); on Lite, any other call needs a live token (on full cell runs, an
   open step's token does not expire on age).

A wait lasts until its `expires_at_ms`, which is capped at the run's own time limit;
`expires_at_ms: 0` means the wait has no deadline (on next-step and on `/active` alike).

## Requirements runs (`desktop-requirements`, Tamma #626)

Full Brain only (Desktop pool).

- **Start** with `run_context: {device_id, thread_id, project_id?, request_id?, origin: chat|issue|connector}`.
  It is required for `desktop-requirements`, and it needs `protocol_version: "v2"`; a
  missing or malformed one, or one on a v1 start, is refused with `400`. Each field is 1–256 characters, and unknown fields are refused. Every answer of the
  run (`start`, `next-step`, `respond`, `cancel`, `events`) echoes it as `run_context`.
  Events may carry `origin`.
- **Receipts** of this workflow may carry
  `requirements: {verdict?: proceed|clarify|escalate, questions?:[{id?, text, options}], new_questions?, cause_unknown?, settled_by?: answers|left_to_tamma}`,
  with at most 8 questions. Other workflows are refused with `400` if they send it.
- **`settled_by`** (Tamma engine 25) says, on an `ask` receipt with no question that is new or
  still open, what settled the open points. It is optional, and send it only while the gateway
  lists `requirements_settled_by`. If the receipt has such a question, the question wins.
  - `answers`: the person's own recorded answers cover every open point. **The server cannot
    check this.** Send it only when each open point links to a recorded answer that covers it.
    If any link is doubtful, leave the field out. An answer Tamma gave is not one of these. The
    requirements are then written from the answers, and nothing is marked as assumed for it.
  - `left_to_tamma`: the person left the open points to Tamma. Also when they answered some and
    left the rest: mark only the ones they left as assumed in the document.
    While the gateway does not list `left_by_settings`, a client may also send it for points that
    Tamma settled itself because the person's settings allow it (level and dial both at 100). The
    document must then say "decided by Tamma because your settings allow it", and nothing may tell
    the person that they left the point to Tamma.
  - Left out, or any value the gateway does not know: nothing is settled. An unknown value is no
    error. The run does not write on it: `ask` comes once more, with a new `step_seq` and no wait
    between. Send the open point there as a question. If there is none again, the person gets a
    general question (`reason_code: questions_unsettled`).

  All of this is for a flow version without a limit on question rounds. Any other version, and a
  cell from before engine 25, ignores the field and goes on as before.
- **`requirements_settled_by`** is also a client capability. Declare it at start, in
  `capabilities` or `x-tamma-client-capabilities`, once the client does both of these: it sends
  `settled_by`, and it names the open point on that second `ask`. A `desktop-requirements`
  version without a limit on question rounds needs it. Without it, a start and the catalog take
  the newest version that does not need it, so an older client keeps what it has.
- **Questions.** An `await_human` may carry `questions`, which you answer with `respond`.
- **Finish.** `complete` names the stage it finished at (`stage_id`), the requirements
  document (`document`), whether Brain assumed answers (`assumed`), and the workflow to
  start next (`next_workflow_id`).
- **Recovering after a restart.** `POST /v1/workflows/active` lists the seat's unfinished
  root runs, newest first, up to 50. `more: true` says that the seat has more open runs than
  that: then never take a run that is missing for one that has ended. A gateway from before it sends no `more`, and can list a run
  twice: take that as `true` from 25 runs on. `/v1/workflows/open` has pages and lists them all. The filters only narrow the list, and another seat's
  runs are never listed. The list carries no tokens: continue a run with the `run_token`
  you kept for its `run_id`. A run waiting on its children shows `waiting_for: children`
  and lists in `children` the child runs the gateway can show (at a step or a wait), each
  under the `child_run_id` you got for it on the spawn answer, with its own stage and wait
  (a child's children nest the same way). Any stage that waits for children may carry
  `child_states` (`{child_run_id, state, target?}`), not only a `sub_flow` stage: that is
  the full list of the stage's children. A child in `child_states` but missing from
  `children` is not finished; to go on with it, re-ask the parent with
  `respond {resume_state}`. A run's `wait` is the
  wait next-step gave, with the same `expires_at_ms`: `0` means the wait has no deadline,
  on both. **The list has every open run, or there is no list.** When a cell cannot answer, a
  run is just moving on, or a run or child is in a form this gateway cannot read, the request
  fails with an error to retry (`502`, `503`): keep every run as it is and ask again later.
  Only a full list (50 runs) says `more: true`; a run missing from it may still be open, so
  ask with its `thread_id`. The list of one thread never says `more`.
- **A run the cell cannot read.** A run (or a child entry) in the list may say
  `decision_unreadable: true`: the cell has the run, but cannot read the step or question
  it is at. `waiting_for` still says `step` or `human`, and a `human` run then has no
  `wait`. `decision_unreadable_reason` is `not_decodable` (the cell does not know what is
  stored, for example after a rollback to an older version, or it is damaged),
  `not_readable` (any other failure), or left out. Show the run, never hide it: its
  workflow, stage and times are right. Say that its current step cannot be shown right now,
  and offer to check again later. Do not show an empty question
  or answer for the person, not even with an automatic answer. Keep the run's `run_token`,
  and never cancel or restart the run by yourself. The person can cancel it: offer that,
  since a cancel works on such a run as on any other.
  When the cell can read it again, the mark is gone, a `human` run has its `wait` back, and
  the run goes on with the token you kept.
  Both fields are left out for every other run. An unknown reason means the same as none.
  Treat a `human` run listed without a `wait` in the same way even without the mark.
- **`409` with `conflict: run_unreadable`** (`code: "conflict"`) on `next-step`, on `respond`,
  for an answer and for a resume, and on `orc/decide`: the same trouble, met on the run itself.
  Its `reason` is one of the two above, or left out; use it only to say or log why. The run did
  **not** end and keeps its token, and the receipt or answer was not taken. Keep it, and
  send the same request again later, when the person asks or once the run is listed without
  the mark. There is no `retry_after_ms`: don't retry in a loop. Show the run as above, and
  never start it again by yourself.
- **Two exact messages, and they are contract.** `conflict: run_unreadable` and
  `conflict: needs_newer_cell` (after a rollback of the cells), both `409` with
  `code: "conflict"`. Match the whole `message`: Tamma Desktop does from 0.1.72, and the gateway
  won't change either string. The run has **not** ended in either case, so keep its token and
  stop asking until the person asks again or the cells change. A `run_unreadable` run can be
  cancelled now; a `needs_newer_cell` run only once the cells are newer (its cancel gets the
  same `409`). A `resume_state` gets them too, also at an open wait.
- **A step that waits for the person.** The cell sees a card on the computer (a permission during
  a coding turn, or any other card inside a step) only as a step without news, and closes a run
  without news after 24 hours. So while such a card is open, say so:
  `respond {run_token, resume_state: "interrupted", step_waits_for_person: true}`, and the same
  with `false` when it is over. Only while the gateway lists `step_waits_for_person`; one
  that does not refuses the field.
  - It works at any step, of a root run or a child run (with the child's own token). The runs
    above it then wait too. Nothing else is sent: no text, and not what is asked.
  - While it waits, the run is never closed or deleted. When it is over, the 24 hours start again.
  - The answer is that of any resume: the same step, with a fresh token. Go on with the newest.
    On full (cell) runs, the step token stays valid past an hour without needing a resume first,
    though `respond {resume_state}` still renews it if desired.
  - Send them one after the other, and repeat only the newest: a late `true` that arrives after
    `false` marks the step again, until its receipt.
  - Both can be sent twice: the first `true` sets the time. The step's receipt ends the wait
    too, so a lost `false` does no harm. After a restart with the card still open, nothing has to be
    sent again. A report for a step that is over gets `409` and changes nothing.
  - A cell from before it (after a rollback) ignores the field and answers `200`. `active` tells:
    without `step_waits_since_ms` the wait is not kept, and the run ends after 24 hours.
  - `active` shows it as `step_waits_since_ms`, and `/v1/workflows/open` as `waits_for_person`
    without a `wait_kind`. It can be cancelled like any run.
  - With several cards in one step, send `true` at the first and `false` when none is open.
- **A run closed without news.** Its ending is `halt` with `run_expired` and
  `reason_code: "no_news"`: the cell heard nothing from the computer for 24 hours, and no person was
  asked. The work on the computer is untouched. The child runs closed with it have it too. A
  window or timer that ran out has no `reason_code`, and nor has this ending on a cell from
  before it.
- **Going on after a lost answer.** The computer stopped, or its file was lost, before it kept the
  answer to its last call. `POST /v1/workflows/continue {run_id}` says where the run stands, with a
  new token. The run does not move.
  - **The step in the answer may already have been done.** The gateway knows only that no receipt
    came. So before you do a push, a pull request or a merge again, look whether it is there
    already (the branch on the remote, an open pull request, a merged one). If it is, send the
    receipt for it instead of doing it twice. The same goes for a commit.
  - `continued`: `next` is what the lost answer was: a step, the open question, or the parts the
    run waits for. Use its `run_token`, and the child tokens in it, from now on. `step_seq`,
    `step_id`, `wait_id` and the questions are those from before.
  - `502` for an issue cycle that waits for its subtasks: cells before `7b9904a1` (Tamma #908)
    do not answer that one. Nothing moved and every token still counts. Its subtasks
    go on by their own run ids. Say that the run can't be picked up yet; asking again changes nothing until the cells move.
  - `already_ended`: the run is over, and there is no token. `ended` and `ended_code` are those of
    `/v1/workflows/open/cancel`.
  - **Every older token stops at once**, on every computer. A call with one gets `409`, `code: "conflict"`,
    `reason: "token_replaced"`: another computer, or this one before a restart, has the run now.
    Stop working on it, say so, and don't retry or call `continue` on your own. Only the person can
    take it back. A receipt or an answer that was on its way when the other computer went on can
    still have counted; its computer gets this `409` all the same.
    Once the run has ended, a `next-step` with an older token gets that ending instead.
  - `409` with `stale_step`, or "a different receipt was already submitted for this step", at your first call with
    the new token: a last call of the other computer got in just before. Call `continue` once more;
    the answer is the step after it.
  - `404`: no such run for this account. It is the same for another account's run, for one on the
    other engine, and for a run that has not moved since before the gateway had this call. If you
    still have a token, use that.
  - Parts: ask for the parent first. `next` has the parts that are at a step, with new tokens, and
    `child_states` for the others. One that waits for a person or for parts of its own, or whose
    last step was not recorded (`running`, without a token), goes on by its own `run_id`. Take
    `child_run_id` from there. The older tokens of every part stop with the parent's.
  - A part that ended is in the parent's `child_states` as `ended`, with its `outcome` and its
    `completion_proof`. Send both in the parent's receipt, as if you had them from the part's last
    answer. A part that is `ended` without a proof, or that is in neither list, is one whose end the
    Brain has no record of. The parent then cannot take it in and can only be cancelled.
  - Only at a start of the app or when the person asks. Twenty at once per account, then one every
    ten seconds (`429` with `retry_after_ms`). `503`: nothing was replaced, or the new answer was
    not kept; ask again after `retry_after_ms`. After a rollback of the cells the `503` can last, so
    try a few times and then tell the person.
  - On the full Brain only while the gateway lists `continue_run`. On Lite the path is
    `/v1/lite/workflows/continue`, and a Lite from before it answers `404`. A step's brief can lack
    what the receipt before it added, as after a resume.
  - A run on Lite at a step can go on for 47 hours after its last call. At a question it is kept until
    the answer, and so are the runs above it. A token older than 48 hours is refused there (`401`),
    also at a question: use this call to get a new one.
  - Each use is an event of the run (`run.continued`).
- **Every open run.** A run at a question is kept until the person answers or cancels it, also
  when the computer with its token is gone. So the person must be able to see and end each one.
  Use both calls only while the gateway lists `open_runs`; any registered computer of the seat
  may.
  - `POST /v1/workflows/open {}` lists the seat's unfinished root runs from all its computers,
    the longest waiting first, at most 100. `more: true` says there are others: send
    `after: {waiting_since_ms, run_id}` with the values of the last run you got. A run that
    moves on between two pages can come again, so keep one per `run_id`.
    Anything else in `after` is `400`.
    `waits_for_person` is also true when a run below it asks or a step waits for the person, and `waiting_since_ms` is when the
    oldest open question was asked (without a question: when the run last moved). There is no
    question text and no token. `wait_kind` (`question`, `plan_decision`, `action_approval` or
    `escalation`), `reason_code`, `action_key` and `wait_id` are those of that oldest question, each
    left out when there is none or the gateway does not know it. Match `wait_id` together with the
    `run_id`: it is the id the wait had when it was sent.
    With `waiting_for: children` the question belongs to a run below, and two of those can have the
    same id: then show every card that fits. Add names from your own data; `run_context` helps to find them.
    Show a run you have no name for too, with its workflow, stage and time. An empty `stage_id`
    means that the run is at nothing yet, or that the cell cannot read what it is at; it can
    still be cancelled.
  - A cell that cannot answer fails the whole list (`503` with `retry_after_ms`, or `502`).
    Never take a failed request for an empty list. After a rollback of the cells the `503` can
    last, so don't retry in a tight loop. `incomplete: true` (rare) says that a run was left
    out because the gateway cannot show it: don't write "nothing is waiting" then.
  - `POST /v1/workflows/open/cancel {run_id}` ends the run and every run below it. Ask the
    person first, and never call it on your own. `cancelled` (also after an earlier cancel) and
    `already_ended` both mean that the run is over. `404`: no such run of this seat. `409`
    `conflict: needs_newer_cell`: it cannot be cancelled now, so keep it in the list. `503`: try again.
  - **What a cancel finds.** With `already_ended`, `ended` says how: `complete` (it did what it was
    for), `not_delivered` (checked, but nothing was delivered), `escalate` (it stopped at a problem; `ended_code` is its
    `reason_code`) or `halt` (`ended_code` is `run_expired`, `wait_expired`, `step_budget_exhausted` or
    `policy_violation`). Both are left out when the cell cannot tell; show a code you don't know as "ended". `done_actions` (`["push", "merge_pull_request"]`) names what the
    run had reported as done, with either outcome. So a run whose merge just went through says so, also
    when the cancel still came before its last stage: "merged; the rest was stopped". Whether
    something was delivered is in `done_actions`, not in `ended`.
  - A run that ended is kept for about two days. After that a cancel gets `404`.
  - **An answer and a cancel at the same moment.** The cell takes them one after the other. A
    cancel that comes first: the answer gets `200` with the ending (`halt`, `cancelled`), and
    nothing it allowed is handed out. An answer that comes first: the run moves on and the cancel ends it at
    the step it is at now. If that step was handed out and has no receipt yet, `open_actions` names its
    actions (`["merge_pull_request"]`), here and in the run's ending. Don't say then that
    nothing happened: say that it may have been done, and look at GitHub. Every ending the cell
    makes can have it (`run_expired` too).
  - **The receipt of such a step** gets `200` with that ending. It is not recorded, so the
    computer that did the step tells the person from what it knows ("it was already merged"),
    not from the ending.
  - `stage_label` is a fixed English text or, for a flow of the store or of the person, the stage's id as its author
    wrote it. It never holds anything from the request. Show it as text, not as markup.
  - `run_context` is what the start sent, `device_id` included, for as long as the run exists. A run
    started without one has none: say "another computer" only when the id is there and differs.
  - The answer carries no proof. A computer that has the run's token gets the ending with its
    proof on its next request, so with the token use `/v1/workflows/cancel`.
- **Cancel** with `POST /v1/workflows/cancel {run_token}`, for a root run or a child run
  (send the child's own `child_run_token`, Tamma #633). The token is bound to the device
  that started the run, like every run route, and another seat's run answers `403` or
  `404`. A run ends once: every request that finds it ended gets the same answer, the same
  bytes and the same `run_token` (its one proof). The answer is `halt` with code
  `cancelled` when this call (or an earlier cancel) ended the run, so a repeat cancel with
  any token you kept is safe. A run the cell ended on its own (`halt` with `wait_expired`
  or `run_expired`, or a flow's `escalate` with one of those codes) answers that ending,
  whichever of the run's tokens you send; so does a late answer to its wait. A run that
  ended through a step's answer (`complete`, `escalate`, another `halt`) answers with that
  step's answer; until it is recorded, the cancel is `409` with
  `code: "instance_finished"` and no token. From cell engine 21 (Tamma #856) the cell
  says when it ended a run itself (a cancel of the run or its parent, a wait or step that
  ran out of time, its deadline), whatever the ending: a routed flow's `not_delivered`,
  `undo_failed` or a timed-out wait routed to another ending then answers like a
  `wait_expired`, with that ending and its `run_token`. The first answer that finds such
  an ending records it; it is never replaced, so every later request gets the same bytes.
  A late answer to a wait of a run that was cancelled gets `200` with that cancel's
  `halt` (`cancelled`), the same bytes as the cancel. On an older cell such a routed
  ending gives the same `409` as above, and nothing is on its way, so repeating the
  cancel keeps answering `409`. The two look the same, so do not retry the cancel
  for long: keep the answer that ended it if you have one, else read the run's `events`
  to see how it ended. A run that ended at a wait also gets its ending, with a
  `run_token`, as the answer to that wait (send it with the wait's token), and from then
  on the cancel answers that ending too. A
  `503` with `retry_after_ms` means the gateway cannot tell yet; retry. A token that is itself terminal answers
  `409` with `code: "instance_finished"`; treat that as done too. A cancel that answers
  `409` with `code: "conflict"` and the message `conflict: needs_newer_cell` did **not**
  end the run: after a rollback, the cells are too old for it. The run stays open and
  keeps its token; cancel it again once the cells are newer, and don't retry in a loop. Any
  other `409` than `instance_finished` did not end the run either. A cancelled child
  ends `halted`: send its returned `run_token` as the child's `completion_proof` (outcome
  `halted`) at the parent's fan-in, and the parent escalates `child_not_completed`
  instead of waiting. Cancelling a parent also halts its unfinished children. A cancel
  still works after a step's token has expired, for the run's whole time limit.
  `not_a_root` is no longer returned.

## Debug runs (`desktop-debug`, Tamma #627)

Full Brain only (Desktop pool). Start them like a requirements run: `protocol_version: "v2"`
and a `run_context` are required, and the gateway refuses a start without them with `400`.
Start one when a requirements or triage run completes with
`next_workflow_id: "desktop-debug"` (its receipts reported `cause_unknown: true`), with the
same `run_context`.

- **Receipts** may carry a `debug` object (the shape is in Tamma's
  `docs/architecture/brain-cell-bridge.md`). The gateway passes it to the cell as sent and
  checks only that the run is `desktop-debug`, that it is at most 32 KiB, and that
  `instrumentation_added` comes only from the `instrument` and `experiment` stages. The cell
  refuses unknown values with `400`. `tests_passed`, `lint_passed` and `review_approved` are kept.
- **Waits** may have the reasons `not_reproduced` and `no_root_cause`, with the choices
  `more_info` and `no_repro`. Answer them with `respond` as usual. Answers to requirements,
  triage and debug waits stay on the computer: the gateway forwards the `choice` and drops
  any `answer` text.
- **Finish.** `complete` carries the root-cause document (`document`), the patch (`fix`) and
  the reproduction's test report (`regression_test`). `regression_test` is absent when the
  user went on without a reproduction.

## Coding runs (`desktop-coding`, Tamma #628)

One task, one tested change: `design → red → green (→ red_review) → refactor → verify →
self_review → complete`. It runs as a child of `desktop-issue-cycle` for each code task (role
`planner`), or as a root on the Desktop pool. A root needs `protocol_version: "v2"` and a
`run_context`; the gateway refuses a start without them with `400`.

- **Receipts** carry a `coding` object: `checks:[{id, status: done|n/a|failed, evidence}]`,
  `tests_written`, `tests_failed`, `fail_reason`, `red_tests_sha256`, `red_change_reason`
  (the stages and rules are in Tamma's `docs/architecture/brain-cell-bridge.md`). The gateway
  passes it to the cell as sent and checks only that the run is `desktop-coding` and that it
  is at most 128 KiB. The cell refuses bad values with `400`. Take the counts and the hash from
  the test process and the files on disk, not from the model's text. The usual receipt limits
  still apply at the gateway: at most 16 documents, `sha256` as 64 **lowercase** hex
  characters, document summaries and `notes` up to 2,000 characters. Lowercase digests and
  trim optional text before sending.
- **Escalations** may have the reasons `needs_debug`, `action_needs_approval` and
  `action_denied`.
- **Stuck on green.** When green fails 3 times, a v2 root pauses with `await_human` (kind
  `escalation`, reason `needs_debug`). Answer `retry` with the root cause as `answer` (it is
  forwarded to the cell), or `abort`. The gateway takes answers up to 4,000 characters, but
  the cell keeps only the first 2,000, so send a concise root cause. You can start a `desktop-debug` run for the failing task
  to find the root cause. A child or v1 run escalates with `needs_debug` instead.
- **Finish.** `complete` carries `coding`: `tests_written`, `red_tests_failed`,
  `red_rewrites`, `red_tests_changed`, `debug_rounds`, each checklist item's final
  `{stage_id, id, status}` and the document hashes. Evidence travels to the cell in receipts
  but never comes back: the gateway drops any `evidence` from the result.

## Assumptions and marked answers (Tamma engine 20)

**`assumptions`** (Tamma #862) is what Tamma chose where nobody stated a preference. It is
never one of the person's answers. The Full gateway passes it on unchanged, in both
directions, at these places only:

| Where | Direction | Meaning |
|---|---|---|
| `start` → `issue.assumptions` | client → cell | What was assumed before this run (from an earlier run's `complete`). |
| `next-step` → `receipt.assumptions` | client → cell | What this step assumed. |
| `await_human` body → `assumptions` | cell → client | At the level of the wait, beside `question` and `questions`. **Never inside a question object**, which stays `id`, `text`, `options`. Also on its replay and on the wait of `/v1/workflows/active`. |
| `complete` body → `assumptions` | cell → client | The run's list, to hand to the next workflow's `issue`. |

`evaluate`'s `issue` and `receipt` carry it to the cell the same way. Each item is
`{description, about, chose, keeps_existing, why, ask_id?, changes?}`.

**From the client, any shape.** The gateway passes the client's field to the cell as raw JSON,
as sent, and never refuses a request over it: the cell's reader normalises it and never
refuses either. The reader keeps 16 items, preferring those that change behaviour, and cuts
`about` to 120 characters and the other texts to 300 with `…`. It reads a string item as a
description, drops a field of the wrong type, and takes a non-list as none. The gateway
checks only the size: serialized, the field may be at most 96 KiB. The cell's caps are in
characters and this one is in bytes, so a full list at the cell's caps fits in any script
(16 × (120 + 5 × 300) characters, at most about 78 KB with its keys when every character
takes three bytes, as CJK does). A longer list first loses any item too large to fit even
alone with the closing item, then the items whose `keeps_existing` is exactly `true`, last
first, then the others, last first. It then ends with one more item, `{"about": "assumptions
left out", "description": "<N> more assumptions were left out because the list was too
long.", "keeps_existing": false}` (for one: "1 more assumption was left out…"), so the person
is asked. N counts every item left out. The whole list, with that item, fits the cap. A
non-list over the cap is dropped (the cell takes a non-list as none). The gateway logs only
the counts and sizes, never the text. The rules for the whole request body still apply to
the field as to any other: a key named twice in one object (`duplicate_key`), nesting deeper
than 64 (`nesting_too_deep`) or a number out of range (`invalid_json`) makes the request a
`400`.

**From the cell, typed and bounded.** On a wait, `/v1/workflows/active` and a `complete` body
the gateway reads each item typed. The cell always sends `description` and `keeps_existing`,
and every key is optional for the gateway. Keys the gateway does not know pass on unchanged.
The cell's limits apply: at most 16 items; `about` at most 120 characters; and
`description`, `chose`, `why`, `ask_id` and `changes` at most 300 each. A cell list over
them, or with a known key of the wrong type, is the cell's fault (`502`). A correct cell never
sends one. Unknown keys never are: past 8 keys or 2 KiB together the surplus is dropped,
last first in key order (sorted by name), so a newer cell does not break an older gateway.

"Unchanged" means unchanged by value: the order of an object's keys is not kept. The text is
work content: the gateway never logs it, and it is not kept in the run token. Without the
field every body is byte for byte as before. Lite reads the field and drops it.

**Who said it.** Every answer and requested change keeps its author (the person, or the
Orchestrator). The cell reads the author from `respond`'s `answered_by`, which the gateway
forwards exactly as sent and never fills in. Send it on every answer.

**`marked_answers`** (Tamma #861) is a client capability: the client lets its own automation,
or the Orchestrator, pick only an option the wait marks `orchestrator: true`. `abort` is the
person's, marked or not, and a deadline never widens who may answer. The cell enforces the
rule from engine 20 (Tam-ma/tamma#867); an older cell gets it forwarded and ignores it. Declare it at start, in `capabilities` or `x-tamma-client-capabilities`; the gateway
forwards it to the cell on the start and on the catalog. The cell reads it only at start, so
the gateway does not keep it in the run token, and next-step and respond need not repeat it
(sending it there does no harm).

**Engine 21 calls** (Tamma #871). A `git_action` may carry `params`, as a `tracker_action`'s
(`git.branch.delete.local`: `items`, one branch each), and `forge_action {action, params}` is
a new call type, for `forge.pr.comment` and `forge.pr.review.comment`. Each call needs its own
capability, declared at start (`git_branch_delete_local`, `forge_pr_comment`,
`forge_pr_review_comment`): the cell refuses a flow with it for a client without it
(`422 client_update_required`) and its catalog leaves it out, and the gateway holds the step
back as above. The same keys as a `tracker_action` (a flow from before engine 21) are as they
were.

**`red_tests_edited`** (Tamma #876) is a client capability: the person can answer the
`desktop-coding` question `red_tests_edited` in the client (`restore_red_tests`,
`approve_red_edit`, `abort`), also about a change to the red tests that nobody explained. A
client without it is asked `retries_exhausted` or `blocked` (`retry`, `abort`) there
instead, and `retry` puts the red tests back. Declare it at start; the gateway forwards it as
sent, never adds it, and does not keep it in the run token. The wait is the person's alone:
the gateway answers anything but `answered_by: user` (a missing `answered_by` too) with `400
approval_requires_user`, whichever cell the run is on, and the run stays at the wait. The question after `coding.red_change_repeat` (a
`red_review` receipt, only with `review_approved: false`) needs no capability.

**`settle_choices`** is a client capability for `desktop-coding` and `desktop-debug`: at the waits
`review_settle_person`, `stuck` and `round_cap_reached` the person can give every option the wait
lists, whatever their number and order, sent with `answered_by: user`. Declare it only if all of
that is true, on the starts of these flows and of the flows that start them. The gateway passes it
to the cell; a cell that does not know it ignores it.

**`approval_changes`** (Tamma engine 26), "Change something first", is a client capability: at the
approval of a commit, a push, a pull request or a merge the person can ask for a change before
they decide. It holds for the built-in flows `desktop-issue-cycle`, `desktop-subtask`,
`desktop-coding` and `desktop-debug`, also when a catalog flow starts one of them. Declare it on
**every** start, next-step, respond and continue of the run (the header, or on a start
`capabilities`). A run started with it goes on only with a client that declares it: any other gets
`422 PROTOCOL.UPDATE_REQUIRED`, nothing is taken, and the newer client goes on where the run was.
Only a cancel needs nothing. A run started without it is as before. A client that declares it:

- gets the option `request_changes`, "Change something first", at these waits (`kind:
  action_approval`), beside `approve` and the ones that decline. At the question about a denied
  commit (`reason_code: action_denied`) it stands in the place of `retry`. It has no `action_key` and
  no `orchestrator`: only the person picks it, and an answer without `answered_by: user` is `400
  approval_requires_user`. **What the person wrote stays on the computer**: keep it by `wait_id`.
  Text sent as `answer` is dropped;
- gets a step with `rework: {"reason": "changes_requested", "wait_id": "wait-push-7"}` next: do the
  work again, with what the person wrote at that wait. The brief says so too, without the words.
  `rework` is there on that step alone and the same when the step is handed out again, so
  "work again" is told from "the same step once more". Treat a reason you don't know the same;
- may say `changed: false` on that step's receipt when it changed nothing (send it only when
  `x-tamma-gateway-capabilities` lists `approval_changes`). The run then goes straight back to the
  approval, whose question says that the work came back without a change. Show with it what the
  step tried and why nothing changed. The brief asks the step for that. Keep it on the computer and
  leave it out of the receipt's `notes`: it repeats what the person wrote. Left out, the run goes on
  as after any change;
- gets the approval again for the new version, with a new `wait_id` and a higher `step_seq`, after
  the checks and the review. An "approve" from before does not count for it. The change uses up no
  attempt and no review round, all counts start over, and there is no limit. When the pull
  request was already open, `open_pull_request` comes again: update that one;
- gets the approvals of a subtask's own commit, push, pull request and merge on the **subtask's**
  token, while the parent waits. Neither expires. "Stop this work" at a denied commit there ends the
  whole issue (`cancelled`), and the parent does not ask again.

**`refusal_dispute`** (Tamma #875, #877, engine 22) is a client capability: the client can
dispute a result of `desktop-coding` the cell refused. It works only on a version of the flow
with `refusalRoutes`; on any other nothing changes. Declare it on **every** start, next-step
and respond of the run, in the header or, on a start, in `capabilities`. Unlike the
capabilities above, the gateway tells the cell on each of them what that request declares,
and a request without it **switches the run's disputes off for good**: an open dispute ends,
the refusal stands, and the answer to that request is the stage's next step. This also holds
for a resume (`resume_state`). A client that declares it:

- gets `refusal` on a step that follows a refused result: `refusal_id`, `code`, `stage`,
  `step_seq`, `subject_sha256`, `measured_seq` and `dispute_allowed`;
- may put on a receipt `refusal` (one of its own), `dispute` and `verification` (ids, codes,
  counts and hashes; the claim's text stays on the computer), and
  `coding.measured_seq`, the number of the test run the result is from;
- gets a step at `verify_refusal` with the one call `verify_refusal {refusal_id, dispute_id,
  evidence_sha256}`, which no model answers: measure again and send `verification` with
  `status: succeeded`;
- gets the wait `refusal_disputed`, on a child run too (its owner answers it there). Its
  options always say `orchestrator: true` where an automatic answer is allowed, with or
  without `marked_answers`. `abort`, and any option without the mark, take only
  `answered_by: user`: `400 approval_requires_user` from the cell for anyone else, also when
  `answered_by` is missing. An option the wait does not offer is `400 outcome_not_allowed`;
- gets `measured_failure` on the wait `needs_debug`, and can start `desktop-debug` with the
  same object as `measured_failure`.

Without it, `/v1/workflows/active` leaves these fields out, and a step or wait that needs it
is held back (`422 PROTOCOL.UPDATE_REQUIRED`), as with the other calls.

**`refusal_flows`** (Tamma #878, engine 22), declared the same way and beside
`refusal_dispute`: the client can run the two flows a settled dispute may start. The answer
`tool_missing` or `requirement_unclear` is then answered with `spawn_sub_workflows` at the
stage `refusal_flow`, with one child, `tool-availability` (`needed_for`, `missing_code`,
`from_run_id`) or `requirement-question` (`question_code`, `from_run_id`). The inputs are
codes: the client adds the tool, the question and the reason from its own store. Run the
child like any other and report it at `refusal_flow` with its `completion_proof`. Without the
capability those two outcomes are the person's, and no flow starts. A next-step or respond
for the coding run that stops declaring it cancels a flow that is running, and the refusal
stands: a resume (`resume_state`) answers with the coding run's next step. The list of active
runs ends nothing. A request for the flow's own run does not cancel it, whatever it declares;
the flow runs on.

**Which tool is missing** (Tamma #889, engine 23, issue #135). A fact `command_not_found` or
`check_unavailable` may say `tool_sha256`: 64 lowercase hex digits, the same for the same tool.
Send it whenever you know the tool and the gateway lists `refusal_tool_hash` ("What this
gateway takes" above). You declare no capability for it, and older cells ignore it. A
malformed one counts as left out, and the receipt is taken. When an agent has said that the
tool can be used and it is missing again in the same run, the cell does not start
`tool-availability` again: it asks `refusal_disputed`, and only the person can answer.

`tool-availability` may ask the person whether to install the tool. That option is the
person's alone (`400 approval_requires_user` for anyone else). The flow then ends with
`install_requested`, and the coding run goes back to its stage with a brief that says so:
install the tool as a normal action, under the run's action levels.

The cell's `400`s pass on unchanged: `outcome_not_allowed`, `approval_requires_user`,
`unexpected_dispute` (`refusal`, `dispute` or `verification` on another workflow),
`unexpected_measured_failure` (on another workflow's start) and `no_measured_failure` (one in
which nothing failed).

## What was left open on purpose (Tamma #889)

A catalog flow may offer a choice that goes on, or finishes, while something found is still
open. Only the person can pick it: it has no `orchestrator` mark, and any other answer is `400
approval_requires_user`. The answer that ends such a run has, beside `decision`:

```json
"accepted_open_findings": ["check", "confirm"]
```

These are the stages where the person did that, each once, in order. It is there whatever the
ending, a cancel's included, and on every later answer about the run. Left out, nothing was
left open this way; it is never `null` or empty. Show it in the run's report. A child run has
its own list, on its own ending. It comes from engine 23 cells only, and can appear on any
protocol version, `v1` too.

## Acceptance and review issues (Tamma #732, #737, #739)

The gateway passes these fields between Desktop and the cell unchanged. All are optional,
so a client that sends none of them works as before.

- **Start** may carry `capabilities`, a list of strings (at most 64, each at most 32
  characters). `acceptance` means the client runs the `accept` stage itself.
- **Only known capabilities reach the cell.** The Full gateway forwards, on a start and on
  the catalog, only the capabilities it knows (`KNOWN_CAPABILITIES` in
  `crates/tamma-brain-protocol/src/v1.rs`: the header ones below, engine 20's
  `marked_answers` and engine 21's `git_branch_delete_local`, `forge_pr_comment`,
  `forge_pr_review_comment` and `red_tests_edited`, and engine 22's `refusal_dispute` and
  `refusal_flows`, engine 25's `requirements_settled_by`, engine 26's `approval_changes` and `settle_choices` (header or body), `acceptance`,
  `file_issue` and `full_v3`), spelled exactly so, in the client's order, once each. Any other, from the
  body or the header, is left out, and the client is treated as if it had not declared it.
  A capability says the client keeps to fields the gateway must pass on; a gateway that does
  not know it may drop them.
- **Desktop's full capability set** (15 of the 64): `optional_max_turns`, `reads_stages`,
  `for_each`, `calls_and_fill`, `seats`, `for_each_flows`, `stage_prompts`, `data_calls`,
  `release_publish`, `read_only_steps`, `pr_delivery`, `preview_teardown` and `local_flows`, which it may also send in
  `x-tamma-client-capabilities`, and the body-only
  `acceptance` and `file_issue`. Keep this list and the test
  `desktops_full_capability_set_fits_max_capabilities`
  (`crates/tamma-brain-protocol/tests/capabilities.rs`) in step when Desktop adds one.
- **`optional_max_turns` is required** (Tamma Desktop 0.1.67 and later), in `capabilities`
  or the `x-tamma-client-capabilities` header: the client reads a provider turn with no
  `max_turns`. Turn limits come only from the flow. Without it, start gets
  `426 PROTOCOL.UPDATE_REQUIRED`, and so do next-step and respond on a run an older client
  started; that run can still be read and cancelled.
- **Receipts** may carry `acceptance: {criteria, met, unmet, untested}` (the `accept`
  stage's counts) and `review_issues: [{id, severity, category}]` (the issues a review left
  open). The gateway refuses a receipt with more than 32 review issues, or a field longer
  than 32 UTF-16 code units, with `400` before it reaches the cell, as the cell would.
- **Events:** `run.finished` of a Desktop issue cycle may carry `acceptance`: `judged`,
  `accepted_by_person` or `not_judged`.
