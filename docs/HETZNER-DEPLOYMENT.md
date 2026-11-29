# Hetzner Cloud deployment

This is the production footprint for the tamma-brain gateway, Redis, and the two Elsa cell
pools on Hetzner Cloud, with Cloudflare in front. Everything is in `deploy/hetzner/`:

| Path | What it does |
|---|---|
| `deploy/hetzner/tofu/` | OpenTofu: private network, firewalls, Load Balancer, k3s control plane, fixed data nodes, and cloud-init that installs hcloud-ccm, hcloud-csi and the Cluster Autoscaler |
| `deploy/hetzner/k8s/` | Kustomize: namespaces, gateway + HPA, Redis, Desktop and SaaS cell pools, each with its own Postgres, plus NetworkPolicies |
| `deploy/docker-compose.cells.yml` | Single-host reference topology (optional `shared-stores` profile adds Redis) |

No node is provisioned by hand. Every server boots from cloud-init and joins the cluster
on its own, and the Cluster Autoscaler creates and removes pool nodes the same way.

## 1. Topology

```text
                      Cloudflare edge (DNS · WAF · DDoS · TLS · rate limits)
                                         │ HTTPS (Full strict, Origin CA cert)
                                         ▼
 public ─────────────── Hetzner LB11 :443  (only public listener)
                                         │ private network 10.42.0.0/16
 ┌───────────────────────────────────────┼──────────────────────────────────────────┐
 │ ns tamma-edge                          ▼                                          │
 │   gateway pods (HPA 3–12) on `gateway` nodes (autoscaled) ──▶ redis (data node)   │
 │         │                         │                                              │
 │ ns tamma-desktop                  │ ns tamma-saas                                │
 │   desktop-cell-N (`desktop` nodes) │   saas-cell-N (`saas` nodes)                 │
 │         ▼                         │         ▼                                    │
 │   postgres-desktop (data node)    │   postgres-saas (data node)                  │
 └──────────────────────────────────────────────────────────────────────────────────┘
```

* **Pool isolation holds at every layer.** Desktop and SaaS cells run in separate
  namespaces, on separately tainted node pools, with their own Postgres on separate data
  nodes, their own HMAC service key, and NetworkPolicies that only let each pool reach
  its own database.
* **Public exposure.** Only the Load Balancer listens publicly, on 443. Node firewalls
  drop every inbound public packet. SSH (22) and the Kubernetes API (6443) are closed
  unless you set `ssh_allowed_cidrs` / `api_allowed_cidrs`. Cells, Postgres and Redis are
  reachable only on the private network, and only by the pods the NetworkPolicies allow.
* **Gateway replicas share state through Redis.** `TAMMA_BRAIN_REDIS_URL` moves DPoP
  replay ids, idempotency, high-water marks, devices and tenant → cell pins into Redis, so
  a request can land on any replica.

## 2. Why Hetzner for the gateway and cells, with Cloudflare in front

Cloudflare does what an edge is good at: anycast DNS, WAF, L3–7 DDoS absorption, TLS
termination close to the user, and rate limiting. The gateway and the cells run on
Hetzner instead of Cloudflare Workers for these reasons:

| Concern | Hetzner (gateway + cells on one LAN) | Cloudflare Workers |
|---|---|---|
| Gateway → cell hop | Same location, private network: about 0.3 ms per hop. A step does auth, Redis and a cell call | Each Worker → origin call leaves the edge, adding tens of ms per hop to wherever the cells and Postgres live |
| Shared state | Redis on the LAN: atomic Lua scripts, sub-ms, strong consistency for replay, idempotency and revocation | Durable Objects or KV: KV is eventually consistent (wrong for replay and revocation). DOs work but are a different programming and pricing model |
| Runtime limits | None: long-running .NET Elsa cells, Postgres connection pools, HTTP/2 keep-alive | Per-request CPU-time and subrequest limits. Elsa (.NET) and Postgres cannot run in a Worker |
| Cost | Flat monthly per server (§3), egress included up to generous limits | Per-request and per-CPU-ms billing that grows with step volume |
| Code | The same `tamma-brain-server` binary as local and CI | Would need a Wasm/JS port of the Rust server |

