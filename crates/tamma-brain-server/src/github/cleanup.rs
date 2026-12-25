//! Clean-up of installation links: those no Desktop uses any more, and
//! those GitHub no longer knows (the uninstall notice never arrived, or a
//! restore brought them back). See `docs/GITHUB-APP.md`, "Clean-up".
//!
//! Reports are counts and ages only, never ids.

use tamma_brain_core::{github::GitHubStore, CoreResult};

use super::{
    client::{CallResult, GitHubCallError, InstallationRepos},
    GitHubSettings,
};

/// What a clean-up may do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Count what it would remove; remove nothing.
    #[default]
    Report,
    Remove,
    /// Remove only what GitHub no longer knows. After a restore the times of
    /// last use are the backup's, so they do not say that a link is idle.
    RemoveGone,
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
    /// Links on the linking user's own account that is no longer that (it
    /// became an organization): connecting again records what they can access.
    pub moved: usize,
    /// Repo numbers in links or bindings that are no longer in the
    /// installation.
    pub repos_gone: usize,
    /// Links to a suspended installation: it exists, its repos were not read.
    pub suspended: usize,
    /// Links to an installation with more repos than are read.
    pub too_many: usize,
    /// Links GitHub could not be asked about.
    pub unchecked: usize,
    /// Links removed (0 with [`Mode::Report`]).
    pub removed: usize,
    /// Days since each link was last used, longest first.
    pub unused_days: Vec<u64>,
}

/// Check every link, and with [`Mode::Remove`] remove what is idle or gone.
/// A failed GitHub call removes nothing.
pub async fn check_links(s: &GitHubSettings, now_ms: u64, mode: Mode) -> CoreResult<Report> {
    let started = std::time::Instant::now();
    // The time now, not at the start: a JWT is valid for minutes only.
    let clock =
        || now_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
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
        let jwt = if asks { app_jwt(s, clock()) } else { None };
        let Some(jwt) = jwt else {
            r.unchecked += links.len();
            continue;
        };
        match look(s, &jwt, inst).await {
            Ok(Found::Gone) => {
                r.gone += links.len();
                if mode != Mode::Report {
                    store.remove_installation(inst)?;
                    r.removed += links.len();
                }
            }
            Ok(Found::There { owner, repos }) => {
                let stored = store.installation_links(inst)?;
                for l in stored
                    .iter()
                    .filter(|l| l.own_account && owner != Some(l.github_user_id))
                {
                    let Some(u) = links.iter().find(|u| u.seat == l.seat) else {
                        continue;
                    };
                    r.moved += 1;
                    if mode != Mode::Report && store.remove_unused_link(u)? {
                        r.removed += 1;
                    }
                }
                let there = match repos {
                    Repos::Has(there) => there,
                    Repos::Suspended => {
                        r.suspended += links.len();
                        continue;
                    }
                    Repos::TooMany => {
                        r.too_many += links.len();
                        continue;
                    }
                };
                let mut left: Vec<u64> = stored
                    .into_iter()
                    .flat_map(|l| l.repo_ids)
                    .chain(store.bound_repos(inst)?)
                    .filter(|id| there.binary_search(id).is_err())
                    .collect();
                left.sort_unstable();
                left.dedup();
                r.repos_gone += left.len();
                if mode != Mode::Report && !left.is_empty() {
                    store.remove_repos(inst, &left)?;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "github link check failed");
                r.unchecked += links.len();
            }
        }
    }
    Ok(r)
}

enum Repos {
    /// Every repo in it, ascending.
    Has(Vec<u64>),
    Suspended,
    TooMany,
}

enum Found {
    Gone,
    There {
        /// The personal account it is on.
        owner: Option<u64>,
        repos: Repos,
    },
}

/// What GitHub says about an installation. Gone needs two answers that agree:
/// it is removed for every tenant.
async fn look(s: &GitHubSettings, jwt: &str, inst: u64) -> CallResult<Found> {
    let known = s.client.installation(jwt, inst).await?;
    if let Some(i) = known.as_ref().filter(|i| i.suspended) {
        return Ok(Found::There {
            owner: i.personal_account,
            repos: Repos::Suspended,
        });
    }
    let repos = s.client.installation_repos(jwt, inst).await?;
    match (known, repos) {
        (None, InstallationRepos::Gone) => Ok(Found::Gone),
        (None, _) | (_, InstallationRepos::Gone) => Err(GitHubCallError {
            call: "installation_gone",
            status: None,
        }),
        (Some(i), InstallationRepos::Has(ids)) => Ok(Found::There {
            owner: i.personal_account,
            repos: Repos::Has(ids),
        }),
        (Some(i), InstallationRepos::TooMany) => Ok(Found::There {
            owner: i.personal_account,
            repos: Repos::TooMany,
        }),
    }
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
