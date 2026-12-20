# Tamma Brain (`Tam-ma/tamma-brain`)

High-throughput, horizontally stateless Cloud Workflow Brain powering both **Tamma SaaS** (`Tam-ma/tamma`) and **Tamma Desktop** (`Tam-ma/tamma-desktop`).

## Architecture Principles

- **Split-Brain IP Protection:** The workflow catalog, stage graphs, branching/repair loops, scoring rubrics, and Orc playbooks live server-side. Clients receive **one compiled, task-specific ephemeral step directive at a time** — never raw reusable templates or full workflow graphs.
- **Horizontally Stateless & Sub-15ms Hot Path:** XChaCha20-Poly1305-sealed `run_token`s carry the compact stage cursor + seat/device binding with zero sticky sessions. Deterministic transitions and brief compilation execute in memory; audit telemetry flushes asynchronously.
- **Authenticated & Abuse-Resistant:** Per-seat EdDSA JWT + device-bound Ed25519 DPoP proof, Tamma AI entitlement gate, O(1) token-bucket + sliding-window anomaly limits, receipt idempotency, and per-seat invisible directive watermarking.
- **Pluggable, Versioned Playbook Packs:** Has no packs built in. Lite reads them from a signed flow store; the gateway's pack backend loads external **signed** packs via `TAMMA_BRAIN_PACK_DIR` or the admin publish API, with pin-on-start versioning, canaries, drain, rollback and retire.

- **Multi-Replica Shared Stores:** Set `TAMMA_BRAIN_REDIS_URL` and the DPoP replay store, idempotency cache, per-run high-water marks, device registry and tenant → cell pins move to Redis (atomic Lua scripts, rustls TLS, fail-closed), so any number of gateway replicas can run behind a load balancer.

- **Pool-Isolated Elsa Cells:** With `TAMMA_BRAIN_BACKEND=elsa_cells` the gateway forwards verified requests to the tenant's pinned .NET `Tamma.ElsaServer` cell. Desktop and SaaS cells form **strictly separate pools**. Each pool has its own HMAC service key and its own Postgres. A run is pinned to its pool and cell at start, so a cross-pool resume is refused with `403 CELL.POOL_MISMATCH`.

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the full design,
[`docs/LITE-CLOUDFLARE.md`](docs/LITE-CLOUDFLARE.md) for Lite on Cloudflare, and
[`docs/CELL-ARCHITECTURE.md`](docs/CELL-ARCHITECTURE.md) for the cell topology and the
`/internal/brain/v1/*` contract. [`docs/HETZNER-DEPLOYMENT.md`](docs/HETZNER-DEPLOYMENT.md)
covers deploying on Hetzner (recommended single-VPS Docker Compose + Cloudflare Tunnel
in `deploy/docker-compose.cells.yml`, plus optional multi-node OpenTofu/K3s reference
manifests in `deploy/hetzner/`).

## Workspace

| Crate | Purpose |
|---|---|
| `crates/tamma-brain-protocol` | Versioned (`v1`) wire DTOs + JSON Schema exporter (`schemas/v1/`) |
| `crates/tamma-brain-core` | Run tokens, auth/DPoP, pack compiler & registry, engine, cell directory & service signatures, watermarking, limits, idempotency/audit |
| `crates/tamma-brain-redis` | Redis-backed `ReplayStore`, `IdempotencyStore`, `DeviceRegistry` and `TenantCellStore` + an in-process RESP2 mock (feature `mock`) for tests |
| `crates/tamma-brain-server` | `axum` HTTP/1.1 + h2c server, `WorkflowBackend` (pack engine / Elsa cells) and the `tamma-brain-packtool` CLI |
| `crates/tamma-brain-lite` | Tamma AI Lite, host-neutral: per-seat service over a storage trait, seat routing, reader of the signed flow store |
| `crates/tamma-brain-lite-worker` | Lite on Cloudflare: front Worker, one Durable Object per seat (SQLite), packs in R2 |
| `crates/tamma-brain-router` | Edge router for `brain.tamma.dev`: Lite requests to the Lite Worker, the rest to Hetzner |

## Endpoints

