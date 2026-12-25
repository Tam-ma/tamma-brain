//! Loopback fake of GitHub and helpers for the GitHub App tests.
#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
};

use super::{Client, Harness, Options, Resp};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use hmac::{Hmac, Mac};
use rsa::{
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::{EncodePrivateKey, LineEnding},
    signature::Verifier,
    RsaPrivateKey, RsaPublicKey,
};
use serde_json::{json, Value};
use sha2::Sha256;
use tamma_brain_core::github::{GitHubStore, InMemoryGitHubStore};
use tamma_brain_protocol::DPOP_HEADER;
use tamma_brain_server::github::{
    client::{AppKey, GitHubClient, Secret},
    GitHubSettings,
};

pub const WEBHOOK_SECRET: &str = "whsec-test-0123456789abcdef0123456789abcdef";
pub const APP_ID: u64 = 42;
pub const CLIENT_ID: &str = "Iv23test";
pub const CLIENT_SECRET: &str = "client-secret-test";
pub const INSTALLATION: u64 = 1001;
pub const OTHER_INSTALLATION: u64 = 1002;
pub const REPO: u64 = 2001;
pub const REPO_2: u64 = 2002;
pub const USER_TOKEN: &str = "ghu_user_token_test";
pub const GITHUB_USER: u64 = 555;
/// Text that must never leave the webhook handler.
pub const CANARY: &str = "CANARY-7f3a-secret-issue-text";

pub fn rsa_key() -> &'static RsaPrivateKey {
    static KEY: OnceLock<RsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("rsa key"))
}

// ---------------------------------------------------------------------------
// Fake GitHub
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Calls {
    pub revoked_user_tokens: Vec<String>,
    pub installation_tokens: usize,
    pub revoked_installation_tokens: usize,
    pub bad_jwts: usize,
}

#[derive(Clone)]
pub struct Fake {
    pub calls: Arc<Mutex<Calls>>,
    /// Installations the user can access.
    pub user_installations: Arc<Mutex<Vec<u64>>>,
    /// Repos of `INSTALLATION` the user can access.
    pub user_repos: Arc<Mutex<Vec<u64>>>,
    /// The account installations are on: id and type.
    pub account: Arc<Mutex<(u64, &'static str)>>,
    /// Repos in each installation that exists.
    pub installed: Arc<Mutex<std::collections::HashMap<u64, Vec<u64>>>>,
    /// Installations `GET /app/installations/{id}` knows.
    pub known: Arc<Mutex<Vec<u64>>>,
    pub suspended: Arc<Mutex<Vec<u64>>>,
    /// Added to the `total_count` of an installation's repos.
    pub extra_count: Arc<Mutex<usize>>,
    /// The app `GET /app` names.
    pub app_client_id: Arc<Mutex<&'static str>>,
    pub public: RsaPublicKey,
}

pub fn bearer(h: &HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string()
}

impl Fake {
    fn jwt_ok(&self, h: &HeaderMap) -> bool {
        let jwt = bearer(h);
        let parts: Vec<&str> = jwt.split('.').collect();
        let ok = parts.len() == 3 && {
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            let sig = b64.decode(parts[2]).ok();
            let claims: Option<Value> = b64
                .decode(parts[1])
                .ok()
                .and_then(|c| serde_json::from_slice(&c).ok());
            match (sig, claims) {
                (Some(sig), Some(c)) => {
                    let msg = format!("{}.{}", parts[0], parts[1]);
                    Signature::try_from(sig.as_slice()).is_ok_and(|s| {
                        VerifyingKey::<Sha256>::new(self.public.clone())
                            .verify(msg.as_bytes(), &s)
                            .is_ok()
                    }) && c["iss"] == json!(APP_ID)
                        && c["exp"].as_u64() > c["iat"].as_u64()
                }
                _ => false,
            }
        };
        if !ok {
            self.calls.lock().expect("lock").bad_jwts += 1;
        }
        ok
    }
}

pub async fn oauth(Json(b): Json<Value>) -> Json<Value> {
    if b["code"] == "good" && b["client_id"] == CLIENT_ID && b["client_secret"] == CLIENT_SECRET {
        Json(json!({"access_token": USER_TOKEN, "token_type": "bearer"}))
    } else {
        Json(json!({"error": "bad_verification_code"}))
    }
}

pub async fn user(h: HeaderMap) -> Response {
    if bearer(&h) != USER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"id": GITHUB_USER, "login": "octo"})).into_response()
}

