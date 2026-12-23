# Lite flows: schema, catalog and checks

Lite's flows are the playbooks (`workflows`) in the packs of Tam-ma/flows
(`lite/`). Its CI publishes them to the flow store, which Lite reads. There are
none in this repository: its tests use a made-up pack
(`crates/tamma-brain-core/tests/sample-packs`). The gateway compiles packs at load;
Tamma Desktop executes the calls each stage asks for. This page is the contract
for tools that edit and test them, such as the flow editor (Tam-ma/flow-editor).

## Generated files

| File | What it is |
|---|---|
| `schemas/flows/v1/lite-pack.schema.json` | JSON Schema (draft-07) of a pack file, generated from the Rust types the compiler reads. |
| `schemas/flows/v1/lite-catalog.json` | What a playbook can use, as data (below). |

Regenerate both with `cargo run -p tamma-brain-flows -- export`. CI fails when
either is stale (`export --check`, and a unit test).

## The catalog

| Key | Contents |
|---|---|
| `engine` | `baseline`, `current` and `features`: the engine version (a whole number) that introduced each stage kind, route target, call, delivery action, template variable and authoring field, and each route a stage kind newly follows (`route:<kind>.<field>`). |
| `stage_kinds[]` | `id`, `title`, `description`, `min_protocol`, and `outcomes[]`: each outcome the engine can classify a step as, with the stage field it routes through (`route`) or the code decision (`fixed`: `escalate`, `await_human`, `repair`). |
| `targets[]` | Route targets: `goto`, `complete`, `retry`, `escalate`, `halt`. |
| `actions[]` | The calls the client executes (`provider_turn`, `verify_gate`, `git_action`, `mcp_tool`), with `mutating`, typed `inputs` (JSON Schema) and `roles`. |
| `delivery_actions[]` | Deliver-stage action keys and whether `done` counts as delivery. |
| `roles[]`, `tiers`, `document_kinds[]` | Value sets, with each role's default tools and canonical document. |
| `template_vars[]` | The `{{ var }}` names a stage template may use. |
| `limits[]` | What each `limits` field does at run time (`enforced`, `effect`). Only `step_ttl_ms` and `max_loops` change a run; the rest are checked at load (runs work until done). |
| `run_outcomes`, `halt_codes`, `engine_halt_codes`, `event_kinds` | How runs end (the pack engine itself halts only with `policy_violation` or `cancelled`) and what events they record. |
| `floors[]` | Code bounds the compiler enforces (`min`, `max`, `min_items`, `max_items`, `min_chars`, `max_chars`; `zero: "unbounded"` where `0` means no bound). |

The compiler and the catalog read the same constants and tables
(`tamma_brain_core::catalog`). Tests fail when:

- the schema allows a value the catalog does not list;
- the engine can classify a step into an outcome its stage kind does not list;
- a routed outcome does not reach the stage field the serialized catalog names
  (driven through the real engine), or a fixed one goes elsewhere;
- the compiler accepts or refuses a value differently from the exported floor;
- an authoring field, including each call's inputs, has no engine version.

## Checking packs

Name pack files, or a folder of them such as `lite/` in Tam-ma/flows. The folder
holds `<pack id>/<version>.json`:

```sh
tamma-brain-flows validate [--json] a.json b.json
tamma-brain-flows validate --packs <flows>/lite [--json]
tamma-brain-flows versions --packs <flows>/lite --base origin/main [--json]
tamma-brain-flows rollback --packs <flows>/lite --pack <id> --to <version> --note <text> [--write]
```

They need no tamma-brain checkout: the schema, the engine's features and the
gateway releases are built into the program. `--base` is a revision of the
repository the folder is in. `validate` adds the code `path` for a file that is
not where its id and version say; the other two fail on one. Files next to the pack
folders are ignored, except that a `.json` file there is an error. So is a link, or anything in a pack folder that is not a
`.json` file (except what Finder and Explorer leave there, such as
`.DS_Store`). `versions` fails when the base has no packs in that folder,
since a renamed folder would lose its history; add `--first` for the first ones.

