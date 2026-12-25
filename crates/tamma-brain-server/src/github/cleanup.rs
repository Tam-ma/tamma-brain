//! Clean-up of installation links: those no Desktop uses any more, and
//! those GitHub no longer knows (the uninstall notice never arrived, or a
//! restore brought them back). See `docs/GITHUB-APP.md`, "Clean-up".
//!
//! Reports are counts and ages only, never ids.

use tamma_brain_core::{github::GitHubStore, CoreResult};

use super::{client::InstallationRepos, GitHubSettings};

/// What a clean-up may do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Count what it would remove; remove nothing.
    #[default]
    Report,
    Remove,
}

impl Mode {
    /// `GH_LINK_CLEANUP`: `remove`, or `report` (the default).
    pub fn parse(v: Option<&str>) -> Result<Self, String> {
        match v.map(str::trim) {
            None | Some("" | "report") => Ok(Self::Report),
            Some("remove") => Ok(Self::Remove),
            Some(_) => Err("GH_LINK_CLEANUP must be report or remove".into()),
        }
    }
}

/// Counts of one clean-up. With [`Mode::Report`] the first group says what
/// would be removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    pub links: usize,
    /// Links nobody used for 30 days.
    pub idle: usize,
    /// Links to installations GitHub no longer knows.
    pub gone: usize,
    /// Repo numbers in links that are no longer in the installation.
    pub repos_gone: usize,
    /// Links GitHub was not (or could not be) asked about.
    pub unchecked: usize,
    /// Links removed (0 with [`Mode::Report`]).
    pub removed: usize,
    /// Days since each link was last used, longest first.
    pub unused_days: Vec<u64>,
}

/// Check every link, and with [`Mode::Remove`] remove what is idle or gone.
/// A failed GitHub call removes nothing.
pub async fn check_links(s: &GitHubSettings, now_ms: u64, mode: Mode) -> CoreResult<Report> {
    let store: &dyn GitHubStore = s.store.as_ref();
    let mut uses = store.link_uses(now_ms)?;
    let mut r = Report {
        links: uses.len(),
        unused_days: uses
            .iter()
            .map(|u| now_ms.saturating_sub(u.last_used_ms) / 86_400_000)
            .collect(),
        ..Report::default()
    };
    r.unused_days.sort_unstable_by(|a, b| b.cmp(a));
    let mut kept = Vec::new();
    for u in uses.drain(..) {
        if !u.is_idle(now_ms) {
            kept.push(u);
            continue;
        }
        r.idle += 1;
        if mode == Mode::Remove && store.remove_unused_link(&u)? {
            r.removed += 1;
        }
    }

    let asks = can_ask(s, now_ms).await;
    // Sorted by installation, so each is asked about once.
    for links in kept.chunk_by(|a, b| a.installation_id == b.installation_id) {
        let inst = links[0].installation_id;
        let jwt = if asks { app_jwt(s, now_ms) } else { None };
        let Some(jwt) = jwt else {
            r.unchecked += links.len();
            continue;
        };
        match s.client.installation_repos(&jwt, inst).await {
            Ok(InstallationRepos::Gone) => {
                r.gone += links.len();
                if mode == Mode::Remove {
                    store.remove_installation(inst)?;
                    r.removed += links.len();
                }
            }
            Ok(InstallationRepos::Has(there)) => {
                let mut left: Vec<u64> = store
                    .installation_links(inst)?
                    .into_iter()
                    .flat_map(|l| l.repo_ids)
                    .filter(|id| there.binary_search(id).is_err())
                    .collect();
                left.sort_unstable();
                left.dedup();
                r.repos_gone += left.len();
                if mode == Mode::Remove && !left.is_empty() {
                    store.remove_repos(inst, &left)?;
                }
            }
            Ok(InstallationRepos::TooMany) => r.unchecked += links.len(),
            Err(e) => {
                // A suspended installation answers 403: it still exists.
                tracing::warn!(error = %e, "github link check failed");
                r.unchecked += links.len();
            }
        }
    }
    Ok(r)
}

fn app_jwt(s: &GitHubSettings, now_ms: u64) -> Option<String> {
    s.private_key.as_ref()?.jwt(s.app_id?, now_ms).ok()
}

/// Whether GitHub's "no such installation" can be believed: the key must be
/// this app's. Another app's key would get that answer for every
/// installation.
async fn can_ask(s: &GitHubSettings, now_ms: u64) -> bool {
    let (Some(jwt), Some(ours)) = (app_jwt(s, now_ms), s.client_id.as_deref()) else {
        return false;
    };
    match s.client.app(&jwt).await {
        Ok(a) if a.client_id.as_deref() == Some(ours) => true,
        Ok(_) => {
            tracing::error!(
                "GH_APP_ID and GH_APP_CLIENT_ID are not the same app; links not checked"
            );
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "github app check failed; links not checked");
            false
        }
    }
}
