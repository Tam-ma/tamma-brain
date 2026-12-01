//! HTTP handlers of the GitHub App endpoints.
//!
//! Privacy rules for the webhook: the signature is checked over the raw
//! bytes before anything parses them; the body is reduced to ids in memory
//! and dropped; no log line, error value or response names anything from
//! it. The HTTP trace span records method and path only (see
//! `routes::build_router`).

use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use tamma_brain_core::{
    github::{InstallationLink, SeatRef, STATE_TTL_MS},
    util::{b64e, sha256},
    CoreError,
};
use tamma_brain_protocol::{
    github::{
        BindingRequest, BindingResponse, EventsResponse, GitHubEvent, InstallResponse,
        InstallationsResponse, DEFAULT_WAIT_S, MAX_EVENTS_PER_READ, MAX_WAIT_S,
    },
    ErrorCode,
};

use crate::{
    error::ApiError,
    extract::{Authed, WireJson},
    state::AppState,
};

use super::reduce::{is_handled, reduce};

/// GitHub caps webhook payloads at 25 MB.
pub const MAX_WEBHOOK_BYTES: usize = 25 * 1024 * 1024;
/// How often a long-poll re-reads the shared queue, for events queued on
/// another replica.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Largest cursor accepted (sequence numbers stay below 2^53).
const MAX_CURSOR: u64 = 1 << 53;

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

