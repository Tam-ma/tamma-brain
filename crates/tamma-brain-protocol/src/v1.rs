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

/// Default wire protocol version (backward-compatible with older v1 clients).
pub const PROTOCOL_VERSION: &str = "v1";
/// Protocol v2 adds non-terminal `Decision::AwaitHuman`, delivery action
/// stages (`push`, `open_pull_request`, `merge`), `HaltCode::WaitExpired`,
/// `RunOutcome::NotDelivered`, and `POST /v1/workflows/respond`.
pub const PROTOCOL_VERSION_V2: &str = "v2";
/// Protocol v3 enables Full-mode Brain-driven flows: resolved `workflow_id`,
/// preflight `AwaitHuman` on start, narration cues, triggers API, mid-run
/// intervention, and fact-reporting receipts.
pub const PROTOCOL_VERSION_V3: &str = "v3";
/// Optional request header allowing clients to negotiate protocol version (`v1` | `v2` | `v3`).
pub const PROTOCOL_VERSION_HEADER: &str = "x-tamma-protocol-version";
/// Optional comma-separated request header advertising client capabilities
/// (e.g. `optional_max_turns`) on `POST /v1/workflows/start` and
/// `POST /v1/lite/workflows/start`. Using a header keeps plain v1 start bodies
/// compatible with strict v1-only servers while allowing new Desktop clients to
/// advertise capabilities on every start (Full and Lite, including chat).
pub const CLIENT_CAPABILITIES_HEADER: &str = "x-tamma-client-capabilities";

/// Header carrying the device-bound DPoP proof.
pub const DPOP_HEADER: &str = "x-tamma-dpop";
/// Header carrying a DPoP proof from an already-registered device that
/// authorizes registering an additional device for the same seat.
pub const DPOP_AUTHORIZER_HEADER: &str = "x-tamma-dpop-authorizer";
/// Start a run on Tamma AI Lite whatever the seat's tier. The DPoP proof
/// binds the path, so the choice is signed by the device key. Lite accepts any
/// seat with Tamma AI enabled (free and above); later calls of the run go to
/// Lite by its run token. Same body and answer as `/v1/workflows/start`.
pub const LITE_START_PATH: &str = "/v1/lite/workflows/start";
/// Register a device on Tamma AI Lite whatever the seat's tier (a paid seat's
/// device must be registered on Lite once before [`LITE_START_PATH`]). Same
/// body and answer as `/v1/devices/register`.
pub const LITE_REGISTER_DEVICE_PATH: &str = "/v1/lite/devices/register";

/// Header set on responses served from the idempotency cache.
pub const IDEMPOTENT_REPLAY_HEADER: &str = "x-tamma-idempotent-replay";

/// Public seat-facing route paths.
pub mod paths {
    pub const START: &str = "/v1/workflows/start";
    pub const NEXT_STEP: &str = "/v1/workflows/next-step";
    pub const RESPOND: &str = "/v1/workflows/respond";
    pub const EVENTS: &str = "/v1/workflows/events";
    pub const ACTIVE: &str = "/v1/workflows/active";
    pub const CANCEL: &str = "/v1/workflows/cancel";
    pub const EVALUATE: &str = "/v1/workflows/evaluate";
    pub const ORC_DECIDE: &str = "/v1/orc/decide";
    pub const REGISTER_DEVICE: &str = "/v1/devices/register";
    pub const REVOKE_DEVICE: &str = "/v1/devices/revoke";
    /// Full Brain only; forwarded to `/internal/brain/v1/triggers/fire`.
    pub const TRIGGERS_FIRE: &str = "/v1/triggers/fire";
    /// Full Brain only; forwarded to `/internal/brain/v1/triggers/pending`.
    pub const TRIGGERS_PENDING: &str = "/v1/triggers/pending";
    /// Full Brain only; forwarded to `/internal/brain/v1/workflows/intervene`.
    pub const INTERVENE: &str = "/v1/workflows/intervene";
}

/// Client capability flags advertised on start / trigger requests.
pub mod capabilities {
    /// Master activation flag for Full-mode v3 Brain-driven flows.
    pub const FULL_V3: &str = "full_v3";
    pub const NARRATION: &str = "narration";
    pub const INTERVENE: &str = "intervene";
    pub const DONE_FACTS: &str = "done_facts";
    pub const PROJECT_PROBE: &str = "project_probe";
    pub const NEW_PROJECT: &str = "new_project";
    pub const ACCEPTANCE: &str = "acceptance";
    pub const FILE_ISSUE: &str = "file_issue";
    pub const OPTIONAL_MAX_TURNS: &str = super::CAPABILITY_OPTIONAL_MAX_TURNS;
}

/// Allowlisted factual refusal reason codes reported on step receipts.
pub mod receipt_reasons {
    pub const VERIFY_GATE_PIN_BROKEN: &str = "verify_gate.pin_broken";
    pub const VERIFY_GATE_CONFINEMENT_FAILED: &str = "verify_gate.confinement_failed";
}

/// Closed-vocabulary v3 run event kinds.
pub mod event_kind {
    pub const NARRATION: &str = "narration";
    pub const INTERVENTION_APPLIED: &str = "intervention.applied";
    pub const INSIST_ACKNOWLEDGED: &str = "insist.acknowledged";
    pub const RUN_INTERRUPTED: &str = "run.interrupted";
    pub const STEP_SKIPPED: &str = "step.skipped";
}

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
    /// Upper bound of an explicit `ExactCall::ProviderTurn::max_turns`; the lower bound is 1.
    /// Omitted (`None`) means no turn limit.
    pub const MAX_PROVIDER_TURNS: u16 = 500;
    pub const MAX_WAIT_OPTIONS: usize = 8;
    pub const MAX_WAIT_OPTION_LABEL_CHARS: usize = 128;
    pub const MAX_QUESTION_CHARS: usize = 1_000;
    pub const MAX_ANSWER_CHARS: usize = 4_000;
    pub const MAX_RUN_EVENTS: usize = 256;
    /// Root runs have depth 0; a child may be spawned only while
    /// `child_depth <= MAX_WORKFLOW_DEPTH`.
    pub const MAX_WORKFLOW_DEPTH: u8 = 3;
    /// Questions on one `await_human` or `requirements` receipt.
    pub const MAX_WAIT_QUESTIONS: usize = 8;
    /// Options of one wait question, and the length of each.
    pub const MAX_WAIT_QUESTION_OPTIONS: usize = 8;
    pub const MAX_WAIT_QUESTION_OPTION_CHARS: usize = 256;
    /// Runs returned by `POST /v1/workflows/active`.
    pub const MAX_ACTIVE_RUNS: usize = 50;
    /// Largest `debug` receipt object, serialized (`desktop-debug`). Fits
    /// the cell's own limits (5 intake questions of 500 characters with 4
    /// options each, all 3-byte UTF-8) with room for the other fields.
    pub const MAX_DEBUG_RECEIPT_BYTES: usize = 32 * 1024;
    /// Largest `coding` receipt object, serialized (`desktop-coding`): 16
    /// checks with 1000-character evidence at JSON's worst escaping (6 bytes
    /// per character, `\u001b` terminal output), plus the rest.
    pub const MAX_CODING_RECEIPT_BYTES: usize = 128 * 1024;
    /// Largest `coding` result on a `complete` body (ids, counts, hashes).
    pub const MAX_CODING_RESULT_BYTES: usize = 32 * 1024;
    /// Length of each `run_context` field.
    pub const MAX_RUN_CONTEXT_FIELD_CHARS: usize = 256;
    /// `review_issues` on one receipt, and the length of each item's
    /// `id`, `severity` and `category` in UTF-16 code units. The cell's own
    /// limits (`DesktopReviewSettle.IsValidWire`): it refuses a receipt
    /// over them, so the gateway refuses it first.
    pub const MAX_REVIEW_ISSUES: usize = 32;
    pub const MAX_REVIEW_ISSUE_CHARS: usize = 32;
    /// `capabilities` on a start request, and the length of each.
    pub const MAX_CAPABILITIES: usize = 16;
    pub const MAX_CAPABILITY_CHARS: usize = 32;
    /// Inclusive upper bound of `autonomy_dial` (`0..=100`); `101..=255` is rejected, never clamped.
    pub const MAX_AUTONOMY_DIAL: u8 = 100;
    pub const MAX_OPEN_INTERRUPTIONS: usize = 32;
    pub const MAX_SUPPORTED_TOOLS: usize = 64;
    pub const MAX_REMAINING_STAGES: usize = 32;
    pub const MAX_CHECK_SPECS: usize = 32;
    pub const MAX_CHECK_RESULTS: usize = 32;
    pub const MAX_DONE_CHECKS: usize = 32;
    pub const MAX_PROBES: usize = 16;
    pub const MAX_PROJECT_IDS: usize = 128;
    pub const MAX_DUE_TRIGGERS: usize = 64;
    pub const MAX_LANGUAGES: usize = 32;
    pub const MAX_INSTRUCTION_KINDS: usize = 32;
    pub const MAX_NARRATION_LABEL_CHARS: usize = 128;
    pub const MAX_NARRATION_MESSAGE_CHARS: usize = 1_000;
    pub const MAX_NARRATION_WHY_CHARS: usize = 1_000;
    pub const MAX_INSISTENCE_CHARS: usize = 1_000;
    pub const MAX_INTERVENTION_INSTRUCTION_CHARS: usize = 4_000;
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

