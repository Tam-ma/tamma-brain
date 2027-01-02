# Tamma Brain — Elsa Cell Architecture (Wave 14B)

Tamma's production workflows (`SingleIssueCycleWorkflow`, `DocumentLifecycleWorkflow`,
`PanelReviewWorkflow`, `TddWithDebugRetryWorkflow`, …) run on the .NET **Elsa** engine
inside `Tamma.ElsaServer`, deployed as **cells**. This Rust service is the security
gateway in front of them: it owns authentication, entitlement, rate limits, DPoP,
run-token sealing, idempotency and watermarking. Cells never face clients.

## Topology: two pools, never mixed

```
                         ┌──────────────────────── tamma-brain gateway ────────────────────────┐
 Desktop clients ──────► │ seat JWT (surface=desktop) → entitlement → rate limit → DPoP        │
 SaaS clients ─────────► │ seat JWT (surface=saas)    → entitlement → rate limit → DPoP        │
                         │                                                                     │
                         │  CellDirectory                                                      │
                         │   ├─ desktop_cells (ArcSwap snapshot)  ── HMAC key K_desktop ──┐    │
                         │   └─ saas_cells    (ArcSwap snapshot)  ── HMAC key K_saas ───┐ │    │
                         └──────────────────────────────────────────────────────────────┼─┼────┘
                                                                                        │ │
          ┌─────────────────────── SaaS pool ─────────────────────┐   ┌─── Desktop pool ┼─┴───────────────┐
          │ saas-cell-1   saas-cell-2   …                         │◄──┘ desktop-cell-1  desktop-cell-2  … │
          │ CELL_POOL=saas                                        │     CELL_POOL=desktop                 │
          │ Postgres: elsa-saas (own instance)                    │     Postgres: elsa-desktop (own)      │
          │ own autoscaling / drain lifecycle                     │     own autoscaling / drain lifecycle │
          └───────────────────────────────────────────────────────┘     └──────────────────────────────────┘
```

Isolation is enforced at four independent layers:

| Layer | Mechanism |
|---|---|
| Identity | The client surface comes from the **signed seat token** (`surface` claim, default `desktop`). Clients cannot choose a pool. |
| Routing | `CellDirectory` keeps two separate snapshots. Every lookup takes the pool and reads only that snapshot. A cell id is unique across pools and can never change pool. Results are checked against the requested pool before use. |
| Run tokens | `pool` and `cell_id` are sealed (AEAD) into every run token at start and inherited by child tokens. Resuming from the other surface fails with **`403 CELL.POOL_MISMATCH`** before any cell is contacted. |
| Cells | Each pool has its **own HMAC service key**, and the gateway refuses to start if both keys are equal. A cell verifies the signature with its pool's key and rejects any request whose `X-Tamma-Pool` is not its own `CELL_POOL`. |

Each pool also has its own Postgres instance, so the data stores are separate too.

## Placement and pin-on-start

* **New run**: if the tenant's pin (in `TenantCellStore`, keyed by `(pool, tenant)`)
  points at an `Active` cell, use it. Otherwise pick the least-loaded `Active` cell of the
  pool (pinned tenants ÷ `weight`, honouring `max_tenants`; rendezvous-hash tie-break) and
  move the pin with compare-and-set.
* **In-flight run**: route to the `cell_id` sealed in the run token. `Active` and
  `Draining` cells keep serving it until it finishes. `Offline` returns **`503
  CELL.UNAVAILABLE`** with `Retry-After`. The gateway never silently re-routes an
  in-flight run, because its Elsa instance lives in that cell's database.
* **Scale-out**: registering `desktop-cell-2` leaves every existing pin alone, since they
  still point at `Active` cells. New tenants fill the new cell first.
* **Drain**: `drain` stops new runs on a cell. Its in-flight runs, including child
  sub-workflows spawned later, keep routing to it. Tenants pinned there move to another
  cell on their next new run.

The in-memory `TenantCellStore` is per process. With `TAMMA_BRAIN_REDIS_URL` set, the
gateway uses `RedisTenantCellStore` instead: pins and per-cell tenant counts live in Redis
and move with one Lua compare-and-set, so every replica places a tenant on the same cell
and balances load as one.

The cell *list*, and each cell's `active`/`draining`/`offline` status, is shared the same
way through a `CellRegistryStore` (`RedisCellRegistryStore` with Redis):

* **Writes go through.** `register`, `drain` and `offline` run an atomic Lua script in
  Redis first. The script rejects a pool change and bumps a version counter. Then the
  replica rebuilds its local Desktop and SaaS snapshots from the registry, so it sees
  its own write at once.
* **Reads stay local.** Placement and pinned routing keep reading the lock-free
  `ArcSwap` snapshots. The hot path never calls Redis for the cell list.
* **Other replicas converge.** Each replica polls the version every
  `TAMMA_BRAIN_CELL_SYNC_MS` (default 1 s) and reloads only when it changed. An idle poll
  is a single `GET`. `GET /v1/admin/cells` syncs before it answers.
* **Seeding never clobbers.** `TAMMA_BRAIN_CELLS_*` inserts a cell only if its id is not
  registered yet. A newly autoscaled replica can never flip a `draining` or `offline`
  cell back to `active`. Only an explicit `register` re-activates a cell.

So one admin call on any replica reaches every replica, with no per-pod loop and no HPA
freeze. `docs/HETZNER-DEPLOYMENT.md` has the runbooks. Without Redis, the list is per
process and only a single replica is supported.

## What clients see (and don't)

The cell returns `elsa_instance_id` + `bookmark_token`. The gateway seals both inside the
XChaCha20-Poly1305 `run_token` and **never** returns them to clients. Each client-facing
`StepDirective` is produced by the gateway from the cell's raw step:

* `step_id` = `stp_` + H(run_id, step_seq, stage_id), derived by the gateway;
* brief sanitized, then the **per-seat working-agreements watermark** appended;
* `directive_hash` and `expires_at_ms` computed by the gateway;
* every field from the cell is bounds-checked. If the cell changes the pinned workflow or
  pack version mid-run, the gateway rejects the response.

At fan-in, the gateway checks each child completion proof itself (terminal, same parent,
seat, pool and cell, a pending child, outcome matches). It forwards only the verified
child `elsa_instance_id`s and outcomes. Raw proofs never reach a cell.

## Internal contract — `/internal/brain/v1/*`

All endpoints are `POST`, `Content-Type: application/json`. JSON Schemas are in
`schemas/v1/internal_cell_*.json`.

| Path | Request | Response |
|---|---|---|
| `/internal/brain/v1/workflows/start` | `InternalCellStartRequest` | `InternalCellDirectiveResponse` (decision must be `execute`) |
| `/internal/brain/v1/workflows/next-step` | `InternalCellNextStepRequest` | `InternalCellDirectiveResponse` |
| `/internal/brain/v1/workflows/respond` | `InternalCellRespondRequest` | `InternalCellDirectiveResponse` |
| `/internal/brain/v1/workflows/events` | `InternalCellEventsRequest` | `RunEventsResponse` |
| `/internal/brain/v1/workflows/evaluate` | `InternalCellEvaluateRequest` | `EvaluateResponse` |
| `/internal/brain/v1/orc/decide` | `InternalCellOrcRequest` | `OrcDecideResponse` |
| `/internal/brain/v1/workflows/active` | `InternalCellActiveRequest` | `InternalActiveRunsResponse` |
| `/internal/brain/v1/workflows/open` | `InternalCellOpenRunsRequest` | `InternalOpenRunsResponse` |
| `/internal/brain/v1/workflows/continue` | `InternalCellContinueRequest` | `InternalCellDirectiveResponse`: where the run stands, unmoved. Older cells answer `404` |
| `/internal/brain/v1/workflows/cancel` | `InternalCellCancelRequest` | `InternalCellDirectiveResponse` (decision must be terminal); without `elsa_instance_id`, the seat's root run of that `run_id` |
| `/internal/brain/v1/workflows/catalog` | `InternalCellCatalogRequest` | `InternalCellCatalogResponse` |

**Start answer.** The cell's start answer may carry `delivers_changes` (bool): whether the
pinned workflow version has a stage that delivers the change. The gateway passes it to the
client's `StartRunResponse.delivers_changes`; when the cell leaves it out (an older cell, or
a replayed start of an old run), the client's is left out too.

**Catalog.** `GET /v1/workflows/catalog` (seat bearer, Tamma AI, a DPoP proof bound to `GET`
and the path, `x-tamma-protocol-version` and `x-tamma-client-capabilities`, as a start) asks
the cell a start would go to, with the start's `caller`, negotiated `protocol_version` and
`capabilities`. The cell decides `available` by the same code as a start. In its answer
`pack_version` and each entry's `workflow_version` are required strings. The gateway refuses
the answer whole (`502 CELL.UPSTREAM_ERROR`) when it is over 4 MiB (the largest catalog in
bounds is about 1.9 MiB; every other cell answer keeps its `MAX_CELL_ANSWER_BYTES` bound, about 11.4 MiB), does not decode,
lists more than 512 workflows, names an id twice, or has a `pack_version` missing, null or
not 1–64 printable ASCII characters. An entry out of bounds is left out, logged by index and
reason kind (its id only when it is a valid id), and the rest listed: a shape that does not
decode (a field missing or null, an unknown role), an id not `[A-Za-z0-9._:-]{1,128}`, a
title empty, over 256 characters or with a control character, a `workflow_version` not 1–64
printable ASCII characters, or a role twice. The gateway sorts the rest by id, sets
`tier: "full"` and gives what is not available the same neutral `unavailable_reason` as
Lite. A `404` (a cell image without the route) lists nothing; any other failure maps as on a
start (`503 {"error":"flow_unavailable"}` with no reason → `503 CELL.UNAVAILABLE`). The answer has a strong `ETag` (SHA-256 of the body) and `If-None-Match` gives `304`.

**A start without text.** A cell of the Desktop pool may say `start_without_text: true` in its
catalog answer; the gateway passes it on, and leaves it out otherwise. A start there needs no
`issue`, or one without `title` and `summary`: the client keeps the request and adds it to the
steps itself. Without that field (an older cell, or an older gateway) a start needs a title. On
the SaaS pool and on Lite the title is always required, whatever a cell says, and a start refused
there for its title is not counted. A start the cell refuses counts toward the seat's limit on
starts. Roll out the gateway on every replica before a cell that says it: an older replica refuses
such a start. The way back is the reverse: the cells stop taking such starts first (leaving the field
out of the catalog is not enough), then 15 minutes go by, the time a stored answer is kept, and only
then an older gateway returns. It does not look at the pool before it looks up a stored answer.

