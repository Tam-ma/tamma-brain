# Tamma Brain — Architecture (Wave 14A)

> Wave 14B adds pool-isolated Elsa cells, pin-on-start cell routing and device
> revocation. See [`CELL-ARCHITECTURE.md`](CELL-ARCHITECTURE.md). Since 14B the run-token
> plaintext is version 2: it also carries `pool`, `cell_id` and the sealed Elsa cursor.
> Version 1 tokens still decode as Desktop-pool pack-engine runs.

## Request lifecycle

```
client ──► bearer (EdDSA JWT, cached) ──► entitlement gate ──► anomaly + rate limit
       ──► DPoP (device Ed25519, ±60 s, single-use jti, ath binding)
       ──► open run token (XChaCha20-Poly1305, bound to tenant/seat/device)
       ──► idempotency lookup (run_id, step_seq) ──► engine.advance ──► seal next token
       ──► store response ──► enqueue audit (non-blocking)
```

Cheapest checks run first: an unentitled or rate-limited seat never reaches DPoP
verification or the engine.

### Device enrolment

A self-signed registration proof only shows possession of the *new* key, so a stolen
bearer must not be enough to enrol one. Registration is authorized by exactly one of:

1. `cnf.jkt` in the seat JWT equal to the new key's thumbprint (the identity service
   binds the bearer to one device; every request is then checked against it);
2. an `X-Tamma-DPoP-Authorizer` proof signed by a device already registered to the seat
   whose `authorize` claim names the new `device_id` and key thumbprint (a plain request
   proof is never an approval);
3. bootstrap — the seat has no devices yet (checked atomically with the insert), only
   under `BootstrapPolicy::AllowFirstDevice` (dev). Production defaults to `RequireCnf`,
   so a stolen bearer cannot squat a seat before its owner enrols.

Re-registering an identical `(device_id, key)` is idempotent; a different key for an
existing device id is a conflict.

## Run tokens

`v1.` + base64url(`kid` ‖ 24-byte random nonce ‖ AEAD ciphertext). The plaintext is a
compact length-prefixed binary record:

`run_id, tenant_id, seat_id, device_id, workflow_id, workflow_version, pack_version,
stage_idx, step_seq, retry_count, loop_count, total_steps, flags, prev_receipt_hash,
parent_run_id, depth, pending_children, run_started_ms, issued_at_ms, expires_at_ms, issue`

Encryption (not just signing) hides stage indices, counters and pack versions from the
client. Key rotation: tokens are sealed with the active `kid` and opened with any
configured key. Terminal tokens (complete / escalate / halt) are flagged and double as
**child completion proofs**.

## Engine

Each step is classified (`pass` / `fail` / `revise` / `blocked`) against the stage's
requirements (tests, lint, required document kinds, review approval) and routed through
the pre-compiled stage graph: `goto`, `retry` (bounded by `max_retries`, then
`on_exhausted`), `complete`, `escalate`, `halt`. Backward edges count against
`max_loops`; `max_total_steps` and `run_ttl_ms` bound every run. Directives carry typed
`exact_calls` (`provider_turn`, `verify_gate`, `git_action`, `mcp_tool`).

### Sub-workflows

A `fanout` stage returns `spawn_sub_workflows` with one pre-minted child token and
initial directive per child. Children run through their own `next-step` calls. At fan-in
the client sends each child's final token as `completion_proof`; the brain decrypts it
and checks terminal flag, parent binding, seat binding, membership in the parent's
`pending_children`, uniqueness and claimed outcome. Depth is bounded by
`MAX_WORKFLOW_DEPTH` (root = 0); recursive fan-outs must declare `on_depth_limit`.

## Brief compiler & watermark

Templates are parsed into literal/variable segments at pack load; unknown placeholders
fail the load, so a brief can never contain template syntax. Client text is sanitised
(braces, control and zero-width characters). Each brief ends with a "Working agreements"
list whose bullet markers, emphasis delimiters and phrasing encode a 32-bit HMAC tag of
`(tenant, seat, step_id)`. Attribution recomputes the HMAC for ledger candidates; the
tag survives reordering and whitespace changes and contains no invisible characters.

## Packs & versioning

* Authoring format: see [`FLOWS.md`](FLOWS.md). The packs are in the flows repository;
  this one has only a made-up one for its tests.
* Only Lite runs packs. The gateway has none: its Elsa cells have the flows.
* Lite reads a signed flow store. How it is signed, checked and replaced is in
  [`LITE-CLOUDFLARE.md`](LITE-CLOUDFLARE.md). Every pack is compiled before it is used
  (targets, reachability, child references, recursion bound, exact calls, templates).
