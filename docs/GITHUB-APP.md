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
   bindings of the removed repos. The affected seats get the event first.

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
| Installation → tenant link: seat id, installer's numeric GitHub user id, time, ids of the repos they can access | until the app is uninstalled or the seat is erased |
| Repo → seat bindings | 30 days from the last renewal, or until unbound, removed from the installation, uninstalled or the seat is erased |
| Queued events (ids only, as above) | until acknowledged; at most 7 days and 1,000 per seat |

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
you uninstall the app or delete your account.
