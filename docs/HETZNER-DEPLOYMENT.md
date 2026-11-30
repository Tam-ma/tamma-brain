# Hetzner Deployment Guide

This guide covers deploying the `tamma-brain` gateway, Redis, and the two isolated Elsa cell
pools (Desktop and SaaS) on Hetzner with Cloudflare in front.

| Path | Role | Recommended? |
|---|---|---|
| [`deploy/docker-compose.cells.yml`](../deploy/docker-compose.cells.yml) | **Single Hetzner VPS + Docker Compose + Cloudflare Tunnel** | **Yes — default for launch, testing & production up to high load** |
| [`deploy/hetzner/tofu/`](../deploy/hetzner/tofu) + [`deploy/hetzner/k8s/`](../deploy/hetzner/k8s) | Multi-node self-managed K3s cluster via OpenTofu + Kustomize | **Optional reference only** — requires ongoing Kubernetes maintenance (k3s upgrades, CSI/CCM, autoscaler); do not use without a dedicated ops/SRE owner |

---

## 1. Recommended Setup: Single Hetzner VPS + Docker Compose + Cloudflare Tunnel

### Why start here

* **Single-server economics** — start on one shared-vCPU Hetzner Cloud VPS (e.g. `CPX31` 4 vCPU / 8 GB RAM or `CPX41` 8 vCPU / 16 GB RAM) or a Hetzner dedicated root server (`AX` series, which often gives far more CPU/RAM per dollar than dedicated-vCPU `CCX` cloud instances — check `hetzner.com` for current regional pricing).
* **Zero Kubernetes overhead** — no control plane, no `etcd`/SQLite state drift, no CSI/autoscaler maintenance.
* **Zero open inbound ports** — `cloudflared` connects outbound to Cloudflare Edge and routes `https://brain.tamma.dev` directly to `http://gateway:8080` inside Docker. The host firewall drops every inbound public packet (except your SSH IP or Tailscale).
* **Full Desktop vs. SaaS pool isolation** — separate internal-only Docker networks (`cells-desktop`, `cells-saas`, `db-desktop`, `db-saas`, `state`), separate Postgres containers and volumes, and separate HMAC service keys (`CELL_KEY_DESKTOP` ≠ `CELL_KEY_SAAS`).

```text
           Cloudflare Edge (DNS · WAF · DDoS · TLS · rate limits)
                                    │ outbound Tunnel (no open ports)
                                    ▼
┌──────────────────── Single Hetzner VPS (Ubuntu 24.04) ────────────────────┐
│  cloudflared ──▶ gateway (tamma-brain :8080, loopback-only) ──▶ redis     │
│                     │                                │                    │
│     [cells-desktop] ▼                 [cells-saas]   ▼                    │
│       desktop-cell-1 / 2                saas-cell-1 / 2                   │
│                     ▼                                ▼                    │
│      [db-desktop] postgres             [db-saas] postgres                 │
└───────────────────────────────────────────────────────────────────────────┘
```

### Step 1 — Provision one Hetzner server (or let CI bootstrap it)

Provision a single **Ubuntu 24.04 (x86_64)** server in Hetzner Dedicated (`robot.hetzner.com` → e.g. `AX41`) or Hetzner Cloud (`console.hetzner.cloud` → `CPX31`/`CPX41`) with your SSH public key attached, and allow only SSH in the Hetzner firewall.

### Step 2 — Automated CI deployment (recommended)

[`.github/workflows/deploy-hetzner.yml`](../.github/workflows/deploy-hetzner.yml) handles first-time host bootstrap (Docker Engine, `unattended-upgrades`, SSH-only UFW firewall), `.env` secret sync over SSH stdin (`0600`), image pulls, Docker Compose rollout, and `/readyz` verification.

