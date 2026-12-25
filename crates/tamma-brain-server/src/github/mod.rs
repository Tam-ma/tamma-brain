//! The Tamma Desktop GitHub App: webhook receiver, install flow, repo
//! bindings and the per-seat event queue (see
//! [`tamma_brain_protocol::github`] and `docs/GITHUB-APP.md`).
//!
//! # Configuration (fail closed)
//!
//! | Variable | Needed by |
//! |---|---|
//! | `GH_APP_WEBHOOK_SECRET` (+ optional `GH_APP_WEBHOOK_SECRET_PREVIOUS` during a rotation) | webhook |
//! | `GH_APP_CLIENT_ID`, `GH_APP_CLIENT_SECRET` | callback |
//! | `GH_APP_ID`, `GH_APP_PRIVATE_KEY` | bindings, and the install URL when `GH_APP_SLUG` is unset |
//! | `GH_LINK_CLEANUP` (optional: `report` (default) or `remove`) | the daily clean-up of links nobody uses or GitHub no longer knows |
//! | `GH_APP_SLUG` (optional) | install URL; otherwise read once from `GET /app` |
//!
//! Each endpoint answers `503` while what it needs is missing, so the
//! gateway can be deployed before the app exists. A secret value may be
//! given as `base64:<standard base64>` (the deploy workflow does this so a
//! PEM's newlines survive the `.env` file). A set but unreadable private key
//! is logged and treated as missing; it never stops the gateway.

pub mod cleanup;
pub mod client;
pub mod reduce;
pub mod routes;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use base64::Engine as _;
use tamma_brain_core::github::{GitHubStore, InMemoryGitHubStore};
use tokio::sync::Notify;

use client::{AppKey, GitHubClient, Secret};

/// Everything the GitHub App endpoints need. Secrets never print.
pub struct GitHubSettings {
    /// Current webhook secret first, then the previous one (rotation).
    pub webhook_secrets: Vec<Secret>,
    pub app_id: Option<u64>,
    pub client_id: Option<String>,
    pub client_secret: Option<Secret>,
    pub private_key: Option<AppKey>,
    pub slug: Option<String>,
    pub client: GitHubClient,
    pub store: Arc<dyn GitHubStore>,
    /// Whether the daily clean-up removes links or only counts them.
    pub cleanup: cleanup::Mode,
}

impl std::fmt::Debug for GitHubSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubSettings")
            .field("webhook", &!self.webhook_secrets.is_empty())
            .field("app_id", &self.app_id)
            .field("oauth", &self.client_secret.is_some())
            .field("private_key", &self.private_key.is_some())
            .finish_non_exhaustive()
    }
}

impl GitHubSettings {
    /// Nothing configured, in-memory store: every endpoint but the event
    /// queue answers 503.
    pub fn unconfigured() -> Self {
        Self {
            webhook_secrets: Vec::new(),
            app_id: None,
            client_id: None,
            client_secret: None,
            private_key: None,
            slug: None,
            client: GitHubClient::new("https://api.github.com", "https://github.com")
                .unwrap_or_else(|e| panic!("{e}")),
            store: Arc::new(InMemoryGitHubStore::default()),
            cleanup: cleanup::Mode::Report,
        }
    }