Each issue has a `code` (`parse`, `schema`, `compile` or `path`), a JSON `pointer`
where known, and a `message`.

## Versions

Every playbook (workflow) is versioned `id@major.minor.patch`, and so is the
pack that carries it (`reference@1.1.1`). The rules are the same for
Desktop, Lite and Brain flows.

- **Bump by contract.** Patch for a fix, minor for a compatible addition,
  major for a contract change. The check derives the smallest bump a diff
  needs:
  - major: a stage removed, a stage's kind or role changed, the entry stage
    changed, `min_protocol` raised, `child_only` set, a way the run could
    end removed, a child playbook no longer spawned, a stricter receipt
    rule (a new required document, `tests_pass` or `lint_pass`), an
    accepted alternative document dropped;
  - minor: a stage added, a stage calling a new action, `min_protocol`
    lowered, `child_only` cleared, a new way to end, a new child spawned, a
    looser receipt rule;
  - patch: any other change to behaviour or wording.

  "Ways to end" follow the engine's routing: `on_exhausted` never ends a
  run. A workflow is compared with its newest earlier version anywhere in
  the pack's history, so one dropped and brought back continues its version
  line. A changed workflow carries a new `changelog` note. A pack with no
  change gets no new version.
- **Published versions are immutable.** Each pack version lives in its own
  file (`<pack id>/<version>.json`) and is never edited or removed, so runs
  pinned to an older version finish on it.
  Versions are SemVer (`major.minor.patch[-pre]`), checked by the compiler.
- **Runs pin their version.** The run token pins `pack_id@version` and the
  workflow version; a run finishes on the version it started on.
- **Calls pin a range.** In a new pack version every `spawn` names `version: "^1.2"` (also `~1.2`,
  `=1.2.3`, `1.2.3`). The compiler checks the syntax and that the child in
  the pack satisfies the range.
- **A rollback is a new version.** Activating or publishing as active a
  version older than one already published is refused by the registry
  (evicted retired versions included). In the store Lite reads, the newest
  version is always the active one and none is ever dropped (see
  `LITE-CLOUDFLARE.md`). Publish the old content again under a new version instead:

  ```sh
  tamma-brain-flows rollback --packs <flows>/lite --pack reference --to 1.1.0 \
      --note "Roll back the turn-budget change" [--write]
  ```

  It moves each changed workflow from its newest version in the pack's
  history by the bump the rollback needs, pins every spawn to a range its
  child's new version satisfies, takes the smallest pack bump the check
  accepts, and refuses output that breaks a rule.
- **Events carry the flow.** Run events include `flow_id`, `flow_version`
  and `pack_version` (engine 2). A child's `run.started` carries the
  child's own flow.

`versions` checks these rules, and the CI of Tam-ma/flows runs it. Finding codes: `removed`, `mutated`, `duplicate`,
`workflow-version-reused`, `not-semver`, `compile`, `older-than-published`,
`range-missing`, `changelog-missing`, `needless-bump`, `bump-too-small`.

## Gateway requirements and releases

A playbook version declares the oldest engine and gateway that can run it:

```json
"requires": {"engine": ">=3", "gateway": ">=0.2.0"}
```

`versions --base` works out the minimum from the features the playbook uses
(`engine.features` in the catalog) and the release manifests, and fails with
`requires-missing` or `requires-too-low`. A higher value is allowed, but the
gateway must be one that has the declared engine. The manifests built into the
program count. Versions published before the field keep their content. `rollback`
fills the field in.

`deploy/lite/releases/<gateway version>.json` says which engine a gateway version
has. Up to 0.2.0 it also lists the packs that were built in; there are none since.
A manifest on `main` is released and never changes (`release-mutated`,
`release-removed`): a new engine comes with a new workspace version. A change can only add
this build's manifest, newer than every released one (`release-unexpected`).

