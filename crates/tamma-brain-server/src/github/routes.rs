//! HTTP handlers of the GitHub App endpoints.
//!
//! Privacy rules for the webhook: the signature is checked over the raw
//! bytes before anything parses them; the body is reduced to ids in memory
//! and dropped; no log line, error value or response names anything from
//! it. The HTTP trace span records method and path only (see
//! `routes::build_router`).
//!
//! Linking rules: the browser callback never links anything by itself. It
//! verifies the user through GitHub, then holds the install as *pending*
//! behind a one-time ticket that goes back to the Desktop that started the
//! flow (loopback redirect, or a code the user types in). Only that seat can
//! confirm it. The link records the repos the user can access; only those
//! can be bound.

use std::time::Duration;

use axum::{
    body::Body,
    extract::{rejection::QueryRejection, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use tamma_brain_core::{
    github::{InstallState, InstallationLink, PendingLink, SeatRef, STATE_TTL_MS},
    util::{b64e, sha256},
    CoreError,
};
use tamma_brain_protocol::{
    github::{
        BindingRequest, BindingResponse, ConfirmInstallationRequest, ConfirmInstallationResponse,
        DisconnectResponse, EventsResponse, GitHubEvent, InstallResponse, InstallationsResponse,
        DEFAULT_WAIT_S, LOOPBACK_PATH, MAX_EVENTS_PER_READ, MAX_WAIT_S,
    },
    ErrorCode,
};

use crate::{
    error::ApiError,
    extract::{Authed, WireJson},
    state::AppState,
};

use super::{
    client::Secret,
    reduce::{is_handled, reduce},
};

/// GitHub caps webhook payloads at 25 MB.
pub const MAX_WEBHOOK_BYTES: usize = 25 * 1024 * 1024;
/// `ping` and events the app does not subscribe to are read only this far.
const MAX_UNHANDLED_BYTES: usize = 256 * 1024;
/// How often a long-poll re-reads the shared queue, for events queued on
/// another replica.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Largest cursor accepted (sequence numbers stay below 2^53).
const MAX_CURSOR: u64 = 1 << 53;
/// The GitHub checks after a code exchange must finish within this, so the
/// token is revoked well inside the route's 30 s timeout.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
/// Confirmation tickets: 10 Crockford base32 characters (50 bits).
const TICKET_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const TICKET_LEN: usize = 10;

fn unavailable(what: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        format!("{what} is not available yet"),
    )
}

fn github_down() -> ApiError {
    let mut e = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        "GitHub could not be reached; retry",
    );
    e.body.retry_after_ms = Some(5_000);
    e
}

fn seat_of(ctx: &tamma_brain_core::auth::AuthContext) -> Result<SeatRef, ApiError> {
    SeatRef::new(&ctx.tenant_id, &ctx.seat_id).map_err(ApiError::from)
}

// ---------------------------------------------------------------------------
// Webhook
// ---------------------------------------------------------------------------

/// Parse `X-Hub-Signature-256: sha256=<64 hex>`.
fn parse_signature(header: Option<&str>) -> Option<Vec<u8>> {
    header
        .and_then(|h| h.strip_prefix("sha256="))
        .and_then(|h| hex::decode(h).ok())
        .filter(|s| s.len() == 32)
}

/// Constant-time check of `X-Hub-Signature-256: sha256=<hex>` against every
/// configured secret.
pub fn signature_ok(secrets: &[Secret], header: Option<&str>, body: &[u8]) -> bool {
    let Some(sig) = parse_signature(header) else {
        return false;
    };
    // Every secret is tried, so the time taken does not say which matched.
    let mut ok = false;
    for s in secrets {
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(s.expose().as_bytes()) else {
            continue;
        };
        mac.update(body);
        ok |= mac.verify_slice(&sig).is_ok();
    }
    ok
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

fn ack(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(serde_json::json!({ "status": msg }))).into_response()
}