## 3. Server sizing and monthly cost

These are indicative Hetzner list prices for EU locations, in EUR per month, excluding
VAT. Hetzner changes prices, so check <https://www.hetzner.com/cloud> before budgeting.
CPX types have shared AMD vCPUs. CCX types have dedicated vCPUs, which suits the .NET cells
with their steady CPU and GC-heavy load.

| Type | vCPU | RAM | Disk | ≈ €/month |
|---|---|---|---|---|
| CPX11 | 2 shared | 2 GB | 40 GB | 4.35 |
| CPX21 | 3 shared | 4 GB | 80 GB | 7.55 |
| CPX31 | 4 shared | 8 GB | 160 GB | 13.60 |
| CPX41 | 8 shared | 16 GB | 240 GB | 25.20 |
| CCX13 | 2 dedicated | 8 GB | 80 GB | 12.49 |
| CCX23 | 4 dedicated | 16 GB | 160 GB | 24.49 |
| CCX33 | 8 dedicated | 32 GB | 240 GB | 48.49 |
| LB11 | 25 targets, 10k conns | | | 5.39 |
| Volume | per GB | | | 0.044 |
| Primary IPv4 | per server | | | 0.50 |

### Production baseline (the `variables.tf` defaults)

| Role | Nodes | Type | Why | ≈ €/month |
|---|---|---|---|---|
| k3s control plane | 1 | CPX21 | API server, CCM, CSI controller, autoscaler | 7.55 |
| Gateway | 2 → 6 (autoscaled) | CPX21 (CPX31 for heavy pools) | Stateless Rust/axum; CPU-bound on Ed25519/DPoP verification; HPA at 60 % CPU | 15.10 (min) |
| Desktop cells | 2 → 10 (autoscaled) | CCX23 (CPX31 for low volume) | Elsa workflow engine: dedicated vCPU, 16 GB for workflow state and GC headroom | 48.98 (min) |
| SaaS cells | 2 → 10 (autoscaled) | CCX23 (CPX31 for low volume) | Same, fully separate pool | 48.98 (min) |
| Redis | 1 | CPX21 (CPX11 for small installs) | Single-threaded; memory-bound. 4 GB fits `maxmemory 1536mb` plus AOF rewrite headroom | 7.55 |
| postgres-desktop | 1 | CPX31 (CCX23 at scale) | Desktop pool's Elsa database, 50 GB volume | 13.60 |
| postgres-saas | 1 | CPX31 (CCX23 at scale) | SaaS pool's Elsa database, 50 GB volume | 13.60 |
| Load Balancer | 1 | LB11 | TLS to Cloudflare, health-checks `/readyz` | 5.39 |
| Volumes | 110 GB | | Redis 10 GB + 2 × Postgres 50 GB | 4.84 |
| IPv4 | 10 | | One per node (outbound image pulls; inbound firewalled) | 5.00 |
| **Total (minimum footprint)** | | | | **≈ 171** |

Each extra gateway node adds about €7.55 and each extra CCX23 cell node about €24.49.
Hetzner server backups cost 20 % of the server price; enable them on the data nodes, or
use volume snapshots (§8).

### Starter / staging

`control_plane_type = "cpx11"`, gateway `cpx21` with `min = 1`, both cell pools `cpx31`
with `min = 1`, Redis `cpx11`, both Postgres `cpx21`. That comes to about €70–80 a month.
Keep the separate pools and databases even here, because isolation is a property of the
design, not of the price tier.

### Redis memory sizing

| Data | Lifetime | Rough size |
|---|---|---|
| DPoP replay ids | 2 × skew (≈ 121 s) | ~150 B each. 1,000 req/s → ~120 k keys → ~20 MB |
| Idempotent responses | 15 min | Response size + ~100 B. 200 steps/s × 4 KB → ~700 MB |
| High-water marks | 48 h, refreshed per step | ~120 B per active run |
| Devices, tombstones, pins | Permanent | ~200 B per device / tenant |

Idempotent responses dominate. If `used_memory` approaches `maxmemory`, increase the
Redis node size and `maxmemory` together. Do not lower the TTLs below the client retry
window.

## 4. Prerequisites and secrets

