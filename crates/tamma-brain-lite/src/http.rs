//! Host-neutral request and response shapes.

use tamma_brain_core::CoreError;
use tamma_brain_protocol::{BrainError, ErrorCode, IDEMPOTENT_REPLAY_HEADER};

#[derive(Debug, Clone, Default)]
pub struct LiteRequest {
    pub method: String,
    pub path: String,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl LiteRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn headers_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl LiteResponse {
    pub fn json_bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body,
        }
    }

    pub fn json<T: serde::Serialize>(status: u16, v: &T) -> Self {
        match serde_json::to_vec(v) {
            Ok(b) => Self::json_bytes(status, b),
            Err(e) => Self::error(&CoreError::Internal(e.to_string())),
        }
    }

    pub fn replay(body: Vec<u8>) -> Self {
        let mut r = Self::json_bytes(200, body);
        r.headers
            .push((IDEMPOTENT_REPLAY_HEADER.into(), "true".into()));
        r
    }

    pub fn error(e: &CoreError) -> Self {
        let mut r = Self::json(e.http_status(), &e.to_wire(None));
        if let CoreError::RateLimited { retry_after_ms } = e {
            let secs = retry_after_ms.div_ceil(1000).max(1);
            r.headers.push(("retry-after".into(), secs.to_string()));
        }
        r
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::error(&CoreError::BadRequest(msg.into()))
    }

    pub fn payload_too_large() -> Self {
        Self::json(
            413,
            &BrainError {
                code: ErrorCode::PayloadTooLarge,
                message: "request body too large".into(),
                retry_after_ms: None,
                request_id: None,
                needs_gateway: None,
                missing_capability: None,
                reason: None,
                run_id: None,
            },
        )
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

impl From<CoreError> for LiteResponse {
    fn from(e: CoreError) -> Self {
        Self::error(&e)
    }
}
