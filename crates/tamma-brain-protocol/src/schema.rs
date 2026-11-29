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
        ("evaluate_request", schema_for!(v1::EvaluateRequest)),
        ("evaluate_response", schema_for!(v1::EvaluateResponse)),
        ("orc_decide_request", schema_for!(v1::OrcDecideRequest)),
        ("orc_decide_response", schema_for!(v1::OrcDecideResponse)),
        ("brain_error", schema_for!(v1::BrainError)),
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
    ]
}

/// Render a schema exactly as written to disk (pretty JSON + trailing newline).
pub fn render(schema: &RootSchema) -> String {
    let mut out = serde_json::to_string_pretty(schema).unwrap_or_default();
    out.push('\n');
    out
}