**Cancel** works on root and child runs (Tamma #633). The gateway forwards the run's own
token: a child token is pinned to the child's cell and Elsa instance, so the cell sees the
child's `run_id` and instance. The cell checks that the caller's tenant and seat own the
run (`404` otherwise) and answers with a terminal decision: `halt(cancelled)` when this
call ended the run, or the run's earlier outcome (`complete`, `not_delivered`, `escalate`
or `halt`) when it had already ended. Any other decision is an upstream error. A
`not_delivered` may carry a body (`reason_code: undo_failed`, Tamma #803), which decodes
as typed; a body outside the contract is a malformed answer (`502`). What the cancel answers follows the run's one terminal record (below): the record
when the run has one; for an ending the cell made itself, the record this cancel claims;
and otherwise (an ending a receipt or answer produced whose write has not landed yet)
`409 instance_finished`, with nothing sealed. A cancelled child ends `halted`; once the
client submits that terminal token at the parent's fan-in, the cell escalates
`child_not_completed` instead of waiting. Cancelling a parent cascades to its
unfinished children, which also end `halted`. The
gateway answers `409 instance_finished` without asking the cell when the token itself is
already terminal, and also when an older cell answers `409`.

`InternalCellDecision` is one of `execute(InternalStep)`, `await_human(InternalAwaitHuman)`,
`complete`, `not_delivered`, `escalate(EscalationDirective)`, `halt(HaltReason)`, or
`spawn_sub_workflows{stage_id, await_all, children[], child_states?}`. Each child carries its own
`elsa_instance_id`, `bookmark_token` and first `InternalStep`.

**A flow runs another flow (`sub_flow`, Elsa engine 6, Tamma #798).** The stage answers
`spawn_sub_workflows` with one child, which the client drives like a fan-out child. New
optional fields, each left out when not set:

* On a child: `inputs` (`{name: text}`, at most 16, names `[a-z][a-z0-9_]{0,63}`, values one
  line of fixed text without `{` or `}`, at most 500 UTF-16 code units) and `reads_stages`
  (at most 8 of the parent's earlier stages, each a stage id of at most 64 characters, none
  repeated, whose outputs the client hands to the child). The gateway passes both to the
  client unchanged on `SubWorkflowSpawn`, and refuses an answer outside those bounds
  (`502`), as the cell's own flow check does.
* `child_states: [{child_run_id, state}]`, `state` one of `running` and
  `waiting_for_person` (a closed set), on the spawn answer and on each run of
  `/workflows/active`. Any other state refuses a spawn answer; on `/workflows/active` it
  fails the list (see below). The cell names a child by its `elsa_instance_id`,
  which no client ever sees. The gateway renames each child to the `child_run_id` it gives
  the client, on the spawn answer and on `/workflows/active` (child entries too), and leaves
  out the rest. A spawn answer with no new `children` is accepted only when it carries
  `child_states`: it is the cell answering again while children run. The gateway reads
  `child_states` the same on any stage that waits for children, not only a `sub_flow`.
* On `/workflows/active` the gateway checks the cell's answer whole (its size, and no key
  named twice), then decodes and checks each run on its own. A run, or a child entry, that
  does not decode (`reason = "decode"`) or breaks the bounds (`reason = "bounds"`: a
  `waiting_for` it does not know, a wait or `child_states` out of bounds, a bad id or
  version, a child with a bad instance id, deeper than the depth limit or past the 8-child
  cap) is counted in `tamma_brain_active_runs_dropped_total` as it is dropped, and the
  request fails with `503` and `retry_after_ms`: the list has every open run, or there is no
  list. So does a `more: true` with fewer than 50 runs, and any `more: true` when the client
  asked for one thread. Each drop is logged with the cell, `entry` (`run` or `child`), the reason, a
  fixed `kind` label and the run id when it is a UUID, never a value of the body; past 4
  lines for one answer, one summary line gives the count. An answer that is not an object,
  or whose `runs` is missing or not a list, fails the request (`502`).
* A cell with Tamma #888 lists a run, or a child entry, whose stored step or wait it cannot
  read: `decision` left out, `decision_unreadable: true` and `decision_unreadable_reason`
  (`not_decodable` or `not_readable`). The gateway passes both on. A reason it does not know,
  in any shape, is left out and the mark stays; a reason without the mark is left out too.
  An older cell answers such a list with an error, so the seat sees none of its runs.
* A fan-in's `child_summaries[]` may carry `summary_id`: a random id under which the client
  keeps what the child wrote. That text never leaves the computer, and the gateway sends the
  cell only each child's instance and outcome, as before.

**Child run ids.** A new child's `child_run_id` is derived from the parent's run id and the
child's Elsa instance id: an HMAC-SHA256 under a key of its own, derived for this one purpose
from the watermark key (`TAMMA_BRAIN_WATERMARK_KEY`), over a domain-separated input, written
as a UUID v8. The watermark key is one key that every replica shares and that a run-token key
rotation leaves alone, so the same parent and instance give the same id on every replica,
before and after a rotation: asking the cell again for the same spawn (after a lost answer, or
while a child runs) gives the client the ids it already has, and `/workflows/active` names
children without storing anything. Rotating the watermark key itself would rename children in
`/workflows/active` (the parent's token still keeps their ids for a re-ask). The instance ids
never leave the gateway.

* The parent's run token keeps the id of each child it waits for, with the child's instance
  (token plaintext v7). That id wins over the derived one. v7 is sealed only for a parent
  whose waiting children all have a known instance; every other token, with or without
  children, is sealed exactly as before, so a replica from before v7 still reads it. Replicas
  from before v7 refuse a v7 token, and no Full flow runs children yet, so a rolling deploy
  (readers first, use later) never hands one to an old pod.
* A parent token from before v7 names its children by random ids only, and nothing says which
  instance each is. The gateway never pairs them by position: it pairs the one child such a
  token waits for with the one child an answer at the same stage names that the token does
  not hold. In every other case it shows none of the children it cannot name, hands out no
  new id, and the parent keeps its ids; the client keeps the child tokens it holds.
* On `/workflows/active` such a child shows under its derived id, which the client never got:
  the cell's state does not say which children an older gateway named, so the gateway cannot
  tell. The client keeps the ids it holds and ignores a child id it does not know.
* **Asking again after a child advanced.** The cell names the child at its newest step, but a
  token minted from that alone would start the child's count again (step 1, a new receipt
  chain), which its own token has already gone past. So whenever a child run's step is
  answered, the gateway keeps where the child stands (and so for every cell run, root runs
  too: the cell's own ending of a run is sealed from there): the step it answered, its next
  `step_seq`, the head of its receipt chain, its counters, and a tag (a domain-separated
  SHA-256, cut to 16 bytes) of the cell bookmark that answer left it at. That position is
  written in the same store call as the answer and the high-water mark (one Lua script in
  Redis, `<p>:pos:{scope}` in the mark's hash slot), and read with the mark in one command
  (`MGET`). The cell gives every suspension its own bookmark and re-emits a step with the
  bookmark it has, so the bookmark says where the child is.
* The parent's v7 token keeps, next to each child's instance, the tag of the bookmark the
  child was spawned at. A re-ask that names a child the parent already waits for mints its
  token only when one of these holds:
  * a kept position is at the bookmark the cell reports now (and the mark, while it lives, is
    the step that position followed): the token goes on from that position;
  * nothing at all is kept for the child and the cell still reports the bookmark it was
    spawned at: it never advanced, and it gets its first token again.

  Anything else is answered with a retryable `503 unavailable` and `retry_after_ms`, and no
  token: a step still in flight on another replica, a write that is late or was lost, a read
  of the store that fails, or records that are gone while the child had advanced. A missing
  record never counts as a fresh child, and an answer is never sent without the token of a
  child it names. A child the parent does not yet wait for (a new spawn) is never looked up,
  so it always gets its token.
* Lifetimes. The cell keeps a run that waits on a person with no deadline until the person
  answers or cancels (Tamma #800 and the cell's retention rules), so no TTL would be safe for a
  position: it has none. It is deleted when the run's terminal record is claimed (in the same
  write). A parent's cancel leaves its children's positions: a child the cell cancelled with
  it is sealed from its own position when it is next asked. The high-water mark keeps its
  48 h TTL; a position outlives it, and still binds to the bookmark. A run that ends where no
  request ever asks for it (retention or a cascaded child nobody asks about) keeps its position
  until its root closes or the seat is erased; seat erasure removes all indexed run keys (heads,
  positions, marks, cached responses, and terminal records) for the seat. A child without a
  recorded position requires its current token.
* **A head per run**, to go on after a lost answer (`/v1/workflows/continue`): `<p>:head:{scope}`,
  in the position's hash slot, with no TTL, holding `<since>|<token>`. The token is the newest one
  the gateway gave for the run, without the request, and is noted before the answer is recorded or
  sent. `since` is when the run last went on under a new token, and that token and every later
  one of the run carry it (`continued_at_ms`): a call with a token that has an earlier one, or none,
  is `409 token_replaced`, before any stored answer is looked up. `since` always goes up, so the
  order holds with several gateways whose clocks differ, or one whose clock is set back. A gateway
  from before this refuses such a token, so only runs that went on are affected while a deploy rolls.
  Where the run is comes from the cell and the position. When the cell is past the recorded
  position, the gateway stopped between the two: the step is claimed together with the parent
  and child head updates in one atomic script, so its receipt can no longer be sent and partial
  ownership updates cannot occur. A parent that goes on takes the runs below it along: each
  unfinished one gets a new token in the answer, or its `since` goes up and it goes on by its
  own id. A step that was with the cell when its run went on is recorded, but its client gets
  `token_replaced`. The head key is kept until the root's 7-day closing deadline (so a late
  client can still receive the run's proof and `/continue` still recognises the ending), and
  expires together with the root's terminal record and index.
* **One terminal record per run.** A terminal token is a fan-in proof, so a run's ending is
  sealed once and kept: `<p>:term:{scope}` (about a response's size; kept also when positions go,
  so a run can never end twice). While a root run is open, a finished child's terminal record
  stays without a TTL so the parent can still collect its proof; once the gateway learns of an
  explicit ending from the cell (a terminal directive, `409 instance_finished`, or a
  `run.finished` event; never `404 unknown_instance`), the root's and its children's persistent
  entries expire after 7 days (counted from the moment the gateway learns of the end). Once
  both the head and the terminal record are gone, the gateway treats the run as ended and never
  seals a fresh ending.
  It holds the gateway's terminal response and proof.
  * An ending a receipt or an answer produced (`complete`, `not_delivered`, `escalate`, any
    other `halt`): only the request whose step write commits seals it, and the record is
    claimed in that same write (the Lua script). If the run already has a record, that
    write writes nothing and answers the record. A cancel that sees such an ending answers
    the record, or `409 instance_finished` while it has not landed.
  * An ending the cell made itself: `halt` with `cancelled` (a cancel, or the parent's),
    `wait_expired` or `run_expired` (its wait timer, the parked-run sweep, a parent past its
    deadline), and an `escalate` with one of those two codes (a flow's route after its
    timer). It is sealed once, from the run's kept position (its chain head and counts),
    never from the token of the request, so any valid token of the run may ask: a cancel, a
    late answer to the wait (the bridge replays the ending), or a late receipt. The first
    claims the record (`SET` if absent, one script, deleting the position); every later
    request gets the same record. Without a kept position only the run's newest token may
    seal (its step follows the mark); any other is a retryable `503`, never a guess.
  * A flow with routes can also end `complete` or `not_delivered` after its timer. Before
    engine 21 the gateway cannot tell those from a receipt's ending, so they follow the
    receipt rule: the first late answer that gets the ending replayed seals it with its
    step.
  * **`ended_by_cell` (Tamma engine 21, #856).** An answer of the cell with an ending may say
    `ended_by_cell: true`: the cell ended the run (a cancel of it or its parent, a wait or
    step that ran out of time, its deadline), so no receipt or answer with that ending is on
    its way. Whatever the ending, the gateway then treats it as the cell's own, as above:
    sealed once from the kept position, by the first request that sees it, and never
    replaced (a later answer with another ending gets the record). Left out, the gateway
    reads the decision as before (`is_own_ending`). It is only ever `true` and only with an
    ending; `false`, any other value, or `true` beside a step is the cell's fault (`502`).
    The flag never reaches the client. From engine 21 the bridge also answers a late answer
    to a wait of a run it ended (a cancel included) with that ending and the flag, so the
    answer gets the cancel's record (`200`, the same bytes), and a resume of a finished run
    always gets its ending; a next-step for one stays `409 instance_finished`.
* **A resume that re-emits a step takes no step.** The bridge answers a `resume_state` with
  the step the run is at, under the same bookmark (an `execute`, or a `sub_flow` parent's
  spawn, which is how a parent is re-asked). The gateway then keeps the token at its step
  sequence and on its chain, claims nothing in the idempotency store and moves no position.
  The receipt for that step can still answer it, on any replica and in either order, so a
  resume can never take a step from the receipt the cell accepted. A resume of a step whose
  receipt was already answered is stale (`409`) and returns no token, and so is one whose
  re-emission comes back after a receipt answered the step meanwhile (the gateway reads the
  mark again before it answers).
* **A resume never moves the chain.** A `respond` with only `resume_state` (no wait, no
  choice) carries no answer, so the gateway never advances a token on it and never claims a
  step for it. In the bridge (`RespondAsync` with a resume state, the gateway always sending
  `expired: false`) the only other success is a finished run's replayable ending (`halt`
  `wait_expired` or `run_expired`, a flow's marked ending); a finished run with any other
  ending answers `409 instance_finished`. Either way the run has ended, and the resume gets
  its one terminal record, never a proof built on its token: the cell's own ending
  (`is_own_ending`) is sealed from the kept position (as a cancel seals it), and any other
  ending is the run's record, or `409 instance_finished` with no record. That record is
  usually the one a receipt or an answer claimed, but a routed flow can also end on the
  cell's side (`not_delivered` from the sweep or a step's expiry, `undo_failed`, a timed-out
  wait routed to another ending). Those are not sealed (an answer may still be on its way),
  so on a cell before engine 21 they stay `409 instance_finished`; the client reads
  `events` and does not retry. From engine 21 the cell says such an ending is its own
  (`ended_by_cell`), and the resume gets it. A resume with a wait's token gets the
  record when there is one. With none, the cell is asked: an ending it flags with
  `ended_by_cell` is sealed and answered. A 404 leaves the root open. A 409
  instance_finished or a terminal directive for the root starts seven-day retention.
  An unflagged ending creates no additional proof. Every other
  answer (`not_resumable` for an open wait, an unflagged ending of an older cell, but not
  `run_unreadable` or `needs_newer_cell`, which the client gets by name), and a cell that
  cannot be reached or whose answer cannot be read, keeps the `409` ("supply wait_id and
  choice"): nothing is recorded (the gateway logs the last two), and the next resume asks
  again. An answer or a resume at
  a wait that the cell refuses with a `409` (`run_unreadable`, or an older cell's
  `instance_finished` or `needs_newer_cell`) gets the record too when there is one, and so does a
  receipt it refuses with one of these: a cell too old for a run says so before it looks whether
  the run has ended. A resume of a step already answered, and a receipt for one,
  answer with the record too when the run has one. A run still alive at another bookmark
  means the run moved on without this resume: the gateway's own check answers `409` (a
  stale step, or "ask again with its newest token" when the cell answered with another
  step), and the bridge's `stale_bookmark` or `not_resumable` reach the client as a `409`
  carrying that code, all with no token, proof or decision. A `sub_flow`
  spawn that was cut off (`SpawnRequest`) does advance on a resume, but its bookmark is never
  put in an answer, so no gateway token can carry it.
* **A receipt for a finished run gets its ending.** The bridge answers a receipt for a
  finished instance `409 instance_finished`. The gateway answers with the run's record; with
  none, it reads the ending with a resume and seals the cell's own ending once. On a
  finished instance that resume changes no state; the bridge only resends the run's end
  events (`ResendEndEventsAsync`). A token past its step expiry gets the record too, if the
  run has one. A cancelled child the cell ended with its parent has no record and no ending
  the bridge replays, so it stays `409 instance_finished`.
* **A resume is never cached.** A `respond` with only `resume_state` is a read with no side
  effect, so it is not stored under its `client_request_id`: every resume, also a repeat or
  two at once, is answered fresh from the cell and the kept positions, and never as a
  replay. A parent's re-ask therefore always gives each child where it is now.
* The same receipt for the same step, sent again within the replay window (15 min), is
  served from the cache even when the step token has since expired: `next-step` has no
  request id, so the run, the step and the receipt's fingerprint are the key, and an exact
  repeat is the same operation. The token's seal and seat binding are checked first, and
  its expiry only for a request the cache does not answer.
* A `respond` with a side effect (an answer to a wait, which may start children) keeps its
  idempotency: retried with the same `client_request_id`, it gets the stored answer as it
  was, child tokens included, even when a child has moved on since (the client keeps its
  newer tokens). Two such requests that both miss the cache get one answer: the one whose
  write under the request id loses returns what was stored, as a replay; a different
  request under that id is `409`, and a store failure `503` (a retry replays the answer
  recorded for the step).
* **A kept position never goes back.** The step a position follows is a floor for the run's
  high-water mark, in the pre-check and in the atomic claim (the same Lua script reads it in
  Redis), even after the mark itself has expired.
* A store failure (Redis or Lite storage) while reading the mark, looking up an answer or
  recording one is a retryable `503 unavailable`, never `409`: nothing says another receipt
  won the step. Lite's storage tells a claim that lost the step apart from one that failed.
* **Known limit: a store write that fails after the cell has used the bookmark.** The
  answer is a retryable `503`, not `409`: nothing says another receipt won the step. But
  the cell has already moved on, and the gateway recorded nothing, so the answer is lost:
  a retry with the old token gets the cell's stale-bookmark refusal, and a re-ask answers
  `503` while the store holds no position at the cell's bookmark. The only recovery today
  is to cancel the run. Fixing it needs the cell to replay the answer it gave for a
  bookmark it has already used (tracked in #84).
* **Known limits until the cell sends `ended_by` (client or cell) and `ended_at` (the bookmark it ended at):** a cancel that the cell ends while a receipt's step write is still pending seals its proof from the position before that receipt (the late write then gets that record, never a position); and a cancel after an undo approval's timer gets `escalate` (`undo_failed`) replayed, which the gateway cannot tell from an answer's ending, so it answers `409` every time.
* A cancel never forks a finished chain: every ending is the run's one terminal record (see
  **One terminal record per run** above).
* The one known exception: a parent token from before v7, with more than one child it cannot
  name, answers the re-ask `200` without tokens for those children (they are never guessed
  at; the client keeps the child tokens it holds). Such tokens predate this gateway's child
  runs in production, so none exist. A pre-v7 child that is paired also has no spawn
  bookmark, so its re-ask is 503 unless a position at the cell's bookmark is kept.
* A second known exception: the answer that moved a child into a wait for a person is lost.
  Within the replay window (15 min) the client gets it back by sending the step again. Past
  it, no path hands out a token for the wait: `/workflows/active` carries no tokens, and the
  bridge's re-ask lists a waiting child only in `child_states` (`waiting_for_person`), with no
  bookmark. The gateway then says where the child is and gives no token for it; the old step
  token answers nothing. Recovering it needs the cell to send, for each child at a wait on the
  re-ask, its bookmark and the wait itself (as `InternalAwaitHuman`), so the gateway can mint a
  wait token bound to that bookmark and the child's kept position, as it does for a step.
* A third known exception: a child that spawned children of its own (a nested spawn) is not
  at a step, so the bridge's re-ask of its parent names it only in `child_states`, as
  `running`, with no bookmark. The gateway gives no token for it and invents none. If the
  answer carrying that child's own spawn is lost past the replay window, it is not
  recovered through the parent; it fails closed, as a waiting child does. Recovering it
  needs the same cell change: the bookmark of each such child on the re-ask.
* Lite runs no cell spawns, so it keeps no positions and no terminal records. It keeps each run's
  newest token in the seat's storage (docs/LITE-CLOUDFLARE.md).

Not supported: a `sub_flow` spawn as a flow's first decision, at start. The v1 start answer
always carries a step, so it cannot hold a spawn; the gateway answers `502`.

**A stage over a list (`for_each`, Tamma #799) and declared outputs (Tamma #800).** These
fields are optional and pass through unchanged, each within the cell's own bounds. An
answer outside them is the cell's fault (`502`); a request outside them is refused (`400`)
before the cell sees it:

* On a step: `for_each {from_stage, max ≤ 32, mode: sequential, on_error: stop}`,
  `output {report, result_from, rules, local, repair_turns}` and `hash {lock | match, sha256}`.
* On a receipt: `items[] {id, status, reason_code?}` with closed values, at most 32 (an
  empty list stays `[]`); `report {name: enum | count | bool | sha256}`, at most 16; and
  `hashes {name: sha256}`, at most 4.
* On a start: `inputs {name: value}`, at most 16. On a wait: `binds {name, sha256}`, also
  on `/workflows/active`.
* `items`, `report` and `hashes` are bounded by the shared receipt check, on next-step, on
  evaluate and in the pack engine (Full and Lite) alike, with the cell's codes. A value the
  typed parse refuses for being outside a closed set (an item `status` or `reason_code`, a
  negative or fractional count) gets the cell's code too, not a parse error, and so does an
  item that is `null` or has a missing or `null` `id` or `status` (`invalid_items`). Evaluate
  checks any receipt it is given before it looks at what kind of evaluation it is.
* On a step, `output` and `hash` must be ones the cell's own checker would let a flow have:
  `report` 1 to 16 fields, each exactly one of `enum` (1 to 16 different ids), `count`,
  `bool`, `sha256`; `result_from` an enum of the report; `rules` 1 to 8, each one of `eq`,
  `ne`, `gt`, `lte` (a count against a count), `is` (a bool against `true` or `false`), `in`
  (an enum against some of its values); `local` 1 to 16 fields, `sections` and `documents`
  listing 1 to 16 ids, any other with `max_items` 1 to 100 and/or `max_chars` 1 to 10000 (see below); a
  `hash` with exactly one of `lock` and `match`: with `match` always the locked value (a
  SHA-256 in lower-case hex), with `lock` none. With `result_from`, each rule's result is one of
  that enum's values or `failed` (the cell keeps that enum equal to the stage's result set, which
  is not on the step, so the gateway checks against the enum).
* A flow gives each `output.local` field `max_items`, `max_chars` or both. `sections` and
  `documents` are not supported by any client: nothing says what a reply must hold for them, and
  Desktop refuses the step with `unsupported`. The gateway still passes them on, because the cell
  lets a flow have them.
* Desktop has limits on `output` that neither the cell nor the gateway checks. A step past one
  ends with `output_invalid`:
  * It keeps 64 KiB (65536 bytes) of a step's saved output. When the local caps together allow
    more (`max_items`, or 1, times `max_chars`, summed; a field without `max_chars` adds
    nothing), the step is refused before it runs. When a local field is not whole in the saved output, the step fails.
  * `status`, `data`, `files`, `full_json_path` and `data_omitted_inline` cannot be field names
    in `report` or `local`. `summary` can be one in `local` only.
  * A name cannot be in both `report` and `local`.
* Engine 20 (Tamma f7aced72) adds `output.repair_turns`: how often the client may ask the
  model to correct an output that does not fit, 0 to 3 (left out means 1, and only the client
  counts them). The gateway passes it on as the cell sent it and leaves it out when the cell
  does; older cells never send it. A value past 3, or one that is not a whole count, is the
  cell's fault (`502`), and so is `repair_turns` on a fan-out's `output`, which stays `local`
  only.
* The cell's codes reach the client as they are: `400 invalid_items`, `unexpected_items`,
  `missing_inputs`, `invalid_inputs`, `unexpected_inputs`, `invalid_report`,
  `unexpected_report`, `invalid_hashes` and `unexpected_hashes`. A cell's `422
  client_update_required` reaches the client as `422 PROTOCOL.UPDATE_REQUIRED`. `for_each` is
  a capability a client can declare in the header.

**Calls and text the client fills (Tamma #803, engine 9).** Optional fields that pass
through unchanged within the cell's own bounds, as above (`502` for a cell answer outside
them, `400` with the cell's code for a client value outside them):

* On a step: `brief_fill {fill}`, the brief as a template, and `after_calls`, 1 to 4: how
  many of the last calls the client makes after the model's turn. As the cell has it, those
  calls come after a `provider_turn`, are each a `verify_gate`, `git_action`,
  `tracker_action`, `hygiene_action` or `project_probe`, and a step with `for_each` has
  none. A `tracker_action` call may carry `params`: at most 8, each name an id, each value a
  bool, a literal text, `{fill}`, or a list of 1 to 16 of those texts and fills. A literal
  text (on its own or in a list) is 1 to 4000 UTF-16 units, as the cell counts it, and may
  hold line breaks and tabs but no other control character. The cell lets BEL, DEL or
  U+0085 through; the gateway refuses them on purpose, as the text goes to a tracker.
* A template (`{fill}`) is checked as the cell checks it: at most 4000 UTF-16 units (1000
  for `question_fill`), at least one placeholder `{stage.field}` or `{input.field}` (the
  stage part may hold dots, the field is a result name), and no other brace. The cell has
  no rule on control characters, so neither has the gateway. Which names and values a key takes is the
  activity catalog's data, which the cell checks; the gateway codes none of it.
* On a wait (also on `/workflows/active`): `question_fill {fill}`,
  `questions_from {stage, field, dedupe?}`, `reads_stages` (1 to 8 different stage ids) and
  `answer_stays_local` (a bool: the client keeps a free-text answer on the computer).
  Templates go out unfilled; only the client fills them, on its own computer.
* On a receipt: `calls [{id, status}]`, at most 4 with ids `call-0`, `call-1`, … each once
  and `status` one of `done`, `needs_approval`, `denied`, `failed`, `skipped`, `unknown`
  (`400 invalid_calls`, in the shared receipt check, a `null` call or a `null` id or status
  included; a call without an `id` or `status` key the cell cannot read, so it is the generic
  invalid-body answer); and `reason_code`, one of
  `fill_too_long` and `missing_stage_output` (`400 invalid_reason_code`).
* On respond: `reason_code`, one of the same two, instead of `choice`, when the client could
  not show the wait. Never with `choice`, `answer` or `resume_state` (`400`).
* `not_delivered` may carry `body: {reason_code: undo_failed}` when the undo after a refused
  push, pull request or merge failed; the client sees it as the summary's `reason_code`.
  Without a failed undo there is no body and no `reason_code`.
* A refused delivery in a child flow ends every flow above it as `not_delivered` (the cell
  decides this; the gateway passes it on). The cell counts a child's `not_delivered` as not
  completed, so the gateway seals the child's proof as `escalated` and the parent's fan-in
  claims it so (a claim of `completed` is refused). A root run's `not_delivered` reads
  completed, as before.
* The cell's `400 unexpected_calls`, `invalid_calls`, `invalid_reason_code` and
  `unexpected_reason_code` reach the client unchanged. A flow that uses any of these needs
  the capability `calls_and_fill`, which a client can declare in the header; without it the
  cell answers `422 client_update_required` (`PROTOCOL.UPDATE_REQUIRED`).
* Lite's pack engine has no step with `after_calls` and no text to fill, so it refuses what a
  client sends for them with the cell's codes: a receipt's `calls` (`unexpected_calls`) and
  `reason_code` (`invalid_reason_code`), on advance and on evaluate alike, and a respond's
  `reason_code` (`unexpected_reason_code`). Lite runs flows with children only on protocol v1, which has no
  `not_delivered`, so the child refusal rule does not arise there.

**Seats and the next flow (Tamma #805, engine 10).** Optional fields that pass through
unchanged within the cell's own bounds, as above (`502` for a cell answer outside them, `400`
with the cell's code for a client value outside them):

* On a review step (`review_vote: true`): `seats`, 1 to 6 different canonical roles, and
  `pass`, `majority` or `all`, always together. The client runs the review once per role, each
  on its own, and sends one receipt. Which roles sit is the flow's data; the gateway checks
  only the shape. A step with one and not the other, no seats or more than six, a role twice,
  a legacy role, or seats on a step that is not a review is `502`.
* On a receipt: `votes {approved, rejected, undecided}`, all three, whole numbers the cell
  reads as 32-bit integers, sent with `result` (`approved` or `rejected`). The shared receipt
  check refuses a count below zero or more than six in all with `400 invalid_votes`, on
  next-step and on evaluate; the cell checks them against the step's own seats
  (`invalid_votes`) and refuses them on a step without seats (`unexpected_votes`). Both codes
  reach the client unchanged. `majority` is more than half of all seats, not of the votes
  cast; the cell decides, and a `result` the votes do not bear out fails the stage as
  `votes_invalid`, which reaches the client as an escalation's or a wait's `reason_code`.
* On `complete`: `body.next_flow {workflow_id, version}`, a flow the client may offer the
  person next, on the version the run pinned at its start (a flow id of at most 64
  characters and an exact `x.y.z`, as the cell makes them; anything else is `502`). It reaches
  the client as the run summary's `next_flow`; without one there is none. Nothing starts it:
  the client may offer it, and a start takes the newest version, so the version is
  information. It is not `next_workflow_id`, which a client may act on by itself. Only a
  `v2` run gets the complete body, as for the other body fields. Only a root run is offered
  one: the cell drops it below one, so a child's `complete` with `next_flow` is `502`, and so
  is a `next_flow` that is not an object (a list of its two values, say).
* A flow with seats, or one it starts, needs the start capability `seats`, which a client can
  declare in the header; without it the cell answers `422 client_update_required`
  (`PROTOCOL.UPDATE_REQUIRED`). `next_flow` needs no capability: an older client only misses
  the offer.
* Lite's pack engine has no review with seats, no capability check to make and no next flow.
  It refuses `votes` with the cell's code for a step without seats (`unexpected_votes`, after
  the shared bounds check), on next-step and on evaluate alike, as it refuses `calls` and
  `reason_code`.

**A flow per target (Tamma #806, engine 11).** A `sub_flow` stage with `for_each` starts one
child flow per target an earlier stage listed, one at a time or all at once. The same rules
as above: `502` for a cell answer outside the cell's bounds, `400` with the cell's code for a
client value outside them.

* A step that lists the targets has `count_targets: true` (never `false`), and its receipt
  says how many in `targets`, 0 to 1,000,000. When an ordinary child flow makes the list, its
  spawn answer (no `for_each`) carries `count_targets` and the fan-in's receipt says how
  many; a flow per target never counts. The shared receipt check refuses any other
  number with `400 invalid_targets`, on next-step and on evaluate; the cell refuses `targets`
  where nothing asked for them (`unexpected_targets`). Zero targets, or more than the stage's
  `max`, is not a `400`: the stage fails as `no_targets` or `too_many_items`, which reach the
  client as an escalation's or a wait's `reason_code`.
* The spawn answer carries `for_each` (`max` 1 to 8, `mode` `sequential` or `parallel`,
  `on_error` `stop` or `continue`) and an `output` with `local` caps only, never
  `count_targets` (only the ordinary child that makes the list counts). Each child, and each
  `child_states` entry, names its `target` (`target-0` up, below `max`, one child per target).
  `child_states` lists every child of the round, ended ones too, as `ended`; the bridge builds
  both lists from the same records, so each child at a step is listed once and is `running`
  there. A sequential stage names one child per answer; a round that starts again names only
  the targets left (`target-1` and `target-4`, say). Any answer that lists a child at a step
  twice is `502`, with or without `for_each`. Without `for_each` there
  is no `target`, no `ended` and no `output`. A step's own `for_each` stays `sequential` and
  `stop` (`max` up to 32). Anything else is `502`.
* A child's `inputs` may hold `index` (its target's number) and `count` (how many targets),
  in digits, when the child flow declares them: the cell gives them, the parent's flow may
  not, so they come on top of the parent's 16. A value that is not the child's own is `502`.
* Child ids are the gateway's own, as for any `sub_flow` child: derived from the parent's run
  id and the cell's instance id (the cell's instance id carries the target). Every child the
  answer names, ended ones included, is one the parent waits for; the fan-in brings each
  one's completion proof, and its receipt has `items`, one per child of the answer. The cell
  builds the stage's result from its own record of each child and takes one thing from the
  client: `merge_conflict` (with `failed`), for a child that completed whose part could not
  be brought together with the others. The gateway passes the items on; the cell checks them
  (`400 invalid_items`, and `409 child_outcome_mismatch` when an item does not fit how its
  child ended, which reaches the client as `conflict: child_outcome_mismatch`).
* The fan-in of a sequential round answers the next child at the same stage. The parent then
  waits for that child alone, so a proof from the round before is refused.
* Active runs keep each child state's `target` and list ended children, named by the client's
  run ids; a run whose states the cell could not have made is not shown.
* A flow that runs a flow per target, or one it starts, needs the start capability
  `for_each_flows`, which a client can declare in the header; without it the cell answers
  `422 client_update_required` (`PROTOCOL.UPDATE_REQUIRED`).
* Lite's pack engine runs no such stage. It refuses `targets` with the cell's code for a step
  that asked for none (`unexpected_targets`, after the shared bounds check) and an item with
  `merge_conflict` with `invalid_items`, on next-step and on evaluate alike.

**Stage prompts (Tamma engine 13).** A step may carry the prompt it runs with, on the step body
next to `stage_id` and `brief`, left out when the stage names none:
`"prompt": {"parts": [{"source": "role", "role": "security", "text": "…"}, {"source": "action",
"role": "security", "action": "threat-model", "text": "…"}, {"source": "step", "text": "…"}]}`.

* The parts arrive in their final order. The gateway passes them on unchanged: never reordered,
  filled or trimmed. `{{name}}` placeholders go out unfilled, as with `brief_fill`; `brief`
  stays as it is.
* `source` is `role` (with `role`), `action` (with `role` and `action`) or `step` (with
  neither); any other combination or key does not decode. Names are 1 to 64 characters of
  `a`-`z`, `0`-`9`, `-` and `_`. There are 1 to 8 parts, each `text` 1 byte to 64 KiB of UTF-8 (never empty)
  and all together at most 128 KiB (`limits::MAX_PROMPT_*`). A cell answer outside these is
  `502`, as `labels` and `reads_stages` are; the gateway never logs names or texts.
* A cell answer may be up to `MAX_CELL_ANSWER_BYTES`, 11,984,896 bytes (about 11.4 MiB): for each
  of a spawn's 8 children, a prompt at 128 KiB escaped six bytes a byte, and a brief (32,000
  characters) and 32 acceptance checks (512 characters each) escaped twelve bytes a character
  (outside the BMP, as two `\uXXXX`), plus 1 MiB for everything else. The catalog keeps its
  own 4 MiB bound. The gateway keeps its own answer for a replay (serde_json, which escapes
  only control characters): the largest spawn keeps 1,451,149 bytes (about 1.4 MiB) of
  ordinary text, and 7,855,223 bytes (about 7.5 MiB) when every prompt byte is a control
  character and the briefs and checks lie outside the BMP.
* `prompt`, its parts and the reason code are read from JSON objects and strings only: never
  from positional arrays, a numeric `source` or an object naming a code. An explicit
  `"prompt": null` is refused (`502`), never read as left out.
* A client that cannot use the prompt sends a `failed` receipt with `reason_code`
  `prompt.template_invalid` (with the dot). The gateway passes it to the cell unchanged on
  next-step and evaluate and does not ask whether the step had a prompt: the cell judges. A
  respond's `reason_code` takes the same closed set and goes to the cell too.
* Clients declare the start capability `stage_prompts`, in the body or the header; it reaches
  the cell on a start and on the catalog request.
* Lite's pack engine has no prompts: it refuses the code as every `reason_code`
  (`invalid_reason_code` on a receipt, `unexpected_reason_code` on a respond).

**Calls on an earlier stage's list (Tamma engine 14).** A `tracker_action` param may be
`{"from": "<stage_id>.<field>"}` instead of a literal or a `fill`:
`{"type": "tracker_action", "action": "tracker.issue.create", "params": {"items": {"from":
"draft_issues.issues"}}}`. It means the list at that field of the stage's reply, which only the
client has; the cell and the gateway never see what is in it.

* The gateway splits the path at the last dot, as the cell does and as it reads `{stage.field}`
  placeholders: the stage is a stage id (`is_valid_id`, which may hold dots, as a
  `reads_stages` entry may), the field a result name (`receipt_result_ok`). Neither side may be
  empty. The cell checks that the stage is one the step reads.
* Anything else is `502`, as any param out of bounds: another key next to `from`, a `from` that
  is not such a text, or a `from` inside a list. The gateway passes the call on unchanged and
  never logs the path.
* A cell answer that names any key twice, at any depth (such as two `from` in one param), is
  `502` too, read from the raw bytes before the typed decode: a decode keeps only the last one.
* Clients declare the start capability `data_calls`, in the body or the header; it reaches the
  cell on a start and on the catalog request.
* Lite's pack engine has no data calls: it refuses every `tracker_action` when a pack loads
  ("exact call not available in Lite flows"), so a `from` never reaches a Lite run.

**Release publish (Tamma engine 16).** The call `git.release.publish` is a `tracker_action`
with engine 14 params (`{"items": {"from": "draft_release.releases"}}`, made up), so the wire
shape does not change: the gateway bounds it as any `tracker_action`, checks no action name,
and passes it on unchanged.

* Clients declare the start capability `release_publish` **in addition to** `data_calls`:
  the call's params are a data call. A flow with the call, or a child flow it starts, needs
  both; a client that declares only `release_publish` gets `422 client_update_required` on a
  start, and its catalog leaves the flow out.
* On a start either capability may come in the body or the `x-tamma-client-capabilities`
  header. The catalog request (`GET /v1/workflows/catalog`) has no body, so it negotiates
  through the header only; both reach the cell there too.
* Lite refuses it at pack load, as every `tracker_action`.

**Read-only steps (Tamma engine 17).** A step may say `read_only: true`, on the step body next
to `review_vote`: the client refuses every action above a read in the model's turn (the calls
counted by `after_calls` are the flow's own and keep their rules). It is only ever `true` and
left out otherwise, so every other step is byte for byte what it was.

* The gateway passes it on unchanged, never dropped: on next-step, on a start's first step,
  on respond and on a child's first step in a spawn. `/v1/workflows/active` carries no step.
  A cell that sends `read_only: false` is at fault (`502 CELL.UPSTREAM_ERROR`), as with
  `count_targets`.
* Clients that keep to it declare the start capability `read_only_steps`. A flow with such a
  step, or a child flow with one, gets `422 client_update_required` for a client without it,
  and its catalog leaves the flow out. On a start it may come in the body or the
  `x-tamma-client-capabilities` header; the catalog request negotiates through the header
  only, and it reaches the cell there too.
* **Continued runs.** The cell checks capabilities only at start; next-step and respond
  carry none to it. The gateway checks them, twice:
  * **Up front, from the token.** A start's declared `SEALED_STEP_CAPABILITIES`
    (`read_only_steps`, `pr_delivery`, `preview_teardown`, `local_flows`) are sealed into its
    run claims (bits 3-6 of the v5 flags byte; no new token version: gateways before it read
    that byte by its own bits and ignore these, and a run that keeps none is the same bytes as
    before). Children inherit them. A next-step, answer or resume whose
    `x-tamma-client-capabilities` header lacks one is refused before the idempotency store,
    the high-water mark, abuse signals or the cell are touched.
  * **On the step, as the second line.** Each answer handed out is checked against
    `STEP_CAPABILITY_RULES` (step feature → capability; engine 17: `read_only: true` →
    `read_only_steps`; engine 18: `merge_pull_request` and `forge.pr.checks.wait` →
    `pr_delivery`, `preview.teardown` → `preview_teardown`; engine 19: `local_flow.run` by its
    `params.flow`, `run.worktrees.prepare` → `local_flows`; a step needs every capability any
    of its calls needs) and this request's header. This is what covers runs that kept nothing
    (tokens from before the up-front check, or re-sealed by a gateway without it during a
    rolling deploy). The answer is stored first, as any answer, and every replay is checked
    again; the cell has already applied the receipt or answer, so the run is recoverable only
    within the replay window (`IDEMPOTENCY_TTL_MS`, 15 minutes). An answer whose stored bytes
    do not read back as a next-step answer is never sent unchecked (`500`).
  * Both refuse with `422 PROTOCOL.UPDATE_REQUIRED`, message
    `step_needs_client_update: … update Tamma Desktop` (`CoreError::StepNeedsClientUpdate`),
    and `missing_capability` in the error body (an optional `BrainError` field, as
    `needs_gateway`; left out when no capability names the step).
    `/v1/workflows/active` carries no step.
* Lite's pack engine makes no read-only steps.

**Pull request delivery and preview teardown (Tamma engine 18).** Three new calls, passed on
unchanged (the gateway checks no action name):

* `{"type": "git_action", "action_key": "merge_pull_request"}`, with no other field: the
  client merges the run's own pull request at the head that was checked.
* `tracker_action` `forge.pr.checks.wait`, optional params `pr` (a text, a whole number or a
  fill) and `deadline_minutes` (a whole number). Its receipt's `result` is `passed`,
  `checks_failed` or `still_running`; a pull request without checks is `passed` with
  `notes: no_checks`. From engine 18 a param may be a whole number (a JSON integer of 0 or
  more; the cell checks each key's range); a fraction, a negative number or a number in a
  list is the cell's fault (`502`).
* `tracker_action` `preview.teardown`, param `environment_id` (always a fill).
* Capabilities: `pr_delivery` for the first two, `preview_teardown` for the third. Both are
  header-negotiable, reach the cell on a start and on the catalog, and are in
  `STEP_CAPABILITY_RULES`, so a continued run's step with such a call is held back from a
  client that does not declare its capability.

**Shared local flows (Tamma engine 19).** `tracker_action` `local_flow.run` runs a small
shared flow of the client, with no model turn: `params.flow` is a literal id
(`run.worktrees.prepare`), next to that flow's own params (`repository`, always a fill). The
gateway passes it on unchanged; its params need no new rule. Each shared flow has its own
capability (`local_flows` for `run.worktrees.prepare`). The hold-back table keys this action
on `params.flow` (`STEP_PARAM_KEYED_ACTIONS`): a flow no row names, a missing `flow` or one
that is not a text is held back from every client, since the gateway cannot say what it
needs.

**Assumptions and marked answers (Tamma engine 20).** Two additions, neither engine-gated in
the gateway (an engine 19 cell sends no `assumptions` and ignores a key it does not read):

* `assumptions` (#862), what Tamma chose where nobody stated a preference, passes on
  both ways, unchanged by value (key order is not kept). To the cell: on a start's `issue`,
  a next-step's `receipt`, and `evaluate`'s `issue` and `receipt`, as raw JSON of any shape,
  never refused. The cell's reader normalises it, so only the size is capped: serialized, at
  most `MAX_CLIENT_ASSUMPTIONS_BYTES` (96 KiB, in bytes, so the cell's character caps fit in
  any script). A longer list first loses each item too large to fit even alone with the
  closing note, then the items whose `keeps_existing` is exactly `true`, then the others,
  each last first, and ends with one item saying how many were left out
  (`about: "assumptions left out"`, `keeps_existing: false`, so the person is asked), all
  within the cap. A non-list over the cap is dropped. Only counts and sizes are logged.
  To the client: on an `await_human` body (at the level of the wait, **never inside a question object**: Desktop 0.1.70 refuses any key there but `id`,
  `text` and `options`), its replay and `/v1/workflows/active`, and on a `complete` body.
  Items are `Assumption` (`description`, `about`, `chose`, `keeps_existing`, `why`, `ask_id`,
  `changes`, and unknown keys kept as they are), bounded by `assumptions_bounded`, the cell's
  `DesktopAssumptions` caps (16 items, `about` 120 characters, other texts 300). A cell list
  over them is `502 CELL.UPSTREAM_ERROR`, as an oversized question is. Unknown keys never
  are: past 8 keys or 2 KiB together the surplus is dropped, last first in key order
  (`Assumption::trim_extra`).
  Never logged; not in the run token; absent, every body is byte for byte as before. The cell's child results carry their lists
  inside the cell; the gateway forwards only verified child instance ids at fan-in, as before.
  The author of each answer and requested change is the cell's reading of `respond`'s
  `answered_by`, which the gateway forwards as sent.
* A run's history that cannot be read (#869): the cell's `events` answers are `200` with
  `history_incomplete: true` (left out when false). Until the cell replaces the unreadable
  list, `events` is empty; then the new list starts with a `run.history_incomplete` event.
  The gateway passes the flag and the events on unchanged, on v2 and v1, with an empty list
  too. A cell from before #869 answers such a read with `200`, an empty list and no flag,
  until the run's next event (checked on `bb8d481` by `real_cell_rollback`).
* The client capability `marked_answers` (#861): only an option marked `orchestrator: true`
  may be picked with `answered_by: auto`, and `abort` only by the person. The cell enforces
  it from engine 20 (Tam-ma/tamma#867); an older cell gets it forwarded and ignores it.
  It is known and header-negotiable, so it reaches the cell on a start and on the
  catalog. The cell reads it at start only, so it is not one of `SEALED_STEP_CAPABILITIES`:
  no token bit, no up-front refusal.

**Tamma engine 21 (a24fdbf5: #871, #872, #874, #876).**

* `git_action` may carry `params`, as a `tracker_action`'s, for a key that has some without a
  field of its own (`git.branch.delete.local`: `items`). The gateway bounds them as a
  `tracker_action`'s, and a param named `base_ref` or `allow_detached` is the cell's fault
  (`502`). `forge_action {action, params}` is a new call type (`forge.pr.comment`,
  `forge.pr.review.comment`), bounded the same way; it may be one of `after_calls`.
* Each of those calls has its own capability: `git_branch_delete_local`, `forge_pr_comment`,
  `forge_pr_review_comment`. The cell refuses a flow with one for a client without it and its
  catalog leaves it out; on next-step and respond the gateway holds the step back
  (`STEP_CAPABILITY_RULES`), and a `forge_action` with an action no row names is held back
  from every client (`StepLack::UnknownCall`). They are not `SEALED_STEP_CAPABILITIES`: the
  token's four bits for those are all used, so only the step check covers them. The same
  keys as a `tracker_action`, from a flow before engine 21, are as they were.
* A `red_review` receipt of `desktop-coding` may say `coding.red_change_repeat:
  "criterion_backed"` (only with `review_approved: false`); `coding` passes to the cell as
  sent. A root run then waits with `kind: escalation`, `reason_code: red_tests_edited`
  (`restore_red_tests`, `approve_red_edit`, `abort`, none marked for the Orchestrator).
* The client capability `red_tests_edited` (#876): the person can answer that question also
  about a change to the red tests nobody explained; a client without it is asked
  `retries_exhausted` or `blocked` there. Known and header-negotiable, forwarded as sent and
  never added, read by the cell at start only, so not sealed. The wait is the person's
  alone: the cell answers any answer that is not `answered_by: user` with `400
  approval_requires_user` (`OnlyAPersonAnswers`), and so does the gateway, before it asks the
  cell, since a cell from before engine 21 that takes the run on (a rollback) has no such
  rule. The run token of a run at such a wait keeps the wait's id and `reason_code` for this
  (`PendingWait::of_cell`); at any other wait it keeps nothing, so every other token is as it
  was (`only_the_person_answers` decides both). The kept wait counts only while the run is at
  the wait it names, so one an older gateway carried along refuses nothing. A token without
  it leaves the answer to the cell. A resume never answers a wait.
* **Rolling back with a run at that wait.** By its source, bb8d481 (engine 16) knows neither
  `restore_red_tests` nor `approve_red_edit`: it takes the person's answer and ends the run
  (`escalate red_tests_edited`) on both, as on `abort`. The production `desktop-coding` flow
  declares engine `>=1`, so bb8d481 does not refuse the run; see the rollback section of
  `docs/HETZNER-DEPLOYMENT.md`.
* `ended_by_cell` on an answer with an ending: see "One terminal record per run" above.
* `503 subflow_unavailable` carries the reason `flow_unavailable` carries, and the gateway
  reads it the same way: on a start, `not_in_store` or `no_valid_version` is `409
  WORKFLOW.NOT_AVAILABLE`. Where it stays a `503 CELL.UNAVAILABLE`, the client's error body
  carries the `reason` too, if it is one the gateway knows.
* CI's real-cell check runs these on every cell from engine 21 on (engine 21 itself was
  never deployed; until `live sha-b1bd00b` left the matrix, with the upgrade and rollback checks
  from bb8d481), over made-up flows only
  (`tests/cell-contract/flows`: `tidy-branches`, `answer-reviews`, `short-hold`, and made-up
  `desktop-coding` runs): each call held back from a request without its capability and
  delivered with it, a late answer after a cancel and a resume after a wait the cell's timer
  ended (`short-hold` routes it to an ending of its own, `unanswered`, which only
  `ended_by_cell` marks as the cell's; the same bytes as the run's one record), and the
  `red_tests_edited` question for a client that declares it and the older questions for one
  that does not. The rollback check leaves runs of these on the new cells (at a call, at
  `red_tests_edited`, cancelled, ended by the timer) and checks them on bb8d481 and on the
  new cells again.

**Tamma engine 22 (b1bd00b5: #875, #877, #878, #880, #887).**

* The client capabilities `refusal_dispute` and `refusal_flows` are known and
  header-negotiable, forwarded as sent and never added. Unlike every other, they reach the
  cell on **next-step and respond** too (`capabilities`, `capabilities_for_cell`): the cell
  switches a run's disputes off when a request does not list them. So a request that declares
  nothing sends an empty list, which says so; a missing list would keep what the run has. Two
  kinds of request send none, because the cell would take it as said about another run: one
  for a child run that is not `desktop-coding`, and any for a run that waits for its
  children, unless it waits for a refusal's flow. They are not sealed: what the token kept
  could only hide that the client gave them up.
* `refusal` on a step, the call `verify_refusal`, the wait `refusal_disputed`,
  `measured_failure` on a wait and a spawn at `refusal_flow` reach only a client whose request
  declares the capability (`422` otherwise). The active list always has the run, and a refusal's
  flow as its child; without the capability it leaves out the wait `refusal_disputed` and
  `measured_failure`. `refusal`, `dispute`
  and `verification` on a receipt, `coding.measured_seq` and a start's `measured_failure` go to
  the cell from any client, and the cell judges them. Their text is never logged
  (`tests/refusal_logs.rs`).
* A `filed_issue` receipt forwards `number`, `reused` and `doc_location` to the cell. An unusable
  value counts as absent, and the field is not part of what makes a repeated receipt the same. The
  gateway logs up to 16 sanitized names of unrecognized receipt fields.
* When a request ends a dispute, the cell answers a resume with the run's next step
  (`moved_by_resume`), not with the wait or step it was at.
* A child at `refusal_flow` is one of the two flows, with codes the gateway knows as inputs
  (`refusal_flow_inputs_ok`). Anything else is the cell's fault (`502`), and only the field is
  logged. It can come as the answer to `respond`, also on a child run, within the usual depth.
* **No token seal for `refusal_disputed`**, unlike `red_tests_edited`. The cell enforces the
  person's options on every path (`AutomaticAnswers.Allows`). A rollback cannot get round it:
  only a flow version with `refusalRoutes` has disputes (`DesktopCodingPolicy.DisputesOn`), the
  validator refuses such a version below engine 22 (`BrainEngine.Introduced`), and the run is
  pinned to that number, so an older cell answers everything about it `409 needs_newer_cell`
  and changes nothing. The run tokens are as in engine 21, byte for byte.
* #880 (an automatic answer starts no limit over) is counted in the cell, and its answers are
  shapes the gateway already passes on. #887 is the cell's alone.
* CI's real-cell check runs these on cells built from b1bd00b5 until the matrix
  entry "live sha-b1bd00b" left; every later cell runs them too.
  `review-changes` has a call stage named `review`. The disputes need a `desktop-coding`
  version with `refusalRoutes`, so they run last, on a second index of the test's store
  (`tests/cell-contract/flows-next`, `real_cell_disputes`): every check before runs the flows
  all cell versions share. Its rollback leg leaves runs at `verify_refusal`, at
  `refusal_disputed` and at a refusal's flow for bb8d481.

**Tamma engine 23 (4f6b6f94: #888, #889).**

* `tool_sha256` on a fact of a `verification`: which tool was missing, as 64 lowercase hex
  digits, on the facts `command_not_found` and `check_unavailable`. It goes to the cell as
  sent and is never logged (`tests/refusal_logs.rs`). The gateway does not check it: the cell
  counts a malformed one, or one on another fact, as absent and takes the receipt, so a `400`
  here would be stricter than the cell. A value that is no string is a `400` in both. Cells of
  engine 22 ignore the field, so the gateway may pass it on before the cells move.
* **`x-tamma-gateway-capabilities: refusal_tool_hash`.** A gateway from before #889 refuses a
  receipt with `tool_sha256` (`400`), so a client must know which gateway it talks to. Every
  answer under `/v1/workflows/` lists what the gateway answering now takes
  (`GATEWAY_CAPABILITIES` in `crates/tamma-brain-protocol/src/v1.rs`). The outermost layer of
  the router adds it (`list_capabilities`), so errors, replays, timeouts and unknown routes
  have it too; no stored answer and no body does. It says nothing about the cells. The tunnel
  and the edge router pass it on unchanged. The router's own answers (when it cannot reach the
  gateway) and Lite's do not have it: Lite refuses every `verification`.
* What the cell does with it: once an agent has said that a tool can be used (the flow
  `tool-availability` ended `available` or `alternative` with no person's answer), and the same
  tool is missing again in the same run, the flow does not start again. The cell asks
  `refusal_disputed` with no option marked for the Orchestrator, and notes
  `refusal.flow_skipped`.
* `accepted_open_findings` on an answer with an ending: the ids of the stages where a person
  went on, or finished, with something found still open. The client gets it beside `decision`,
  whatever the ending, a cancel's included. It is part of the run's one terminal record, so
  every replay has it. The gateway passes on 1 to 64 different stage ids. It leaves any other
  value out, with a warning that names no content, and keeps the ending; so also a list beside
  a step.
* **No new client capability.** Both person-only choices are options of ordinary waits: the
  ask of a catalog flow (`accepts_open_findings`), and the question in `tool-availability` whose
  answer ends that flow with `install_requested`. `install_requested` is an outcome of that
  flow, not an option of `refusal_disputed`; the coding run is told of it in its next brief. The
  cell never marks such an option for the Orchestrator and answers anyone but the person `400
  approval_requires_user`.
* **No token seal either.** `accepts_open_findings` needs a flow of engine 23 (the validator
  refuses it below), and the rules about a missing tool are on only for a `desktop-coding`
  version that itself needs engine 23. Such runs are pinned to it, so an older cell answers
  everything about them `409 needs_newer_cell` and changes nothing.
* CI's real-cell check runs these, and `run_unreadable` below, in `real_cell_disputes`
  (`real_engine23.rs`), on the flows of `flows-next` that need engine 23: `desktop-coding`
  1.2.0, `tool-availability` 1.1.0 and `accept-findings`. Its rollback leg leaves runs at both
  person-only choices for b1bd00b5, starts a `desktop-coding` run there whose client already
  sends `tool_sha256`, and takes them all on again.

**Tamma engine 24 (314d8b44: #891, #892, #893).**

* `approves: true` on a wait's option: picking it approves the action the wait asks about. The
  cell marks a gate's choice that goes on, when the gate names a `human_approval_action`;
  that gate's `approve` when it has no choices; `approve` before a step that needs an approval
  or at a step's missing one; and `approve` at a coded flow's `action_approval` or
  `plan_decision`. It is left out everywhere else, and left out means not an approval.
* `accepts_action_outcomes: ["nothing_to_do"]` on the step of a stage whose `call` is a commit,
  in every flow version, with or without a route for it (not with `for_each`, and not when the
  stage declares a result of that name). The receipt `nothing_to_do` takes the
  stage's route of that name (engine 24), or is a failure with the reason
  `git_action.nothing_to_commit`. It never counts as done.
* #891: a run never starts a flow above the engine its caller declares. A version whose
  `sub_flow` or `next_flow` pins such a flow is skipped. A version named in `requires.flows`
  only, also an exact one, is itself left out. The made-up flows of the contract test keep to that.
* No new client capability. The gateway takes both since #137 and #138.
* CI's real-cell check runs these in `real_cell_disputes` (`real_engine24.rs`), on `commit-plain`
  and `commit-notes` of `flows-next`. Its rollback leg leaves runs with both fields stored for
  4f6b6f94, and takes them all on again.

**Tamma engine 25 (cc645aa0: #896, requirements without a limit on question rounds).** The gateway
takes this since #142, before the cells move; a cell of engine 24 ignores both.

* `settled_by` on `requirements` of an `ask` receipt: `answers` or `left_to_tamma`. The gateway
  drops any other value and takes the receipt, so an unknown value reaches the cell as missing,
  never as settled. It is a claim of the client that no server can check; when `answers` may be
  sent is contract (DESKTOP-CLIENT.md, "Requirements runs"). `x-tamma-gateway-capabilities`
  lists `requirements_settled_by`.
* The client capability `requirements_settled_by`, known and header-negotiable, so it reaches
  the cell on a start and on the catalog. A `desktop-requirements` version with
  `untilAnswered: true` needs it. For a client without it the cell takes the newest version that
  does not need it. No other need of a flow does that. The cell reads it at start only, so it is
  not one of `SEALED_STEP_CAPABILITIES`.
* An automatic answer that changes nothing keeps the same wait open, with the same `wait_id`. The
  run token is a new one.
* CI's real-cell check runs these in `real_cell_disputes` (`real_engine25.rs`), on
  `desktop-requirements` 1.1.0 of `flows-next`. Its rollback leg leaves a run of it for 314d8b44,
  which refuses it (`needs_newer_cell`). A client that declares the capability there gets 1.0.0, and
  `settled_by` changes nothing.

**Taking a flow version back.** A published file never changes, so a version is taken back by a
later index. A cell knows two ways, and takes either at its next look at the store
(`TAMMA_BRAIN_FLOWS_REFRESH_MINUTES`: 5 by default, 1 in our deploy), without a restart:

* A new version with the content of the older one. The flows repo does this, and says so in
  `tamma:rollbackOf`; to a running cell it is a newer version like any other. New starts get it.
* The older version as the flow's `active` one again. A cell uses no version above `active`.

A run that is open stays on the version it started on: it finishes, or is cancelled, as before.
`"enabled": false` is not a way back: it switches off every version of the flow. CI checks both ways
on running cells, with open runs of 1.1.0 (`real_way_back.rs`, `flows-back`).

**Tamma bf98df12 (still engine 25: #898, #901).** Nothing on the wire is new. The built-in Desktop flows
ask the person where a loop started again or went round, and a run that waits for a person is kept
until the answer or a cancel, whatever flow it is of.

**Tamma c9dc5e4a (still engine 25: #900, #902, #903, #904).** Runs of the built-in Desktop flows started
on it ask the person about a denied commit and send a failed verification back to the developer. It
also has the calls to list and cancel open runs, to report a step that waits for a person, and to go
on after a lost answer; the gateway uses each from its own change on.

**Tamma 6ddd6c0f (still engine 25: #905, #907).** Every wait of the built-in Desktop flows says
`purpose`, and an option that stands for an action says its `action_key`; the gateway passes both on
since #153. An automatic `escalate` no longer ends a run: the same question stays open and is the
person's.

**Tamma 7b9904a1 (engine 27: #908, #909, #913, #916, #918, #912).**
- `#908`: `/workflows/continue` also answers for an issue cycle that waits for its subtasks.
- `#909` (engine 26): "Change something first" at an approval (`approval_changes`, below), supported by today's gateway since #157.
- `#913`: automatic retry limits keep existing counts and `same_result_after_answer` hands over to the person (gateway #164 skips caching the handover on `client_request_id`).
- `#916`: durable per-instance claim fence, and going on after an interrupted resume (`TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true`, set by whole-pool moves).
- `#918`: direction document `sha256` marker on stuck `desktop-coding`/`desktop-debug` review loops (gateway #168).
- `#912` (engine 27): durable temporary-error retry (`temporary_error_retry`). Today's gateway does not declare or forward `temporary_error_retry` yet, so runs keep today's behaviour until the gateway adopts it.

**Tamma `release/engine-29` (engine 29: #933, #934, #935, #938, #939; engine 28 is not moved).**
- `#933`: answers to review questions; covered by the engine's own tests. An app needs no change.
- `#934` (feature floor engine 28): verify steps announce `accepts_checks_absent` (`["build", "lint"]`) and accept `checks_absent` for checks a project does not define (`400 invalid_checks_absent` on unknown names).
- `#935`: `desktop-debug` runs for clients declaring `settle_choices` advance from exhausted `settle` without votes to `settle_orchestrator` (`review_settle_person`).
- `#938`: stage-level `action.outcome` is recorded (omitting `action_key`) when a step asks for `action_outcome` without a declared action call (`desktop-issue-cycle`/`sync`).
- `#939`: `delivers_changes` in catalog and start answers means landing code in the repository (`desktop-issue-cycle`: `true`; `desktop-triage` and reading flows with `git_read`/`forge_read`/`web`: `false`).

**Tamma engine 26 ("Change something first").** The gateway takes this before the cells move; a cell
of engine 25 ignores it and offers no such option. What a client does is in DESKTOP-CLIENT.md
(`approval_changes`).

* The client capability `approval_changes`, known and header-negotiable. The cell decides at start
  whether the run has it, and pins such a run to engine 26, since an older cell would take the
  choice `request_changes` for a "no".
* `approval_changes: true|false` on each next-step, respond and continue to a cell: whether this
  request declares it. A run that has it answers `false` with `422 client_update_required` before it
  takes anything. It is a field of its own because `capabilities` is left out for most child
  runs and for a waiting parent (there the cell would end a dispute of another run), and the run
  token has no bit left for `SEALED_STEP_CAPABILITIES`. A gateway from before it says nothing, and the run goes on.
* `rework` (`reason`, `wait_id`: two ids) on a step, and `request_changes` on an `action_approval`: held
  back from a client that does not declare the capability, also on a replayed answer that never
  reaches the cell. The list of active runs leaves the wait out for it.
* `changed` on a receipt, until now of `sync` alone, also of the stages that do the work
  (`WORK_STAGES`). Never in a triage or repo run.

**Only known capabilities reach a cell.** The gateway sends a cell, on a start and on the
catalog request, only the client's capabilities that it knows itself (`KNOWN_CAPABILITIES`),
whether they came in the body or the `x-tamma-client-capabilities` header. A cell newer than
its gateway therefore never starts a flow for a capability whose fields the gateway would drop
(such as `read_only_steps` before the gateway passed `read_only` on). Exact spelling counts:
the gateway does not trim or fold case.

**A run the cell cannot read (Tamma #888).** To a next-step, a respond (an answer or a
resume, also after the wait's deadline) or an orc/decide, the cell answers
`409 run_unreadable` when it cannot read the step or wait it stored, and leaves the run as it
is. The client sees `conflict: run_unreadable`, with the cell's `reason` (`not_decodable` or
`not_readable`) in the error's `reason`; any other reason is left out. The gateway stores
nothing for the request, so the same one goes through once the cell can read the run, and it
counts neither as a cell failure nor as an out-of-order request of the seat. A cancel works on
such a run.

**Two messages are contract.** Tamma Desktop, from 0.1.72, matches `conflict: run_unreadable`
and `conflict: needs_newer_cell` exactly, under `code: "conflict"`, and stops asking. They get no
public code of their own, since an installed Desktop cannot read one it does not know. Both say
that this cell leaves the run as it is, not that it ended: a run that is `run_unreadable` can be
cancelled now, one that is `needs_newer_cell` only once the cells are newer. (A cell too old for a
run says so of one that has ended too; the gateway then answers with the recorded ending, if it
has one.) A test in `tamma-brain-core`'s `error.rs` pins both bodies.
The gateway's own `conflict: a different receipt was already submitted for this step` is
contract too, for a client's one resend without a field the gateway did not know
(`docs/DESKTOP-CLIENT.md`); `elsa_cells/engine23.rs` pins it.

**The cell's `409` codes.** A cell's `409` reaches the client with status 409. The codes the
cell documents (`CELL_CONFLICT_CODES`: `WORKFLOW.NOT_AVAILABLE`, `awaiting_children`,
`awaiting_human`, `bookmark_claimed`, `child_not_finished`, `child_outcome_mismatch`,
`fan_in_mismatch`, `instance_finished`, `instance_state_not_ready`, `needs_newer_cell`,
`no_pending_step`, `not_awaiting_human`, `not_resumable`, `run_id_conflict`,
`run_unreadable`, `stage_mismatch`, `stale_bookmark`, `wait_id_mismatch`) reach it by name: `WORKFLOW.NOT_AVAILABLE` and
`instance_finished` as the public codes of the same name, every other as `conflict` with the
message `conflict: <code>`, as the cell's `400` codes do. Any other `409`, or one without a
code, stays the generic `conflict: workflow cell rejected the step`. A cancel reads none of them
but `instance_finished` as the run having finished: after any other, `WORKFLOW.NOT_AVAILABLE`
included, the run is still open, and the client gets that `409`, or the run's recorded ending if
it has one.

Every client body the gateways parse is refused with `400 duplicate_key` if it names an
object key twice, at any depth, `nesting_too_deep` past 64 arrays and objects, and
`invalid_json` when the check cannot read it to its end (a part it did not read could still
hold a repeat). That covers the bodies Lite reads before its seat service (admin erase and
revocation, and the run token that picks the pack version) and the GitHub webhook, which is
checked after its signature and before its delivery id is used up.

### Pause/resume, per-action outcomes, version gating, and run events

* **Protocol version gating (`v1` vs. `v2`):** Clients that omit `protocol_version` (or
  send `"v1"`, e.g. Desktop v0.1.10/0.1.11) never receive `await_human` or the delivery
  stages (`push`, `open_pull_request`, `merge`) — the Desktop cycle runs unchanged as
  `plan → implement → verify ⇄ repair → review → complete`, with expiry mapped to
  `halt(run_expired)`. Clients opt into the new behavior by sending
  `protocol_version: "v2"` on `POST /v1/workflows/start` (or the
  `x-tamma-protocol-version: v2` header).
* **Pause/resume (`POST /v1/workflows/respond`):** When a v2 Elsa workflow needs an
  approval or decision (question, plan decision, per-action approval, escalation), it
  suspends on a durable Elsa bookmark (`WaitForHumanResponseActivity`) with a durable
  expiry timer and returns `decision.kind = "await_human"` (`wait_id`, `kind`, optional
  `reason_code`, optional `action_key`, `question`, `options: [{id, label, orchestrator?, approves?, action_key?}]`, optional `purpose`,
  `expires_at_ms`). The gateway seals `FLAG_AWAITING_HUMAN` into the `run_token`, rejects
  `next-step` with `409` while paused, and forwards signed `POST /v1/workflows/respond`
  (same seat/DPoP auth, optional `client_request_id` idempotency, answers up to 4000 chars)
  to `/internal/brain/v1/workflows/respond`. Desktop answers either automatically
  (`answered_by: "auto"`) or after asking the user (`answered_by: "user"`). The gateway
  passes `answered_by` on exactly as the client sent it and never fills one in. Elsa
  engine 5 refuses an answer to an ask or a named choice unless it is explicitly
  `"user"`. In a child run (engine 6, `sub_flow`) every approval needs
  `answered_by: "user"`: without it, or with `"auto"`, the cell answers
  `400 approval_requires_user`. So clients always send `answered_by`. Option ids are the cell's own (not only approve/deny/retry/abort) and pass
  through both ways unchanged. From engine 15 an option may carry `orchestrator: true`
  (`{id, label, orchestrator?}`): the Orchestrator may pick it with `answered_by: "auto"`.
  The flag is left out when false, and left out means only the person may pick the
  option. It must be a JSON boolean (anything else is `502 CELL.UPSTREAM_ERROR`). The
  gateway passes it on unchanged on the wait, its idempotent replay and
  `/v1/workflows/active`, and forwards every `"auto"` answer to the cell, which decides:
  on an option without the flag the cell's `400 approval_requires_user` reaches the client
  unchanged. Lite's own waits never carry the flag. An option may also carry
  `approves: true` (Tamma #892): picking it approves what the wait asks about. It is
  handled the same way (left out when false, a JSON boolean, passed on unchanged), and left
  out means it is not an approval, whatever its id and even when the run goes on after it.
  Lite marks `approve` on an action approval and on a `review_approval_unknown` wait, and
  nothing else. A client-suspended or
  interrupted run (with no active `wait_id`) can also resume within its bounded suspension
  window via `resume_state: "suspended" | "interrupted"`. Expired waits/suspensions resolve
  to `halt(wait_expired)` on v2 (`halt(run_expired)` on v1).
* **Per-action outcomes (autonomy dial):** v2 Desktop workflows request one delivery action
  per stage (`push`, `open_pull_request`, `merge`). Desktop applies the user's autonomy
  dial and reports `receipt.action_outcome` (`done`, `needs_approval`, or `denied`) with
  `receipt.action_key`. `done` advances, `needs_approval` suspends on `await_human`, and
  `denied` is **not** a run failure — it routes to the stage's fallback (denied `push` or
  `open_pull_request` falls back to local `merge`; if `merge` is also denied without an
  opened PR, the run finishes normally with `outcome: "not_delivered"`). A `commit` stage
  may also report `nothing_to_do` (Tamma #893): there was nothing to commit. It never counts
  as `done`. The gateway passes it on unchanged and the cell decides what follows. A client
  sends it only at a step whose `accepts_action_outcomes` names it; an older cell refuses the
  receipt. Lite has no commit stage and refuses it (`400`), recording nothing.
* **Run/stage events (`POST /v1/workflows/events`):** Cells append structured events
  (`run.started`, `stage.changed`, `action.outcome`, `run.awaiting_human`, `run.resumed`, `run.continued`,
  `run.human_wait_expired`, `run.finished`) into Postgres-backed workflow state. The gateway
  enforces owning-seat and pool checks (`open_for_read`) before forwarding to the pinned cell.

### Exact calls and step fields: passed on unchanged

The gateway reads every exact call type a cell sends (`provider_turn`,
`verify_gate`, `git_action`, `mcp_tool`, `file_issue`, `project_probe`,
`hygiene_action`, `done_facts`, `tracker_action`) with all their optional
fields (`max_turns`, `timeout_ms`, `skill`, `checks`, `base_ref`,
`allow_detached`). It also reads the optional step fields `reads_stages`,
`labels`, `output_schema`, `review_vote`, `step_kind`, `narration`,
`timeout_ms`, `poll_interval_ms`, `retry_policy`, `approval_policy`,
`prompt` (engine 13), `accepts_action_outcomes` (Tamma #893: the
`action_outcome` values the cell takes for this step beyond the first three,
at most 16 ids; names the gateway does not know pass, and an empty list is
left out) and `accepts_checks_absent` (engine 28: the names among `build`,
`lint`, `typecheck` that this step's checks ask for and accept in a receipt's
`checks_absent`, left out when empty; engine steps announce `build` and `lint`
today, while `typecheck` stays a legal value of the closed set).
It checks their bounds and passes them to the client unchanged. Optional
fields are in the directive hash only when they are set.

A receipt may carry `checks_absent` (engine 28): a list of names from `build`,
`lint`, `typecheck` (duplicates ignored, at most 16 entries, `null` treated as
empty) — each a check the project does not define. A check that is defined but
whose command is missing or cannot run is failed, or a missing tool; it is not
absent. Any other value or shape, `tests` included, is refused with `400`
(`invalid_checks_absent`) on both `next-step` and `evaluate` (`/evaluate` does
not change scores or verdicts). The gateway passes valid lists to the cell
unchanged and omits the key when empty; older cells ignore unknown receipt
fields. Lite applies the same rule on its verify stages that require
`lint_passed`, announcing `accepts_checks_absent` and never reporting an absent
check as passed.

A call type the gateway does not read fails the step with
**`502 CELL.UNKNOWN_CALL_TYPE`**. The message names the type, or says
`(unreadable)` if the name is not a plain identifier. Any other response
that does not match the contract is `502 CELL.UPSTREAM_ERROR`.

A receipt may carry `result`, a closed id (`^[a-z][a-z0-9_-]{0,31}$`) that Elsa
engine 5 routes on. The gateway refuses a malformed one with `400` and passes a good
one to the cell unchanged.

The shared fixture `schemas/contract/brain-protocol-contract.v1.json` has a
made-up example of every call type and step field, receipts (with `result`), a wait
with named choices and its answers (one option the Orchestrator may pick, engine 15), a decision of every kind (a `sub_flow` spawn too),
run contexts, active runs, and every enum value a cell can send (checked against the
types). Under `lite` it also has Tamma AI Lite's workflow catalog and a start answer with
`delivers_changes`. The gateway (and Elsa and
Desktop, each in its own CI) checks that every example round-trips exactly. A
field one side does not read fails that side's CI, not a run. Lite packs
cannot use the cell-only call types and fields yet; the Lite pack schema and
flow catalog leave them out.

## Desktop vs. SaaS capability gating & seeding

Both pools run the full `Tamma.ElsaServer` stack (management API, runtime, Postgres
persistence, Elsa Identity, scheduling, and `WorkflowSeeder`). Pool safety is enforced by
**capability gating** (`ICellCapabilityPolicy`), not by stripping Elsa:

* In **Desktop cells**, SaaS-only execution capabilities (`GitHubActionsExecutor` /
  `workflow_dispatch`, `IAgentDispatchService`, `AdlLoopWatchdogService`, orphan recovery,
  and remote SaaS event drain) are gated off and return typed `CELL.UNSUPPORTED_IN_POOL`
  results without making outbound network calls.
* Desktop workflows (`desktop-issue-cycle`, `desktop-subtask`) are defined with
  JSON-serializable Elsa `[Activity]` nodes and seeded in-process by `WorkflowSeeder` into
  the pool's Postgres as editable, versioned definitions (`IsReadonly = false`). Studio
  edits are preserved across restarts (`Tamma:SeedHash`), and in-flight runs remain pinned
  to the definition version they started on.

## Admin-only Elsa Studio (internal platform tool)

Elsa Studio is an **internal Tamma platform-team tool** (never customer-facing, no
per-tenant copies). Connect separate Studio instances to the Desktop pool and SaaS pool so
workflow changes stay strictly scoped to the intended pool:

1. **Distinct per-pool Elsa Identity secrets (required — no defaults):** Set distinct
   `ELSA_DESKTOP_SIGNING_KEY` / `ELSA_SAAS_SIGNING_KEY` (>= 32 bytes) and
   `ELSA_DESKTOP_ADMIN_PASSWORD` / `ELSA_SAAS_ADMIN_PASSWORD` (>= 12 chars) in `.env`
   (and optionally `ELSA_*_ADMIN_API_KEY`). Cells refuse to start in Production or cell
   mode with any committed/default signing key, `admin`/`password`, or Elsa's default
   all-zeros API key. A Studio admin JWT minted by the Desktop pool cannot authenticate
   against the SaaS pool, and vice versa.
2. **Start Studio and separate per-pool admin tunnels:**
   ```sh
   docker compose -f deploy/docker-compose.cells.yml \
     --profile shared-stores --profile tunnel \
     --profile studio --profile studio-tunnel up -d
   ```
   The public client tunnel (`cloudflared`) remains on `edge` only and cannot reach cells.
   Each pool gets its own admin tunnel (`cloudflared-studio-desktop` on `edge` +
   `cells-desktop`; `cloudflared-studio-saas` on `edge` + `cells-saas`) gated by
   **Cloudflare Access** (Tamma platform-team SSO only), so neither admin tunnel ever
   bridges the two pool networks.
3. **Cloudflare Tunnel routes (with `originRequest.http2Origin: true` for h2c cells):**
   * **Desktop pool (`https://elsa-desktop.tamma.dev`):**
     * `/elsa/*` → `http://desktop-cell-1:8080` (`http2Origin: true`)
     * `/*` → `http://studio-desktop:80` (`ELSASERVER__URL=https://elsa-desktop.tamma.dev/elsa/api`)
   * **SaaS pool (`https://elsa-saas.tamma.dev`):**
     * `/elsa/*` → `http://saas-cell-1:8080` (`http2Origin: true`)
     * `/*` → `http://studio-saas:80` (`ELSASERVER__URL=https://elsa-saas.tamma.dev/elsa/api`)
4. **Authentication:** Unauthenticated requests to `/elsa/api/*` return `401 Unauthorized`.
   After passing Cloudflare Access, platform admins authenticate to Elsa Identity
   (`/elsa/api/identity/login`) or present the pool's Elsa admin API key.
5. **Local / SSH fallback (without Cloudflare):** Configure an additional HTTP/1.1 Kestrel
   endpoint on loopback (`Kestrel__Endpoints__Admin__Protocols=Http1`,
   `Kestrel__Endpoints__Admin__Url=http://127.0.0.1:8081`) alongside the internal h2c
   endpoint (`:8080`), forward port `8081` over SSH, and point a local `Tamma.Studio`
   instance at `http://localhost:8081/elsa/api`.

### Service authentication headers

| Header | Value |
|---|---|
| `X-Tamma-Brain-Ts` | gateway time, ms since the Unix epoch |
| `X-Tamma-Pool` | `desktop` \| `saas` |
| `X-Tamma-Cell-Id` | target cell id |
| `X-Tamma-Tenant-Id` | verified tenant id |
| `X-Tamma-Brain-Sig` | lowercase hex `HMAC-SHA256(K_pool, signing_string)` |

```text
signing_string =
  "tamma-brain-cell:v1\n" +
  METHOD + "\n" + PATH + "\n" + TS + "\n" + POOL + "\n" + CELL_ID + "\n" +
  TENANT_ID + "\n" + hex(SHA-256(raw request body)) + "\n"
```

A `Tamma.ElsaServer` cell **must**:

1. reject (403) if `X-Tamma-Pool` ≠ its `CELL_POOL` or `X-Tamma-Cell-Id` ≠ its `CELL_ID`;
2. reject (401) if `|now − TS| > 30 s` or the constant-time HMAC comparison fails;
3. reject (400) if `caller.pool` in the body ≠ `CELL_POOL`, or `caller.tenant_id` ≠
   `X-Tamma-Tenant-Id`;
4. listen only on the internal network (no public ingress).

### Error mapping (cell → client)

| Cell outcome | Client sees |
|---|---|
| `503 {"error":"flow_unavailable"` or `"subflow_unavailable","reason":"not_in_store"\|"no_valid_version"}` on a **start** (the cell's store has no valid version of the flow: it won't pass until the flow store changes or the cell next checks it) | `409 WORKFLOW.NOT_AVAILABLE`, no `Retry-After` |
| connect failure / timeout / `502`–`504` (any other `flow_unavailable` reason, a missing or unknown one, those two reasons on any call but a start; `subflow_unavailable` the same from engine 21) | `503 CELL.UNAVAILABLE` + `Retry-After` |
| `400` / `404` / `409` / `410` | `400` / `404` / `409` / `410 WORKFLOW.VERSION_RETIRED` |
| other status, oversized body, contract violation | `502 CELL.UPSTREAM_ERROR` (detail goes to server logs only) |

The `flow_unavailable` reason never reaches the client; the `subflow_unavailable` one does,
as `reason` in the `503`'s body, when it is a known one. The gateway logs either (`warn`) only
as one of the cell's known reasons (`Tamma.FlowStore.BrainFlowReasons`), or as `other`;
it reads at most 4 KiB of the cell's error body (a body over that, or one that does not
parse, is the plain `503`). A mapped start is logged as "elsa cell has no version of the
flow"; every other `503` keeps "elsa cell unavailable", with the reason. A mapped start
is not counted as a cell failure (`tamma_brain_cell_failures_total`). A flow that needs a newer engine is the
cell's `409 needs_newer_cell`, which the client sees as `409 conflict: needs_newer_cell`
(a resume at an open wait too). Like `run_unreadable`, it is not counted as
an out-of-order request of the seat, so asking again never leads to a `429` for that.
A cancel gives it too, unless the run has a recorded ending (then that is the answer), and
so with any other cell `409`: the run is still open. Only the cell's own `instance_finished`
is `409 instance_finished`.

## Gateway HTTP client

`reqwest` with **rustls** (no OpenSSL), HTTP/2 (ALPN on TLS, or prior knowledge with
`TAMMA_BRAIN_CELL_H2C=1`), a pooled keep-alive connection set, **no redirects**,
**no ambient proxy** (`HTTP(S)_PROXY` is ignored), bounded connect and request timeouts,
and a response cap of `MAX_CELL_ANSWER_BYTES` (about 11.4 MiB; 4 MiB for the catalog).

## Operations

| Endpoint (admin bearer) | Effect |
|---|---|
| `GET /v1/admin/cells` | List both pools |
| `POST /v1/admin/cells/register` | `{cell_id, pool, base_url, region?, weight?, max_tenants?}` (new cells start `active`; re-registering re-activates) |
| `POST /v1/admin/cells/drain` | `{cell_id}`: no new runs; in-flight runs finish |
| `POST /v1/admin/cells/offline` | `{cell_id}`: pinned runs get `503 CELL.UNAVAILABLE` |

Admin calls can go to any replica. With Redis they reach all replicas (see above).

Configuration: `TAMMA_BRAIN_CELLS_DESKTOP`,
`TAMMA_BRAIN_CELLS_SAAS` (seed lists), `TAMMA_BRAIN_CELL_SYNC_MS`, `TAMMA_BRAIN_CELL_KEY_DESKTOP`, `TAMMA_BRAIN_CELL_KEY_SAAS`,
`TAMMA_BRAIN_CELL_TIMEOUT_MS`, `TAMMA_BRAIN_CELL_CONNECT_TIMEOUT_MS`,
`TAMMA_BRAIN_CELL_H2C`. See `deploy/docker-compose.cells.yml` for a reference topology.
The gateway has no packs: the cells have the flows. `GET /v1/admin/packs` always
answers an empty list, and `TAMMA_BRAIN_BACKEND` can be unset or `elsa_cells`.

## Device revocation

`POST /v1/devices/revoke {device_id}` lets a paid seat, authenticated with a DPoP proof
from one of its **active** devices, revoke any device of its own seat. A seat cannot
revoke another seat's device. The admin bearer can revoke for any seat by naming
`tenant_id` and `seat_id`, which recovers a seat whose only device was lost.

A revoked device id is tombstoned. Its next request fails DPoP verification
(`401 unknown device`), it cannot be re-registered, and it does not reopen first-device
bootstrap for the seat.

## Seat erasure (account deletion)

`POST /v1/seats/erase {tenant_id, seat_id}` erases a seat when its account is
deleted. Only the admin bearer may call it; a seat bearer gets `401`, malformed ids
`400`. It is idempotent: an erased or never-seen seat answers `200 {"erased":true}`.
Any storage failure is a `5xx`, so the caller retries. Behind the router the call
goes to the gateway and to Lite, and it succeeds only when both erased the seat
(see `docs/LITE-CLOUDFLARE.md`).

**When an erase is complete.** Only the router answers
`200 {"erased":true,"logged":true}`. That answer means both engines erased the
seat and the erasure is in the erasure log, so a backup restore will repeat it.
The engines never set `logged`. **Callers must treat an erase as complete only
when `logged` is `true`.** Any other answer, including a plain
`{"erased":true}` from the gateway while the router's route is off, means
"not yet": keep the job pending and retry. The sign-in service
(Tam-ma/tamma-desktop-web#18) must do this. Its D1 table
`erasure_jobs WHERE brain_done = 0` is then the record of every erase that is
not yet logged, and it is held outside the Hetzner backups.

On the gateway it:

* deletes every device of the seat (its public key included);
* keeps the device ids, plus an erased-seat marker, as tombstones for
  `SEAT_ERASE_GRACE_MS` (1 hour 5 minutes). In that window no device can be
  registered for the seat, so a seat bearer issued before the erasure cannot enrol
  one: the verifier refuses any bearer whose `exp - iat` exceeds
  `MAX_SEAT_BEARER_TTL_S` (3600 s, the issuer's cap in tamma-desktop-web
  `src/lib/seat.ts`), and the grace period is that plus 5 minutes of clock skew.
  Raising the issuer's cap requires raising both. After the grace period the
  tombstones are deleted too: with Redis by a `PX` TTL on the tombstone set, in
  memory by the maintenance task;
* deletes the seat's runs in **every Elsa cell of both pools**: it reads
  the shared cell registry first (so a cell just registered on another
  replica is included), then calls `POST /internal/brain/v1/seats/erase`
  (body `{"caller": {...}}`) on each registered cell, offline ones included,
  signed with that pool's key. The cells run in parallel. A cell's
  `503 {"error":"seat_busy"}` (a run of the seat is being resumed) is retried
  with backoff (250 ms doubling to 2 s, at most 5 calls, 15 s in all; each
  call may take what is left). The route's own timeout is 20 s and answers
  `503`. If the registry cannot be read, or any cell does not answer
  `{"erased": true}` (down, busy to the end, no route, a pool with cells but
  no service key), the erase **fails closed**: `503`, nothing reported
  erased, `tamma_brain_seat_erases_failed_total` counts it, and the caller
  retries the whole erase (every step is idempotent);
* deletes the seat's run entries (heads, terminal records, positions,
  high-water marks, cached idempotency responses, and ownership index entries)
  across all pools using the per-seat / per-root Redis index (standalone Redis
  is the supported deployment; Redis Cluster is not supported). No global key
  scan or token decoding is performed; any Redis error fails closed (`503`) so
  the caller retries. Writes check the seat's erased marker atomically in the
  same script (including run writes, tenant pin placement, GitHub queue pushes,
  repo bindings, and installation links) so an in-flight request cannot recreate
  entries after erasure. This release requires an empty gateway store and no open
  runs at the change-over; run entries from earlier versions are not migrated.
  The one-time cutover uses the offline `tamma-brain-server clear-run-keys --delete`
  command: stop the gateway first, run `clear-run-keys --delete` (which verifies
  via `CLIENT ID` and `CLIENT LIST` on the same connection that no other Redis
  client is connected and exits non-zero unless the remaining count is zero),
  verify the count is zero, then start the gateway. Running old and new gateway
  versions side by side is not supported. Older gateways that cannot decode v9
  reject those tokens. Continuing by run ID also requires a gateway that can
  read the stored head. After going back to an older gateway, repeating a start
  with a request ID first sent to this version is refused as a conflict until
  its cached entry expires (at most 15 minutes). Cancels of one root run are
  serialized within one gateway process. With several gateway processes they are
  not, and a cancel by run ID may answer without the action lists. If all
  storage write retries fail or the gateway restarts immediately after the cell
  confirms a cancellation, a subsequent cancel-by-ID may only report
  `already_ended`.
  Closing a root whose `root_keys` index
  is absent or already expired is a no-op (it never creates an index). If a root
  index ever contains an unexpected member, a key whose scope does not belong to
  that root, or a wrong key type, root close and seat erasure fail closed (`503`);
  likewise, if seat erasure encounters an open root in `seat_open` whose
  `root_keys` set is missing, it fails closed (`503`), keeps the root in the seat
  index, increments `tamma_brain_seat_erases_failed_total`, and logs
  `idempotency.erase_seat_runs.invalid_member`,
  `idempotency.erase_seat_runs.missing_open_root_keys`, or
  `idempotency.close_root` (without tenant, seat, or run ids); an operator
  inspects the affected `root_keys` / `seat_runs` / `seat_open` sets in Redis,
  repairs the invalid entry, and retries the erase. Backup-restore
  replay (`tamma-brain-server erase-seats`) uses the same indexed cleanup;
* deletes the tenant's cell pins in both pools (Redis `pin` keys, with the
  per-cell counts). Pins are placement only: other seats' runs keep their
  cell, and the tenant's next new run is placed again;
* evicts the seat's cached JWT claims and drops its rate-limit buckets,
  anomaly counters and watermark-ledger entries on the replica that served the
  call (these are per-replica memory and expire on their own elsewhere:
  buckets and counters within minutes, ledger entries after 7 days);
* writes a `seat_erased` audit event with **no tenant or seat id** (it
  records that an erase happened, not whose) and counts
  `tamma_brain_seats_erased_total`.

It does not reach: short-lived GitHub install/link markers (expire within 10
minutes) and audit events already written.

The router (`tamma-brain-router`) never sends an erase to one backend alone: any
router error answers `503`, so a `2xx` always means both engines erased. It also
records each completed erase in the erasure log (Workers KV, outside the
backups) before answering `2xx`. After a backup restore, the log is replayed
into the restored Redis with `tamma-brain-server erase-seats`, before the gateway
takes traffic (`docs/BACKUPS.md`, `docs/LITE-CLOUDFLARE.md` "Erasure log"). If its
Cloudflare route is switched off, the call reaches Hetzner directly, which answers
`200 {"erased":true}` with Lite untouched and nothing logged. There is no `logged`,
so the caller keeps the job pending and retries it until the route is back, when
the retry reaches both engines and the log.
