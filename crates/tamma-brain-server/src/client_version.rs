//! Minimum Tamma Desktop client version gate (`TAMMA_BRAIN_MIN_DESKTOP_VERSION`).
//!
//! Runs before body parsing, authentication, database/Redis access, or cell
//! calls. Never logs or labels the client-supplied `User-Agent` value.

use std::fmt;

use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tamma_brain_core::CoreError;
use tamma_brain_protocol::{github as gh, ErrorCode, WORKFLOW_CATALOG_PATH};

use crate::{error::ApiError, metrics::ClientVersionOutcome, state::AppState};

/// Upper bound on a `User-Agent` header we inspect; anything longer is treated
/// as `unreadable` in O(1) time.
const MAX_USER_AGENT_BYTES: usize = 256;

/// Exact product token sent by Tamma Desktop (`User-Agent: tamma-desktop/<version>`).
const DESKTOP_PRODUCT: &str = "tamma-desktop";

/// Plain `x.y.z` version (three non-negative integers, no pre-release or build
/// metadata).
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
    /// decimal integers without leading zeros (except `0`), suffixes, or
    /// surrounding whitespace.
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
    if s.is_empty() || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit())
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

/// What the gate does for a matched `(method, route)` when the client is an
/// old Tamma Desktop version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePolicy {
    /// Never refused by the version gate.
    Allow,
    /// Refused with 426 `WORKFLOW.VERSION_RETIRED`.
    RefuseVersionRetired,
    /// Refused with the exact `invalid_run_token` response (401).
    RefuseInvalidRunToken,
}

/// Classify every gateway route. Unknown routes and cleanup/ops/admin/webhook
/// routes default to [`RoutePolicy::Allow`].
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
        | (&Method::POST, "/v1/workflows/active")
        | (&Method::POST, "/v1/workflows/open")
        | (&Method::POST, "/v1/workflows/continue")
        | (&Method::POST, "/v1/orc/decide")
        | (&Method::GET | &Method::HEAD, gh::PATH_INSTALL)
        | (&Method::GET | &Method::HEAD | &Method::POST, gh::PATH_INSTALLATIONS)
        | (&Method::POST, gh::PATH_BINDINGS)
        | (&Method::GET | &Method::HEAD, gh::PATH_EVENTS) => RoutePolicy::RefuseVersionRetired,
        _ => RoutePolicy::Allow,
    }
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

/// Route middleware enforcing `TAMMA_BRAIN_MIN_DESKTOP_VERSION` before body
/// parsing, authentication, database/Redis access, or cell calls.
pub async fn enforce(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let Some(min) = st.min_desktop_version else {
        return next.run(req).await;
    };
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str())
        .unwrap_or_else(|| req.uri().path());
    let route_policy = policy(req.method(), path);
    if route_policy == RoutePolicy::Allow {
        return next.run(req).await;
    }
    match parse_user_agent(req.headers()) {
        AgentVersion::Desktop(v) if v < min => {
            st.metrics.client_version(ClientVersionOutcome::Refused);
            match route_policy {
                RoutePolicy::RefuseInvalidRunToken => {
                    ApiError::from(CoreError::InvalidRunToken).into_response()
                }
                RoutePolicy::RefuseVersionRetired => ApiError::new(
                    StatusCode::UPGRADE_REQUIRED,
                    ErrorCode::WorkflowVersionRetired,
                    "Update Tamma Desktop to keep using Tamma AI.",
                )
                .into_response(),
                RoutePolicy::Allow => unreachable!(),
            }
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
        ] {
            assert_eq!(PlainVersion::parse(bad), None, "{bad}");
        }
    }
}
