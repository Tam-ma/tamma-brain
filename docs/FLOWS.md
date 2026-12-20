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

Bundles are checked as the Lite loader checks them, all but the signature:
manifest paths and digests, no unlisted files, the manifest's version, and
Lite's rule that every workflow is protocol v2 only.

## Checking packs

```sh
cargo run -p tamma-brain-flows -- validate            # every shipped pack
cargo run -p tamma-brain-flows -- validate a.json     # given files
cargo run -p tamma-brain-flows -- validate --json     # machine-readable issues
```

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
    end removed, a child playbook no longer spawned;
  - minor: a stage added, a stage calling a new action, `min_protocol`
    lowered, `child_only` cleared, a new way to end, a new child spawned;
  - patch: any other change to behaviour or wording.

  A changed workflow carries a new `changelog` note. A pack with no changed
  workflow keeps its version.
- **Published versions are immutable.** Each pack version lives in its own
  file (`packs/<id>/pack-<version>.json`) and is never edited or removed.
  Where a signed Lite bundle exists, the bundle is the record: the source
  must match it. Every embedded version stays loadable, so runs pinned to
  an older version finish on it (the newest is active, the rest draining).
- **Runs pin their version.** The run token pins `pack_id@version` and the
  workflow version; a run finishes on the version it started on.
- **Calls pin a range.** In a new pack version every `spawn` names `version: "^1.2"` (also `~1.2`,
  `=1.2.3`, `1.2.3`). The compiler checks the syntax and that the child in
  the pack satisfies the range.
- **A rollback is a new version.** Activating an older version than one
  already published is refused (the registry and the Lite channel both
  check it). Publish the old content again under a new version instead:

  ```sh
  cargo run -p tamma-brain-flows -- rollback --pack reference --to 1.1.0 \
      --note "Roll back the turn-budget change" [--write]
  ```

  It moves each changed workflow from its newest published version by the
  bump the rollback needs, and the pack by the largest of those.
- **Events carry the flow.** Run events include `flow_id`, `flow_version`
  and `pack_version` (engine 2). A child's `run.started` carries the
  child's own flow.

```sh
cargo run -p tamma-brain-flows -- versions --base origin/main [--json]
```

CI runs this against the pull request's base (or the previous `main` on a
push). Finding codes: `removed`, `mutated`, `duplicate`,
`workflow-version-reused`, `not-semver`, `compile`, `older-than-published`,
`range-missing`, `changelog-missing`, `needless-bump`, `bump-too-small`.
`validate` also reports `bundle-source` when a source pack differs from its
signed bundle.
