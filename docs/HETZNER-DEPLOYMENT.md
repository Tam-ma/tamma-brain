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
   | `GH_APP_WEBHOOK_SECRET` | for the GitHub App | Webhook secret of the Tamma Desktop GitHub App ([`GITHUB-APP.md`](GITHUB-APP.md)) |
   | `GH_APP_ID` / `GH_APP_CLIENT_ID` / `GH_APP_CLIENT_SECRET` / `GH_APP_PRIVATE_KEY` | for the GitHub App | App id, OAuth client id and secret, and the app's PEM private key (paste the whole PEM) |
   | `GH_APP_WEBHOOK_SECRET_PREVIOUS` | optional | The old webhook secret during a rotation |
   | `CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` | production | Organization secrets. The deploy uses them only to set the Lite Worker's `FLOW_RELAY_KEYS` ([below](#the-flow-store-relay-key)) |

   The `GH_APP_*` values are optional: each GitHub endpoint answers `503` until the secrets it needs are set. The workflow writes the secret values into `.env` as `base64:…`, so a PEM's newlines survive. Optional environment variable (or secret) `GH_APP_SLUG` skips the `GET /app` slug lookup. Three optional plain `x.y.z` variables (1–9 digits per part; empty by default = off) control the lowest supported Tamma Desktop version: `TAMMA_BRAIN_MIN_DESKTOP_VERSION` (hard cutoff on all gated routes; versions below `0.1.70` get `426 WORKFLOW.VERSION_RETIRED` or `401 invalid_run_token` on `next-step`/`respond`, and `0.1.70`+ get `426 PROTOCOL.UPDATE_REQUIRED` everywhere — raising it needs an explicit decision because it cuts off running runs), `TAMMA_BRAIN_MIN_DESKTOP_VERSION_START` (refuses new `/v1/workflows/start` calls with `426 PROTOCOL.UPDATE_REQUIRED` while letting existing runs finish), and `TAMMA_BRAIN_DESKTOP_PAUSE_VERSION` (first Desktop version that can pause a run for an update; versions at or above it and below `TAMMA_BRAIN_MIN_DESKTOP_VERSION_START` are also refused with `426 PROTOCOL.UPDATE_REQUIRED` on `next-step`, `respond`, and `continue` for root runs of `desktop-requirements`, `desktop-coding`, and `desktop-debug`, while stored-answer replays, runs with a recorded ending, all other flows, child runs, unknown runs, and `cancel` stay allowed). Leave both `TAMMA_BRAIN_MIN_DESKTOP_VERSION_START` and `TAMMA_BRAIN_DESKTOP_PAUSE_VERSION` empty until Desktop supports pausing for updates and stable start-id deduplication is live: a start whose answer was lost for longer than the 15-minute replay window currently looks like a new start.

2. Run **Actions → Deploy Hetzner Docker Compose → Run workflow** with `environment: production` and **`bootstrap_host: true`** on the first run.
3. Subsequent merges to `main` automatically trigger a rollout after `Release image` publishes the new `:sha-<short>` image.

#### Cell images and the flow store

The deploy never follows `tamma-elsa:main`. Each cell pool runs the image tag in its GitHub variable, `sha-<commit>` or a version:

| Variable | If not set |
|---|---|
| `TAMMA_ELSA_TAG_SAAS` | `sha-65fa001` |
| `TAMMA_ELSA_TAG_DESKTOP` | `sha-65fa001` |

`sha-65fa001` is the last image with its flows built in. Every other tag reads them from the signed brain flow store (`tamma-flows-brain` in R2). It reads through the Lite Worker's relay, `https://brain.tamma.dev/v1/lite/flow-store/`, and signs each read with the relay key. The relay is read-only: one object of the `production` channel per request, no listing.

Each cell on such a tag gets these settings: `TAMMA_BRAIN_FLOWS_RELAY_URL`, `TAMMA_BRAIN_FLOWS_RELAY_KEY_ID`, `TAMMA_BRAIN_FLOWS_RELAY_KEY`, plus the channel and refresh settings. Only the production deploy has a relay key. If the relay did not answer the deploy's signed probe, a pool on such a tag stops the deploy before it touches the cells.

A cell answers its health check with `503` until it has flows. It asks the store once a minute, and the deploy keeps waiting for at least 4 minutes. After the rollout, the deploy asks each of those cells which index of the store it runs on, and fails if a cell has none.

#### The flow-store relay key

