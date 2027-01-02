//! Minimum Tamma Desktop client version gate.
//!
//! Three optional plain `x.y.z` settings (1–9 digits per part; empty/unset = off):
//! - `TAMMA_BRAIN_MIN_DESKTOP_VERSION`: hard floor that refuses all gated
//!   routes before body parsing, auth, Redis, or cell calls. Versions below
//!   [`UPDATE_REQUIRED_CODE_VERSION`] (`0.1.70`) receive the legacy answers
//!   (`426 WORKFLOW.VERSION_RETIRED`, or `401 invalid_run_token` on
//!   `next-step`/`respond`); versions at or above it receive
//!   `426 PROTOCOL.UPDATE_REQUIRED` everywhere.
//! - `TAMMA_BRAIN_MIN_DESKTOP_VERSION_START`: soft floor that refuses new
//!   `POST /v1/workflows/start` requests (after idempotency replay lookup)
//!   with `426 PROTOCOL.UPDATE_REQUIRED` while allowing existing runs to
//!   finish.
//! - `TAMMA_BRAIN_DESKTOP_PAUSE_VERSION`: first Desktop version that can pause
//!   a run for an update; versions `>= pause` and `< min_start` are also
//!   refused with `426 PROTOCOL.UPDATE_REQUIRED` on `next-step`, `respond`
//!   (after stored-answer replay lookup), and `continue`, **only** for root
//!   runs of [`PAUSABLE_ROOT_FLOWS`] (`desktop-requirements`, `desktop-coding`,
//!   `desktop-debug`). All other flows, every child run, `cancel`, a run with a
//!   recorded ending, and any run whose kind or flow cannot be determined are
//!   let through.
//!
//! Never logs or labels the client-supplied `User-Agent` value.

use std::fmt;

use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tamma_brain_core::{token::RunClaims, CoreError};
use tamma_brain_protocol::{github as gh, ErrorCode, WORKFLOW_CATALOG_PATH};

use crate::{error::ApiError, metrics::ClientVersionOutcome, state::AppState};

/// Upper bound on a `User-Agent` header we inspect; anything longer is treated
/// as `unreadable` in O(1) time.
const MAX_USER_AGENT_BYTES: usize = 256;

/// Exact product token sent by Tamma Desktop (`User-Agent: tamma-desktop/<version>`).
const DESKTOP_PRODUCT: &str = "tamma-desktop";

/// First Tamma Desktop version that understands `426 PROTOCOL.UPDATE_REQUIRED`
/// (shows "Update Tamma" and stops instead of retrying).
pub const UPDATE_REQUIRED_CODE_VERSION: PlainVersion = PlainVersion::new(0, 1, 70);

/// Root flows that Tamma Desktop's update-pause supports; all other flows and
/// every child run continue to the end.
pub const PAUSABLE_ROOT_FLOWS: &[&str] =
    &["desktop-requirements", "desktop-coding", "desktop-debug"];

const UPDATE_MESSAGE: &str = "Update Tamma Desktop to keep using Tamma AI.";

/// Plain `x.y.z` version (three non-negative integers of 1–9 digits each, no
/// pre-release or build metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlainVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl PlainVersion {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse strictly `major.minor.patch`: three `.`-separated non-negative
    /// decimal integers of 1–9 digits each without leading zeros (except `0`),
    /// suffixes, or surrounding whitespace.
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.split('.');
        let major = parse_part(parts.next()?)?;
        let minor = parse_part(parts.next()?)?;
        let patch = parse_part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

fn parse_part(s: &str) -> Option<u64> {
    if s.is_empty()
        || s.len() > 9
        || (s.len() > 1 && s.starts_with('0'))
        || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

impl fmt::Display for PlainVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Whether a run described by its sealed [`RunClaims`] may be paused mid-run
/// for an update: root run (`parent_run_id.is_none() && depth == 0`) whose
/// `workflow_id` is in [`PAUSABLE_ROOT_FLOWS`].
pub fn is_pausable_run(claims: &RunClaims) -> bool {
    claims.parent_run_id.is_none()
        && claims.depth == 0
        && PAUSABLE_ROOT_FLOWS.contains(&claims.workflow_id.as_str())
}

/// What the hard floor (`TAMMA_BRAIN_MIN_DESKTOP_VERSION`) does for a matched
/// `(method, route)` when the client is an old Tamma Desktop version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePolicy {
    /// Never refused by the version gate.
    Allow,
    /// Refused with `426 WORKFLOW.VERSION_RETIRED` (below 0.1.70) or
    /// `426 PROTOCOL.UPDATE_REQUIRED` (0.1.70 and newer).
    RefuseVersionRetired,
    /// Refused with `401 invalid_run_token` (below 0.1.70) or
    /// `426 PROTOCOL.UPDATE_REQUIRED` (0.1.70 and newer).
    RefuseInvalidRunToken,
}