/// `POST /v2/github/webhook`. Everything that can be refused from the
/// headers is refused before the body is read.
pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let gh = &st.github;
    if gh.settings.webhook_secrets.is_empty() {
        return unavailable("the GitHub webhook").into_response();
    }
    let sig_header = header(&headers, "x-hub-signature-256");
    if parse_signature(sig_header).is_none() {
        st.metrics.auth_failure();
        return ApiError::from(CoreError::Unauthorized("invalid webhook signature"))
            .into_response();
    }
    let Some(delivery) = header(&headers, "x-github-delivery").filter(|d| {
        (1..=64).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) else {
        return ApiError::from(CoreError::BadRequest(
            "missing or invalid X-GitHub-Delivery".into(),
        ))
        .into_response();
    };
    let event = header(&headers, "x-github-event").unwrap_or("");
    // `ping` and events the app does not subscribe to are read only a little
    // way, but still only after their signature is checked.
    let limit = if is_handled(event) {
        MAX_WEBHOOK_BYTES
    } else {
        MAX_UNHANDLED_BYTES
    };
    let Ok(body) = axum::body::to_bytes(body, limit).await else {
        return ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::PayloadTooLarge,
            "webhook body too large",
        )
        .into_response();
    };
    if !signature_ok(&gh.settings.webhook_secrets, sig_header, &body) {
        st.metrics.auth_failure();
        return ApiError::from(CoreError::Unauthorized("invalid webhook signature"))
            .into_response();
    }
    if event == "ping" {
        return ack(StatusCode::OK, "pong");
    }
    if !is_handled(event) {
        return ack(StatusCode::ACCEPTED, "ignored");
    }
    // As every client body: a key named twice would be read as its last
    // value. Before the delivery id is used up, so a redelivery still goes.
    if let Err(m) = tamma_brain_protocol::refuse_duplicate_keys(&body) {
        return ApiError::from(CoreError::BadRequest(m.into())).into_response();
    }
    let now = st.now();
    let reduced = reduce(event, delivery, &body, now);
    // The payload is not needed past this point.
    drop(body);
    let Ok(reduced) = reduced else {
        return ApiError::from(CoreError::BadRequest("unreadable webhook payload".into()))
            .into_response();
    };
    let store = gh.store();
    match store.first_delivery(delivery, now) {
        Ok(true) => {}
        Ok(false) => {
            return ApiError::from(CoreError::Conflict("webhook delivery already processed"))
                .into_response()
        }
        Err(e) => return ApiError::from(e).into_response(),
    }
    match fan_out(&st, &reduced, now) {
        Ok(n) => {
            tracing::info!(
                event = reduced.event.event.as_str(),
                action = reduced.event.action.as_deref().unwrap_or(""),
                seats = n,
                "github webhook queued"
            );
            ack(StatusCode::ACCEPTED, "queued")
        }
        Err(e) => {
            // Let GitHub's redelivery of this id through.
            let _ = store.forget_delivery(delivery);
            ApiError::from(e).into_response()
        }
    }
}

/// Queue the event for its seats and apply installation clean-up. Returns
/// the number of seats.
fn fan_out(st: &AppState, r: &super::reduce::Reduced, now: u64) -> Result<usize, CoreError> {
    let gh = &st.github;
    let store = gh.store();
    let e = &r.event;
    let inst = e.installation_id;
    let seats = match (e.event.as_str(), e.action.as_deref()) {
        ("installation" | "installation_repositories", _) => store.installation_seats(inst, now)?,
        _ => match e.repo_id {
            Some(repo) => store.repo_seats(inst, repo, now)?,
            None => Vec::new(),
        },
    };
    let payload = serde_json::to_string(e).map_err(|err| CoreError::Internal(err.to_string()))?;
    for seat in &seats {
        store.push(seat, &payload, now)?;
    }
    // Clean up after queueing, so the affected seats still hear about it.
    match (e.event.as_str(), e.action.as_deref()) {
        ("installation", Some("deleted")) => store.remove_installation(inst)?,
        ("installation_repositories", _) if !r.all_repos_removed.is_empty() => {
            store.remove_repos(inst, &r.all_repos_removed)?
        }
        _ => {}
    }
    for seat in &seats {
        gh.waiters.wake(&seat.key());
    }
    Ok(seats.len())
}

// ---------------------------------------------------------------------------
// Install, callback and confirmation
// ---------------------------------------------------------------------------