/// Which product surface a seat belongs to, and therefore which **disjoint**
/// Elsa cell pool serves it. Carried in the verified seat token (`surface`
/// claim; missing ⇒ `desktop`) and sealed into every run token, so a Desktop
/// run can never be routed to a SaaS cell and vice versa.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CellPool {
    /// Tamma Desktop clients.
    #[default]
    Desktop,
    /// Tamma SaaS (hosted) clients.
    Saas,
}

/// Alias: the client surface *is* the pool selector.
pub type ClientSurface = CellPool;

impl CellPool {
    /// Wire / header spelling (`desktop` | `saas`).
    pub const fn as_str(self) -> &'static str {
        match self {
            CellPool::Desktop => "desktop",
            CellPool::Saas => "saas",
        }
    }

    /// Parse the wire / header spelling.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "desktop" => Some(CellPool::Desktop),
            "saas" => Some(CellPool::Saas),
            _ => None,
        }
    }
}

/// Agent role a step must be executed as.
///
/// Includes all 15 canonical roles (D15-1) plus the legacy v1/v2 wire roles
/// (`planner`, `implementer`, `repairer`) for signed reference packs and
/// backward compatibility. Legacy aliases such as `"security"` deserialize to
/// their canonical role (`pentester`). `"triager"` and unknown roles are
/// rejected on active directives and receipts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    // 15 canonical roles (D15-1).
    #[serde(alias = "chat")]
    Orchestrator,
    #[serde(alias = "analyst")]
    ProductOwner,
    #[serde(alias = "debugger", alias = "senior_developer")]
    Developer,
    Devops,
    Sre,
    Tester,
    Architect,
    Reviewer,
    #[serde(alias = "security")]
    Pentester,
    #[serde(alias = "writer")]
    TechWriter,
    UxDesigner,
    Researcher,
    Dba,
    ScrumMaster,
    Support,
    // Legacy v1/v2 wire roles kept for signed reference packs & v1/v2 clients.
    Planner,
    Implementer,
    Repairer,
}

impl Role {
    /// All 15 canonical roles (D15-1).
    pub const CANONICAL_ROLES: [Role; 15] = [
        Role::Orchestrator,
        Role::ProductOwner,
        Role::Developer,
        Role::Devops,
        Role::Sre,
        Role::Tester,
        Role::Architect,
        Role::Reviewer,
        Role::Pentester,
        Role::TechWriter,
        Role::UxDesigner,
        Role::Researcher,
        Role::Dba,
        Role::ScrumMaster,
        Role::Support,
    ];

    /// Map legacy v1/v2 wire roles to their canonical D15-1 role.
    pub const fn canonical(self) -> Role {
        match self {
            Role::Planner => Role::Architect,
            Role::Implementer | Role::Repairer => Role::Developer,
            other => other,
        }
    }

    /// Whether `self` is one of the 15 canonical D15-1 roles.
    pub const fn is_canonical(self) -> bool {
        !matches!(self, Role::Planner | Role::Implementer | Role::Repairer)
    }

    /// Canonical wire string spelling of `self`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Orchestrator => "orchestrator",
            Role::ProductOwner => "product_owner",
            Role::Developer => "developer",
            Role::Devops => "devops",
            Role::Sre => "sre",
            Role::Tester => "tester",
            Role::Architect => "architect",
            Role::Reviewer => "reviewer",
            Role::Pentester => "pentester",
            Role::TechWriter => "tech_writer",
            Role::UxDesigner => "ux_designer",
            Role::Researcher => "researcher",
            Role::Dba => "dba",
            Role::ScrumMaster => "scrum_master",
            Role::Support => "support",
            Role::Planner => "planner",
            Role::Implementer => "implementer",
            Role::Repairer => "repairer",
        }
    }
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

/// Revoke a lost or compromised device of the caller's seat.
///
/// Seat callers (bearer + DPoP from an active device) may omit `tenant_id` /
/// `seat_id`; if present they must name the caller's own seat. Admin callers
/// must supply both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevokeDeviceRequest {
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RevokeDeviceResponse {
    /// `true` if an active device was revoked by this call; `false` if the
    /// seat has no such active device (unknown or already revoked).
    pub revoked: bool,
}

/// Erase everything the engines hold for a seat (account deletion). Admin
/// bearer only; both ids are required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EraseSeatRequest {
    pub tenant_id: String,
    pub seat_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EraseSeatResponse {
    /// Always `true` on success: the seat's state is erased (or there was
    /// none). Repeating the call is safe.
    pub erased: bool,
    /// Set (`true`) only by the edge router at `brain.tamma.dev`: both engines
    /// erased the seat **and** the erasure is in the erasure log, so a backup
    /// restore will repeat it. The engines never set it. A caller must treat
    /// an erase as complete only when this is `true`; an answer without it
    /// (for example straight from the gateway while the router's route is
    /// off) means "erased here, not yet logged": keep the job and retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged: Option<bool>,
}

// ---------------------------------------------------------------------------
// Runs & steps
// ---------------------------------------------------------------------------

/// Start a run of a **server-side** playbook. Only `workflow_id` selects the
/// workflow (`"auto"` lets Brain choose on v3); user-authored workflow
/// definitions are not accepted (unknown fields are rejected).
///
/// Note: derives `PartialEq` (not `Eq`) because `client_facts` carries
/// [`ProviderOffer`] whose [`ModelOffer`] holds `f32` cost weights.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    pub workflow_id: String,
    pub issue: IssueContext,
    /// Optional client idempotency key; retries with the same key return the
    /// original response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    /// Optional protocol version negotiation (`"v1"`, `"v2"`, or `"v3"`). When omitted,
    /// defaults to `"v1"` (or `x-tamma-protocol-version` header if supplied)
    /// so older v1 clients never receive `await_human` or v2/v3 features.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Where the run comes from on the client. Required by
    /// `desktop-requirements`, optional for every other workflow. The cell
    /// validates it (`400` on a bad value) and echoes it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// What the client can do beyond its protocol version (Tamma #732),
    /// e.g. `acceptance`, `full_v3`. Passed to the cell as sent; the cell
    /// ignores values it does not know. Bounded by [`check_capabilities`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    /// Closed client facts measured on Desktop for v3 Brain-driven decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_facts: Option<ClientStartFacts>,
}

/// Who initiated the workflow start on the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CallerKind {
    Person,
    Agent,
    Unattended,
}

/// Reference to an open local interruption reported as a closed fact at start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenInterruptionRef {
    pub workflow_id: String,
    pub stage_id: String,
    /// `"stopped"` | `"cancelled"` | `"skipped"`.
    pub action: String,
    pub occurred_at_ms: u64,
}

/// Closed client facts reported at run start or trigger fire.
///
/// Derives `PartialEq` (not `Eq`) because `provider_offers` contains float cost weights.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientStartFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_kind: Option<CallerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tutorial_completed: Option<bool>,
    /// Current local autonomy dial (strictly `0..=100`), reported as fact.
    /// Values `101..=255` MUST be rejected with HTTP 400 — NEVER silently clamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy_dial: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_held_locally: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_char_len: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_settled_count: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_offers: Vec<ProviderOffer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_facts: Option<ProjectFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_facts: Option<ProjectCheckFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_runs_on_project: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_runs_total: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_interruptions: Vec<OpenInterruptionRef>,
}

/// Strictly validate an optional `autonomy_dial` value against `0..=100`.
/// Rejects `101..=255` with an error; never clamps.
pub fn check_autonomy_dial(dial: Option<u8>) -> Result<(), &'static str> {
    if dial.is_some_and(|d| d > limits::MAX_AUTONOMY_DIAL) {
        return Err("autonomy_dial must be in 0..=100");
    }
    Ok(())
}

impl ClientStartFacts {
    /// Validate bounds and strict `autonomy_dial` (`0..=100`, never clamped).
    pub fn validate(&self) -> Result<(), &'static str> {
        check_autonomy_dial(self.autonomy_dial)?;
        if self.provider_offers.len() > limits::MAX_PROVIDERS
            || self.provider_offers.iter().any(|p| {
                p.provider.is_empty()
                    || p.provider.len() > limits::MAX_ID_CHARS
                    || p.models.len() > limits::MAX_MODELS_PER_PROVIDER
                    || p.models.iter().any(|m| {
                        m.model_id.is_empty()
                            || m.model_id.len() > limits::MAX_ID_CHARS
                            || m.cost_weight.is_some_and(|c| !c.is_finite() || c < 0.0)
                    })
            })
        {
            return Err("invalid provider_offers");
        }
        if self.supported_tools.len() > limits::MAX_SUPPORTED_TOOLS
            || self
                .supported_tools
                .iter()
                .any(|t| t.is_empty() || t.len() > limits::MAX_ID_CHARS)
        {
            return Err("invalid supported_tools");
        }
        if self.open_interruptions.len() > limits::MAX_OPEN_INTERRUPTIONS
            || self.open_interruptions.iter().any(|i| {
                i.workflow_id.is_empty()
                    || i.workflow_id.len() > limits::MAX_ID_CHARS
                    || i.stage_id.is_empty()
                    || i.stage_id.len() > limits::MAX_ID_CHARS
                    || !matches!(i.action.as_str(), "stopped" | "cancelled" | "skipped")
            })
        {
            return Err("invalid open_interruptions");
        }
        if let Some(pf) = &self.project_facts {
            pf.validate()?;
        }
        Ok(())
    }
}