1. Create a **`production`** GitHub Environment in `Tam-ma/tamma-brain` (`Settings → Environments → production`) and add these secrets:

   | Secret | Required | Description |
   |---|---|---|
   | `HETZNER_HOST` | yes | Server IPv4 address or hostname |
   | `HETZNER_SSH_PRIVATE_KEY` | yes | Ed25519 private key authorized on the server |
   | `HETZNER_SSH_HOST_KEY` | yes | Output of `ssh-keyscan -t ed25519 <HETZNER_HOST>` (pinned for `StrictHostKeyChecking=yes`) |
   | `HETZNER_SSH_USER` / `HETZNER_SSH_PORT` | optional | Defaults to `root` / `22` |
   | `TAMMA_BRAIN_SEAT_PUBKEYS` | yes | `tamma_brain_seat_pubkeys` from `tamma-desktop-web` `/.well-known/tamma-seat-keys.json` |
   | `TAMMA_BRAIN_TOKEN_KEYS` | yes | `1:<base64url 32 random bytes>` |
   | `TAMMA_BRAIN_WATERMARK_KEY` | yes | `<base64url >= 32 random bytes>` |
   | `TAMMA_BRAIN_ADMIN_TOKEN_SHA256` | yes | Hex SHA-256 of your `ADMIN_BEARER` |
   | `REDIS_PASSWORD` | yes | Random hex password for Redis |
   | `CELL_KEY_DESKTOP` / `CELL_KEY_SAAS` | for `elsa_cells` | Distinct base64url >= 32-byte HMAC service keys |
   | `ELSA_DESKTOP_DB_PASSWORD` / `ELSA_SAAS_DB_PASSWORD` | for `elsa_cells` | Distinct Postgres passwords |
   | `CLOUDFLARE_TUNNEL_TOKEN` | recommended | Token from Cloudflare Zero Trust → Tunnels (enables `--profile tunnel` automatically) |
   | `GHCR_PULL_TOKEN` | optional | GitHub PAT (`read:packages`) if `tamma-elsa` is a private GHCR package |

2. Run **Actions → Deploy Hetzner Docker Compose → Run workflow** with `environment: production` and **`bootstrap_host: true`** on the first run.
3. Subsequent merges to `main` automatically trigger a rollout after `Release image` publishes the new `:sha-<short>` image.

### Step 3 — Create the Cloudflare Tunnel (one-time)

In **Cloudflare Zero Trust → Networks → Tunnels → Create a tunnel** (`Cloudflared`):

1. Name the tunnel (e.g. `tamma-brain-prod`) and store its **Tunnel Token** in the `CLOUDFLARE_TUNNEL_TOKEN` GitHub Environment secret.
2. Add a **Public Hostname**:
   * Hostname: `brain.tamma.dev`
   * Service: `HTTP` → `gateway:8080`
3. In Cloudflare DNS / Rules for `brain.tamma.dev`:
   * Enable WAF managed rules.
   * Add a cache-bypass rule for `/v1/*` (responses are per-seat).
   * Add rate-limiting rules for `/v1/devices/register` and `/v1/workflows/start`.

### Manual fallback (without GitHub Actions)

If you prefer manual SSH setup instead of CI, install Docker (`curl -fsSL https://get.docker.com | sh`), copy `deploy/docker-compose.cells.yml`, and generate a `0600` `.env` file on the host:

```sh
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
ADMIN_BEARER="$(openssl rand -hex 24)"
echo "Save ADMIN_BEARER in your password manager: $ADMIN_BEARER"

umask 077
cat > /opt/tamma-brain/.env <<EOF
TAMMA_BRAIN_IMAGE=ghcr.io/tam-ma/tamma-brain:0.1.0
TAMMA_ELSA_SERVER_IMAGE=ghcr.io/tam-ma/tamma-elsa:latest
TAMMA_BRAIN_HOST_BIND=127.0.0.1:8080

# Public key from tamma-desktop-web /.well-known/tamma-seat-keys.json
TAMMA_BRAIN_SEAT_PUBKEYS=kid:<base64url-ed25519-pubkey>

TAMMA_BRAIN_TOKEN_KEYS=1:$(head -c 32 /dev/urandom | b64url)
TAMMA_BRAIN_WATERMARK_KEY=$(head -c 32 /dev/urandom | b64url)
TAMMA_BRAIN_ADMIN_TOKEN_SHA256=$(printf %s "$ADMIN_BEARER" | sha256sum | awk '{print $1}')

CELL_KEY_DESKTOP=$(head -c 32 /dev/urandom | b64url)
CELL_KEY_SAAS=$(head -c 32 /dev/urandom | b64url)

ELSA_DESKTOP_DB_PASSWORD=$(openssl rand -hex 24)
ELSA_SAAS_DB_PASSWORD=$(openssl rand -hex 24)

REDIS_PASSWORD=$(openssl rand -hex 24)
TAMMA_BRAIN_REDIS_URL=redis://:\${REDIS_PASSWORD}@redis:6379/

CLOUDFLARE_TUNNEL_TOKEN=<paste-cloudflare-tunnel-token>
EOF
```

