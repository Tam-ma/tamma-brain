# Tamma Brain (`Tam-ma/tamma-brain`)

High-throughput, horizontally stateless Cloud Workflow Brain powering both **Tamma SaaS** (`Tam-ma/tamma`) and **Tamma Desktop** (`Tam-ma/tamma-desktop`).

## Architecture Principles

- **Split-Brain IP Protection:** The workflow catalog, stage graphs, branching/repair loops, scoring rubrics, and Orc playbooks live server-side. Clients receive **one compiled, task-specific ephemeral step directive at a time** — never raw reusable templates or full workflow graphs.
- **Horizontally Stateless:** XChaCha20-Poly1305-sealed `run_token`s carry the compact stage cursor + seat/device binding with zero sticky sessions. Audit telemetry flushes asynchronously.
- **Authenticated & Abuse-Resistant:** Per-seat EdDSA JWT + device-bound Ed25519 DPoP proof, Tamma AI entitlement gate, O(1) token-bucket + sliding-window anomaly limits, receipt idempotency, and per-seat invisible directive watermarking.
- **Playbooks Are Data:** No playbook is built in. Lite reads signed packs from a flow store, and the Elsa cells have their own flows. A run stays on the version it started with.

- **Multi-Replica Shared Stores:** Set `TAMMA_BRAIN_REDIS_URL` and the DPoP replay store, idempotency cache, per-run high-water marks, device registry and tenant → cell pins move to Redis (atomic Lua scripts, rustls TLS, fail-closed), so any number of gateway replicas can run behind a load balancer.

- **Pool-Isolated Elsa Cells:** The gateway forwards verified requests to the tenant's pinned .NET `Tamma.ElsaServer` cell. Desktop and SaaS cells form **strictly separate pools**. Each pool has its own HMAC service key and its own Postgres. A run is pinned to its pool and cell at start, so a cross-pool resume is refused with `403 CELL.POOL_MISMATCH`.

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
| `crates/tamma-brain-server` | `axum` HTTP/1.1 + h2c server, which forwards runs to the Elsa cells |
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
| `GET` | `/v1/admin/packs` | admin bearer; always an empty list |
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

Run a playbook locally on the Lite Worker with `tamma-brain-flows run`; see
[`docs/FLOW-RUNNER.md`](docs/FLOW-RUNNER.md).
How flows are written and what they can do is in the
[flows guide](https://github.com/Tam-ma/tamma/blob/main/docs/guides/flows.md). The gateway needs Elsa cells to run
anything; `deploy/docker-compose.cells.yml` starts both.

Configuration variables are documented in `crates/tamma-brain-server/src/config.rs`.

Container image: `.github/workflows/release-image.yml` publishes a multi-arch
(`linux/amd64`, `linux/arm64`) distroless, non-root image to
`ghcr.io/tam-ma/tamma-brain`. It is tagged `sha-<short>` and `latest` from `main`, and
`<semver>` from `v*` tags. Build it locally with
`docker buildx build --platform linux/amd64,linux/arm64 -t tamma-brain-server .`.

## Production playbooks

This repository is public. Production playbooks are **never** committed here: they are in
the flows repository, whose CI signs them and sends them to their flow stores.
`packs/private/` is git-ignored for local experiments.