The production deploy alone makes, sets and rotates the key (`deploy/hetzner/flow-relay-keys.sh`). Nobody creates it by hand. It is kept in `/opt/tamma-brain/deploy/flow-relay.state` (0600) on the server, set on the Lite Worker as the secret `FLOW_RELAY_KEYS` (up to two keys), and written into the cells' settings. It passes only through stdin and 0600 files, never argv or a log. Cloudflare sets a secret only while the Worker's newest version is the active one, which it is not after a rolled-back Lite deploy. So a production deploy with a pool that needs the relay checks that before it connects to the server (`deploy/lite/newest-is-active.sh`). If two readings show the same difference, it stops: run "Deploy Tamma AI Lite" (route `on`), then the deploy again. If Cloudflare can't be read, it warns and goes on. A pool move sets no key and skips the check. The Lite deploy never sets it and checks that it is still there afterwards. Its ids never start with `api-`: those belong to the SaaS API's separate secret, `FLOW_RELAY_API_KEYS` ([docs/LITE-CLOUDFLARE.md](LITE-CLOUDFLARE.md#registering-a-relay-reader), "Registering a relay reader").

- **First deploy.** The deploy makes a key, sets it on the Worker, and reads the index through the relay with it.
- **Rotation.** Run the deploy with `rotate_flow_relay_key: true`. The new key is saved as pending on the server first, and the Worker then accepts both keys. The deploy probes the relay with the new key, gives it to the cells, and waits until every cell is healthy. Only then does the new key become current and the old one leave the Worker.
- **A deploy that fails part-way** leaves the pending key in place, and the Worker still accepts both keys, so a cell holding either one is served. The next deploy takes the pending key up again, rotation asked or not. If the relay refuses the new key, the cells keep the current one.
- **A state file that cannot be read, is malformed, or is missing while the cells hold a key** stops the deploy before anything changes. A fresh key alone would lock the cells out. Fix the file by hand from the cells' `.env`.
- **While both pools run `sha-65fa001`**, none of this can hold a deploy up. A failure in the key step, the Worker secret or the probe is a warning, so a rollback to the built-in image never waits on Cloudflare.

`scripts/test-flow-relay-keys.sh` fails a rotation at every step in turn and checks both rules.

A move to engine 29 (`release/engine-29`) does not use the steps in this paragraph: it is a whole-pool move, SaaS first ("Moving the cells to engine 29" below). A pool changes its engine image only by a whole-pool move: run the deploy with `pool_upgrade_action=upgrade`, for one pool after the other, and set the pool's variable to the new tag afterwards. Whole-pool moves refuse any target image whose commit is not listed in `deploy/hetzner/paused-runs.sh`, before anything is staged on the host or a pool is closed (the Compose version check and the registry login come first). A normal deploy refuses another image in either direction (older or newer, also when the same tag was published again), and never pulls a cell image that is already on the host. It always refuses a pool without running cells, because nothing shows which image wrote its database: `pool_upgrade_action=start_again` brings such a pool back ("A pool without running cells" below). A brand-new pool is not possible with the normal deploy, by design. Before the pool is open again, the way back is `pool_upgrade_action=restore`; after that, move on to a fixed image. The older sections below describe how it was done before this rule.

While a pool is closed on purpose for a cell move (every cell in the pool marked `offline`, or `draining`/`offline` for new `start` calls), or whenever a pinned run's own cell is marked `offline` (whatever the other cells in the pool are doing), the gateway holds `start`, `next-step`, `respond`, `continue`, `cancel`, `/active`, and `/open` requests for up to `TAMMA_BRAIN_CLOSED_POOL_WAIT_SECS` (default `45`, `0` disables, values above `45` are clamped to `45`) until a usable cell is back, instead of answering `503` immediately so released Desktops (whose short retry loop gives up after ~10 s) do not fail in-flight cycles. Concurrent held requests are capped per pool by `TAMMA_BRAIN_CLOSED_POOL_MAX_WAITERS` (default `256` per pool, plus a small per-seat cap of `8`); requests above either cap, waits that reach the deadline, unhealthy or crashed cells (still `active`), and waits interrupted by gateway shutdown receive the usual `503 CELL.UNAVAILABLE` (`Retry-After: 5`), and the other pool is unaffected.

#### Moving the cells to engine 22 (`sha-b1bd00b`): done

**Done on 2026-12-24, both pools, SaaS first, with the gateway at `28c5aaf`.** No run was open at the move, and there were no problems. Both pools moved on to engine 23 (`sha-4f6b6f9`) later the same day, the section below. The steps stay here as they were run, for the effects on runs and for a rollback to `sha-bb8d481`. From the engine 23 cells, go back to `sha-b1bd00b` first (the section below): CI checks no rollback from `4f6b6f9` straight to `bb8d481`.

Before it, both pools ran `sha-bb8d481` (Tamma #846, engine 16), so engines 17 to 22 went live in one step; the images of engines 20 and 21 were never deployed. CI's cell contract job "live sha-b1bd00b", which ran until the engine 24 cell was added, checked that image on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `bb8d481` with runs paused on it, and the rollback to `bb8d481` on the same databases.

0. **The gateway first.** It must be the one from the PR that added this section, or later: an older gateway drops the engine 22 fields and refuses the new call. A merge to `main` rolls the gateway out by itself, and every deploy also rolls the cells out to the tags it is given. Production ran `sha-bb8d481` only because both pool variables said so: a deploy with neither falls back to `sha-65fa001` (`deploy-hetzner.yml`). So leave `TAMMA_ELSA_TAG_SAAS` and `TAMMA_ELSA_TAG_DESKTOP` at `sha-bb8d481`, and pass no `elsa_image_tag` (it overrides both pools in one deploy), until `GET /version` shows this PR's merge commit or a later commit on `main` (check with `git merge-base --is-ancestor <merge> <commit>`). Only then go on.
1. **SaaS first.** Set `TAMMA_ELSA_TAG_SAAS=sha-b1bd00b` and run the deploy. Then check:
   - `GET /version`: `commit` and `brain_image` as before, `elsa_image` still the Desktop pool's digest;
   - `GET /healthz` and `GET /readyz`: `200`, `/readyz` with `{"redis_ok":true,"status":"ready"}`;
   - the deploy log: each SaaS cell's line shows the new image and its `digest=sha256:…`, each cell names the index of the store it runs on, and the `paused runs` / `running runs` counts printed before the rollout look as expected.
2. **Then Desktop.** Set `TAMMA_ELSA_TAG_DESKTOP=sha-b1bd00b`, deploy, and check the same, with `elsa_image` now the new digest.
3. **Publish flows that need an engine newer than 16 only after both pools have moved.** A flow file whose `requires.engine` is above 16 is skipped by a `bb8d481` cell. While one pool is still on `bb8d481`, that pool has no version of it. Disputed refusals come with such a file: a `desktop-coding` version with `refusalRoutes` needs engine 22, and if it routes to `requirement-question` or `tool-availability`, publish and switch on those two first. Until then no run has a dispute.

**What changes for runs**, those that are open at the move included, by engine:

| Engine | Change | For whom |
|---|---|---|
| 17 | #848: in a catalog flow with routes, a step reported `needs_approval` or `blocked` with no route for it waits for the person with no deadline. Before, the wait ended after an hour. Such waits stay in `/v1/workflows/active` and in the `paused runs` count. | every client |
| 17 to 19 | #849 `read_only_steps`, #853 `pr_delivery` and `preview_teardown`, #854 `local_flows`: flows that use them are left out of the catalog for a client that does not declare them, and their start is `422 PROTOCOL.UPDATE_REQUIRED`. | flows that say so |
| 20 | #860: in `desktop-issue-cycle`, a push, pull request or merge reported `needs_revision` after its change is no longer verified goes back to `verify`, or asks `unverified_change`, which only the person answers. | every client |
| 20 | #862: `assumptions` beside the person's answers, on waits and on what a run hands on. | every client |
| 20 | #867: an automatic answer only to an option the wait marks `orchestrator: true`; `400 approval_requires_user` otherwise. An answer that does not say who answered counts as automatic. The run keeps what its start declared, so a run from before the move keeps the old rule. | a start with `marked_answers` |
| 20 | #869: a run whose stored events cannot be read answers `history_incomplete: true` and goes on with a new list. | every client |
| 21 | #872: in `desktop-coding`, a refused result is not a measured failure: it has a count of its own (3), and asks instead of starting a debug run. | every client |
| 21 | #876: the question `red_tests_edited`, the person's alone. | a start with `red_tests_edited`; the older questions otherwise |
| 21 | #874: a late answer to a run the cell ended gets that ending. | every client |
| 22 | #880: an automatic `retry` or `goto` starts no limit over, and keeps the attempts it had. A run that waits with an option an older cell marked asks again when an automatic answer picks it and it is the person's now. | every client |
| 22 | #887: a catalog flow's stage may be named `review` without the coded flows' rule for that name. | every client |
| 22 | #875, #877, #878: disputed refusals. | a start with `refusal_dispute` (and `refusal_flows`), on a flow version with `refusalRoutes` |

**What to watch** after each step:

- `400 approval_requires_user` on `/v1/workflows/respond` (engines 20 and 22, above). A client that automates answers should ask the person then.
- `history_incomplete: true` on `/v1/workflows/events`. The cell keeps the unreadable list under `Tamma:BrainCell:EventsUnreadable`, and from the run's next event starts a new list with `run.history_incomplete`. Its error log line names the run, never what was stored.
- `502 CELL.UPSTREAM_ERROR` on next-step or respond, in the gateway's warnings: a cell answer the gateway does not accept. That includes a refusal's flow whose inputs are not the cell's codes. The warning names the field, never its text.

Don't roll the cells back below the running engine until clients stop on `conflict: run_unreadable` and `conflict: needs_newer_cell` (Desktop 0.1.72 or later). Older Desktops show such a run as stalled and send the same request again at every start, resume or retry.

**Before a rollback**, on the new cells, while they still run. An old cell cannot do any of this for you.

1. **Finish or cancel every run at a step the old engine does not know:** a `forge_action`, a `git_action` `git.branch.delete.local` (engine 21), or `verify_refusal` in `desktop-coding` (engine 22). Afterwards neither works: the old cells answer the run's next step and its cancel with `409` (`conflict: needs_newer_cell`). If one is missed, its owner's whole list of active runs (`/v1/workflows/active`) fails with `502 CELL.UPSTREAM_ERROR` until the cells roll forward. Other seats' lists keep working. After rolling forward the list works again and the run can be finished or cancelled.
2. **Answer or cancel runs that wait at `unverified_change`** (`desktop-issue-cycle`), or at `same_result_after_answer` that came from an unverified change. The old engine takes an automatic `retry`, and then pushes, opens the pull request or merges without verifying the change again. A person's `retry` there does the same.
3. **Answer or note runs that wait at `red_tests_edited`** (`desktop-coding`). On the old engine either choice (`restore_red_tests` or `approve_red_edit`) ends the run as `escalate red_tests_edited`.
4. **Runs at the question `refusal_disputed`, or waiting for a refusal's flow (`refusal_flow`), can stay.** Their flow version needs engine 22, so the old cells refuse every answer, step and cancel with `409` (`conflict: needs_newer_cell`), the person's too, still list them, and leave them as they are for the newer cells. Finish or cancel them first if their owners should not wait for that.
5. **Note the runs with an unreadable history.** The old cells will not show them. The new cell logs `The stored events of instance <id> cannot be read. They are kept in Tamma:BrainCell:EventsUnreadable; a new list starts` (an error) when it writes the next event of such a run. A run with no event since has no such line yet; only its events answer says `history_incomplete: true`.

Points 2 and 3, and what the old cells list of point 4, were read from `bb8d481`'s source. CI's rollback check runs points 1 and 4 on `bb8d481` cells (`real_cell_rollback`, `real_cell_disputes`). Point 1 is how `bb8d481` behaves, not how it should; only a later Tamma image can fix it.

**Rollback.** Set the pool's variable back to `sha-bb8d481` and deploy again, Desktop first if both pools moved. The `bb8d481` cells carry on the runs the new cells left. After a rollback, CI's rollback check also checks these points:
- coded Desktop waits lose their `orchestrator` marks but keep their options, so a `marked_answers` client asks the person instead, and the person's answer is taken;
- a run whose stored history became unreadable on the new cells, and that has had no event since, answers its events with an empty list and no `history_incomplete` flag, until its next event. Clients may show it an empty history. The run itself is not damaged, and carries on to its end when a client steps it;
- a run that had an event on the new cells has a new list, which starts with `run.history_incomplete`; the `bb8d481` cells read it and carry the run on;
- a flow version that needs an engine newer than 16 does not run on those cells. A run of one is refused with `409` (`conflict: needs_newer_cell`) and left as it is, for the newer cells to carry on. A new start takes the newest version those cells can run, and is refused in the same way when there is none.

Not checked in CI: whether a wait that Tamma #848 opened with no deadline on the new cells stays open after a rollback.

#### Moving the cells from engine 22 to engine 23 (`sha-4f6b6f9`): done

**Done on 2026-12-24, both pools, SaaS first, with the gateway at `4f68785`.** No run was open at the move. The image is Tamma 4f6b6f94, engine 23: #889, and #888's `run_unreadable`. Both pools moved on to engine 24 (`sha-314d8b4`) on 2026-12-25 (UTC), the section below. `saas-cell-2` and `desktop-cell-2` each logged one `503` from their own health check while they started; both were ready at the end of the deploy. Each SaaS cell also logged one error before it started listening, as in the move to engine 22. The steps stay here as they were run, for the effects on runs and for a rollback to `sha-b1bd00b`.

Before it, both pools ran `sha-b1bd00b`. CI's cell contract job "engine 23, 4f6b6f94" (later "live sha-4f6b6f9"), which ran until the engine 25 cell was added, checked `sha-4f6b6f9` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `b1bd00b` with runs paused on it, and the rollback to `b1bd00b` on the same databases. `b1bd00b` is the image before. The rollback below has not been run in production.

0. **The gateway first**, from the PR that added this section, or later. An older one refuses a receipt with `tool_sha256` (`400`) and drops `accepted_open_findings`. Desktop sends `tool_sha256` only to a gateway that lists `refusal_tool_hash` in `x-tamma-gateway-capabilities`. This gateway works with `b1bd00b` cells too: they ignore `tool_sha256`. Leave both pool variables at `sha-b1bd00b`, and pass no `elsa_image_tag`, until `GET /version` shows this PR's merge commit or a later one.
1. **SaaS first, then Desktop**, with `sha-4f6b6f9` and the same checks as for engine 22.
2. **Publish flows that need engine 23 only after both pools have moved:** a flow with `accepts_open_findings`, and the `desktop-coding` version that goes with a `tool-availability` that can end `install_requested`. That `desktop-coding` version must itself say `requires.engine: >=23`. Otherwise the cell ignores the person's choice to install (the refusal stands), and never notices that the same tool is missing again. Nothing checks this when the flow is published.
3. **Switch `tool-availability` on last.** On engine 22, or on a `desktop-coding` version below 23, a tool that an agent wrongly calls available can start the flow again and again.

**What changes for runs**, those that are open at the move included:

| Change | For whom |
|---|---|
| #888: a run whose stored step or wait the cell cannot read answers a step, an answer, a resume and `orc/decide` with `409` (`conflict: run_unreadable`) and stays as it is. A cancel ends it. | every client |
| #889: `accepted_open_findings` on an ending. | runs of a flow with `accepts_open_findings` |
| #889: the same missing tool a second time goes to the person; `install_requested`. | new runs of a `desktop-coding` version that needs engine 23, on a client that sends `tool_sha256` |

**What to watch** after each step: `run_unreadable` in clients' reports, and the cell's warning `Brain cell cannot read what run <id> … waits for`, which names the run and never what was stored; and the cell's warning `sent a tool_sha256 that does not count`, which means a client sends it in a wrong shape.

**Rollback** to `sha-b1bd00b`, Desktop first if both pools moved. Nothing has to be ended before it because of engine 23: it adds no call and no kind of step, so `b1bd00b` lists every run.

- A run of a flow version that needs engine 23 is refused with `409` (`conflict: needs_newer_cell`), its answers and its cancel too, whoever sends them, and is left as it is for the newer cells. That covers every run at one of the two choices only a person may make. `runs needing a newer engine` in the deploy log counts them. Finish or cancel them first if their owners should not wait for that.
- A run that had ended keeps its ending, with `accepted_open_findings`: the gateway has it on record. One that ended without the gateway hearing of it answers `needs_newer_cell` until the newer cells are back.
- New starts take the newest version those cells can run.
- A run that cannot be read is not refused by name there, since `b1bd00b` does not have #888.

CI's rollback check ran the first three points on `b1bd00b` cells (`real_cell_disputes`) until then. The older cells' rules for engines 20 to 22 (points 1 to 5 above) do not apply between these two images.

#### Moving the cells from engine 23 to engine 24 (`sha-314d8b4`): done

**Done on 2026-12-25 (UTC), both pools, SaaS first, with the gateway at `c4e11de`.** No run was open at the move, and no flow was skipped or left out. Both pools moved on to engine 25 (`sha-cc645aa`) later the same day, the section below. Each SaaS cell logged one error before it started listening, as in the moves to engines 22 and 23. The steps stay here as they were run, for the effects on runs and for a rollback to `sha-4f6b6f9`. That rollback has not been run in production.

Before it, both pools ran `sha-4f6b6f9`. CI's cell contract job "live sha-314d8b4" checks `sha-314d8b4` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `4f6b6f9` with runs paused on it, and the rollback to `4f6b6f9` on the same databases. Before the engine 25 cell was added, that job was called "engine 24, 314d8b44".

0. **The gateway first**, at the merge of #138 or later. It is live since 2026-12-24.
1. **SaaS first, then Desktop**, with `sha-314d8b4` and the same checks as for engine 22.
2. **After each pool, look for flows that were left out.** Engine 24 checks every flow in the store when it loads them, not only new ones (#891): a flow that starts another by an exact pin must declare at least that flow's engine, or it is skipped; a version that a flow takes by its range, and that needs a higher engine than that flow declares, is left out. A flow left with no usable version cannot be started. The cell's log says `Brain flow … skipped` for each. The deploy log counts those lines in the cell's last 30 minutes, which include the start of a cell that was just moved: expect `log summary: <cell> skipped=0`. The cell's health answer also lists them, under `flows.left_out`, and its manifest under `flow_store.left_out`; the deploy log's line for each cell prints neither.
3. **Publish flows that need engine 24 only after both pools have moved:** a flow with a route for `nothing_to_do`.

**What changes for runs**, those that are open at the move included:

| Change | For whom |
|---|---|
| #892: `approves: true` on the option that approves an action. A catalog flow's wait that an older cell opened has no mark until it is asked again. | every client |
| #893: a commit step lists `nothing_to_do` in `accepts_action_outcomes`. A client that sends it ends the step as a failure with the reason `git_action.nothing_to_commit`, or on the flow's own route. A commit step that an older cell had already handed out announces nothing. | a client that sends it |

**Rollback** to `sha-4f6b6f9`, Desktop first if both pools moved. Nothing has to be ended before it because of engine 24.

- A run of a flow version that needs engine 24 is refused with `409` (`conflict: needs_newer_cell`) and left as it is for the newer cells. Only a receipt `nothing_to_do` gets the `400` below there too.
- Every other run goes on. Its options have no `approves` and its commit steps announce nothing.
- A client that got a commit step before the rollback may still send `nothing_to_do`. The older cell answers `400` (`invalid_body`), records nothing, and the step stays open for the receipt `failed`.

CI's rollback check runs all three points on `4f6b6f9` cells (`real_cell_disputes`).

#### Moving the cells from engine 24 to engine 25 (`sha-cc645aa`): done

**Done on 2026-12-25 (UTC), both pools, SaaS first, with the gateway at `2f8f09c`.** No run was open at the move, and no flow was skipped. The cells in production run `sha-cc645aa`. Each SaaS cell logged one error before it started listening, as in the moves before, and `saas-cell-2` logged one `503` from its own health check while it started. The steps stay here as they were run, for a rollback to `sha-314d8b4`. That rollback has not been run in production.

Before it, both pools ran `sha-314d8b4`. CI's cell contract job "live sha-cc645aa" (before the next cell was added: "engine 25, cc645aa0") checks `sha-cc645aa` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `314d8b4` with runs paused on it, and the rollback to `314d8b4` on the same databases.

0. **The gateway first**, at the merge of #142 or later. An older one refuses a receipt with `settled_by` (`400`), and never tells the cell that a client declares `requirements_settled_by`.
1. **SaaS first, then Desktop**, with `sha-cc645aa` and the same checks as for engine 24, the look for flows that were left out included.
2. **Publish `desktop-requirements` with `untilAnswered` only after both pools have moved.** Older cells skip it. Clients that do not declare `requirements_settled_by` keep the version before it, so that one stays in the store.

**What changes for runs:** nothing for a run of a flow that is in the store today. A version with `untilAnswered` has no limit on question rounds, and `maxChangeRounds` counts the automatic changes on their own.

**Rollback** to `sha-314d8b4`, Desktop first if both pools moved.

- A run of a flow version that needs engine 25 is refused with `409` (`conflict: needs_newer_cell`) and left as it is for the newer cells. Every other run goes on.
- A new requirements run is of the version before, for every client. `settled_by` on its receipts is ignored.

CI's rollback check runs both points on `314d8b4` cells (`real_cell_disputes`).

#### Moving the cells to `sha-bf98df1` (still engine 25): done

**Done on 2026-12-25 (UTC), both pools, SaaS first, with the gateway at `8de3002`.**

Before it, both pools ran `sha-cc645aa`. CI's cell contract job "live sha-bf98df1" (before the next cell was added: "engine 25, bf98df12") checks `sha-bf98df1` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `cc645aa` with runs paused on it, and the rollback to `cc645aa` on the same databases. The gateway needs no change first.

1. **SaaS first, then Desktop**, with `sha-bf98df1` and the same checks as for engine 25.

**What changes for runs**, open ones included:

- A run of any flow that waits for a person is kept until the person answers or cancels it (Tamma #901). Before, only the runs of store flows were; a built-in flow's run was deleted 46 hours after it last moved, and 166 hours after its start at the latest.
- Loops in the built-in Desktop flows ask the person, or go on with what they know, where they started again or went round for ever (Tamma #898).

**Rollback** to `sha-cc645aa` or any older image, Desktop first if both pools moved. **It can delete runs that wait for a person.** The older cells' clean-up starts right after they do, and removes every built-in flow's run that has waited longer than 46 hours, or that started more than 166 hours ago. What it removed is gone. So **count first**, while the newer cells still run:

1. Deploy once more with the tags both pools have now, and read `paused runs: <pool> <N>` in the log. The count in the log of the rollback itself comes too late: the cells are recreated right after it.
2. **`0` in the pool you roll back:** go on. **Any other number, or `unknown`:** don't roll back yet. The number also has runs that wait for a computer; the log can't tell them apart, so take each as a person's.
3. To keep them, first merge a change that gives that pool's cells a higher `TAMMA_BRAIN_CELL_RUN_RETENTION_HOURS` and `TAMMA_BRAIN_CELL_RUN_MAX_AGE_HOURS` in `deploy/docker-compose.cells.yml`, which passes neither today. Then roll back.
4. Count again after the rollback. A lower number than before needs a reason.

This holds from every image since `sha-bf98df1`, so also from `sha-c9dc5e4`. Every other run goes on: the engine number is the same.

#### Moving the cells to `sha-c9dc5e4` (still engine 25): done

**Done on 2026-12-25 (UTC), both pools, SaaS first, with the gateway at `c0c57c2`.** No run was open at the move, and no flow was skipped. Each SaaS cell logged one `503` from its own health check while it started.

Before it, both pools ran `sha-bf98df1`. CI's cell contract job "engine 25, c9dc5e4a" checks `sha-c9dc5e4` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `bf98df1` with runs paused on it, and the rollback to `bf98df1` on the same databases. The gateway needs no change first. The gateway changes that use the new calls (#155, first opened as #148, #149 and #150) are merged only after **both** pools run it.

1. **SaaS first, then Desktop**, with `sha-c9dc5e4` and the same checks as for engine 25.

**What changes for runs:**

- Runs of the current versions that start after the move (Tamma #900): a failed verification goes back to the developer with its output, a stage that passes starts its count over, and a denied commit asks the person ("Commit it after all", "Change something first", "Stop this work") where the run ended before. A run that is open during the move goes on as it began.
- The cells answer the calls to list and cancel a seat's open runs, to say that a step waits for a person, and to go on with a run after a lost answer (Tamma #902, #903, #904). No client reaches them before the gateway has them.

**Rollback** to `sha-bf98df1`, Desktop first if both pools moved. It keeps waiting runs; going further back does not (the section above). If the gateway already has #155, its calls then answer `503` until the cells are back. A step that waits for a person is no longer protected from the 24 hours of a quiet run.

#### Moving the cells to `sha-6ddd6c0` (still engine 25): done

Both pools run `sha-6ddd6c0`. CI's cell contract job "live sha-6ddd6c0" checks `sha-6ddd6c0` on real cells: every engine case, the Desktop clients' fixed answers, the upgrade from `c9dc5e4` with runs paused on it, and the rollback to `c9dc5e4` on the same databases. The gateway has what it needs since #153.

1. **SaaS first, then Desktop**, with `sha-6ddd6c0` and the same checks as for engine 25.

**What changes for people:**

- Waits of the built-in Desktop flows say what they are for (`purpose`), and each option names the action it stands for (`action_key`) (Tamma #905). A question that was open before the move says neither until it is asked again.
- An automatic `escalate` hands the question to the person instead of ending the run (Tamma #907).

**Rollback** to `sha-c9dc5e4`, Desktop first if both pools moved. New questions lose both fields, so Desktop asks the person. An automatic `escalate` ends the run again wherever that cell takes one.

#### Moving the cells to `sha-7b9904a` (engine 27): done

Both pools run `sha-7b9904a`. CI's cell contract job "live sha-7b9904a" checks `sha-7b9904a` on real cells (including engine 26 `approval_changes`, `#908` waiting-parent `continue`, unchanged old-client behaviour while the gateway does not declare `temporary_error_retry`, upgrade from `6ddd6c0f` with paused runs, and rollback to `6ddd6c0f`).

1. **SaaS first, then Desktop**, using a whole-pool move (`pool_upgrade_action=upgrade`, `pool_upgrade_image_tag=sha-7b9904a`), setting `TAMMA_ELSA_TAG_SAAS` and `TAMMA_ELSA_TAG_DESKTOP` to `sha-7b9904a`, and running one normal deploy afterwards to clear both pins.

**What changed for runs:**

- `#908`: `/v1/workflows/continue` also answers for an issue cycle waiting for its subtasks.
- `#909` (engine 26): clients declaring `approval_changes` get `request_changes` / `rework` / `changed: false` at approvals; opted-in runs are pinned to engine 26.
- `#913` & `#918`: automatic retry limits, `same_result_after_answer` person handover, and direction-by-hash on stuck coding/debug review loops.
- `#916`: durable per-instance claim fence, and going on after an interrupted resume (`TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true`).
- `#912` (engine 27): `temporary_error_retry` is present in the cells, but the gateway does not declare or forward it yet.

#### Moving the cells to engine 29 (`release/engine-29`)

Both pools run `sha-7b9904a` (engine 27). Engine 28 is skipped; the next move target is engine 29 (`release/engine-29`, which carries `#933`, `#934`, `#935`, `#938`, `#939` with engine 27's closing, retention, cancel, and list behaviour unchanged). CI's cell contract job checks the pinned engine 29 commit on real cells (`#934`, `#935`, `#938`, `#939`, upgrade from `7b9904a1` with paused runs, and rollback to `7b9904a1`). The whole-pool move rehearsal (`tests/cell-upgrade/rehearse.sh`) moves `sha-7b9904a` -> engine 29 -> restore `sha-7b9904a` end-to-end.

Deploy in this order:

1. **Gateway first** (already live on `main`), so `accepts_checks_absent` / `checks_absent`, `settle_choices`, stage-level `action.outcome`, and `delivers_changes` pass through and invalid `checks_absent` values return `400 invalid_checks_absent`.
2. **Whole-pool cell move** (**SaaS first, then Desktop**) with `pool_upgrade_action=upgrade` and `pool_upgrade_image_tag=<engine-29-tag>` (which must be listed in `deploy/hetzner/paused-runs.sh`; unlisted commits are refused before any container or the database is touched), following the general procedure in **Whole-pool cell moves and recovery** below (confirm clean pre-move reports and free disk space, record the target digest and Move ID, verify digests/registration/flow index/`stuck runs: none` after each pool, update `TAMMA_ELSA_TAG_SAAS` then `TAMMA_ELSA_TAG_DESKTOP` to the new tag, and finish with one normal deploy to clear both pins).
3. **Desktop app last**, to report `checks_absent` when a step announces it and to use `settle_choices` on `desktop-debug`.

**What changes for runs:**

- `#933`: answers to review questions; covered by the engine's own tests. An app needs no change.
- `#934` (feature floor engine 28): verify steps announce `accepts_checks_absent` (`["build", "lint"]`) and accept `checks_absent` (`build`, `lint`, `typecheck`, up to 16 entries) for a check the project does not define (unknown names return `400 invalid_checks_absent`; steps issued before the move carry no `accepts_checks_absent` and behave unchanged).
- `#935`: `desktop-debug` runs for clients declaring `settle_choices` advance from exhausted `settle` without votes to `settle_orchestrator` (`review_settle_person`); clients without `settle_choices` keep today's `step_failed` wait on `settle`.
- `#938`: stage-level `action.outcome` is recorded (omitting `action_key`) when a step asks for `action_outcome` without a declared action call (such as `desktop-issue-cycle`/`sync`).
- `#939`: `delivers_changes` in `/v1/workflows/catalog` and `/v1/workflows/start` reports whether a flow lands code in the repository (`desktop-issue-cycle`: `true`; `desktop-triage` and reading flows with `git_read`/`forge_read`/`web`: `false`). Runs started before the move keep their stored `delivers_changes` value on repeated starts.

**Rollback:**

- **Before reopening has begun** (`PHASE` is not `reopening` or `fix_forward`): dispatch `pool_upgrade_action=restore` with empty `pool_upgrade_image_tag` and `pool_upgrade_restore_move_id=<move_id>` to restore `sha-7b9904a` and its pre-move backup. At close, `upgrade` records both cells' flow channel (`FLOW_CHANNEL`), list number (`FLOW_SEQ`), and loaded flow snapshot (read while the pool is still open, before the trial backup; refusing at preflight if unreadable, if `FLOWS_CHANNEL` differs from the running cells, if the relay URL is missing or invalid, or if any enabled flow version at or below `active` has unknown requirements, is skipped on this pool without being loaded for the other pool only, or becomes newly startable on the target engine). Before reopening after any action, both cells must agree on their loaded flows without unexpected additions, hash changes, missing versions, or newly enabled flows, and both must hold exactly the list the store has now (they get up to 2 minutes together for this and for the reading itself; after that the move stops with `post_move_flows_behind` or `post_move_manifest_unreadable`, the pool stays closed, and the run summary names the one next step; a flow switched off meanwhile is allowed and printed; right before the cells are registered the list number is compared once more); on `restore`, both cells must also confirm a flow-store `checked_at` later than their own container start, no `last_failure`, the same `channel`, and `seq >= FLOW_SEQ`. If any check does not pass, the pool stays closed and the run summary names the next step. If the loaded flows differ because a list was published during the move (`post_move_flows_changed`), that list must be corrected first: publish one with a higher number and the same active versions, files and switched-on flows as before, then run the printed dispatch. **Do not publish flow lists while a move runs or is unfinished.** A move file from before these fields existed can't be finished this way: `upgrade` refuses it before it changes anything (`older_move_file`) and `restore` refuses it too (`restore_flows_missing`), so make sure that no move is unfinished (no `move-<pool>.env` on the host) before the script is updated. Engine 29 bookmarks keep plain engine 27 required flags, and older cells ignore `checks_absent` and emit no `accepts_checks_absent`.
- **Once reopening has begun or after a finished move**: `pool_upgrade_action=restore` is refused (only a `restore` that was itself interrupted while reopening may be finished; it does not load the database again). After an `upgrade`, **fix forward** with a corrected newer image (`pool_upgrade_action=upgrade`); an unfinished `restore` or `reset_empty` goes on only with itself. A manual restore of the pre-move backup after reopening would lose **every run begun since the reopening, every answer given, and every step finished since then in older runs** (while the gateway's Redis still holds newer positions).
- **Do not downgrade only the image on the current database** or run a rolling downgrade with `TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true`. Normal deploys refuse changing a pool's image in either direction.

**Going back to an older Lite.** A Lite step that announces `accepts_checks_absent` carries a version 8 run token. A Lite from before it cannot read that token: a receipt answers `401 invalid_run_token` and continuing the run answers `404 unknown_instance`. The run can go on once a Lite that reads version 8 is back, as long as Lite still keeps the run (an idle run is kept for a limited time) and its flow version. So go forward with a fix rather than back, or keep the current Lite until those steps are finished.

**Rolling the gateway back.** Don't roll it back past the merge of #142 while a `desktop-requirements` with `untilAnswered` is in the store: a gateway from before it answers a receipt with `settled_by` with `400`, and the runs that need it cannot say what settled a question. Don't roll it back past the merge of #138 while the cells announce `nothing_to_do` (Tamma #893): roll the cells back to an image that does not announce it first. An older gateway answers such a receipt with `400`. It records nothing and the step stays open, so a Desktop with the fallback ([`DESKTOP-CLIENT.md`](DESKTOP-CLIENT.md), "What this gateway takes") sends the step again as `failed`, but one without it is stuck at the commit. `sha-4f6b6f9` and older cells do not announce it.

Just before it recreates the cells, the deploy log shows `paused runs: <pool> <N>`, `running runs: <pool> <N>` and `runs needing a newer engine: <pool> <N>` for each pool (`deploy/hetzner/paused-runs.sh`). These are root runs that are still open in the pool's database: those that wait at a bookmark, and those that do not. Only counts are printed, read in a read-only session over the database container's own socket. The third count is how many of them need a newer engine than the image being deployed has. The new cells answer those with `409 needs_newer_cell` and leave them as they are, until a newer image is back; expect 0 except on a rollback. If a database cannot be read, the count is `unknown` and the deploy goes on. The third count is also `unknown` when one open run's state cannot be read, or when the script does not know the image's engine (an image not in its list, or a tag that is not `sha-` and a commit): add each new cell image to `engine_of` in the script. A 0 does not mean that a rollback is safe for every run: a run on an older flow can have a step or wait that a newer cell stored in a form the older cell cannot read. The count leaves such a run out, and the active list marks it `decision_unreadable` on cells that can say so. After the rollout, each cell's line shows its image and `digest=sha256:…`, the digest of the image the container runs, or `digest=unknown`.

Rolling cell deploys (`deploy/hetzner/roll-cells.sh`), the post-deploy stuck-run check (`deploy/hetzner/stuck-runs.sh`), and the post-deploy unexpected-runs report (`deploy/hetzner/unexpected-runs.sh`) have six operational notes to keep in mind:
- The rollout runs only as a part of the deploy workflow. Started any other way, without the deploy's lock, it changes nothing and says so. It takes the pools of the cells from the Compose file, and stops before it touches a cell if it is given another pool, or if a pool has an unfinished move.
- The rollout never changes an engine: it stops before it touches a cell if any cell of the pool, named or not, has another image than the compose file gives it, or if the pool has no cell to compare with.
- A normal deploy asks every running cell for its flow channel first. If a cell does not answer, the channel its container was made with counts, so a deploy can repair a cell that is down. It stops if neither can be read, if the answer breaks off twice, if the channel is another one, or if no cell runs. One stopped cell next to a running one is started by the deploy.
- The rollout budget (`CELL_ROLL_BUDGET`, 15 minutes) limits waiting for health, not the whole operation. Part of it is set aside for the questions to Docker after a start and for the last look at a pool. If the time is over before there is an answer, the message says that nothing is known about the cell; it does not call it unhealthy. A Compose command that failed and a cell that is not healthy have two different messages. If the time runs out during a rollout, the deploy ends as failed, with the cell it was waiting for unknown and the cells after it untouched: look at that cell first, then start the same deploy again, which repairs a cell that is down, leaves the finished ones alone and rolls the rest.
- A run locked at both samples can be missed by the stuck-run check.
- After `stuck runs: <pool> ...` and relay-key retirement, normal deploys stream `deploy/hetzner/unexpected-runs.sh` read-only over SSH (`bash -s`) once per non-excluded pool (`desktop` and `saas`) under its own time budget, taking `deploy.lock` non-blocking only for the short query and strictly validating exit codes (`0`/`1` only) and allowlisted public definition IDs on the runner (MVCC `SELECT` in a read-only transaction with `statement_timeout=15000`, `lock_timeout=5000`; no file upload/install; never fails or changes a deploy). It prints only `none`/`some`/`unknown` and allowlisted public flow definition IDs (everything else is `<other>`; never private names, run IDs, or counts).

#### Whole-pool cell moves and recovery

**One rule on top: when in doubt, start a new dispatch — never click "Re-run failed jobs".**

Dispatch "Deploy Hetzner Docker Compose" with `pool_upgrade_action` (`upgrade`, `restore`, `reset_empty`, or `start_again`), `pool_upgrade_pool` (`desktop` or `saas`, one pool per run, in either order; the other pool must have no unfinished move and two healthy cells), `pool_upgrade_image_tag` (pinned tag for `upgrade`/`reset_empty`; empty for `restore`/`start_again`), and `pool_upgrade_restore_move_id` (required for `restore`; must match the current unfinished move's `MOVE_ID`). While a pool is closed, the gateway holds requests up to 45s unless waiter limits are reached, and normal deploys skip any pool with an unfinished move (`move-<pool>.env`) or wait up to 15 minutes and then stop if `deploy.lock` is held. A retry (`github.run_attempt >= 2`, or a missing/invalid attempt) is allowed ONLY when `move-<pool>.env` still names the same operation ID (or `done-<pool>.env` names it with no move file); in every other case it is refused before touching the database. A kill exactly between the two cell registrations during reopening leaves one healthy cell with the right image open until the retry (same as one cell down in normal operation; no two versions ever share a database).

**Before closing.** A new move needs both cells of its pool active in the gateway: going back registers both, so a cell that was offline before would come back with it. A new `upgrade` tries everything read-only while the pool is still open: the target image and the image to go back to, the image of the pool's database, free space, a trial backup that is checked and deleted, the stuck-run report, and unexpected unfinished runs (`deploy/hetzner/unexpected-runs.sh`; `some` or `unknown` refuses, unless `pool_upgrade_accept_unexpected_runs=true`). It also counts the pool's open runs, and the engine is moved only when there is none: every unfinished run in the pool's database counts, also one that waits for a person and a part of another run, and what cannot be read counts as open. The first look happens here, while the pool is open; the deciding one happens after the gateway has closed the pool, both cells are stopped and their last database sessions have ended, because only then can no new run start and nothing is still being written. The script never ends a run, and `pool_upgrade_accept_unexpected_runs=true` does not let an open run go along. The database has to run the image that the Compose file names for it, because Compose would otherwise start another one together with the cells; if it does not, or if that can't be read, a new `upgrade` or `reset_empty` is refused (`preflight_db_image`): finish one normal deploy first, then start the move again. The pool's data has to be on the one volume that the Compose file names, and on that alone; the script reads that from the database's container and asks PostgreSQL for the number of its data. If the volume is another one, is missing, or can't be read, a new move is refused while the pool is open (`preflight_db_volume`): tell the coordinator. The move file keeps volume and number (`DB_VOLUME`). They are compared again before the cells start, before the database is emptied and before a backup is loaded, also when a move goes on or goes back, and once more after every start of cells, because Compose may replace the database's container then. A move that has begun stops with `database_volume` if something doesn't fit, with the pool closed; if other data shows only after the start (`database_after_start`), both cells are stopped again before anything opens. In both cases do nothing by hand and tell the coordinator; the printed step goes on once the database has its own volume and data again. A move file without `DB_VOLUME` is from an older script version and is refused whatever the action (`older_move_file`): follow the manual recovery below. A move that has begun, and `start_again`, pull that image themselves if it is not on the host, before they touch a container (at most 300 s). If that fails (`pull_db_image`), nothing has changed: once the image can be pulled, run the printed step. A move that has begun also starts its database if its container is stopped or gone, for example after a kill while Compose replaced it: with the data on its volume. If cells of the pool still run then, they would end by themselves some seconds after their database is back, so the script first closes the pool in the gateway, confirms that, and stops both cells cleanly; `start_again` and going back do the same, and so does finishing a reopening when the Compose file names another image for the database by then. Cells that started before their database count the same if it came back without the script, because such a cell may run on without ever getting healthy; a start time that can't be read counts as before. So does a running cell that gives no good answer itself for 60 s: Compose would leave it as it is. If it doesn't answer after its new start either, the pool stays closed, and the same action stops and starts it once more. If closing can't be confirmed (`close_before_database`), no cell is stopped and no database started: make sure that the gateway answers, then run the printed step. That is always the step of the saved move, not of the action that was just asked for. Going back needs the same: unless both cells run and answer, it reads in the gateway first that both are offline, and otherwise touches no cell. The printed step also goes on if the cells are not confirmed as stopped (`stop_before_database`), if the image of the database can't be read (`database_image`), or if the database does not get healthy (`start_database`). If the volume is not there (`database_volume`), it starts nothing, so that Compose does not make an empty one, and so does `start_again`: tell the coordinator. Compose may replace the database's container together with the cells, so the script looks it up again after every start of cells. If there is not exactly one running then (`database_after_start`), the pool stays closed and the printed step goes on. Each of these messages names the pool, says whether it is closed, and names the workflow run to start next. While a move is unfinished, no change of the database image is merged. A failure here leaves the running pool as it is; the staged scripts and the pulled image stay on the host. An open run found before closing fails the attempt and changes nothing (`open_runs`). An open run found after closing fails it too: an `upgrade` that started no new cell, or a `reset_empty` that has not touched the database, opens the pool again on its old image. Let the runs finish, or have them ended by whoever they belong to, then start the move again. If an earlier attempt of the same move had started other cells or emptied the database already, the pool stays closed: the move file keeps the action, image and phase of that attempt until another image has passed every check, and the script prints the one step that opens the pool again. The checks run again once the pool is stopped, and the target image must still be the same build then. The image is pulled under the deploy lock. A tag that a cell of either pool has, or that `.env` names for one while it is on the host, is not pulled again: the image that is here is taken, with a warning (`Image not pulled`). If that tag does not name the cells' own image on this host, or the cells' images can't be read, the move is refused (`pull_image`). A different build always needs another tag. Backup, stop and start each have a time limit, so a Docker command that hangs does not keep the lock.

**An unfinished move goes on only with its own action, or with `restore`.** `restore` is possible once the move has a backup, and only before reopening has begun. Until anything has changed (no new cell started, no database work), `start_again` ends the move and opens the pool on its old image. Every other action is refused before anything is touched, and the message names what is possible. `reset_empty` empties the database only after this same move has made a backup and read it back. The script never proposes a reset by itself: after one that broke off it names the reset again only together with that backup.

**A pool without running cells.** The normal deploy refuses it, before it installs a file or replaces `.env`. If it can't read which cells run (`Running cells unknown`), it stops as well: start the deploy again. Otherwise dispatch `pool_upgrade_action=start_again` with the pool alone (no tag, no Move ID). It never empties or loads the database, which may have any number of open runs; they go on afterwards. Flow channel and flow list are checked as in every opening. It looks only at its own pool.

- **No move is unfinished** (no `move-<pool>.env`): it works for removed and for stopped cells, and is refused while a cell of the pool runs. The image comes from `done-<pool>.env`, the record of the last finished move, and `.env` must still name the same tag. If the tag names another build by now, the recorded one is started, provided it is on the host or its tag brings it back (a tag that the other pool uses is not pulled for this). If that record names the volume of the database, it has to be that one. `.env`, the pin and the record stay as they are.
- **A move, or a `start_again`, was interrupted** (`move-<pool>.env` is there) and nothing has changed yet: the image, the volume and the resume switch come from that file. Cells may run then. Those that have to be stopped or started are, but only once the gateway has both offline. `.env` and the resume switch are written again as they were before the move. The tag in `.env` is not compared.

In both cases it may start what the cells depend on before it touches a cell: the pool's own database if it does not run (its missing image is pulled first), and the pool's forwarder to the flow store. If it refuses with `start_again_no_record`, `start_again_other_tag`, `start_again_other_image`, `start_again_image_gone`, `start_again_cell_runs`, `flow_channel_changed`, `preflight_env` or `preflight_gateway`, no container, setting or database was touched. If it stops later (`database_volume`, `start_again_database`, `close_pool`, `start_again`), the message says what was not started; the database or the forwarder may run by then. In every case tell the coordinator, and do nothing by hand; after a kill, dispatch it again.

**Known limit.** In two states there is no other way than repeating the saved action: a `restore` whose backup is loaded (`PHASE=db_done` or `reopening`), and a `reset_empty` that is reopening. If the saved image does not start there, the pool stays closed and nothing is lost. The message then says "tell the coordinator", with the state it found and the ID of the image. There is no dispatch for this case, by design.

**Known limit: changes by hand.** While a move or a deploy runs, nobody changes files, volumes or containers on the host by hand. The script compares what it can, but it doesn't protect against that. The steps under "If GitHub fails in the middle of a move" hold the deploy lock, so no move or deploy runs next to them.

**Going back by itself.** If an `upgrade` fails after closing but before it starts the first new cell, or a `reset_empty` before it touches the database (or its connection is lost, or it is stopped by a signal), it starts the old cells again, checks them, and opens the pool: `Pool '<pool>' is OPEN again on its old image; nothing was changed`. A Studio of the pool, or its tunnel, that runs is stopped with the cells, and the move goes on only when neither runs any more (`stop_studio`), because everything that uses the pool's cells has to be stopped first. What the move stopped is started again when it goes back; if that fails, the log has the command to start it by hand, because no normal deploy starts it. The dispatch still fails, and that move has ended. The old cells open again only with the list the store has now; if the store cannot be read, with the newest list this move has seen, and the log says so. The newest answer of each cell counts for this. A newer list number that any attempt of this move has seen (in the store, in a cell, or in the check of unfinished runs) counts from then on, also when the store cannot be read later; both cells must hold the same list, else the pool stays closed and the next step is to repeat the `upgrade`. From the first new cell on, the database may have changed, so the way back is `restore`. `restore` is not checked for open runs, because it puts back what the check has already seen. Going back to an older image once reopening has begun, or after the pool is open again, follows the same rule: with an open run it is refused. A `SIGKILL` or a host that goes down can't be handled by the script: use the table below.

**A normal deploy never changes a pool's engine.** It rolls one cell after the other, and two engine versions must not write to one database. If the tag it is given (variable, input, or the fallback for an empty variable) differs from the pool's image in `.env`, it stops before it touches a container (`Engine change refused`).

**A normal deploy never makes a new volume for a pool that is there.** Before it installs a file or starts a database, it checks for each pool of the deploy that the volume the Compose file names is on the host, that a container of the pool's database, running or not, has its data on that volume alone, and that there is such a container if a cell of the pool runs. If not, or if that can't be read, it stops with nothing changed (`Database volume refused`): tell the coordinator. A server that has no volume for a pool is not set up by this deploy.

| State on the host (`move-<pool>.env` / `done-<pool>.env`) | What to dispatch ("Deploy Hetzner Docker Compose") | What not to do |
|---|---|---|
| **Readable move file, `PHASE` and `DB_STATE` both empty** | Inspect gateway status, running containers and the move file. The pool may already be offline. With `CELLS_STARTED=no` nothing has changed yet: repeat the saved action (`MOVE_ACTION`), or open the pool on its old image with `start_again`; an `upgrade` or `reset_empty` still goes back by itself if a check fails. With `yes`, or without that line, new cells may have started and changed the database: dispatch `restore` with an empty tag and `pool_upgrade_restore_move_id=<MOVE_ID>`. Only if the saved action is `upgrade` can you repeat the `upgrade` instead, with the same or a fixed compatible pinned tag (refused with open runs). | Do not assume the database is unchanged. No other action goes on with this move (`other_action`). Do not dispatch `restore` without a matching `MOVE_ID`, `BACKUP_FILE` (`elsa-<pool>-<MOVE_ID>.pgdump.gz`), and `BACKUP_SHA256`. |
| **Database work unfinished** (`DB_STATE=restore` or `reset_empty`) | Fresh dispatch: the same action. `restore`: empty tag and matching `pool_upgrade_restore_move_id`. `reset_empty`: pinned tag; or `restore` instead, to have the database as before. | An unfinished `restore` goes on only as `restore`. `upgrade` is refused in both cases (`other_action`). |
| **`PHASE=db_done`** | Fresh dispatch: the same action (`restore` with empty tag and matching `pool_upgrade_restore_move_id`, or `reset_empty` with the same tag), to start and reopen without touching `elsa` again. After a `reset_empty` also `restore`, which loads the backup. | Do not drop/reload `elsa` manually. `upgrade` is refused, and so is `reset_empty` after a `restore` (`other_action`). |
| **`PHASE=reopening`** | Fresh dispatch: the same action and tag (closes both cells offline first, checks health, then registers; an interrupted `restore` or `reset_empty` finishes this way too, without touching the database again). After an `upgrade` also `upgrade` with a fixed tag (`fix_forward`). With open runs another image is refused (`open_runs`), and the same action and tag still opens the pool. From `PHASE=db_done` on, the saved action with the saved tag means the recorded image as long as that is on the host, also when the tag names another build by now; another build needs another tag. | `restore` of an `upgrade` or `reset_empty` is refused (`reopening_locked`), every other change of action, too (`other_action`). |
| **`PHASE=fix_forward`** | Fresh dispatch: `upgrade` with the current or another fixed tag (add `pool_upgrade_accept_unclean_stop=true` or `pool_upgrade_accept_unexpected_runs=true` only after checking). With open runs, another engine image is refused (`open_runs`); the image that started last is let through so the pool can be opened again. | `restore` (`reopening_locked`) and `reset_empty` (`other_action`) are refused. |
| **State unknown** (e.g., gateway close/read-back failed) | Inspect gateway `/v1/admin/cells` and server `detail-<pool>.log`, fix gateway connectivity, then start a fresh dispatch with the action and tag of the move file (`restore`: matching `pool_upgrade_restore_move_id`). | Do not assume the pool is closed or open without checking `/v1/admin/cells`. |
| **Move file missing** | Inspect `/v1/admin/cells`, `docker compose ps -a`, `detail-<pool>.log`, `done-<pool>.env`, the pin and the available backups. If the newest operation finished and both cells are healthy and open on the intended image, dispatch nothing (or fix forward with a newer `upgrade` tag). If the move never started (or failed in preflight) and the old pool is healthy and open, start a fresh `upgrade` with the intended pinned tag. If no cell of the pool runs and its last move had finished, dispatch `start_again`. If a destructive step may have started or the database is incomplete, pause normal deploys and follow the manual recovery procedure below. `pool_upgrade_action=restore` is refused when no unfinished `move-<pool>.env` exists. | Never retry an old job. Do not expect `restore` to roll back a finished move or a preflight failure. |
| **Move file unreadable** | Pause normal deploys. Preserve the damaged file in place and copy it aside for inspection. Check `/v1/admin/cells`, `docker compose ps -a`, `detail-<pool>.log`, the pin, the previous done file and the backups. Follow the manual recovery procedure below before removing or replacing the unfinished-move marker. | Do not remove the marker just to allow a dispatch. Do not assume the previous done file names this move's backup. |
| **Done file already names the newest operation** | Check `/v1/admin/cells` and cell health — **dispatch nothing** (or fix forward with `upgrade` and a newer pinned tag). | `restore` is refused for a finished move; do not dispatch `reset_empty` unless discarding live data is intended. |

**Manual recovery when move state is lost.** Keep normal deploys paused and hold `deploy.lock` during manual changes. Preserve the state files, logs, backups and any recoverable current database. Before database repairs, take both affected cells offline, confirm both are offline through `/v1/admin/cells`, stop both and verify neither is running. Identify the interrupted operation, its intended backup and compatible image from independent records. Verify the archive and its recorded checksum where available. If a trustworthy copy of the current move file exists, restore it atomically and follow its recovery row. Otherwise, have an operator recover and verify `elsa` manually from the intended backup if necessary. If the recovery point cannot be established, stop and investigate. Once the database is known good, preserve the damaged marker under a different name. Set the pool's image in `.env` to the compatible image, start both cells with the deploy's own compose file and profiles while the gateway still has both offline (`docker compose -f docker-compose.cells.yml … up -d --no-deps <pool>-cell-1 <pool>-cell-2`), and check that both are healthy and that their image ID is the one of that image. Then register both cells in the gateway again with their saved entries (`cells-<pool>.json` in the state folder, one `POST /v1/admin/cells/register` for each) and check in `/v1/admin/cells` that both are active. The pool is open again. Release the lock; a fresh `upgrade` is a new move from here on and follows the rules above. Keep normal deploys paused until both cells are healthy, gateway registration is verified and the pin is correct.

The cells' networks have no internet access, and that stays so. A pool that reads the store gets a forwarder (`flow-store-desktop` or `flow-store-saas`) that passes TLS connections to the relay's host (`brain.tamma.dev`) and refuses any other. It shares a network with that pool's cells alone, and cannot read the traffic. It needs outbound TCP 443, and UDP 53 to `1.1.1.1` and `9.9.9.9`.

`scripts/test-flow-store-env.sh --network` checks all of this with made-up values.

The K3s reference in section 6 has no such forwarder, and its network policies block the store. Keep its cells on `sha-65fa001`.

#### If GitHub fails in the middle of a move

Use this only when a move has stopped half-way **and** GitHub Actions can't be used. If GitHub works, use the table above.

**Which version the steps belong to:** the move script as of #192 and #205, which writes the database's volume (`DB_VOLUME`) and a stop that it gave (`STOP_GIVEN`) into its move file. They also need one normal deploy with both of these before the move, because that puts the volume check (`apply-pool-pins.sh`) on the server. Step 2 looks for the volume in the move file and, for way A, for that check on the server. It says `STOP` if one is missing.

First look at what can wait:

| State | What still works | Can it wait? |
|---|---|---|
| Before closing | everything | Yes, as long as you like. |
| Closed, no new cell started | the other pool | Nothing is lost by waiting, but this pool gives no service. Way A opens it again. |
| Database work not finished, or a new cell started | the other pool | Nothing is lost by waiting: the checked backup is there. Never start a cell by hand here. Way B opens the pool again. After a `reset_empty` whose database work is finished (`PHASE=db_done`) there is no way by hand: wait for GitHub. |
| Reopening had begun | the pool, if one of its cells is active | Yes. There is no way back to the old cells, because the new ones may have taken runs that the backup does not have. Wait for GitHub, then start the same action with the same tag. |

Rules for all steps:

- Way B (`restore`) needs the word of whoever coordinates the move. So does everything after a `STOP` that you can't explain. "The coordinator" in the steps is this person.
- If the last message of the move says "do nothing by hand and tell the coordinator" (`database_volume`, `database_after_start`), do that, and don't begin with these steps.
- These steps are for a move that no longer runs. Step 1 checks that and holds the lock, so no move or deploy runs next to them.
- You need a login on the server as the deploy user. Way B also needs a checkout of the commit that the last attempt of the move ran from (its workflow run names it), on a computer with bash 4 or newer that can log in there.
- Type `bash` first. Use the same window for all steps on the server, and another one for all steps on your computer. Keep both open to the end.
- Fill in what stands in `<…>`, paste one block, and read its last line. `OK` means: go on. **`STOP` means: do not go on,** and do what it says instead.
- The text above a block and the lines with `#` in it say what it changes.
- From step 4 on, always finish with steps 15 and 16, also after a `STOP`.
- A window was closed by mistake? Begin again at step 1. If the pool is open already, do steps 1 and 15.
- Steps 4 and 15 restart the gateway. Both pools are interrupted for some seconds each time. Between them the gateway refuses the usual admin token, so other callers of the admin API get an error until step 15 is done.
- **There is no way by hand for a pool that stopped while reopening, also when none of its cells is active.** Don't start or register a cell, don't change the move file, and don't restore. Wait for GitHub.
- Never put an older copy of the move file back. The steps trust what it says.

**Is it still running?** A lost connection does not always end the move. It can go on for up to 198 minutes, and it opens the pool again by itself where it can. If this says `STOP`, wait and paste it again. Do not end the script.

```sh
# step 1, on the server
POOL=<pool>   # desktop or saas
cd /opt/tamma-brain/deploy
S=/opt/tamma-brain/upgrade-state
M="$S/move-$POOL.env"
H=TAMMA_BRAIN_ADMIN_TOKEN_SHA256
WAY=
umask 077
unset TAMMA_ELSA_DESKTOP_IMAGE TAMMA_ELSA_SAAS_IMAGE TAMMA_ELSA_SERVER_IMAGE
DC=(docker compose -f docker-compose.cells.yml --profile shared-stores)
if grep -q '^CLOUDFLARE_TUNNEL_TOKEN=.' .env; then DC+=(--profile tunnel); fi
if grep -q '^FLOWS_DESKTOP_RELAY_HOST=.' .env; then DC+=(--profile flows-desktop); fi
if grep -q '^FLOWS_SAAS_RELAY_HOST=.' .env; then DC+=(--profile flows-saas); fi
# These two only change something when a later step uses them.
put() {   # file, name, value: writes this one line, keeps all others
  { grep -v "^$2=" "$1"; printf '%s=%s\n' "$2" "$3"; } > "$1.by-hand" || return 1
  [ "$(grep -vc "^$2=" "$1")" = "$(grep -vc "^$2=" "$1.by-hand")" ] && mv "$1.by-hand" "$1"
}
restart_gateway() {   # with the settings of .env, on the image that is there
  "${DC[@]}" up --pull never -d --no-deps --wait --wait-timeout 60 gateway </dev/null || return 1
  for i in {1..30}; do
    if curl -fsS --max-time 2 http://127.0.0.1:8080/readyz 2>/dev/null | grep -q '"status":"ready"'; then return 0; fi
    sleep 2
  done
  return 1
}
# Takes the lock, so that no deploy, backup or move starts while this window is open.
exec 9>>"$S/deploy.lock"
if [ ! -w .env ] || [ ! -f docker-compose.cells.yml ]; then echo "STOP: this is not the deploy user, or not the server; log in there as the deploy user and paste this step again"
elif pgrep -f 'upgrade-cell-pool[.]sh' >/dev/null; then echo "STOP: the move still runs; wait and paste this step again"
elif ! flock -n 9; then echo "STOP: a deploy, a backup or a part of the move still runs; wait and paste this step again"
else echo "OK: nothing runs, and this window holds the lock"; fi
```

**Which state is it?** This only reads.

```sh
# step 2, on the server
if [ ! -f "$M" ]; then echo "STOP: there is no unfinished move of $POOL; if you came from a later step, do step 15, else close the window"
elif [ ! -r "$M" ] || grep -Evq "^[A-Z0-9_]+=(''|([A-Za-z0-9_./:@=+,%~-]|\\\\.)+)$" "$M" \
  || [ "$(grep -Ec '^(MOVE_ID|MOVE_ACTION|OLD_IMAGE|OLD_IMAGE_ID|PHASE|DB_STATE|CELLS_STARTED|STUDIO_STOPPED)=' "$M")" != 8 ]; then
  echo "STOP: the move file can't be read; leave it as it is, close the window and tell the coordinator"
else
  WAY= DB_VOLUME=
  . "$M"
  case "$PHASE/$DB_STATE/$CELLS_STARTED/$MOVE_ACTION" in
    //no/*) FOUND=A ;;
    /restore/* | /reset_empty/* | //yes/* | db_done//*/restore) FOUND=B ;;
    reopening/* | fix_forward/*) FOUND=forward ;;
    *) FOUND= ;;
  esac
  if [ "$FOUND" = forward ]; then echo "STOP: reopening had begun, there is only the way forward; close the window and wait for GitHub"
  elif [ -z "$FOUND" ]; then echo "STOP: this is not a state these steps are for; close the window, wait for GitHub and tell the coordinator"
  elif [[ ! "$DB_VOLUME" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*/[0-9]+$ ]]; then
    echo "STOP: the move file does not say which volume the database is on; close the window and tell the coordinator"
  elif [ "$FOUND" = B ] && [ ! -f "$BACKUP_FILE" ]; then
    echo "STOP: the move file names no backup that is there; close the window and tell the coordinator"
  elif [ "$FOUND" = A ] && ! grep -qF '[compose_file]' apply-pool-pins.sh; then
    echo "STOP: the scripts on this server are older than these steps; close the window, wait for GitHub and tell the coordinator"
  elif [ "$FOUND" = A ]; then WAY=A; echo "OK: way A, no new cell was started"
  else WAY=B; echo "OK: way B, the move id is $MOVE_ID"; fi
fi
```

- `way A`: steps 3 to 11, then 15 and 16. If the pool still works, it was never closed or is open again: leave it alone and close the window.
- `way B`: steps 3 and 4, steps 12 to 14, then 15 and 16.
- `there is only the way forward`: see the last row of the table above. Close the window.
- Any other `STOP`: close the window, leave everything as it is, and tell the coordinator.
- A `STOP` in way A from step 6 on leaves the pool closed. Once GitHub works again and the database is the right one, `start_again` for this pool opens it on its old image.

**A token for the emergency.** No one needs to know the usual admin token. This makes a new one that works until step 15. It stays in the window that made it: do not print it, and do not copy it anywhere. Only its check sum is shown, and that is no secret.

Way A: do this on the server, and the gateway address is `http://127.0.0.1:8080`. Way B: do this on your computer, and it is the public address of the gateway, with `https://`.

```sh
# step 3, way A: on the server; way B: on your computer
POOL=<pool>
A=<gateway address>/v1/admin/cells
ADMIN_TOKEN="$(openssl rand -hex 32)"
SUM="$(printf %s "$ADMIN_TOKEN" | openssl dgst -sha256 | sed 's/.* //')"
api() { printf 'header = "Authorization: Bearer %s"\n' "$ADMIN_TOKEN" | curl -fsS --max-time 15 -K - "$@"; }
cells() { api "$A" | python3 -c 'import json,sys; print(" ".join(sorted(c["cell_id"] + "=" + c["status"] for c in json.load(sys.stdin)["cells"])))'; }
if [ "${#ADMIN_TOKEN}" = 64 ] && [ "${#SUM}" = 64 ]; then echo "OK: the check sum is $SUM"
else echo "STOP: could not make a token; paste this step again"; fi
```

**Let the gateway accept it.** The old line of `.env` is kept aside, and the gateway starts again from the image it runs on. The closed cells stay closed.

```sh
# step 4, on the server
NEW_SUM=<check sum>
GW="$("${DC[@]}" ps -q gateway)"
IMAGE="$(sed -n 's/^TAMMA_BRAIN_IMAGE=//p' .env)"
if [ -z "$WAY" ]; then echo "STOP: step 2 did not name a way; do nothing here and close the window"
elif ! grep -q '^TAMMA_BRAIN_REDIS_URL=redis' .env; then echo "STOP: without Redis the gateway would forget that the pool is closed; nothing was changed, close the window and tell the coordinator"
elif [ -z "$GW" ] || [ "$(docker inspect --format '{{.Image}}' "$GW")" != "$(docker image inspect --format '{{.Id}}' "$IMAGE")" ]; then
  echo "STOP: the gateway does not run, or .env names another image than it runs on; nothing was changed, close the window and tell the coordinator"
else
  # Keeps the old line aside, writes the new one into .env, and starts the gateway again.
  if [ ! -s "$S/admin-hash.before" ]; then grep "^$H=" .env > "$S/admin-hash.before"; fi
  if [ -s "$S/admin-hash.before" ] && put .env "$H" "$NEW_SUM" && restart_gateway; then echo "OK: the gateway is ready"
  else echo "STOP: the gateway did not start again; do step 15 now"; fi
fi
```

##### Way A: no new cell was started

**Close the pool.** This takes both cells offline in the gateway, so that nothing new reaches them. It shows every cell with its state. If it says that the pool is open, there is nothing to go back to: do steps 15 and 16.

```sh
# step 5, way A, on the server
C="$(cells)"; echo "$C"
if [[ " $C " == *" $POOL-cell-1=active $POOL-cell-2=active "* ]]; then echo "STOP: the pool is open, there is nothing to go back to; do steps 15 and 16"
else
  # Takes both cells offline in the gateway.
  for n in 1 2; do api -X POST "$A/offline" -H 'content-type: application/json' --data-binary "{\"cell_id\":\"$POOL-cell-$n\"}" >/dev/null; done
  C="$(cells)"; echo "$C"
  if [[ " $C " == *" $POOL-cell-1=offline $POOL-cell-2=offline "* ]]; then echo "OK: both cells are offline"
  else echo "STOP: could not take both cells offline; paste this step again. If it says so again, do steps 15 and 16, and tell the coordinator"; fi
fi
```

**Stop both cells,** and check that they are the old ones. If the container of a cell is gone, this says `STOP`: then only `start_again` opens the pool, and that needs GitHub.

```sh
# step 6, way A, on the server
# Stops both cells. Each gets up to a minute to end what it does.
"${DC[@]}" stop -t 60 "$POOL-cell-1" "$POOL-cell-2" </dev/null
FOUND="$(docker inspect --format '{{.State.Status}} {{.Image}}' $("${DC[@]}" ps -aq "$POOL-cell-1" "$POOL-cell-2"))"; echo "$FOUND"
if [ "$FOUND" = "exited $OLD_IMAGE_ID"$'\n'"exited $OLD_IMAGE_ID" ]; then echo "OK: both cells are stopped and have the old image"
else echo "STOP: not two stopped cells with the old image; do steps 15 and 16, and tell the coordinator"; fi
```

**Put the old settings back.** This also takes the backup out of the move file: once the old cells write again, it is out of date. And it notes that no stop is pending any more, because step 6 has confirmed it. The tag is only moved if the other pool does not use it for another image.

```sh
# step 7, way A, on the server
OTHER=saas; if [ "$POOL" = saas ]; then OTHER=desktop; fi
tag_is_free() {   # only reads: the other pool does not have the old tag for another image
  local ids used= named
  if [ "$(docker image inspect --format '{{.Id}}' "$OLD_IMAGE" 2>/dev/null)" = "$OLD_IMAGE_ID" ]; then return 0; fi
  ids="$("${DC[@]}" ps -aq "$OTHER-cell-1" "$OTHER-cell-2")" || return 1
  if [ -n "$ids" ]; then used="$(docker inspect --format '{{.Config.Image}} {{.Image}}' $ids)" || return 1; fi
  used="$(awk -v tag="$OLD_IMAGE" '$1 == tag { print $2 }' <<<"$used" | sort -u)"   # what the other pool's cells have under this tag
  if [ -n "$used" ] && [ "$used" != "$OLD_IMAGE_ID" ]; then return 1; fi
  named="$(sed -n "s/^TAMMA_ELSA_${OTHER^^}_IMAGE=//p" .env)"
  if [ -z "$named" ]; then named="$(sed -n 's/^TAMMA_ELSA_SERVER_IMAGE=//p' .env)"; fi
  if [ "$named" = "$OLD_IMAGE" ] && [ -z "$used" ] && docker image inspect "$OLD_IMAGE" >/dev/null 2>&1; then return 1; fi
}
old_settings() {
  # Lets the old tag name the old image again.
  if [ "$(docker image inspect --format '{{.Id}}' "$OLD_IMAGE")" != "$OLD_IMAGE_ID" ]; then docker tag "$OLD_IMAGE_ID" "$OLD_IMAGE" || return 1; fi
  # Writes the old image into .env, and the old resume setting into the pool's own file.
  put .env "TAMMA_ELSA_${POOL^^}_IMAGE" "$OLD_IMAGE" || return 1
  if [ -n "$OLD_RESUME" ]; then echo "TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=$OLD_RESUME" > "pool-$POOL.env" || return 1
  else rm -f "pool-$POOL.env"; fi
  # Takes the backup, the time of closing and the stop out of the move file. The backup itself stays where it is.
  if [ "$MOVE_ACTION" = restore ]; then put "$M" MOVE_ACTION upgrade || return 1; fi
  put "$M" BACKUP_FILE "''" && put "$M" BACKUP_SHA256 "''" && put "$M" CLOSED_AT "''" && put "$M" STOP_GIVEN "''"
}
if ! tag_is_free; then echo "STOP: the other pool uses the old tag for another image, or that can't be read; nothing was changed here. Do steps 15 and 16, and tell the coordinator"
elif old_settings; then echo "OK: the old settings are back"
else echo "STOP: could not write the old settings; paste this step again. If it says so again, do steps 15 and 16, and tell the coordinator"; fi
```

**Start the database, then the old cells.** The cells only start on the data the move began with: the volume and PostgreSQL's own number for the data on it have to be those of the move file. If this says that they are not, do nothing more by hand on this pool. The database and the cells can take up to 4 minutes each.

```sh
# step 8, way A, on the server
DB="elsa-$POOL-db"
volume_fits() {   # only reads: the Compose file names the volume of the move file, it is there, and the database has its data on it alone
  [ "$("${DC[@]}" config --format json | python3 -c 'import json,sys; c=json.load(sys.stdin); print(*[c["volumes"][v["source"]]["name"] for v in c["services"][sys.argv[1]]["volumes"] if v["type"] == "volume" and v["target"] == "/var/lib/postgresql/data"])' "$DB")" = "${DB_VOLUME%/*}" ] \
    && bash ./apply-pool-pins.sh --check-volume docker-compose.cells.yml .env "$POOL-cell-1=$POOL $POOL-cell-2=$POOL" </dev/null
}
data_fits() {   # only reads: PostgreSQL's own number for its data
  [ "$("${DC[@]}" exec -T "$DB" sh -c 'psql -X -U "$POSTGRES_USER" -d postgres -tAc "SELECT system_identifier FROM pg_control_system()"' </dev/null)" = "${DB_VOLUME##*/}" ]
}
if ! volume_fits; then echo "STOP: the database's volume is not the one of the move file, or that can't be read; nothing was started. Do steps 15 and 16, and tell the coordinator"
# Starts the database if it does not run. One that is there is not replaced.
elif ! "${DC[@]}" up --pull never -d --no-recreate --wait --wait-timeout 240 "$DB" </dev/null; then
  echo "STOP: the database did not start healthy; paste this step again. If it says so again, do steps 15 and 16, and tell the coordinator"
elif ! data_fits; then echo "STOP: the database has other data than the move began with, or can't be asked; no cell was started. Do steps 15 and 16, and tell the coordinator"
# Starts both old cells on this database.
elif "${DC[@]}" up --pull never -d --no-recreate --wait --wait-timeout 240 "$POOL-cell-1" "$POOL-cell-2" </dev/null; then echo "OK: both cells are healthy"
else echo "STOP: the old cells did not start healthy; the pool stays closed. Do steps 15 and 16, and tell the coordinator"; fi
```

**Do both have the same flow list?** It waits up to a minute for that.

```sh
# step 9, way A, on the server
flows() { "${DC[@]}" exec -T "$1" curl --http2-prior-knowledge -sS --max-time 5 http://localhost:8080/internal/brain/v1/health </dev/null \
  | python3 -c 'import json,sys; h=json.load(sys.stdin); print(h["ready"], h["flows"]["channel"], h["flows"]["seq"])' 2>/dev/null; }
SAME=
for i in {1..30}; do
  L1="$(flows "$POOL-cell-1")"; L2="$(flows "$POOL-cell-2")"
  if [ "$L1" = "$L2" ] && [[ "$L1" =~ ^True\ "$FLOW_CHANNEL"\ [0-9]+$ ]] && [ "${L1##* }" -ge "$FLOW_SEQ" ]; then SAME=yes; break; fi
  sleep 2
done
echo "$L1 / $L2"
if [ "$SAME" = yes ]; then echo "OK: both cells are ready with the same list"
else echo "STOP: a cell is not ready, or does not have the flow list it needs; the pool stays closed. Do steps 15 and 16, and tell the coordinator"; fi
```

**Open the pool.** This registers both cells in the gateway as they were before the move. First it looks whether the saved registrations are exactly these two.

```sh
# step 10, way A, on the server
if ! python3 -c 'import json,sys; p=sys.argv[2]; assert sorted(c["cell_id"] for c in json.load(open(sys.argv[1]))) == [p + "-cell-1", p + "-cell-2"]' "$S/cells-$POOL.json" "$POOL" 2>/dev/null; then
  echo "STOP: the saved registrations are not both cells of the pool, each once; nothing was registered. Do steps 15 and 16, and tell the coordinator"
else
  # Registers both cells: from here the pool takes work again.
  python3 -c 'import json,sys; [print(json.dumps(c)) for c in json.load(open(sys.argv[1]))]' "$S/cells-$POOL.json" \
    | while IFS= read -r c; do api -X POST "$A/register" -H 'content-type: application/json' --data-binary "$c" >/dev/null; done
  C="$(cells)"; echo "$C"
  if [[ " $C " == *" $POOL-cell-1=active $POOL-cell-2=active "* ]]; then echo "OK: the pool is open on its old cells"
  else echo "STOP: not both cells are active; paste this step again. If it says so again, do steps 15 and 16, and tell the coordinator"; fi
fi
```

**End the move.** This starts the Studio again if the move had stopped it, and puts the move file aside.

```sh
# step 11, way A, on the server
# Starts what the move had stopped of the Studio, then gives the move file another name.
if [ -n "$STUDIO_STOPPED" ]; then "${DC[@]}" --profile studio --profile studio-tunnel start ${STUDIO_STOPPED//,/ } </dev/null || echo "the Studio did not start; go on"; fi
if mv "$M" "$S/by-hand-$POOL.ended"; then echo "OK: the move has ended"; else echo "STOP: the move file is still there; paste this step again. If it says so again, do steps 15 and 16, and tell the coordinator"; fi
```

Go on with step 15.

##### Way B: the database changed, or a new cell was started

`restore` loads the checked backup and starts the old cells on it. This is the same script the workflow runs, with the same checks.

**Is the pool surely still closed?** If a cell was open, the new cells may have taken runs, and `restore` would lose them.

```sh
# step 12, way B, on your computer, in the folder of the checkout
C="$(cells)"; echo "$C"
if ! bash -c '[ "${BASH_VERSINFO[0]}" -ge 4 ]' || [ ! -f deploy/hetzner/invoke-pool-move.sh ]; then echo "STOP: this needs bash 4 or newer, and the folder of the checkout; change to them and paste this step again"
elif ! grep -q STOP_GIVEN deploy/hetzner/upgrade-cell-pool.sh; then echo "STOP: this checkout is older than the move; take the commit of its last attempt and paste this step again"
elif [[ " $C " == *" $POOL-cell-1=offline $POOL-cell-2=offline "* ]]; then echo "OK: both cells are offline"
else echo "STOP: the cells are not both offline; don't restore. Do steps 15 and 16, and tell the coordinator"; fi
```

After a `STOP` about the cells: leave the pool as it is.

**Free the lock,** because `restore` takes it itself.

```sh
# step 13, way B, on the server
# Gives the lock back.
exec 9>&-
echo "OK: the lock is free"
```

**Restore.** This stops the cells, loads the backup in place of the pool's database, starts the old cells and opens the pool. The key file and the known-hosts file need their full paths, and `ssh` must not have to ask for a password. This can take many minutes, at the very most 198: keep the computer awake. `(database_volume)` in the output means: do nothing more by hand on this pool. `(unclean_stop)` in the output means that a new cell did not stop cleanly: read its log first, then ask whether to repeat the step with `1` in place of `0`.

```sh
# step 14, way B, on your computer, in the folder of the checkout
KEYS="$(mktemp -d)"
# Names the two files as the script expects them; they stay where they are.
ln -s <key file> "$KEYS/id"
ln -s <known hosts file> "$KEYS/known_hosts"
# Starts the restore on the server.
if ADMIN_TOKEN="$ADMIN_TOKEN" RUN_ATTEMPT=1 RESTORE_MOVE_ID=<move id> bash deploy/hetzner/invoke-pool-move.sh \
  "by-hand-$(date +%s)" restore "$POOL" '' 0 <user and server> <port> "$KEYS" </dev/null
then echo "OK: the pool is open on its old cells"; else echo "STOP: restore did not finish; read the lines above and the text before this step. Then do steps 15 and 16, and tell the coordinator"; fi
```

##### Both ways: the usual admin token again

**Put the old line back.** This writes the kept line into `.env` and starts the gateway again. If this says that something still runs, wait and paste it again.

```sh
# step 15, on the server
# Takes the lock, writes the old line into .env, and starts the gateway again.
exec 9>>"$S/deploy.lock"
OLD_SUM="$(sed -n "s/^$H=//p" "$S/admin-hash.before")"
if ! flock -n 9; then echo "STOP: a deploy, a backup or a move still runs; wait and paste this step again"
elif [[ "$OLD_SUM" =~ ^[0-9A-Fa-f]{64}$ ]] && put .env "$H" "$OLD_SUM" && restart_gateway; then
  rm -f "$S/admin-hash.before"; echo "OK: the gateway accepts the usual token again"
else echo "STOP: the old line is not back; paste this step again. If it says so again, leave the window open and tell the coordinator"; fi
```

**The emergency token must be refused now.**

```sh
# step 16, in the window of step 3
CODE="$(api -o /dev/null -w '%{http_code}' "$A" 2>/dev/null)"
if [ "$CODE" = 401 ]; then unset ADMIN_TOKEN; echo "OK: the emergency token is worthless"
else echo "STOP: got $CODE instead of 401; do step 15 again, then this one"; fi
```

Close both windows. That also frees the lock. A normal deploy writes the usual line of `.env`, too, so nothing on GitHub has to be changed.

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
TAMMA_ELSA_SERVER_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-65fa001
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
mkdir -p build-info   # image digests for /version
docker compose -f docker-compose.cells.yml --profile shared-stores --profile tunnel up -d
docker compose -f docker-compose.cells.yml ps
```

Verify locally and through Cloudflare:

```sh
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS https://brain.tamma.dev/readyz
# Expected: {"redis_ok":true,"status":"ready"}
curl -fsS https://brain.tamma.dev/version
```

### Step 5 — Updates & backups

* **Zero-fuss upgrades** (by hand; the deploy workflow writes `.env` itself). First set `TAMMA_BRAIN_IMAGE` in `.env` to the version you want, and check the cell images: `TAMMA_ELSA_DESKTOP_IMAGE` and `TAMMA_ELSA_SAAS_IMAGE` (or `TAMMA_ELSA_SERVER_IMAGE` for both), never `:main` or `:latest`. For a pool on an image after `sha-65fa001`, also set its `FLOWS_*` values (listed at the top of the Compose file) and add `--profile flows-desktop` or `--profile flows-saas` to both commands.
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

## 5. Log retention (30 days)

Privacy commitment: *service logs (which may contain your IP address) are kept for 30 days.* On the Hetzner side, log records are deleted about 30 days after they are written (the exact bound for each store is in the table). The same rules apply to the Compose host and to the K3s nodes.

**Client IP addresses.** The gateway does not log them. Its HTTP trace span holds only the method, path and request id (no query, headers or body). It does not read `X-Forwarded-For`, `CF-Connecting-IP` or the peer address. Behind Cloudflare and the Tunnel or LB, the peer address is a proxy anyway. Cells only see the gateway. So the IP address in the policy refers to what node services (for example `sshd` login records) and Cloudflare record.

**User-linked ids.** The gateway's audit events (`target: audit`) carry tenant, seat and run ids. They go to stdout with the other container logs, so they follow the container log rules below.

| What | Where | Bound | How it is enforced |
|---|---|---|---|
| Container stdout/stderr: gateway (incl. audit events), cells, Postgres, Redis, cloudflared | Compose: `/var/lib/docker/containers/*/*-json.log*`; K3s: `/var/log/pods/**` | ≤ 30 days (+ up to 1 day, the timer interval) | Size: Docker `json-file` 10 MB × 3 (`x-logging` in the compose file, and the Docker daemon default in `/etc/docker/daemon.json`); kubelet `container-log-max-size=10Mi`, `container-log-max-files=3` (k3s config). Time: the daily `tamma-log-retention` timer reads each file's **first** (oldest) line. A rotated file whose first line is older than 30 days is deleted; an active file whose first line is older than 30 days is emptied. |
| Node system journal (sshd, k3s, kernel, …) | `/var/log/journal` | ≤ 30 days (+ up to 1 day) | `/etc/systemd/journald.conf.d/50-tamma-retention.conf`: `Storage=persistent`, `MaxRetentionSec=30day`, `MaxFileSec=1day`, `SystemMaxUse=1G`, `RuntimeMaxUse=256M`. The timer also runs `journalctl --vacuum-time=30d`. |
| Classic syslog files from before the install (`syslog*`, `auth.log*`, `kern.log*`, `mail.*`, …) | `/var/log` | deleted 30 days after their last write | rsyslog is masked, so the journal is the only node log store, and logrotate no longer rotates these files. Existing files are **not** wiped. On every deploy and daily, `find /var/log -maxdepth 1 … -mtime +30 -delete` removes those last written more than 30 days ago (`-mtime` counts whole days, so this alone removes a file at 31 days). The daily timer's general rule for `/var/log` (below) removes them at exactly 30 days. In a file that is kept, the timer drops the lines older than 30 days by their RFC 3339 timestamp (Ubuntu 24.04's rsyslog format), keeping owner, mode and mtime. Recent `auth.log` lines stay for security forensics. A file in the traditional `Mon DD hh:mm:ss` format is left to the mtime rule. Its first lines can be up to one rotation (a week) older than its last write, which can happen once, after the install. |
| Login records with source IPs | `/var/log/wtmp`, `btmp`, `lastlog` | ≤ 30 days | logrotate `daily` + `rotate 29` for `wtmp`/`btmp`. `lastlog` holds each account's last login (time, terminal, source address). The timer clears only the entries older than 30 days (`lastlog -b 30`, then `lastlog -C -u <user>`); recent ones stay. |
| Any file under `/var/log` (for example `cloud-init-output.log`, rotated `*.1`/`*.gz`) | `/var/log` | deleted 30 days after its last write | The timer deletes every file under `/var/log` (except `pods/`, `journal/` and the login databases above) not written for 30 days. Files that are still written and rotated by their package (`dpkg.log`, `apt/history.log`, monthly) can hold entries up to about two months old. They hold no IPs or user ids. |
| k3s embedded containerd log | `/var/lib/rancher/k3s/agent/containerd/containerd.log` | ≤ 30 days | Emptied by the timer once its first line is older than 30 days (k3s never rotates it). It holds no IPs or user ids. |
| Redis on-disk history | AOF on the Redis volume | ≤ ~1 day after a key expires or is deleted | The AOF keeps every write until it is rewritten, and Redis only rewrites on size growth. A daily `BGREWRITEAOF` (K3s: `aof-compactor` sidecar; Compose: `redis-aof-compactor` service) drops expired and deleted keys from disk. `redis-cli` exits 0 on an error reply, so the loop checks the reply text and retries after an hour on failure. RDB snapshots hold only live keys. |

All host pieces live in [`deploy/hetzner/log-retention/`](../deploy/hetzner/log-retention): `tamma-log-retention.sh` (the daily job), its systemd service and timer, the journald drop-in, the `wtmp`/`btmp` logrotate files, `docker-log-defaults.sh` (Compose host only) and `install.sh`. `install.sh` is idempotent and safe to run on every deploy. It rewrites a file only when its content changed, and it restarts journald only when the journald drop-in changed. It does not fail when rsyslog or Docker is absent or rsyslog is already off. It never restarts Docker or k3s. `/etc/logrotate.d/wtmp`, `btmp` and `rsyslog` are conffiles of Ubuntu packages. `install.sh` moves the package copies aside with `dpkg-divert` (to `*.disabled`, a name logrotate skips) instead of editing them. That way package upgrades, including unattended upgrades, never stop at a conffile prompt. A second `zz-` logrotate file is not an option: logrotate fails on a duplicate entry for the same log.

The pieces are installed:

* **Compose host:** by the *Deploy Hetzner Docker Compose* workflow on **every** deploy. This needs SSH as root or a deploy user with passwordless `sudo`. Without either, the workflow prints a warning and continues without log retention. In that case install it once by hand as root (below). The first deploy with this change recreates **every** container once, because their `logging` options changed. Docker applies log options only when it creates a container. The Docker daemon default in `/etc/docker/daemon.json` is written but takes effect at Docker's next restart (for example a reboot). The installer does not restart Docker, because that would restart every container. It keeps the file's other keys but **overrides** an existing `max-size`/`max-file`. It leaves a non-`json-file` log driver alone. It writes nothing if the `docker` unit already passes `--log-driver`/`--log-opt`, or if `dockerd --validate` rejects the new file, so Docker can still start at the next reboot.
* **New K3s nodes:** by cloud-init. OpenTofu bundles the directory (without comment lines and without the Docker-only script) into one gzipped installer (`tofu output -raw log_retention_install_script`). Cloud-init also sets the kubelet log-size flags.

**Why the active file is emptied, not trimmed.** Kubelet and Docker rotate by size only. On a quiet container, the active file can hold lines older than 30 days. containerd (CRI), Docker `json-file` and k3s open their log files with `O_APPEND`, so `truncate -s 0` is safe: the next write lands at offset 0. Rewriting the file to keep only recent lines would race with those writes. The cost is that a quiet container can lose up to 30 days of recent lines at once. A rotated file whose first line is old goes for the same reason, even if its last lines are recent. Both err toward deleting logs, never toward keeping them. `kubectl logs` and `docker logs` keep working. The age comes from each format's own timestamp: the `"time"` field (the last key) for Docker `json-file`, the leading timestamp for CRI and `containerd.log`. Dates inside a log message are ignored, and lines up to 1 MiB are read whole. If a first line has no readable timestamp, the file's mtime is used.

**Why the journal bound is 30 days plus up to 1 day.** journald deletes whole files, once a file's newest entry passes `MaxRetentionSec`. The default `MaxFileSec=1month` would let a single file span a month, which allows about 60 days. `MaxFileSec=1day` starts a new file daily, so the oldest entry is at most about 31 days old.

**Cloud-init size.** The control plane's `user_data` carries the add-ons manifest, which nests every autoscaled pool's node cloud-init. Hetzner rejects `user_data` over 32 KiB. Measured with `terraform.tfvars.example` and dummy secrets, it is about 25,200 bytes with the three default pools (about 25,300–25,800 with four, 26,100–26,500 with six, 27,600 with ten, and over the limit at twenty). The gzipped add-ons manifest is most of it. The size does not track the pool count closely, because the manifest is base64 that is then gzipped. A `precondition` on `hcloud_server.control_plane` fails `tofu plan` if the control-plane or any pool's cloud-init exceeds 32,768 bytes. If that happens, the long-term fix is a privileged DaemonSet that installs the node pieces, instead of cloud-init.

### Applying it to a Compose host by hand

Copy `deploy/hetzner/log-retention/` to the host and run `sudo bash install.sh` (as root). Then run `docker compose … up -d` so containers pick up the new `logging` options. Don't give the deploy user a `sudoers` rule for this script: it lives in a directory that user can write.

### Applying it to existing K3s nodes

Cloud-init runs only when a node is created. Tofu ignores `user_data` changes on existing servers, so existing nodes must be updated by hand. You also need to update the Cluster Autoscaler's node template, which lives in the control plane's add-ons manifest. This works with a kubeconfig and without SSH. The add-ons manifest holds the Hetzner API token, so keep the files in a private temp directory:

```sh
#!/bin/bash
# Save as apply-log-retention.sh and run it with bash from deploy/hetzner/tofu.
set -euo pipefail
umask 077
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
tofu output -raw log_retention_install_script > "$T/install"
tofu output -raw cluster_addons_manifest > "$T/addons.yaml"   # contains the hcloud token
CP=$(kubectl get nodes -l node-role.kubernetes.io/control-plane -o name | head -n1)
NODES=$(kubectl get nodes -l '!node-role.kubernetes.io/control-plane' -o name)
dbg() { kubectl debug "$1" --profile=sysadmin --image=busybox:1.36 -i -- "${@:2}"; }
# retry SECONDS CMD...: run CMD every 5 s until it succeeds; fail after SECONDS.
retry() {
  local end=$((SECONDS + $1)); shift
  until "$@"; do
    [ "$SECONDS" -lt "$end" ] || { echo "timed out: $*" >&2; return 1; }
    sleep 5
  done
}
# The running kubelet has the new flags (containerLogMaxFiles defaults to 5).
kubelet_restarted() {
  kubectl get --raw "/api/v1/nodes/${1#node/}/proxy/configz" 2>/dev/null \
    | grep -q '"containerLogMaxFiles":3'
}
api_ready() { kubectl get --raw /readyz >/dev/null 2>&1; }

# 1. Install the journald drop-in, logrotate files and the daily timer on every
#    node. This does not restart k3s.
for n in $NODES $CP; do
  dbg "$n" chroot /host bash -s < "$T/install"
done

# 2. Kubelet log-size flags: add them to the k3s config and restart k3s.
#    Running containers keep running (k3s uses KillMode=process). Agents
#    first; the control plane last. Each restart is confirmed through the
#    kubelet's live config before moving on.
cat > "$T/kubelet-flags" <<'EOF2'
set -euo pipefail
f=/etc/rancher/k3s/config.yaml
grep -q container-log-max-size "$f" || sed -i '/^  - cloud-provider=external$/a\  - container-log-max-size=10Mi\n  - container-log-max-files=3' "$f"
grep -q container-log-max-size "$f"
if systemctl is-active -q k3s; then systemctl restart --no-block k3s; else systemctl restart --no-block k3s-agent; fi
EOF2
for n in $NODES; do
  dbg "$n" chroot /host bash -s < "$T/kubelet-flags"
  retry 300 kubelet_restarted "$n"
  kubectl wait --for=condition=Ready "$n" --timeout=5m
done
dbg "$CP" chroot /host bash -s < "$T/kubelet-flags" || true   # the API server restarts
sleep 10
retry 300 api_ready
retry 300 kubelet_restarted "$CP"
kubectl wait --for=condition=Ready "$CP" --timeout=5m

# 3. New autoscaled nodes: refresh the add-ons manifest on the control plane.
#    k3s re-applies it. Wait until the autoscaler Secret holds the new node
#    cloud-init, then restart the autoscaler so it reads it.
dbg "$CP" sh -c 'umask 077; cat > /host/var/lib/rancher/k3s/server/manifests/tamma-cluster-addons.yaml' \
  < "$T/addons.yaml"
want=$(sed -n 's/^  cluster-config: "\(.*\)"$/\1/p' "$T/addons.yaml" | tr -d '\n' | sha256sum)
secret_updated() {
  [ "$(kubectl -n kube-system get secret cluster-autoscaler-hcloud \
    -o jsonpath='{.data.cluster-config}' | base64 -d | sha256sum)" = "$want" ]
}
retry 300 secret_updated
kubectl -n kube-system rollout restart deploy -l app.kubernetes.io/instance=cluster-autoscaler

# 4. Clean up the debug pods, then roll out the Redis aof-compactor sidecar.
#    Adding the sidecar restarts the Redis pod once; the gateway fails closed
#    while Redis is down.
kubectl get pods -o name | grep '^pod/node-debugger-' | xargs -r kubectl delete
kubectl apply -k ../k8s

# 5. Check every node: timer enabled, rsyslog masked, journald drop-in present,
#    kubelet flags live.
for n in $NODES $CP; do
  echo "== $n"
  dbg "$n" chroot /host sh -c \
    'systemctl is-enabled tamma-log-retention.timer; systemctl is-enabled rsyslog.service || true; test -f /etc/systemd/journald.conf.d/50-tamma-retention.conf && echo journald-ok; journalctl --disk-usage'
  kubectl get --raw "/api/v1/nodes/${n#node/}/proxy/configz" | grep -o '"containerLogMax[A-Za-z]*":[^,]*'
done
kubectl get pods -o name | grep '^pod/node-debugger-' | xargs -r kubectl delete
```

Expected for each node: `enabled`, `masked`, `journald-ok`, and `"containerLogMaxSize":"10Mi"`, `"containerLogMaxFiles":3`.

### Undoing it on a host

Run as root. Deleted or trimmed logs cannot be brought back. Remove Tamma's file before removing each diversion: `dpkg-divert --rename --remove` moves the package's copy back to its original name and refuses to overwrite a file that is still there.

```sh
systemctl disable --now tamma-log-retention.timer
rm -f /etc/systemd/system/tamma-log-retention.service /etc/systemd/system/tamma-log-retention.timer \
  /usr/local/sbin/tamma-log-retention /etc/systemd/journald.conf.d/50-tamma-retention.conf
rm -rf /usr/local/lib/tamma-log-retention
for f in wtmp btmp; do
  rm -f "/etc/logrotate.d/$f"
  dpkg-divert --local --rename --remove "/etc/logrotate.d/$f"
done
dpkg-divert --local --rename --remove /etc/logrotate.d/rsyslog
systemctl unmask rsyslog.service
systemctl enable --now rsyslog.service
systemctl daemon-reload
systemctl restart systemd-journald
```

On the Compose host, also remove `log-driver`/`log-opts` from `/etc/docker/daemon.json` if you don't want them; they apply at Docker's next restart.

### Outside this repository (not bounded here)

* **Elsa workflow data in the cell Postgres databases.** Workflow instances and execution or activity log records can carry tenant, seat and run ids. Their retention is set by the Elsa server configuration in `Tam-ma/tamma` (Elsa retention / cleanup), not by this deployment.
* **Device registrations, revocation tombstones and tenant→cell pins in Redis.** These are live service state, not logs, and have no TTL. A revocation tombstone must outlive the device key. Delete them with the account, not on a timer.
* **Backups.** Hetzner automated backups keep 7 rolling copies, which is within the bound. Any `pg_dump` or Redis `BGSAVE` copies sent to R2 or other off-box storage need a 30-day lifecycle rule on the bucket.
* **Cloudflare** (proxy, WAF, Tunnel) logs and the Hetzner Load Balancer (no customer-visible access logs) are covered by those providers' retention, not by this deployment.

---

## 6. Optional Reference: Multi-Node OpenTofu + K3s (`deploy/hetzner/`)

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
3. Create namespaces (`deploy/hetzner/k8s/namespace.yaml`), out-of-band Secrets (`redis-auth`, `gateway-secrets`, `postgres-desktop-auth`, `desktop-cell-secrets`, `postgres-saas-auth`, `saas-cell-secrets`), then apply:
   ```sh
   kubectl apply -k deploy/hetzner/k8s
   kubectl -n tamma-edge rollout status deploy/gateway
   ```
4. Point proxied Cloudflare `A`/`AAAA` records for `brain.tamma.dev` at the LB11 outputs with SSL/TLS mode **Full (strict)**.

---

## 7. Troubleshooting

| Symptom | Check |
|---|---|
| Gateway exits with `redis is unreachable (startup PING failed)` | Check `docker compose ps` and `REDIS_PASSWORD` / `TAMMA_BRAIN_REDIS_URL` in `.env` |
| `/readyz` returns `503` with `redis_ok: false` | Redis is restarting or at `maxmemory` (`noeviction` rejecting writes); check `redis-cli INFO memory` |
| `503 CELL.UNAVAILABLE` | Verify `desktop-cell-1` / `saas-cell-1` logs, matching `CELL_KEY_*`, and `TAMMA_BRAIN_CELLS_*` names |
| `403 CELL.POOL_MISMATCH` | Expected guard: a Desktop run cannot resume on a SaaS cell or vice versa |
| `brain.tamma.dev` returns 502 via Tunnel | Confirm `cloudflared` and `gateway` share the `edge` Docker network and Public Hostname points to `http://gateway:8080` |

## Build identity (`GET /version`)

`GET /version` (public, `no-store`) reports which build is serving:

| Field | Source |
| --- | --- |
| `service` | always `tamma-brain-server` |
| `version` | the gateway crate version |
| `commit` | `GIT_SHA` build arg, set by `release-image.yml` |
| `backend` | always `elsa_cells` |
| `brain_image`, `elsa_image` | image digests the deploy records in `/opt/tamma-brain/deploy/build-info/` after pulling, mounted read-only into the gateway. `elsa_image` is the Desktop pool's |

A value that is unset, oversized, or not an image digest (`<repo>@sha256:<64 hex>`) or a 7–40 hex commit is `null`. The digests appear after the first deploy that includes this change.