* New runs start on the `active` version. Older ones are `draining`: they serve only the
  runs pinned to them. Versions are immutable.
* Each workflow declares `min_protocol` (1 or 2, default 1). Lite only loads packs whose
  workflows all need v2, so a v1 client's start fails with "update required".

## Tamma AI Lite

Lite is the free tier. It serves the packs of its flow store
([`LITE-CLOUDFLARE.md`](LITE-CLOUDFLARE.md)), protocol v2 only.

* **Delivery is a set of requested actions, not a mode.** A `deliver` stage requests
  exactly one git action (`push`, `open_pull_request` or `merge`). The Desktop allows,
  asks or denies it, and the receipt reports `action_key` plus `action_outcome`:
  * `done` → `on_pass`.
  * `needs_approval` → an `await_human` wait (kind `action_approval`, options
    approve / deny / abort). Approve re-issues the stage; deny takes the denied route.
  * `denied` → `on_denied`. Denial is not a failure: a flow can, for example,
    fall back to a local merge. If every action is denied, the run completes with
    outcome `not_delivered`. An allowed local merge counts as delivery.
  * A failed step whose `notes` is `git_action.premerge_failed` means the change failed
    the Desktop's done checks before the action, so nothing was delivered. It is routed
    like a failed verification: to the `on_fail` of the last `verify` stage before the
    deliver stage, then on from there to delivery again. Each round is a backward loop; once the run's
    loop count reaches `max_loops` the person gets an `await_human` wait (reason
    `done_checks_failed`, options repair / use_fallback / abort). Which checks failed
    never leaves the Desktop; it adds them to the repair turn and to the question it
    shows the person.
  * `needs_revision` (engine 7; Desktop sends it with `notes`
    `git_action.unverified_change` when the change is no longer verified, e.g. its
    checkout was deleted or changed across a restart) follows the stage's `on_revise`
    when the stage has one and the playbook declares `requires.engine` `>=7`. The run
    then goes through the flow's own stages from there (typically verify, sync, review,
    accept) and delivers again. Any approval the person gave a deliver stage of the run
    is dropped first, so the next delivery asks again. A round back counts as a loop:
    once the loop count reaches `max_loops` the person gets an `await_human` wait
    (reason `change_unverified`, options reverify / use_fallback / abort; reverify gives
    one more round through `on_revise`, and only a person may choose it; use_fallback
    is offered only when the stage has a fallback, an `on_denied` that does not
    escalate). On engine 7 the compiler takes such an `on_revise` only as a `goto` to
    an earlier stage that is not a deliver stage. On protocol v1, which never runs deliver
    stages, the same escalation would end the run `escalated`. Without `on_revise`, or
    on an older engine, `needs_revision` stays a failed attempt (retried, then
    `retries_exhausted`).