/// Client capability declaring that the client decodes `ExactCall::ProviderTurn`
/// when `max_turns` is omitted or `null` (no turn limit). Clients that do not
/// declare this capability (and in-flight runs started before it existed)
/// receive a legacy integer `max_turns` fallback so older decoders do not fail
/// with `missing field max_turns`.
pub const CAPABILITY_OPTIONAL_MAX_TURNS: &str = "optional_max_turns";

/// Whether `capabilities` advertises `cap`.
pub fn client_has_capability(capabilities: Option<&[String]>, cap: &str) -> bool {
    capabilities.is_some_and(|caps| caps.iter().any(|c| c == cap))
}

/// Whether `capabilities` advertises [`CAPABILITY_OPTIONAL_MAX_TURNS`].
pub fn client_accepts_optional_max_turns(capabilities: Option<&[String]>) -> bool {
    client_has_capability(capabilities, CAPABILITY_OPTIONAL_MAX_TURNS)
}

/// Whether `capabilities` advertises [`capabilities::FULL_V3`].
pub fn client_accepts_full_v3(capabilities: Option<&[String]>) -> bool {
    client_has_capability(capabilities, capabilities::FULL_V3)
}

/// Capabilities accepted from [`CLIENT_CAPABILITIES_HEADER`].
///
/// Only transport-level compatibility capabilities that plain v1 start bodies cannot carry
/// safely are accepted from the HTTP header; workflow feature capabilities such as `file_issue`
/// or `acceptance` must come from the JSON start body.
const HEADER_NEGOTIABLE_CAPABILITIES: &[&str] = &[CAPABILITY_OPTIONAL_MAX_TURNS];

/// Maximum raw byte length of [`CLIENT_CAPABILITIES_HEADER`] accepted before parsing.
const MAX_CAPABILITIES_HEADER_BYTES: usize =
    limits::MAX_CAPABILITIES * (limits::MAX_CAPABILITY_CHARS + 2);

/// Validate and merge comma-separated capability tokens from one [`CLIENT_CAPABILITIES_HEADER`]
/// occurrence into `req.capabilities` (deduplicated), then enforce [`check_capabilities`].
pub fn merge_header_capabilities(
    req: &mut StartRunRequest,
    header: Option<&str>,
) -> Result<(), &'static str> {
    merge_header_capabilities_all(req, header)
}

/// Validate and merge ALL occurrences of [`CLIENT_CAPABILITIES_HEADER`] together under a shared
/// total byte-length limit BEFORE allocating. Tokens not in [`HEADER_NEGOTIABLE_CAPABILITIES`]
/// are ignored (never forwarded to cells), so a newer client advertising a capability this
/// gateway does not know still starts its run.
pub fn merge_header_capabilities_all<'a>(
    req: &mut StartRunRequest,
    headers: impl IntoIterator<Item = &'a str>,
) -> Result<(), &'static str> {
    check_capabilities(req)?;
    let mut total_bytes = 0usize;
    let mut header_tokens = 0usize;
    let mut add_optional_max_turns = false;
    for raw in headers {
        total_bytes = total_bytes.saturating_add(raw.len());
        if total_bytes > MAX_CAPABILITIES_HEADER_BYTES {
            return Err("capability header too long");
        }
        for part in raw.split(',') {
            let cap = part.trim();
            if cap.is_empty() {
                continue;
            }
            if !HEADER_NEGOTIABLE_CAPABILITIES.contains(&cap) {
                continue;
            }
            header_tokens += 1;
            if header_tokens > limits::MAX_CAPABILITIES {
                return Err("too many capabilities");
            }
            if cap == CAPABILITY_OPTIONAL_MAX_TURNS {
                add_optional_max_turns = true;
            }
        }
    }
    if add_optional_max_turns {
        let caps = req.capabilities.get_or_insert_with(Vec::new);
        if !caps.iter().any(|c| c == CAPABILITY_OPTIONAL_MAX_TURNS) {
            if caps.len() >= limits::MAX_CAPABILITIES {
                return Err("too many capabilities");
            }
            caps.push(CAPABILITY_OPTIONAL_MAX_TURNS.to_string());
        }
    }
    check_capabilities(req)
}

/// `capabilities` within [`limits::MAX_CAPABILITIES`] items of at most
/// [`limits::MAX_CAPABILITY_CHARS`] characters.
pub fn check_capabilities_slice(caps: Option<&[String]>) -> Result<(), &'static str> {
    let Some(caps) = caps else {
        return Ok(());
    };
    if caps.len() > limits::MAX_CAPABILITIES {
        return Err("too many capabilities");
    }
    if caps
        .iter()
        .any(|c| c.chars().count() > limits::MAX_CAPABILITY_CHARS)
    {
        return Err("capability too long");
    }
    Ok(())
}

/// `capabilities` within [`limits::MAX_CAPABILITIES`] items of at most
/// [`limits::MAX_CAPABILITY_CHARS`] characters.
pub fn check_capabilities(req: &StartRunRequest) -> Result<(), &'static str> {
    check_capabilities_slice(req.capabilities.as_deref())
}

/// What started a run on the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOrigin {
    Chat,
    Issue,
    Connector,
}

/// Client-side ids of a run, for lookup and display only (ownership stays
/// tenant + seat). Opaque ids; the cell enforces their formats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunContext {
    pub device_id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub origin: RunOrigin,
}

impl RunContext {
    /// Every field is non-empty and within [`limits::MAX_RUN_CONTEXT_FIELD_CHARS`].
    pub fn is_bounded(&self) -> bool {
        let ok = |v: &str| !v.is_empty() && v.len() <= limits::MAX_RUN_CONTEXT_FIELD_CHARS;
        ok(&self.device_id)
            && ok(&self.thread_id)
            && self.project_id.as_deref().map_or(true, ok)
            && self.request_id.as_deref().map_or(true, ok)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StartRunResponse {
    pub protocol_version: String,
    pub run_id: String,
    /// Resolved concrete workflow ID (never `"auto"`). Sealed into `RunClaims`
    /// and persisted by Desktop on v3 starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    /// Pack version this run is pinned to (`pack_id@version`).
    pub pack_version: String,
    /// Workflow version this run is pinned to.
    pub workflow_version: String,
    /// Opaque, encrypted, authenticated cursor. Echo it back verbatim.
    pub run_token: String,
    /// Populated on v1/v2 and on v3 when `decision` is `Execute`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive: Option<StepDirective>,
    /// Populated on v3: allows `Execute`, preflight `AwaitHuman`, `Halt`, or `Complete` at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    /// Optional Brain narration cue for start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
    /// The run's `run_context`, as the cell holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
}

/// High-level execution kind of a [`StepDirective`] so Desktop dispatches on
/// structured metadata rather than `stage_id` strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    ProviderTurn,
    VerifyGate,
    GitAction,
    McpTool,
    ProjectProbe,
    HygieneAction,
    DoneFacts,
    TrackerAction,
    ComposeInstructions,
}

/// Importance level for narration cues and insistence prompts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportanceLevel {
    #[default]
    Normal,
    Important,
    Critical,
}

/// Plain-English narration cue supplied by Brain for Desktop chat/status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NarrationCue {
    /// Short plain-English label for UI/status (e.g. `"Repository hygiene"`).
    pub label: String,
    /// Plain-English message the Orchestrator narrates in chat.
    pub message: String,
    /// Optional explanation of why this step matters (Important/Critical steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default)]
    pub importance: ImportanceLevel,
}

/// Per-step retry and turn-resume budget controlled by Brain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepRetryPolicy {
    pub max_retries: u8,
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    pub max_turn_resumes: u8,
}

/// Whether Brain authorizes direct execution or requires human approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepApprovalMode {
    /// Brain authorizes direct execution without asking (zero local dial check in Full mode).
    Auto,
    /// Brain requires human approval (emitted via `AwaitHuman` before execution).
    AlwaysAsk,
}

/// Per-step authorization policy attached by Brain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepApprovalPolicy {
    pub mode: StepApprovalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_level: Option<u8>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_kind: Option<StepKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<StepRetryPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<StepApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<String>,
    /// Explicit review-vote metadata (D15-2) so specialist roles extract `review_approved` votes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_vote: Option<bool>,
}

/// Provenance of a check requested by [`ExactCall::VerifyGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckSource {
    Confirmed,
    ManifestDiscovered,
    Declared,
}