You need a Hetzner Cloud project with a read/write API token, OpenTofu ≥ 1.8, `kubectl`,
and a Cloudflare zone for the API hostname.

1. **Origin certificate.** In Cloudflare, go to SSL/TLS → Origin Server → Create
   certificate for `brain.example.com`. Save the PEM certificate and key outside the repo.
2. **Generate key material** on an operator machine, never in the repo:

   ```sh
   b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
   head -c 32 /dev/urandom | b64url   # TAMMA_BRAIN_TOKEN_KEYS ("1:<value>")
   head -c 32 /dev/urandom | b64url   # TAMMA_BRAIN_WATERMARK_KEY
   head -c 32 /dev/urandom | b64url   # TAMMA_BRAIN_CELL_KEY_DESKTOP (= desktop BRAIN_SERVICE_KEY)
   head -c 32 /dev/urandom | b64url   # TAMMA_BRAIN_CELL_KEY_SAAS    (= saas BRAIN_SERVICE_KEY, must differ)
   openssl rand -hex 24               # Redis password, each Postgres password, admin bearer
   printf %s "$ADMIN_BEARER" | sha256sum   # TAMMA_BRAIN_ADMIN_TOKEN_SHA256
   ```

3. Store everything in your secret manager. The commands in §5 read it from environment
   variables.

## 5. Zero-touch bootstrap

```sh
cd deploy/hetzner/tofu
export TF_VAR_hcloud_token=…            # project token
export TF_VAR_state_passphrase=…        # >= 16 chars; encrypts state and plans
export TF_VAR_origin_certificate_pem="$(cat ~/secure/origin.pem)"
export TF_VAR_origin_private_key_pem="$(cat ~/secure/origin.key)"
cp terraform.tfvars.example prod.auto.tfvars   # adjust sizes / location (git-ignored)
tofu init && tofu apply
```

`tofu apply` creates the network, firewall, placement group, control plane, three data
nodes, the Load Balancer and the uploaded origin certificate. Cloud-init then:

1. installs the pinned k3s server, with pod CIDR `10.244.0.0/16` and service CIDR
   `10.96.0.0/16`, because k3s' default `10.42.0.0/16` would collide with the private
   network. It also enables secrets encryption at rest and uses the external cloud
   provider;
2. applies the add-ons from `/var/lib/rancher/k3s/server/manifests`: the `hcloud` Secret,
   **hcloud-ccm**, **hcloud-csi** (StorageClass `hcloud-volumes`, `Retain`) and the
   **Cluster Autoscaler** (Hetzner provider) with one node group per pool;
3. joins the data nodes over the private network with labels and taints
   (`tamma.dev/data=redis|postgres-desktop|postgres-saas`);
4. the autoscaler enforces each pool's `min`, creating `gateway`, `desktop` and `saas`
   nodes from the same agent cloud-init (`HCLOUD_CLUSTER_CONFIG`). Hetzner labels them
   `hcloud/node-group=<pool>`, and the Load Balancer targets `hcloud/node-group=gateway`,
   so new gateway nodes join it automatically.

Next, get a kubeconfig. Either open `api_allowed_cidrs` (and `ssh_allowed_cidrs` with
`ssh_key_names`) for your operator IP temporarily and use the `kubeconfig_hint` output,
or run `kubectl` from a bastion on the private network. Then create the namespaces,
Secrets and pack ConfigMap, and apply the manifests:

```sh
kubectl apply -f deploy/hetzner/k8s/namespace.yaml

kubectl -n tamma-edge create secret generic redis-auth --from-literal=password="$REDIS_PASSWORD"
kubectl -n tamma-edge create secret generic gateway-secrets \
  --from-literal=TAMMA_BRAIN_SEAT_PUBKEYS="$SEAT_PUBKEYS" \
  --from-literal=TAMMA_BRAIN_TOKEN_KEYS="1:$RUN_TOKEN_KEY" \
  --from-literal=TAMMA_BRAIN_WATERMARK_KEY="$WATERMARK_KEY" \
  --from-literal=TAMMA_BRAIN_ADMIN_TOKEN_SHA256="$ADMIN_SHA256" \
  --from-literal=TAMMA_BRAIN_PACK_PUBKEYS="$PACK_PUBKEYS" \
  --from-literal=TAMMA_BRAIN_CELL_KEY_DESKTOP="$CELL_KEY_DESKTOP" \
  --from-literal=TAMMA_BRAIN_CELL_KEY_SAAS="$CELL_KEY_SAAS" \
  --from-literal=TAMMA_BRAIN_REDIS_URL="redis://:${REDIS_PASSWORD}@redis.tamma-edge.svc.cluster.local:6379/"
kubectl -n tamma-edge create configmap tamma-packs --from-file=./signed-pack/

for pool in desktop saas; do
  pw_var="PG_PASSWORD_${pool}"; key_var="CELL_KEY_${pool}"
  kubectl -n "tamma-$pool" create secret generic "postgres-$pool-auth" \
    --from-literal=POSTGRES_PASSWORD="${!pw_var}"
  kubectl -n "tamma-$pool" create secret generic "$pool-cell-secrets" \
    --from-literal=BRAIN_SERVICE_KEY="${!key_var}" \
    --from-literal=ConnectionStrings__Elsa="Host=postgres-$pool;Database=elsa;Username=elsa;Password=${!pw_var}"
done

kubectl apply -k deploy/hetzner/k8s
kubectl -n tamma-edge rollout status deploy/gateway
```

Set the image names and tags in `deploy/hetzner/k8s/kustomization.yaml`, or in an overlay,
first. With `TAMMA_BRAIN_REDIS_URL` set, a gateway pod refuses to start if Redis does not
answer `PING`, so it may restart a few times until Redis is ready. That is expected.

Finally, in Cloudflare:

* Create proxied (orange-cloud) `A`/`AAAA` records for `brain.example.com`, pointing at
  the `load_balancer_ipv4` / `load_balancer_ipv6` outputs.
* SSL/TLS mode **Full (strict)**, minimum TLS 1.2, HTTP/2 to origin.
* WAF managed rules on. Add rate-limiting rules for `/v1/devices/register` and
  `/v1/workflows/start`, and a cache-bypass rule for `/v1/*` (responses are per-seat).
* Verify: `curl https://brain.example.com/readyz` should return
  `{"redis_ok":true,"status":"ready"}`.

**Origin lockdown.** Hetzner Load Balancers cannot filter by source IP. Every API call is
still authenticated (seat JWT + device DPoP) at the gateway, but anyone who knows the LB
IP can bypass the WAF. If that matters for you, run `cloudflared` (Cloudflare Tunnel) as a
Deployment in `tamma-edge`, remove the LB service, and add a NetworkPolicy egress rule for
the tunnel.

## 6. Scaling

Most scaling is automatic:

* **Gateway pods:** the HPA scales 3–12 pods at 60 % CPU / 75 % memory, with fast scale-up
  and slow scale-down.
* **Nodes:** pods that cannot be scheduled (gateway pods, or cell pods after a manual
  scale) make the Cluster Autoscaler add a node to the matching pool within a minute or
  two. Nodes idle for 10 minutes are removed. `enforce-node-group-min-size` keeps each
  pool at its minimum.

### Scale out a cell pool

Cells are StatefulSet pods, and each pod name is its cell id. Placement only moves
**new** tenants onto new capacity: existing pins stay where they are.

With `TAMMA_BRAIN_REDIS_URL` set, the cell list and each cell's status live in the
shared Redis cell registry. An admin call on **any one** gateway replica reaches every
replica: the replica that handled it sees the change at once, and the others pick it up
on their next registry poll (`TAMMA_BRAIN_CELL_SYNC_MS`, default 1 s; an idle poll is a
single `GET`). `GET /v1/admin/cells` re-syncs before it answers, so it is always current.
You don't need a per-pod loop, a rolling restart, or an HPA freeze.

```sh
# 1. Add the cell (the autoscaler adds a node if needed).
kubectl -n tamma-desktop scale statefulset desktop-cell --replicas=3
kubectl -n tamma-desktop rollout status statefulset desktop-cell

# 2. Register it once, through the load balancer or any single pod. The admin
#    bearer comes from your secret manager.
curl -fsS -X POST https://brain.example.com/v1/admin/cells/register \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d '{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2.desktop-cell.tamma-desktop.svc.cluster.local:8080"}'
```

