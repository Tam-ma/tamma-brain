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
| `GET` | `/v2/github/install` | seat + DPoP | Mint a `state`, send the user to GitHub's install page |
| `GET` | `/v2/github/callback` | `state` | Prove the user can access the installation, link it to the tenant |
| `GET` | `/v2/github/installations` | seat + DPoP | `{"installation_ids": [...]}` linked to the seat's tenant |
| `POST` | `/v2/github/bindings` | seat + DPoP | `{installation_id, repo_id}`: deliver this repo's events to this seat |
| `DELETE` | `/v2/github/bindings?installation_id=&repo_id=` | seat + DPoP | Stop them |
| `GET` | `/v2/events?cursor=&wait=&limit=` | seat + DPoP | Acknowledge up to `cursor`, then return queued events |

Like every seat endpoint, the seat endpoints need a paid seat with Tamma AI.
Free seats are registered with Lite, which does not serve these paths.

Each endpoint answers `503` while the secrets it needs are missing (see
[Secrets](#secrets)). The queue works without them.

### Webhook

1. Check `X-Hub-Signature-256` (HMAC-SHA256 of the raw body) in constant time,
   before any parsing. Wrong or missing: `401`.
2. Check `X-GitHub-Delivery`. `ping` answers `200`; events the app does not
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

### Install and callback

1. Desktop calls `GET /v2/github/install` with its seat bearer and DPoP proof,
   with `Accept: application/json`. The answer is
   `{"install_url": "https://github.com/apps/<slug>/installations/new?state=…", "expires_at_ms": …}`.
   Without that header the gateway answers `302` to the same URL. Desktop opens
   `install_url` in the user's browser.
   The `state` is 32 random bytes, single-use, valid 10 minutes, stored only as
   its SHA-256 and bound to the seat.
2. The user installs the app. Because "Request user authorization (OAuth)
   during installation" is on, GitHub redirects to
   `/v2/github/callback?code=…&installation_id=…&setup_action=install&state=…`.
3. The gateway consumes the `state`, exchanges `code` for a user token,
   checks that `installation_id` is in the user's `GET /user/installations`,
   reads the user's numeric id, and **revokes the token**
   (`DELETE /applications/{client_id}/token`) whatever the outcome. The token
   is never stored.
4. Only if the check passed it links `installation_id → tenant`, recording the
   seat and the GitHub user id. Any seat of that tenant can then bind repos of
   that installation. Other tenants cannot. Desktop never sees the callback,
   so it reads the linked ids from `GET /v2/github/installations`.
5. The browser shows a plain page: "GitHub connected" or "Couldn't confirm
   this installation". The page has no scripts, no external resources,
   `Referrer-Policy: no-referrer` and `Cache-Control: no-store`.

`setup_action=request` (an org member asked an owner to approve) shows
"Installation requested" and links nothing; the user connects again after the
owner approves.

`setup_action=update` ("Redirect on update": the user changed the
installation's repos on GitHub) arrives **without a `state`**. The gateway
re-verifies the user the same way (code exchange, `/user/installations`, token
revoked). If that GitHub user already linked the installation to a tenant, it
refreshes that link and shows **Updated**. Otherwise it shows **Connect from
Tamma Desktop** and links nothing. Linking always needs a `state` from
`/install`. The repo changes themselves arrive through the
`installation_repositories` webhook, which stays the source of truth. A
callback with no `state` and any other `setup_action` also shows **Connect from
Tamma Desktop**.

### Bindings

`POST /v2/github/bindings {installation_id, repo_id}`:

* `403` if the seat's tenant has not linked that installation.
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
| Install `state` (as SHA-256) → seat | 10 minutes, or until used |
| Installation → tenant link: seat id, installer's numeric GitHub user id, time | until the app is uninstalled or the seat is erased |
| Repo → seat bindings | 30 days from the last renewal, or until unbound, removed from the installation, uninstalled or the seat is erased |
| Queued events (ids only, as above) | until acknowledged; at most 7 days and 1,000 per seat |

Never stored, logged or forwarded: payload bodies, titles, issue and comment
text, label names, branch names, file paths, logins, user tokens and
installation tokens.

Account deletion (`POST /v1/seats/erase`) also deletes the seat's queue, its
bindings and any installation link it made. A pending install `state` expires
on its own within 10 minutes.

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