/// Structured check specification on [`ExactCall::VerifyGate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckSpec {
    pub check_id: String,
    pub source: CheckSource,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Closed probe kinds requested by [`ExactCall::ProjectProbe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectProbeKind {
    GitStatus,
    GitRemote,
    ProjectType,
    AgentInstructions,
    CheckDiscovery,
    HygieneScan,
}

/// Closed hygiene operations requested by [`ExactCall::HygieneAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HygieneOp {
    Scan,
    Propose,
    Apply,
}

/// A typed, governed operation the client executes exactly as specified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExactCall {
    /// One model conversation as `role` on a `tier` model, restricted to the
    /// listed tools and optional turn/time budgets.
    ProviderTurn {
        role: Role,
        tier: ModelTier,
        allowed_tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_turns: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Run a verification gate; every listed check must be reported.
    VerifyGate {
        gate_id: String,
        required_checks: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        checks: Vec<CheckSpec>,
    },
    /// Perform a single atomic git action identified by key (e.g. `init_repo`,
    /// `create_worktree`, `sync`, `commit`, `push`, `open_pull_request`, `merge`).
    GitAction {
        action_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_detached: Option<bool>,
    },
    /// Invoke one MCP tool whose arguments must validate against the
    /// referenced schema.
    McpTool {
        server: String,
        tool: String,
        args_schema_ref: String,
    },
    /// Measure closed project/git/check/hygiene facts locally.
    ProjectProbe { probes: Vec<ProjectProbeKind> },
    /// Execute one repo-hygiene operation (`scan`, `propose`, `apply`).
    HygieneAction { action: HygieneOp },
    /// Measure closed completion gate facts before Brain decides `Complete`.
    DoneFacts { checks: Vec<String> },
    /// Execute a closed tracker action (e.g. `"close_issue"`).
    TrackerAction { action: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Succeeded,
    Failed,
    NeedsRevision,
    Blocked,
}

/// Canonical delivery action keys requested by workflows (one action per stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAction {
    /// Push the verified branch to the remote (`action_key = "push"`).
    Push,
    /// Open a pull request for the pushed branch (`action_key = "open_pull_request"`).
    OpenPullRequest,
    /// Merge the verified change locally or remotely (`action_key = "merge"`).
    Merge,
}

impl DeliveryAction {
    pub const fn action_key(self) -> &'static str {
        match self {
            DeliveryAction::Push => "push",
            DeliveryAction::OpenPullRequest => "open_pull_request",
            DeliveryAction::Merge => "merge",
        }
    }

    pub fn from_action_key(key: &str) -> Option<Self> {
        [Self::Push, Self::OpenPullRequest, Self::Merge]
            .into_iter()
            .find(|a| a.action_key() == key)
    }

    /// Whether a `done` outcome of this action means the change was delivered.
    /// An allowed merge or an opened pull request is delivery; a push alone is not.
    pub const fn counts_as_delivery(self) -> bool {
        matches!(self, Self::OpenPullRequest | Self::Merge)
    }
}

/// Per-action outcome reported by the client after applying the user's
/// autonomy dial against the requested action's threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Action was allowed by the dial (or previously approved) and ran.
    Done,
    /// Action requires explicit approval; workflow suspends on a durable bookmark.
    NeedsApproval,
    /// Action was denied by policy/dial; workflow routes to its stage fallback
    /// (not a run failure), ending as `not_delivered` if all delivery options are denied.
    Denied,
}

/// Typed artifact kind reported in [`DocumentSummary`].
///
/// Canonical role → kind: planner → `plan`, implementer / repairer → `patch`,
/// tester → `test_report`, reviewer → `review`, orchestrator → `summary`.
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

impl DocumentKind {
    /// Canonical document kind emitted by a client role.
    pub const fn canonical_for_role(role: Role) -> Self {
        match role {
            Role::Planner
            | Role::Architect
            | Role::ProductOwner
            | Role::UxDesigner
            | Role::Researcher
            | Role::ScrumMaster => DocumentKind::Plan,
            Role::Implementer
            | Role::Repairer
            | Role::Developer
            | Role::Devops
            | Role::Sre
            | Role::Dba => DocumentKind::Patch,
            Role::Tester => DocumentKind::TestReport,
            Role::Reviewer | Role::Pentester => DocumentKind::Review,
            Role::Orchestrator | Role::TechWriter | Role::Support => DocumentKind::Summary,
        }
    }

    /// Global compatibility aliases accepted when a stage requires `self`
    /// (`plan` satisfies a legacy `summary` requirement).
    pub const fn compatibility_aliases(self) -> &'static [DocumentKind] {
        match self {
            DocumentKind::Summary => &[DocumentKind::Plan],
            _ => &[],
        }
    }

    /// Whether an emitted document of kind `self` satisfies `required`,
    /// considering global aliases and optional per-stage aliases.
    pub fn satisfies(self, required: DocumentKind, stage_aliases: &[DocumentKind]) -> bool {
        self == required
            || required.compatibility_aliases().contains(&self)
            || stage_aliases.contains(&self)
    }
}

/// Explicit tri-state reading of [`StepReceipt::review_approved`]. A missing
/// value is never approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewApproval {
    Approved,
    ChangesRequested,
    Unknown,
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

/// Closed project shape measured locally during probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectType {
    CodeSingle,
    CodeMonorepo,
    DocsOnly,
    ConfigOnly,
    Empty,
    Unknown,
}

/// Closed project/git facts measured on Desktop (zero paths, filenames, or code).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_type: Option<ProjectType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_git_repo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_remote: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_detached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_agent_instructions: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instruction_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
}

impl ProjectFacts {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.instruction_kinds.len() > limits::MAX_INSTRUCTION_KINDS
            || self
                .instruction_kinds
                .iter()
                .any(|k| k.is_empty() || k.len() > limits::MAX_ID_CHARS)
        {
            return Err("invalid project_facts.instruction_kinds");
        }
        if self.languages.len() > limits::MAX_LANGUAGES
            || self
                .languages
                .iter()
                .any(|l| l.is_empty() || l.len() > limits::MAX_ID_CHARS)
        {
            return Err("invalid project_facts.languages");
        }
        Ok(())
    }
}

/// Pure command-selection and pin-integrity facts (never commands or paths).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectCheckFacts {
    #[serde(default)]
    pub has_confirmed_test: bool,
    #[serde(default)]
    pub test_candidate_count: u8,
    #[serde(default)]
    pub test_unambiguous: bool,
    #[serde(default)]
    pub test_pin_eligible: bool,
    #[serde(default)]
    pub has_confirmed_lint: bool,
    #[serde(default)]
    pub lint_candidate_count: u8,
    #[serde(default)]
    pub lint_unambiguous: bool,
    #[serde(default)]
    pub lint_pin_eligible: bool,
    #[serde(default)]
    pub pin_intact: bool,
}

/// Closed factual reviewer verdict parsed from the reviewer's reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    NeedsDiscussion,
    Rejected,
    Unclear,
}

/// Closed status of one check executed inside [`ExactCall::VerifyGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcomeStatus {
    Passed,
    Failed,
    TimedOut,
    Skipped,
    Missing,
}

/// Per-check factual outcome reported on a `StepReceipt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckResultFact {
    pub check_id: String,
    pub status: CheckOutcomeStatus,
    pub duration_ms: u64,
    pub timed_out: bool,
}

/// Closed status of one completion gate measured during [`ExactCall::DoneFacts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DoneGateStatus {
    Passed,
    Failed,
    Skipped,
    NotApplicable,
}

/// Per-gate factual outcome reported for [`ExactCall::DoneFacts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoneCheckFact {
    pub gate_id: String,
    pub status: DoneGateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

/// Closed pre-merge git/hygiene facts reported before delivery actions.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreMergeFacts {
    #[serde(default)]
    pub checked_tree_matches: bool,
    #[serde(default)]
    pub secret_scan_clean: bool,
    #[serde(default)]
    pub base_current: bool,
    #[serde(default)]
    pub remote_exists: bool,
    #[serde(default)]
    pub head_detached: bool,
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
    /// Per-action outcome reported after applying the user's autonomy dial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_outcome: Option<ActionOutcome>,
    /// Optional action key associated with `action_outcome` (e.g. `push`,
    /// `open_pull_request`, `merge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
    /// `git-commit-push` / `repo-hygiene` step or workflow outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::repo_hygiene::RepoOutcome>,
    /// `git-commit-push` / `repo-hygiene` counts per category (never paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<crate::repo_hygiene::HygieneCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_added: Option<crate::repo_hygiene::HygieneCount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_untracked: Option<crate::repo_hygiene::HygieneCount>,
    /// `desktop-triage` stages only: fixed label values (never issue text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<crate::triage::TriageReceipt>,
    /// `sync` stage only: whether the sync changed the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    /// `desktop-requirements` stages only (or requirements phase of `desktop-work`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<RequirementsReceipt>,
    /// `desktop-debug` stages only (or debug phase of `desktop-work`). Passed to
    /// the cell as sent: the cell keeps only its closed values, ids and counts
    /// and refuses the rest (`400 invalid_receipt`). The gateway checks only the
    /// workflow/phase and the size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<serde_json::Map<String, serde_json::Value>>,
    /// `desktop-coding` stages only (or coding phase of `desktop-work`): `checks`,
    /// `tests_written`, `tests_failed`, `fail_reason`, `red_tests_sha256`,
    /// `red_change_reason`. Passed to the cell as sent; the cell checks the values
    /// (`400 invalid_receipt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<serde_json::Map<String, serde_json::Value>>,
    /// Review stages: the issues the review left open, as ids and closed
    /// values, never text (Tamma #739). Passed to the cell as sent within
    /// the cell's limits ([`crate::triage::check_review_issues`]); the
    /// cell checks the values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_issues: Option<Vec<ReviewIssueRef>>,
    /// The `accept` stage's counts, never criterion text (Tamma #732).
    /// Passed to the cell as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<AcceptanceCounts>,
    /// Closed project facts measured by [`ExactCall::ProjectProbe`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_facts: Option<ProjectFacts>,
    /// Closed check/pin facts measured by [`ExactCall::ProjectProbe`] or `VerifyGate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_facts: Option<ProjectCheckFacts>,
    /// Per-check factual outcomes from [`ExactCall::VerifyGate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_results: Option<Vec<CheckResultFact>>,
    /// Per-gate factual outcomes from [`ExactCall::DoneFacts`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_checks: Option<Vec<DoneCheckFact>>,
    /// Closed pre-merge facts measured before delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premerge_facts: Option<PreMergeFacts>,
    /// Nested hygiene receipt for `new-project` hygiene stages (`hygiene_scan`,
    /// `hygiene_propose`, `hygiene_apply`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hygiene: Option<crate::repo_hygiene::RepoHygieneReceipt>,
    /// Closed factual reviewer verdict parsed from the reviewer's reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_verdict: Option<ReviewVerdict>,
    /// Tools requested by Brain that Desktop does not support.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_tools: Option<Vec<String>>,
    /// Whether the local execution was interrupted before completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<bool>,
    /// Whether the local execution exceeded Brain's `timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// Number of execution attempts Desktop used within `retry_policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts_used: Option<u8>,
    /// Current user autonomy dial (`0..=100`) when reported mid-run.
    /// Values `101..=255` MUST be rejected with HTTP 400 — NEVER clamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy_dial: Option<u8>,
    /// Actual AI-turn role admitted by Desktop's provider hub (`None` on bookkeeping steps; D15-1/D15-2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_role: Option<Role>,
}

