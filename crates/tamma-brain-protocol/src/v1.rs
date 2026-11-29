//! Version 1 of the brain wire protocol.
//!
//! Design rules:
//! - Clients receive **one compiled step directive at a time**; no DTO here ever
//!   carries a workflow graph, a template, a branching rule or a threshold.
//! - Receipts are compact: status, typed document digests and pass/fail flags.
//!   Customer source code is never required.
//! - All identifiers are opaque strings; `run_token` is an encrypted blob the
//!   client must echo back verbatim.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Protocol version string echoed in every response.
pub const PROTOCOL_VERSION: &str = "v1";

/// Header carrying the device-bound DPoP proof.
pub const DPOP_HEADER: &str = "x-tamma-dpop";
/// Header carrying a DPoP proof from an already-registered device that
/// authorizes registering an additional device for the same seat.
pub const DPOP_AUTHORIZER_HEADER: &str = "x-tamma-dpop-authorizer";
/// Header set on responses served from the idempotency cache.
pub const IDEMPOTENT_REPLAY_HEADER: &str = "x-tamma-idempotent-replay";

/// Input bounds enforced server-side (exported for client-side pre-validation).
pub mod limits {
    pub const MAX_TITLE_CHARS: usize = 256;
    pub const MAX_SUMMARY_CHARS: usize = 4_000;
    pub const MAX_LABELS: usize = 16;
    pub const MAX_LABEL_CHARS: usize = 64;
    pub const MAX_DOCUMENTS: usize = 16;
    pub const MAX_DOCUMENT_SUMMARY_CHARS: usize = 2_000;
    pub const MAX_NOTES_CHARS: usize = 2_000;
    pub const MAX_ID_CHARS: usize = 128;
    pub const MAX_PROVIDERS: usize = 16;
    pub const MAX_MODELS_PER_PROVIDER: usize = 32;
    pub const MAX_BODY_BYTES: usize = 256 * 1024;
    pub const MAX_CHILD_SUMMARIES: usize = 8;
    pub const MAX_EXACT_CALLS: usize = 16;
    /// Root runs have depth 0; a child may be spawned only while
    /// `child_depth <= MAX_WORKFLOW_DEPTH`.
    pub const MAX_WORKFLOW_DEPTH: u8 = 3;
}

/// Commercial seat tier, carried in the verified seat token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeatTier {
    /// Free seats run Basic Local Orc on Desktop and never use the Brain.
    #[default]
    Free,
    Pro,
    Team,
    Enterprise,
}

/// Agent role a step must be executed as.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Planner,
    Implementer,
    Tester,
    Repairer,
    Reviewer,
    Orchestrator,
}

/// Capability/cost tier for model selection.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Fast,
    Balanced,
    Frontier,
}

/// Compact, client-supplied description of the work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IssueContext {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Primary language of the repository, e.g. `rust`, `typescript`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

/// Register an Ed25519 device key for the authenticated seat. The request must
/// carry a DPoP proof signed by the key being registered (proof of possession).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RegisterDeviceRequest {
    pub device_id: String,
    /// Raw 32-byte Ed25519 public key, base64url without padding.
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RegisterDeviceResponse {
    pub device_id: String,
    /// SHA-256 thumbprint of the public key, base64url.
    pub key_thumbprint: String,
    pub registered_at_ms: u64,
}

// ---------------------------------------------------------------------------
// Runs & steps
// ---------------------------------------------------------------------------

/// Start a run of a **server-side** playbook. Only `workflow_id` selects the
/// workflow; user-authored workflow definitions are not accepted (unknown
/// fields are rejected).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    pub workflow_id: String,
    pub issue: IssueContext,
    /// Optional client idempotency key; retries with the same key return the
    /// original response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StartRunResponse {
    pub protocol_version: String,
    pub run_id: String,
    /// Pack version this run is pinned to (`pack_id@version`).
    pub pack_version: String,
    /// Workflow version this run is pinned to.
    pub workflow_version: String,
    /// Opaque, encrypted, authenticated cursor. Echo it back verbatim.
    pub run_token: String,
    pub directive: StepDirective,
}