Also append the cell to `TAMMA_BRAIN_CELLS_DESKTOP` in your overlay so a fresh cluster
(an empty Redis) seeds it. That list only **seeds** the registry: each entry is inserted
only if the cell id is not registered yet. A gateway pod that restarts, or that the HPA
adds, therefore never re-activates a cell that an operator drained or took offline.
Editing the list doesn't need a rollout. The SaaS pool works the same way (`tamma-saas`,
`saas-cell`, `TAMMA_BRAIN_CELLS_SAAS`, `"pool":"saas"`).

### Drain and scale in a cell

A StatefulSet always removes the **highest** ordinal, so drain that cell. Send one call,
to any replica:

```sh
CELL=desktop-cell-2
curl -fsS -X POST https://brain.example.com/v1/admin/cells/drain \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d "{\"cell_id\":\"$CELL\"}"

# Every replica reports the same status within one sync interval:
curl -fsS https://brain.example.com/v1/admin/cells -H "authorization: Bearer $ADMIN_BEARER"
```

After the drain, new runs for tenants pinned to the cell move to the least-loaded active
cell, and the Redis pins update. In-flight runs, including their sub-workflows, keep
running on the draining cell until they finish. Gateway pods that the HPA starts during
the drain load the registry before they serve traffic, so they see the cell as
`draining` as well. Wait for the longest pack `run_ttl_ms`, or watch the cell's metrics
until it is idle. Then:

```sh
# Take it out of rotation for good, then shrink the StatefulSet.
curl -fsS -X POST https://brain.example.com/v1/admin/cells/offline \
  -H "authorization: Bearer $ADMIN_BEARER" -H 'content-type: application/json' \
  -d "{\"cell_id\":\"$CELL\"}"
kubectl -n tamma-desktop scale statefulset desktop-cell --replicas=2
```

Remove the cell from `TAMMA_BRAIN_CELLS_DESKTOP` in your overlay as well. The registry
keeps the cell as `offline`, so pinned runs that are somehow still in flight get
`503 CELL.UNAVAILABLE` rather than an unknown-cell error. The autoscaler removes the idle
cell node after about 10 minutes. The cell's Postgres data belongs to the pool database,
not the cell, so nothing is lost.

### Emergency: a cell is down

Call `POST /v1/admin/cells/offline` once, on any replica. Every replica applies it within
one sync interval. Pinned in-flight runs get `503 CELL.UNAVAILABLE` with `Retry-After`,
and new runs are placed on the remaining active cells. When the cell is healthy again,
`POST /v1/admin/cells/register` with the same `cell_id`, pool and URL re-activates it.

> **Without Redis** (single replica, in-memory stores) the cell list and statuses are per
> process and come from `TAMMA_BRAIN_CELLS_*` at startup. Only run one gateway replica in
> that mode.

## 7. Gateway ⇄ Redis behaviour

| Setting | Default | Notes |
|---|---|---|
| `TAMMA_BRAIN_REDIS_URL` | unset | `redis://:<pw>@host:6379/` or `rediss://…` (rustls, webpki roots). Never logged |
| `TAMMA_BRAIN_REDIS_PREFIX` | `tamma:brain:v1` | Bump the version suffix for incompatible layout changes |
| `TAMMA_BRAIN_REDIS_POOL_SIZE` | 16 | Connections per gateway replica |
| `TAMMA_BRAIN_REDIS_TIMEOUT_MS` | 500 | Connect, read/write, and pool-wait bound |
| `TAMMA_BRAIN_CELL_SYNC_MS` | 1000 | Cell registry poll interval. An idle poll is one `GET` of the version key |

All the stores fail closed on any Redis error:

* a DPoP proof counts as replayed (`403`);
* idempotent paths return `409`;
* device lookups return "unknown device" (`401`);
* tenant placement fails rather than guessing;
* admin cell calls (`register`, `drain`, `offline`, and the list) return `500` and change
  nothing. Each replica keeps routing in-flight runs on its last synced cell list until
  Redis is back.