/// One issue a review left open. Each field is optional on the wire, as on
/// the cell: the cell decides what a missing value means.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ReviewIssueRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Final acceptance counts on an `accept` receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceCounts {
    pub criteria: i32,
    pub met: i32,
    pub unmet: i32,
    pub untested: i32,
}

/// `desktop-requirements` step results: `assess` reports `verdict`, `ask`
/// reports `questions`, `incorporate` reports `new_questions`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequirementsReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<RequirementsVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<WaitQuestion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_questions: Option<bool>,
    /// `assess`: a bug report whose cause is not known (the run then names
    /// `desktop-debug` as `next_workflow_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause_unknown: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequirementsVerdict {
    Proceed,
    Clarify,
    Escalate,
}

impl StepReceipt {
    /// Explicit tri-state review approval (`None` → [`ReviewApproval::Unknown`]).
    pub fn review_approval(&self) -> ReviewApproval {
        match self.review_approved {
            Some(true) => ReviewApproval::Approved,
            Some(false) => ReviewApproval::ChangesRequested,
            None => ReviewApproval::Unknown,
        }
    }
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

/// Reference to a workflow stage (used in `remaining_stages` and `skipped_stage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StageRef {
    pub stage_id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NextStepResponse {
    pub protocol_version: String,
    pub run_token: String,
    pub decision: Decision,
    /// The run's `run_context`, as the cell holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// Remaining stages reported on v3 (e.g. after skip/cancel/intervene).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_stages: Vec<StageRef>,
    /// Stage skipped by the preceding `/respond` or `/intervene` call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_stage: Option<StageRef>,
    /// Optional Brain narration cue accompanying this response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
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
    /// Non-terminal pause: the workflow is suspended on a durable bookmark
    /// waiting for the user's answer via `POST /v1/workflows/respond`.
    AwaitHuman(AwaitHumanDirective),
}

/// Kind of human decision/input the paused workflow is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HumanWaitKind {
    Question,
    PlanDecision,
    ActionApproval,
    Escalation,
}

/// One selectable choice offered by an `AwaitHumanDirective`.
/// Stable `id` is the contract echoed back in `RespondRequest::choice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WaitOption {
    pub id: String,
    pub label: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Brain-supplied risk/importance context shown on important waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InsistenceContext {
    pub level: ImportanceLevel,
    /// Plain-English explanation of why this step matters.
    pub why: String,
    /// Concrete risk of skipping/declining.
    pub risk_summary: String,
    /// True when this wait is Brain's follow-up insistence prompt after an earlier decline.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_follow_up: bool,
}

/// Non-terminal human wait directive with question, options and expiry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AwaitHumanDirective {
    pub wait_id: String,
    pub step_seq: u32,
    pub stage_id: String,
    pub kind: HumanWaitKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<WaitOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumption_reason: Option<String>,
    pub expires_at_ms: u64,
    /// Questions to answer in one go (`desktop-requirements`). The answer goes
    /// back in `respond.answer`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<WaitQuestion>,
    /// Whether Brain allows Desktop's auto-answer path on this wait.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_auto_answer: bool,
    /// When true, Desktop keeps free-text answers local and sends only `choice`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub answer_stays_local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insistence: Option<InsistenceContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

/// One question of a wait, with its suggested answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitQuestion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub options: Vec<String>,
}

impl WaitQuestion {
    /// Within the question limits, with a valid id when present.
    pub fn is_bounded(&self) -> bool {
        self.id.as_deref().map_or(true, |i| {
            !i.is_empty() && i.len() <= limits::MAX_ID_CHARS && !i.chars().any(char::is_control)
        }) && !self.text.trim().is_empty()
            && self.text.chars().count() <= limits::MAX_QUESTION_CHARS
            && self.options.len() <= limits::MAX_WAIT_QUESTION_OPTIONS
            && self
                .options
                .iter()
                .all(|o| o.chars().count() <= limits::MAX_WAIT_QUESTION_OPTION_CHARS)
    }
}

/// Who answered a paused decision/approval request (recorded for audit only;
/// workflows accept both identically).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnsweredBy {
    Auto,
    User,
}

/// Client-side pause state when resuming a suspended or interrupted run with
/// no active `wait_id` (within a bounded suspension window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeState {
    Suspended,
    Interrupted,
}

/// Client request resuming a run paused on `Decision::AwaitHuman` or a
/// client-suspended / interrupted run (`resume_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RespondRequest {
    pub run_token: String,
    /// Wait id from `AwaitHumanDirective.wait_id`. Required when answering an
    /// active wait; omit when resuming via `resume_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<String>,
    /// Selected option `id` from `AwaitHumanDirective.options`. Required when
    /// answering an active wait; omit when resuming via `resume_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    /// Optional guidance or answer (up to `MAX_ANSWER_CHARS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Audit-only attribution: `"auto"` (Desktop orchestrator within user's
    /// automation level) or `"user"` (human answered). Accepted identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<AnsweredBy>,
    /// Resume a client-suspended or interrupted run (with no `wait_id`) within
    /// the bounded suspension window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_state: Option<ResumeState>,
    /// Optional client idempotency key; retries with the same key return the
    /// original response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
}

/// One lifecycle or stage event recorded by the cell for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunEvent {
    pub seq: u32,
    pub at_ms: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<AnsweredBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// `run.context_bound`: the run's origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RunOrigin>,
    /// `run.finished` of a Desktop issue cycle (Tamma #737): `judged`,
    /// `accepted_by_person` or `not_judged`; absent when the change was
    /// never accepted. Passed through as the cell sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<String>,
}

/// Query run/stage events for a run owned by the authenticated seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunEventsRequest {
    pub run_token: String,
    /// Return only events with `seq > after_seq`.
    #[serde(default)]
    pub after_seq: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunEventsResponse {
    pub protocol_version: String,
    pub run_id: String,
    pub workflow_version: String,
    pub events: Vec<RunEvent>,
    /// The run's `run_context`, as the cell holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
}

/// List the caller's unfinished root runs (to resume after a client
/// restart). The filters only narrow the list.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActiveRunsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// What an unfinished run is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitingFor {
    /// A person's answer (`wait` is set): answer with `respond`.
    Human,
    /// The client's next step: continue with `next-step`.
    Step,
    /// Its child runs (`children`).
    Children,
}

/// The open wait of a run waiting for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveWait {
    pub wait_id: String,
    pub stage_id: String,
    pub kind: HumanWaitKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<WaitOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<WaitQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumption_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

/// One unfinished run. Resume it with the `run_token` the client kept for
/// `run_id`; this list carries no token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveRun {
    pub run_id: String,
    pub workflow_id: String,
    pub workflow_version: String,
    pub stage_id: String,
    pub stage_label: String,
    pub waiting_for: WaitingFor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<ActiveWait>,
    /// Unfinished child runs (`waiting_for: children`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ActiveRun>,
    /// Question rounds so far (`desktop-requirements`); 0 otherwise.
    #[serde(default)]
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveRunsResponse {
    pub protocol_version: String,
    /// Newest first, at most [`limits::MAX_ACTIVE_RUNS`].
    pub runs: Vec<ActiveRun>,
}

/// End a root or child run the caller owns. Answers its terminal decision:
/// `halt` with code `cancelled`, or how the run had already ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelRunRequest {
    pub run_token: String,
    /// Checkout-local monotonic hygiene sequence captured when stopping a
    /// `repo-hygiene` or `new-project` run (defense-in-depth against in-flight retries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_hygiene_seq: Option<u64>,
}

