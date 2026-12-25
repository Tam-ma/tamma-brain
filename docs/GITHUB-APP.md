# Tamma Desktop GitHub App

GitHub sends issue, comment, pull request and check events to the gateway. The
gateway keeps only identifiers, queues them per seat, and Tamma Desktop picks
them up with a long-poll. Desktop reads any content itself from GitHub with the
user's own sign-in. No repo needs a workflow file.

The app is **read-only** (metadata, issues, pull requests, checks, actions;
no contents). It is separate from the "Tamma" SaaS app.

Code: `crates/tamma-brain-server/src/github/` (routes, payload reduction, GitHub
calls), `crates/tamma-brain-core/src/github.rs` (store trait, in-memory store),
`crates/tamma-brain-redis/src/github.rs` (Redis store), wire types in
`crates/tamma-brain-protocol/src/github.rs`.

## Endpoints

| Method | Path | Auth | What it does |
|---|---|---|---|
| `POST` | `/v2/github/webhook` | GitHub HMAC | Verify, reduce to ids, queue for bound seats |
| `GET` | `/v2/github/install?port=` | seat + DPoP | Mint a `state`, send the user to GitHub's install page |
| `GET` | `/v2/github/callback` | `state` | Prove the user can access the installation; hand Desktop a one-time ticket |
| `POST` | `/v2/github/installations` | seat + DPoP | `{"ticket"}`: confirm the install; link it to the tenant |
| `GET` | `/v2/github/installations` | seat + DPoP | `{"installation_ids": [...]}` linked to the seat's tenant |
| `DELETE` | `/v2/github/installations` | seat + DPoP | Disconnect: delete what this seat connected ([Disconnect](#disconnect)) |
| `POST` | `/v2/github/bindings` | seat + DPoP | `{installation_id, repo_id}`: deliver this repo's events to this seat |
| `DELETE` | `/v2/github/bindings?installation_id=&repo_id=` | seat + DPoP | Stop them |
| `GET` | `/v2/events?cursor=&wait=&limit=` | seat + DPoP | Acknowledge up to `cursor`, then return queued events |

Like every seat endpoint, the seat endpoints need a paid seat with Tamma AI.
Free seats are registered with Lite, which does not serve these paths.

Each endpoint answers `503` while the secrets it needs are missing (see
[Secrets](#secrets)). The queue works without them.

### Webhook

1. Check that the secret is set (`503`), that `X-Hub-Signature-256` has the
   form `sha256=<64 hex>` (`401`) and that `X-GitHub-Delivery` is valid
   (`400`), before reading the body.
2. Read the body (25 MB at most; 256 KB for `ping` and events the app does
   not handle) and check its HMAC-SHA256 in constant time, before any
   parsing. Wrong: `401`. Then `ping` answers `200`; events the app does not
   handle answer `202` and are dropped.
3. Reduce the payload in memory to the fields of `GitHubEvent` (below), then
   drop it. Unreadable: `400`, with a fixed message.
4. Reject a delivery id seen in the last 7 days: `409`. If queueing then fails,
   the id is forgotten so a redelivery works (`503`).
5. Queue the event for every seat bound to `(installation, repo)`.
   `installation` and `installation_repositories` events go to every seat
   bound to any repo of the installation and to the seat that linked it.
6. Clean up: `installation` `deleted` removes the installation's tenant links
   and every repo binding; `installation_repositories` `removed` removes the
   removed repos from every link and their bindings. The affected seats get the event first.

Body limit: 25 MB (GitHub's maximum). Timeout: 30 s.

### Install, callback and confirmation

1. Desktop calls `GET /v2/github/install?port=<loopback port>` with its seat
   bearer, DPoP proof and `Accept: application/json`. The answer is
   `{"install_url": "https://github.com/apps/<slug>/installations/new?state=…", "expires_at_ms": …}`.
   Without that header the gateway answers `302` to the same URL. Desktop opens
   `install_url` in the user's browser.
   The `state` is 32 random bytes, single-use, valid 10 minutes, stored only as
   its SHA-256 and bound to the seat and the port.
2. The user installs the app. Because "Request user authorization (OAuth)
   during installation" is on, GitHub redirects to
   `/v2/github/callback?code=…&installation_id=…&setup_action=install&state=…`.
3. The gateway consumes the `state`, exchanges `code` for a user token, and
   checks with that token that `installation_id` is in the user's
   `GET /user/installations`. It reads the ids of the installation's repos
   the user can access (`GET /user/installations/{id}/repositories`) and the
   user's numeric id. Then it **revokes the token**
   (`DELETE /applications/{client_id}/token`) whatever the outcome. The token
   is never stored. These steps run as their own task with a 15 s limit, so
   the revocation happens even if the browser goes away.
4. **The callback links nothing.** It stores the verified install as
   *pending* for 10 minutes behind a one-time ticket (10 characters,
   `XXXXX-XXXXX`) and hands the ticket back:
   * with a port: `302` to
     `http://127.0.0.1:<port>/github/linked?ticket=XXXXX-XXXXX`, Desktop's
     loopback listener;
   * without one: a page saying "Enter this code in Tamma Desktop".
5. Desktop confirms with `POST /v2/github/installations {"ticket": "…"}`
   (seat + DPoP). Only the seat that started the flow can confirm; anyone
   else gets `403` and spends the ticket. Then the gateway links
   `installation_id → tenant`, recording the seat, the GitHub user id and the
   repo ids, and answers `{"installation_id", "repo_ids"}`. Any seat of that
   tenant can then bind those repos.

Why the extra step: the browser callback is unauthenticated. If it linked
directly, someone could start a link from their own seat and get a victim to
finish it, attaching the victim's installation to their account. With the
ticket, the victim's browser sends it to the victim's own machine (or shows it
to the victim), never to the person who started the link. Desktop should
always pass `port`; the code page is a fallback, and its code must never be
given to anyone.

Pages have no scripts, no external resources, `Referrer-Policy: no-referrer`
and `Cache-Control: no-store` (also on the loopback redirect and on errors,
including a malformed query).

`setup_action=request` (an org member asked an owner to approve) shows
"Installation requested" and links nothing; the user connects again after the
owner approves.

`setup_action=update` ("Redirect on update": the user changed the
installation's repos on GitHub) arrives **without a `state`**. If no tenant
linked that installation, the gateway shows **Connect from Tamma Desktop**
without calling GitHub. Otherwise it re-verifies the user the same way
(token revoked) and, for a link that same GitHub user made, refreshes the
link's repo list and shows **Updated**. It never creates a link. The
`installation_repositories` webhook stays the source of truth for repos
leaving the installation. A callback with no `state` and any other
`setup_action` shows **Connect from Tamma Desktop**.

The `state`-less update redirect is unauthenticated, so it is limited to 2 a
second per gateway replica (burst 30) before it touches Redis or GitHub;
beyond that, `429`. A callback with a `state` is not limited there: the
`state` needs a signed-in seat, whose requests are rate-limited.

### Disconnect

`DELETE /v2/github/installations` deletes the installation links this seat made
(with their repo numbers and the GitHub user id), its bindings and its queued
events. Other seats of the account that bound a repo through such a link stop
getting its events; they can connect themselves. A link another seat made stays:
that person disconnects it. The app itself stays installed on GitHub until the user uninstalls it there.

The router records each disconnect in the erasure log
(`docs/LITE-CLOUDFLARE.md`, "Erasure log"), so a restore repeats it, and answers
`{"disconnected":true,"tenant_id":…,"seat_id":…,"logged":true}`. **Only
`"logged":true` means done.** On any other answer, Desktop says that GitHub is
not fully disconnected yet and sends it again later; it is idempotent.

All of the seat's computers share one connection: disconnecting on one
disconnects them all.

### Clean-up

The gateway checks on its own, so nothing depends on a notice arriving:

* **Hourly:** queued events older than 7 days go, also from queues nobody
  reads, and so do the numbers of repos nobody is bound to.
* **Daily:** a link nobody used for **30 days** goes (no Desktop made or renewed
  a binding through it). Desktop renews daily, so this is a disconnected, signed
  out or abandoned one; connecting again brings it back. For the rest the gateway
  asks GitHub: a link to an installation that no longer exists goes, and so do
  repo numbers no longer in it, and a link on the user's own account that has
  become an organization. If GitHub does not answer, or its answers do not
  agree, nothing is removed, nor when `GH_APP_ID` and `GH_APP_CLIENT_ID` are not
  the same app. Of a suspended installation the repos are not checked.

The daily part only counts until the environment variable `GH_LINK_CLEANUP` is
`remove` (default `report`). The **GitHub links check** workflow runs it now
(`tamma-brain-server github-links [--remove | --remove-gone]`) and prints counts
and ages. **Until it is `remove`, the 30-day limits on links below are not in
force**: do not publish them before.

### Bindings

`POST /v2/github/bindings {installation_id, repo_id}`:

* `403` if the seat's tenant has not linked that installation.
* `404` if the repo is not among the repos the linking GitHub user could
  access (recorded at link time, refreshed by "Redirect on update"). An
  outside collaborator on one repo of an org installation can link it, but
  can bind only the repos their account can see.
* The gateway signs an app JWT and asks GitHub for an installation token
  limited to that one repo with metadata read only. GitHub refuses (`422`) if
  the repo is not in the installation: the gateway answers `404`. Otherwise it
  revokes that token at once and binds the repo: `201`.
* A binding lapses after **30 days**. Desktop should re-post its bindings at
  start-up and once a day. An abandoned seat therefore stops receiving and
  storing events on its own.

### Event queue

`GET /v2/events?cursor=<c>&wait=<s>&limit=<n>` →
`{"events": [GitHubEvent…], "cursor": "<c'>", "gap": bool}`.

* Every event has a `seq` (a decimal string). `cursor` acknowledges every event
  with `seq <= cursor`; acknowledged events are deleted. Pass the returned
  `cursor` on the next call. No cursor (or `0`) means "from the start".
* If events are waiting (or a gap), the answer is immediate. Otherwise the
  call holds up to `wait` seconds (default 30, at most 55; `0` = plain poll).
  An event queued on the same replica wakes it at once; on another replica it
  is seen within 2 s.
* `limit`: 1–100, default 100.
* Each seat keeps at most **1,000** events for **7 days**. Older ones are
  dropped first and `gap: true` is returned until a cursor at or past the
  dropped events acknowledges it. On a gap, and at start-up, Desktop should
  reconcile from GitHub with the user's sign-in.

### `GitHubEvent`

Always: `seq`, `delivery_id`, `installation_id`, `event`, `received_at_ms`.
When the event carries them: `repo_id`, `action`, `number`, `on_pull_request`,
`parent_number`/`parent_repo_id`/`sub_number`/`sub_repo_id` (`sub_issues`),
`blocked_number`/`blocked_repo_id`/`blocking_number`/`blocking_repo_id`
(`issue_dependencies`), `comment_id`, `review_id`, `thread_node_id`,
`check_suite_id`, `check_run_id`, `workflow_run_id`, `workflow_id`, `status`,
`conclusion`, `head_sha`, `pull_numbers` (≤ 10), `assignee_id`, `merged`,
`repos_removed` (≤ 100), `sender_id`. JSON Schema:
`schemas/v1/github_event.json`.

Strings are checked against a strict shape (`action`/`status`/`conclusion`:
`[a-z_]{1,40}`; `head_sha`: 40 or 64 hex; `thread_node_id`:
`[A-Za-z0-9_=-]{1,128}`) and dropped if they do not match, so no free text can
pass through. GitHub sends no numeric id for a review thread, so
`pull_request_review_thread` carries the thread's GraphQL node id.

## What the gateway stores

All in Redis (in memory with a single replica and no `TAMMA_BRAIN_REDIS_URL`).
Identifiers only.

| Data | Kept |
|---|---|
| Webhook delivery ids (as SHA-256) | 7 days |
| Install `state` (as SHA-256) → seat, loopback port | 10 minutes, or until used |
| Pending install (ticket as SHA-256) → seat, installation id, GitHub user id, repo ids | 10 minutes, or until confirmed |
| Installation → tenant link: seat id, installer's numeric GitHub user id, times linked and last used, and the ids of the repos they can access (**not** when the installation is on their own personal account) | until they disconnect, the app is uninstalled or the seat is erased; at most about 30 days after its last use |
| Repo → seat bindings | 30 days from the last renewal, or until unbound, removed from the installation, uninstalled or the seat is erased |
| Queued events (ids only, as above) | until acknowledged; at most 7 days and 1,000 per seat |

The repo ids are the proof of what the person who connected can see. The gateway
keeps no GitHub sign-in to ask again, and without the list, someone with access to
one repo of an organization could ask for the events of all its others. On their
own personal account they can see every repo, so none are listed: colleagues of
the same Tamma account can then bind any repo in that installation, also one
added later.

Never stored, logged or forwarded: payload bodies, titles, issue and comment
text, label names, branch names, file paths, logins, user tokens and
installation tokens.

Account deletion (`POST /v1/seats/erase`) also deletes the seat's queue, its
bindings and any installation link it made, and so does the erasure-log
replay after a backup restore (`tamma-brain-server erase-seats`). A pending
`state` or install expires on its own within 10 minutes and can no longer be
confirmed, because the seat's devices are revoked.

### Logging

* The HTTP trace span records method, path and request id only (no query,
  headers or body), for every route.
* The webhook logs only the event name, action and the number of seats.
  Errors never carry the body: a parse error is replaced by a fixed message
  (serde's own message can quote payload text).
* GitHub call errors name the call and HTTP status only.
* `tests/github_logs.rs` captures every log line at every level while
  webhooks carrying a marker string go through each path (accepted, replayed,
  bad signature, unreadable, wrongly typed, unhandled, oversized), and fails
  if the marker appears in any log line or response.

## What is sent (privacy policy)

Add this line to the "What is sent" list:

> **GitHub ids (only if you install the Tamma Desktop GitHub App):** the
> numeric ids of the repository, installation, issue or pull request, comment,
> review, check or workflow run, and user who acted; the event type and action;
> check results and the commit id they ran on. GitHub's notifications also
> contain the text of issues, pull requests and comments: Tamma AI discards it
> on arrival and never stores, logs or forwards it. Tamma Desktop then reads the
> content directly from GitHub with your own GitHub sign-in. The app can only
> read; it cannot change anything in your repositories.

When you install the app, Tamma AI also keeps your numeric GitHub user id with
the installation, so the link can be audited and removed. It is deleted when
you disconnect GitHub in Tamma, uninstall the app or delete your account, or
when the connection was not used for 30 days.

## Secrets

Kept in the **production** environment of `Tam-ma/tamma-brain` on GitHub.
`deploy-hetzner.yml` copies them to the gateway's `.env` on every deploy, as it
does the other gateway secrets. Names avoid GitHub's reserved `GITHUB_` prefix.

| Secret | Used by |
|---|---|
| `GH_APP_WEBHOOK_SECRET` | webhook signature check |
| `GH_APP_WEBHOOK_SECRET_PREVIOUS` (optional) | the old secret, accepted during a rotation |
| `GH_APP_CLIENT_ID`, `GH_APP_CLIENT_SECRET` | install and callback (code exchange, token revocation) |
| `GH_APP_ID`, `GH_APP_PRIVATE_KEY` | app JWTs: bindings, and the slug lookup |
| `GH_LINK_CLEANUP` (environment variable) | `remove` lets the daily [clean-up](#clean-up) delete links; default `report` only counts |
| `GH_APP_SLUG` (environment variable or secret) | install URL (`github.com/apps/<slug>`); if unset, read once from `GET /app`, which needs the private key |

* Until a secret is set, the endpoints that need it answer `503`; the rest of
  the gateway is unaffected. A malformed private key is logged and treated as
  missing.
* The workflow writes secret values as `base64:<base64>`, which the gateway
  decodes, so the PEM's newlines and any `$` or quotes survive `.env`.
* **Rotating the webhook secret:** set the new secret in GitHub's environment
  and move the old one to `GH_APP_WEBHOOK_SECRET_PREVIOUS`, deploy, change it
  in the app settings, then clear `GH_APP_WEBHOOK_SECRET_PREVIOUS` and deploy
  again.
* **Rotating the private key or client secret:** generate a new one in the app
  settings, update the environment secret, deploy, then delete the old one in
  the app settings.

## Owner steps

The app settings the owner enters:

* Webhook URL `https://brain.tamma.dev/v2/github/webhook`, with the webhook
  secret stored as `GH_APP_WEBHOOK_SECRET`.
* Callback URL `https://brain.tamma.dev/v2/github/callback`, wildcard matching
  off. No other callback URLs.
* "Request user authorization (OAuth) during installation" **on**, so the
  setup URL is unused. "Redirect on update" on. "Expire user authorization
  tokens" on. Device flow off.
* Permissions, all read-only: Metadata, Issues, Pull requests, Checks, Actions.
  Contents: none.
* Events: `issues`, `issue_comment`, `sub_issues`, `issue_dependencies`,
  `pull_request`, `pull_request_review`, `pull_request_review_comment`,
  `pull_request_review_thread`, `check_run`, `check_suite`, `workflow_run`.
  Installation events come automatically.

Then:

1. In the app settings, note the **App ID** and **Client ID**. Generate a
   **client secret** and a **private key** (a `.pem` download).
2. In `Tam-ma/tamma-brain` → Settings → Environments → **production**, add the
   secrets `GH_APP_ID`, `GH_APP_CLIENT_ID`, `GH_APP_CLIENT_SECRET` and
   `GH_APP_PRIVATE_KEY` (paste the whole PEM, including the `BEGIN`/`END`
   lines). `GH_APP_WEBHOOK_SECRET` is already set. Delete the downloaded PEM
   afterwards.
3. Optional: add the environment variable `GH_APP_SLUG` with the app's URL
   name (the part after `github.com/apps/`).
4. Run **Actions → Deploy Hetzner Docker Compose** (production). Merges to
   `main` also deploy automatically.
5. Run **Actions → GitHub App smoke test**. It checks the app credentials and
   slug, sends a signed webhook with a marker through brain.tamma.dev, and
   checks that the marker is in no log on the host. On the host, the gateway's
   startup line shows what is configured:
   `docker compose -f /opt/tamma-brain/deploy/docker-compose.cells.yml logs gateway | grep 'github app configuration'`
   should show `webhook=true oauth=true app_key=true`.
6. Make the app public only after the checklist passes.

## Test checklist (one Tam-ma repo, end to end)

Use a paid, Tamma AI seat on Tamma Desktop (or the `curl` equivalents with a
seat bearer and DPoP proof), and a test repo in Tam-ma, e.g. `Tam-ma/<test-repo>`.

1. **Ping.** In the app settings → Advanced → Recent Deliveries, redeliver the
   `ping`. Expect `200` `{"status":"pong"}`.
2. **Bad signature.**
   `curl -si -X POST https://brain.tamma.dev/v2/github/webhook -H 'x-github-event: issues' -H 'x-github-delivery: 00000000-0000-0000-0000-000000000000' -d '{}'`
   → `401`.
3. **Install.** `GET /v2/github/install` (no `port`, so the code page is
   used) with `Accept: application/json` → `200` with `install_url`. Open it,
   install the app on the Tam-ma account for the test repo, approve the
   authorization. The browser shows **Almost done** with a code
   `XXXXX-XXXXX`. `GET /v2/github/installations` still shows `[]`.
   `POST /v2/github/installations {"ticket": "<code>"}` → `200` with the
   installation id and the repo ids. Opening the same callback URL again shows
   **Couldn't confirm this installation** ("expired or was already used"); the
   same code again → `404`. With `?port=<p>` the browser is instead redirected
   to `http://127.0.0.1:<p>/github/linked?ticket=…`.
4. **Token revoked.** github.com → Settings → Applications → Authorized GitHub
   Apps: Tamma Desktop shows no active token use after the callback (the
   gateway revoked it).
5. **Bind.** `GET /v2/github/installations` → the Tam-ma installation id
   (also in the callback URL). Repo id: `gh api repos/Tam-ma/<test-repo> --jq .id`. `POST /v2/github/bindings {"installation_id": …, "repo_id": …}`
   → `201`. A repo outside the installation → `404`. A seat of another tenant →
   `403`.
6. **Events.** Start `GET /v2/events?wait=55`. Open an issue in the test repo,
   comment on it, assign it, open a PR, review it, resolve a review thread, and
   let a workflow run finish. Each answers within seconds with an event
   carrying only ids (`number`, `comment_id`, `review_id`, `thread_node_id`,
   `workflow_run_id`, `conclusion`, `head_sha`, …): no titles, bodies, labels,
   branch names or logins. Pass the returned `cursor` back: the acknowledged
   events are gone.
7. **Replay.** Redeliver one of those deliveries from Recent Deliveries →
   `409` "already processed"; no new event is queued.
8. **No content in logs.** On the host:
   `docker compose -f /opt/tamma-brain/deploy/docker-compose.cells.yml logs gateway | grep -c '<a word from the issue title>'`
   → `0`.
9. **Remove a repo.** In the installation settings, remove the test repo from
   the selection. GitHub redirects to the callback with
   `setup_action=update`, and the browser shows **Updated**. The seat gets an
   `installation_repositories` event with `repos_removed`; new activity in that
   repo no longer queues events. Opening that update URL again with no code
   shows **Connect from Tamma Desktop**.
10. **Uninstall.** Uninstall the app. The seat gets an `installation`
    `deleted` event; `POST /v2/github/bindings` for it now answers `403`.
11. **Account deletion.** `POST /v1/seats/erase` (admin) for the test seat.
    Its devices are revoked, so its `GET /v2/events` now answers `401`. Its
    GitHub state is gone: if it made the installation link, another seat of the
    same tenant gets `{"installation_ids": []}` and `403` on bindings; on the
    host, `redis-cli --scan --pattern '*:gh:seat:{<tenant>/<seat>}*'` finds
    nothing.

## Notes for Tamma Desktop (client side, not in this repo)

* Use `tamma_brain_protocol::github` (`GitHubEvent`, `EventsResponse`,
  `BindingRequest`, `BindingResponse`, `InstallResponse`,
  `ConfirmInstallationRequest`, `ConfirmInstallationResponse`,
  `InstallationsResponse`, the `PATH_*` and `LOOPBACK_PATH` constants). JSON Schemas are in `schemas/v1/github_*.json`.
* Install:
  1. Start a loopback listener on `127.0.0.1` (any free port ≥ 1024).
  2. Call `GET /v2/github/install?port=<port>` with
     `Accept: application/json`, and open `install_url` in the browser.
     Without that header the gateway answers `302`, which an HTTP client may
     follow on its own. The `state` lasts 10 minutes.
  3. After the install, the browser lands on
     `http://127.0.0.1:<port>/github/linked?ticket=XXXXX-XXXXX`
     (`LOOPBACK_PATH`). Answer it with a short "You can close this tab" page.
  4. Call `POST /v2/github/installations {"ticket": "…"}`. The answer
     `{"installation_id", "repo_ids"}` names the installation and the repos
     that may be bound.
  * If no listener can be started, call `/install` without `port`. The page
    then shows the code; let the user type it into Desktop, then call the same
    endpoint. Tell the user never to give the code to anyone.
  * The ticket works once, for 10 minutes, and only for the seat that
    started the flow.
* `GET /v2/github/installations` lists the installations linked to the
  tenant (any seat's link), for seats that did not run the install themselves.
  A repo's owner may have several installations: try each until
  `POST /v2/github/bindings` answers `201`. Desktop cannot use
  `GET /user/installations` for this: only the app's own user token can, and
  the gateway revokes it.
* Bind every repo open as a project at start-up and once a day; bindings
  lapse after 30 days. `403` means the installation is not connected to this
  account (run the install flow). `404` means the repo is not in the
  installation, or the GitHub user who connected it cannot access it; after
  that user is given access, they change the installation on GitHub
  ("Redirect on update" refreshes the list) or connect again.
* Poll `GET /v2/events` in a loop with the last `cursor`. A DPoP proof is per
  request; the proof's URL is the path without the query.
* On `gap: true`, and at start-up, reconcile from GitHub with the user's
  sign-in. Keep the cursor across restarts.
* `installation` `deleted`/`suspend` and `installation_repositories` `removed`
  events tell Desktop to stop expecting events for those repos.
* `seq` and `cursor` are decimal strings; compare them as integers.
* `pull_request_review_thread` carries `thread_node_id` (GraphQL), not a
  numeric id.
* Free seats are refused (`403 ENTITLEMENT.TAMMA_AI_REQUIRED`), as on every
  seat endpoint.
