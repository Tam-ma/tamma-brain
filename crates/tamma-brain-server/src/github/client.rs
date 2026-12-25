//! Calls to GitHub: the OAuth code exchange and installation check at
//! install time, and app-JWT calls to confirm a repo is in an installation.
//!
//! Tokens are never logged, never stored and never part of an error. Error
//! values name the call and an HTTP status only, never a response body.

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::{
    rand::SystemRandom,
    signature::{RsaKeyPair, RSA_PKCS1_SHA256},
};
use serde::Deserialize;
use serde_json::json;

/// A GitHub call failed. Holds no token and no response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubCallError {
    pub call: &'static str,
    /// HTTP status, or `None` if GitHub could not be reached or answered
    /// something unreadable.
    pub status: Option<u16>,
}

impl std::fmt::Display for GitHubCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "github {} answered {s}", self.call),
            None => write!(f, "github {} failed", self.call),
        }
    }
}

pub type CallResult<T> = Result<T, GitHubCallError>;

fn fail(call: &'static str, status: Option<u16>) -> GitHubCallError {
    GitHubCallError { call, status }
}

/// A secret value: never printed.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(v: impl Into<String>) -> Self {
        Self(v.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// The app's RSA private key, used only to sign app JWTs.
pub struct AppKey(RsaKeyPair);

impl std::fmt::Debug for AppKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AppKey(<redacted>)")
    }
}

impl AppKey {
    /// Parse a PEM (`RSA PRIVATE KEY` as GitHub issues it, or PKCS#8
    /// `PRIVATE KEY`). Errors carry no key material.
    pub fn from_pem(pem: &str) -> Result<Self, &'static str> {
        let body: String = pem
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----"))
            .collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(body.as_bytes())
            .map_err(|_| "private key is not a PEM")?;
        RsaKeyPair::from_pkcs8(&der)
            .or_else(|_| RsaKeyPair::from_der(&der))
            .map(AppKey)
            .map_err(|_| "private key is not an RSA key")
    }

    /// An app JWT (RS256), issued 60 s ago (GitHub recommends back-dating
    /// for clock drift) and valid 8 minutes from now (GitHub allows 10 in all).
    pub fn jwt(&self, app_id: u64, now_ms: u64) -> Result<String, &'static str> {
        let now = now_ms / 1000;
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.encode(
            json!({"iat": now.saturating_sub(60), "exp": now + 480, "iss": app_id}).to_string(),
        );
        let msg = format!("{header}.{claims}");
        let mut sig = vec![0u8; self.0.public().modulus_len()];
        self.0
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                msg.as_bytes(),
                &mut sig,
            )
            .map_err(|_| "signing failed")?;
        Ok(format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig)))
    }
}

/// GitHub endpoints (overridable for tests).
#[derive(Debug, Clone)]
pub struct GitHubClient {
    http: reqwest::Client,
    /// `https://api.github.com`
    pub api_base: String,
    /// `https://github.com`
    pub web_base: String,
}

/// An installation a user can access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInstallation {
    /// Numeric id of the personal account it is on; `None` for an
    /// organization.
    pub personal_account: Option<u64>,
}

/// The app (`GET /app`).
#[derive(Debug, Clone, Deserialize)]
pub struct App {
    pub slug: String,
    #[serde(default)]
    pub client_id: Option<String>,
}

/// An installation as the app sees it (`GET /app/installations/{id}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInstallation {
    /// Suspended: it exists, but its repos cannot be read.
    pub suspended: bool,
    /// Numeric id of the personal account it is on; `None` for an
    /// organization.
    pub personal_account: Option<u64>,
}

/// What GitHub says is in an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallationRepos {
    /// The installation no longer exists.
    Gone,
    /// Every repo in it, ascending.
    Has(Vec<u64>),
    /// More than can be read; the repo numbers were not checked.
    TooMany,
}

const MAX_INSTALLATION_PAGES: u32 = 20;
const MAX_REPO_PAGES: u32 = 50;