/// Constant-time check of `X-Hub-Signature-256: sha256=<hex>` against every
/// configured secret.
pub fn signature_ok(secrets: &[super::client::Secret], header: Option<&str>, body: &[u8]) -> bool {
    let Some(sig) = header
        .and_then(|h| h.strip_prefix("sha256="))
        .and_then(|h| hex::decode(h).ok())
        .filter(|s| s.len() == 32)
    else {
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

/// `POST /v2/github/webhook`.
pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let gh = &st.github;
    if gh.settings.webhook_secrets.is_empty() {
        return unavailable("the GitHub webhook").into_response();
    }
    if !signature_ok(
        &gh.settings.webhook_secrets,
        header(&headers, "x-hub-signature-256"),
        &body,
    ) {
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
    if event == "ping" {
        return ack(StatusCode::OK, "pong");
    }
    if !is_handled(event) {
        return ack(StatusCode::ACCEPTED, "ignored");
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
// Install + callback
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
            s.client.app_slug(&jwt).await.map_err(|e| {
                tracing::warn!(error = %e, "github app slug lookup failed");
                github_down()
            })
        })
        .await
        .cloned()
}

/// `GET /v2/github/install`: mint a single-use `state` bound to the seat
/// and send the user to GitHub's install page.
pub async fn install(
    State(st): State<AppState>,
    Authed(ctx): Authed,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let s = &st.github.settings;
    if s.client_id.is_none() || s.client_secret.is_none() {
        return Err(unavailable("the GitHub app"));
    }
    let slug = slug(&st).await?;
    let seat = seat_of(&ctx)?;
    let now = st.now();
    let state = b64e(&rand::random::<[u8; 32]>());
    st.github
        .store()
        .put_state(&sha256(&[state.as_bytes()]), &seat, now)?;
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

/// A plain page with no scripts, no external resources and no referrer
/// (the callback URL carries the `code` and `state`).
fn page(status: StatusCode, title: &str, text: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{title}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;\
margin:15vh auto;padding:0 1rem;color:#1f2328;background:#fff}}\
@media (prefers-color-scheme:dark){{body{{color:#e6edf3;background:#0d1117}}}}</style>\
</head><body><h1>{title}</h1><p>{text}</p></body></html>"
    );
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    r
}

fn failed(status: StatusCode, why: &str) -> Response {
    page(
        status,
        "Couldn't confirm this installation",
        &format!("{why} Return to Tamma Desktop and try again."),
    )
}

/// Exchange `code`, check the user can access `installation_id`, read the
/// user's numeric id, and revoke the token whatever the outcome. `Ok(None)`:
/// the user cannot access the installation. `Err`: a page to show.
async fn verify_user(
    st: &AppState,
    client_id: &str,
    client_secret: &super::client::Secret,
    code: Option<&str>,
    installation_id: u64,
) -> Result<Option<u64>, Box<Response>> {
    let s = &st.github.settings;
    let Some(code) = code.filter(|c| (1..=256).contains(&c.len())) else {
        return Err(Box::new(failed(
            StatusCode::BAD_REQUEST,
            "GitHub did not send an authorization code.",
        )));
    };
    let token = match s.client.exchange_code(client_id, client_secret, code).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "github callback: code exchange failed");
            return Err(Box::new(failed(
                StatusCode::BAD_GATEWAY,
                "GitHub did not accept the authorization.",
            )));
        }
    };
    let checked = async {
        if !s
            .client
            .user_has_installation(&token, installation_id)
            .await?
        {
            return Ok(None);
        }
        s.client.user_id(&token).await.map(Some)
    }
    .await;
    // The token has done its job: revoke it whatever the outcome.
    if let Err(e) = s
        .client
        .revoke_user_token(client_id, client_secret, &token)
        .await
    {
        tracing::warn!(error = %e, "github callback: user token not revoked (it expires in 8 hours)");
    }
    drop(token);
    checked.map_err(|e| {
        tracing::warn!(error = %e, "github callback: installation check failed");
        Box::new(failed(
            StatusCode::BAD_GATEWAY,
            "GitHub could not be reached.",
        ))
    })
}

fn start_from_desktop(status: StatusCode) -> Response {
    page(
        status,
        "Connect from Tamma Desktop",
        "To connect GitHub, start from Tamma Desktop: open Settings, then Connect GitHub.",
    )
}

/// `GET /v2/github/callback`: verify `state`, prove through GitHub that the
/// user can access the installation, link it to the seat's tenant, then
/// revoke the user token.
///
/// `setup_action=update` without a `state` ("Redirect on update", after the
/// user changed the installation's repos on GitHub): re-verify the user the
/// same way and, if the installation is already linked to a tenant **by that
/// same GitHub user**, refresh that link and show "Updated". It never links
/// anything new: that needs a `state` from `/install`. Repo changes
/// themselves arrive through the `installation_repositories` webhook.
pub async fn callback(State(st): State<AppState>, Query(q): Query<CallbackQuery>) -> Response {
    let s = &st.github.settings;
    let (Some(client_id), Some(client_secret)) = (s.client_id.as_deref(), s.client_secret.as_ref())
    else {
        return failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "The Tamma Desktop app is not ready yet.",
        );
    };
    let now = st.now();
    let installation_id = q
        .installation_id
        .as_deref()
        .and_then(|i| i.parse::<u64>().ok());
    let state = q.state.as_deref().filter(|s| !s.is_empty());
    if state.is_none() && q.setup_action.as_deref() == Some("update") {
        let Some(installation_id) = installation_id else {
            return start_from_desktop(StatusCode::BAD_REQUEST);
        };
        return updated(
            &st,
            client_id,
            client_secret,
            q.code.as_deref(),
            installation_id,
            now,
        )
        .await;
    }
    let Some(state) = state.filter(|s| s.len() <= 128) else {
        return start_from_desktop(StatusCode::BAD_REQUEST);
    };
    let seat = match st
        .github
        .store()
        .take_state(&sha256(&[state.as_bytes()]), now)
    {
        Ok(Some(seat)) => seat,
        Ok(None) => {
            return failed(
                StatusCode::BAD_REQUEST,
                "This link has expired or was already used.",
            )
        }
        Err(_) => {
            return failed(
                StatusCode::SERVICE_UNAVAILABLE,
                "Tamma AI is unavailable right now.",
            )
        }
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
    let github_user_id = match verify_user(
        &st,
        client_id,
        client_secret,
        q.code.as_deref(),
        installation_id,
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            tracing::warn!("github install: user cannot access the installation; not linked");
            return failed(
                StatusCode::FORBIDDEN,
                "Your GitHub account does not have access to that installation.",
            );
        }
        Err(page) => return *page,
    };
    let link = InstallationLink {
        seat,
        github_user_id,
        linked_at_ms: now,
    };
    if st
        .github
        .store()
        .link_installation(installation_id, &link)
        .is_err()
    {
        return failed(
            StatusCode::SERVICE_UNAVAILABLE,
            "Tamma AI is unavailable right now.",
        );
    }
    tracing::info!("github installation linked");
    page(
        StatusCode::OK,
        "GitHub connected",
        "Tamma Desktop can now receive notifications for the repositories you open. \
         You can close this page.",
    )
}

/// The `setup_action=update` redirect (no `state`).
async fn updated(
    st: &AppState,
    client_id: &str,
    client_secret: &super::client::Secret,
    code: Option<&str>,
    installation_id: u64,
    now: u64,
) -> Response {
    if code.is_none() {
        return start_from_desktop(StatusCode::BAD_REQUEST);
    }
    let github_user_id =
        match verify_user(st, client_id, client_secret, code, installation_id).await {
            Ok(Some(id)) => id,
            Ok(None) => return start_from_desktop(StatusCode::FORBIDDEN),
            Err(page) => return *page,
        };
    let store = st.github.store();
    let links = match store.installation_links(installation_id) {
        Ok(l) => l,
        Err(_) => {
            return failed(
                StatusCode::SERVICE_UNAVAILABLE,
                "Tamma AI is unavailable right now.",
            )
        }
    };
    // Only a link this same GitHub user made; never a new one.
    let mine: Vec<_> = links
        .into_iter()
        .filter(|l| l.github_user_id == github_user_id)
        .collect();
    if mine.is_empty() {
        return start_from_desktop(StatusCode::OK);
    }
    for l in mine {
        let refreshed = InstallationLink {
            linked_at_ms: now,
            ..l
        };
        if store
            .link_installation(installation_id, &refreshed)
            .is_err()
        {
            return failed(
                StatusCode::SERVICE_UNAVAILABLE,
                "Tamma AI is unavailable right now.",
            );
        }
    }
    tracing::info!("github installation update confirmed");
    page(
        StatusCode::OK,
        "Updated",
        "Tamma Desktop will pick up the repository changes. You can close this page.",
    )
}

// ---------------------------------------------------------------------------
// Bindings
// ---------------------------------------------------------------------------

/// `POST /v2/github/bindings`: bind (or renew) a repo of a linked
/// installation to the calling seat, after GitHub confirms the repo is in
/// the installation.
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

/// `GET /v2/github/installations`: installations linked to the caller's
/// tenant, so Desktop can bind repos after the browser flow (it never sees
/// the callback).
pub async fn installations(
    State(st): State<AppState>,
    Authed(ctx): Authed,
) -> Result<Response, ApiError> {
    let seat = seat_of(&ctx)?;
    let installation_ids = st.github.store().tenant_installations(&seat.tenant_id)?;
    Ok(Json(InstallationsResponse { installation_ids }).into_response())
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
