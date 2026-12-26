//! Core error type and its mapping onto the wire envelope.
//!
//! Messages are deliberately generic: they never echo tokens, keys, internal
//! stage graphs or the precise reason a cryptographic check failed.

use tamma_brain_protocol::{
    BrainError, ErrorCode, UnreadableReason, CELL_CONFLICT_NEEDS_NEWER_CELL,
    CELL_CONFLICT_RUN_UNREADABLE,
};

pub type CoreResult<T> = Result<T, CoreError>;

/// A step already took another receipt. The whole public message is
/// contract: Tamma Desktop matches it after its one resend without a field
/// the gateway did not know (docs/DESKTOP-CLIENT.md).
pub const DIFFERENT_RECEIPT: &str = "a different receipt was already submitted for this step";

/// [`CoreError::TokenReplaced`]'s `reason`, and its message after
/// `conflict: `. Contract with clients.
pub const TOKEN_REPLACED: &str = "token_replaced";

/// The conflict of a resume at a wait that is open.
pub const AWAITING_HUMAN: &str = "run is awaiting human response; supply wait_id and choice";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CoreError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unauthorized: {0}")]
    Unauthorized(&'static str),
    #[error("forbidden: {0}")]
    Forbidden(&'static str),
    #[error("Tamma AI entitlement required")]
    EntitlementRequired,
    #[error("workflow version retired")]
    VersionRetired,
    /// The pack version needs a newer gateway than this one (for example
    /// after a gateway rollback). Nothing about the run changes; the same
    /// request works once the gateway is upgraded. `gateway` is `>=X.Y.Z`.
    #[error("{version_tag} needs gateway {}", gateway.replace(">=", "≥ "))]
    NeedsGateway {
        version_tag: String,
        gateway: String,
    },
    #[error("this workflow requires protocol_version v2; update the client")]
    UpdateRequired,
    /// The client does not declare `optional_max_turns`, so it cannot read
    /// a provider turn without a turn limit (Tamma Desktop before 0.1.67).
    #[error("this gateway needs a client that declares optional_max_turns (Tamma Desktop 0.1.67 or later); update the client")]
    ClientUpdateRequired,
    /// The workflow is turned off for new runs (the flow index's
    /// `enabled: false`); the text is the neutral reason the client sees.
    #[error("{0}")]
    NotAvailable(String),
    /// The workflow uses a feature the client does not declare it can
    /// handle; the name is the capability.
    #[error("this workflow needs a client that declares {0}; update the client")]
    ClientLacks(&'static str),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("workflow run instance not found")]
    UnknownInstance,
    #[error("invalid run token")]
    InvalidRunToken,
    #[error("run token expired")]
    RunTokenExpired,
    #[error("replay detected")]
    Replay,
    #[error("stale or out-of-order step")]
    StaleStep,
    #[error("conflict: {0}")]
    Conflict(&'static str),
    /// The cell cannot read what the run waits for (`409 run_unreadable`,
    /// Tamma #888). The run is left as it is. Like the next one it is its
    /// own kind, not a [`CoreError::Conflict`]: the client did nothing
    /// wrong, so the gateway does not count it against the seat.
    #[error("conflict: {CELL_CONFLICT_RUN_UNREADABLE}")]
    RunUnreadable { reason: Option<UnreadableReason> },
    /// The cell is too old for the run (`409 needs_newer_cell`, after a
    /// rollback) and leaves it as it is.
    #[error("conflict: {CELL_CONFLICT_NEEDS_NEWER_CELL}")]
    NeedsNewerCell,
    /// The run went on under a new token (`POST /v1/workflows/continue`), so
    /// this one is refused for good. Under `code: "conflict"`, which every
    /// client reads, and not counted against the seat.
    #[error("conflict: {TOKEN_REPLACED}")]
    TokenReplaced,
    #[error("the run has already finished")]
    InstanceFinished,
    /// Repeated `start` with the same `client_request_id` and a different body.
    #[error("client_request_id reused with a different request")]
    StartRequestMismatch,
    /// Repeated `start` from another device of the same seat with matching body.
    #[error("run was started on another device; call /v1/workflows/continue with run_id")]
    RunOwnedByOtherDevice { run_id: String },
    /// Repeated `start` for a run that has already moved past its first step.
    #[error("run has already moved past its first step; call /v1/workflows/continue with run_id")]
    RunAlreadyAdvanced { run_id: String },
    #[error("not a root run")]
    NotARoot,
    #[error("rate limited")]
    RateLimited { retry_after_ms: u64 },
    #[error("run token is pinned to a different cell pool")]
    PoolMismatch,
    #[error("workflow unsupported in this pool")]
    UnsupportedInPool,
    /// The cell refused the start with `422 client_update_required`: the
    /// flow, or a child flow it pins, uses a feature the client did not
    /// declare (`for_each`, Tamma #799; `calls_and_fill`, Tamma #803;
    /// `seats`, Tamma #805). The message starts with the cell's code.
    #[error("client_update_required: this workflow needs a newer client; update the client")]
    CellClientUpdateRequired,
    /// A step of a run already going needs a capability the client did not
    /// declare on this request (Tamma engine 17-19's `read_only`,
    /// `pr_delivery`, `preview_teardown`, `local_flows`), or a value the
    /// gateway does not know (`None`). The code is the start refusal's,
    /// which every Tamma Desktop reads; the message is its own and names
    /// the capability. HTTP 422.
    #[error("{}", step_update_message(*.0))]
    StepNeedsClientUpdate(Option<&'static str>),
    #[error("workflow cell unavailable")]
    CellUnavailable { retry_after_ms: u64 },
    /// As [`CoreError::CellUnavailable`], when the cell cannot run a flow
    /// that this flow runs (`503 subflow_unavailable`, Tamma engine 21).
    /// `reason` is one the gateway knows, never the cell's own text.
    #[error("workflow cell unavailable")]
    SubflowUnavailable {
        retry_after_ms: u64,
        reason: Option<&'static str>,
    },
    /// The gateway's shared store could not say what an answer needs (a
    /// child's position): nothing was answered; retry later.
    #[error("state store unavailable")]
    StoreUnavailable { retry_after_ms: u64 },
    #[error("workflow cell returned an invalid response")]
    CellUpstream(String),
    /// The cell sent an exact call type this gateway does not read. Holds a
    /// printable type name (see [`CoreError::unknown_call_type`]).
    #[error("workflow cell sent exact call type '{0}', which this gateway does not read")]
    UnknownCallType(String),
    #[error("pack error: {0}")]
    Pack(String),
    #[error("internal error")]
    Internal(String),
}

/// [`CoreError::StepNeedsClientUpdate`]'s message.
fn step_update_message(capability: Option<&str>) -> String {
    match capability {
        Some(c) => format!(
            "step_needs_client_update: this step needs a Tamma Desktop that declares {c}; update Tamma Desktop"
        ),
        None => "step_needs_client_update: this step needs a newer Tamma Desktop; update Tamma Desktop"
            .to_string(),
    }
}

/// Retry hint while a run waits for a gateway upgrade.
const NEEDS_GATEWAY_RETRY_MS: u64 = 5 * 60_000;

impl CoreError {
    /// `UnknownCallType` naming `name` when it is a short, plain identifier;
    /// anything else is named `(unreadable)` so cell text never reaches the
    /// client.
    pub fn unknown_call_type(name: &str) -> Self {
        let plain = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        CoreError::UnknownCallType(if plain {
            name.to_string()
        } else {
            "(unreadable)".to_string()
        })
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            CoreError::BadRequest(_) => ErrorCode::BadRequest,
            CoreError::Unauthorized(_) => ErrorCode::Unauthorized,
            CoreError::Forbidden(_) => ErrorCode::Forbidden,
            CoreError::EntitlementRequired => ErrorCode::EntitlementTammaAiRequired,
            CoreError::VersionRetired => ErrorCode::WorkflowVersionRetired,
            CoreError::NeedsGateway { .. } => ErrorCode::WorkflowNeedsGateway,
            CoreError::UpdateRequired
            | CoreError::ClientUpdateRequired
            | CoreError::ClientLacks(_) => ErrorCode::ProtocolUpdateRequired,
            CoreError::NotAvailable(_) => ErrorCode::WorkflowNotAvailable,
            CoreError::NotFound(_) => ErrorCode::NotFound,
            CoreError::UnknownInstance => ErrorCode::UnknownInstance,
            CoreError::InvalidRunToken => ErrorCode::InvalidRunToken,
            CoreError::RunTokenExpired => ErrorCode::RunTokenExpired,
            CoreError::Replay => ErrorCode::ReplayDetected,
            CoreError::StaleStep => ErrorCode::StaleStep,
            CoreError::Conflict(_) => ErrorCode::Conflict,
            // The one place that gives these their public code.
            CoreError::RunUnreadable { .. }
            | CoreError::NeedsNewerCell
            | CoreError::TokenReplaced => ErrorCode::Conflict,
            CoreError::InstanceFinished => ErrorCode::InstanceFinished,
            CoreError::StartRequestMismatch => ErrorCode::StartRequestMismatch,
            CoreError::RunOwnedByOtherDevice { .. } => ErrorCode::RunOwnedByOtherDevice,
            CoreError::RunAlreadyAdvanced { .. } => ErrorCode::RunAlreadyAdvanced,
            CoreError::NotARoot => ErrorCode::NotARoot,
            CoreError::RateLimited { .. } => ErrorCode::RateLimited,
            CoreError::UnsupportedInPool => ErrorCode::CellUnsupportedInPool,
            CoreError::CellClientUpdateRequired | CoreError::StepNeedsClientUpdate(_) => {
                ErrorCode::ProtocolUpdateRequired
            }
            CoreError::PoolMismatch => ErrorCode::CellPoolMismatch,
            CoreError::CellUnavailable { .. } | CoreError::SubflowUnavailable { .. } => {
                ErrorCode::CellUnavailable
            }
            CoreError::StoreUnavailable { .. } => ErrorCode::Unavailable,
            CoreError::CellUpstream(_) => ErrorCode::CellUpstreamError,
            CoreError::UnknownCallType(_) => ErrorCode::CellUnknownCallType,
            CoreError::Pack(_) | CoreError::Internal(_) => ErrorCode::Internal,
        }
    }

    /// HTTP status for this error.
    pub fn http_status(&self) -> u16 {
        match self {
            CoreError::BadRequest(_) => 400,
            CoreError::Unauthorized(_)
            | CoreError::InvalidRunToken
            | CoreError::RunTokenExpired => 401,
            CoreError::Forbidden(_)
            | CoreError::Replay
            | CoreError::EntitlementRequired
            | CoreError::PoolMismatch => 403,
            CoreError::NotFound(_) | CoreError::UnknownInstance => 404,
            CoreError::VersionRetired => 410,
            CoreError::UpdateRequired
            | CoreError::ClientUpdateRequired
            | CoreError::ClientLacks(_) => 426,
            CoreError::StaleStep
            | CoreError::NotAvailable(_)
            | CoreError::Conflict(_)
            | CoreError::RunUnreadable { .. }
            | CoreError::NeedsNewerCell
            | CoreError::TokenReplaced
            | CoreError::InstanceFinished
            | CoreError::StartRequestMismatch
            | CoreError::RunOwnedByOtherDevice { .. }
            | CoreError::RunAlreadyAdvanced { .. }
            | CoreError::NotARoot => 409,
            CoreError::UnsupportedInPool
            | CoreError::CellClientUpdateRequired
            | CoreError::StepNeedsClientUpdate(_) => 422,
            CoreError::RateLimited { .. } => 429,
            CoreError::CellUpstream(_) | CoreError::UnknownCallType(_) => 502,
            CoreError::CellUnavailable { .. }
            | CoreError::SubflowUnavailable { .. }
            | CoreError::StoreUnavailable { .. }
            | CoreError::NeedsGateway { .. } => 503,
            CoreError::Pack(_) | CoreError::Internal(_) => 500,
        }
    }

    /// Wire envelope; internal details are never exposed.
    pub fn to_wire(&self, request_id: Option<String>) -> BrainError {
        let message = match self {
            CoreError::Pack(_) | CoreError::Internal(_) => "internal error".to_string(),
            // Upstream detail stays in server logs.
            CoreError::CellUpstream(_) => "workflow cell returned an invalid response".to_string(),
            other => other.to_string(),
        };
        BrainError {
            code: self.code(),
            message,
            retry_after_ms: match self {
                CoreError::RateLimited { retry_after_ms }
                | CoreError::CellUnavailable { retry_after_ms }
                | CoreError::SubflowUnavailable { retry_after_ms, .. }
                | CoreError::StoreUnavailable { retry_after_ms } => Some(*retry_after_ms),
                CoreError::NeedsGateway { .. } => Some(NEEDS_GATEWAY_RETRY_MS),
                _ => None,
            },
            request_id,
            needs_gateway: match self {
                CoreError::NeedsGateway { gateway, .. } => Some(gateway.clone()),
                _ => None,
            },
            missing_capability: match self {
                CoreError::StepNeedsClientUpdate(c) => c.map(str::to_string),
                _ => None,
            },
            reason: match self {
                CoreError::SubflowUnavailable { reason, .. } => reason.map(str::to_string),
                CoreError::RunUnreadable { reason } => reason.map(|r| r.as_str().to_string()),
                CoreError::TokenReplaced => Some(TOKEN_REPLACED.to_string()),
                _ => None,
            },
            run_id: match self {
                CoreError::RunOwnedByOtherDevice { run_id }
                | CoreError::RunAlreadyAdvanced { run_id } => Some(run_id.clone()),
                _ => None,
            },
        }
    }
}

#[cfg(test)]
mod step_refusal_tests {
    use super::*;

    /// Contract: Tamma Desktop (0.1.72 and later) matches these two messages
    /// exactly, under `code: "conflict"`, and then stops asking. Installed
    /// Desktops cannot read an unknown code. Never change a string here.
    #[test]
    fn the_messages_of_a_run_another_cell_must_carry_on_are_contract() {
        let body = |e: CoreError| {
            assert_eq!(e.http_status(), 409);
            serde_json::to_value(e.to_wire(None)).expect("json")
        };
        assert_eq!(
            body(CoreError::NeedsNewerCell),
            serde_json::json!({"code": "conflict", "message": "conflict: needs_newer_cell"})
        );
        assert_eq!(
            body(CoreError::RunUnreadable { reason: None }),
            serde_json::json!({"code": "conflict", "message": "conflict: run_unreadable"})
        );
        for (reason, name) in [
            (UnreadableReason::NotDecodable, "not_decodable"),
            (UnreadableReason::NotReadable, "not_readable"),
        ] {
            assert_eq!(serde_json::to_value(reason).expect("json"), name);
            assert_eq!(
                body(CoreError::RunUnreadable {
                    reason: Some(reason)
                }),
                serde_json::json!({"code": "conflict", "message": "conflict: run_unreadable",
                                   "reason": name})
            );
        }
    }

    /// Tamma Desktop matches the step refusal on its code and on this exact
    /// message prefix; the capability it lacks is `missing_capability`.
    #[test]
    fn a_step_refusal_is_pinned() {
        const PREFIX: &str = "step_needs_client_update: ";
        let e = CoreError::StepNeedsClientUpdate(Some("read_only_steps"));
        assert_eq!(e.http_status(), 422);
        let wire = serde_json::to_value(e.to_wire(None)).expect("json");
        assert_eq!(
            wire,
            serde_json::json!({
                "code": "PROTOCOL.UPDATE_REQUIRED",
                "message": "step_needs_client_update: this step needs a Tamma Desktop that declares read_only_steps; update Tamma Desktop",
                "missing_capability": "read_only_steps",
            })
        );
        assert!(wire["message"].as_str().expect("text").starts_with(PREFIX));

        let e = CoreError::StepNeedsClientUpdate(None);
        let wire = serde_json::to_value(e.to_wire(None)).expect("json");
        assert_eq!(
            wire,
            serde_json::json!({
                "code": "PROTOCOL.UPDATE_REQUIRED",
                "message": "step_needs_client_update: this step needs a newer Tamma Desktop; update Tamma Desktop",
            })
        );

        // The start refusal keeps its own message, and names no capability.
        let start =
            serde_json::to_value(CoreError::CellClientUpdateRequired.to_wire(None)).expect("json");
        assert_eq!(start["code"], "PROTOCOL.UPDATE_REQUIRED");
        assert!(!start["message"].as_str().expect("text").starts_with(PREFIX));
        assert!(start.get("missing_capability").is_none());
    }
}