> **Note:** `CELL_KEY_DESKTOP` and `CELL_KEY_SAAS` must be distinct; the gateway refuses to start if they match.

### Step 4 — Start the stack and verify

```sh
cd /opt/tamma-brain
mkdir -p packs   # place signed production pack here, or leave empty for reference pack in dev
docker compose -f docker-compose.cells.yml --profile shared-stores --profile tunnel up -d
docker compose -f docker-compose.cells.yml ps
```

Verify locally and through Cloudflare:

```sh
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS https://brain.tamma.dev/readyz
# Expected: {"redis_ok":true,"status":"ready"}
```

### Step 5 — Updates & backups

* **Zero-fuss upgrades:**
  ```sh
  docker compose -f docker-compose.cells.yml --profile shared-stores --profile tunnel pull
  docker compose -f docker-compose.cells.yml --profile shared-stores --profile tunnel up -d
  ```
* **Backups:** Enable Hetzner automated backups and/or schedule nightly `pg_dump` for `elsa-desktop-db` & `elsa-saas-db` plus Redis `BGSAVE` copies to Cloudflare R2 / off-box storage.

---

## 2. Scaling Without Kubernetes

You do not need Kubernetes to scale `tamma-brain`:

1. **Vertical scaling first:** Upgrade the server (`CPX31` → `CPX41`, or move to a Hetzner bare-metal `AX` dedicated server) — takes minutes and handles thousands of active runs on one host without cluster overhead.
2. **Multi-host Docker Compose:** Because `tamma-brain` is stateless when `TAMMA_BRAIN_REDIS_URL` is configured, you can run 2–3 plain Docker Compose hosts pointing at a shared Redis + Postgres behind Cloudflare Load Balancing (or multiple `cloudflared` connectors on the same Tunnel!).
3. **Live cell operations (register / drain / offline):** With Redis enabled, cell management works via single HTTP calls to any gateway replica — no restarts required:

```sh
# Register a new cell
curl -fsS -X POST https://brain.tamma.dev/v1/admin/cells/register \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d '{"cell_id":"desktop-cell-3","pool":"desktop","base_url":"http://desktop-cell-3:8080"}'

# Drain before retiring (in-flight runs finish cleanly; new runs route elsewhere)
curl -fsS -X POST https://brain.tamma.dev/v1/admin/cells/drain \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d '{"cell_id":"desktop-cell-3"}'

# Mark offline after in-flight runs finish
curl -fsS -X POST https://brain.tamma.dev/v1/admin/cells/offline \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d '{"cell_id":"desktop-cell-3"}'
```

---

## 3. Gateway ⇄ Redis Operations

| Setting | Default | Notes |
|---|---|---|
| `TAMMA_BRAIN_REDIS_URL` | unset | `redis://:<pw>@host:6379/` or `rediss://…` (rustls). Never logged |
| `TAMMA_BRAIN_REDIS_PREFIX` | `tamma:brain:v1` | Bump suffix for incompatible layout changes |
| `TAMMA_BRAIN_REDIS_POOL_SIZE` | `16` | Connections per gateway replica |
| `TAMMA_BRAIN_REDIS_TIMEOUT_MS` | `500` | Connect, read/write, and pool-wait bound |
| `TAMMA_BRAIN_CELL_SYNC_MS` | `1000` | Cell registry poll interval (one `GET` per idle poll) |