/// A single, disposable, task-specific work order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepDirective {
    pub step_id: String,
    pub step_seq: u32,
    pub stage_id: String,
    /// Pinned pack version (`pack_id@version`).
    pub pack_version: String,
    /// Pinned workflow version.
    pub workflow_version: String,
    pub role: Role,
    pub recommended_tier: ModelTier,
    /// Compiled markdown brief for this step only.
    pub compiled_brief: String,
    pub acceptance_checks: Vec<String>,
    /// Exact governed operations the client must execute for this step.
    #[serde(default)]
    pub exact_calls: Vec<ExactCall>,
    pub max_retries: u8,
    /// Hex SHA-256 over the directive's content fields.
    pub directive_hash: String,
    pub expires_at_ms: u64,
    /// Opaque identifier; carries no client-meaningful information.
    pub watermark_id: String,
}

/// A typed, governed operation the client executes exactly as specified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExactCall {
    /// One model conversation as `role` on a `tier` model, restricted to the
    /// listed tools and turn budget.
    ProviderTurn {
        role: Role,
        tier: ModelTier,
        allowed_tools: Vec<String>,
        max_turns: u16,
    },
    /// Run a verification gate; every listed check must be reported.
    VerifyGate {
        gate_id: String,
        required_checks: Vec<String>,
    },
    /// Perform a pre-approved git action identified by key (e.g. `commit`,
    /// `open_pull_request`).
    GitAction { action_key: String },
    /// Invoke one MCP tool whose arguments must validate against the
    /// referenced schema.
    McpTool {
        server: String,
        tool: String,
        args_schema_ref: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Succeeded,
    Failed,
    NeedsRevision,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
    Plan,
    Patch,
    Review,
    TestReport,
    Summary,
    Other,
}

/// Digest of an artifact produced by a step. Never the artifact itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentSummary {
    pub kind: DocumentKind,
    /// Lowercase hex SHA-256 of the artifact bytes.
    pub sha256: String,
    pub byte_len: u64,
    /// Short natural-language summary (no source code required).
    #[serde(default)]
    pub summary: String,
}

/// Compact outcome report for the step that was just executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepReceipt {
    pub status: ReceiptStatus,
    #[serde(default)]
    pub documents: Vec<DocumentSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lint_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_approved: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Fan-in: verified completion receipts of child sub-workflows spawned by
    /// the previous `spawn_sub_workflows` decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_summaries: Vec<ChildRunSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildOutcome {
    Completed,
    Escalated,
    Halted,
}