pub async fn user_installation_repos(
    State(f): State<Fake>,
    Path(inst): Path<u64>,
    h: HeaderMap,
) -> Response {
    if bearer(&h) != USER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ids = if inst == INSTALLATION {
        f.user_repos.lock().expect("lock").clone()
    } else {
        vec![900]
    };
    Json(json!({"total_count": ids.len(), "repositories": ids.iter().map(|i| json!({"id": i, "name": CANARY})).collect::<Vec<_>>()}))
        .into_response()
}

pub async fn user_installations(State(f): State<Fake>, h: HeaderMap) -> Response {
    if bearer(&h) != USER_TOKEN {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ids = f.user_installations.lock().expect("lock").clone();
    let account = *f.account.lock().expect("lock");
    Json(json!({"total_count": ids.len(), "installations": ids.iter().map(|i| json!({"id": i, "account": {"id": account.0, "type": account.1, "login": CANARY}})).collect::<Vec<_>>()}))
        .into_response()
}

pub async fn revoke_user(State(f): State<Fake>, Json(b): Json<Value>) -> StatusCode {
    f.calls
        .lock()
        .expect("lock")
        .revoked_user_tokens
        .push(b["access_token"].as_str().unwrap_or("").to_string());
    StatusCode::NO_CONTENT
}

pub async fn app(State(f): State<Fake>, h: HeaderMap) -> Response {
    if !f.jwt_ok(&h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let client_id = *f.app_client_id.lock().expect("lock");
    Json(json!({"id": APP_ID, "slug": "tamma-desktop-test", "client_id": client_id}))
        .into_response()
}

pub async fn app_installation(
    State(f): State<Fake>,
    Path(inst): Path<u64>,
    h: HeaderMap,
) -> Response {
    if !f.jwt_ok(&h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !f.known.lock().expect("lock").contains(&inst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (id, kind) = *f.account.lock().expect("lock");
    let suspended = f.suspended.lock().expect("lock").contains(&inst);
    let at = suspended.then_some("2026-01-01T00:00:00Z");
    Json(json!({"id": inst, "account": {"id": id, "type": kind, "login": CANARY}, "suspended_at": at}))
        .into_response()
}

pub async fn access_tokens(
    State(f): State<Fake>,
    Path(inst): Path<u64>,
    h: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if !f.jwt_ok(&h) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    f.calls.lock().expect("lock").installation_tokens += 1;
    if b.get("repository_ids").is_none() {
        // For the clean-up: every repo of the installation.
        if !f.installed.lock().expect("lock").contains_key(&inst) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let token = format!("ghs_all_{inst}");
        return (StatusCode::CREATED, Json(json!({"token": token}))).into_response();
    }
    let repo = b["repository_ids"][0].as_u64().unwrap_or(0);
    if inst == INSTALLATION && (repo == REPO || repo == REPO_2) {
        (
            StatusCode::CREATED,
            Json(json!({"token": "ghs_test", "repositories": [{"id": repo, "name": "x"}]})),
        )
            .into_response()
    } else {
        StatusCode::UNPROCESSABLE_ENTITY.into_response()
    }
}

pub async fn installation_repos(State(f): State<Fake>, h: HeaderMap) -> Response {
    let inst = bearer(&h)
        .strip_prefix("ghs_all_")
        .and_then(|i| i.parse::<u64>().ok());
    let ids = inst.and_then(|i| f.installed.lock().expect("lock").get(&i).cloned());
    match ids {
        Some(ids) => Json(json!({"total_count": ids.len() + *f.extra_count.lock().expect("lock"), "repositories": ids.iter().map(|i| json!({"id": i, "name": CANARY})).collect::<Vec<_>>()}))
            .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

pub async fn revoke_installation(State(f): State<Fake>) -> StatusCode {
    f.calls.lock().expect("lock").revoked_installation_tokens += 1;
    StatusCode::NO_CONTENT
}

pub async fn spawn_fake() -> (Fake, String) {
    let fake = Fake {
        calls: Arc::default(),
        user_installations: Arc::new(Mutex::new(vec![7, INSTALLATION])),
        user_repos: Arc::new(Mutex::new(vec![REPO, REPO_2])),
        account: Arc::new(Mutex::new((77, "Organization"))),
        installed: Arc::new(Mutex::new([(INSTALLATION, vec![REPO, REPO_2])].into())),
        known: Arc::new(Mutex::new(vec![INSTALLATION])),
        suspended: Arc::default(),
        extra_count: Arc::default(),
        app_client_id: Arc::new(Mutex::new(CLIENT_ID)),
        public: RsaPublicKey::from(rsa_key()),
    };
    let app = Router::new()
        .route("/login/oauth/access_token", post(oauth))
        .route("/user", get(user))
        .route("/user/installations", get(user_installations))
        .route(
            "/user/installations/{id}/repositories",
            get(user_installation_repos),
        )
        .route("/applications/{cid}/token", delete(revoke_user))
        .route("/app", get(app))
        .route("/app/installations/{id}", get(app_installation))
        .route("/app/installations/{id}/access_tokens", post(access_tokens))
        .route("/installation/token", delete(revoke_installation))
        .route("/installation/repositories", get(installation_repos))
        .with_state(fake.clone());
    let l = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let addr = l.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    (fake, format!("http://{addr}"))
}

pub fn configured(base: &str, store: Arc<dyn GitHubStore>) -> GitHubSettings {
    let pem = rsa_key().to_pkcs8_pem(LineEnding::LF).expect("pem");
    GitHubSettings {
        webhook_secrets: vec![Secret::new(WEBHOOK_SECRET)],
        app_id: Some(APP_ID),
        client_id: Some(CLIENT_ID.into()),
        client_secret: Some(Secret::new(CLIENT_SECRET)),
        private_key: Some(AppKey::from_pem(&pem).expect("app key")),
        slug: None,
        client: GitHubClient::new(base, base).expect("client"),
        store,
        cleanup: Default::default(),
    }
}

pub async fn harness() -> (Harness, Fake) {
    let (fake, base) = spawn_fake().await;
    let h = Harness::with(Options {
        github: configured(&base, Arc::new(InMemoryGitHubStore::default())),
        ..Options::default()
    });
    (h, fake)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn sign(body: &[u8], secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

pub fn delivery() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub async fn hook(h: &Harness, event: &str, id: &str, body: &Value) -> Resp {
    let raw = body.to_string();
    hook_raw(
        h,
        event,
        id,
        raw.as_bytes(),
        Some(sign(raw.as_bytes(), WEBHOOK_SECRET)),
    )
    .await
}

pub async fn hook_raw(
    h: &Harness,
    event: &str,
    id: &str,
    body: &[u8],
    sig: Option<String>,
) -> Resp {
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/v2/github/webhook")
        .header("content-type", "application/json")
        .header("x-github-event", event)
        .header("x-github-delivery", id);
    if let Some(s) = sig {
        b = b.header("x-hub-signature-256", s);
    }
    h.send(
        b.body(Body::from(Bytes::copy_from_slice(body)))
            .expect("req"),
    )
    .await
}

pub fn issue_event(inst: u64, repo: u64, number: u64) -> Value {
    json!({
        "action": "assigned",
        "installation": {"id": inst, "account": {"login": CANARY}},
        "repository": {"id": repo, "full_name": format!("acme/{CANARY}"), "name": CANARY},
        "sender": {"id": 9, "login": CANARY},
        "assignee": {"id": GITHUB_USER, "login": CANARY},
        "issue": {"number": number, "title": CANARY, "body": format!("{CANARY} body"),
                  "labels": [{"name": CANARY}], "user": {"login": CANARY}},
    })
}

pub async fn seat_get(c: &Client<'_>, path_and_query: &str, accept_json: bool) -> Resp {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    let mut b = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header(DPOP_HEADER, c.proof("GET", path));
    if accept_json {
        b = b.header("accept", "application/json");
    }
    c.h.send(b.body(Body::empty()).expect("req")).await
}

pub async fn seat_delete(c: &Client<'_>, path_and_query: &str) -> Resp {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    c.h.send(
        Request::builder()
            .method(Method::DELETE)
            .uri(path_and_query)
            .header("authorization", format!("Bearer {}", c.bearer))
            .header(DPOP_HEADER, c.proof("DELETE", path))
            .body(Body::empty())
            .expect("req"),
    )
    .await
}

/// Run the install flow for `c`; returns the callback answer.
/// Loopback port the tests pretend Desktop listens on.
pub const PORT: u16 = 45_678;

/// `GET /v2/github/install` (with the loopback port, or without); returns
/// the `state`.
pub async fn start(c: &Client<'_>, port: Option<u16>) -> String {
    let path = match port {
        Some(p) => format!("/v2/github/install?port={p}"),
        None => "/v2/github/install".to_string(),
    };
    let r = seat_get(c, &path, true).await;
    assert_eq!(r.status, StatusCode::OK, "install: {}", r.body);
    let url = r.body["install_url"].as_str().expect("url").to_string();
    assert!(
        url.contains("/apps/tamma-desktop-test/installations/new?state="),
        "{url}"
    );
    url.split("state=").nth(1).expect("state").to_string()
}

/// GitHub's redirect to the callback.
pub async fn callback(h: &Harness, code: &str, installation: u64, state: &str) -> Resp {
    h.get(&format!(
        "/v2/github/callback?code={code}&installation_id={installation}&setup_action=install&state={state}"
    ))
    .await
}

/// The ticket from a callback answer: the loopback redirect's query, or the
/// code on the page.
pub fn ticket_of(r: &Resp) -> Option<String> {
    if let Some(loc) = r.headers.get("location").and_then(|v| v.to_str().ok()) {
        let prefix = format!("http://127.0.0.1:{PORT}/github/linked?ticket=");
        return loc.strip_prefix(&prefix).map(str::to_string);
    }
    let page = String::from_utf8_lossy(&r.raw);
    let start = page.find("<code>")? + 6;
    let end = page[start..].find("</code>")? + start;
    Some(page[start..end].to_string())
}

pub async fn confirm(c: &Client<'_>, ticket: &str) -> Resp {
    c.post("/v2/github/installations", json!({"ticket": ticket}))
        .await
}

/// The whole install flow for `c` through the loopback redirect. Returns
/// the confirmation answer, or the callback answer if it gave no ticket.
pub async fn connect(c: &Client<'_>, code: &str, installation: u64) -> Resp {
    let state = start(c, Some(PORT)).await;
    let r = callback(c.h, code, installation, &state).await;
    match ticket_of(&r) {
        Some(t) => confirm(c, &t).await,
        None => r,
    }
}

pub async fn bind(c: &Client<'_>, inst: u64, repo: u64) -> Resp {
    c.post(
        "/v2/github/bindings",
        json!({"installation_id": inst, "repo_id": repo}),
    )
    .await
}

pub async fn poll(c: &Client<'_>, cursor: &str) -> Resp {
    let r = seat_get(c, &format!("/v2/events?cursor={cursor}&wait=0"), false).await;
    assert_eq!(r.status, StatusCode::OK, "events: {}", r.body);
    r
}

pub fn text(r: &Resp) -> String {
    String::from_utf8_lossy(&r.raw).into_owned()
}