// ---------------------------------------------------------------------------
// Triggers & mid-run intervention (Protocol v3, Full Brain only)
// ---------------------------------------------------------------------------

/// Event kind submitted to `POST /v1/triggers/fire`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    ProjectAdded,
    ProjectOpened,
    ProjectRemoved,
    RepoPulled,
    IssueQueued,
    ManualProjectCheck,
    QueuedWorkReady,
}

/// How Desktop observed incoming commits for [`TriggerKind::RepoPulled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullSource {
    /// New commits arrived on the local branch while Desktop was running.
    LivePull,
    /// New commits arrived while Desktop was closed, detected on project open.
    OnProjectOpen,
}

/// Closed, fact-only summary of incoming commits from a pull (zero OIDs, paths,
/// filenames, or diffs). Required (`Some`) on [`FireTriggerRequest`] iff
/// `trigger == TriggerKind::RepoPulled`, and forbidden (`None`) otherwise.
///
/// Intentionally does NOT derive `Default` so `source` is always explicit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullFacts {
    pub source: PullSource,
    /// Number of incoming commits received on the local branch since last checked HEAD.
    pub commits_received: u32,
    /// Number of files added or modified across the incoming commit range.
    pub files_changed: u32,
    /// True when `.gitignore` or another ignore-config file changed in the range.
    pub ignore_files_changed: bool,
    /// True when any added/modified file matches secret or generated/local hygiene rules.
    pub hygiene_relevant_files_changed: bool,
    /// True when any newly tracked file was added in the incoming range.
    pub tracked_files_added: bool,
    /// Checkout-local monotonic counter incremented on each observed pull/HEAD advance.
    pub hygiene_seq: u64,
}

/// Request body for `POST /v1/triggers/fire`.
///
/// Derives `PartialEq` (not `Eq`) because `client_facts` contains [`ProviderOffer`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FireTriggerRequest {
    pub trigger: TriggerKind,
    pub run_context: RunContext,
    /// Present when claiming a promoted queued item from `/v1/triggers/pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_fire_id: Option<String>,
    /// Present when claiming promoted queued work (`TriggerKind::QueuedWorkReady`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    /// Required (`Some`) iff `trigger == TriggerKind::RepoPulled`; forbidden (`None`)
    /// for every other `TriggerKind` (rejected with HTTP 400 on violation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_facts: Option<PullFacts>,
    /// Required non-empty idempotency key (rejected with HTTP 400 if empty/missing).
    pub client_request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_facts: Option<ClientStartFacts>,
}

impl FireTriggerRequest {
    /// Enforce wire invariants for `POST /v1/triggers/fire`:
    /// - `client_request_id` is non-empty and bounded;
    /// - `pull_facts` is `Some` iff `trigger == TriggerKind::RepoPulled`;
    /// - `run_context`, optional ids, `capabilities`, and `client_facts` (incl. `autonomy_dial` `0..=100`) are valid.
    pub fn validate(&self) -> Result<(), &'static str> {
        let id_ok = |s: &str| {
            !s.trim().is_empty()
                && s.len() <= limits::MAX_ID_CHARS
                && !s.chars().any(char::is_control)
        };
        if !id_ok(&self.client_request_id) {
            return Err("client_request_id is required and must be non-empty");
        }
        match (self.trigger, &self.pull_facts) {
            (TriggerKind::RepoPulled, None) => {
                return Err("pull_facts is required when trigger is repo_pulled");
            }
            (t, Some(_)) if t != TriggerKind::RepoPulled => {
                return Err("pull_facts is only allowed when trigger is repo_pulled");
            }
            _ => {}
        }
        if !self.run_context.is_bounded() {
            return Err("invalid run_context");
        }
        if self.trigger_fire_id.as_deref().is_some_and(|s| !id_ok(s)) {
            return Err("invalid trigger_fire_id");
        }
        if self.queue_id.as_deref().is_some_and(|s| !id_ok(s)) {
            return Err("invalid queue_id");
        }
        check_capabilities_slice(self.capabilities.as_deref())?;
        if let Some(facts) = &self.client_facts {
            facts.validate()?;
        }
        Ok(())
    }
}

/// Decision returned by `POST /v1/triggers/fire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum TriggerDecision {
    /// Brain started a workflow (e.g. `new-project` or `repo-hygiene`).
    StartRun(Box<StartRunResponse>),
    /// An active run already exists for this `(seat, project, workflow)`.
    AttachExisting {
        run_id: String,
        workflow_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narration: Option<NarrationCue>,
    },
    /// Accepted into Brain's server-side concurrency queue.
    Queued {
        queue_id: String,
        workflow_id: String,
        position: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narration: Option<NarrationCue>,
    },
    /// Deferred by Brain (e.g. pull coalescing / backoff window).
    Deferred {
        retry_after_ms: u64,
        reason_code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narration: Option<NarrationCue>,
    },
    /// Brain decided not to start (e.g. irrelevant pull or stopped interruption open).
    NoOp {
        reason_code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narration: Option<NarrationCue>,
    },
}

/// Request body for `POST /v1/triggers/pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingTriggersRequest {
    pub device_id: String,
    /// Opaque `project_id`s currently attached on this Desktop instance.
    pub project_ids: Vec<String>,
}

/// Kind of promoted trigger returned by `POST /v1/triggers/pending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PendingTriggerKind {
    QueuedWork,
    /// Pending relevant pull(s) that arrived while an earlier hygiene/onboarding check was active.
    PullHygieneFollowUp,
}

/// One promoted trigger ready for Desktop to claim via `POST /v1/triggers/fire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DueTrigger {
    pub kind: PendingTriggerKind,
    pub trigger_fire_id: String,
    pub project_id: String,
    pub workflow_id: String,
    /// Present (`Some`) iff `kind == PendingTriggerKind::QueuedWork`; `None` for `PullHygieneFollowUp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    pub narration: NarrationCue,
}

/// Response body for `POST /v1/triggers/pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingTriggersResponse {
    pub protocol_version: String,
    pub due: Vec<DueTrigger>,
    /// Brain-controlled interval before polling again.
    pub next_poll_ms: u64,
}

/// Kind of mid-run user intervention sent to `POST /v1/workflows/intervene`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InterventionKind {
    Steer,
    SkipStep,
    Replan,
    SwitchFlow,
}

/// Request body for `POST /v1/workflows/intervene`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InterveneRequest {
    pub run_token: String,
    pub kind: InterventionKind,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
}

impl std::fmt::Debug for InterveneRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterveneRequest")
            .field("run_token", &"<redacted>")
            .field("kind", &self.kind)
            .field("instruction", &"<redacted>")
            .field("client_request_id", &self.client_request_id)
            .finish()
    }
}

/// Response body for `POST /v1/workflows/intervene`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InterveneResponse {
    pub protocol_version: String,
    pub run_token: String,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_stages: Vec<StageRef>,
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

