//! Wire error responses (`BrainError` envelope + `Retry-After`).

use axum::{
    extract::rejection::JsonRejection,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tamma_brain_core::CoreError;
use tamma_brain_protocol::{BrainError, ErrorCode};

/// The body is boxed: a `Result<_, ApiError>` stays small.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub body: Box<BrainError>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status,
            body: Box::new(BrainError {
                code,
                message: message.into(),
                retry_after_ms: None,
                request_id: None,
                needs_gateway: None,
                missing_capability: None,
                reason: None,
                run_id: None,
            }),
        }
    }

    pub fn rate_limited(retry_after_ms: u64) -> Self {
        CoreError::RateLimited { retry_after_ms }.into()
    }

    pub fn code(&self) -> ErrorCode {
        self.body.code
    }
}

impl From<CoreError> for ApiError {
    fn from(e: CoreError) -> Self {
        match &e {
            CoreError::Internal(detail) | CoreError::Pack(detail) => {
                tracing::error!(error = %detail, "internal error");
            }
            CoreError::CellUpstream(detail) => {
                tracing::warn!(error = %detail, "elsa cell upstream error");
            }
            _ => {}
        }
        Self {
            status: StatusCode::from_u16(e.http_status())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            body: Box::new(e.to_wire(None)),
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(r: JsonRejection) -> Self {
        if r.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::PayloadTooLarge,
                "request body too large",
            )
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                r.body_text(),
            )
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let retry = self.body.retry_after_ms;
        let mut resp = (self.status, Json(*self.body)).into_response();
        if let Some(ms) = retry {
            let secs = ms.div_ceil(1000).max(1);
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, v);
            }
        }
        resp
    }
}