| Method | Path | Auth |
|---|---|---|
| `GET` | `/healthz`, `/readyz`, `/version`, `/v1/metrics` | none |
| `POST` | `/v1/devices/register` | seat bearer + self-signed DPoP |
| `POST` | `/v1/devices/revoke` | seat bearer + active-device DPoP (own seat), or admin bearer |
| `POST` | `/v1/seats/erase` | admin bearer only (account deletion; see `docs/CELL-ARCHITECTURE.md`) |
| `POST` | `/v1/workflows/start` · `/next-step` · `/evaluate` | seat bearer + device DPoP |
| `POST` | `/v1/orc/decide` | seat bearer + device DPoP |
| `GET` | `/v1/admin/packs` | admin bearer |
| `POST` | `/v1/admin/packs/publish` · `/activate` · `/retire` | admin bearer |
| `GET` | `/v1/admin/cells` | admin bearer |
| `POST` | `/v1/admin/cells/register` · `/drain` · `/offline` | admin bearer |
| `POST` | `/v2/github/webhook` | GitHub HMAC (`X-Hub-Signature-256`); payload reduced to ids, never stored or logged |
| `GET` | `/v2/github/install` | seat bearer + device DPoP |
| `GET` | `/v2/github/callback` | single-use `state` from `/install` |
| `GET` | `/v2/github/installations` | seat bearer + device DPoP |
| `POST` / `DELETE` | `/v2/github/bindings` | seat bearer + device DPoP |
| `GET` | `/v2/events?cursor=&wait=` | seat bearer + device DPoP (long-poll, up to 55 s) |

All seat endpoints require a paid seat with Tamma AI enabled; otherwise they return
`403 ENTITLEMENT.TAMMA_AI_REQUIRED` before any engine or rate-limit work.

The `/v2/github/*` and `/v2/events` endpoints serve the Tamma Desktop GitHub App; see
[`docs/GITHUB-APP.md`](docs/GITHUB-APP.md).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
TEST_REDIS_URL=redis://127.0.0.1:6379/ cargo test -p tamma-brain-redis -- --ignored  # optional: real Redis
cargo run -p tamma-brain-protocol --bin export-schemas   # regenerate schemas/v1
./scripts/no-secrets-guard.sh
```

Run locally on the tests' sample pack (dev mode generates ephemeral token/watermark keys):

```sh
mkdir -p packs/private/sample
cp crates/tamma-brain-core/tests/sample-packs/sample/1.1.1.json packs/private/sample/pack.json
cargo run -p tamma-brain-server --bin tamma-brain-packtool -- keygen packs/private/key
cargo run -p tamma-brain-server --bin tamma-brain-packtool -- sign packs/private/sample packs/private/key
TAMMA_BRAIN_PACK_DIR=packs/private/sample \
TAMMA_BRAIN_PACK_PUBKEYS="$(cat packs/private/key.pub)" \
TAMMA_BRAIN_DEV_MODE=1 \
TAMMA_BRAIN_SEAT_PUBKEYS="dev:<base64url ed25519 public key>" \
cargo run -p tamma-brain-server --bin tamma-brain-server
```

Configuration variables are documented in `crates/tamma-brain-server/src/config.rs`.

Container image: `.github/workflows/release-image.yml` publishes a multi-arch
(`linux/amd64`, `linux/arm64`) distroless, non-root image to
`ghcr.io/tam-ma/tamma-brain`. It is tagged `sha-<short>` and `latest` from `main`, and
`<semver>` from `v*` tags. Build it locally with
`docker buildx build --platform linux/amd64,linux/arm64 -t tamma-brain-server .`.

## Private production packs

This repository is public. Production playbooks are **never** committed: author them
outside the repo, sign them, and mount or publish them.

```sh
tamma-brain-packtool keygen ./pack-signing.key          # writes .key (0600) and .key.pub
tamma-brain-packtool sign   ./my-pack ./pack-signing.key
tamma-brain-packtool verify ./my-pack "$(cat ./pack-signing.key.pub)"
tamma-brain-packtool bundle ./my-pack > publish.json    # body for POST /v1/admin/packs/publish
```

`packs/private/` is git-ignored for local experiments.