async fn slug(st: &AppState) -> Result<String, ApiError> {
    let s = &st.github.settings;
    if let Some(slug) = &s.slug {
        return Ok(slug.clone());
    }
    let (Some(app_id), Some(key)) = (s.app_id, s.private_key.as_ref()) else {
        return Err(unavailable("the GitHub app"));
    };
    st.github
        .slug_cache
        .get_or_try_init(|| async {
            let jwt = key
                .jwt(app_id, st.now())
                .map_err(|e| CoreError::Internal(e.into()))?;
            s.client.app(&jwt).await.map(|a| a.slug).map_err(|e| {
                tracing::warn!(error = %e, "github app slug lookup failed");
                github_down()
            })
        })
        .await
        .cloned()
}

#[derive(Deserialize)]
pub struct InstallQuery {
    /// Desktop's loopback port for the confirmation ticket.
    #[serde(default)]
    port: Option<u16>,
}

/// `GET /v2/github/install[?port=]`: mint a single-use `state` bound to the
/// seat (and the loopback port) and send the user to GitHub's install page.
pub async fn install(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    headers: HeaderMap,
    Query(q): Query<InstallQuery>,
) -> Result<Response, ApiError> {
    let s = &st.github.settings;
    if s.client_id.is_none() || s.client_secret.is_none() {
        return Err(unavailable("the GitHub app"));
    }
    if q.port.is_some_and(|p| p < 1024) {
        return Err(CoreError::BadRequest("port must be 1024-65535".into()).into());
    }
    let slug = slug(&st).await?;
    let seat = seat_of(&ctx)?;
    let now = st.now();
    let state = b64e(&rand::random::<[u8; 32]>());
    st.github.store().put_state(
        &sha256(&[state.as_bytes()]),
        &InstallState {
            seat,
            return_port: q.port,
        },
        now,
    )?;
    let url = format!(
        "{}/apps/{slug}/installations/new?state={state}",
        s.client.web_base
    );
    let wants_json = header(&headers, "accept").is_some_and(|a| a.contains("application/json"));
    let mut resp = if wants_json {
        Json(InstallResponse {
            install_url: url,
            expires_at_ms: now + STATE_TTL_MS,
        })
        .into_response()
    } else {
        let mut r = StatusCode::FOUND.into_response();
        r.headers_mut().insert(
            header::LOCATION,
            HeaderValue::from_str(&url).map_err(|_| CoreError::Internal("bad url".into()))?,
        );
        r
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    installation_id: Option<String>,
    #[serde(default)]
    setup_action: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

fn private_headers(r: &mut Response) {
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

/// A plain page with no scripts, no external resources and no referrer
/// (the callback URL carries the `code` and `state`).
fn page(status: StatusCode, title: &str, text: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{title}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;\
margin:15vh auto;padding:0 1rem;color:#1f2328;background:#fff}}\
code{{font-size:1.6rem;letter-spacing:.1em}}\
@media (prefers-color-scheme:dark){{body{{color:#e6edf3;background:#0d1117}}}}</style>\
</head><body><h1>{title}</h1><p>{text}</p></body></html>"
    );
    let mut r = (status, html).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    private_headers(&mut r);
    r
}

fn failed(status: StatusCode, why: &str) -> Response {
    page(
        status,
        "Couldn't confirm this installation",
        &format!("{why} Return to Tamma Desktop and try again."),
    )
}

fn start_from_desktop(status: StatusCode) -> Response {
    page(
        status,
        "Connect from Tamma Desktop",
        "To connect GitHub, start from Tamma Desktop: open Settings, then Connect GitHub.",
    )
}

fn store_down() -> Response {
    failed(
        StatusCode::SERVICE_UNAVAILABLE,
        "Tamma AI is unavailable right now.",
    )
}

/// A fresh confirmation ticket, `XXXXX-XXXXX`.
fn new_ticket() -> String {
    let bytes = rand::random::<[u8; TICKET_LEN]>();
    let chars: String = bytes
        .iter()
        .map(|b| TICKET_ALPHABET[usize::from(b & 31)] as char)
        .collect();
    format!("{}-{}", &chars[..5], &chars[5..])
}

/// Canonical form of a typed ticket (case, dashes and spaces ignored; `O`,
/// `I`, `L` read as `0`, `1`, `1`), or `None` if it cannot be one.
fn normalize_ticket(t: &str) -> Option<String> {
    let out: String = t
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    (out.len() == TICKET_LEN && out.bytes().all(|b| TICKET_ALPHABET.contains(&b))).then_some(out)
}

fn ticket_hash(canonical: &str) -> [u8; 32] {
    sha256(&[b"gh-ticket\0", canonical.as_bytes()])
}

/// What GitHub said about the user behind a `code`.
struct Verified {
    github_user_id: u64,
    repo_ids: Vec<u64>,
    /// The installation is on this user's own personal account.
    own_account: bool,
}

enum VerifyError {
    Exchange,
    NoAccess,
    GitHub,
}

/// Exchange `code`, check the user can access `installation_id`, read the
/// repos they can access there and their numeric id, then revoke the token
/// whatever the outcome. Runs as its own task, so the revocation happens
/// even if the request is cancelled or times out.
async fn verify_user(
    st: &AppState,
    code: &str,
    installation_id: u64,
) -> Result<Verified, VerifyError> {
    let s = &st.github.settings;
    let (Some(client_id), Some(client_secret)) = (s.client_id.clone(), s.client_secret.clone())
    else {
        return Err(VerifyError::GitHub);
    };
    let client = s.client.clone();
    let code = code.to_string();
    let task = tokio::spawn(async move {
        let token = match client
            .exchange_code(&client_id, &client_secret, &code)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "github callback: code exchange failed");
                return Err(VerifyError::Exchange);
            }
        };
        let checked = tokio::time::timeout(VERIFY_TIMEOUT, async {
            let Some(installation) = client.user_installation(&token, installation_id).await?
            else {
                return Ok(None);
            };
            let repo_ids = client
                .user_installation_repos(&token, installation_id)
                .await?;
            let github_user_id = client.user_id(&token).await?;
            Ok(Some(Verified {
                github_user_id,
                repo_ids,
                own_account: installation.personal_account == Some(github_user_id),
            }))
        })
        .await;
        if let Err(e) = client
            .revoke_user_token(&client_id, &client_secret, &token)
            .await
        {
            tracing::warn!(error = %e, "github callback: user token not revoked (it expires in 8 hours)");
        }
        drop(token);
        match checked {
            Ok(Ok(Some(v))) => Ok(v),
            Ok(Ok(None)) => Err(VerifyError::NoAccess),
            Ok(Err(e)) => {
                let e: super::client::GitHubCallError = e;
                tracing::warn!(error = %e, "github callback: installation check failed");
                Err(VerifyError::GitHub)
            }
            Err(_) => {
                tracing::warn!("github callback: installation check timed out");
                Err(VerifyError::GitHub)
            }
        }
    });
    task.await.unwrap_or(Err(VerifyError::GitHub))
}

fn verify_failure(e: VerifyError) -> Response {
    match e {
        VerifyError::Exchange => failed(
            StatusCode::BAD_GATEWAY,
            "GitHub did not accept the authorization.",
        ),
        VerifyError::NoAccess => failed(
            StatusCode::FORBIDDEN,
            "Your GitHub account does not have access to that installation.",
        ),
        VerifyError::GitHub => failed(StatusCode::BAD_GATEWAY, "GitHub could not be reached."),
    }
}

/// The `state`-less update redirect is unauthenticated, so it may make the
/// gateway look anything up (Redis, then a GitHub code exchange) only this
/// often per replica. Callbacks with a `state` are not counted: a `state`
/// needs a signed-in seat, whose `/install` calls are rate-limited.
fn update_allowed(st: &AppState) -> bool {
    st.github
        .callback_limiter
        .check("github-update", st.now())
        .is_ok()
}

fn too_many() -> Response {
    failed(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many attempts right now; wait a minute.",
    )
}

/// `GET /v2/github/callback`.
///
/// With a `state` from `/install`: verify the user through GitHub, then hold
/// the install as pending and hand its ticket back to Desktop (redirect to
/// its loopback port, or a code on the page). Nothing is linked until that
/// seat confirms with `POST /v2/github/installations`.
///
/// `setup_action=update` without a `state` ("Redirect on update", after the
/// user changed the installation's repos on GitHub): if a tenant already
/// linked the installation, re-verify the user and refresh the repo list of
/// that same GitHub user's link; show "Updated". It never creates a link.
pub async fn callback(
    State(st): State<AppState>,
    q: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let s = &st.github.settings;
    if s.client_id.is_none() || s.client_secret.is_none() {
        return failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "The Tamma Desktop app is not ready yet.",
        );
    }
    let Ok(Query(q)) = q else {
        return failed(StatusCode::BAD_REQUEST, "The link is malformed.");
    };
    let now = st.now();
    let installation_id = q
        .installation_id
        .as_deref()
        .and_then(|i| i.parse::<u64>().ok());
    let code = q.code.as_deref().filter(|c| (1..=256).contains(&c.len()));
    let state = q.state.as_deref().filter(|s| !s.is_empty());
    if state.is_none() && q.setup_action.as_deref() == Some("update") {
        let (Some(installation_id), Some(code)) = (installation_id, code) else {
            return start_from_desktop(StatusCode::BAD_REQUEST);
        };
        return updated(&st, code, installation_id, now).await;
    }
    let Some(state) = state.filter(|s| s.len() <= 128) else {
        return start_from_desktop(StatusCode::BAD_REQUEST);
    };
    let started = match st
        .github
        .store()
        .take_state(&sha256(&[state.as_bytes()]), now)
    {
        Ok(Some(started)) => started,
        Ok(None) => {
            return failed(
                StatusCode::BAD_REQUEST,
                "This link has expired or was already used.",
            )
        }
        Err(_) => return store_down(),
    };
    if q.setup_action.as_deref() == Some("request") {
        return page(
            StatusCode::OK,
            "Installation requested",
            "An owner of the account must approve the Tamma Desktop app. Once they do, \
             connect GitHub again from Tamma Desktop.",
        );
    }
    let Some(installation_id) = installation_id else {
        return failed(
            StatusCode::BAD_REQUEST,
            "GitHub did not name the installation.",
        );
    };
    let Some(code) = code else {
        return failed(
            StatusCode::BAD_REQUEST,
            "GitHub did not send an authorization code.",
        );
    };
    let verified = match verify_user(&st, code, installation_id).await {
        Ok(v) => v,
        Err(e) => return verify_failure(e),
    };
    let ticket = new_ticket();
    let canonical = normalize_ticket(&ticket).unwrap_or_default();
    let pending = PendingLink {
        seat: started.seat,
        installation_id,
        github_user_id: verified.github_user_id,
        repo_ids: verified.repo_ids,
        own_account: verified.own_account,
    };
    if st
        .github
        .store()
        .put_pending(&ticket_hash(&canonical), &pending, now)
        .is_err()
    {
        return store_down();
    }
    tracing::info!("github install verified; waiting for Desktop to confirm");
    match started.return_port {
        Some(port) => {
            let mut r = StatusCode::FOUND.into_response();
            let url = format!("http://127.0.0.1:{port}{LOOPBACK_PATH}?ticket={ticket}");
            if let Ok(v) = HeaderValue::from_str(&url) {
                r.headers_mut().insert(header::LOCATION, v);
            }
            private_headers(&mut r);
            r
        }
        None => page(
            StatusCode::OK,
            "Almost done",
            &format!(
                "Enter this code in Tamma Desktop to finish connecting GitHub: \
                 <code>{ticket}</code><br>It works once, for 10 minutes. \
                 Never give it to anyone else."
            ),
        ),
    }
}

/// The `setup_action=update` redirect (no `state`).
async fn updated(st: &AppState, code: &str, installation_id: u64, now: u64) -> Response {
    if !update_allowed(st) {
        return too_many();
    }
    let store = st.github.store();
    // Nothing to update: answer without calling GitHub.
    match store.has_links(installation_id) {
        Ok(false) => return start_from_desktop(StatusCode::OK),
        Ok(true) => {}
        Err(_) => return store_down(),
    }
    let verified = match verify_user(st, code, installation_id).await {
        Ok(v) => v,
        Err(VerifyError::NoAccess) => return start_from_desktop(StatusCode::FORBIDDEN),
        Err(e) => return verify_failure(e),
    };
    let links = match store.installation_links(installation_id) {
        Ok(l) => l,
        Err(_) => return store_down(),
    };
    // Only a link this same GitHub user made; never a new one.
    let mine: Vec<_> = links
        .into_iter()
        .filter(|l| l.github_user_id == verified.github_user_id)
        .collect();
    if mine.is_empty() {
        return start_from_desktop(StatusCode::OK);
    }
    for l in mine {
        let refreshed = InstallationLink {
            linked_at_ms: now,
            repo_ids: verified.repo_ids.clone(),
            own_account: verified.own_account,
            ..l
        };
        if store
            .link_installation(installation_id, &refreshed)
            .is_err()
        {
            return store_down();
        }
    }
    tracing::info!("github installation update confirmed");
    page(
        StatusCode::OK,
        "Updated",
        "Tamma Desktop will pick up the repository changes. You can close this page.",
    )
}

/// `POST /v2/github/installations {ticket}`: the seat that started the
/// install flow confirms it; only then is the installation linked to its
/// tenant.
pub async fn confirm(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    WireJson(req): WireJson<ConfirmInstallationRequest>,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    let canonical = normalize_ticket(&req.ticket)
        .ok_or_else(|| CoreError::BadRequest("invalid ticket".into()))?;
    let now = st.now();
    let store = st.github.store();
    let Some(p) = store.take_pending(&ticket_hash(&canonical), now)? else {
        return Err(CoreError::NotFound("ticket (expired or already used)".into()).into());
    };
    if p.seat != seat {
        st.metrics.auth_failure();
        return Err(CoreError::Forbidden("this ticket belongs to another sign-in").into());
    }
    store.link_installation(
        p.installation_id,
        &InstallationLink {
            seat,
            github_user_id: p.github_user_id,
            linked_at_ms: now,
            repo_ids: p.repo_ids.clone(),
            own_account: p.own_account,
        },
    )?;
    tracing::info!("github installation linked");
    Ok(Json(ConfirmInstallationResponse {
        installation_id: p.installation_id,
        repo_ids: p.repo_ids,
    })
    .into_response())
}

/// `GET /v2/github/installations`: installations linked to the caller's
/// tenant.
pub async fn installations(
    State(st): State<AppState>,
    Authed(ctx): Authed,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    let installation_ids = st.github.store().tenant_installations(&seat.tenant_id)?;
    Ok(Json(InstallationsResponse { installation_ids }).into_response())
}

/// `DELETE /v2/github/installations`: disconnect GitHub. Deletes the
/// installation links this seat made (with their repo numbers and GitHub user
/// id), its bindings and its queued events. Another seat's link to the same
/// installation stays. Idempotent.
///
/// The edge router records the disconnect outside the backups, so a restore
/// can repeat it, and only then sets `logged`.
pub async fn disconnect(
    State(st): State<AppState>,
    Authed(ctx): Authed,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    st.github.store().erase_seat(&seat)?;
    tracing::info!("github disconnected");
    Ok(Json(DisconnectResponse {
        disconnected: true,
        tenant_id: seat.tenant_id,
        seat_id: seat.seat_id,
        logged: None,
    })
    .into_response())
}

// ---------------------------------------------------------------------------
// Bindings
// ---------------------------------------------------------------------------

/// `POST /v2/github/bindings`: bind (or renew) a repo to the calling seat.
/// The repo must be one the linking GitHub user could access, and GitHub
/// must confirm it is still in the installation.
pub async fn bind(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    WireJson(req): WireJson<BindingRequest>,
) -> Result<Response, ApiError> {
    let s = &st.github.settings;
    let (Some(app_id), Some(key)) = (s.app_id, s.private_key.as_ref()) else {
        return Err(unavailable("the GitHub app"));
    };
    let seat = seat_of(&ctx)?;
    let store = st.github.store();
    if !store.is_linked(req.installation_id, &seat.tenant_id)? {
        return Err(CoreError::Forbidden(
            "this GitHub installation is not connected to your account; connect GitHub first",
        )
        .into());
    }
    if !store.link_allows(req.installation_id, &seat.tenant_id, req.repo_id)? {
        return Err(
            CoreError::NotFound("repository available to you in this installation".into()).into(),
        );
    }
    let now = st.now();
    let jwt = key
        .jwt(app_id, now)
        .map_err(|e| CoreError::Internal(e.into()))?;
    let found = s
        .client
        .repo_in_installation(&jwt, req.installation_id, req.repo_id)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "github binding check failed");
            github_down()
        })?;
    if !found {
        return Err(CoreError::NotFound("repository in this installation".into()).into());
    }
    store.bind_repo(req.installation_id, req.repo_id, &seat, now)?;
    Ok((
        StatusCode::CREATED,
        Json(BindingResponse {
            installation_id: req.installation_id,
            repo_id: req.repo_id,
            bound: true,
        }),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct UnbindQuery {
    installation_id: u64,
    repo_id: u64,
}

/// `DELETE /v2/github/bindings?installation_id=&repo_id=`: stop events for a
/// repo on this seat. Idempotent.
pub async fn unbind(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    Query(q): Query<UnbindQuery>,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    st.github
        .store()
        .unbind_repo(q.installation_id, q.repo_id, &seat)?;
    Ok(Json(BindingResponse {
        installation_id: q.installation_id,
        repo_id: q.repo_id,
        bound: false,
    })
    .into_response())
}

// ---------------------------------------------------------------------------
// Event queue
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    wait: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

/// `GET /v2/events?cursor=&wait=&limit=`: acknowledge up to `cursor`, then
/// answer at once if events (or a gap) are waiting, else hold up to `wait`
/// seconds (default 30, at most 55; `0` = plain poll).
pub async fn events(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    Query(q): Query<EventsQuery>,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    let cursor = match q.cursor.as_deref().filter(|c| !c.is_empty()) {
        None => 0,
        Some(c) => c
            .parse::<u64>()
            .ok()
            .filter(|c| *c <= MAX_CURSOR)
            .ok_or_else(|| CoreError::BadRequest("invalid cursor".into()))?,
    };
    let wait = Duration::from_secs(q.wait.unwrap_or(DEFAULT_WAIT_S).min(MAX_WAIT_S));
    let limit = q
        .limit
        .unwrap_or(MAX_EVENTS_PER_READ)
        .clamp(1, MAX_EVENTS_PER_READ);
    let deadline = tokio::time::Instant::now() + wait;
    let key = seat.key();
    loop {
        let notify = st.github.waiters.subscribe(&key);
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let r = st.github.store().read(&seat, cursor, limit, st.now())?;
        let now = tokio::time::Instant::now();
        if !r.events.is_empty() || r.gap_seq != 0 || now >= deadline {
            let mut next = cursor.max(r.gap_seq);
            let mut events = Vec::with_capacity(r.events.len());
            for q in r.events {
                next = next.max(q.seq);
                match serde_json::from_str::<GitHubEvent>(&q.payload) {
                    Ok(mut e) => {
                        e.seq = q.seq.to_string();
                        events.push(e);
                    }
                    // Our own payload; skip it rather than block the queue.
                    Err(_) => tracing::warn!("unreadable queued github event skipped"),
                }
            }
            return Ok(Json(EventsResponse {
                events,
                cursor: next.to_string(),
                gap: r.gap_seq != 0,
            })
            .into_response());
        }
        let sleep = POLL_EVERY.min(deadline - now);
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(sleep) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_round_trip_and_tolerate_typing() {
        for _ in 0..200 {
            let t = new_ticket();
            assert_eq!(t.len(), 11);
            let c = normalize_ticket(&t).expect("valid");
            assert_eq!(normalize_ticket(&t.to_lowercase()), Some(c.clone()));
            assert_eq!(normalize_ticket(&t.replace('-', " ")), Some(c));
        }
        assert_eq!(
            normalize_ticket("ABCDE-FGHJO"),
            normalize_ticket("abcde fghj0")
        );
        assert_eq!(
            normalize_ticket("ABCDE-FGHJU"),
            None,
            "U is not in the alphabet"
        );
        assert_eq!(normalize_ticket("ABCDE"), None);
    }
}
