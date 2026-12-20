# Flow runner

Runs a Lite playbook from start to finish without an app, an account or a
network: `tamma-brain-flows run`. It starts the real Lite Worker in workerd on
this computer, signs the playbook's pack with keys made for that run, plays the
client, and writes what happened as JSON lines. Routing, retries, waits and
limits are the gateway's own.

The runner never carries out an action. A playbook only asks its client to push,
open a pull request, run tests or take a model turn; the runner answers each
request with a stub, a scripted receipt or a recorded one.

It never deploys. The only wrangler commands it runs are `r2 object put` and
`dev`, both with `--local`, and Cloudflare credentials are removed from their
environment. Nothing is left behind when it ends, even when it is killed.

## Set up

```sh
cargo install worker-build --version 0.9.0 --locked
rustup target add wasm32-unknown-unknown
(cd crates/tamma-brain-lite-worker && worker-build --release)
cargo build -p tamma-brain-flows
```

Node is needed for wrangler, which `npx` downloads once. After that it works
offline. macOS and Linux only. Build the Worker again after changing the engine.

## Commands

```sh
tamma-brain-flows run dry-run --definition reference@1.1.1 --workflow issue-to-pr
tamma-brain-flows run sandbox --definition my-pack.json --receipts receipts.json
tamma-brain-flows run replay  --events recorded.jsonl --definition my-pack.json
```

| Mode | Answers |
|---|---|
| `dry-run` | Every step passes and every action is done, as stubs |
| `sandbox` | The receipts file's, then stubs for what it does not cover |
| `replay` | The recording's, then stubs; then the differences are reported |

| Option | Meaning |
|---|---|
| `--definition` | A pack file, or `pack_id@version` from the repository. For `replay` the default is the version the recording was pinned to |
| `--workflow` | The playbook. Needed when the pack has more than one that can start |
| `--engine N` | Run as engine N. A pack that needs more is refused with the reason |
| `--break <stage>`, `--step`, `--control` | Pause and control, see below |
| `--issue <file>` | `{"title", "summary", "labels", "language"}`; a sample by default |
| `--max-steps N` | Cancel the run after N steps (500) |
| `--worker <dir>` | The built Worker (`crates/tamma-brain-lite-worker/build`) |
| `--wrangler <command>` | `npx --yes wrangler@4.169.1`; split at spaces |
| `--root <dir>` | The repository (`.`) |

`--engine N` checks what the pack declares and what its content uses, and the
gateway gets `ENGINE_CAP`. It does not bring back how an older engine behaved.

| Exit code | Meaning |
|---|---|
| 0 | The run ended (whatever its outcome); a replay found no difference |
| 1 | The replay differs from the recording |
| 2 | It could not run: the last line is `error` |
| 3 | Aborted |

## Receipts file

```json
{
  "schema": "tamma.flow-receipts.v1",
  "stages": {
    "verify": [{"outcome": "fail"}, {"outcome": "pass"}],
    "issue-to-pr/plan": [{"receipt": {"status": "succeeded", "documents": []}}]
  },
  "waits": {"push": [{"choice": "approve", "answer": "go ahead"}]}
}
```

A key is a stage id, or `playbook/stage` for one playbook only (used first). The
nth visit to a stage takes its nth entry. An entry is an outcome, for which a
fitting receipt is made, or a whole receipt, sent as it is (`StepReceipt` in
`schemas/`). Outcomes: `pass`, `fail`, `revise`, `blocked`,
`review_approval_unknown` (review stages), `needs_approval`, `denied`,
`checks_failed` (deliver stages), `exhausted` (fail until the retries are used
up) and `cancel` (cancel the run there). `waits` answers the questions a stage
asks the person. Without an entry the runner picks the option that goes on.

A stage or outcome that cannot apply is an error. Entries nothing asked for are
listed in `run.finished`.

## Output

One JSON object per line on stdout. Every line has `schema`
(`tamma.flow-runner.v1`), `engine`, `type` and, except `error`, `flow_id` and
`flow_version`. Lines about a run have `run_id`, and a child's have
`parent_run_id`. New fields and types may be added under the same schema: skip
what you do not know. Run tokens are never written.

| `type` | Fields |
|---|---|
| `run.started` | `mode`, `title`, `pack_version`, `gateway`, `requires` |
| `stage.started` | `stage_id`, `title`, `kind`, `visit`, `inputs` (`role`, `tier`, `brief`, `acceptance_checks`, `exact_calls`, `max_retries`, `step_seq`; for a fan-out `await_all` and `children`) |
| `stage.paused` | `stage_id`, `reason` (`breakpoint` or `step`) |
| `stage.finished` | `stage_id`, `visit`, `outcome`, `source` (`stub`, `scripted`, `recorded`, `children`), `receipt` or `children`, `decision`, `next_stage` |
| `wait.started` | `stage_id`, `wait`: the gateway's question, with its `options` |
| `wait.answered` | `stage_id`, `choice`, `answer`, `source`, `decision`, `next_stage` |
| `engine.event` | `event`: the gateway's own run event, unchanged |
| `control.rejected` | `line`: a control line it did not understand |
| `run.finished` | `outcome`, `reason_code`, `steps`; for the root run `unused_receipts` |
| `replay.difference` | `only_in` (`recorded` or `replayed`), `seq`, `event`, `run` (0 is the root) |
| `replay.finished` | `differences`, `recorded` and `replayed` (`pack_version`, `outcome`) |
| `error` | `code`, `message` |

`decision` is `execute`, `spawn_sub_workflows`, `await_human`, `complete`,
`escalate` or `halt`. Error codes are the gateway's own (such as
`WORKFLOW.NEEDS_GATEWAY`) or `RUNNER.USAGE`, `RUNNER.INVALID_DEFINITION`,
`RUNNER.GATEWAY`, `RUNNER.MAX_STEPS` and `RUNNER.OUTPUT`.

## Pausing

`--break <stage>` (or `playbook/stage`, repeatable) pauses before a stage, and
`--step` before every stage, after `stage.started` has shown its inputs. The run
goes on when told to, one order per line on stdin:

| Line | Effect |
|---|---|
| `resume` | Go on to the next breakpoint |
| `step` | Go on and pause before the next stage |
| `breakpoints a,b` | Replace the breakpoints (none: clear them); stays paused |
| `abort` | Cancel the run |

`--control` reads these without pausing first. Orders sent while the run is moving
are read at the next stage. If stdin closes during a pause, the run is aborted. A
pause longer than the playbook's `step_ttl_ms` lets the step expire.

## Replay

A recording is this runner's output, or the gateway's run events: the answer of
`/v1/workflows/events`, an array of events, or one event per line.

- The runner's output holds the receipts, so they are sent again.
- The gateway's events do not. The answers are worked out from where the run went,
  using the version it was recorded on (or the one given, if the repository does
  not have that version). An attempt that was retried at the same stage leaves no
  event, so it is not replayed. The log holds one run, so children are stubs.

Both runs' events are then compared in order, leaving out times, ids and versions.
Each event only one of them has is a `replay.difference`. A recording that stops
before its run finished is compared as far as it goes.

`scripts/test-flow-runner.sh` runs all of this on workerd, as CI does.
