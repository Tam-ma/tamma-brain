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
* The `pack` backend (local development) serves one signed pack. Let its runs finish
  before a restart on another version: runs of the old one answer 404 after it.
* Signed packs: `manifest.json` (`format`, `pack_id`, `version`, `entry`, file SHA-256s)
  + `manifest.sig` (Ed25519 over `"tamma-brain-pack-manifest:v1\n" ‖ manifest bytes`).
* Validation before swap: signature → paths → digests → unlisted files → full compile
  (targets, reachability, child references, recursion bound, exact calls, templates).
* Registry states: `active` (new runs), `canary` (opted-in tenants), `draining`
  (pinned runs only), `retired` (`410 WORKFLOW.VERSION_RETIRED`). Reads are lock-free
  (`ArcSwap`); writes build a new state and swap atomically. Versions are immutable.
* Each workflow declares `min_protocol` (1 or 2, default 1). A client is only started
  on a workflow it supports. When the active pack's copy needs v2, a v1 client falls back
  to the newest draining pack whose copy supports v1; otherwise start fails with
  "update required".

## Tamma AI Lite (pack backend)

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
* **Waits and resume** use the same `POST /v1/workflows/respond` contract as Elsa
  cells: `wait_id` + `choice` (+ `answer`, `answered_by`) for a pending wait, or
  `resume_state` (`suspended` / `interrupted`) for a run the client stopped. An
  expired wait halts with `wait_expired` on v2 (`run_expired` on v1). v1 runs never
  receive `await_human`.
* **Run events** (`POST /v1/workflows/events`) use the same event kinds as Elsa cells.
  The gateway's pack backend keeps them in memory per process; Lite on Cloudflare keeps
  them in the seat's Durable Object (see [`LITE-CLOUDFLARE.md`](LITE-CLOUDFLARE.md)).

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

`{…}` are Redis Cluster hash tags, so each script's keys share a slot. Scripts return
stored fingerprints and device keys, and the client compares them in constant time. Any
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
