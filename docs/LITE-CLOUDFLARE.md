# Tamma AI Lite on Cloudflare

Lite (the free tier) runs on Cloudflare, not on the Hetzner gateway. It serves the
same seat protocol (`start`, `next-step`, `respond`, `events`, `evaluate`,
`orc/decide`, device register and revoke) from a Rust Worker built from
`tamma-brain-core`.

```
Desktop ──► brain.tamma.dev ── router Worker (tamma-brain-router)
                                 ├─ Lite request ──► Lite Worker (tamma-brain-lite-worker)
                                 │                     └─► SeatObject "tenant/seat" (Durable Object, SQLite)
                                 │                            R2: packs + signed index
                                 └─ anything else ──► Hetzner gateway (unchanged)
```

## Crates

| Crate | Purpose |
|---|---|
| `tamma-brain-lite` | Host-neutral Lite: `SeatService` (the gateway's request steps over a `SeatStorage`), `Front` (seat routing), and the flow store reader (`PackCache`). Builds natively and for `wasm32`. |
| `tamma-brain-lite-worker` | Cloudflare entry points: the front Worker, `SeatObject`, `SqlSeatStorage`, reading the flow store. |
| `tamma-brain-router` | The edge router: pure routing rules (tested natively) plus a Worker entry. |

## State

One Durable Object per seat holds everything the seat needs between requests, in
SQLite: devices and revocation tombstones, used DPoP proof ids, idempotent
responses, per-run high-water marks, run events, each run's newest token and the daily
start count. The engine itself is stateless (state is in the sealed run token), so any number of
Worker isolates, and any restart of the object, serve the seat the same way. The
`state_in_storage` tests serve one seat from several independent instances over one
storage and restart them mid-run.

Only the per-seat rate limiter and anomaly counters are in memory; a restart (or
eviction of an idle object) resets a seat's short-term budget and nothing else. The
optional daily start cap (off by default, `DAILY_RUN_STARTS = 0`) is in storage, so it
survives restarts.

A paid seat may have a device on both engines (`/v1/lite/devices/register`). So a
seat revoke signed by a device Lite does not know (registered only on the full Brain)
is still applied on Lite. Lite verifies the seat bearer and the proof's method, path,
bearer hash and time, but it cannot check the signature without the key. That
authority only revokes: a stolen bearer could at worst revoke the seat's own Lite
devices. A revoke, seat or admin, of a device id Lite never saw leaves a tombstone
(at most 256 per seat), so that device cannot enrol on Lite later.

Device rows and revocation tombstones are kept for the life of the seat object; only
proofs, cached answers, high-water marks, run events and kept tokens expire.

**Retention.** The privacy policy promises that run data is deleted within 48 hours
of the run's last activity, and never kept more than 7 days after the run starts.
Lite keeps that promise with the object's alarm, not with requests, so a seat that
goes quiet (or whose object is evicted) loses its data on time all the same
(`tamma_brain_lite::retention`):

| Rows | Deleted |
|---|---|
| Runs and their events | 47 hours after the run's last event, or 7 days less an hour after its first (`RUN_DATA_RETENTION_MS`, `RUN_DATA_MAX_AGE_MS`), whichever is sooner |
| Cached answers (idempotency) | 15 minutes after they were stored |
| High-water marks (a 16-byte run scope and a step number; no run content) | 48 hours after their last write. They must outlive any run token (`run_ttl_ms` ≤ 48 h) |
| A run's newest token (`run_heads`), sealed, for `/v1/lite/workflows/continue` | 47 hours after the last call of the run or of a run it started, or 7 days less an hour after its start. **Not while the run, or a run it started, waits for a person.** After the answer both times count again. Of a run that is over, the token is kept without the request |
| The numbering of a run's events, and which stage prompts it uses | 48 hours, and 7 days less an hour. Not before the run's newest token |
| Used proof ids | at their expiry (minutes), with any purge |

After every request the object makes sure its alarm fires no later than the moment
the oldest stored row expires (`retention::after_request`; it moves the alarm only
earlier). When the alarm fires it purges what has expired and sets the alarm for the
next expiry, or clears it when nothing is left (`retention::on_alarm`). A purge that
fails, or storage that cannot be read, sets the alarm again a minute later. The hour
of margin covers a late or retried alarm. Each request also purges opportunistically
(every 256th request an object instance serves).

A run cannot be active for long anyway: the engine ends it at its pack's
`run_ttl_ms`, which pack validation caps at 48 hours, so its last activity is within
48 hours of its start. The 7-day cap does not depend on that. A run's start time is
kept in `run_starts`; a run stored before that table existed counts its last
activity as its start.

The object has a single alarm, and an erase owns it (below): the erase records when
the storage is to be deleted (`erase_at`), and while that is pending requests never
touch the alarm, and an alarm that fires early is set back to the erase time, never
later. The erase has already deleted the run data, so retention has nothing to do.

**Seat erasure** (`POST /v1/seats/erase`, admin bearer only, for account deletion).
The front sends it to the seat's object, which serves it before loading packs: an
erase does not depend on R2 and never writes the channel high-water mark. If the
object is bound to another seat it answers `403`. Otherwise it deletes every cached
answer, high-water mark, run, run event, used proof id and named value except the
seat binding, turns every device into a tombstone with its key cleared, and adds an
erased-seat marker that refuses any further device registration. An object that
never served the seat stores only the seat binding and that opaque marker, as the
gateway does, so a bearer issued before the erase cannot enrol a first device. It
then records the time `SEAT_ERASE_GRACE_MS` (1 hour 5 minutes) later as `erase_at`
and sets the Durable Object alarm for it, replacing any retention alarm; when the
alarm finds the erase due it deletes all of the object's storage, marker, tombstones
and binding included. If the alarm cannot be set the call answers `503` and is
retried.

The grace period must outlive every seat bearer issued before the erase. The
verifier refuses a bearer whose `exp - iat` exceeds `MAX_SEAT_BEARER_TTL_S`
(3600 s, the issuer's cap in tamma-desktop-web `src/lib/seat.ts`), and the grace
period is that plus 5 minutes of clock skew. Raising the issuer's cap requires
raising both constants in `tamma-brain-core::auth`.

Known gap: the erase does not clear the object's in-memory state outside its
storage — the pack engine's watermark attribution ledger and the verified-bearer
cache. They hold no device keys and go when the runtime evicts the object (the
alarm also drops the cached service).

A request runs to completion inside the object without awaiting, so its storage
reads and writes are atomic for the seat. Storage errors fail closed on the security
paths: a proof id that cannot be recorded counts as replayed, an unreadable
high-water mark as already answered, an answer that cannot be cached as a conflict,
and an unreadable seat binding, start count or channel `seq` as unavailable
(`503 CELL.UNAVAILABLE`). An unreadable device count reads as "full".

## Who is Lite

* Lite accepts any valid seat with `tamma_ai_enabled`, whatever its tier, so a run
  started while free can finish after an upgrade. Hetzner still requires a paid tier.
* A paid seat can choose Lite on purpose (benchmarks, trying the free tier): it
  registers its device with `POST /v1/lite/devices/register` and starts with
  `POST /v1/lite/workflows/start` (`docs/DESKTOP-CLIENT.md`).
* Lite seals run tokens with key ids **128–255** (enforced at startup); Hetzner uses
  0–127. Tokens from one engine never open on the other.
* Lite serves protocol v2 only. A v1 `start` gets `426 PROTOCOL.UPDATE_REQUIRED`.
* Limits: 2 requests/s per seat (burst 20) and 2 devices. No daily cap on run starts
  (`DAILY_RUN_STARTS = 0`); a value above 0 caps starts per seat per UTC day
  (`429 RATE_LIMITED` with `retry_after_ms` until midnight UTC). Step, loop and time
  limits come from the pack.

## Router rules

| Request | Goes to |
|---|---|
| `next-step`, `respond`, `events`, `evaluate`, `orc/decide` | Lite if the body's `run_token` key id is 128–255, else Hetzner |
| `start`, `devices/register` | Lite if the bearer's `seat_tier` is `free` (read, not verified), else Hetzner |
| `lite/workflows/start`, `lite/devices/register` | Lite, whatever the tier: the caller chose Lite. The DPoP proof binds the path, so the choice is signed. No fallback: if Lite is down the caller gets `503 CELL.UNAVAILABLE` |
| `GET lite/workflows/catalog` | Lite, whatever the tier, as `lite/workflows/start` (no body; the proof binds `GET` and the path). No fallback |
| `devices/revoke` | both at once. If Hetzner revoked the device, that answer stands whatever Lite's state. Otherwise the revoke is settled only when every engine that may hold the device answered: a broken Lite, an unreachable Hetzner, or Lite refusing an admin revoke gives `503` (retry; revokes are idempotent). A seat revoke is answered by whichever engine knows the device |
| `seats/erase` | both at once (admin only). Done only when both answer 2xx **and** the erase is written to the erasure log (below); Hetzner's own 4xx refusal (bad id or credential) is passed through; anything else is `503` (retry; erasure is idempotent) |
| `/v1/lite/flow-store/*` (the flow-store relay) | Not through the router: the Lite Worker has its own, more specific route for it (`wrangler.toml`), so a Lite rollback, which deletes only the router's route, never cuts the cells off. Were the router to see one: Lite alone, every status passed through, a query refused with `400`, `503` if Lite is unreachable |
| `DELETE /v2/github/installations` | Hetzner; a 2xx is passed on only once the disconnect is in the erasure log, with `"logged":true`; otherwise `503` (retry) |
| other `/v2/github/*`, `/v2/events` (Tamma Desktop GitHub App) | Hetzner, body streamed, never read or logged (`docs/GITHUB-APP.md`) |
| anything else | Hetzner, untouched |

The router holds no keys. A forged tier only changes which backend rejects the
request. Beta accounts are issued `pro`, so they stay on full Elsa until the beta
ends. Deleting the router's route restores the direct path to Hetzner.

The router fails open. If its own logic errors, or Lite is unreachable or answers
5xx for a request routed by seat tier, it sends the request to Hetzner as if the
router were not there, and logs the failure. Only a request carrying a Lite run
token cannot fall back (Hetzner cannot open it): it gets Lite's own `503`, or the
router's `503 CELL.UNAVAILABLE` with `Retry-After`. Revocation is the other
exception (see the table): it is never reported as done while the engine that may
hold the device could not answer.

## Erasure log

A backup restore of the Hetzner Redis would bring back every seat erased after
that backup. So the router records each completed erase in the Workers KV
namespace bound as `ERASURE_LOG`, outside every backed-up store. After a restore,
the runbook replays every entry newer than the backup (`docs/BACKUPS.md`, "After
a restore").

- **What an entry holds:** opaque ids and a time, nothing else. The key is
  `erase/<ms>/<tenant_id>/<seat_id>` (`<ms>` is the Unix time in milliseconds,
  13 digits, so keys sort by time) and the value is `1`. The format lives in
  `tamma_brain_protocol::erasure_log`, shared by the router (writer) and the
  gateway's `tamma-brain-server erase-seats` (reader).
- **GitHub disconnects:** `DELETE /v2/github/installations` writes
  `github-disconnect/<ms>/<tenant_id>/<seat_id>` the same way, after Hetzner
  answered 2xx and before the router does. The replay then deletes only the seat's
  GitHub connection (`docs/GITHUB-APP.md`, "Disconnect").
- **How long:** each entry is written with a 30-day TTL, the lifetime of the
  backups (R2 lifecycle rule on `tamma-backups`). The replay refuses a backup the
  log no longer fully covers (older than 30 days less two hours).
- **When:** only after both engines answered 2xx, and before the router answers.
  A failed write, or a missing binding, answers `503 CELL.UNAVAILABLE`. The
  sign-in service retries erasure jobs until it gets a 2xx, and the retried erase
  (idempotent on both engines) writes the entry again. So a 2xx from the router
  always means the erase is logged, and the router says so: its answer is
  `{"erased":true,"logged":true}`. The engines never set `logged`, and callers
  treat an erase as complete only when it is `true`. A Hetzner 4xx refusal is not logged: nothing
  was erased.
- **Logs and metrics** stay counts-only: the router logs that a write failed,
  never the ids.
- **Where the data lives:** Workers KV stores data in Cloudflare's central stores
  and caches it at the edge. Unlike the `tamma-backups` bucket, it has no EU
  jurisdiction setting. It holds only the opaque ids the erase endpoint takes. KV
  was chosen over an R2 bucket because `wrangler kv key list` lists it with the
  existing deploy token; wrangler cannot list R2 objects.

**What bypasses the log.** Only erases that go through the router are logged.
While the `brain.tamma.dev/*` route is off (`route=off`, or before the first
`route=on`), the sign-in service's erase reaches Hetzner directly: Hetzner erases,
Lite and the log do not see it. Hetzner's answer has no `"logged":true`, so the
sign-in service keeps the job pending (D1 `erasure_jobs`, outside the Hetzner
backups) and retries it until the route is back. The retry goes through the router
and writes the log. The same holds if the sign-in service's `TAMMA_BRAIN_URL` ever
points at a tunnel or origin hostname instead of `https://brain.tamma.dev`: its
erases would never complete. That shows up as stuck jobs, not as a silent gap.

**Creating the namespace (owner, once; done).** The namespaces exist and their
ids are in the router's `wrangler.toml`. If an id is ever reset to a placeholder
or names a namespace missing from the account, **Deploy Tamma AI Lite**
(`route=on`) stops before deploying anything, the weekly restore test fails, and
the restore runbook's replay step stops. A router deployed by hand without the binding
answers every erase with `503`.

```sh
cd crates/tamma-brain-router
wrangler kv namespace create tamma-brain-erasure-log            # production
wrangler kv namespace create tamma-brain-erasure-log-staging    # staging
```

Put each printed id in `wrangler.toml` (`[[kv_namespaces]]` for production,
`[[env.staging.kv_namespaces]]` for staging), merge, then run **Deploy Tamma AI
Lite** with `route=on`. The deploy checks that the namespace exists. After the
contract it checks that the contract's own erase (a synthetic seat) is in the log.
The org `CLOUDFLARE_API_TOKEN` needs **Workers KV Storage: Edit** on the account.

## Packs: the flow store

Lite's packs are not in this repository's deploy. The CI of Tam-ma/flows publishes
them to the R2 bucket `tamma-flows-lite` after a merge there, and the Worker reads
them through the binding `FLOWS`. `docs/STORE.md` in that repository is the contract.

```
<channel>/index.json                  signed index: every version, and the active one
<channel>/flows/<pack>/<version>.json a pack, never overwritten
```

`<channel>` is the Worker's `FLOW_CHANNEL`: `production`, or `staging` for the staging
Worker. Merging to this repository is not needed to ship a pack, and merging there does
not deploy a Worker.

**Trust.** Other repositories' CI can write to the bucket, so the Worker believes
nothing in it that the index does not vouch for:

- The index must be signed by a key in `FLOW_PUBKEYS` (the current and the next key of
  `keys.json` in Tam-ma/flows) and be made for `lite` and this channel.
- A seat remembers the highest `seq` it has trusted. It refuses a lower one, and the
  same one with other content.
- Every pack must have the size and SHA-256 that the index lists.

There is no revocation and no expiry: whoever can write to the bucket can keep a seat
on an index it has already trusted, or give a new seat an older signed one. To drop a
key, take it out of `FLOW_PUBKEYS` and deploy.

**Which version runs.** A new run starts on the newest version that is not newer than
the active one, whose `requires` this gateway meets, and that loads. A version that
does not load is skipped and logged (1.0.0 serves protocol v1, which Lite never does).
A run stays on the version it started on, and Lite loads that version by the run's
token, whatever is active by then. Versions are read when first needed. A seat records
the hash it first had for a version, and never runs other content under that version.

**When something is wrong.** The index is read again at most once a minute. If it
cannot be read or trusted, or a file does not match it, a seat keeps the last good set
of versions it was using. A seat that has none yet answers `503` with a retry: for
every start without an index, or for the starts of the pack whose file is bad. What
failed is read again after 10 seconds at the earliest. The log names versions and
reasons, never a pack's content.

**Gateway rollback.** Runs pinned to a version that needs a newer gateway get
`503 WORKFLOW.NEEDS_GATEWAY` with `needs_gateway` (such as `>=0.3.0`). That writes
nothing to the run: its answers, step position and events stay as they were. Once the
gateway is upgraded the same run token and receipt are accepted, as long as the token
has not expired; each retry needs a fresh DPoP proof, as always (a refused request uses
its proof up). Refused requests do not use the seat's rate budget, up to a second
budget of the same size. The optional `ENGINE_CAP` var makes a gateway act as an older
engine.

**Going back to an older pack** is a new version with the old content, in Tam-ma/flows.

**What is live:** `GET https://brain.tamma.dev/v1/lite/flows` needs no sign-in and
answers `{"channel", "seq", "commit", "packs": {"reference": "1.1.0"}}`: what new runs
start on, and the index it was chosen from. It can lag a publish by about a minute, and
each seat reads the store by itself.

**Turning a workflow off:** a pack's entry in the signed index may carry
`"workflows": {"<workflow_id>": {"enabled": false}}`. New runs of that workflow, where
they would pin that pack, are refused with `409 WORKFLOW.NOT_AVAILABLE` and the neutral
message "This workflow is not available right now."; the same id in another pack is
another flow. A workflow whose spawn tree (its fan-out stages' `spawn` entries, at any
depth, in the same pack) reaches one turned off there is refused and listed the same way,
and logged by id once per seat object each time that list changes (each seat has its own
pack cache); runs already going still spawn it. A
missing map, workflow or flag means enabled; `enabled` must be a JSON
boolean, or the whole index is refused and the seat keeps its last good one. Runs already
going carry on, and a replayed start answers as before. Turning it back on is a newer
index without the flag. Lite only; there is no pack-level flag.

**The workflow catalog:** `GET /v1/lite/workflows/catalog` answers what a start from
this client would pin, signed in and limited exactly as `POST /v1/lite/workflows/start`
(seat bearer, Tamma AI, a DPoP proof bound to `GET` and the path), and negotiated from the
same headers (`x-tamma-protocol-version`, `x-tamma-client-capabilities`; `426` below the
client floor). No body:

```json
{"protocol_version": "v2", "pack_version": "reference@2.0.0",
 "workflows": [{"id": "…", "title": "…", "workflow_version": "2.0.0", "tier": "lite",
   "delivers_changes": true, "roles": ["planner", "developer"], "available": true}]}
```

Workflows are sorted by `id`. The catalog decides each workflow by the same check a start
makes of it (`workflow_gate` in `seat.rs`). It leaves out what this client can never start:
flows only a parent run starts, flows above the client's protocol (a v1 client gets an empty
list), and flows needing a capability the client does not declare (`reads_stages`, here or
in a child the flow can start). `delivers_changes` says a stage delivers the change (a
start's answer says it too); `roles` are the stages' roles, each once, in stage order;
`available: false` marks a workflow turned off as above, with the neutral
`unavailable_reason` "This workflow is not available right now.". `pack_version` is the pack every listed workflow pins, left out when
they pin more than one. Never steps, briefs, limits, gates or thresholds. A strong `ETag`
(the body's SHA-256, so a new flag changes it) comes with
`cache-control: private, no-cache`; an `If-None-Match` of `*`, or a list of entity tags
naming it (weakly compared), gets `304`. Without a readable index, or while new runs wait
for a newer gateway, it is `503` with a retry, naming no pack.

**The brain flow store relay.** Elsa cells read the brain flow store (bucket
`tamma-flows-brain`, binding `BRAIN_FLOWS`, production only) through
`GET https://brain.tamma.dev/v1/lite/flow-store/<channel>/<key>` (a route of the Lite
Worker itself, not the router's). It is read-only: one
object per request, from a channel in `BRAIN_FLOW_CHANNELS` (default `production`), never a
listing. The Worker does not check the object: the cells check the index's signature
and every file's hash themselves.

Each request is signed with a relay key:

| Header | Value |
|---|---|
| `x-tamma-flow-relay-kid` | the key's id, `[a-z0-9-]{1,32}` |
| `x-tamma-flow-relay-ts` | Unix time in milliseconds, within 2 minutes of the Worker's |
| `x-tamma-flow-relay-sig` | lowercase hex HMAC-SHA256 with the 32-byte key over `tamma-flow-relay:v1\nGET\n<path>\n<ts>\n<kid>\n` |

`<path>` is the URL path as sent. Test vector: key bytes `0..31`, id `r-test`,
ts `1800000000000`, path `/v1/lite/flow-store/production/index.json` gives
`bc6de0133c46585a88b0ecdbb2075bf75669d864c09a787344005ed8afc7d9a8`.

Answers:
- `200`: the object's bytes.
- `401`: a bad or missing signature.
- `400`: a malformed key or a query.
- `404`: no such object, or another channel.
- `405`: any method but GET.
- `502` `TOO_LARGE`: over 8 MiB.
- `503`: no keys set, or the bucket failed; `Retry-After: 30`.

Every answer is `no-store`. The secret `FLOW_RELAY_KEYS` (`kid:base64url[,kid:base64url]`)
is set by the Hetzner deploy alone (`docs/HETZNER-DEPLOYMENT.md`, "The flow-store relay
key"). Without it the relay serves nothing. A second reader, the SaaS API, has its own
secret, `FLOW_RELAY_API_KEYS` (see [Registering a relay reader](#registering-a-relay-reader)).
The Lite deploy checks first that its token
can read `tamma-flows-brain`: the error names a missing right or the bucket's
jurisdiction. It also checks afterwards that both relay secrets it found are still set.

**Check a store folder** with the Worker's own code and keys, before or after
publishing:

```sh
tamma-brain-flows store <dir> [--channel staging] [--keys <keys.json>] [--list]
```

`<dir>` holds the channel's folder. It fails if the signature or any listed file is
wrong, if this build cannot load a version, other than for needing a newer gateway or
serving protocol v1 (a run may be on it), if a pack has no version to start, or if two packs start the same workflow. It
prints what new runs will start on. `--keys` takes a file like `keys.json` in
Tam-ma/flows and trusts those keys alone. `--list` only checks the index and prints the
files it lists.

**Rolling back the Worker.** Deploy an older one that reads this store. The ones before
it read a signed channel in the bucket `tamma-brain-lite-packs`, which stays but has
1.1.0 and nothing newer. Once a newer version is published, do not go back to those:
runs on the newer version would get `404` until a Worker that reads the store is live
again. Their tokens stay good until they expire.

### Registering a relay reader

The relay has two readers, each with its own Worker secret and its own writer. Both
read the same thing: one object of a served channel per signed `GET`, nothing else.

| Secret | Reader | Key ids | Written by |
|---|---|---|---|
| `FLOW_RELAY_KEYS` | the Elsa cells | not starting with `api-` (`r-…`) | the Hetzner deploy (`deploy/hetzner/flow-relay-keys.sh`) |
| `FLOW_RELAY_API_KEYS` | the SaaS API (Tamma.Api) | each starting with `api-` | **Flow relay API key** in Tam-ma/tamma (`.github/workflows/flow-relay-api-key.yml`: manual, `main` only) |

Nothing in this repository writes `FLOW_RELAY_API_KEYS` (`scripts/test-lite-rollback.sh`
checks that). `deploy/hetzner/flow-relay-keys.sh` is not reused for it: it keeps the
cells' rotation state on the Hetzner server.

Both secrets have the same format: `kid:base64url[,kid:base64url]`, one or two keys,
newest first, each a random 32 bytes (unpadded base64url, 43 characters), ids
`[a-z0-9-]{1,32}`, distinct. A key is made like the cells' are:

```sh
head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n'
```

The Worker reads both on every relay request (`RelayKeys::from_secrets` in
`crates/tamma-brain-core/src/flow_relay.rs`):

- `FLOW_RELAY_API_KEYS` absent, empty or blank: no API reader; the cells are served as
  before.
- An id in both lists, read from the raw entries before either list's own rules (for
  example a cell's `r-…` id written into `FLOW_RELAY_API_KEYS`): the relay serves
  nothing, **to the cells too** (`503`), and logs
  `flow store relay: FLOW_RELAY_API_KEYS: key id <id> is also in FLOW_RELAY_KEYS`.
- A bad `FLOW_RELAY_KEYS` (does not parse, or holds an `api-` id): the relay serves
  nothing, as it always has.
- A bad `FLOW_RELAY_API_KEYS` otherwise (does not parse, an id without `api-`, more
  than two keys): the whole API list is refused, so there is no API reader, and the
  cells are still served. The Worker logs
  `flow store relay: API reader refused: FLOW_RELAY_API_KEYS: <reason>` on each relay
  request. No log line carries key material.
- `FLOW_RELAY_KEYS` absent: nothing is served, whatever `FLOW_RELAY_API_KEYS` holds.

The API signs exactly as a cell does (headers and test vector above), with its own key
id. To rotate its key, write `api-new:…,api-old:…`, move the API to `api-new`, then
write `api-new:…` alone.

The Lite deploy never writes either secret, and keeps both:

- Before it changes anything, it records which of the two Lite has
  (`deploy/lite/relay-secrets.sh record`); after setting its own secrets and after its
  last deploy, it fails red if one that was there is gone
  (`deploy/lite/relay-secrets.sh check`), naming the workflow that sets it again. The
  list must be a JSON array of entries with a non-empty string `name`, or it fails red.
- It refuses to start if the Lite `wrangler.toml` sets either name as a key, bare,
  quoted, dotted or inline, and also parses the file as TOML
  (`deploy/lite/relay-secrets.sh guard`).
- A rollback never puts either back: a Cloudflare 10220 refusal naming
  `FLOW_RELAY_KEYS` or `FLOW_RELAY_API_KEYS` is never forced (the route goes off), and
  no refusal is forced while a Hetzner deploy or a **Flow relay API key** run is in
  progress. After a rollback, each relay secret that was there must still be listed,
  or the route goes off.

Until `.github/workflows/flow-relay-api-key.yml` is on Tam-ma/tamma's `main`, GitHub
answers `404` when the rollback asks about its runs. That counts as "could not say",
so the rollback fails closed: a rollback that needs forcing turns the route off
instead, and its log says so. A rollback Cloudflare takes without forcing is not
affected.

Known limits:

- These checks read secret names, never values. A change that put an older
  `FLOW_RELAY_API_KEYS` value back under the same name would pass them.
- A race remains. The rollback asks GitHub whether a **Flow relay API key** run is in
  progress, then asks Cloudflare again, then forces. A run that starts and writes
  `FLOW_RELAY_API_KEYS` in that gap is not seen. The force then puts the recorded
  version's list back, which may be an older list or none at all. Either way the API
  gets `401` from the relay while the cells keep working. The Lite deploy may even pass
  its name checks: the force can restore the old value under the same name.
- Afterwards, an operator reruns Tam-ma/tamma's **Flow relay API key** workflow. It
  writes the current list again. Do the same after any failed Lite deploy that ran
  while that workflow ran.
- The other half of the coordination belongs to Tam-ma/tamma: its workflow is to
  wait while a **Deploy Tamma AI Lite** run is in progress. Until it does, an API key
  rotation must not be started during a Lite deploy.

## Deploying

Both Workers build with `worker-build` (`cargo install worker-build`) and deploy with
`wrangler deploy [--env staging]` from their crate directory. See each
`wrangler.toml`. Lite secrets are set with `wrangler secret put`: `TOKEN_KEYS`
(`kid:base64url`, kid 128–255), `WATERMARK_KEY`, and `ADMIN_TOKEN_SHA256`
(required: the same admin credential hash as the gateway, so the sign-in service's
revocations reach both engines).

The staging Lite Worker also trusts a test seat key (`lite-staging-test` in
`SEAT_PUBKEYS`) so the contract suite can mint seats. Production does not: the
deploy workflow generates a fresh key pair per run and trusts it only while the
contract runs.

### Production (`.github/workflows/deploy-lite.yml`)

Production deploys run only from GitHub Actions, with the org's
`CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` (the account that owns the
live `tamma.dev` zone).

**Deploys are automatic.** When CI passes on a push to `main` and that commit is
still `main`'s head, the workflow deploys it with `route=on`, like the Hetzner deploy
after **Release image**. There is no path filter, because Lite and the router build
from the shared crates. A commit that is no longer `main`'s head is skipped (checked
when the run starts and again on every attempt, re-runs included), so an older commit
never replaces a newer one. If the newest commit then fails CI, nothing deploys until
the next green push or a manual `route=on`. Setting the repository variable
`LITE_AUTO_DEPLOY` to `off` stops automatic deploys before they join the queue; manual
runs still work.

Run **Deploy Tamma AI Lite** by hand with:

- `route=on` (also what the automatic deploy runs, on `main`'s latest commit):
  checks the flow store with the code about to be deployed, deploys Lite with its secrets and the router, records the
  existing routes in the run summary, adds `brain.tamma.dev/*` → `tamma-brain-router`,
  waits until an unauthenticated revoke answers 503 (the router, not Hetzner),
  checks that `/v1/lite/flows` shows the store it checked, then runs the 16-check router contract (including a seat erase on both engines) against `https://brain.tamma.dev`,
  and checks that the contract's erase is in the erasure log. The contract is run
  again (backoff) only when it fails with a 401 whose body is exactly
  `{"code":"unauthorized","message":"unauthorized: invalid bearer"}`: an edge still
  serving the previous Lite version, which does not trust the run's contract key,
  after the warm-up passed (run 51113603515). All attempts fit in two minutes: each
  runs under `timeout` set to the time left, and one that ends past it fails.

  A failed deploy rolls back rather than turning the route off, but never leaves
  production worse than the route off; in doubt, the route goes off. Before
  deploying, the run records the Lite and router versions serving all traffic
  (`deploy/lite/record-version.sh`). A Lite version is recorded only if it is clean:
  its `SEAT_PUBKEYS` holds no `contract-<run>` key (a run that died before dropping
  it). Any failure or cancellation once Lite was deployed deploys those versions
  again (`deploy/lite/rollback.sh`). A version carries its secrets and vars, so this
  puts back the run's secrets and never trusts its contract key. Cloudflare refuses
  such a deployment (code 10220) and names the changed secrets; it is forced, once,
  only if the answer is exactly one 10220 error with a non-empty list of secrets
  this deploy sets; `ADMIN_TOKEN_SHA256` only if the recorded version's
  `ADMIN_HASH_FP` var (a fingerprint the run's last deploy sets) matches this run's
  admin hash, so admin erasures keep working; never if it names `FLOW_RELAY_KEYS` or
  `FLOW_RELAY_API_KEYS` (the relay's, never this deploy's); and only if neither a
  Hetzner deploy (the writer of `FLOW_RELAY_KEYS`) nor Tam-ma/tamma's **Flow relay API
  key** workflow (the writer of `FLOW_RELAY_API_KEYS`) is running, both known for sure
  (see [Registering a relay reader](#registering-a-relay-reader) for the race that
  remains and the `404` before that workflow exists), and a second
  refusal, asked right after that check, names the same kind of list. The route then stays only if it was on
  before the run and the rolled-back versions pass a check through it (the router
  answers, `/v1/lite/flows` is served, three times in a row, within two minutes).
  Otherwise the route is deleted. The run summary says which ("rolled back, route
  kept" or "route off") and the job stays red either way. A failure in the checks
  before the Lite
  deploy leaves the live route and Workers as they were. It refuses to start while the
  erasure-log namespace id in the router's `wrangler.toml` is a placeholder or
  missing from the account. Lite is redeployed without the
  contract key at the end. The run refuses to take over a `brain.tamma.dev/*`
  route that points at another Worker. It only reads the flow store.
- `route=off`: the rollback. Only deletes the route, so traffic goes straight to
  Hetzner again within a minute.

The workflow runs only from `main`. Runs share one queue, and GitHub keeps only one
waiting run: a newer run replaces a waiting one. Automatic runs that are switched off
or stale never join the queue, so with the variable set a waiting `route=off` stays.
To roll back:

1. Set the repository variable `LITE_AUTO_DEPLOY` to `off`, so no automatic
   deploy joins the queue.
2. Cancel any running or waiting deploy (cancelling a running one rolls back to
   the versions it replaced, and keeps the route only if they pass the check).
3. Run `route=off` if the route is still there.

To go live again, delete the variable (or set it to anything else) and run
`route=on`, or merge to `main`.

The `production` environment holds `LITE_TOKEN_KEYS`, `LITE_WATERMARK_KEY`,
`LITE_CONTRACT_ADMIN_TOKEN` and the gateway's
`TAMMA_BRAIN_ADMIN_TOKEN_SHA256`, which Lite reuses.

**Rotating the admin token** takes two steps, because `GITHUB_TOKEN` cannot write
secrets in this repo or in tamma-desktop-web:

1. Generate a token locally and, without printing it, set
   `TAMMA_BRAIN_ADMIN_TOKEN_SHA256` (its SHA-256) and `LITE_CONTRACT_ADMIN_TOKEN`
   in this repo's `production` environment, and `TAMMA_BRAIN_ADMIN_TOKEN` in
   tamma-desktop-web's `production` environment.
2. Redeploy the gateway (**Deploy Hetzner Docker Compose**), the sign-in service
   (tamma-desktop-web **deploy**, `production`) and Lite (this workflow).

Doing it in one job needs a GitHub App or fine-grained token with
Secrets and Environments write on both repositories.

## Contract tests

`cargo test -p tamma-brain-lite` runs the contract in-process (one instance, and
five rotating instances). The same scenarios run against a deployment:

```sh
LITE_CONTRACT_URL=https://<lite-host> \
LITE_CONTRACT_SEAT_KEY=<test seat key seed> LITE_CONTRACT_SEAT_KID=<kid> \
LITE_CONTRACT_ADMIN_TOKEN=<admin token> \
  cargo test -p tamma-brain-lite --test contract contract_over_http -- --nocapture

# through the router (also checks that paid seats and Hetzner tokens pass through)
LITE_ROUTER_URL=https://<router-host> ... --test contract router_over_http
```
