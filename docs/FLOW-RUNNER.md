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
`dev`, both with `--local`. They get an empty home directory and only the
environment variables they need, so no Cloudflare login or token reaches them.
The run's files are readable only by you, and its keys are taken out of error
messages. Nothing is left behind when it ends, even when it is killed: a second
process of this program waits for that, stops everything wrangler started and
deletes the run's directory. npm reads no `.npmrc` of yours; for another registry
set `NPM_CONFIG_REGISTRY` (and `NPM_CONFIG_CAFILE`).
`--wrangler` is a command you choose, and it is trusted: the runner cannot say
what another program does.

## Set up

It runs on macOS 13.5 and Windows 11 or later, and on Linux with glibc 2.35 or
later (Ubuntu 22.04). wrangler needs Node 22.12 or later. A release has
wrangler in it and needs no network at all. Built from source, the runner has
`npx` download wrangler once, and after that it works offline too.

### Without this repository

Every commit that reaches `main` has a release, `flow-runner-<the commit's
first 7 hex digits>`. Earlier ones, from 7aa3167 on, get one when this
repository's workflow is dispatched with the commit.

```
https://github.com/Tam-ma/tamma-brain/releases/download/flow-runner-<commit>/tamma-flow-runner-<target>.tar.gz
https://github.com/Tam-ma/tamma-brain/releases/download/flow-runner-<commit>/SHA256SUMS
```