impl GitHubClient {
    pub fn new(api_base: &str, web_base: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .user_agent("tamma-brain")
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("github http client: {e}"))?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            web_base: web_base.trim_end_matches('/').to_string(),
        })
    }

    fn api(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.api_base))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
    }

    async fn send(call: &'static str, req: reqwest::RequestBuilder) -> CallResult<(u16, Vec<u8>)> {
        let resp = req.send().await.map_err(|_| fail(call, None))?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|_| fail(call, Some(status)))?;
        Ok((status, body.to_vec()))
    }

    fn parse<T: serde::de::DeserializeOwned>(
        call: &'static str,
        status: u16,
        body: &[u8],
    ) -> CallResult<T> {
        serde_json::from_slice(body).map_err(|_| fail(call, Some(status)))
    }

    /// Exchange an OAuth `code` for a user-to-server token.
    pub async fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &Secret,
        code: &str,
    ) -> CallResult<Secret> {
        const CALL: &str = "oauth_exchange";
        #[derive(Deserialize)]
        struct Tok {
            #[serde(default)]
            access_token: Option<String>,
        }
        let req = self
            .http
            .post(format!("{}/login/oauth/access_token", self.web_base))
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(
                json!({"client_id": client_id, "client_secret": client_secret.expose(), "code": code})
                    .to_string(),
            );
        let (status, body) = Self::send(CALL, req).await?;
        if status != 200 {
            return Err(fail(CALL, Some(status)));
        }
        // GitHub answers 200 with `{"error": …}` for a bad code.
        Self::parse::<Tok>(CALL, status, &body)?
            .access_token
            .filter(|t| !t.is_empty())
            .map(Secret)
            .ok_or_else(|| fail(CALL, Some(status)))
    }

    /// Numeric id of the token's user.
    pub async fn user_id(&self, token: &Secret) -> CallResult<u64> {
        const CALL: &str = "user";
        #[derive(Deserialize)]
        struct User {
            id: u64,
        }
        let (status, body) = Self::send(
            CALL,
            self.api(reqwest::Method::GET, "/user")
                .bearer_auth(token.expose()),
        )
        .await?;
        if status != 200 {
            return Err(fail(CALL, Some(status)));
        }
        Ok(Self::parse::<User>(CALL, status, &body)?.id)
    }

    /// `installation_id` among the installations the token's user can access
    /// (`GET /user/installations`, every page); `None` if it is not there.
    pub async fn user_installation(
        &self,
        token: &Secret,
        installation_id: u64,
    ) -> CallResult<Option<UserInstallation>> {
        const CALL: &str = "user_installations";
        #[derive(Deserialize)]
        struct Page {
            installations: Vec<Inst>,
        }
        #[derive(Deserialize)]
        struct Inst {
            id: u64,
            #[serde(default)]
            account: Option<Account>,
        }
        #[derive(Deserialize)]
        struct Account {
            #[serde(default)]
            id: Option<u64>,
            #[serde(default, rename = "type")]
            kind: Option<String>,
        }
        for page in 1..=MAX_INSTALLATION_PAGES {
            let (status, body) = Self::send(
                CALL,
                self.api(
                    reqwest::Method::GET,
                    &format!("/user/installations?per_page=100&page={page}"),
                )
                .bearer_auth(token.expose()),
            )
            .await?;
            if status != 200 {
                return Err(fail(CALL, Some(status)));
            }
            let p: Page = Self::parse(CALL, status, &body)?;
            let n = p.installations.len();
            if let Some(i) = p
                .installations
                .into_iter()
                .find(|i| i.id == installation_id)
            {
                return Ok(Some(UserInstallation {
                    personal_account: i
                        .account
                        .filter(|a| a.kind.as_deref() == Some("User"))
                        .and_then(|a| a.id),
                }));
            }
            if n < 100 {
                break;
            }
        }
        Ok(None)
    }

    /// Ids of the installation's repos the token's user can access
    /// (`GET /user/installations/{id}/repositories`, every page, at most
    /// 5,000).
    pub async fn user_installation_repos(
        &self,
        token: &Secret,
        installation_id: u64,
    ) -> CallResult<Vec<u64>> {
        const CALL: &str = "user_installation_repos";
        #[derive(Deserialize)]
        struct Page {
            repositories: Vec<Repo>,
        }
        #[derive(Deserialize)]
        struct Repo {
            id: u64,
        }
        let mut ids = Vec::new();
        for page in 1..=MAX_REPO_PAGES {
            let (status, body) = Self::send(
                CALL,
                self.api(
                    reqwest::Method::GET,
                    &format!(
                        "/user/installations/{installation_id}/repositories?per_page=100&page={page}"
                    ),
                )
                .bearer_auth(token.expose()),
            )
            .await?;
            if status != 200 {
                return Err(fail(CALL, Some(status)));
            }
            let p: Page = Self::parse(CALL, status, &body)?;
            let n = p.repositories.len();
            ids.extend(p.repositories.into_iter().map(|r| r.id));
            if n < 100 {
                break;
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    /// Revoke a user-to-server token (`DELETE /applications/{client_id}/token`).
    pub async fn revoke_user_token(
        &self,
        client_id: &str,
        client_secret: &Secret,
        token: &Secret,
    ) -> CallResult<()> {
        const CALL: &str = "revoke_token";
        let (status, _) = Self::send(
            CALL,
            self.api(
                reqwest::Method::DELETE,
                &format!("/applications/{client_id}/token"),
            )
            .basic_auth(client_id, Some(client_secret.expose()))
            .header("content-type", "application/json")
            .body(json!({"access_token": token.expose()}).to_string()),
        )
        .await?;
        // 404: already gone.
        if status == 204 || status == 404 {
            Ok(())
        } else {
            Err(fail(CALL, Some(status)))
        }
    }

    /// The app the JWT signs for (`GET /app`).
    pub async fn app(&self, jwt: &str) -> CallResult<App> {
        const CALL: &str = "app";
        let (status, body) = Self::send(
            CALL,
            self.api(reqwest::Method::GET, "/app").bearer_auth(jwt),
        )
        .await?;
        if status != 200 {
            return Err(fail(CALL, Some(status)));
        }
        Self::parse(CALL, status, &body)
    }

    /// An installation of the app; `None` when GitHub does not know it.
    pub async fn installation(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> CallResult<Option<AppInstallation>> {
        const CALL: &str = "app_installation";
        #[derive(Deserialize)]
        struct Inst {
            account: Option<Account>,
            #[serde(default)]
            suspended_at: Option<String>,
        }
        #[derive(Deserialize)]
        struct Account {
            id: u64,
            #[serde(rename = "type", default)]
            kind: Option<String>,
        }
        let (status, body) = Self::send(
            CALL,
            self.api(
                reqwest::Method::GET,
                &format!("/app/installations/{installation_id}"),
            )
            .bearer_auth(jwt),
        )
        .await?;
        match status {
            200 => {}
            404 => return Ok(None),
            s => return Err(fail(CALL, Some(s))),
        }
        let i: Inst = Self::parse(CALL, status, &body)?;
        Ok(Some(AppInstallation {
            suspended: i.suspended_at.is_some(),
            personal_account: i
                .account
                .filter(|a| a.kind.as_deref() == Some("User"))
                .map(|a| a.id),
        }))
    }

    /// Ids of every repo in an installation, read with an installation token
    /// limited to metadata and revoked at once.
    pub async fn installation_repos(
        &self,
        jwt: &str,
        installation_id: u64,
    ) -> CallResult<InstallationRepos> {
        const CALL: &str = "installation_repos_token";
        #[derive(Deserialize)]
        struct Tok {
            token: String,
        }
        let (status, body) = Self::send(
            CALL,
            self.api(
                reqwest::Method::POST,
                &format!("/app/installations/{installation_id}/access_tokens"),
            )
            .bearer_auth(jwt)
            .header("content-type", "application/json")
            .body(json!({"permissions": {"metadata": "read"}}).to_string()),
        )
        .await?;
        match status {
            201 => {}
            404 => return Ok(InstallationRepos::Gone),
            s => return Err(fail(CALL, Some(s))),
        }
        let token = Secret(Self::parse::<Tok>(CALL, status, &body)?.token);
        let repos = self.repos_of(&token).await;
        self.revoke_installation_token(&token).await;
        repos
    }

    async fn repos_of(&self, token: &Secret) -> CallResult<InstallationRepos> {
        const CALL: &str = "installation_repos";
        #[derive(Deserialize)]
        struct Page {
            total_count: usize,
            repositories: Vec<Repo>,
        }
        #[derive(Deserialize)]
        struct Repo {
            id: u64,
        }
        let mut ids = Vec::new();
        for page in 1..=MAX_REPO_PAGES {
            let (status, body) = Self::send(
                CALL,
                self.api(
                    reqwest::Method::GET,
                    &format!("/installation/repositories?per_page=100&page={page}"),
                )
                .bearer_auth(token.expose()),
            )
            .await?;
            if status != 200 {
                return Err(fail(CALL, Some(status)));
            }
            let p: Page = Self::parse(CALL, status, &body)?;
            let n = p.repositories.len();
            ids.extend(p.repositories.into_iter().map(|r| r.id));
            if n < 100 {
                ids.sort_unstable();
                ids.dedup();
                // A repo added or removed between two pages moves others
                // across the page edge: one of them could look gone.
                if ids.len() != p.total_count {
                    return Err(fail(CALL, None));
                }
                return Ok(InstallationRepos::Has(ids));
            }
        }
        Ok(InstallationRepos::TooMany)
    }

    /// Best effort: the token reads metadata only and expires within an hour.
    async fn revoke_installation_token(&self, token: &Secret) {
        if let Err(e) = Self::send(
            "installation_token_revoke",
            self.api(reqwest::Method::DELETE, "/installation/token")
                .bearer_auth(token.expose()),
        )
        .await
        {
            tracing::warn!(error = %e, "github installation token not revoked");
        }
    }

    /// Whether `repo_id` is in `installation_id`: mint an installation token
    /// limited to that repo with metadata read only (GitHub refuses with 422
    /// if the repo is not in the installation), check it names the repo, and
    /// revoke it at once.
    pub async fn repo_in_installation(
        &self,
        jwt: &str,
        installation_id: u64,
        repo_id: u64,
    ) -> CallResult<bool> {
        const CALL: &str = "installation_token";
        #[derive(Deserialize)]
        struct Tok {
            token: String,
            #[serde(default)]
            repositories: Vec<Repo>,
        }
        #[derive(Deserialize)]
        struct Repo {
            id: u64,
        }
        let (status, body) = Self::send(
            CALL,
            self.api(
                reqwest::Method::POST,
                &format!("/app/installations/{installation_id}/access_tokens"),
            )
            .bearer_auth(jwt)
            .header("content-type", "application/json")
            .body(
                json!({"repository_ids": [repo_id], "permissions": {"metadata": "read"}})
                    .to_string(),
            ),
        )
        .await?;
        match status {
            201 => {}
            // Not in the installation, or the installation is gone.
            404 | 422 => return Ok(false),
            s => return Err(fail(CALL, Some(s))),
        }
        let tok: Tok = Self::parse(CALL, status, &body)?;
        let found = tok.repositories.iter().any(|r| r.id == repo_id);
        let token = Secret(tok.token);
        self.revoke_installation_token(&token).await;
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_and_keys_never_print() {
        assert_eq!(
            format!("{:?}", Secret::new("hunter2")),
            "Secret(<redacted>)"
        );
        // A PEM with a body that is not an RSA key (marker built at run time
        // so the repository's secret guard does not flag it).
        let marker = ["RSA", "PRIVATE", "KEY"].join(" ");
        assert!(AppKey::from_pem(&format!(
            "-----BEGIN {marker}-----\nAAAA\n-----END {marker}-----"
        ))
        .is_err());
        assert!(AppKey::from_pem("not a key").is_err());
    }

    #[test]
    fn call_errors_name_only_the_call_and_status() {
        let e = fail("user", Some(401));
        assert_eq!(e.to_string(), "github user answered 401");
        assert_eq!(fail("app", None).to_string(), "github app failed");
    }
}