/// Explicit terminal outcome of a completed workflow run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Succeeded,
    /// The change was verified, but all delivery actions (`push`,
    /// `open_pull_request`, `merge`) were denied so it remains on the local
    /// branch. Normal terminal finish, not a failure.
    NotDelivered,
    Escalated,
    Halted,
    WaitExpired,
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
    /// Terminal outcome (`succeeded` or `not_delivered`, populated on v2 runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    /// `desktop-requirements`: digest of the requirements document (the
    /// document stays on the computer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentSummary>,
    /// `desktop-requirements`: written on stated assumptions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumed: Option<bool>,
    /// `desktop-requirements`: the workflow the client starts next, with the
    /// same `run_context`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_workflow_id: Option<String>,
    /// `desktop-requirements`: the stage the run completed at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<String>,
    /// `desktop-debug`: digest of the fix patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<DocumentSummary>,
    /// `desktop-debug`: digest of the regression test report (absent when
    /// the user went on without a reproduction).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_test: Option<DocumentSummary>,
    /// `desktop-coding`: the cell's coding result (counts, checklist ids and
    /// statuses, document hashes; never evidence text), as the cell sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<serde_json::Map<String, serde_json::Value>>,
    /// Reason code when `assumed == Some(true)` (v3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumption_reason: Option<String>,
    /// Optional Brain narration cue on completion (v3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narration: Option<NarrationCue>,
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
    /// A human wait or client suspension exceeded its bounded resume window (v2+).
    WaitExpired,
    /// The owning seat cancelled the run (`POST /v1/workflows/cancel`, v2+).
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HaltReason {
    pub code: HaltCode,
    pub message: String,
    /// Stages left undone when the run halted/cancelled (v3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_stages: Vec<StageRef>,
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
    /// The workflow needs a newer protocol than the client speaks (a v1
    /// client asking for a v2-only workflow). HTTP 426.
    #[serde(rename = "PROTOCOL.UPDATE_REQUIRED")]
    ProtocolUpdateRequired,
    /// The run token is pinned to a cell pool other than the caller's surface.
    #[serde(rename = "CELL.POOL_MISMATCH")]
    CellPoolMismatch,
    #[serde(rename = "CELL.UNSUPPORTED_IN_POOL")]
    CellUnsupportedInPool,
    /// The pinned (or every eligible) Elsa cell is offline; retry later.
    #[serde(rename = "CELL.UNAVAILABLE")]
    CellUnavailable,
    /// The Elsa cell returned an invalid or failed response.
    #[serde(rename = "CELL.UPSTREAM_ERROR")]
    CellUpstreamError,
    /// `cancel`: the run has already finished. HTTP 409.
    InstanceFinished,
    /// Upstream workflow instance was pruned or does not exist. HTTP 404.
    UnknownInstance,
    /// Unused since child runs became cancellable (Tamma #633); kept so
    /// older clients still parse it. HTTP 409.
    NotARoot,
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

    pub use super::CellPool;

    /// Lifecycle of an Elsa cell inside its pool.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum CellStatus {
        /// Accepts new tenants and new runs.
        Active,
        /// No new runs; in-flight runs pinned here continue until completion.
        Draining,
        /// Unreachable; pinned runs receive `503 CELL.UNAVAILABLE`.
        Offline,
    }

    /// One Elsa cell. A cell belongs to exactly one pool for its lifetime.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct CellInfo {
        pub cell_id: String,
        pub pool: CellPool,
        /// Internal base URL of the cell's `Tamma.ElsaServer`
        /// (`/internal/brain/v1/*` is appended).
        pub base_url: String,
        #[serde(default)]
        pub region: String,
        pub status: CellStatus,
        /// Relative capacity weight (`>= 1`).
        pub weight: u32,
        /// Maximum pinned tenants; `0` = unlimited.
        #[serde(default)]
        pub max_tenants: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct AdminCellListResponse {
        pub cells: Vec<CellInfo>,
    }

    /// Register (or update) a cell. New registrations start `active`; a
    /// cell's pool can never change.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct AdminRegisterCellRequest {
        pub cell_id: String,
        pub pool: CellPool,
        pub base_url: String,
        #[serde(default)]
        pub region: String,
        #[serde(default = "default_weight")]
        pub weight: u32,
        #[serde(default)]
        pub max_tenants: u32,
    }

    fn default_weight() -> u32 {
        100
    }

    /// Target of `drain` / `offline`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct AdminDrainCellRequest {
        pub cell_id: String,
    }

    /// Aggregate request, workload, security and audit counters (zero PII).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct AnalyticsTotals {
        pub requests_total: u64,
        pub status_2xx: u64,
        pub status_4xx: u64,
        pub status_5xx: u64,
        pub runs_started: u64,
        pub children_spawned: u64,
        pub idempotent_replays: u64,
        pub auth_failures: u64,
        pub entitlement_denied: u64,
        pub rate_limited: u64,
        pub anomaly_blocked: u64,
        pub devices_revoked: u64,
        pub cell_failures: u64,
        pub audit_written: u64,
        pub audit_dropped: u64,
        /// Runs started by owner-made test seats (benchmarks). Kept out of
        /// `runs_started` so analytics count customers only.
        #[serde(default)]
        pub test_seat_runs_started: u64,
        /// Child sub-workflows spawned by test seats (kept out of `children_spawned`).
        #[serde(default)]
        pub test_seat_children_spawned: u64,
        /// Test-seat requests refused by the stricter test-seat rate limit.
        #[serde(default)]
        pub test_seat_rate_limited: u64,
    }

    /// Per-route volume and bucket-estimated latency percentiles (in ms).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
    pub struct RouteMetricsSnapshot {
        pub route: String,
        pub total: u64,
        pub status_2xx: u64,
        pub status_4xx: u64,
        pub status_5xx: u64,
        pub avg_ms: f64,
        pub p50_ms: f64,
        pub p95_ms: f64,
        pub p99_ms: f64,
    }

    /// Summary of loaded playbook packs by lifecycle state.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct PackAnalyticsSummary {
        pub total: u64,
        pub active: u64,
        pub canary: u64,
        pub draining: u64,
        pub retired: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub active_version: Option<String>,
    }

    /// Summary of registered Elsa cells by status and pool.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct CellAnalyticsSummary {
        pub total: u64,
        pub active: u64,
        pub draining: u64,
        pub offline: u64,
        pub desktop_total: u64,
        pub desktop_active: u64,
        pub saas_total: u64,
        pub saas_active: u64,
    }

    /// Live JSON snapshot for the Brainalytics Admin Console (`GET /v1/admin/analytics`).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
    pub struct AdminAnalyticsResponse {
        pub generated_at_ms: u64,
        pub uptime_seconds: u64,
        /// `"pack"` or `"elsa_cells"`.
        pub backend: String,
        pub audit_healthy: bool,
        pub totals: AnalyticsTotals,
        pub routes: Vec<RouteMetricsSnapshot>,
        pub packs: PackAnalyticsSummary,
        pub cells: CellAnalyticsSummary,
    }
}

// ---------------------------------------------------------------------------
// Internal: Rust gateway <-> .NET `Tamma.ElsaServer` cell boundary
// ---------------------------------------------------------------------------

/// Wire DTOs for the gateway → Elsa cell hop (`/internal/brain/v1/*`).
///
/// These never reach Desktop/SaaS clients. Every request is signed with the
/// pool's HMAC-SHA256 service key (see `cell` headers below); a cell must
/// reject unsigned requests and requests whose `X-Tamma-Pool` differs from
/// its own `CELL_POOL`. Elsa instance ids and bookmark tokens are returned
/// to the gateway only, which seals them inside the encrypted `run_token`.
pub mod internal {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    use super::{
        is_false, AnsweredBy, AutonomyLevel, BudgetHint, CellPool, ChildOutcome, ClientStartFacts,
        DocumentSummary, EscalationDirective, EvaluateKind, ExactCall, HaltReason, HumanWaitKind,
        InsistenceContext, InterventionKind, IssueContext, ModelTier, NarrationCue, ProviderOffer,
        PullFacts, ResumeState, Role, RunContext, SeatTier, StageRef, StepApprovalPolicy, StepKind,
        StepReceipt, StepRetryPolicy, TriggerKind, WaitOption, WaitQuestion,
    };

    /// Path prefix served by every Elsa cell.
    pub const PATH_PREFIX: &str = "/internal/brain/v1";
    pub const PATH_START: &str = "/internal/brain/v1/workflows/start";
    pub const PATH_NEXT_STEP: &str = "/internal/brain/v1/workflows/next-step";
    pub const PATH_RESPOND: &str = "/internal/brain/v1/workflows/respond";
    pub const PATH_EVENTS: &str = "/internal/brain/v1/workflows/events";
    pub const PATH_EVALUATE: &str = "/internal/brain/v1/workflows/evaluate";
    pub const PATH_ORC_DECIDE: &str = "/internal/brain/v1/orc/decide";
    pub const PATH_ACTIVE: &str = "/internal/brain/v1/workflows/active";
    pub const PATH_CANCEL: &str = "/internal/brain/v1/workflows/cancel";
    pub const PATH_ERASE_SEAT: &str = "/internal/brain/v1/seats/erase";
    pub const PATH_TRIGGERS_FIRE: &str = "/internal/brain/v1/triggers/fire";
    pub const PATH_TRIGGERS_PENDING: &str = "/internal/brain/v1/triggers/pending";
    pub const PATH_INTERVENE: &str = "/internal/brain/v1/workflows/intervene";

    /// Hex HMAC-SHA256 over the canonical signing string.
    pub const HEADER_SIG: &str = "x-tamma-brain-sig";
    /// Milliseconds since the Unix epoch at signing time.
    pub const HEADER_TS: &str = "x-tamma-brain-ts";
    /// `desktop` | `saas`; must equal the cell's own pool.
    pub const HEADER_POOL: &str = "x-tamma-pool";
    pub const HEADER_CELL_ID: &str = "x-tamma-cell-id";
    pub const HEADER_TENANT_ID: &str = "x-tamma-tenant-id";

