//! JSON Schema export so non-Rust clients can pin the contract.

use schemars::{schema::RootSchema, schema_for};

use crate::v1;

/// Every exported top-level type as `(file stem, schema)`.
pub fn v1_schemas() -> Vec<(&'static str, RootSchema)> {
    v1_schemas_raw()
        .into_iter()
        .map(|(n, s)| (n, patched(s)))
        .collect()
}

fn v1_schemas_raw() -> Vec<(&'static str, RootSchema)> {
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
        ("fire_trigger_request", schema_for!(v1::FireTriggerRequest)),
        ("trigger_decision", schema_for!(v1::TriggerDecision)),
        (
            "pending_triggers_request",
            schema_for!(v1::PendingTriggersRequest),
        ),
        (
            "pending_triggers_response",
            schema_for!(v1::PendingTriggersResponse),
        ),
        ("intervene_request", schema_for!(v1::InterveneRequest)),
        ("intervene_response", schema_for!(v1::InterveneResponse)),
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
            "internal_cell_erase_seat_request",
            schema_for!(v1::internal::InternalCellEraseSeatRequest),
        ),
        (
            "internal_erase_seat_response",
            schema_for!(v1::internal::InternalEraseSeatResponse),
        ),
        (
            "internal_cell_directive_response",
            schema_for!(v1::internal::InternalCellDirectiveResponse),
        ),
        (
            "internal_cell_fire_trigger_request",
            schema_for!(v1::internal::InternalCellFireTriggerRequest),
        ),
        (
            "internal_cell_trigger_decision",
            schema_for!(v1::internal::InternalCellTriggerDecision),
        ),
        (
            "internal_cell_pending_triggers_request",
            schema_for!(v1::internal::InternalCellPendingTriggersRequest),
        ),
        (
            "internal_cell_intervene_request",
            schema_for!(v1::internal::InternalCellInterveneRequest),
        ),
    ]
}

/// `complete` may come without a body (every workflow but
/// `desktop-requirements`), but schemars marks the adjacent `body` of a
/// newtype variant as required. Drop `body` from `required` there.
fn optional_complete_body(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            let is_complete = m
                .get("properties")
                .and_then(|p| p.get("kind"))
                .and_then(|k| k.get("enum"))
                .is_some_and(|e| *e == serde_json::json!(["complete"]));
            if is_complete {
                if let Some(serde_json::Value::Array(req)) = m.get_mut("required") {
                    req.retain(|r| r != "body");
                }
            }
            m.values_mut().for_each(optional_complete_body);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(optional_complete_body),
        _ => {}
    }
}

fn patched(schema: RootSchema) -> RootSchema {
    let Ok(mut v) = serde_json::to_value(&schema) else {
        return schema;
    };
    optional_complete_body(&mut v);
    serde_json::from_value(v).unwrap_or(schema)
}

/// Render a schema exactly as written to disk (pretty JSON + trailing newline).
pub fn render(schema: &RootSchema) -> String {
    let mut out = serde_json::to_string_pretty(schema).unwrap_or_default();
    out.push('\n');
    out
}