    /// Read `GH_APP_*`. `store` is the shared Redis store when configured.
    pub fn from_env(store: Arc<dyn GitHubStore>) -> Result<Self, String> {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let secret = |name: &str| -> Result<Option<String>, String> {
            match var(name) {
                None => Ok(None),
                Some(v) => match v.strip_prefix("base64:") {
                    Some(b) => base64::engine::general_purpose::STANDARD
                        .decode(b.trim())
                        .ok()
                        .and_then(|d| String::from_utf8(d).ok())
                        .map(Some)
                        .ok_or_else(|| format!("{name}: invalid base64: value")),
                    None => Ok(Some(v)),
                },
            }
        };
        let webhook_secrets: Vec<Secret> = [
            secret("GH_APP_WEBHOOK_SECRET")?,
            secret("GH_APP_WEBHOOK_SECRET_PREVIOUS")?,
        ]
        .into_iter()
        .flatten()
        .map(Secret::new)
        .collect();
        let app_id = match var("GH_APP_ID") {
            Some(v) => Some(
                v.parse::<u64>()
                    .map_err(|_| "GH_APP_ID must be the numeric app id".to_string())?,
            ),
            None => None,
        };
        let unreadable = |why: &str| {
            tracing::error!(
                reason = why,
                "GH_APP_PRIVATE_KEY is unreadable; GitHub bindings answer 503"
            );
            None
        };
        let private_key = match secret("GH_APP_PRIVATE_KEY") {
            Ok(Some(pem)) => match AppKey::from_pem(&pem) {
                Ok(k) => Some(k),
                Err(why) => unreadable(why),
            },
            Ok(None) => None,
            Err(_) => unreadable("invalid base64: value"),
        };
        let slug = var("GH_APP_SLUG").filter(|s| {
            s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
        let s = Self {
            webhook_secrets,
            app_id,
            client_id: var("GH_APP_CLIENT_ID"),
            client_secret: secret("GH_APP_CLIENT_SECRET")?.map(Secret::new),
            private_key,
            slug,
            client: GitHubClient::new(
                &var("GH_APP_API_BASE").unwrap_or_else(|| "https://api.github.com".into()),
                &var("GH_APP_WEB_BASE").unwrap_or_else(|| "https://github.com".into()),
            )?,
            store,
            cleanup: cleanup::Mode::parse(var("GH_LINK_CLEANUP").as_deref())?,
        };
        tracing::info!(
            webhook = !s.webhook_secrets.is_empty(),
            oauth = s.client_id.is_some() && s.client_secret.is_some(),
            app_key = s.app_id.is_some() && s.private_key.is_some(),
            "github app configuration"
        );
        Ok(s)
    }
}

/// Wakes long-polls of a seat when this replica queues an event for it.
/// Other replicas' long-polls notice within their poll interval.
#[derive(Default)]
pub struct Waiters {
    map: Mutex<HashMap<String, Weak<Notify>>>,
}

impl Waiters {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Weak<Notify>>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn subscribe(&self, seat_key: &str) -> Arc<Notify> {
        let mut m = self.map();
        if let Some(n) = m.get(seat_key).and_then(Weak::upgrade) {
            return n;
        }
        let n = Arc::new(Notify::new());
        m.insert(seat_key.to_string(), Arc::downgrade(&n));
        n
    }

    pub fn wake(&self, seat_key: &str) {
        if let Some(n) = self.map().get(seat_key).and_then(Weak::upgrade) {
            n.notify_waiters();
        }
    }

    /// Drop entries no long-poll holds any more.
    pub fn purge(&self) -> usize {
        let mut m = self.map();
        let before = m.len();
        m.retain(|_, w| w.strong_count() > 0);
        before - m.len()
    }
}

/// Runtime GitHub App state held by [`crate::AppState`].
pub struct GitHubApp {
    pub settings: GitHubSettings,
    pub waiters: Waiters,
    /// Slug read from `GET /app` (when `GH_APP_SLUG` is unset).
    pub slug_cache: tokio::sync::OnceCell<String>,
    /// Per-replica cap on unauthenticated `state`-less update callbacks
    /// (each may cost a Redis read and a GitHub code exchange).
    pub callback_limiter: tamma_brain_core::limits::RateLimiter,
}

impl GitHubApp {
    pub fn new(settings: GitHubSettings) -> Self {
        Self {
            settings,
            waiters: Waiters::default(),
            slug_cache: tokio::sync::OnceCell::new(),
            callback_limiter: tamma_brain_core::limits::RateLimiter::new(
                tamma_brain_core::limits::RateConfig {
                    burst: 30,
                    per_second: 2.0,
                },
            ),
        }
    }

    pub fn store(&self) -> &dyn GitHubStore {
        self.settings.store.as_ref()
    }
}