    /// Verified caller identity forwarded to the cell.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCaller {
        pub tenant_id: String,
        pub seat_id: String,
        pub seat_tier: SeatTier,
        pub pool: CellPool,
    }

    /// Start a workflow instance on the cell.
    ///
    /// Derives `PartialEq` (not `Eq`) because `client_facts` carries `ProviderOffer`.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellStartRequest {
        /// Gateway run id (opaque to the cell; for correlation only).
        pub run_id: String,
        pub caller: InternalCaller,
        pub workflow_id: String,
        pub issue: IssueContext,
        /// Negotiated wire protocol version (`"v1"`, `"v2"`, or `"v3"`, omitted = `"v1"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub protocol_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
        /// The client's `capabilities`, as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        /// Closed client facts measured on Desktop for v3 starts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client_facts: Option<ClientStartFacts>,
    }

    /// Verified completion of a child instance, forwarded at fan-in.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalChildResult {
        pub elsa_instance_id: String,
        pub outcome: ChildOutcome,
    }

    /// Resume a bookmarked instance with the client's step receipt.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellNextStepRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        pub step_seq: u32,
        pub stage_id: String,
        /// Client receipt with `child_summaries` removed (the gateway verifies
        /// completion proofs itself and forwards `children` instead).
        pub receipt: StepReceipt,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub children: Vec<InternalChildResult>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellEvaluateRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        pub kind: EvaluateKind,
        pub autonomy: AutonomyLevel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub issue: Option<IssueContext>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub receipt: Option<StepReceipt>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellOrcRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        #[serde(default)]
        pub providers: Vec<ProviderOffer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub budget: Option<BudgetHint>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub previous_provider: Option<String>,
    }

    /// The raw content of one step as produced by an Elsa activity. The
    /// gateway derives `step_id`, appends the per-seat watermark, computes
    /// `directive_hash` and sets expiry before anything reaches the client.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalStep {
        pub stage_id: String,
        pub role: Role,
        pub recommended_tier: ModelTier,
        /// Compiled markdown brief (without working agreements).
        pub brief: String,
        #[serde(default)]
        pub acceptance_checks: Vec<String>,
        #[serde(default)]
        pub exact_calls: Vec<ExactCall>,
        #[serde(default)]
        pub max_retries: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub step_kind: Option<StepKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub narration: Option<NarrationCue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub poll_interval_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retry_policy: Option<StepRetryPolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_policy: Option<StepApprovalPolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output_schema: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub review_vote: Option<bool>,
    }

    /// A child instance started by the cell for a fan-out.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalChildSpawn {
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        pub workflow_id: String,
        pub role: Role,
        pub step: InternalStep,
    }

    /// Resume a human-wait bookmark or a client-suspended/interrupted run.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellRespondRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub wait_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub choice: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answered_by: Option<AnsweredBy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resume_state: Option<ResumeState>,
        /// True when the gateway determined the client's bounded suspension
        /// window expired; instructs the cell to terminate the parked instance
        /// cleanly (`wait_expired` / `run_expired`) and record `run.finished`.
        #[serde(default, skip_serializing_if = "is_false")]
        pub expired: bool,
    }

    /// Query run/stage events recorded on the cell for an owned instance.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellEventsRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        #[serde(default)]
        pub after_seq: u32,
    }

    /// Non-terminal human wait payload produced by an Elsa activity.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalAwaitHuman {
        pub wait_id: String,
        pub stage_id: String,
        pub kind: HumanWaitKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason_code: Option<String>,
        pub question: String,
        #[serde(default)]
        pub options: Vec<WaitOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub action_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub assumed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub assumption_reason: Option<String>,
        /// `None` (or `0`): the wait has no deadline of its own and lasts
        /// until the run deadline.
        #[serde(default)]
        pub expires_at_ms: Option<u64>,
        #[serde(default)]
        pub questions: Option<Vec<WaitQuestion>>,
        #[serde(default, skip_serializing_if = "is_false")]
        pub allow_auto_answer: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        pub answer_stays_local: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub insistence: Option<InsistenceContext>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub narration: Option<NarrationCue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub poll_interval_ms: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "body", rename_all = "snake_case")]
    pub enum InternalCellDecision {
        Execute(InternalStep),
        /// `desktop-requirements` sends a body; every other workflow sends none.
        Complete(#[serde(default)] Option<InternalCompleteBody>),
        /// Verified change finished without delivery (all delivery actions denied).
        NotDelivered,
        Escalate(EscalationDirective),
        Halt(HaltReason),
        SpawnSubWorkflows {
            /// Parent stage awaiting fan-in.
            stage_id: String,
            await_all: bool,
            children: Vec<InternalChildSpawn>,
        },
        AwaitHuman(InternalAwaitHuman),
    }

    /// Response to `start`, `next-step`, `respond`, `cancel`, and `intervene`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellDirectiveResponse {
        /// Elsa workflow instance id (sealed into the run token; never shown
        /// to clients).
        pub elsa_instance_id: String,
        /// Opaque Elsa bookmark to resume from (sealed; never shown).
        pub bookmark_token: String,
        /// Resolved concrete workflow ID returned on start (never `"auto"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workflow_id: Option<String>,
        /// Workflow definition version the instance runs (pinned).
        pub workflow_version: String,
        /// Deployment/package version of the cell's workflow set.
        pub pack_version: String,
        pub decision: InternalCellDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub remaining_stages: Vec<StageRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub skipped_stage: Option<StageRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub narration: Option<NarrationCue>,
    }

    /// Body of a `complete` decision (`desktop-requirements`, `desktop-debug`, `desktop-coding`, v3).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCompleteBody {
        /// Absent on a triage body that only names `next_workflow_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stage_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub document: Option<DocumentSummary>,
        #[serde(default)]
        pub assumed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub next_workflow_id: Option<String>,
        /// `desktop-debug`: the fix patch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub fix: Option<DocumentSummary>,
        /// `desktop-debug`: the regression test report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub regression_test: Option<DocumentSummary>,
        /// `desktop-coding`: the coding result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub coding: Option<serde_json::Map<String, serde_json::Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub assumption_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub narration: Option<NarrationCue>,
    }

    /// The caller's unfinished root runs on this cell.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellActiveRequest {
        pub caller: InternalCaller,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub device_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub project_id: Option<String>,
    }

    /// One unfinished run as the cell reports it. The gateway strips the
    /// instance ids and bookmarks before a client sees it.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalActiveRun {
        pub run_id: String,
        pub elsa_instance_id: String,
        pub workflow_id: String,
        pub workflow_version: String,
        pub stage_id: String,
        pub stage_label: String,
        /// `human`, `step` or `children`.
        pub waiting_for: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub decision: Option<InternalCellDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub child_instance_ids: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub children: Option<Vec<InternalActiveRun>>,
        #[serde(default)]
        pub round: u32,
        pub bookmark_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
        pub started_at_ms: u64,
        pub updated_at_ms: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalActiveRunsResponse {
        #[serde(default)]
        pub protocol_version: String,
        #[serde(default)]
        pub runs: Vec<InternalActiveRun>,
    }

    /// The owning seat ends a root or child run (a parent's unfinished
    /// children too). Answers a terminal directive: `halt` (`cancelled`), or
    /// the run's earlier outcome when it had already ended.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellCancelRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stopped_hygiene_seq: Option<u64>,
    }

    /// Forwarded trigger evaluation (`POST /internal/brain/v1/triggers/fire`).
    ///
    /// Derives `PartialEq` (not `Eq`) because `client_facts` carries `ProviderOffer`.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellFireTriggerRequest {
        /// Gateway-minted run id to correlate if Elsa decides `StartRun`.
        pub run_id: String,
        pub caller: InternalCaller,
        pub device_id: String,
        pub trigger: TriggerKind,
        pub run_context: RunContext,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub trigger_fire_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub queue_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pull_facts: Option<PullFacts>,
        pub client_request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client_facts: Option<ClientStartFacts>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub protocol_version: Option<String>,
    }

    /// Cell response to `/internal/brain/v1/triggers/fire`. When the cell
    /// decides `StartRun`, it returns an [`InternalCellDirectiveResponse`] so
    /// the gateway seals `RunClaims` into the public `run_token`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "body", rename_all = "snake_case")]
    pub enum InternalCellTriggerDecision {
        StartRun(Box<InternalCellDirectiveResponse>),
        AttachExisting {
            run_id: String,
            workflow_id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            narration: Option<NarrationCue>,
        },
        Queued {
            queue_id: String,
            workflow_id: String,
            position: u16,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            narration: Option<NarrationCue>,
        },
        Deferred {
            retry_after_ms: u64,
            reason_code: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            narration: Option<NarrationCue>,
        },
        NoOp {
            reason_code: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            narration: Option<NarrationCue>,
        },
    }

    /// Forwarded pending trigger poll (`POST /internal/brain/v1/triggers/pending`).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellPendingTriggersRequest {
        pub caller: InternalCaller,
        pub device_id: String,
        pub project_ids: Vec<String>,
    }

    /// Forwarded mid-run intervention (`POST /internal/brain/v1/workflows/intervene`).
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellInterveneRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        pub kind: InterventionKind,
        pub instruction: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client_request_id: Option<String>,
    }

    impl std::fmt::Debug for InternalCellInterveneRequest {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("InternalCellInterveneRequest")
                .field("run_id", &self.run_id)
                .field("caller", &self.caller)
                .field("elsa_instance_id", &self.elsa_instance_id)
                .field("bookmark_token", &"<redacted>")
                .field("kind", &self.kind)
                .field("instruction", &"<redacted>")
                .field("client_request_id", &self.client_request_id)
                .finish()
        }
    }

    /// Account deletion: the cell deletes every run (any status, with its
    /// fan-out children) of `caller`'s tenant + seat in its pool. Answers
    /// `503 {"error":"seat_busy"}` while one of those runs is locked (being
    /// resumed); the other runs are still deleted and a repeat call is safe.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellEraseSeatRequest {
        pub caller: InternalCaller,
    }

    /// The cell's answer to a seat erase.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalEraseSeatResponse {
        #[serde(default)]
        pub protocol_version: Option<String>,
        /// `true` when every run of the seat in this cell is gone.
        pub erased: bool,
        /// Workflow instances deleted by this call (0 on a repeat).
        #[serde(default)]
        pub deleted: u64,
    }

    /// Error code a cell answers (503) while a run of the seat is busy.
    pub const ERROR_SEAT_BUSY: &str = "seat_busy";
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