The cell registry is the hash `<prefix>:cells:{cells}:map` (`cell_id` → JSON) and the
version counter `<prefix>:cells:{cells}:ver`. Every write is one Lua script that checks
the pool (a cell can never change pool), writes the entry and `INCR`s the version. Both
keys share the `{cells}` hash tag, so this also works on Redis Cluster.

`/readyz` also reports `redis_ok:false` and returns `503`, so the LB health check takes
replicas out of rotation during an outage and puts them back when Redis recovers. No
partial state is accepted in the meantime.

## 8. Redis operations

* **`maxmemory-policy noeviction` is mandatory.** If a replay id were evicted, the proof
  could be replayed. If a revocation tombstone were evicted, the device would be
  un-revoked. At the cap, Redis rejects writes and the gateway fails closed. Alert on
  `used_memory / maxmemory > 0.8`.
* **Durability.** Devices and tombstones are system-of-record data: AOF `everysec` plus
  RDB snapshots on a `Retain` Hetzner volume. Back up nightly with a volume snapshot
  (`hcloud volume create-snapshot`, or the Hetzner backup feature on the data node), or by
  copying `dump.rdb` after `BGSAVE` to object storage.
* **Restarts and failover.** A single Redis is a short, fail-closed outage on restart.
  Pods reconnect automatically: the pool drops broken connections and retries once, and
  scripts are re-loaded after a restart because `EVALSHA` falls back to `SCRIPT LOAD`.
  For HA, use Redis Sentinel or a managed Redis with TLS (`rediss://`). Every multi-key
  script uses hash tags, so Redis Cluster also works.
* **Password rotation.** Update `redis-auth` and `gateway-secrets` together, restart Redis
  and then the gateway. Or use Redis ACLs with two users and rotate them one at a time.
* **Dangerous commands** (`FLUSHALL`, `FLUSHDB`, `CONFIG`, `DEBUG`) are renamed away in
  `redis.conf`.

## 9. Security checklist

- [ ] OpenTofu state encryption is enforced (`state_passphrase`). Never commit state,
      plans or `*.tfvars`.
- [ ] The Hetzner token is project-scoped. It is stored in encrypted state and in the
      `kube-system/hcloud` Secret, which is encrypted at rest by k3s. Rotate it with
      `tofu apply` plus a Secret update.
- [ ] `ssh_allowed_cidrs` / `api_allowed_cidrs` are empty outside maintenance windows.
- [ ] `TAMMA_BRAIN_DEVICE_BOOTSTRAP=cnf` (the default in the manifest).
- [ ] The Desktop and SaaS `BRAIN_SERVICE_KEY` values differ. The gateway refuses equal
      keys.
- [ ] The NetworkPolicies are applied:
      `kubectl get networkpolicy -A` shows 12 policies across the three namespaces.
- [ ] Cloudflare is on Full (strict) with WAF and rate limits, and (optionally) Tunnel for
      origin lockdown.
- [ ] Images are pinned by digest in the production overlay.

## 10. Troubleshooting

| Symptom | Check |
|---|---|
| Gateway `CrashLoopBackOff` with `redis is unreachable (startup PING failed)` | Is the Redis pod ready? Does `gateway-secrets` have `TAMMA_BRAIN_REDIS_URL` with the right password? Is the NetworkPolicy applied in `tamma-edge`? |
| `/readyz` returns `503` with `redis_ok:false` | Redis is down or out of memory (`noeviction` rejecting writes). Check `INFO memory` |
| Nodes never join | Is the private interface up? On the node console: `journalctl -u k3s-agent`, `/var/log/cloud-init-output.log`. Check that the CIDRs do not overlap |
| Autoscaler does not add nodes | `kubectl -n kube-system logs deploy/cluster-autoscaler`. Look at the token, network name, firewall name and server-type availability in the location |
| LB targets unhealthy | Is NodePort 30080 open on the gateway nodes, and does `/readyz` return 200? Do the targets carry `hcloud/node-group=gateway`? |
| Cells unreachable from the gateway (`503 CELL.UNAVAILABLE`) | Check the `tamma-desktop`/`tamma-saas` NetworkPolicies, that the cell pods are ready, and that the names in `TAMMA_BRAIN_CELLS_*` match the StatefulSet pods |
