//! GitHub events for Tamma Desktop (the "Tamma Desktop" GitHub App).
//!
//! GitHub sends the gateway the full webhook payload. The gateway keeps only
//! the identifiers below ([`GitHubEvent`]); titles, bodies, comment text,
//! labels, branch names, file paths and logins are dropped in memory before
//! anything is stored, logged or forwarded. Desktop reads any content it
//! needs from GitHub itself, with the user's own sign-in.
//!
//! | Method | Path | Auth |
//! |---|---|---|
//! | `POST` | `/v2/github/webhook` | GitHub HMAC (`X-Hub-Signature-256`) |
//! | `GET` | `/v2/github/install?port=` | seat bearer + device DPoP |
//! | `GET` | `/v2/github/callback` | single-use `state` from `/install` |
//! | `POST` | `/v2/github/installations` | seat bearer + device DPoP; confirms an install with its ticket |
//! | `GET` | `/v2/github/installations` | seat bearer + device DPoP |
//! | `POST` | `/v2/github/bindings` | seat bearer + device DPoP |
//! | `DELETE` | `/v2/github/bindings?installation_id=&repo_id=` | seat bearer + device DPoP |
//! | `GET` | `/v2/events?cursor=&wait=` | seat bearer + device DPoP |

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Webhook route.
pub const PATH_WEBHOOK: &str = "/v2/github/webhook";
/// Starts the install flow (seat-authenticated).
pub const PATH_INSTALL: &str = "/v2/github/install";
/// The GitHub App's callback URL.
pub const PATH_CALLBACK: &str = "/v2/github/callback";
/// Installations linked to the caller's tenant.
pub const PATH_INSTALLATIONS: &str = "/v2/github/installations";
/// Path on Desktop's loopback listener that receives the confirmation
/// ticket: `http://127.0.0.1:<port>/github/linked?ticket=<ticket>`.
pub const LOOPBACK_PATH: &str = "/github/linked";
/// Repo → seat bindings.
pub const PATH_BINDINGS: &str = "/v2/github/bindings";
/// The per-seat event queue (long-poll).
pub const PATH_EVENTS: &str = "/v2/events";

/// Events per seat kept in the queue; older ones are dropped first and a gap
/// is reported.
pub const QUEUE_CAP: usize = 1_000;
/// How long a queued event is kept (7 days).
pub const QUEUE_TTL_MS: u64 = 7 * 24 * 3_600_000;
/// Most events returned by one `GET /v2/events`.
pub const MAX_EVENTS_PER_READ: usize = 100;
/// Longest hold of `GET /v2/events` (seconds). The default is 30.
pub const MAX_WAIT_S: u64 = 55;
/// Default hold of `GET /v2/events` (seconds).
pub const DEFAULT_WAIT_S: u64 = 30;

/// One GitHub webhook delivery, reduced to identifiers.
///
/// Every field except `delivery_id`, `installation_id`, `event` and
/// `received_at_ms` is optional: each is set only for the events that carry
/// it. Unknown future fields must be ignored by clients.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitHubEvent {
    /// Gateway sequence number (the cursor value of this event).
    #[serde(default)]
    pub seq: String,
    /// `X-GitHub-Delivery` (a GUID).
    pub delivery_id: String,
    pub installation_id: u64,
    /// Repository id (numeric, stable across renames).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<u64>,
    /// `X-GitHub-Event`, e.g. `issues`, `pull_request`, `check_run`.
    pub event: String,
    /// The payload's `action`, e.g. `opened`, `completed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Issue or pull request number (not set for `sub_issues` and
    /// `issue_dependencies`, which name two issues below).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// `issue_comment` on a pull request (GitHub sends PR comments as issue
    /// comments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_pull_request: Option<bool>,
    /// `sub_issues`: the parent issue and its repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_repo_id: Option<u64>,
    /// `sub_issues`: the sub-issue and its repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_repo_id: Option<u64>,
    /// `issue_dependencies`: the blocked issue and its repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_repo_id: Option<u64>,
    /// `issue_dependencies`: the blocking issue and its repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_repo_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<u64>,
    /// `pull_request_review_thread`: the thread's GraphQL node id (GitHub
    /// sends no numeric thread id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_suite_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<u64>,
    /// `queued`, `in_progress`, `completed`, … (checks and workflow runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `success`, `failure`, `cancelled`, … (checks and workflow runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    /// Commit SHA (hex), so Desktop can match checks to its own branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Pull request numbers GitHub links to a check or workflow run (at most
    /// 10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_numbers: Vec<u64>,
    /// `issues` / `pull_request` `assigned` and `unassigned`: the assignee's
    /// numeric GitHub user id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_id: Option<u64>,
    /// `pull_request` `closed`: whether it was merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<bool>,
    /// `installation_repositories` `removed`: repository ids no longer in
    /// the installation (at most 100; bindings for all of them are removed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos_removed: Vec<u64>,
    /// Numeric GitHub user id of whoever caused the event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<u64>,
    /// When the gateway received the delivery (Unix ms).
    pub received_at_ms: u64,
}

/// `GET /v2/events` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsResponse {
    /// Oldest first.
    pub events: Vec<GitHubEvent>,
    /// Pass this back as `?cursor=` to acknowledge everything up to it.
    /// Acknowledged events are deleted.
    pub cursor: String,
    /// `true` if events this seat had not acknowledged were dropped (queue
    /// full or older than 7 days). Reconcile from GitHub, then continue with
    /// `cursor`.
    pub gap: bool,
}

/// `POST /v2/github/bindings` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingRequest {
    pub installation_id: u64,
    pub repo_id: u64,
}

/// `POST` / `DELETE /v2/github/bindings` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BindingResponse {
    pub installation_id: u64,
    pub repo_id: u64,
    pub bound: bool,
}

/// `GET /v2/github/install` answer when the client asks for JSON
/// (`Accept: application/json`); otherwise the gateway answers `302` to the
/// same URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InstallResponse {
    /// `https://github.com/apps/<slug>/installations/new?state=…`. Open it
    /// in the user's browser.
    pub install_url: String,
    /// The `state` in it stops working at this time (Unix ms).
    pub expires_at_ms: u64,
}

/// `GET /v2/github/installations` answer: the GitHub App installations linked
/// to the caller's tenant (through the install flow). Bind repos with these.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InstallationsResponse {
    pub installation_ids: Vec<u64>,
}

/// `DELETE /v2/github/installations` answer: this seat's GitHub connection is
/// deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DisconnectResponse {
    pub disconnected: bool,
    /// The caller's own ids.
    pub tenant_id: String,
    pub seat_id: String,
    /// Set by the edge router once the disconnect is recorded outside the
    /// backups. Treat a disconnect as complete only when it is `true`;
    /// otherwise send it again later (it is idempotent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged: Option<bool>,
}

/// `POST /v2/github/installations` body: confirm a verified install.
///
/// After the callback the gateway holds the install as *pending* and hands a
/// one-time ticket to the browser: by redirect to Desktop's loopback port
/// (when `/install` was called with `?port=`), or as a code shown on the page
/// for the user to type into Desktop. Only the seat that started the flow
/// can confirm it, and only with that ticket, so a link started by someone
/// else cannot attach a victim's installation to their account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmInstallationRequest {
    /// The ticket (`XXXXX-XXXXX`; case, spaces and dashes are ignored).
    pub ticket: String,
}

/// `POST /v2/github/installations` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfirmInstallationResponse {
    pub installation_id: u64,
    /// Repos of the installation the installing GitHub user can access;
    /// only these can be bound.
    pub repo_ids: Vec<u64>,
}