const ACTIVE_RUNS_PATH: &str = "/v1/workflows/active";
const RUN_START_PATH: &str = "/v1/runs/start";
const RUN_REPORT_PATH: &str = "/v1/runs/report";

/// Classify every gateway route for the hard floor. Unknown routes and
/// cleanup/ops/admin/webhook routes default to [`RoutePolicy::Allow`].
pub fn policy(method: &Method, path: &str) -> RoutePolicy {
    match (method, path) {
        (&Method::POST, "/v1/workflows/next-step" | "/v1/workflows/respond") => {
            RoutePolicy::RefuseInvalidRunToken
        }
        (&Method::POST, "/v1/devices/register")
        | (&Method::POST, "/v1/workflows/start")
        | (&Method::GET | &Method::HEAD, WORKFLOW_CATALOG_PATH)
        | (&Method::POST, "/v1/workflows/events")
        | (&Method::POST, "/v1/workflows/evaluate")
        | (&Method::POST, ACTIVE_RUNS_PATH)
        | (&Method::POST, "/v1/workflows/open")
        | (&Method::POST, "/v1/workflows/continue")
        | (&Method::POST, "/v1/orc/decide")
        // Only these of [`crate::blocks`]: a run that is there can always be
        // looked at and ended.
        | (&Method::POST, RUN_START_PATH | RUN_REPORT_PATH)
        | (&Method::GET | &Method::HEAD, gh::PATH_INSTALL)
        | (&Method::GET | &Method::HEAD | &Method::POST, gh::PATH_INSTALLATIONS)
        | (&Method::POST, gh::PATH_BINDINGS)
        | (&Method::GET | &Method::HEAD, gh::PATH_EVENTS) => RoutePolicy::RefuseVersionRetired,
        _ => RoutePolicy::Allow,
    }
}

