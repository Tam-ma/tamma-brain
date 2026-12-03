//! JSON Schema export so non-Rust clients can pin the contract.

use schemars::{schema::RootSchema, schema_for};

use crate::v1;

/// Every exported top-level type as `(file stem, schema)`.
pub fn v1_schemas() -> Vec<(&'static str, RootSchema)> {
    vec![
        (
            "register_device_request",
            schema_for!(v1::RegisterDeviceRequest),
        ),
        (
            "register_device_response",
            schema_for!(v1::RegisterDeviceResponse),
        ),
        ("start_run_request", schema_for!(v1::StartRunRequest)),
        ("start_run_response", schema_for!(v1::StartRunResponse)),
        ("next_step_request", schema_for!(v1::NextStepRequest)),
        ("next_step_response", schema_for!(v1::NextStepResponse)),
        ("respond_request", schema_for!(v1::RespondRequest)),
        ("run_events_request", schema_for!(v1::RunEventsRequest)),
        ("run_events_response", schema_for!(v1::RunEventsResponse)),
        ("active_runs_request", schema_for!(v1::ActiveRunsRequest)),
        ("active_runs_response", schema_for!(v1::ActiveRunsResponse)),
        ("cancel_run_request", schema_for!(v1::CancelRunRequest)),
        ("evaluate_request", schema_for!(v1::EvaluateRequest)),
        ("evaluate_response", schema_for!(v1::EvaluateResponse)),
        ("orc_decide_request", schema_for!(v1::OrcDecideRequest)),
        ("orc_decide_response", schema_for!(v1::OrcDecideResponse)),
        ("brain_error", schema_for!(v1::BrainError)),
        (
            "repo_hygiene_receipt",
            schema_for!(crate::repo_hygiene::RepoHygieneReceipt),
        ),
        ("github_event", schema_for!(crate::github::GitHubEvent)),
        (
            "github_events_response",
            schema_for!(crate::github::EventsResponse),
        ),
        (
            "github_binding_request",
            schema_for!(crate::github::BindingRequest),
        ),
        (
            "github_binding_response",
            schema_for!(crate::github::BindingResponse),
        ),
        (
            "github_installations_response",
            schema_for!(crate::github::InstallationsResponse),
        ),
        (
            "github_confirm_installation_request",
            schema_for!(crate::github::ConfirmInstallationRequest),
        ),
        (
            "github_confirm_installation_response",
            schema_for!(crate::github::ConfirmInstallationResponse),
        ),
        (
            "github_install_response",
            schema_for!(crate::github::InstallResponse),
        ),
        (
            "admin_pack_list_response",
            schema_for!(v1::admin::PackListResponse),
        ),
        (
            "admin_publish_pack_request",
            schema_for!(v1::admin::PublishPackRequest),
        ),
        (
            "admin_pack_version_request",
            schema_for!(v1::admin::PackVersionRequest),
        ),
        (
            "revoke_device_request",
            schema_for!(v1::RevokeDeviceRequest),
        ),
        (
            "revoke_device_response",
            schema_for!(v1::RevokeDeviceResponse),
        ),
        ("erase_seat_request", schema_for!(v1::EraseSeatRequest)),
        ("erase_seat_response", schema_for!(v1::EraseSeatResponse)),
        (
            "admin_cell_list_response",
            schema_for!(v1::admin::AdminCellListResponse),
        ),
        (
            "admin_register_cell_request",
            schema_for!(v1::admin::AdminRegisterCellRequest),
        ),
        (
            "admin_drain_cell_request",
            schema_for!(v1::admin::AdminDrainCellRequest),
        ),
        (
            "admin_analytics_response",
            schema_for!(v1::admin::AdminAnalyticsResponse),
        ),
        (
            "internal_cell_start_request",
            schema_for!(v1::internal::InternalCellStartRequest),
        ),
        (
            "internal_cell_next_step_request",
            schema_for!(v1::internal::InternalCellNextStepRequest),
        ),
        (
            "internal_cell_respond_request",
            schema_for!(v1::internal::InternalCellRespondRequest),
        ),
        (
            "internal_cell_events_request",
            schema_for!(v1::internal::InternalCellEventsRequest),
        ),
        (
            "internal_cell_evaluate_request",
            schema_for!(v1::internal::InternalCellEvaluateRequest),
        ),
        (
            "internal_cell_orc_request",
            schema_for!(v1::internal::InternalCellOrcRequest),
        ),
        (
            "internal_cell_active_request",
            schema_for!(v1::internal::InternalCellActiveRequest),
        ),
        (
            "internal_active_runs_response",
            schema_for!(v1::internal::InternalActiveRunsResponse),
        ),
        (
            "internal_cell_cancel_request",
            schema_for!(v1::internal::InternalCellCancelRequest),
        ),
        (
            "internal_cell_directive_response",
            schema_for!(v1::internal::InternalCellDirectiveResponse),
        ),
    ]
}

/// Render a schema exactly as written to disk (pretty JSON + trailing newline).
pub fn render(schema: &RootSchema) -> String {
    let mut out = serde_json::to_string_pretty(schema).unwrap_or_default();
    out.push('\n');
    out
}