* **Waits and resume** use the same `POST /v1/workflows/respond` contract as Elsa
  cells: `wait_id` + `choice` (+ `answer`, `answered_by`) for a pending wait, or
  `resume_state` (`suspended` / `interrupted`) for a run the client stopped. On Lite,
  a resume of a run stopped at a wait returns that same wait (same `wait_id`, `step_seq`,
  question and options, and the client's own token), rebuilt from the sealed token and
  the pinned stage: Lite keeps no run state at rest for it. Like a resume on Full, it
  takes no step, is never cached and records no event; once the wait is answered, a
  resume with its token is stale (`409`). A run parked at fan-in still refuses a resume.
  The cells refuse a resume at a wait (`409`). Lite's
  waits never flag `orchestrator`; they mark `approves: true` on `approve` only (an
  action approval, or a review with no verdict). As a safety floor for every run and pack (not
  engine-gated), an `answered_by: auto` answer is judged by what it does: it
  may not approve, decline, fall back, end a run, or reset or go past a spent
  limit. So not `abort` on any wait, not either answer to an action
  approval (`kind: action_approval`), not `use_fallback`, not a review
  escalation's `approve` (`review_approval_unknown`); nor `retry` on
  `retries_exhausted` or `loop_budget_exhausted`, `repair` on
  `done_checks_failed` or `reverify` on `change_unverified`; nor, once the run has used its
  `max_loops`, any choice whose route (read by `resolve_route`, the one reading
  `route` uses, through retry fallbacks and `on_depth_limit`) goes back to the same or an
  earlier stage, whatever its id, nor one that tries the stage again once its
  `max_retries` are spent, nor one whose route ends the run (`halt`, or a terminal
  `escalate`) or completes it from a wait that stands for open findings
  (`review_approval_unknown`, `done_checks_failed`, `change_unverified`)
  (`auto_may_answer`, which the flow runner asks too). Each is refused with the cells' `400
  approval_requires_user` (only an explicit `auto`: an answer that leaves
  `answered_by` out is taken). `auto` may pick every other option (retry
  and resume on a wait not raised because a limit is spent, a review
  escalation's request_changes, a question).
  An automatic `retry` or
  `resume` at a `blocked`, `review_approval_unknown` or other escalation adds
  to the stage's retry count, as a failed attempt does, and gets an attempt
  only while the count is below `max_retries`. Otherwise the run waits for the
  person (`retries_exhausted`, which on a deliver stage with a fallback also
  offers `use_fallback`) rather than ending. The count may already be past
  `max_retries`: a stage with no non-terminal fallback retries failed attempts
  without that check, so `auto` gets no attempt there once failures ran past
  it. A failure after `auto` spent the budget follows the stage's own route:
  an `on_exhausted` goto fallback, else the same wait. The attempt counts like
  any other: the brief's attempt number goes up and `orc_decide` picks the
  next tier up. A fan-out stage (`max_retries: 0`) always sends an automatic
  retry to the person. A person's answer (`user`, or `answered_by` left out)
  resets the count, as an approval does. An
  expired wait halts with `wait_expired` on v2 (`run_expired` on v1). v1 runs never
  receive `await_human`.
* **Run events** (`POST /v1/workflows/events`) use the same event kinds as Elsa cells.
  Lite keeps them in the seat's Durable Object (see [`LITE-CLOUDFLARE.md`](LITE-CLOUDFLARE.md)).

## Stores

All shared-state accelerators are injectable through `BrainSettings`:

* `ReplayStore` — single-use DPoP proof ids. The bundled `ReplayCache` is per process;
  multi-replica deployments must inject a shared atomic store (e.g. Redis `SET NX PX`).
* `IdempotencyStore` — cached responses per `(run_id, step_seq)` plus a per-run
  high-water mark that rejects stale run tokens. The mark is retained for
  `DEFAULT_HIGH_WATER_TTL_MS` (48 h), and pack validation caps `run_ttl_ms` at that
  value, so no run token can outlive the mark that rejects it. Share it across
  replicas to make stale-token rejection global.
* `DeviceRegistry` and `TenantCellStore` — registered/revoked devices and tenant → cell
  pins (see `CELL-ARCHITECTURE.md`).
* `AuditBackend` — async batches behind a bounded channel; drops and counts on overflow.

`crates/tamma-brain-redis` implements the first four over Redis. Setting
`TAMMA_BRAIN_REDIS_URL` wires all of them in at startup (after a `PING`; startup fails if
Redis is unreachable) and adds `redis_ok` to `/readyz`:

| Store | Redis layout (prefix `tamma:brain:v1`) | Atomicity |
|---|---|---|
| Replay | `dpop:<hex id>` | `SET NX PX` |
| Idempotency | `idem:{<scope>}:<op>:<seq>` = `fingerprint ‖ body`, `hwm:{<scope>}` | Lua insert-if-absent + `max()` high-water |
| Devices | `dev:{<tenant>/<seat>}:active` (hash), `…:revoked` (set) | Lua register (tombstone / key / bootstrap / cap checks) and revoke |
| Pins | `pin:{<pool>}:<tenant>`, `cell_cnt:{<pool>}` (hash) | Lua compare-and-set + count move |

Standalone Redis is the supported deployment (Redis Cluster is not supported);
atomic Lua scripts may touch keys across namespaces (for example a run's key,
its ownership index, and the seat's erasure marker). Scripts return stored
fingerprints and device keys, and the client compares them in constant time. Any
Redis error fails closed: a proof counts as replayed, idempotent paths return `409`,
devices are unknown, and placement fails rather than guessing. Errors are logged with
the operation name and error kind only.

Without `TAMMA_BRAIN_REDIS_URL` the in-process defaults are used, and the server logs a
startup warning that they are only correct for one replica.

## Security hygiene

* `unsafe_code = "forbid"` across the workspace.
* Secrets are never `Debug`-printed or logged; `Authorization` and `X-Tamma-DPoP` are
  marked sensitive for tracing; metrics carry no identifiers.
* Tests generate all key material at runtime.
