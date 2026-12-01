# Tamma AI Lite on Cloudflare

Lite (the free tier) runs on Cloudflare, not on the Hetzner gateway. It serves the
same seat protocol (`start`, `next-step`, `respond`, `events`, `evaluate`,
`orc/decide`, device register and revoke) from a Rust Worker built from
`tamma-brain-core`.

```
Desktop ──► brain.tamma.dev ── router Worker (tamma-brain-router)
                                 ├─ Lite request ──► Lite Worker (tamma-brain-lite-worker)
                                 │                     └─► SeatObject "tenant/seat" (Durable Object, SQLite)
                                 │                            R2: signed packs + channel file
                                 └─ anything else ──► Hetzner gateway (unchanged)
```

## Crates

| Crate | Purpose |
|---|---|
| `tamma-brain-lite` | Host-neutral Lite: `SeatService` (the gateway's request steps over a `SeatStorage`), `Front` (seat routing), channel and bundle verification, and `tamma-brain-lite-tool`. Builds natively and for `wasm32`. |
| `tamma-brain-lite-worker` | Cloudflare entry points: the front Worker, `SeatObject`, `SqlSeatStorage`, R2 pack loading. |
| `tamma-brain-router` | The edge router: pure routing rules (tested natively) plus a Worker entry. |

## State

One Durable Object per seat holds everything the seat needs between requests, in
SQLite: devices and revocation tombstones, used DPoP proof ids, idempotent
responses, per-run high-water marks, run events and the daily start count. The
engine itself is stateless (state is in the sealed run token), so any number of
Worker isolates, and any restart of the object, serve the seat the same way. The
`state_in_storage` tests serve one seat from several independent instances over one
storage and restart them mid-run.

Only the per-seat rate limiter and anomaly counters are in memory; a restart resets
a seat's short-term budget and nothing else.

A request runs to completion inside the object without awaiting, so its storage
reads and writes are atomic for the seat. Storage errors fail closed: a proof id
that cannot be recorded counts as replayed, an unreadable high-water mark as
already answered.

## Who is Lite

* Lite accepts any valid seat with `tamma_ai_enabled`, whatever its tier, so a run
  started while free can finish after an upgrade. Hetzner still requires a paid tier.
* Lite seals run tokens with key ids **128–255** (enforced at startup); Hetzner uses
  0–127. Tokens from one engine never open on the other.
* Lite serves protocol v2 only. A v1 `start` gets `426 PROTOCOL.UPDATE_REQUIRED`.
* Free limits: 2 requests/s per seat (burst 20), 2 devices, 10 run starts per UTC
  day (`429 RATE_LIMITED` with `retry_after_ms` until midnight UTC). Step, loop and
  time limits come from the pack.

## Router rules

| Request | Goes to |
|---|---|
| `next-step`, `respond`, `events`, `evaluate`, `orc/decide` | Lite if the body's `run_token` key id is 128–255, else Hetzner |
| `start`, `devices/register` | Lite if the bearer's `seat_tier` is `free` (read, not verified), else Hetzner |
| `devices/revoke` | both; the answer that revoked something wins |
| anything else | Hetzner, untouched |

The router holds no keys. A forged tier only changes which backend rejects the
request. Beta accounts are issued `pro`, so they stay on full Elsa until the beta
ends. Deleting the router's route restores the direct path to Hetzner.

## Packs in R2

```
packs/<pack_id>/<version>/bundle.json   signed wire bundle, never overwritten
channels/lite.json                       signed channel file
```

The channel file names the `active`, `draining` and `retired` versions and a `seq`
that only goes up. It is signed with a pack key under its own domain string, so
bucket write access alone cannot change what Lite serves. Each seat object re-reads
it at most once a minute and refuses a `seq` lower than the highest it has seen or
than the Worker's `MIN_CHANNEL_SEQ` var. Raise `MIN_CHANNEL_SEQ` to the new `seq`
with every publish, so a seat that has never seen a channel cannot be handed an
older signed one.
New runs pin the active version; runs on a retired version get
`410 WORKFLOW.VERSION_RETIRED`.

Publishing:

```sh
tamma-brain-packtool sign <pack-dir> <pack-key>
tamma-brain-lite-tool bundle <pack-dir> <pack-pubkeys> > bundle.json
wrangler r2 object put <bucket>/packs/<id>/<version>/bundle.json --file bundle.json --remote
# write channel.json with a higher seq, then:
tamma-brain-lite-tool channel <pack-key> channel.json > lite.json
wrangler r2 object put <bucket>/channels/lite.json --file lite.json --remote
# then set MIN_CHANNEL_SEQ to the new seq in wrangler.toml and deploy
```

`tamma-brain-lite-tool check` verifies a channel and its bundles exactly as the
Worker will. Production packs and keys never live in this repository.

## Deploying

Both Workers build with `worker-build` (`cargo install worker-build`) and deploy with
`wrangler deploy [--env staging]` from their crate directory. See each
`wrangler.toml`. Lite secrets are set with `wrangler secret put`: `TOKEN_KEYS`
(`kid:base64url`, kid 128–255), `WATERMARK_KEY`, and optionally
`ADMIN_TOKEN_SHA256` (the same admin credential hash as the gateway, so the sign-in
service's revocations reach both engines).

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