```sh
cargo run -p tamma-brain-flows -- release [--check [--base origin/main]]
cargo run -p tamma-brain-flows -- storage --base origin/main
```

A gateway reads `requires` before anything else in a pack, so a pack from a newer
gateway is refused as `WORKFLOW.NEEDS_GATEWAY` ("needs gateway ≥ X"), not as
invalid. See `docs/LITE-CLOUDFLARE.md` for what Lite does with such a version.

Storage changes only add, so a rolled-back gateway can read what a newer one
wrote: `storage --base` compares `schemas/storage/v1/lite-sqlite.json` with the
base. The base's statements stay first, unchanged and in order. New ones create
tables or (non-unique) indexes under new names, or `INSERT OR IGNORE` into a table
that is itself new. `scripts/check-storage-upgrade.py` then runs the upgrade and a
rollback on a real SQLite and checks that existing rows are unchanged.

## Turning a workflow off in Lite

A pack's entry in Lite's signed index may carry
`"workflows": {"<workflow_id>": {"enabled": false}}`. Lite then refuses new runs of that
workflow where they would pin that pack (`409 WORKFLOW.NOT_AVAILABLE`, "This workflow is
not available right now."), and its catalog lists it as unavailable. So does every workflow
whose spawn tree reaches it: a start of a workflow that spawns, at any depth through its
fan-out stages' `spawn` entries, a workflow turned off in the pack the start would pin is
refused in the same words, before the run starts or counts, and the catalog lists it as
unavailable too. Children run from their parent's pack, so only that pack's flags count.
Lite offers no workflow at the end of a run, so nothing else counts. Each such workflow a
client could start (on, and not child-only) is logged by id only (the pack, the workflow and
the off one it spawns), once per seat object each time that list changes: each seat has its
own pack cache, so every seat object logs it once. Missing means enabled; anything but a
JSON boolean refuses the index. Runs already going carry on, and still spawn the child that is off (`docs/LITE-CLOUDFLARE.md`).
Tamma's cells are to do the same (Tam-ma/tamma#864).

A `holds.json` beside the index, from the holds list this flag replaced, is ignored:
Lite never reads it, and nothing relays it.

## Reading earlier steps

A stage can list earlier stages of the same workflow whose output it needs:

```json
{"stage_id": "do", "reads_stages": ["understand", "plan", "approve"], ...}
```

The client adds, for each, the output of that stage's latest completed attempt in
this run, from its own run history. Brain only passes the ids on the step's
directive and never sees the output. Rules:
- at most 8, no duplicates, not the stage itself;
- every id is a stage of the same workflow that can run before this one on some
  path (a loop back counts);
- not on a fan-out stage, which runs no turn of its own. A child run reads its
  own run only.

The field is engine 5 (`field:StageDef.reads_stages`), so a playbook that uses
it needs `"requires": {"engine": ">=5", "gateway": ">=0.5.0"}`. Lite starts a
run whose workflow, or any child it can spawn, reads stages only for a client
that declares the `reads_stages` capability; others get `426
PROTOCOL.UPDATE_REQUIRED`. Desktop, Lite and Full flows use the same field.

What the step names, in declared order: every listed stage, except one that
comes later in the workflow and has not run yet in this run (it has no output
until the run loops back from it). A listed stage without an output is still
named, so the client's fail-closed check catches it: a step that changes things
stops, and a read-only step goes on with a note. Gateways before 0.5.1 named
later stages on the first round too, so a playbook that reads a later stage
needs `"gateway": ">=0.5.1"`.

## Stage prompts

A stage can name a prompt from the flow store:

```json
{"stage_id": "review", "prompt": {"role": "reviewer", "action": "threat-model"}, ...}
```

Each name is 1 to 64 of `a-z 0-9 - _`; the action is never `_system`, and a
fan-out stage names none. The step's directive then carries `prompt.parts`, in
order: the role's own text (`reviewer/_system`), the action's text
(`reviewer/threat-model`), and the stage's compiled brief as it goes out
(`compiled_brief` itself is unchanged). `{{…}}` placeholders go out unfilled:
the client fills them. A stage without a prompt sends no `prompt`.

The texts come from the signed index's optional `prompts`, by `<role>/<action>`:

```json
"prompts": {"reviewer/_system": {"path": "prompts/reviewer/_system/<sha256>.md",
  "sha256": "<sha256>", "size": 812, "version": 3, "variables": ["role"]}}
```

`path` is under the channel's folder and is exactly
`prompts/<role>/<action>/<sha256>.md`; a file is at most 64 KiB, and `size` and
`sha256` cover its bytes, front matter included. An object never changes nor
goes once listed. What a step is sent of a file: its `---` front matter
dropped, everything from the first line that is exactly
`## Standalone input and reply` cut, and the end trimmed. Nothing left counts
as missing.

A run pins the hash of every prompt it, or any child it can spawn, names when
it starts (in the seat's storage, until the run's maximum age); every later
step, a resume and each child's steps read exactly those objects, whatever the
index lists by then. A pinned object that cannot be read holds the step
(`503`, retry). A flow whose prompt the index does not list, or whose file
cannot be read, is not its file or has nothing to send, is listed as
unavailable and its start refused (`409 WORKFLOW.NOT_AVAILABLE`, neutral
words); so is a step whose parts would pass 8 parts, 64 KiB a text or 128 KiB
in all: a prompt is never cut. Lite starts such a flow only for a client that
declares `stage_prompts` (`426` otherwise; the catalog leaves it out). On a
step with a prompt, a `failed` receipt may carry `reason_code:
"prompt.template_invalid"`, and counts as a failed step. Neither the texts
nor the names are logged.

`tamma-brain-flows store --list` lists the prompt files with the packs, and the
store check reads each one as the Worker does: a prompt that a flow new runs
start on names must be listed, be its file and have text to send, or the check
fails; any other prompt that is not right is a note.

The field is engine 6 (`field:StageDef.prompt`), so a playbook that uses it
needs `"requires": {"engine": ">=6", "gateway": ">=0.6.0"}`.

## A delivery that must be checked again

A deliver stage may send a change that must be checked again back through the
flow, with its `on_revise`:

```json
{"stage_id": "push", "kind": "deliver", "on_revise": {"goto": "verify"}, ...}
```

A `needs_revision` receipt at that stage (Desktop sends it with `notes`
`git_action.unverified_change` when the change is no longer verified, e.g. its
checkout was deleted or changed across a restart) then goes to `on_revise`, and
the run goes on through the stages after it as for any `goto` (sync, review,
accept, …) before it delivers again. An approval the person gave any deliver
stage of the run is dropped, so the next delivery asks again if it needs to. A
route back counts against `limits.max_loops`; once the run's loop count reaches
it, the run waits for the person (`await_human`, reason `change_unverified`,
options `reverify`: one more round through `on_revise`, which only a person may
choose (`answered_by: auto` is refused with `approval_requires_user`),
`use_fallback` when the stage has a fallback (an `on_denied` that does not
escalate), and `abort`, both also the person's only). The run does not end.

On such a playbook the compiler takes a deliver stage's `on_revise` only as a
`goto` to an earlier stage that is not a deliver stage: `complete`, `escalate`,
`retry`, `halt`, a forward `goto`, the stage itself or another deliver stage is
refused.

This is engine 7 (`route:deliver.on_revise`), so such a playbook needs
`"requires": {"engine": ">=7", "gateway": ">=0.7.0"}`. A playbook that declares
an older engine, and every run pinned to one, keeps `needs_revision` on a
deliver stage a failed attempt (the stage is retried, then `retries_exhausted`),
with or without `on_revise`.

## Running a playbook locally

`tamma-brain-flows run` does a dry run, a scripted run or a replay on a local
gateway, with breakpoints and a JSON event stream. See `docs/FLOW-RUNNER.md`.