* **Fail-closed semantics:** On any Redis error, DPoP replay checks return `403`, idempotency returns `409`, unknown device returns `401`, and `/readyz` returns `503` (`redis_ok: false`).
* **`maxmemory-policy noeviction` is mandatory:** Evicting a replay ID or revocation tombstone weakens security. Monitor `used_memory / maxmemory > 0.8`.
* **Durability:** Devices and revocation tombstones are system-of-record data (`--appendonly yes --appendfsync everysec` in Compose).

---

## 4. Security Checklist

- [ ] `.env` is `chmod 600` and never committed to git.
- [ ] `TAMMA_BRAIN_HOST_BIND=127.0.0.1:8080` so port 8080 is never exposed on the public interface.
- [ ] Hetzner Firewall blocks all inbound public traffic (only SSH from your IP / Tailscale).
- [ ] `CELL_KEY_DESKTOP` and `CELL_KEY_SAAS` are distinct 32-byte random keys.
- [ ] `TAMMA_BRAIN_DEVICE_BOOTSTRAP=cnf` (default).
- [ ] Cloudflare WAF + rate limits on `/v1/devices/register` & `/v1/workflows/start`, cache bypass on `/v1/*`.
- [ ] Production images are pinned by release tag or digest.

---

## 5. Optional Reference: Multi-Node OpenTofu + K3s (`deploy/hetzner/`)

> **Not recommended unless you have dedicated ops ownership for Kubernetes.** Self-managed K3s adds control-plane upgrades, CSI volume lifecycle, Cluster Autoscaler maintenance, and multi-node server costs. Prefer Section 1 (single-server Docker Compose + Cloudflare Tunnel) until you genuinely need multi-node autoscaling.

If you later choose to run the multi-node K3s blueprint in `deploy/hetzner/tofu/` and `deploy/hetzner/k8s/`:

1. Install OpenTofu ≥ 1.8 and `kubectl`; create a Hetzner Cloud project token in `console.hetzner.cloud` (**Security → API Tokens → Read & Write**) and a Cloudflare Origin CA cert/key.
2. Bootstrap infrastructure (keep encrypted state off ephemeral CI runners — run locally or configure an R2/S3 backend first):
   ```sh
   cd deploy/hetzner/tofu
   export TF_VAR_hcloud_token="…"
   export TF_VAR_state_passphrase="…"            # >= 16 chars
   export TF_VAR_origin_certificate_pem="$(cat ~/secure/origin.pem)"
   export TF_VAR_origin_private_key_pem="$(cat ~/secure/origin.key)"
   cp terraform.tfvars.example prod.auto.tfvars  # git-ignored
   tofu init && tofu apply
   ```
3. Create namespaces (`deploy/hetzner/k8s/namespace.yaml`), out-of-band Secrets (`redis-auth`, `gateway-secrets`, `postgres-desktop-auth`, `desktop-cell-secrets`, `postgres-saas-auth`, `saas-cell-secrets`, `tamma-packs` ConfigMap), then apply:
   ```sh
   kubectl apply -k deploy/hetzner/k8s
   kubectl -n tamma-edge rollout status deploy/gateway
   ```
4. Point proxied Cloudflare `A`/`AAAA` records for `brain.tamma.dev` at the LB11 outputs with SSL/TLS mode **Full (strict)**.

---

## 6. Troubleshooting

| Symptom | Check |
|---|---|
| Gateway exits with `redis is unreachable (startup PING failed)` | Check `docker compose ps` and `REDIS_PASSWORD` / `TAMMA_BRAIN_REDIS_URL` in `.env` |
| `/readyz` returns `503` with `redis_ok: false` | Redis is restarting or at `maxmemory` (`noeviction` rejecting writes); check `redis-cli INFO memory` |
| `503 CELL.UNAVAILABLE` | Verify `desktop-cell-1` / `saas-cell-1` logs, matching `CELL_KEY_*`, and `TAMMA_BRAIN_CELLS_*` names |
| `403 CELL.POOL_MISMATCH` | Expected guard: a Desktop run cannot resume on a SaaS cell or vice versa |
| `brain.tamma.dev` returns 502 via Tunnel | Confirm `cloudflared` and `gateway` share the `edge` Docker network and Public Hostname points to `http://gateway:8080` |