`<target>` is `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-unknown-linux-gnu` or `x86_64-pc-windows-msvc`. Each archive unpacks to
a folder of that name with the program, the Worker it starts, `COMMIT` (the
full commit), and `wrangler/`, the pinned wrangler with the workerd for that
system. The program uses that wrangler, started by the `node` on the `PATH` or
by `--node <path>`; it downloads nothing. Releases of
commits before this one (#67) have no `wrangler/` and use `npx`, and were tried
with a network. From it on, the release workflow runs every archive with its
network blocked before publishing it:

```sh
tar -xzf tamma-flow-runner-aarch64-apple-darwin.tar.gz
cd tamma-flow-runner-aarch64-apple-darwin
./tamma-brain-flows run dry-run --worker lite-worker --definition my-pack.json --workflow <id>
```

Check each archive against `SHA256SUMS`, which the release notes repeat. A
commit from before #61 has no Windows build. Releases made when the commit reached `main` are also attested:
`gh attestation verify <archive> --repo Tam-ma/tamma-brain` shows that this
repository's CI built them. The programs are not signed for macOS or Windows.
Use the program and the Worker of the same archive.

### From source

```sh
cargo install worker-build --version 0.9.0 --locked
rustup target add wasm32-unknown-unknown
(cd crates/tamma-brain-lite-worker && worker-build --release)
cargo build -p tamma-brain-flows
```

Build the Worker again after changing the engine:
a missing Worker, one of another version, or one older than the source beside it
is refused with exit code 2.

## Commands

```sh
tamma-brain-flows run dry-run --packs <flows>/lite --definition reference@1.1.1 --workflow issue-to-pr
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
| `--definition` | A pack file, or `pack_id@version` from the `--packs` folder. For `replay` the default is the version the recording was pinned to |
| `--packs <dir>` | A folder of `<pack id>/<version>.json`, such as `lite/` in Tam-ma/flows |
| `--workflow` | The playbook. Needed when the pack has more than one that can start |
| `--engine N` | Run as engine N. A pack that needs more is refused with the reason |
| `--break <stage>`, `--step`, `--control` | Pause and control, see below |
| `--issue <file>` | `{"title", "summary", "labels", "language"}`; a sample by default |
| `--max-steps N` | Cancel the run after N stages (500) |
| `--worker <dir>` | The built Worker (`crates/tamma-brain-lite-worker/build`) |
| `--node <path>` | The Node that starts the bundled wrangler; `node` on the `PATH` by default |
| `--wrangler <command>` | The wrangler bundled beside the program, else `npx --yes wrangler@4.169.1`; split at spaces, except between double quotes (`"C:\Program Files\nodejs\node.exe" wrangler.js`); trusted |
| `--root <dir>` | This repository, where the built Worker is (`.`) |

`--engine N` checks what the pack declares and what its content uses, and the
gateway gets `ENGINE_CAP`. It does not bring back how an older engine behaved.
A pack that needs more ends with an `error` line whose code is
`WORKFLOW.NEEDS_GATEWAY`, with `needs_engine` and `needs_gateway` (such as `>=4`),
also when it has fields this build cannot read.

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
`checks_failed` (deliver stages), `exhausted`, `cancel` (cancel this run there; a
child's parent goes on) and `abort` (cancel the whole run). `exhausted` fails
every attempt until the run leaves the stage, so it applies only to a stage that
retries and has an `on_exhausted` to go to. A fan-out is answered by its children
and takes only `cancel` and `abort`.

`waits` answers the questions a stage asks the person: an option's id, or
`cancel`. Without an entry the runner picks the option that goes on.
It answers as the person (`answered_by: user`) where Lite refuses `auto`: an
action approval (either way), an `abort`, a `use_fallback`, a review escalation's
`approve`, and an answer past a spent limit (`retry` on `retries_exhausted`
or `loop_budget_exhausted`, `repair` on `done_checks_failed`, `reverify`); it
answers every
other choice with `answered_by: auto`. Its automatic `retry` and `resume`
spend the stage's retry budget, so a stage that blocks again and again reaches
a `retries_exhausted` wait, which the runner answers as the person
(`answered_by: user`), or, on a later failure, the stage's `on_exhausted`
fallback.

The run's loop and retry counts are in its sealed token, which the runner
cannot read, so it cannot tell beforehand that a choice would send the run
round past `max_loops` or try the stage again past `max_retries` (Lite refuses
those from `auto`). It answers a choice whose route ends the run, or completes
it from a wait with open findings, as `user` from the start: the shared check
sees those without the counts. Every other choice it sends as `auto`. The
runner asks the check as if the run were a root (`depth: 0`), so a route that
halts only at the depth limit, in a child run, is caught by Lite's refusal
alone, and then answered as `user` as below. If Lite refuses an answer with
`approval_requires_user`, the runner sends the same answer once more as `user`
and, once that is taken, writes a `wait.answered_as_user` line ("Lite asked
for a person's answer at <stage> (<choice>); answered as user"). The runner's
scripted answers stand for the person running it, so that is their answer. It
does this only for that refusal and only once: any other error, or a second
refusal, ends the run with it. A refused answer leaves no event, so the run's
events are the same as if it had been sent as `user` first.

A replay answers the same way, so a
recording made before this answered those with `auto` and replays them with
`user`. The replay leaves
`answered_by` out of the events it compares (only where the run went counts),
so such a recording still replays without a difference.

A stage or outcome that cannot apply is an error, and so is a field a receipt
does not have. Entries nothing asked for are listed in `run.finished`.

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
| `stage.finished` | `stage_id`, `visit`, `outcome` (as above, with `cancel` and `abort`), `source` (`stub`, `scripted`, `recorded`, `children`, `control` for an order, `limit` for `--max-steps`), `receipt` or `children`, `decision`, `next_stage` |
| `wait.started` | `stage_id`, `wait`: the gateway's question, with its `options` |
| `wait.answered` | `stage_id`, `choice`, `answer`, `source`, `decision`, `next_stage` |
| `wait.answered_as_user` | `stage_id`, `choice`, `message`: Lite refused the answer from `auto`, so the runner sent it again as `user` |
| `engine.event` | `event`: the gateway's own run event, unchanged |
| `control.rejected` | `line`: a control line it did not understand |
| `run.finished` | `outcome`, `reason_code`, `steps`; for the root run `unused_receipts` |
| `replay.difference` | `only_in` (`recorded` or `replayed`), `seq`, `event`, `run` (0 is the root). `event` is a run event, or `{"kind": "stage.outcome", "stage_id", "outcome"}` |
| `replay.finished` | `differences`, `recorded` and `replayed` (`pack_version`, `outcome`). `recorded` also has `complete` (the run had finished), `receipts` (the recording held the answers) and `unsure` (`stage_id`, `seq`) |
| `error` | `code`, `message`; `needs_engine` and `needs_gateway` when the pack is too new |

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
| `pause` | Pause before the next stage |
| `abort` | Cancel the run, at once |

`--control` reads these without pausing first. Orders are kept and carried out in
the order they came: `resume` and `step` each end one pause, also one that has not
begun yet. Only `abort` goes ahead of the others; it takes effect at the next
stage. If stdin closes during a pause, the run is aborted.

They are read from the beginning. Until the run starts, which can take minutes the
first time when `npx` downloads wrangler (built from source, or a release before #67), `abort` or the end of stdin stops everything with exit code 3 and no
output, whatever was sent before. So keep stdin open for as long as you want the
run: `echo resume |` is too short.

A pause longer than the playbook's `step_ttl_ms` lets the step expire.

## Replay

A recording is this runner's output, or the gateway's run events: the answer of
`/v1/workflows/events`, an array of events, or one event per line.

- The runner's output holds the receipts, so they are sent again.
- The gateway's events do not. The answers are worked out from where the run went,
  using the version it was recorded on (or the one given, if the repository does
  not have that version). Where more than one answer, or none, leads the way the
  run went, the step is listed in `recorded.unsure`. An attempt that was retried
  at the same stage leaves no event, so it is not replayed. The log holds one run,
  so children are stubs.

The events must be one run's whole history, from `run.started` (seq 1) on. The
gateway keeps only the newest events of a long run; such a recording is refused.

Both runs' events are then compared in order, leaving out times, ids and versions,
and so are the outcomes of their stages if the recording is this runner's output.
Each one only one of them has is a `replay.difference`, also the events of a child
only one of them started. A recording that stops before its run finished is
compared as far as it goes; an aborted one is aborted at the same place.

`scripts/test-flow-runner.sh` runs all of this on workerd, as CI does.