fn protocol_update_required() -> ApiError {
    ApiError::new(
        StatusCode::UPGRADE_REQUIRED,
        ErrorCode::ProtocolUpdateRequired,
        UPDATE_MESSAGE,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentVersion {
    NoVersion,
    Unreadable,
    OtherProduct,
    Desktop(PlainVersion),
}

fn parse_user_agent(headers: &HeaderMap) -> AgentVersion {
    let mut values = headers.get_all(header::USER_AGENT).iter();
    let Some(first) = values.next() else {
        return AgentVersion::NoVersion;
    };
    if values.next().is_some() {
        return AgentVersion::Unreadable;
    }
    if first.len() > MAX_USER_AGENT_BYTES {
        return AgentVersion::Unreadable;
    }
    let Ok(raw) = first.to_str() else {
        return AgentVersion::Unreadable;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return AgentVersion::NoVersion;
    }
    let Some((product, version)) = trimmed.split_once('/') else {
        return AgentVersion::Unreadable;
    };
    if product != DESKTOP_PRODUCT {
        return AgentVersion::OtherProduct;
    }
    match PlainVersion::parse(version) {
        Some(v) => AgentVersion::Desktop(v),
        None => AgentVersion::Unreadable,
    }
}

/// The client is below the hard floor. What [`crate::blocks`] answers gets
/// this with a request and refuses it itself: a start and a report after the
/// sign-in, the list of open runs by what is asked.
#[derive(Clone, Copy)]
pub(crate) struct TooOld(PlainVersion);

impl TooOld {
    pub(crate) fn refuse(self, st: &AppState) -> Response {
        st.metrics.client_version(ClientVersionOutcome::Refused);
        if self.0 >= UPDATE_REQUIRED_CODE_VERSION {
            return protocol_update_required().into_response();
        }
        ApiError::new(
            StatusCode::UPGRADE_REQUIRED,
            ErrorCode::WorkflowVersionRetired,
            UPDATE_MESSAGE,
        )
        .into_response()
    }
}

/// Route middleware enforcing the hard floor (`TAMMA_BRAIN_MIN_DESKTOP_VERSION`)
/// before body parsing, authentication, database/Redis access, or cell calls.
/// What gets a [`TooOld`] decides for itself.
pub async fn enforce(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(min) = st.min_desktop_version else {
        return next.run(req).await;
    };
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str())
        .unwrap_or_else(|| req.uri().path());
    let hard_policy = policy(req.method(), path);
    let decides_itself = match path {
        RUN_START_PATH | RUN_REPORT_PATH => true,
        path => st.blocks_v1 && path == ACTIVE_RUNS_PATH,
    };
    if hard_policy == RoutePolicy::Allow {
        return next.run(req).await;
    }
    match parse_user_agent(req.headers()) {
        AgentVersion::Desktop(v) if v < min => {
            if decides_itself {
                req.extensions_mut().insert(TooOld(v));
                return next.run(req).await;
            }
            if hard_policy == RoutePolicy::RefuseInvalidRunToken && v < UPDATE_REQUIRED_CODE_VERSION
            {
                st.metrics.client_version(ClientVersionOutcome::Refused);
                return ApiError::from(CoreError::InvalidRunToken).into_response();
            }
            TooOld(v).refuse(&st)
        }
        AgentVersion::Desktop(_) | AgentVersion::OtherProduct => next.run(req).await,
        AgentVersion::NoVersion => {
            st.metrics.client_version(ClientVersionOutcome::NoVersion);
            next.run(req).await
        }
        AgentVersion::Unreadable => {
            st.metrics.client_version(ClientVersionOutcome::Unreadable);
            next.run(req).await
        }
    }
}

/// Enforces `TAMMA_BRAIN_MIN_DESKTOP_VERSION_START` on a new run
/// ([`crate::blocks`] too), on `POST /v1/workflows/start` (called after the idempotency cache check so a
/// retry of an already-started `client_request_id` still replays, and before
/// any pool wait or cell work).
pub fn check_start(st: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(min_start) = st.min_desktop_version_start else {
        return Ok(());
    };
    let already_observed = st.min_desktop_version.is_some();
    match parse_user_agent(headers) {
        AgentVersion::Desktop(v) if v < min_start => {
            st.metrics.client_version(ClientVersionOutcome::Refused);
            Err(protocol_update_required())
        }
        AgentVersion::Desktop(_) | AgentVersion::OtherProduct => Ok(()),
        AgentVersion::NoVersion => {
            if !already_observed {
                st.metrics.client_version(ClientVersionOutcome::NoVersion);
            }
            Ok(())
        }
        AgentVersion::Unreadable => {
            if !already_observed {
                st.metrics.client_version(ClientVersionOutcome::Unreadable);
            }
            Ok(())
        }
    }
}

/// Enforces `TAMMA_BRAIN_DESKTOP_PAUSE_VERSION` on `next-step`, `respond`, and
/// `continue` once the run's sealed [`RunClaims`] are known (and after any
/// stored-answer replay lookup on `next-step`/`respond`, before any pool wait,
/// mutation, or cell call). If `claims` is `None` (the gateway cannot
/// determine whether the run is a root run or which flow it is), or the run is
/// not a root run of [`PAUSABLE_ROOT_FLOWS`], or has a recorded ending, the call
/// is let through.
pub fn check_mid_run_pause(
    st: &AppState,
    headers: &HeaderMap,
    claims: Option<&RunClaims>,
) -> Result<(), ApiError> {
    let (Some(pause), Some(min_start)) = (st.desktop_pause_version, st.min_desktop_version_start)
    else {
        return Ok(());
    };
    if pause >= min_start {
        return Ok(());
    }
    let Some(claims) = claims else {
        return Ok(());
    };
    if !is_pausable_run(claims) {
        return Ok(());
    }
    let already_observed = st.min_desktop_version.is_some();
    match parse_user_agent(headers) {
        AgentVersion::Desktop(v) if v >= pause && v < min_start => {
            // Only a run known to be still open is paused. One that has ended
            // gets its ending, and an unreadable store its usual 503, from the
            // route's own checks. Read only here, so no other call costs more.
            if claims.is_terminal()
                || !matches!(st.idem.terminal(claims.run_id.as_bytes()), Ok(None))
            {
                return Ok(());
            }
            st.metrics.client_version(ClientVersionOutcome::Refused);
            Err(protocol_update_required())
        }
        AgentVersion::Desktop(_) | AgentVersion::OtherProduct => Ok(()),
        AgentVersion::NoVersion => {
            if !already_observed {
                st.metrics.client_version(ClientVersionOutcome::NoVersion);
            }
            Ok(())
        }
        AgentVersion::Unreadable => {
            if !already_observed {
                st.metrics.client_version(ClientVersionOutcome::Unreadable);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_version_parses_strictly_xyz() {
        assert_eq!(
            PlainVersion::parse("0.1.69"),
            Some(PlainVersion::new(0, 1, 69))
        );
        assert_eq!(
            PlainVersion::parse("0.0.0"),
            Some(PlainVersion::new(0, 0, 0))
        );
        assert_eq!(
            PlainVersion::parse("999999999.999999999.999999999"),
            Some(PlainVersion::new(999_999_999, 999_999_999, 999_999_999))
        );
        assert!(PlainVersion::new(0, 1, 9) < PlainVersion::new(0, 1, 10));
        for bad in [
            "",
            "0.1",
            "0.1.2.3",
            "01.1.0",
            "0.01.0",
            "0.1.00",
            "v0.1.69",
            "0.1.69-dev",
            "0.1.69+build",
            " 0.1.69",
            "0.1.69 ",
            "0.1.x",
            "1000000000.0.0",
            "18446744073709551616.1.0",
        ] {
            assert_eq!(PlainVersion::parse(bad), None, "{bad}");
        }
    }
}