/// Completion receipt of a child run, returned to the parent at fan-in.
///
/// `completion_proof` is the child's final `run_token` (from the terminal
/// `next-step` response). The brain authenticates it and trusts only the
/// values sealed inside; the other fields must agree with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChildRunSummary {
    pub child_run_id: String,
    pub outcome: ChildOutcome,
    pub completion_proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NextStepRequest {
    pub run_token: String,
    pub step_seq: u32,
    pub stage_id: String,
    pub receipt: StepReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NextStepResponse {
    pub protocol_version: String,
    pub run_token: String,
    pub decision: Decision,
}

/// What the client must do next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum Decision {
    Execute(StepDirective),
    Complete(RunSummary),
    Escalate(EscalationDirective),
    Halt(HaltReason),
    /// Start child sub-workflows. Each child advances through its own
    /// `next-step` calls; when they finish, send their completion receipts in
    /// `StepReceipt::child_summaries` to the parent at (`step_seq`, `stage_id`).
    SpawnSubWorkflows(SpawnSubWorkflows),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpawnSubWorkflows {
    /// Parent step sequence to report fan-in against.
    pub step_seq: u32,
    /// Parent stage awaiting fan-in.
    pub stage_id: String,
    /// Whether every child must finish before fan-in.
    pub await_all: bool,
    pub children: Vec<SubWorkflowSpawn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubWorkflowSpawn {
    pub child_run_id: String,
    /// Pre-minted, encrypted run token for the child.
    pub child_run_token: String,
    pub workflow_id: String,
    pub role: Role,
    pub depth: u8,
    pub directive: StepDirective,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunSummary {
    pub run_id: String,
    /// Set for child runs; pass the final `run_token` as `completion_proof`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    pub steps_executed: u32,
    /// Hex SHA-256 receipt chain head, for client-side audit.
    pub receipt_chain_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EscalationDirective {
    pub stage_id: String,
    pub reason_code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HaltCode {
    StepBudgetExhausted,
    RunExpired,
    PolicyViolation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HaltReason {
    pub code: HaltCode,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvaluateKind {
    /// Score how well-specified the issue is.
    Ambiguity,
    /// Critique a plan document digest.
    PlanCritique,
    /// Quality gate over a step receipt.
    Gate,
}

/// Client-side autonomy dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyLevel {
    Supervised,
    Guided,
    Autonomous,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvaluateRequest {
    pub run_token: String,
    pub kind: EvaluateKind,
    pub autonomy: AutonomyLevel,
    /// Required for `ambiguity` when overriding the issue bound at run start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<IssueContext>,
    /// Required for `plan_critique` and `gate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<StepReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Pass,
    Revise,
    Escalate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvaluateResponse {
    pub protocol_version: String,
    pub kind: EvaluateKind,
    pub verdict: GateVerdict,
    /// Quality score in `[0, 1]`; higher is better.
    pub score: f32,
    /// Whether the client may continue without human confirmation at the
    /// requested autonomy level.
    pub proceed_autonomously: bool,
    pub findings: Vec<Finding>,
}

// ---------------------------------------------------------------------------
// Orc steering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelOffer {
    pub model_id: String,
    pub tier: ModelTier,
    /// Relative cost weight; lower is cheaper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_weight: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderOffer {
    pub provider: String,
    #[serde(default = "default_true")]
    pub healthy: bool,
    pub models: Vec<ModelOffer>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetHint {
    Economy,
    Standard,
    Premium,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OrcDecideRequest {
    pub run_token: String,
    #[serde(default)]
    pub providers: Vec<ProviderOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetHint>,
    /// Provider that executed the previous step, enabling cross-provider review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderSelection {
    pub provider: String,
    pub model_id: String,
    pub tier: ModelTier,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrcDecideResponse {
    pub protocol_version: String,
    pub stage_id: String,
    pub role: Role,
    pub tier: ModelTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<ProviderSelection>,
    pub fallbacks: Vec<ProviderSelection>,
    pub rationale_code: String,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    InvalidRunToken,
    RunTokenExpired,
    ReplayDetected,
    StaleStep,
    Conflict,
    PayloadTooLarge,
    RateLimited,
    Internal,
    Unavailable,
    /// Seat is not entitled to Tamma AI (Free tier or disabled).
    #[serde(rename = "ENTITLEMENT.TAMMA_AI_REQUIRED")]
    EntitlementTammaAiRequired,
    /// The run is pinned to a workflow version that has been retired.
    #[serde(rename = "WORKFLOW.VERSION_RETIRED")]
    WorkflowVersionRetired,
}

// ---------------------------------------------------------------------------
// Admin: pack lifecycle (admin bearer only; never seat-accessible)
// ---------------------------------------------------------------------------

pub mod admin {
    use std::collections::BTreeMap;

    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    /// Lifecycle of a loaded pack version.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum PackState {
        /// Default for new runs (exactly one pack is active).
        Active,
        /// New runs only for opted-in tenants.
        Canary,
        /// No new runs; in-flight runs continue on their pinned version.
        Draining,
        /// Pinned runs are rejected with `WORKFLOW.VERSION_RETIRED`.
        Retired,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct WorkflowVersionInfo {
        pub workflow_id: String,
        pub workflow_version: String,
        pub child_only: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct PackVersionInfo {
        pub pack_id: String,
        /// Immutable `pack_id@version` key.
        pub pack_version: String,
        pub state: PackState,
        pub canary_tenants: Vec<String>,
        pub published_at_ms: u64,
        pub workflows: Vec<WorkflowVersionInfo>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct PackListResponse {
        pub packs: Vec<PackVersionInfo>,
    }

    /// A signed pack bundle: the exact `manifest.json` bytes, its detached
    /// Ed25519 signature and every file the manifest lists.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct PackBundle {
        /// base64url of the raw `manifest.json` bytes.
        pub manifest: String,
        /// base64url Ed25519 signature (contents of `manifest.sig`).
        pub signature: String,
        /// Relative path → base64url file contents.
        pub files: BTreeMap<String, String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct PublishPackRequest {
        /// Inline bundle; when omitted the server re-reads `TAMMA_BRAIN_PACK_DIR`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bundle: Option<PackBundle>,
        /// Publish as `canary` instead of replacing the active version.
        #[serde(default)]
        pub keep_canary: bool,
        /// Tenants that receive the canary for new runs.
        #[serde(default)]
        pub canary_tenants: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct PackVersionRequest {
        pub pack_version: String,
    }
}

/// Error envelope returned with every non-2xx response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BrainError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}
