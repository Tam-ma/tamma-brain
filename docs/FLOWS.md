# Lite flows: schema, catalog and checks

Lite's flows are the playbooks (`workflows`) in the packs under
`crates/tamma-brain-core/packs/<pack_id>/`. The gateway compiles them at load;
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
| `engine` | `baseline`, `current` and `features`: the engine version (a whole number) that introduced each stage kind, route target, call, delivery action, template variable and authoring field. |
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

The signed bundle of the first Lite pack is checked too, all but its signature:
manifest paths and digests, no unlisted files, the manifest's version, and
Lite's rule that every workflow is protocol v2 only.

## Checking packs

```sh
cargo run -p tamma-brain-flows -- validate            # every shipped pack
cargo run -p tamma-brain-flows -- validate a.json     # given files
cargo run -p tamma-brain-flows -- validate --json     # machine-readable issues
```

For packs kept elsewhere, such as `lite/` in Tam-ma/flows, name the folder. It
holds `<pack id>/<version>.json`:

```sh
tamma-brain-flows validate --packs <flows>/lite [--json]
tamma-brain-flows versions --packs <flows>/lite --base origin/main [--json]
tamma-brain-flows rollback --packs <flows>/lite --pack <id> --to <version> --note <text> [--write]
```

They need no tamma-brain checkout: the schema, the engine's features and the
gateway releases are built into the program. `--base` is a revision of the
repository the folder is in. `validate` adds the code `path` for a file that is
not where its id and version say; the other two fail on one. Files next to the pack
folders are ignored, but a link, or anything in a pack folder that is not a
`.json` file, is an error. `versions` fails when the base has no packs in that folder,
since a renamed folder would lose its history; add `--first` for the first ones. The
output is the same otherwise.

Each issue has a `code` (`parse`, `schema` or `compile`), a JSON `pointer`
where known, and a `message`. "Shipped" means the source packs and the pack
inside every signed Lite bundle under `deploy/lite/r2/packs/`.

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
  file (`packs/<id>/pack-<version>.json`) and is never edited or removed.
  Where the base branch has a signed Lite bundle, that bundle is the
  record: the source must match it, and the bundle itself never changes or
  goes. Every embedded version stays loadable, so runs pinned to an older
  version finish on it (the newest is active, the rest draining; a gateway
  started on a signed pack drains every embedded version of that pack).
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
  cargo run -p tamma-brain-flows -- rollback --pack reference --to 1.1.0 \
      --note "Roll back the turn-budget change" [--write]
  ```

  It moves each changed workflow from its newest version in the pack's
  history by the bump the rollback needs, pins every spawn to a range its
  child's new version satisfies, takes the smallest pack bump the check
  accepts, and refuses output that breaks a rule.
- **Events carry the flow.** Run events include `flow_id`, `flow_version`
  and `pack_version` (engine 2). A child's `run.started` carries the
  child's own flow.

```sh
cargo run -p tamma-brain-flows -- versions --base origin/main [--json]
```

CI runs this against the pull request's base (or the previous `main` on a
push). Finding codes: `removed`, `mutated`, `duplicate`,
`workflow-version-reused`, `not-semver`, `compile`, `older-than-published`,
`range-missing`, `changelog-missing`, `needless-bump`, `bump-too-small`,
`bundle-removed`, `bundle-mutated`.
`validate` also reports `bundle-source` when a source pack differs from its
signed bundle.

## Gateway requirements and releases

A playbook version declares the oldest engine and gateway that can run it:

```json
"requires": {"engine": ">=3", "gateway": ">=0.2.0"}
```

`versions --base` works out the minimum from the features the playbook uses
(`engine.features` in the catalog) and the release manifests, and fails with
`requires-missing` or `requires-too-low`. A higher value is allowed, but the
gateway must be one that has the declared engine. Only manifests already on the
base, and this build's own, count. Versions
published before the field keep their content; their minimum is worked out in
the manifest. `rollback` fills the field in.

`deploy/lite/releases/<gateway version>.json` lists a release's gateway version,
engine version, and every pack and playbook version in it, each with its
`requires`. What Lite serves is in its flow store. A manifest on `main`
is released and never changes (`release-mutated`, `release-removed`): a new
engine or pack version comes with a new workspace version. A change can only add
this build's manifest, newer than every released one (`release-unexpected`).

```sh
cargo run -p tamma-brain-flows -- release [--check]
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

## Running a playbook locally

`tamma-brain-flows run` does a dry run, a scripted run or a replay on a local
gateway, with breakpoints and a JSON event stream. See `docs/FLOW-RUNNER.md`.
