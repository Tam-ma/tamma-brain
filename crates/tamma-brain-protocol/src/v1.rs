//! Version 1 of the brain wire protocol.
//!
//! Design rules:
//! - Clients receive **one compiled step directive at a time**; no DTO here ever
//!   carries a workflow graph, a template, a branching rule or a threshold.
//! - Receipts are compact: status, typed document digests and pass/fail flags.
//!   Customer source code is never required.
//! - All identifiers are opaque strings; `run_token` is an encrypted blob the
//!   client must echo back verbatim.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default wire protocol version (backward-compatible with older v1 clients).
pub const PROTOCOL_VERSION: &str = "v1";
/// Protocol v2 adds non-terminal `Decision::AwaitHuman`, delivery action
/// stages (`push`, `open_pull_request`, `merge`), `HaltCode::WaitExpired`,
/// `RunOutcome::NotDelivered`, and `POST /v1/workflows/respond`.
pub const PROTOCOL_VERSION_V2: &str = "v2";
/// Protocol v3 adds the 15 canonical roles, `decision.review.pentester`,
/// `split.review.*`, `split.decide`, explicit `review_vote` / `output_schema`
/// metadata on step directives, Brain-supplied `labels` on `labels.write`, and
/// `StepReceipt::executed_role` (Stories D15-1, D15-2, D15-2b).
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
/// `POST`: as `/v1/workflows/continue`, for a run on Lite.
pub const LITE_CONTINUE_PATH: &str = "/v1/lite/workflows/continue";
/// `GET`: the workflows this client may start on Tamma AI Lite
/// ([`WorkflowCatalogResponse`]). Authenticated as [`LITE_START_PATH`] (seat
/// bearer, Tamma AI, a DPoP proof bound to `GET` and this path) and negotiated
/// from the same headers: `x-tamma-protocol-version` and
/// `x-tamma-client-capabilities`. Strong `ETag`; `If-None-Match` gives `304`.
pub const LITE_WORKFLOW_CATALOG_PATH: &str = "/v1/lite/workflows/catalog";
/// `GET`: the workflows this client may start on the Full gateway
/// ([`WorkflowCatalogResponse`], every entry `tier: "full"`). Authenticated,
/// limited and negotiated as `/v1/workflows/start` (seat bearer, Tamma AI,
/// a DPoP proof bound to `GET` and this path, `x-tamma-protocol-version`,
/// `x-tamma-client-capabilities`). The gateway asks the cell a start would
/// go to ([`internal::PATH_WORKFLOW_CATALOG`]). Strong `ETag`;
/// `If-None-Match` gives `304`.
pub const WORKFLOW_CATALOG_PATH: &str = "/v1/workflows/catalog";
/// Why a [`WorkflowCatalogEntry`] is not available: the same neutral words
/// whether the workflow is turned off or held, on Lite and on Full.
pub const WORKFLOW_UNAVAILABLE_REASON: &str = "This workflow is not available right now.";
/// Most workflows one catalog lists; a cell that sends more is refused.
/// The schemas' `maxItems` on `workflows` says the same (kept equal by a
/// test).
pub const MAX_CATALOG_WORKFLOWS: usize = 512;
/// Most bytes of a cell's catalog answer the gateway reads. The largest
/// catalog in bounds (512 workflows, ids of 128, titles of 256 characters
/// written as `\uXXXX` surrogate pairs, versions of 64, every role, indented)
/// is about 1.9 MiB; this leaves twice that.
pub const MAX_CATALOG_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Whether an `If-None-Match` field value names `etag` (RFC 9110 §13.1.2):
/// `*` only as the whole value, otherwise a list of entity tags, each
/// quoted (a comma inside the quotes is part of the tag) and compared
/// weakly. A malformed list matches nothing.
pub fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let field = if_none_match.trim_matches([' ', '\t']);
    if field == "*" {
        return true;
    }
    let want = etag.strip_prefix("W/").unwrap_or(etag);
    let mut rest = field;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        if rest.is_empty() {
            return false;
        }
        let tag = rest.strip_prefix("W/").unwrap_or(rest);
        let Some(body) = tag.strip_prefix('"') else {
            return false;
        };
        let Some(end) = body.find('"') else {
            return false;
        };
        if &tag[..end + 2] == want {
            return true;
        }
        rest = &body[end + 1..];
        // Only a separator may follow a tag.
        let next = rest.trim_start_matches([' ', '\t']);
        if !next.is_empty() && !next.starts_with(',') {
            return false;
        }
    }
}
/// `GET`: the flow store index Lite has read and the pack versions new runs
/// start on. Needs no sign-in and shows no flow content.
pub const LITE_FLOWS_PATH: &str = "/v1/lite/flows";
/// The brain flow-store relay: `GET {FLOW_RELAY_PREFIX}{channel}/{path}`,
/// signed (see `tamma_brain_core::flow_relay`). Elsa cells only; never public.
pub const FLOW_RELAY_PREFIX: &str = "/v1/lite/flow-store/";
pub const FLOW_RELAY_KID_HEADER: &str = "x-tamma-flow-relay-kid";
pub const FLOW_RELAY_TS_HEADER: &str = "x-tamma-flow-relay-ts";
pub const FLOW_RELAY_SIG_HEADER: &str = "x-tamma-flow-relay-sig";
/// Register a device on Tamma AI Lite whatever the seat's tier (a paid seat's
/// device must be registered on Lite once before [`LITE_START_PATH`]). Same
/// body and answer as `/v1/devices/register`.
pub const LITE_REGISTER_DEVICE_PATH: &str = "/v1/lite/devices/register";

/// Header set on responses served from the idempotency cache.
pub const IDEMPOTENT_REPLAY_HEADER: &str = "x-tamma-idempotent-replay";

/// Header on every answer of the full gateway under `/v1/workflows/`: what
/// the gateway answering now takes from a client, comma-separated
/// ([`GATEWAY_CAPABILITIES`]). A client sends a field named here only while
/// the last such answer listed it; no header means none. It is added as the
/// answer goes out, never stored with one. Lite does not send it: it takes
/// none of these.
pub const GATEWAY_CAPABILITIES_HEADER: &str = "x-tamma-gateway-capabilities";
/// A `verification`'s facts may carry `tool_sha256` (Tamma #889).
pub const GATEWAY_CAPABILITY_REFUSAL_TOOL_HASH: &str = "refusal_tool_hash";
/// An `ask` receipt of `desktop-requirements` may carry
/// [`RequirementsReceipt::settled_by`]. The same name as the client
/// capability [`CAPABILITY_REQUIREMENTS_SETTLED_BY`]. A value added later
/// needs a name of its own here: this gateway knows a receipt with an unknown
/// value as one without it, so a retry after the upgrade would be a `409`.
pub const GATEWAY_CAPABILITY_REQUIREMENTS_SETTLED_BY: &str = CAPABILITY_REQUIREMENTS_SETTLED_BY;
/// `POST /v1/workflows/open` and `POST /v1/workflows/open/cancel`: the
/// seat's open runs, listed and cancelled without a run token.
pub const GATEWAY_CAPABILITY_OPEN_RUNS: &str = "open_runs";
/// [`RespondRequest::step_waits_for_person`]: a gateway before it refuses
/// the field.
pub const GATEWAY_CAPABILITY_STEP_WAITS_FOR_PERSON: &str = "step_waits_for_person";
/// `POST /v1/workflows/continue`: go on with a run whose last answer was
/// lost. Lite does not send the header; it has the call at
/// [`LITE_CONTINUE_PATH`] and answers `404` before it did.
pub const GATEWAY_CAPABILITY_CONTINUE_RUN: &str = "continue_run";
/// As the client capability [`CAPABILITY_APPROVAL_CHANGES`]: the client may
/// send `changed` on the receipt of a step with `rework`.
pub const GATEWAY_CAPABILITY_APPROVAL_CHANGES: &str = CAPABILITY_APPROVAL_CHANGES;
/// Every entry of [`GATEWAY_CAPABILITIES_HEADER`]. An entry is contract with
/// clients once released: `[a-z0-9_]+`, at most 32 of them and 1 KiB in all,
/// and only for what this gateway does take.
pub const GATEWAY_CAPABILITIES: &[&str] = &[
    GATEWAY_CAPABILITY_REFUSAL_TOOL_HASH,
    GATEWAY_CAPABILITY_REQUIREMENTS_SETTLED_BY,
    GATEWAY_CAPABILITY_OPEN_RUNS,
    GATEWAY_CAPABILITY_STEP_WAITS_FOR_PERSON,
    GATEWAY_CAPABILITY_CONTINUE_RUN,
    GATEWAY_CAPABILITY_APPROVAL_CHANGES,
];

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
    /// Biggest flow file of `blocks.v1`; its publication takes no bigger one.
    pub const MAX_FLOW_FILE_BYTES: usize = 2_000_000;
    /// Most bytes one byte of a flow file takes in a message: a JSON writer
    /// may write a character of one byte as `\u00XX`. Longer characters
    /// grow less (2 to 6, 3 to 6, 4 to 12).
    const FLOW_ESCAPE: usize = 6;
    /// What a run message or its answer has beside what stands in the flow
    /// file: its own field names, ids, numbers and names.
    const RUN_MESSAGE_FRAME: usize = 4 * 1024;
    /// Biggest `/v1/runs/start` and `/v1/runs/report`. Each input or field
    /// is declared in the flow file, and its declaration there is longer than
    /// any value it can have, so written plainly all of them together are
    /// shorter than the file. 12,004,096 bytes.
    pub const MAX_RUN_MESSAGE_BYTES: usize = MAX_FLOW_FILE_BYTES * FLOW_ESCAPE + RUN_MESSAGE_FRAME;
    /// The same message as the gateway writes it for a cell, without who asks:
    /// plainly, and nothing in it has a character to escape. One that is
    /// bigger belongs to no flow.
    pub const MAX_PLAIN_RUN_MESSAGE_BYTES: usize = MAX_FLOW_FILE_BYTES + RUN_MESSAGE_FRAME;
    /// Biggest `start` and `report` a cell takes, with who asks.
    pub const MAX_CELL_RUN_MESSAGE_BYTES: usize = MAX_FLOW_FILE_BYTES + MAX_BODY_BYTES;
    /// Biggest answer to a run message. No part of the flow file is in it
    /// more than twice: once in what is handed out (the block, its parts,
    /// settings and texts), and once as a value or a name beside it (the
    /// state, the ends, the counters, the parts of the app). 24,004,096 bytes.
    pub const MAX_RUN_ANSWER_BYTES: usize =
        2 * MAX_FLOW_FILE_BYTES * FLOW_ESCAPE + RUN_MESSAGE_FRAME;
    /// Biggest list of flows of a cell for an app that asks for `blocks.v1`
    /// too: today's limit, and room for the two longest titles a flow file
    /// can hold, before they are cut. 28,198,400 bytes.
    pub const MAX_FLOW_LIST_BYTES: usize = super::MAX_CATALOG_RESPONSE_BYTES + MAX_RUN_ANSWER_BYTES;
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
    /// Runs returned by `POST /v1/workflows/open`.
    pub const MAX_OPEN_RUNS: usize = 100;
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
    pub const MAX_CAPABILITIES: usize = 64;
    pub const MAX_CAPABILITY_CHARS: usize = 32;
    /// A step's `prompt` (Tamma engine 13): 1 to this many parts.
    pub const MAX_PROMPT_PARTS: usize = 8;
    /// Longest `text` of one prompt part, in bytes of UTF-8 (64 KiB). A
    /// text is never empty.
    pub const MAX_PROMPT_PART_TEXT_BYTES: usize = 64 * 1024;
    /// Longest the texts of one step's prompt parts are together, in bytes
    /// of UTF-8 (128 KiB).
    pub const MAX_PROMPT_TEXT_BYTES: usize = 128 * 1024;
    /// Longest `role` or `action` of a prompt part.
    pub const MAX_PROMPT_NAME_CHARS: usize = 64;
    /// `assumptions` on one issue, receipt, wait or `complete` body (Tamma
    /// engine 20), and each item's text lengths: the cell's own caps
    /// (`DesktopAssumptions.MaxCount`, `MaxAboutChars`, `MaxTextChars`).
    pub const MAX_ASSUMPTIONS: usize = 16;
    pub const MAX_ASSUMPTION_ABOUT_CHARS: usize = 120;
    pub const MAX_ASSUMPTION_TEXT_CHARS: usize = 300;
    /// Keys of one assumption that the gateway does not know, and their
    /// size serialized. They pass on unchanged within these; past them the
    /// surplus is dropped ([`Assumption::trim_extra`]), never refused.
    pub const MAX_ASSUMPTION_EXTRA_KEYS: usize = 8;
    pub const MAX_ASSUMPTION_EXTRA_BYTES: usize = 2 * 1024;
    /// A client's `assumptions` (on an issue or a receipt), serialized: the
    /// most the gateway passes on (96 KiB, in bytes). The cell's caps are in
    /// characters: a full list at them is 16 × (120 + 5 × 300) = 25,920
    /// characters of text, which is at most 77,760 bytes in UTF-8 when each
    /// character takes three (CJK; Arabic takes two), so with its keys it
    /// fits, well under the 256 KiB body cap. A longer list first loses
    /// each item too large to fit even alone with the closing note, then
    /// the items whose `keeps_existing` is exactly `true`, last first, then
    /// the others, last first, and ends with one item saying how many were
    /// left out (`keeps_existing: false`), all within the cap. A non-list
    /// over it is dropped. Never a refusal: the cell keeps 16 items and cuts
    /// each text.
    pub const MAX_CLIENT_ASSUMPTIONS_BYTES: usize = 96 * 1024;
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
/// Covers all 15 canonical roles (Story D15-1) plus the 3 legacy v1/v2 wire
/// roles (`planner`, `implementer`, `repairer`) kept for backward compatibility
/// with v1/v2 workflows and clients. `"triager"` and any other unknown role
/// names are rejected on deserialization.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    // 15 canonical roles (Story D15-1)
    Orchestrator,
    ProductOwner,
    Developer,
    Devops,
    Sre,
    Tester,
    Architect,
    Reviewer,
    Pentester,
    TechWriter,
    UxDesigner,
    Researcher,
    Dba,
    ScrumMaster,
    Support,
    // Legacy v1/v2 wire roles kept for backward compatibility
    Planner,
    Implementer,
    Repairer,
}

impl Role {
    /// The 15 canonical roles in specification order (Story D15-1).
    pub const ALL_CANONICAL: [Role; 15] = [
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

    /// Every wire role (15 canonical + 3 legacy v1/v2 aliases).
    pub const ALL: [Role; 18] = [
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
        Role::Planner,
        Role::Implementer,
        Role::Repairer,
    ];

    /// Snake-case wire spelling.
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

    /// True for legacy v1/v2 wire roles (`planner`, `implementer`, `repairer`).
    pub const fn is_legacy(self) -> bool {
        matches!(self, Role::Planner | Role::Implementer | Role::Repairer)
    }

    /// Map a role to its canonical role (`planner` -> `architect`,
    /// `implementer`/`repairer` -> `developer`; canonical roles return themselves).
    pub const fn canonical(self) -> Role {
        match self {
            Role::Planner => Role::Architect,
            Role::Implementer | Role::Repairer => Role::Developer,
            other => other,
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IssueContext {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Primary language of the repository, e.g. `rust`, `typescript`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Tamma engine 20: what Tamma chose where nobody stated a preference,
    /// as the client sent it, whatever its shape: the cell normalises it
    /// (#862) and never refuses over it, so the gateway passes it on as
    /// raw JSON and refuses nothing over it. Only its size is capped
    /// ([`limits::MAX_CLIENT_ASSUMPTIONS_BYTES`]). Left out when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<serde_json::Value>,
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

/// The [`IssueContext`] of a start: its title may be missing. Whether a start
/// without one is accepted is the pool's to say, and the cell's.
#[derive(Default, Deserialize, JsonSchema)]
struct StartIssue {
    /// Left out only where the catalog says
    /// [`WorkflowCatalogResponse::start_without_text`].
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    labels: Vec<String>,
    /// Primary language of the repository, e.g. `rust`, `typescript`.
    #[serde(default)]
    language: Option<String>,
    /// What the client chose where nobody stated a preference. Passed to the
    /// cell as sent, whatever its shape; only its size is capped
    /// ([`limits::MAX_CLIENT_ASSUMPTIONS_BYTES`]).
    #[serde(default)]
    assumptions: Option<serde_json::Value>,
}

/// Reads a `T` from an object only: a derived reader also takes a list of the
/// fields in order, where every field left out is a default.
#[derive(Debug)]
pub struct ObjectOnly<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = T;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        d.deserialize_map(Object(std::marker::PhantomData))
            .map(ObjectOnly)
    }
}

fn start_issue<'de, D: serde::Deserializer<'de>>(d: D) -> Result<IssueContext, D::Error> {
    let ObjectOnly(StartIssue {
        title,
        summary,
        labels,
        language,
        assumptions,
    }) = ObjectOnly::deserialize(d)?;
    Ok(IssueContext {
        title,
        summary,
        labels,
        language,
        assumptions,
    })
}

/// Start a run of a **server-side** playbook. Only `workflow_id` selects the
/// workflow; user-authored workflow definitions are not accepted (unknown
/// fields are rejected).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    pub workflow_id: String,
    /// Left out, or without a title, only where the catalog says
    /// [`WorkflowCatalogResponse::start_without_text`].
    #[serde(default, deserialize_with = "start_issue")]
    #[schemars(with = "StartIssue")]
    pub issue: IssueContext,
    /// Optional client idempotency key; retries with the same key return the
    /// original response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    /// Optional protocol version negotiation (`"v1"` or `"v2"`). When omitted,
    /// defaults to `"v1"` (or `x-tamma-protocol-version` header if supplied)
    /// so older v1 clients never receive `await_human` or v2 delivery stages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Where the run comes from on the client. Required by
    /// `desktop-requirements`, optional for every other workflow. The cell
    /// validates it (`400` on a bad value) and echoes it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// What the client can do beyond its protocol version (Tamma #732),
    /// e.g. `acceptance`: it runs the `accept` stage and reports
    /// `acceptance` on its receipt. Passed to the cell as sent; the cell
    /// ignores values it does not know. Bounded by [`check_capabilities`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    /// A value for every input the flow declares (Tamma #800), each name
    /// and value an id ([`inputs_ok`]). The client works them out from the
    /// issue's labels; label text never leaves the computer. Passed to the
    /// cell unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<BTreeMap<String, String>>,
    /// Tamma engine 22: a start of `desktop-debug` from a `needs_debug`
    /// wait may carry the wait's measured failure. Passed to the cell within
    /// [`crate::MeasuredFailure::is_valid`]; the cell decides the rest
    /// (`400 unexpected_measured_failure`, `400 no_measured_failure`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_failure: Option<crate::MeasuredFailure>,
}

/// Client capability declaring that the client decodes `ExactCall::ProviderTurn`
/// when `max_turns` is omitted or `null` (no turn limit). Gateways refuse to
/// start a run for a client that does not declare it (Tamma Desktop before
/// 0.1.67).
pub const CAPABILITY_OPTIONAL_MAX_TURNS: &str = "optional_max_turns";

/// Client capability declaring that the client honours
/// `StepDirective.reads_stages`: it adds the named stages' output from its own
/// run history. A workflow that reads stages starts only for such a client.
pub const CAPABILITY_READS_STAGES: &str = "reads_stages";

/// Client capability declaring that the client runs `for_each` steps and
/// reports their `items` (Tamma #799). A cell refuses a flow that uses
/// `for_each` for a client without it (`422 client_update_required`).
pub const CAPABILITY_FOR_EACH: &str = "for_each";

/// Client capability declaring that the client makes a step's `after_calls`
/// and reports each in [`StepReceipt::calls`], fills `brief_fill`,
/// `question_fill` and `tracker_action` `params`, and shows a wait's
/// `questions_from` (Tamma #803, engine 9). A cell refuses a flow that uses
/// any of them for a client without it (`422 client_update_required`).
pub const CAPABILITY_CALLS_AND_FILL: &str = "calls_and_fill";

/// Client capability declaring that the client runs a review with
/// [`StepExtras::seats`] once per role and reports [`StepReceipt::votes`]
/// (Tamma #805, engine 10). A cell refuses a flow, or one it starts, that
/// has seats for a client without it (`422 client_update_required`): such
/// a client would ask a single reviewer.
pub const CAPABILITY_SEATS: &str = "seats";

/// Client capability declaring that the client runs several children of one
/// `sub_flow` stage, also at the same time, each for its own
/// [`ChildState::target`], and reports [`StepReceipt::targets`] and one item
/// per child (Tamma #806, engine 11). A cell refuses a flow, or one it
/// starts, that runs a flow per target for a client without it
/// (`422 client_update_required`): such a client would run them all on the
/// same target.
pub const CAPABILITY_FOR_EACH_FLOWS: &str = "for_each_flows";

/// Client capability declaring that the client runs a step with its
/// [`StepExtras::prompt`] parts, fills their placeholders, and reports
/// [`FillReasonCode::PromptTemplateInvalid`] on a `failed` receipt when it
/// cannot (Tamma engine 13). A cell refuses a flow that has prompts for a
/// client without it (`422 client_update_required`).
pub const CAPABILITY_STAGE_PROMPTS: &str = "stage_prompts";

/// Client capability declaring that the client makes a `tracker_action`
/// whose param is `{"from": "<stage_id>.<field>"}`: the list at that field
/// of an earlier stage's reply, which only the client has (Tamma engine
/// 14). A cell refuses a flow with such a call for a client without it
/// (`422 client_update_required`), and its catalog leaves the flow out.
pub const CAPABILITY_DATA_CALLS: &str = "data_calls";

/// Client capability declaring that the client publishes a release when a
/// step makes the `git.release.publish` call (Tamma engine 16). The call is a
/// `tracker_action` with engine 14 params (`{"items": {"from":
/// "<stage_id>.<field>"}}`), so its wire shape is unchanged. A cell refuses
/// a flow with such a call for a client without it
/// (`422 client_update_required`), and its catalog leaves the flow out.
pub const CAPABILITY_RELEASE_PUBLISH: &str = "release_publish";

/// Client capability declaring that the client keeps to a step's
/// `read_only: true` (Tamma engine 17): it refuses every action above a read
/// in the model's turn. A client without it would ignore the field and let
/// the step change something, so a cell refuses a flow with such a step, or
/// a child flow with one, for it (`422 client_update_required`), and its
/// catalog leaves the flow out.
pub const CAPABILITY_READ_ONLY_STEPS: &str = "read_only_steps";

/// Client capability declaring that the client makes the engine 18 pull
/// request calls: `git_action` `merge_pull_request` (it merges the run's own
/// pull request on the code host, at the head that was checked) and
/// `tracker_action` `forge.pr.checks.wait` (optional params `pr` and
/// `deadline_minutes`; its receipt's `result` is `passed`, `checks_failed`
/// or `still_running`). A cell refuses a flow with either for a client
/// without it (`422 client_update_required`), and its catalog leaves the
/// flow out.
pub const CAPABILITY_PR_DELIVERY: &str = "pr_delivery";

/// Client capability declaring that the client makes the engine 18 call
/// `tracker_action` `preview.teardown` (param `environment_id`, always a
/// fill): it takes that preview down, and refuses one Tamma did not
/// create. Apart from [`CAPABILITY_PR_DELIVERY`].
pub const CAPABILITY_PREVIEW_TEARDOWN: &str = "preview_teardown";

/// Client capability declaring that the client runs the shared local flow
/// `run.worktrees.prepare` through the engine 19 call `tracker_action`
/// `local_flow.run` (`params.flow`). Each later shared flow has its own
/// capability. A cell refuses a flow with such a call for a client without
/// it (`422 client_update_required`), and its catalog leaves the flow out.
pub const CAPABILITY_LOCAL_FLOWS: &str = "local_flows";

/// Client capability declaring that the client lets the Orchestrator, or
/// its own automation, pick only an option the wait marks
/// `orchestrator: true` (Tamma engine 20, #861): an `answered_by: auto`
/// answer to any other option, or to `abort`, is the person's, with or
/// without a deadline. The cell enforces the rule from engine 20
/// (Tam-ma/tamma#867), reading it at start only; an older cell gets it
/// forwarded and ignores it. So the gateway forwards it on a start and on
/// the catalog and does not keep it in the run token.
pub const CAPABILITY_MARKED_ANSWERS: &str = "marked_answers";

/// Client capability declaring that the client deletes local branches
/// through the engine 21 call `git_action` `git.branch.delete.local`
/// (`params.items`, one branch each). A cell refuses a flow with that call
/// for a client without it (`422 client_update_required`), and its catalog
/// leaves the flow out; on next-step and respond the gateway holds such a
/// step back from a client that does not declare it. The same key as a
/// `tracker_action` (a flow from before engine 21) needs nothing.
pub const CAPABILITY_GIT_BRANCH_DELETE_LOCAL: &str = "git_branch_delete_local";

/// As [`CAPABILITY_GIT_BRANCH_DELETE_LOCAL`], for `forge_action`
/// `forge.pr.comment` (engine 21): comments on a pull request.
pub const CAPABILITY_FORGE_PR_COMMENT: &str = "forge_pr_comment";

/// As [`CAPABILITY_GIT_BRANCH_DELETE_LOCAL`], for `forge_action`
/// `forge.pr.review.comment` (engine 21): a review of a pull request.
pub const CAPABILITY_FORGE_PR_REVIEW_COMMENT: &str = "forge_pr_review_comment";

/// Client capability declaring that the person can answer the
/// `desktop-coding` question `red_tests_edited` in the client, also about a
/// change to the red tests that nobody explained (Tamma engine 21, #876). A
/// client without it is asked `retries_exhausted` or `blocked` there. It can
/// still get the question after its own `coding.red_change_repeat`, which
/// needs no capability: only a client that knows the question sends that
/// value. The cell reads the capability at start only, so the gateway
/// forwards it on a start and on the catalog as the client sent it, never
/// adds it, and does not keep it in the run token. The wait
/// ([`WAIT_REASON_RED_TESTS_EDITED`]) is the person's alone.
pub const CAPABILITY_RED_TESTS_EDITED: &str = "red_tests_edited";

/// The `reason_code` of the `desktop-coding` wait about a change to the red
/// tests (Tamma engine 21). Only the person answers it: the gateway refuses
/// an answer that is not `answered_by: user` with `400
/// approval_requires_user` ([`CELL_ERROR_APPROVAL_REQUIRES_USER`]) before
/// the cell is asked, since a cell from before engine 21 would take it.
pub const WAIT_REASON_RED_TESTS_EDITED: &str = "red_tests_edited";

/// Client capability declaring that the client reports what settled an open
/// point of a requirements run ([`RequirementsReceipt::settled_by`]), and
/// names the open point when `ask` comes a second time (Tamma engine 25). A
/// `desktop-requirements` version without a limit on question rounds needs
/// it; a start and the catalog of a client without it take the newest version
/// that does not. The cell reads it at start only, so the gateway forwards it
/// on a start and on the catalog and does not keep it in the run token.
pub const CAPABILITY_REQUIREMENTS_SETTLED_BY: &str = "requirements_settled_by";

/// Client capability declaring that the person can answer the approval of a
/// commit, push, pull request or merge with [`CHOICE_REQUEST_CHANGES`], that
/// the client works on a step with `rework` ([`StepRework`]), and that it
/// answers an approval of a subtask's own run (Tamma engine 26). The cell
/// decides at start whether the run has it; such a run goes on only with a
/// client that declares it, which the gateway says on every request of the
/// run (`approval_changes` of the requests to a cell). What such a run
/// answers is held back from any other client. Not kept in the run token.
pub const CAPABILITY_APPROVAL_CHANGES: &str = "approval_changes";

/// The option "Change something first" on an `action_approval`: the work
/// goes back with what the person wrote, which stays on their computer, and
/// the approval is asked again for what comes out of it.
pub const CHOICE_REQUEST_CHANGES: &str = "request_changes";

/// Client capability declaring that the person can give every option the
/// waits `review_settle_person`, `stuck` and `round_cap_reached` of
/// `desktop-coding` and `desktop-debug` list, sent with `answered_by: user`.
/// The cell reads it at start only; an older cell ignores it. So the gateway
/// forwards it on a start and on the catalog and does not keep it in the
/// run token.
pub const CAPABILITY_SETTLE_CHOICES: &str = "settle_choices";

/// Client capability declaring that the client runs the `accept` stage
/// itself and reports `acceptance` on its receipt. Body only.
pub const CAPABILITY_ACCEPTANCE: &str = "acceptance";

/// Client capability declaring that the client runs the `file_issue` call.
/// Body only.
pub const CAPABILITY_FILE_ISSUE: &str = "file_issue";

/// Client capability a cell reads to run a Full v3 flow (protocol v3).
/// Body only.
pub const CAPABILITY_FULL_V3: &str = "full_v3";

/// Every capability this gateway knows: [`HEADER_NEGOTIABLE_CAPABILITIES`]
/// and the body-only ones. Only these reach a cell
/// ([`known_capabilities`]): a capability says the client keeps to fields
/// the gateway must pass on, and a gateway that does not know one may drop
/// them. Add a new capability here together with the fields it covers.
pub const KNOWN_CAPABILITIES: &[&str] = &[
    CAPABILITY_OPTIONAL_MAX_TURNS,
    CAPABILITY_READS_STAGES,
    CAPABILITY_FOR_EACH,
    CAPABILITY_CALLS_AND_FILL,
    CAPABILITY_SEATS,
    CAPABILITY_FOR_EACH_FLOWS,
    CAPABILITY_STAGE_PROMPTS,
    CAPABILITY_DATA_CALLS,
    CAPABILITY_RELEASE_PUBLISH,
    CAPABILITY_READ_ONLY_STEPS,
    CAPABILITY_PR_DELIVERY,
    CAPABILITY_PREVIEW_TEARDOWN,
    CAPABILITY_LOCAL_FLOWS,
    CAPABILITY_MARKED_ANSWERS,
    CAPABILITY_GIT_BRANCH_DELETE_LOCAL,
    CAPABILITY_FORGE_PR_COMMENT,
    CAPABILITY_FORGE_PR_REVIEW_COMMENT,
    CAPABILITY_RED_TESTS_EDITED,
    crate::refusal::CAPABILITY_REFUSAL_DISPUTE,
    crate::refusal::CAPABILITY_REFUSAL_FLOWS,
    CAPABILITY_REQUIREMENTS_SETTLED_BY,
    CAPABILITY_APPROVAL_CHANGES,
    CAPABILITY_SETTLE_CHOICES,
    CAPABILITY_ACCEPTANCE,
    CAPABILITY_FILE_ISSUE,
    CAPABILITY_FULL_V3,
];

/// The capabilities a gateway forwards to a cell: those of `capabilities`
/// in [`KNOWN_CAPABILITIES`], exactly as spelled there, in the client's
/// order and once each. Any other is left out, so the cell sees the client
/// as if it had not declared it. `None` stays `None`, and a list with no
/// known capability becomes an empty list.
pub fn known_capabilities(capabilities: Option<&[String]>) -> Option<Vec<String>> {
    capabilities.map(|caps| {
        let mut out: Vec<String> = Vec::new();
        for c in caps {
            if KNOWN_CAPABILITIES.contains(&c.as_str()) && !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    })
}

/// A step feature a client must declare a capability for before it is
/// handed a step that has it (see [`STEP_CAPABILITY_RULES`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepFeature {
    /// The step says `read_only: true`.
    ReadOnly,
    /// A `git_action` call with this `action_key`.
    GitAction(&'static str),
    /// A `tracker_action` call with this `action`.
    TrackerAction(&'static str),
    /// A `forge_action` call with this `action` (engine 21). A
    /// `forge_action` no row names is held back ([`StepLack::UnknownCall`]).
    ForgeAction(&'static str),
    /// A `tracker_action` call with this `action` whose param `param` is
    /// the text `value` (a shared flow by name, say). With the action in
    /// [`STEP_PARAM_KEYED_ACTIONS`], a value no row names is held back.
    TrackerActionParam {
        action: &'static str,
        param: &'static str,
        value: &'static str,
    },
    /// Engine 22: the step says which refusal it answers (`refusal`).
    Refusal,
    /// Engine 22: a `verify_refusal` call.
    VerifyRefusal,
    /// Engine 26: the step does the work again for the person (`rework`).
    Rework,
}

impl StepFeature {
    /// Whether this call has the feature.
    pub fn in_call(self, call: &ExactCall) -> bool {
        match (self, call) {
            (StepFeature::GitAction(key), ExactCall::GitAction { action_key, .. }) => {
                action_key == key
            }
            (StepFeature::TrackerAction(name), ExactCall::TrackerAction { action, .. })
            | (StepFeature::ForgeAction(name), ExactCall::ForgeAction { action, .. }) => {
                action == name
            }
            (
                StepFeature::TrackerActionParam {
                    action: name,
                    param,
                    value,
                },
                ExactCall::TrackerAction { action, params },
            ) => {
                action == name
                    && params
                        .as_ref()
                        .and_then(|p| p.get(param))
                        .and_then(serde_json::Value::as_str)
                        == Some(value)
            }
            (StepFeature::VerifyRefusal, ExactCall::VerifyRefusal { .. }) => true,
            _ => false,
        }
    }

    /// Whether a step with these `extras` and `calls` has the feature.
    pub fn in_step(self, extras: &StepExtras, calls: &[ExactCall]) -> bool {
        match self {
            StepFeature::ReadOnly => extras.read_only == Some(true),
            StepFeature::Refusal => extras.refusal.is_some(),
            StepFeature::Rework => extras.rework.is_some(),
            _ => calls.iter().any(|c| self.in_call(c)),
        }
    }
}

/// The capabilities a start's run keeps in its run token, in this order
/// (the order is the token's: never reorder, only append). On next-step and
/// respond a run that kept one is refused before anything is asked of the
/// cell when the request does not declare it. The capabilities from before
/// these (`optional_max_turns` aside) are never kept.
pub const SEALED_STEP_CAPABILITIES: [&str; 4] = [
    CAPABILITY_READ_ONLY_STEPS,
    CAPABILITY_PR_DELIVERY,
    CAPABILITY_PREVIEW_TEARDOWN,
    CAPABILITY_LOCAL_FLOWS,
];

/// Step feature → the capability a client must declare to be handed a step
/// with it. A cell checks capabilities only at start, so on next-step and
/// respond (where another client of the seat may carry the run on) the
/// gateway holds back such a step from a client that did not declare it
/// (`422`, `step_needs_client_update`). Protocol facts only: one row per
/// feature, and a step needs every capability any row matches.
pub const STEP_CAPABILITY_RULES: &[(StepFeature, &str)] = &[
    // Engine 17.
    (StepFeature::ReadOnly, CAPABILITY_READ_ONLY_STEPS),
    // Engine 18.
    (
        StepFeature::GitAction("merge_pull_request"),
        CAPABILITY_PR_DELIVERY,
    ),
    (
        StepFeature::TrackerAction("forge.pr.checks.wait"),
        CAPABILITY_PR_DELIVERY,
    ),
    (
        StepFeature::TrackerAction("preview.teardown"),
        CAPABILITY_PREVIEW_TEARDOWN,
    ),
    // Engine 19: by shared flow ([`STEP_PARAM_KEYED_ACTIONS`]).
    (
        StepFeature::TrackerActionParam {
            action: "local_flow.run",
            param: "flow",
            value: "run.worktrees.prepare",
        },
        CAPABILITY_LOCAL_FLOWS,
    ),
    // Engine 21: each call its own. The same keys as a `tracker_action`
    // (a flow from before engine 21) are as they were.
    (
        StepFeature::GitAction("git.branch.delete.local"),
        CAPABILITY_GIT_BRANCH_DELETE_LOCAL,
    ),
    (
        StepFeature::ForgeAction("forge.pr.comment"),
        CAPABILITY_FORGE_PR_COMMENT,
    ),
    (
        StepFeature::ForgeAction("forge.pr.review.comment"),
        CAPABILITY_FORGE_PR_REVIEW_COMMENT,
    ),
    // Engine 22: a disputed refusal.
    (
        StepFeature::Refusal,
        crate::refusal::CAPABILITY_REFUSAL_DISPUTE,
    ),
    (
        StepFeature::VerifyRefusal,
        crate::refusal::CAPABILITY_REFUSAL_DISPUTE,
    ),
    // Engine 26: a change the person asked for at an approval.
    (StepFeature::Rework, CAPABILITY_APPROVAL_CHANGES),
];

/// `tracker_action`s whose capability depends on one param's value:
/// (action, param). A call of such an action is held back unless the param
/// is a text that a [`StepFeature::TrackerActionParam`] row of
/// [`STEP_CAPABILITY_RULES`] names (left out, not a text, or a value no row
/// names: the gateway cannot say what it needs).
pub const STEP_PARAM_KEYED_ACTIONS: &[(&str, &str)] = &[
    // Engine 19: a shared local flow, by `params.flow`.
    ("local_flow.run", "flow"),
];

/// Why a step is held back from a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepLack {
    /// The client did not declare this capability.
    Capability(&'static str),
    /// A call of a [`STEP_PARAM_KEYED_ACTIONS`] action with a param value
    /// no row names.
    UnknownParam { action: &'static str },
    /// A call of a type whose every action needs a capability (engine 21's
    /// `forge_action`), with an action no row names.
    UnknownCall { call_type: &'static str },
}

/// The capabilities a step needs under `rules`, in table order, once each.
pub fn step_capabilities_in(
    rules: &[(StepFeature, &'static str)],
    extras: &StepExtras,
    calls: &[ExactCall],
) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for (feature, cap) in rules {
        if feature.in_step(extras, calls) && !out.contains(cap) {
            out.push(cap);
        }
    }
    out
}

/// The capabilities a step needs ([`STEP_CAPABILITY_RULES`]), in table
/// order, once each.
pub fn step_capabilities(extras: &StepExtras, calls: &[ExactCall]) -> Vec<&'static str> {
    step_capabilities_in(STEP_CAPABILITY_RULES, extras, calls)
}

/// Why a step is held back from a client that declares `declared`, under
/// `rules` and `keyed`: a call of a keyed action whose param value no row
/// names, else the first capability the step needs that the client lacks.
pub fn step_lacks_in(
    rules: &[(StepFeature, &'static str)],
    keyed: &[(&'static str, &'static str)],
    extras: &StepExtras,
    calls: &[ExactCall],
    declared: Option<&[String]>,
) -> Option<StepLack> {
    for call in calls {
        if matches!(call, ExactCall::ForgeAction { .. })
            && !rules
                .iter()
                .any(|(f, _)| matches!(f, StepFeature::ForgeAction(_)) && f.in_call(call))
        {
            return Some(StepLack::UnknownCall {
                call_type: "forge_action",
            });
        }
        let ExactCall::TrackerAction { action, .. } = call else {
            continue;
        };
        for (name, param) in keyed {
            if action != name {
                continue;
            }
            let named = rules.iter().any(|(f, _)| {
                matches!(f, StepFeature::TrackerActionParam { action: a, param: p, .. }
                    if a == name && p == param)
                    && f.in_call(call)
            });
            if !named {
                return Some(StepLack::UnknownParam { action: name });
            }
        }
    }
    step_capabilities_in(rules, extras, calls)
        .into_iter()
        .find(|c| !client_declares(declared, c))
        .map(StepLack::Capability)
}

/// [`step_lacks_in`] under [`STEP_CAPABILITY_RULES`] and
/// [`STEP_PARAM_KEYED_ACTIONS`].
pub fn step_lacks(
    extras: &StepExtras,
    calls: &[ExactCall],
    declared: Option<&[String]>,
) -> Option<StepLack> {
    step_lacks_in(
        STEP_CAPABILITY_RULES,
        STEP_PARAM_KEYED_ACTIONS,
        extras,
        calls,
        declared,
    )
}

/// Whether `capabilities` advertises `capability`.
pub fn client_declares(capabilities: Option<&[String]>, capability: &str) -> bool {
    capabilities.is_some_and(|caps| caps.iter().any(|c| c == capability))
}

/// Whether `capabilities` advertises [`CAPABILITY_OPTIONAL_MAX_TURNS`].
pub fn client_accepts_optional_max_turns(capabilities: Option<&[String]>) -> bool {
    capabilities.is_some_and(|caps| caps.iter().any(|c| c == CAPABILITY_OPTIONAL_MAX_TURNS))
}

/// Capabilities accepted from [`CLIENT_CAPABILITIES_HEADER`].
///
/// Only transport-level compatibility capabilities that plain v1 start bodies cannot carry
/// safely are accepted from the HTTP header; workflow feature capabilities such as `file_issue`
/// or `acceptance` must come from the JSON start body.
const HEADER_NEGOTIABLE_CAPABILITIES: &[&str] = &[
    CAPABILITY_OPTIONAL_MAX_TURNS,
    CAPABILITY_READS_STAGES,
    CAPABILITY_FOR_EACH,
    CAPABILITY_CALLS_AND_FILL,
    CAPABILITY_SEATS,
    CAPABILITY_FOR_EACH_FLOWS,
    CAPABILITY_STAGE_PROMPTS,
    CAPABILITY_DATA_CALLS,
    CAPABILITY_RELEASE_PUBLISH,
    CAPABILITY_READ_ONLY_STEPS,
    CAPABILITY_PR_DELIVERY,
    CAPABILITY_PREVIEW_TEARDOWN,
    CAPABILITY_LOCAL_FLOWS,
    CAPABILITY_MARKED_ANSWERS,
    CAPABILITY_GIT_BRANCH_DELETE_LOCAL,
    CAPABILITY_FORGE_PR_COMMENT,
    CAPABILITY_FORGE_PR_REVIEW_COMMENT,
    CAPABILITY_RED_TESTS_EDITED,
    crate::refusal::CAPABILITY_REFUSAL_DISPUTE,
    crate::refusal::CAPABILITY_REFUSAL_FLOWS,
    CAPABILITY_REQUIREMENTS_SETTLED_BY,
    CAPABILITY_APPROVAL_CHANGES,
    CAPABILITY_SETTLE_CHOICES,
];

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
    let mut add: Vec<&'static str> = Vec::new();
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
            let Some(known) = HEADER_NEGOTIABLE_CAPABILITIES
                .iter()
                .find(|known| **known == cap)
            else {
                continue;
            };
            header_tokens += 1;
            if header_tokens > limits::MAX_CAPABILITIES {
                return Err("too many capabilities");
            }
            if !add.contains(known) {
                add.push(known);
            }
        }
    }
    // In a fixed order, whatever order the headers named them in.
    for known in HEADER_NEGOTIABLE_CAPABILITIES {
        if !add.contains(known) {
            continue;
        }
        let caps = req.capabilities.get_or_insert_with(Vec::new);
        if !caps.iter().any(|c| c == known) {
            if caps.len() >= limits::MAX_CAPABILITIES {
                return Err("too many capabilities");
            }
            caps.push((*known).to_string());
        }
    }
    check_capabilities(req)
}

/// `capabilities` within [`limits::MAX_CAPABILITIES`] items of at most
/// [`limits::MAX_CAPABILITY_CHARS`] characters.
pub fn check_capabilities(req: &StartRunRequest) -> Result<(), &'static str> {
    let Some(caps) = &req.capabilities else {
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
    /// Pack version this run is pinned to (`pack_id@version`).
    pub pack_version: String,
    /// Workflow version this run is pinned to.
    pub workflow_version: String,
    /// Opaque, encrypted, authenticated cursor. Echo it back verbatim.
    pub run_token: String,
    pub directive: StepDirective,
    /// The run's `run_context`, as the cell holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// Whether the pinned workflow version has a stage that delivers the
    /// change (push, pull request, merge). Set by Tamma AI Lite; the Full
    /// gateway passes on what its cell says, and leaves it out when the cell
    /// does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivers_changes: Option<bool>,
}

/// Which engine serves a workflow in a [`WorkflowCatalogResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowTier {
    Lite,
    Full,
}

/// `GET` [`LITE_WORKFLOW_CATALOG_PATH`] or [`WORKFLOW_CATALOG_PATH`]: what
/// this client may start. It names
/// workflows and what they do in outline, never their steps, briefs, limits,
/// gates or thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowCatalogResponse {
    /// The protocol negotiated for this request.
    pub protocol_version: String,
    /// The pack version (`pack_id@version`) a new run from this client pins,
    /// as a start resolves it. Every listed workflow pins to it. Left out when
    /// nothing is listed, or when the listed workflows pin to more than one
    /// pack (each workflow then pins to its own pack's active version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_version: Option<String>,
    /// Sorted by `id`. Only workflows a start from this client would pin
    /// and could ever run: none a parent run alone starts, none above its
    /// protocol, none that needs a capability the client does not declare
    /// (such as `reads_stages`). A start of a workflow left out is refused
    /// as it would be without the catalog.
    #[schemars(length(max = 512))]
    pub workflows: Vec<WorkflowCatalogEntry>,
    /// A start here needs no title, summary or original request: the client
    /// keeps them and adds them to the steps itself. Left out when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_without_text: bool,
}

/// One workflow in a [`WorkflowCatalogResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowCatalogEntry {
    /// The `workflow_id` to start.
    pub id: String,
    pub title: String,
    /// The workflow version a start pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_version: Option<String>,
    pub tier: WorkflowTier,
    /// Whether a stage of it delivers the change (push, pull request, merge).
    pub delivers_changes: bool,
    /// The roles its stages run as, each once, in stage order.
    pub roles: Vec<Role>,
    /// Whether a start would be accepted now. `false`: it is turned off or
    /// held for now, and a start answers `WORKFLOW.NOT_AVAILABLE`.
    pub available: bool,
    /// Why it is not available, in the same neutral words whether it is
    /// turned off or held; left out when it is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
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
    /// Structured output schema identifier (e.g. `"review_vote"`, `"review_findings"`).
    /// Omitted on the wire when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<String>,
    /// Explicit review-vote operation flag (Story D15-2): instructs clients to extract
    /// `review_approved` on any specialist role turn, not only `Role::Reviewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_vote: Option<bool>,
    /// Brain-supplied tracker labels on `labels.write` stages (Story D15-2b).
    /// Closed `tamma:` vocabulary; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Earlier stages of this run whose output the client adds to this
    /// step's provider turns, from its own run history: for each, the latest
    /// completed attempt, or a note that it has not run. Brain never sees
    /// that output. Omitted when the stage reads none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_stages: Option<Vec<String>>,
    /// Optional step fields a cell set (narration, timeouts, policies).
    #[serde(flatten)]
    pub extras: StepExtras,
}

/// A typed, governed operation the client executes exactly as specified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExactCall {
    /// One model conversation as `role` on a `tier` model, restricted to the
    /// listed tools and optional turn budget.
    ProviderTurn {
        role: Role,
        tier: ModelTier,
        allowed_tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_turns: Option<u16>,
        /// Wall-clock budget for the turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// A client skill the turn runs with, by name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill: Option<String>,
    },
    /// Run a verification gate; every listed check must be reported.
    VerifyGate {
        gate_id: String,
        required_checks: Vec<String>,
        /// How each check is found and whether it must pass.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checks: Option<Vec<CheckSpec>>,
    },
    /// Perform a pre-approved git action identified by key (e.g. `commit`,
    /// `open_pull_request`).
    GitAction {
        action_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_detached: Option<bool>,
        /// Tamma engine 21: as a `tracker_action`'s `params`, for a key that
        /// has some without a field of their own (`git.branch.delete.local`:
        /// `items`). The cell checked them against the key's params.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<BTreeMap<String, serde_json::Value>>,
    },
    /// Invoke one MCP tool whose arguments must validate against the
    /// referenced schema.
    McpTool {
        server: String,
        tool: String,
        args_schema_ref: String,
    },
    /// File (or reuse, by exact title) a tracker issue for review findings
    /// deferred as a known issue or tech debt, and note it where the project
    /// keeps such notes. Clients that declared `file_issue` only.
    FileIssue {
        /// `known-issue` | `tech-debt`.
        kind: String,
        title: String,
        body: String,
        labels: Vec<String>,
        doc_location_hint: String,
        code_comment: FileIssueCodeComment,
        /// `backlog` | `fix_next`.
        when: String,
        finding_ids: Vec<String>,
    },
    /// Report facts about the project (protocol v3).
    ProjectProbe { probes: Vec<ProjectProbeKind> },
    /// One repository hygiene operation (protocol v3).
    HygieneAction { action: HygieneOp },
    /// Report the done checks' facts (protocol v3).
    DoneFacts { checks: Vec<String> },
    /// One governed tracker operation, by key (e.g. `close_issue`).
    TrackerAction {
        action: String,
        /// Tamma #803: each value a literal (a bool, a text, a list of
        /// texts) or `{"fill": "…"}`, which only the client fills. Tamma
        /// engine 14: or `{"from": "stage.field"}`, the list at that field of
        /// an earlier stage's reply, which only the client has. The cell
        /// checked them against the key's params in the activity catalog.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<BTreeMap<String, serde_json::Value>>,
    },
    /// Tamma engine 21: one action on the code host, by key
    /// (`forge.pr.comment`, `forge.pr.review.comment`), with `params` as a
    /// `tracker_action`'s. Each action needs its own capability.
    ForgeAction {
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<BTreeMap<String, serde_json::Value>>,
    },
    /// Tamma engine 22: the client checks the evidence of a disputed
    /// refusal again, with no model turn, and reports `verification`.
    VerifyRefusal {
        refusal_id: String,
        dispute_id: String,
        evidence_sha256: String,
    },
}

impl ExactCall {
    /// Every `type` the gateway reads. A cell that sends another is refused
    /// with `CELL.UNKNOWN_CALL_TYPE`, never dropped.
    pub const TYPES: [&'static str; 11] = [
        "provider_turn",
        "verify_gate",
        "git_action",
        "mcp_tool",
        "file_issue",
        "project_probe",
        "hygiene_action",
        "done_facts",
        "tracker_action",
        "forge_action",
        "verify_refusal",
    ];
}

/// A check of a verify gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckSpec {
    pub check_id: String,
    pub source: CheckSource,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckSource {
    Confirmed,
    ManifestDiscovered,
    Declared,
}

/// Where `file_issue` leaves a comment in the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileIssueCodeComment {
    pub prefix: String,
    pub sites: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectProbeKind {
    GitStatus,
    GitRemote,
    ProjectType,
    AgentInstructions,
    CheckDiscovery,
    HygieneScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HygieneOp {
    Scan,
    Propose,
    Apply,
}

/// Optional step fields a cell may set, passed to the client unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepExtras {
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
    /// Tamma #799 (engine 7): the client repeats this step once per target
    /// an earlier stage listed, and sends one receipt with
    /// [`StepReceipt::items`]. The cell always fills in the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<ForEach>,
    /// Tamma #800 (engine 8): what the receipt's [`StepReceipt::report`]
    /// must hold, and caps the client checks on the output it keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Box<StepOutput>>,
    /// Tamma #800: the hash this step locks or must match
    /// ([`StepReceipt::hashes`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<Box<StepHash>>,
    /// Tamma #803 (engine 9): the brief as a template. The client fills it
    /// on its own computer and uses it instead of `brief`, which is then only
    /// the stage's title. Passed on unfilled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_fill: Option<FillTemplate>,
    /// Tamma #803: how many of the last `exact_calls` come after the model's
    /// turn, 1 to [`MAX_AFTER_CALLS`]. The client makes them in order, stops
    /// at the first that is not done, and reports each in
    /// [`StepReceipt::calls`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_calls: Option<u8>,
    /// Tamma #805 (engine 10): on a review, the 1 to [`MAX_SEATS`] different
    /// canonical roles that each review once, on their own. The client
    /// sends one receipt with `result` (`approved` or `rejected`) and
    /// [`StepReceipt::votes`]; the cell decides whether they pass. Always
    /// with [`Self::pass`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seats: Option<Vec<Role>>,
    /// Tamma #805: with [`Self::seats`], how many must approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<SeatsPass>,
    /// Tamma #806 (engine 11): a later stage starts a flow for each target
    /// this step lists, so the receipt says how many in
    /// [`StepReceipt::targets`]. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_targets: Option<bool>,
    /// Tamma engine 13: the prompt this step runs with, in parts, in their
    /// final order. Passed on unchanged within [`StepPrompt::is_valid`];
    /// left out when the stage names no prompt. `brief` stays as it is.
    /// Boxed to keep the step small; an explicit `null` is refused, never
    /// read as left out.
    #[serde(
        default,
        deserialize_with = "prompt_present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "StepPrompt")]
    pub prompt: Option<Box<StepPrompt>>,
    /// Tamma engine 17: the client refuses every action above a read in the model's turn. Only ever `true`; left out otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Tamma engine 22: the refusal this step goes back for
    /// ([`crate::StepRefusal`]). Passed on unchanged within its shape, and
    /// held back from a client without [`crate::CAPABILITY_REFUSAL_DISPUTE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Box<crate::StepRefusal>>,
    /// Tamma engine 26: the step does the work again because the person asked
    /// for a change at an approval ([`StepRework`]). Passed on unchanged, the
    /// same when the step is handed out again, and held back from a client
    /// without [`CAPABILITY_APPROVAL_CHANGES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rework: Option<Box<StepRework>>,
    /// Tamma #893: the `action_outcome` values this cell takes for this step
    /// beyond `done`, `needs_approval` and `denied`, by name (for now
    /// `nothing_to_do`, on a `commit` stage). Passed on unchanged, names this
    /// gateway does not know included. A client ignores names it does not
    /// know; left out (never sent empty) means it sends no other value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepts_action_outcomes: Vec<String>,
    /// Checks among `build`, `lint`, `typecheck` that this step's checks ask
    /// for and accept in [`StepReceipt::checks_absent`] for a check the
    /// project does not define. Left out when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16))]
    pub accepts_checks_absent: Vec<AbsentCheck>,
}

impl StepExtras {
    /// No extras.
    pub const NONE: Self = Self {
        step_kind: None,
        narration: None,
        timeout_ms: None,
        poll_interval_ms: None,
        retry_policy: None,
        approval_policy: None,
        for_each: None,
        output: None,
        hash: None,
        brief_fill: None,
        after_calls: None,
        seats: None,
        pass: None,
        count_targets: None,
        prompt: None,
        read_only: None,
        refusal: None,
        rework: None,
        accepts_action_outcomes: Vec::new(),
        accepts_checks_absent: Vec::new(),
    };

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Why a step does the work again (Tamma engine 26). What the person wrote is
/// on their computer: the client finds it by `wait_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StepRework {
    /// `changes_requested`. A client treats a reason it does not know the
    /// same.
    pub reason: String,
    /// The approval that was answered with [`CHOICE_REQUEST_CHANGES`].
    pub wait_id: String,
}

/// The prompt a step runs with (Tamma engine 13): its parts, in their
/// final order, from the client's prompt store. Placeholders (`{{name}}`)
/// go out unfilled; only the client fills them. The cell and the gateway
/// pass the parts on unchanged: never reordered, filled or trimmed.
///
/// Read only from a JSON object, as is each part: a derived reader would
/// also take positional arrays and write them back as objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepPrompt {
    #[schemars(length(min = 1, max = 8))]
    pub parts: Vec<PromptPart>,
}

/// One part of a [`StepPrompt`], by where its text comes from. Each kind
/// takes exactly its own names: a `role` part a `role`, an `action` part a
/// `role` and an `action`, a `step` part neither. `source` is a string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum PromptPart {
    /// The role's own prompt.
    Role {
        #[schemars(regex(pattern = r"^[a-z0-9_-]{1,64}$"))]
        role: String,
        #[schemars(length(min = 1))]
        text: String,
    },
    /// The prompt of one action of a role.
    Action {
        #[schemars(regex(pattern = r"^[a-z0-9_-]{1,64}$"))]
        role: String,
        #[schemars(regex(pattern = r"^[a-z0-9_-]{1,64}$"))]
        action: String,
        #[schemars(length(min = 1))]
        text: String,
    },
    /// The stage's own text.
    Step {
        #[schemars(length(min = 1))]
        text: String,
    },
}

/// A step's `prompt` when the key is there: an object, never `null`.
fn prompt_present<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Box<StepPrompt>>, D::Error> {
    StepPrompt::deserialize(d).map(|p| Some(Box::new(p)))
}

impl<'de> Deserialize<'de> for StepPrompt {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Prompt;
        impl<'de> serde::de::Visitor<'de> for Prompt {
            type Value = StepPrompt;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a prompt object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let mut parts = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "parts" if parts.is_none() => {
                            parts = Some(map.next_value::<Vec<PromptPart>>()?);
                        }
                        "parts" => return Err(A::Error::duplicate_field("parts")),
                        other => return Err(A::Error::unknown_field(other, &["parts"])),
                    }
                }
                let parts = parts.ok_or_else(|| A::Error::missing_field("parts"))?;
                Ok(StepPrompt { parts })
            }
        }
        d.deserialize_map(Prompt)
    }
}

impl<'de> Deserialize<'de> for PromptPart {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &["source", "role", "action", "text"];
        const SOURCES: &[&str] = &["role", "action", "step"];
        struct Part;
        impl<'de> serde::de::Visitor<'de> for Part {
            type Value = PromptPart;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a prompt part object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let mut fields: [Option<String>; 4] = Default::default();
                while let Some(key) = map.next_key::<String>()? {
                    let Some(i) = FIELDS.iter().position(|f| *f == key) else {
                        return Err(A::Error::unknown_field(&key, FIELDS));
                    };
                    if fields[i].is_some() {
                        return Err(A::Error::duplicate_field(FIELDS[i]));
                    }
                    fields[i] = Some(map.next_value::<String>()?);
                }
                let [source, role, action, text] = fields;
                let source = source.ok_or_else(|| A::Error::missing_field("source"))?;
                let text = text.ok_or_else(|| A::Error::missing_field("text"))?;
                // Each source takes exactly its own names.
                match (source.as_str(), role, action) {
                    ("role", Some(role), None) => Ok(PromptPart::Role { role, text }),
                    ("action", Some(role), Some(action)) => {
                        Ok(PromptPart::Action { role, action, text })
                    }
                    ("step", None, None) => Ok(PromptPart::Step { text }),
                    ("role" | "action" | "step", _, _) => Err(A::Error::custom(
                        "a prompt part's names do not match its source",
                    )),
                    (other, _, _) => Err(A::Error::unknown_variant(other, SOURCES)),
                }
            }
        }
        d.deserialize_map(Part)
    }
}

impl PromptPart {
    /// The part's text.
    pub fn text(&self) -> &str {
        match self {
            Self::Role { text, .. } | Self::Action { text, .. } | Self::Step { text } => text,
        }
    }

    /// Its names within [`prompt_name_ok`] and its text 1 to
    /// [`limits::MAX_PROMPT_PART_TEXT_BYTES`] bytes: never empty.
    pub fn is_valid(&self) -> bool {
        let names_ok = match self {
            Self::Role { role, .. } => prompt_name_ok(role),
            Self::Action { role, action, .. } => prompt_name_ok(role) && prompt_name_ok(action),
            Self::Step { .. } => true,
        };
        names_ok && (1..=limits::MAX_PROMPT_PART_TEXT_BYTES).contains(&self.text().len())
    }
}

impl StepPrompt {
    /// 1 to [`limits::MAX_PROMPT_PARTS`] parts, each [`PromptPart::is_valid`],
    /// their texts together within [`limits::MAX_PROMPT_TEXT_BYTES`].
    pub fn is_valid(&self) -> bool {
        (1..=limits::MAX_PROMPT_PARTS).contains(&self.parts.len())
            && self.parts.iter().all(PromptPart::is_valid)
            && self.parts.iter().map(|p| p.text().len()).sum::<usize>()
                <= limits::MAX_PROMPT_TEXT_BYTES
    }
}

/// A prompt name: 1 to [`limits::MAX_PROMPT_NAME_CHARS`] characters, each
/// a lower-case ASCII letter, a digit, `-` or `_`.
pub fn prompt_name_ok(s: &str) -> bool {
    (1..=limits::MAX_PROMPT_NAME_CHARS).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Most targets one `for_each` step repeats over (the cell's
/// `CatalogForEach.MaxTargets`).
pub const MAX_FOR_EACH_TARGETS: usize = 32;

/// Most child flows one `sub_flow` stage with `for_each` starts, one per
/// target (the cell's `CatalogForEach.MaxFlows`, Tamma #806): the client
/// may work on all of them at the same time.
pub const MAX_FOR_EACH_FLOWS: usize = 8;

/// The number of a child's target (`target-0`, `target-1`, …, as the cell
/// writes them: no leading zero) below `max`, or `None`.
pub fn target_number(id: &str, max: usize) -> Option<usize> {
    let n = id.strip_prefix("target-")?;
    if n.is_empty() || n.len() > 2 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if n.len() > 1 && n.starts_with('0') {
        return None;
    }
    let n: usize = n.parse().ok()?;
    (n < max).then_some(n)
}

/// How a step repeats once per target (Tamma #799). The client reads the
/// targets from its own output of `from_stage`; their names never leave
/// the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForEach {
    /// The earlier stage whose output lists the targets.
    pub from_stage: String,
    /// The most targets, 1 to [`MAX_FOR_EACH_TARGETS`].
    pub max: u32,
    pub mode: ForEachMode,
    pub on_error: ForEachOnError,
}

/// How the targets take turns. A step's `for_each` is always
/// `sequential`; `parallel` is only for a `sub_flow` stage's child flows
/// (Tamma #806), which then all run at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForEachMode {
    Sequential,
    Parallel,
}

/// What a target that fails does to the others. A step's `for_each` always
/// stops at the first; `continue` is only for a `sub_flow` stage's child
/// flows (Tamma #806).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForEachOnError {
    Stop,
    Continue,
}

/// How one target of a `for_each` step ended, or one child flow of a stage
/// that runs a flow per target (Tamma #806).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepReceiptItem {
    /// The target: `target-0` up. A `for_each` step lists `target-0`,
    /// `target-1`, … without a gap. The fan-in of a flow per target lists
    /// exactly the children of the answer it ends, whatever their numbers:
    /// a sequential round only `target-3`, say, and a round that starts
    /// again the targets that did not finish `target-1` and `target-4`.
    pub id: String,
    pub status: TargetStatus,
    /// Left out on `succeeded`, required otherwise (the cell checks it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<TargetReasonCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetStatus {
    Succeeded,
    Failed,
    Skipped,
    Unknown,
}

/// Why a target did not succeed: Tamma #799's closed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetReasonCode {
    Failed,
    SkippedAfterFailure,
    ApprovalDenied,
    PlanChanged,
    MissingStageOutput,
    TruncatedStageOutput,
    Cancelled,
    Interrupted,
    TimedOut,
    Unreachable,
    GovernanceDenied,
    UnknownState,
    TooManyItems,
    /// Tamma #806: of a child flow that completed, whose part the client
    /// could not bring together with the others. Only with `failed`, and
    /// only for a child of a `sub_flow` stage with `for_each`.
    MergeConflict,
}

/// Most values a step reports ([`StepOutput::report`], [`StepReceipt::report`]).
pub const MAX_REPORT_FIELDS: usize = 16;
/// Largest count a report holds.
pub const MAX_REPORT_COUNT: u32 = 1_000_000;
/// Most hashes a receipt reports, and a flow names.
pub const MAX_HASHES: usize = 4;
/// Most inputs a start gives.
pub const MAX_START_INPUTS: usize = 16;
/// Most rules of a step's `output`, and fields of its `local` part.
pub const MAX_OUTPUT_RULES: usize = 8;
pub const MAX_OUTPUT_LOCAL_FIELDS: usize = 16;
/// Most turns a client may spend correcting a step's output
/// ([`StepOutput::repair_turns`], the cell's `MaxRepairTurns`).
pub const MAX_REPAIR_TURNS: u8 = 3;

/// What a step must hand back (Tamma #800). The client checks its whole
/// output on its own computer and sends only [`StepReceipt::report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<BTreeMap<String, ReportField>>,
    /// The reported enum that is the step's `result`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<OutputRule>>,
    /// Caps on the output that stays on the computer; only the client
    /// checks them. Passed on as the cell sent them. A field declares
    /// `max_items` (a list), `max_chars` (a text, or each entry of the
    /// list), or both. `sections` and `documents` (lists of ids) are not
    /// supported by any client: a flow must not use them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<BTreeMap<String, serde_json::Value>>,
    /// How often the client may ask the model to correct an output that
    /// does not fit, 0 to [`MAX_REPAIR_TURNS`]; left out means 1. Only the
    /// client counts them. From engine 20 (Tamma f7aced72); older cells
    /// never send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // The schema's maximum is MAX_REPAIR_TURNS (tests/schemas.rs keeps them equal).
    #[schemars(range(max = 3))]
    pub repair_turns: Option<u8>,
}

/// The type of one reported value: exactly one of these is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportField {
    #[serde(rename = "enum", default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bool: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<bool>,
}

/// `{"if": {"ne": ["met", "total"]}, "result": "poor"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputRule {
    #[serde(rename = "if")]
    pub condition: BTreeMap<String, serde_json::Value>,
    pub result: String,
}

/// The hash a step reports in its receipt's `hashes`: one it locks, or one
/// it must match (with the locked value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepHash {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "match")]
    pub matches: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// The locked hash a person's answer is for (Tamma #800).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HashBinding {
    pub name: String,
    pub sha256: String,
}

/// One reported value: a closed id or a SHA-256 (text), a count or a bool.
/// Never free text, a fraction, a list or an object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ReportValue {
    Bool(bool),
    Count(u32),
    Text(String),
}

/// Whether `s` is a SHA-256 in lower-case hex.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A receipt's `report` as the cell takes it (`CatalogReport.IsWellFormed`):
/// at most [`MAX_REPORT_FIELDS`], each name an id, each value an id, a
/// SHA-256, a count up to [`MAX_REPORT_COUNT`] or a bool.
pub fn report_ok(report: &BTreeMap<String, ReportValue>) -> bool {
    report.len() <= MAX_REPORT_FIELDS
        && report.iter().all(|(k, v)| {
            receipt_result_ok(k)
                && match v {
                    ReportValue::Bool(_) => true,
                    ReportValue::Count(n) => *n <= MAX_REPORT_COUNT,
                    ReportValue::Text(t) => receipt_result_ok(t) || is_sha256_hex(t),
                }
        })
}

/// A receipt's `hashes` as the cell takes them: at most [`MAX_HASHES`], each
/// name an id and each value a SHA-256 in lower-case hex.
pub fn hashes_ok(hashes: &BTreeMap<String, String>) -> bool {
    hashes.len() <= MAX_HASHES
        && hashes
            .iter()
            .all(|(k, v)| receipt_result_ok(k) && is_sha256_hex(v))
}

/// A start's `inputs` as the cell takes them: at most [`MAX_START_INPUTS`],
/// each name and value an id.
pub fn inputs_ok(inputs: &BTreeMap<String, String>) -> bool {
    inputs.len() <= MAX_START_INPUTS
        && inputs
            .iter()
            .all(|(k, v)| receipt_result_ok(k) && receipt_result_ok(v))
}

/// Cell `400` codes of engine 8 (Tamma #800). The client sees them unchanged.
pub const ENGINE_8_CELL_ERRORS: [&str; 7] = [
    "missing_inputs",
    "invalid_inputs",
    "unexpected_inputs",
    "invalid_report",
    "unexpected_report",
    "invalid_hashes",
    "unexpected_hashes",
];

/// Reasons a `for_each` stage fails with (Tamma #799). They reach the
/// client as an escalation's or a wait's `reason_code`, unchanged.
pub const FOR_EACH_FAILURE_REASONS: [&str; 5] = [
    "targets_failed",
    "targets_unknown",
    "items_missing",
    "no_targets",
    "plan_changed",
];

/// Cell `400` codes for a `for_each` receipt: a malformed `items` list, and
/// `items` on a stage without `for_each`. The client sees them unchanged.
pub const CELL_ERROR_INVALID_ITEMS: &str = "invalid_items";
pub const CELL_ERROR_UNEXPECTED_ITEMS: &str = "unexpected_items";
/// Cell `400` codes for a receipt's `report` and `hashes` out of the cell's
/// bounds ([`report_ok`], [`hashes_ok`]).
pub const CELL_ERROR_INVALID_REPORT: &str = "invalid_report";
pub const CELL_ERROR_INVALID_HASHES: &str = "invalid_hashes";
/// Cell `400` code for a receipt's `checks_absent` naming anything outside
/// `build`, `lint`, `typecheck` (or exceeding [`MAX_CHECKS_ABSENT`]).
pub const CELL_ERROR_INVALID_CHECKS_ABSENT: &str = "invalid_checks_absent";
/// Most entries accepted in `checks_absent` / `accepts_checks_absent` (duplicates ignored).
pub const MAX_CHECKS_ABSENT: usize = 16;

/// A check among `build`, `lint`, `typecheck` — a check the project does not
/// define. A check that is defined but whose command is missing or cannot run
/// is failed, or a missing tool; it is not absent.
///
/// Read only from a JSON string: a derived reader would also take an
/// object such as `{"lint": null}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AbsentCheck {
    Build,
    Lint,
    Typecheck,
}

impl<'de> Deserialize<'de> for AbsentCheck {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        const NAMES: &[&str] = &["build", "lint", "typecheck"];
        struct Name;
        impl serde::de::Visitor<'_> for Name {
            type Value = AbsentCheck;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an absent check name string")
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
                AbsentCheck::from_check_name(s).ok_or_else(|| E::unknown_variant(s, NAMES))
            }
        }
        d.deserialize_str(Name)
    }
}

impl AbsentCheck {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Lint => "lint",
            Self::Typecheck => "typecheck",
        }
    }

    pub fn from_check_name(name: &str) -> Option<Self> {
        match name {
            "build" => Some(Self::Build),
            "lint" => Some(Self::Lint),
            "typecheck" => Some(Self::Typecheck),
            _ => None,
        }
    }
}

/// One plain sentence naming the absent checks for a review brief; `None` when empty.
pub fn checks_absent_review_note(absent: &[AbsentCheck]) -> Option<String> {
    let mut unique: Vec<&'static str> = Vec::new();
    for check in absent {
        let name = check.as_str();
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    match unique.as_slice() {
        [] => None,
        [one] => Some(format!("This project has no {one} command.")),
        [first, second] => Some(format!("This project has no {first} or {second} command.")),
        [head @ .., last] => Some(format!(
            "This project has no {}, or {last} command.",
            head.join(", ")
        )),
    }
}

fn absent_checks_or_null<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<AbsentCheck>, D::Error> {
    let list = Option::<Vec<AbsentCheck>>::deserialize(d)?.unwrap_or_default();
    if list.len() > MAX_CHECKS_ABSENT {
        return Err(serde::de::Error::custom(format!(
            "checks_absent has more than {MAX_CHECKS_ABSENT} items"
        )));
    }
    Ok(list)
}

/// The cell's code for a client body whose `receipt` the typed parse
/// refused because of a value the cell would take as JSON and refuse as
/// out of its closed set: an item that is `null`, an item without its `id`
/// or `status` (or with `null` there), or with a `status` or `reason_code`
/// that is not one of them ([`CELL_ERROR_INVALID_ITEMS`]); a call's
/// `status` ([`CELL_ERROR_INVALID_CALLS`]); a receipt's or a respond's
/// `reason_code` ([`CELL_ERROR_INVALID_REASON_CODE`]); a `report` value
/// that is not an id, a SHA-256, a count from 0 to [`MAX_REPORT_COUNT`] or
/// a bool ([`CELL_ERROR_INVALID_REPORT`]); or a `verification`'s `verdict`,
/// or a fact's `kind` or `tool_state` ([`crate::ERROR_INVALID_RECEIPT`]). `None`
/// for anything the cell could not read at all (an item that is not an
/// object, a field of another kind or one it does not know), which keeps the
/// typed parse's own message, as the cell answers `invalid_body` first.
/// Read only after the typed parse failed.
pub fn malformed_receipt_code(body: &[u8]) -> Option<&'static str> {
    use crate::refusal::{RefusalFactKind, RefusalVerdict, RefusalVerification, ToolState};
    use serde_json::Value;
    let body: Value = serde_json::from_slice(body).ok()?;
    let not_one_of = |v: &Value, closed: fn(Value) -> bool| {
        v.as_str()
            .is_some_and(|s| !closed(Value::String(s.to_owned())))
    };
    // A respond's `reason_code` (Tamma #803), sent instead of a choice.
    if body.get("wait_id").is_some()
        && body
            .get("reason_code")
            .is_some_and(|c| not_one_of(c, |v| serde_json::from_value::<FillReasonCode>(v).is_ok()))
    {
        return Some(CELL_ERROR_INVALID_REASON_CODE);
    }
    let receipt = body.get("receipt")?.as_object()?;
    if let Some(items) = receipt.get("items").and_then(Value::as_array) {
        const FIELDS: [&str; 3] = ["id", "status", "reason_code"];
        // What the cell reads: every item `null` or an object of known
        // fields, each a string or `null`.
        let readable = items.iter().all(|item| match item {
            Value::Null => true,
            Value::Object(m) => m
                .iter()
                .all(|(k, v)| FIELDS.contains(&k.as_str()) && (v.is_string() || v.is_null())),
            _ => false,
        });
        if !readable {
            return None;
        }
        let closed = |v: Option<&Value>, ok: fn(Value) -> bool| match v {
            None | Some(Value::Null) => true,
            Some(v) => ok(v.clone()),
        };
        let bad_item = |item: &Value| {
            let Some(m) = item.as_object() else {
                return true;
            };
            !m.get("id").is_some_and(Value::is_string)
                || !m.get("status").is_some_and(Value::is_string)
                || !closed(m.get("status"), |v| {
                    serde_json::from_value::<TargetStatus>(v).is_ok()
                })
                || !closed(m.get("reason_code"), |v| {
                    serde_json::from_value::<TargetReasonCode>(v).is_ok()
                })
        };
        if items.iter().any(bad_item) {
            return Some(CELL_ERROR_INVALID_ITEMS);
        }
    }
    // Tamma #803, as the cell's `CatalogCalls.AreWellFormed`: a call that is
    // `null`, has no `id` or `status` (or `null` there), or a `status` out of
    // the closed set. What the cell cannot read at all (a call that is not
    // an object, a field of another kind or one it does not know) keeps the
    // parse's own message, as the cell answers `invalid_body` first.
    if let Some(calls) = receipt.get("calls").and_then(Value::as_array) {
        const FIELDS: [&str; 2] = ["id", "status"];
        let readable = calls.iter().all(|call| match call {
            Value::Null => true,
            // Both fields are required when the cell reads a call, so one
            // without either is `invalid_body` there, before any rule.
            Value::Object(m) => {
                FIELDS.iter().all(|f| m.contains_key(*f))
                    && m.iter().all(|(k, v)| {
                        FIELDS.contains(&k.as_str()) && (v.is_string() || v.is_null())
                    })
            }
            _ => false,
        });
        let bad_call = |call: &Value| {
            !call.get("id").is_some_and(Value::is_string)
                || !call.get("status").is_some_and(Value::is_string)
                || not_one_of(&call["status"], |v| {
                    serde_json::from_value::<CallStatus>(v).is_ok()
                })
        };
        if readable && calls.iter().any(bad_call) {
            return Some(CELL_ERROR_INVALID_CALLS);
        }
    }
    if receipt
        .get("reason_code")
        .is_some_and(|c| not_one_of(c, |v| serde_json::from_value::<FillReasonCode>(v).is_ok()))
    {
        return Some(CELL_ERROR_INVALID_REASON_CODE);
    }
    if receipt
        .get("report")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|report| {
            report
                .values()
                .any(|v| serde_json::from_value::<ReportValue>(v.clone()).is_err())
        })
    {
        return Some(CELL_ERROR_INVALID_REPORT);
    }
    if let Some(absent) = receipt.get("checks_absent") {
        let invalid = match absent {
            Value::Null => false,
            Value::Array(items) => {
                items.len() > MAX_CHECKS_ABSENT
                    || items
                        .iter()
                        .any(|v| v.as_str().and_then(AbsentCheck::from_check_name).is_none())
            }
            _ => true,
        };
        if invalid {
            return Some(CELL_ERROR_INVALID_CHECKS_ABSENT);
        }
    }
    // Tamma #875: a verification's `verdict`, and its facts' `kind` and
    // `tool_state`. Readable when it parses with a value of the closed sets
    // in the place of each other string.
    if let Some(v) = receipt.get("verification") {
        let mut known = v.clone();
        let mut replaced = false;
        let mut close = |v: Option<&mut Value>, closed: fn(Value) -> bool, one: &str| {
            if let Some(v) = v.filter(|v| not_one_of(v, closed)) {
                *v = Value::from(one);
                replaced = true;
            }
        };
        close(
            known.get_mut("verdict"),
            |v| serde_json::from_value::<RefusalVerdict>(v).is_ok(),
            "upheld",
        );
        let facts = known.get_mut("facts").and_then(Value::as_array_mut);
        for fact in facts.into_iter().flatten() {
            close(
                fact.get_mut("kind"),
                |v| serde_json::from_value::<RefusalFactKind>(v).is_ok(),
                "design",
            );
            close(
                fact.get_mut("tool_state"),
                |v| serde_json::from_value::<ToolState>(v).is_ok(),
                "absent",
            );
        }
        if replaced && serde_json::from_value::<RefusalVerification>(known).is_ok() {
            return Some(crate::refusal::ERROR_INVALID_RECEIPT);
        }
    }
    None
}

/// Cell `422` on start: the flow, or a child flow it pins, uses `for_each`
/// and the client did not declare [`CAPABILITY_FOR_EACH`]. No run is made.
/// The client sees the code unchanged.
pub const CELL_ERROR_CLIENT_UPDATE_REQUIRED: &str = "client_update_required";

/// Most calls a step makes after its model turn (the cell's
/// `CatalogCalls.MaxAfter`).
pub const MAX_AFTER_CALLS: usize = 4;
/// Longest template of a gate question (the cell's
/// `CatalogFlowPolicy.MaxQuestion`), before filling.
pub const MAX_QUESTION_FILL_CHARS: usize = 1_000;
/// Longest template of a brief or a call param (the cell's
/// `CatalogFlowPolicy.MaxTemplate`), before filling.
pub const MAX_FILL_CHARS: usize = 4_000;
/// Most values a list param of a call holds (the cell's
/// `CatalogCalls.MaxListValues`).
pub const MAX_CALL_LIST_VALUES: usize = 16;

/// Text with placeholders (`{stage.field}`, `{input.name}`), Tamma #803.
/// Only the client fills it, on its own computer; the cell checked the
/// placeholders when the flow loaded and sends the template unfilled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FillTemplate {
    pub fill: String,
}

/// The questions a wait shows from the client's own output of an earlier
/// stage (Tamma #803). The answers stay on the computer; only the choice
/// (or a [`FillReasonCode`]) is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionsFrom {
    /// The stage whose output holds the list.
    pub stage: String,
    /// A field of that stage's `output.local` with `max_items`.
    pub field: String,
    /// Leave out questions already asked in this run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dedupe: bool,
}

/// How one call of a step's `after_calls` ended (Tamma #803). Only `done`
/// counts as done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepReceiptCall {
    /// `call-0` for the first call of `after_calls`, and so on.
    pub id: String,
    pub status: CallStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Done,
    NeedsApproval,
    Denied,
    Failed,
    Skipped,
    Unknown,
}

/// Why the client could not fill a text or show a wait's questions
/// (the cell's `CatalogFillReasons`), or could not use a step's prompt
/// (Tamma engine 13): a receipt's `reason_code` with `failed`, or a
/// respond's `reason_code` instead of a `choice`. Which codes a step or a
/// wait takes is the cell's to judge; the Full gateway passes every one on.
///
/// Read only from a JSON string: a derived reader would also take an
/// object such as `{"fill_too_long": null}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FillReasonCode {
    /// The filled text is over its cap. It is never cut short.
    FillTooLong,
    /// The client no longer has an output the text needs.
    MissingStageOutput,
    /// Engine 13: the step's [`StepExtras::prompt`] could not be filled or
    /// used.
    #[serde(rename = "prompt.template_invalid")]
    PromptTemplateInvalid,
}

impl<'de> Deserialize<'de> for FillReasonCode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        const CODES: &[&str] = &[
            "fill_too_long",
            "missing_stage_output",
            "prompt.template_invalid",
        ];
        struct Code;
        impl serde::de::Visitor<'_> for Code {
            type Value = FillReasonCode;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a reason code string")
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
                match s {
                    "fill_too_long" => Ok(FillReasonCode::FillTooLong),
                    "missing_stage_output" => Ok(FillReasonCode::MissingStageOutput),
                    "prompt.template_invalid" => Ok(FillReasonCode::PromptTemplateInvalid),
                    other => Err(E::unknown_variant(other, CODES)),
                }
            }
        }
        d.deserialize_str(Code)
    }
}

/// Why a run ended `not_delivered`, when there is more to say than that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotDeliveredReason {
    /// The undo after a refused push, pull request or merge failed: some of
    /// the work that led up to it may still be there.
    UndoFailed,
}

/// A receipt's `calls` as the cell takes them (`CatalogCalls.AreWellFormed`):
/// at most [`MAX_AFTER_CALLS`], with the ids `call-0`, `call-1`, … each
/// once. Whether the step asked for that many is the cell's to judge.
pub fn calls_ok(calls: &[StepReceiptCall]) -> bool {
    calls.len() <= MAX_AFTER_CALLS
        && (0..calls.len()).all(|i| {
            let id = format!("call-{i}");
            calls.iter().filter(|c| c.id == id).count() == 1
        })
}

/// Cell `400` codes of engine 9 (Tamma #803). The client sees them unchanged.
pub const ENGINE_9_CELL_ERRORS: [&str; 4] = [
    CELL_ERROR_UNEXPECTED_CALLS,
    CELL_ERROR_INVALID_CALLS,
    CELL_ERROR_INVALID_REASON_CODE,
    CELL_ERROR_UNEXPECTED_REASON_CODE,
];
/// `calls` on a step without `after_calls`.
pub const CELL_ERROR_UNEXPECTED_CALLS: &str = "unexpected_calls";
/// `calls` that are not one closed status for each call of `after_calls`.
pub const CELL_ERROR_INVALID_CALLS: &str = "invalid_calls";
/// A `reason_code` that is not a [`FillReasonCode`], or (on a receipt) on a
/// run of a workflow that is not a catalog flow.
pub const CELL_ERROR_INVALID_REASON_CODE: &str = "invalid_reason_code";
/// A respond's `reason_code` on a wait with nothing to fill or show.
pub const CELL_ERROR_UNEXPECTED_REASON_CODE: &str = "unexpected_reason_code";
/// An `answered_by: auto` answer that would approve an action: the cell's
/// refusal for an option the person must pick, and Lite's for an action
/// approval (`400`, `bad request: approval_requires_user`).
pub const CELL_ERROR_APPROVAL_REQUIRES_USER: &str = "approval_requires_user";
/// A malformed automatic direction marker on `desktop-debug` or
/// `desktop-coding` `retry` (Tamma #918): `400`,
/// `bad request: invalid_direction_answer`.
pub const CELL_ERROR_INVALID_DIRECTION_ANSWER: &str = "invalid_direction_answer";

/// Reasons a stage with `after_calls` fails with (Tamma #803). They reach
/// the client as an escalation's or a wait's `reason_code`, unchanged.
pub const CALLS_FAILURE_REASONS: [&str; 2] = ["calls_missing", "calls_incomplete"];

/// Most seats a review has (the cell's `CatalogFlowPolicy.MaxSeats`).
pub const MAX_SEATS: usize = 6;

/// How many seats of a review must approve (Tamma #805). Every seat counts,
/// also one that did not answer or did not decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeatsPass {
    /// More than half of all the seats.
    Majority,
    /// Every seat.
    All,
}

/// How the seats of a review voted (Tamma #805): counts only, who voted
/// what stays on the client's computer. The cell reads each as a 32-bit
/// integer, so a value it could not read does not parse here either; nor
/// does a list, which the cell does not read as votes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepVotes {
    pub approved: i32,
    pub rejected: i32,
    /// Seats that ran and gave no clear vote. A seat that never answered
    /// may be left out of every count.
    pub undecided: i32,
}

impl<'de> Deserialize<'de> for StepVotes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Counts {
            approved: i32,
            rejected: i32,
            undecided: i32,
        }
        struct OnlyAnObject;
        impl<'de> serde::de::Visitor<'de> for OnlyAnObject {
            type Value = Counts;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of approved, rejected and undecided")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Counts, A::Error> {
                Counts::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        let c = d.deserialize_map(OnlyAnObject)?;
        Ok(Self {
            approved: c.approved,
            rejected: c.rejected,
            undecided: c.undecided,
        })
    }
}

/// A receipt's `votes` as the cell takes them (`StepVotes.Fits` for the
/// most seats a step has): no count below zero and at most [`MAX_SEATS`]
/// in all. Whether the step has that many seats is the cell's to judge.
pub fn votes_ok(v: &StepVotes) -> bool {
    v.approved >= 0
        && v.rejected >= 0
        && v.undecided >= 0
        && i64::from(v.approved) + i64::from(v.rejected) + i64::from(v.undecided)
            <= MAX_SEATS as i64
}

/// Cell `400` codes of engine 10 (Tamma #805). The client sees them unchanged.
pub const ENGINE_10_CELL_ERRORS: [&str; 2] =
    [CELL_ERROR_UNEXPECTED_VOTES, CELL_ERROR_INVALID_VOTES];
/// `votes` on a step without `seats`.
pub const CELL_ERROR_UNEXPECTED_VOTES: &str = "unexpected_votes";
/// `votes` below zero, or more than the step has seats.
pub const CELL_ERROR_INVALID_VOTES: &str = "invalid_votes";

/// Reasons a review with seats fails with (Tamma #805): the votes are
/// missing, or the `result` is not what they add up to. They reach the
/// client as an escalation's or a wait's `reason_code`, unchanged.
pub const SEATS_FAILURE_REASONS: [&str; 1] = ["votes_invalid"];

/// A receipt's `targets` as the cell takes them: 0 to
/// [`MAX_REPORT_COUNT`] (the cell's `CatalogReport.MaxCount`).
pub fn targets_ok(n: i32) -> bool {
    (0..=MAX_REPORT_COUNT as i64).contains(&i64::from(n))
}

/// Cell `400` codes of engine 11 (Tamma #806). The client sees them unchanged.
pub const ENGINE_11_CELL_ERRORS: [&str; 2] =
    [CELL_ERROR_UNEXPECTED_TARGETS, CELL_ERROR_INVALID_TARGETS];
/// `targets` on a step or child without `count_targets`.
pub const CELL_ERROR_UNEXPECTED_TARGETS: &str = "unexpected_targets";
/// `targets` below zero or above [`MAX_REPORT_COUNT`].
pub const CELL_ERROR_INVALID_TARGETS: &str = "invalid_targets";

/// The cell's documented `409` codes (Tamma #806 and before). The client
/// sees `409` with the code: [`CELL_CONFLICT_WORKFLOW_NOT_AVAILABLE`] as
/// `WORKFLOW.NOT_AVAILABLE`, [`CELL_CONFLICT_INSTANCE_FINISHED`] as
/// `instance_finished`, any other as the message's code (`conflict:
/// child_outcome_mismatch`). A code not listed here is the generic
/// conflict.
pub const CELL_CONFLICT_CODES: [&str; 18] = [
    CELL_CONFLICT_WORKFLOW_NOT_AVAILABLE,
    "awaiting_children",
    "awaiting_human",
    "bookmark_claimed",
    "child_not_finished",
    "child_outcome_mismatch",
    "fan_in_mismatch",
    CELL_CONFLICT_INSTANCE_FINISHED,
    "instance_state_not_ready",
    CELL_CONFLICT_NEEDS_NEWER_CELL,
    "no_pending_step",
    "not_awaiting_human",
    "not_resumable",
    "run_id_conflict",
    CELL_CONFLICT_RUN_UNREADABLE,
    "stage_mismatch",
    "stale_bookmark",
    "wait_id_mismatch",
];
/// The flow is held back at the cell.
pub const CELL_CONFLICT_WORKFLOW_NOT_AVAILABLE: &str = "WORKFLOW.NOT_AVAILABLE";
/// The run has already finished.
pub const CELL_CONFLICT_INSTANCE_FINISHED: &str = "instance_finished";
/// The run needs a newer engine than the cell's; the cell leaves it as it is.
pub const CELL_CONFLICT_NEEDS_NEWER_CELL: &str = "needs_newer_cell";
/// Tamma #888: the cell cannot read the step or wait it stored for the run
/// ([`ActiveRun::decision_unreadable`]) and leaves the run as it is. The run
/// did not end, and the same request may pass later. The answer to a
/// next-step, a respond or an orc/decide, never to a cancel; its `reason` is
/// an [`UnreadableReason`].
pub const CELL_CONFLICT_RUN_UNREADABLE: &str = "run_unreadable";

/// Reasons a stage that runs a flow per target fails with before it starts
/// one (Tamma #806), besides `items_missing` and `no_targets` of
/// [`FOR_EACH_FAILURE_REASONS`]: more targets than its `max`. They reach the
/// client as an escalation's or a wait's `reason_code`, unchanged.
pub const FOR_EACH_FLOWS_FAILURE_REASONS: [&str; 1] = ["too_many_items"];

/// The flow a finished run offers the person next (Tamma #805): a flow id
/// and the version the run pinned at its start. The cell never starts it,
/// and a start always takes the newest version, so the version is
/// information, not a promise. Not `next_workflow_id`, which a client may
/// act on by itself. Only an object parses, as the cell writes it, never a
/// list of its two values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NextFlow {
    pub workflow_id: String,
    pub version: String,
}

impl<'de> Deserialize<'de> for NextFlow {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            workflow_id: String,
            version: String,
        }
        struct OnlyAnObject;
        impl<'de> serde::de::Visitor<'de> for OnlyAnObject {
            type Value = Fields;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of workflow_id and version")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Fields, A::Error> {
                Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        let f = d.deserialize_map(OnlyAnObject)?;
        Ok(Self {
            workflow_id: f.workflow_id,
            version: f.version,
        })
    }
}

/// Longest flow id (the cell's `IsFlowId`).
pub const MAX_FLOW_ID_CHARS: usize = 64;

/// A [`NextFlow`] as the cell makes it: a flow id (`[a-z][a-z0-9]*` in
/// parts joined by single `-`, at most [`MAX_FLOW_ID_CHARS`]) and a
/// `major.minor.patch` version, each part `0` or up to nine digits without
/// a leading zero (`FlowSemVer`).
pub fn next_flow_ok(n: &NextFlow) -> bool {
    let id = n.workflow_id.as_bytes();
    let id_ok = !id.is_empty()
        && id.len() <= MAX_FLOW_ID_CHARS
        && id[0].is_ascii_lowercase()
        && n.workflow_id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    let parts: Vec<&str> = n.version.split('.').collect();
    let version_ok = parts.len() == 3
        && parts.iter().all(|p| {
            (1..=9).contains(&p.len())
                && p.bytes().all(|b| b.is_ascii_digit())
                && (*p == "0" || !p.starts_with('0'))
        });
    id_ok && version_ok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// A short line the client shows while the step runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NarrationCue {
    pub label: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default)]
    pub importance: ImportanceLevel,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportanceLevel {
    #[default]
    Normal,
    Important,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepRetryPolicy {
    #[serde(default)]
    pub max_retries: u8,
    #[serde(default)]
    pub backoff_base_ms: u64,
    #[serde(default)]
    pub backoff_max_ms: u64,
    #[serde(default)]
    pub max_turn_resumes: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepApprovalPolicy {
    pub mode: StepApprovalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_level: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepApprovalMode {
    Auto,
    AlwaysAsk,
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
    /// A `commit` stage found nothing to commit (Tamma #893). Never `done`: no
    /// commit was made. The gateway passes it on and the cell decides where it
    /// is allowed; a client sends it only at a step that names it in
    /// [`StepExtras::accepts_action_outcomes`]. Tamma AI Lite has no commit
    /// stage and refuses it.
    NothingToDo,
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
            Role::Planner | Role::Architect => DocumentKind::Plan,
            Role::Implementer | Role::Repairer | Role::Developer => DocumentKind::Patch,
            Role::Tester => DocumentKind::TestReport,
            Role::Reviewer | Role::Pentester => DocumentKind::Review,
            Role::Orchestrator
            | Role::ProductOwner
            | Role::Devops
            | Role::Sre
            | Role::TechWriter
            | Role::UxDesigner
            | Role::Researcher
            | Role::Dba
            | Role::ScrumMaster
            | Role::Support => DocumentKind::Summary,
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
    /// Checks among `build`, `lint`, `typecheck` — each a check the project
    /// does not define (duplicates ignored). A check that is defined but
    /// whose command is missing or cannot run is failed, or a missing tool;
    /// it is not absent.
    #[serde(
        default,
        deserialize_with = "absent_checks_or_null",
        skip_serializing_if = "Vec::is_empty"
    )]
    #[schemars(with = "Option<Vec<AbsentCheck>>", length(max = 16))]
    pub checks_absent: Vec<AbsentCheck>,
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
    /// On `sync`, whether the sync changed the branch. On a step that does the
    /// work again ([`StepExtras::rework`]), `false` when it changed nothing:
    /// the person is told so and asked again. Left out, the run goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    /// `desktop-requirements` stages only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<RequirementsReceipt>,
    /// `desktop-debug` stages only. Passed to the cell as sent: the cell
    /// keeps only its closed values, ids and counts and refuses the rest
    /// (`400 invalid_receipt`). The gateway checks only the workflow and
    /// the size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<serde_json::Map<String, serde_json::Value>>,
    /// `desktop-coding` stages only (`checks`, `tests_written`,
    /// `tests_failed`, `fail_reason`, `red_tests_sha256`,
    /// `red_change_reason`; engine 21: `red_change_repeat`, at `red_review`
    /// only). Passed to the cell as sent; the cell checks
    /// the values (`400 invalid_receipt`).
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
    /// Canonical role admitted on the real AI turn dispatch path (Stories D15-1, D15-2, D15-3);
    /// omitted (`None`) on deterministic/bookkeeping steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_role: Option<Role>,
    /// The step's result, a closed id the flow routes on (Elsa engine 5,
    /// R1): `^[a-z][a-z0-9_-]{0,31}$`. Passed to the cell unchanged; a
    /// malformed value is refused (see [`receipt_result_ok`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// A `for_each` step's targets (Tamma #799), or the fan-in of a stage
    /// that runs a flow per target (Tamma #806), and only there. A step
    /// lists every target from `target-0` without a gap; an empty list is
    /// sent and kept as `[]`, and left out means "not reported", which is
    /// never a success. A fan-in has one item for each child of the answer
    /// it ends, by its `target` (a sequential round only `target-3`, a
    /// round that starts again only `target-1` and `target-4`), and only
    /// it may fail a child that completed with `merge_conflict`. Passed to
    /// the cell unchanged; the cell checks the list (`400 invalid_items`,
    /// `400 unexpected_items`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<StepReceiptItem>>,
    /// Of a step with `output` (Tamma #800): the values it declares, each an
    /// id, a count, a bool or a SHA-256. Passed to the cell unchanged within
    /// [`report_ok`]; the cell checks them against the step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<BTreeMap<String, ReportValue>>,
    /// Of a step with `hash` (Tamma #800): each hash's name and SHA-256 in
    /// lower-case hex, within [`hashes_ok`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hashes: Option<BTreeMap<String, String>>,
    /// Of a step with `after_calls`, and only there (Tamma #803): how each of
    /// those calls ended, within [`calls_ok`]. Left out means "not
    /// reported": any of them may have happened. Passed to the cell
    /// unchanged (`400 invalid_calls`, `400 unexpected_calls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<Vec<StepReceiptCall>>,
    /// With `failed`, on a step with a text to fill (Tamma #803) or a
    /// `prompt` (engine 13): why the client did not start it. Only catalog
    /// flows take one (`400 invalid_reason_code` otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<FillReasonCode>,
    /// Of a step with `seats`, and only there (Tamma #805): how many seats
    /// approved, rejected or did not decide, sent with `result`. Passed to
    /// the cell unchanged within [`votes_ok`] (`400 invalid_votes`,
    /// `400 unexpected_votes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub votes: Option<StepVotes>,
    /// Of a step or child with `count_targets`, and only there (Tamma #806):
    /// how many targets its output lists. Passed to the cell unchanged
    /// within [`targets_ok`] (`400 invalid_targets`,
    /// `400 unexpected_targets`); zero, or more than the stage that runs a
    /// flow for each takes, fails that stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<i32>,
    /// Tamma engine 20: what Tamma chose where nobody stated a preference,
    /// as the client sent it, whatever its shape: the cell normalises it
    /// (#862) and never refuses over it, so the gateway passes it on as
    /// raw JSON and refuses nothing over it. Only its size is capped
    /// ([`limits::MAX_CLIENT_ASSUMPTIONS_BYTES`]). Left out when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<serde_json::Value>,
    /// Tamma engine 22, `desktop-coding` with disputes: a refusal the client
    /// made itself. Codes, hashes and counts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<crate::RefusalReport>,
    /// Engine 22: the agent disputes the refusal its step answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispute: Option<crate::RefusalDispute>,
    /// Engine 22: what the client measured about the disputed refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Box<crate::RefusalVerification>>,
    /// The issue reported by a completed `file_issue` action. An unusable
    /// value counts as absent. The forwarded fields are `number`, `reused`
    /// and `doc_location`.
    #[serde(
        default,
        deserialize_with = "filed_issue_or_missing",
        skip_serializing_if = "Option::is_none"
    )]
    pub filed_issue: Option<FiledIssue>,
}

/// The issue of a `file_issue` step ([`StepReceipt::filed_issue`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FiledIssue {
    #[schemars(range(min = 1))]
    pub number: i32,
    /// An open issue with the same title was used instead of a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused: Option<bool>,
    pub doc_location: IssueDocLocation,
}

/// Where the client noted the issue in the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueDocLocation {
    DevBugs,
    Wiki,
    CodeComment,
    Changelog,
    PrBody,
    None,
}

fn filed_issue_or_missing<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<FiledIssue>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    // The derived reader also takes a list, and a place written as an object.
    if !v.is_object() || !v["doc_location"].is_string() {
        return Ok(None);
    }
    Ok(FiledIssue::deserialize(v).ok().filter(|f| f.number > 0))
}

impl StepReceipt {
    /// Its engine 22 fields, `coding.measured_seq` among them.
    pub fn refusals(&self) -> crate::StepReceiptRefusals<'_> {
        crate::StepReceiptRefusals {
            refusal: self.refusal.as_ref(),
            dispute: self.dispute.as_ref(),
            verification: self.verification.as_deref(),
            measured_seq: self.coding.as_ref().and_then(|c| c.get("measured_seq")),
        }
    }
}

/// Whether `s` is a well-formed [`StepReceipt::result`]:
/// `^[a-z][a-z0-9_-]{0,31}$`.
pub fn receipt_result_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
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
    /// `ask`, when it brings no question that is new or still open: what
    /// settled the open points. Any other value counts as missing, never as
    /// settled, and is not an error. The server cannot check it.
    #[serde(
        default,
        deserialize_with = "settled_by_or_missing",
        skip_serializing_if = "Option::is_none"
    )]
    pub settled_by: Option<RequirementsSettledBy>,
}

/// What settled the open points of a requirements run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequirementsSettledBy {
    /// Every open point links to a recorded answer of the person that covers
    /// it. A client that doubts any of the links leaves the field out.
    Answers,
    /// The person left at least one of them to Tamma.
    LeftToTamma,
}

fn settled_by_or_missing<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<RequirementsSettledBy>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)?.as_str() {
        Some("answers") => Some(RequirementsSettledBy::Answers),
        Some("left_to_tamma") => Some(RequirementsSettledBy::LeftToTamma),
        _ => None,
    })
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
    /// A random id under which the client keeps what the child wrote; that
    /// text never leaves the computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_id: Option<String>,
}

/// Where a child of a stage that waits for children stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildRunState {
    Running,
    /// Also when a flow the child started waits for a person.
    WaitingForPerson,
    /// Tamma #806: only in a stage with `for_each`, which lists every child
    /// of the round, ended ones too. Such a child is never at a step.
    Ended,
}

/// One child of a stage that waits for children (a `sub_flow` or a
/// fan-out, Tamma #846): unfinished, or with `for_each` any child of the
/// round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChildState {
    pub child_run_id: String,
    pub state: ChildRunState,
    /// Of a `sub_flow` with `for_each` (Tamma #806): the target this child
    /// is for, `target-0` up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// How an ended child ended. Only with `completion_proof`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ChildOutcome>,
    /// In the answer of [`PATH_CONTINUE`] only: the completion proof of a
    /// child that ended, for the parent's fan-in ([`ChildRunSummary`]).
    /// Left out when the brain has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_proof: Option<String>,
}

impl ChildState {
    /// Without an outcome or a proof.
    pub fn new(child_run_id: String, state: ChildRunState, target: Option<String>) -> Self {
        Self {
            child_run_id,
            state,
            target,
            outcome: None,
            completion_proof: None,
        }
    }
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
    /// The run's `run_context`, as the cell holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// With an ending only (Full, Tamma engine 23): the ids of the stages
    /// where a person chose to go on, or to finish, while something found
    /// was still open (a review problem, a known issue, tech debt, an
    /// unchecked criterion), each once and in order. For the client's report.
    /// Left out when there is none. A child run's ending has its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_open_findings: Option<Vec<String>>,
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
    /// Tamma engine 15: the Orchestrator may pick this option
    /// (`answered_by: auto`). Left out when false, and left out means only
    /// the person may pick it; the cell decides. Must be a JSON boolean.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub orchestrator: bool,
    /// Picking this option approves what the wait asks about (Tamma #892).
    /// Left out when false, and left out means it is not an approval,
    /// whatever its id. It says nothing about who may pick it
    /// (`orchestrator`), nor whether the run goes on. Must be a JSON boolean.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approves: bool,
    /// The action of the client's action matrix that picking this option
    /// stands for, such as `git.push`. Left out, or not one the client
    /// knows, means that only the person may pick it. It can differ from the
    /// wait's own `action_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
}

/// Non-terminal human wait directive with question, options and expiry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AwaitHumanDirective {
    pub wait_id: String,
    pub step_seq: u32,
    pub stage_id: String,
    pub kind: HumanWaitKind,
    /// What the wait is for, beside its kind: `approval`,
    /// `technical_stop` or `question`. Left out, or not one the client
    /// knows, means that the person answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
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
    /// The locked hash this answer is for (Tamma #800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binds: Option<HashBinding>,
    /// Tamma #803: the question as a template. The client fills it and shows
    /// it instead of `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_fill: Option<FillTemplate>,
    /// Tamma #803: questions the client shows from its own output. The
    /// answers stay on the computer; only the choice is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions_from: Option<QuestionsFrom>,
    /// Tamma #803: the stages whose output the two fields above need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_stages: Option<Vec<String>>,
    /// Tamma #803: Desktop keeps free-text answers on the computer and sends
    /// only the choice. The cell sets it on a wait with `questions_from`;
    /// left out when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_stays_local: Option<bool>,
    /// Tamma engine 20: what Tamma chose where nobody stated a preference
    /// ([`Assumption`]). Passed on unchanged; left out when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<Vec<Assumption>>,
    /// Tamma engine 22: on `needs_debug`, the failure to start
    /// `desktop-debug` with. Held back, with the whole wait, from a client
    /// without [`crate::CAPABILITY_REFUSAL_DISPUTE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_failure: Option<crate::MeasuredFailure>,
}

/// Whether a wait is an approval at which the person can change something
/// first ([`CAPABILITY_APPROVAL_CHANGES`]). An option of that name at another
/// kind of wait is its flow's own.
pub fn offers_changes<'a>(kind: HumanWaitKind, mut options: impl Iterator<Item = &'a str>) -> bool {
    kind == HumanWaitKind::ActionApproval && options.any(|o| o == CHOICE_REQUEST_CHANGES)
}

impl AwaitHumanDirective {
    /// Whether a client that declares `declared` may be handed this wait:
    /// the capability it lacks, if any. Engine 22: a `refusal_disputed`
    /// wait of `desktop-coding` (a reason code of another flow is that
    /// flow's own), and any with `measured_failure`, need
    /// [`crate::CAPABILITY_REFUSAL_DISPUTE`]. Engine 26: an approval that
    /// offers [`CHOICE_REQUEST_CHANGES`] needs [`CAPABILITY_APPROVAL_CHANGES`].
    pub fn lacks(&self, workflow_id: &str, declared: Option<&[String]>) -> Option<&'static str> {
        let disputed = crate::is_refusal_disputed(workflow_id, self.reason_code.as_deref())
            || self.measured_failure.is_some();
        let changes = offers_changes(self.kind, self.options.iter().map(|o| o.id.as_str()));
        [
            (disputed, crate::CAPABILITY_REFUSAL_DISPUTE),
            (changes, CAPABILITY_APPROVAL_CHANGES),
        ]
        .into_iter()
        .find(|(needs, c)| *needs && !client_declares(declared, c))
        .map(|(_, c)| c)
    }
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

/// One thing Tamma chose where nobody stated a preference (Tamma engine 20,
/// #862). Never one of the person's answers. It travels at the level of the
/// issue, the receipt, the wait or the `complete` body: **never inside a
/// question object** ([`WaitQuestion`] stays `id`, `text`, `options`). The
/// gateway reads it typed only from the cell (a wait, `/active`, a
/// `complete` body), and passes each item on unchanged within
/// [`Assumption::is_bounded`], keys it does not know included as far as
/// [`Assumption::trim_extra`] keeps them. From the client it
/// passes the field on raw ([`IssueContext::assumptions`]). The text is work
/// content: never logged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Assumption {
    /// One plain sentence saying what was chosen. The cell always sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chose: Option<String>,
    /// False, or left out: the choice changes, or may change, behaviour the
    /// project already has. The cell always sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps_existing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The question it stands in for, when one was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    /// The existing behaviour it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
    /// Keys this gateway does not know, passed on unchanged.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Assumption {
    /// Drop keys this gateway does not know, last first in key order (the
    /// keys are sorted), until at most
    /// [`limits::MAX_ASSUMPTION_EXTRA_KEYS`] are left, of at most
    /// [`limits::MAX_ASSUMPTION_EXTRA_BYTES`] together. A newer cell's keys
    /// never make an item invalid.
    pub fn trim_extra(&mut self) {
        let fits = |e: &BTreeMap<String, serde_json::Value>| {
            e.len() <= limits::MAX_ASSUMPTION_EXTRA_KEYS
                && (e.is_empty()
                    || serde_json::to_vec(e)
                        .is_ok_and(|v| v.len() <= limits::MAX_ASSUMPTION_EXTRA_BYTES))
        };
        while !fits(&self.extra) {
            self.extra.pop_last();
        }
    }

    /// Within the cell's caps: `about` at most
    /// [`limits::MAX_ASSUMPTION_ABOUT_CHARS`] and every other text at most
    /// [`limits::MAX_ASSUMPTION_TEXT_CHARS`]. Keys it does not know never
    /// count against it ([`Assumption::trim_extra`] bounds them).
    pub fn is_bounded(&self) -> bool {
        let fits =
            |t: &Option<String>, max: usize| t.as_ref().map_or(true, |t| t.chars().count() <= max);
        let text = limits::MAX_ASSUMPTION_TEXT_CHARS;
        fits(&self.about, limits::MAX_ASSUMPTION_ABOUT_CHARS)
            && [
                &self.description,
                &self.chose,
                &self.why,
                &self.ask_id,
                &self.changes,
            ]
            .into_iter()
            .all(|t| fits(t, text))
    }
}

/// A cell's list with each item's unknown keys trimmed
/// ([`Assumption::trim_extra`]).
pub fn trim_assumption_extras(list: Option<Vec<Assumption>>) -> Option<Vec<Assumption>> {
    list.map(|mut l| {
        l.iter_mut().for_each(Assumption::trim_extra);
        l
    })
}

/// Whether an `assumptions` list is within bounds: at most
/// [`limits::MAX_ASSUMPTIONS`] items, each [`Assumption::is_bounded`].
/// `None` always is.
pub fn assumptions_bounded(list: Option<&[Assumption]>) -> bool {
    list.map_or(true, |l| {
        l.len() <= limits::MAX_ASSUMPTIONS && l.iter().all(Assumption::is_bounded)
    })
}

/// Who answered a paused decision/approval request. The gateway passes it
/// on exactly as the client sent it. Elsa engine 5 refuses an answer to an
/// ask or a named choice unless it is `user`; other waits accept both.
/// Engine 15: a cell may accept `auto` for an option flagged
/// `orchestrator: true`; the cell decides.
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
    /// Tamma #803: instead of `choice`, on a wait with `question_fill` or
    /// `questions_from`, why the client could not show it: nobody was asked.
    /// Never with `answer` or `resume_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<FillReasonCode>,
    /// Optional guidance or answer (up to `MAX_ANSWER_CHARS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// `"auto"` (Desktop answered within the user's automation level) or
    /// `"user"` (a person answered). Passed to the cell as sent, never filled
    /// in. An ask or a named choice needs `"user"`: the cell refuses others,
    /// with `400 approval_requires_user`. Engine 15: the cell may take
    /// `"auto"` for an option the wait flags `orchestrator: true`; the cell
    /// decides, and the gateway forwards every value unchanged. Lite (whose
    /// waits never flag `orchestrator`) judges an answer by what it does and
    /// refuses `"auto"` for one that ends the run (`abort`), approves or
    /// declines an action (any answer to an action approval), falls back
    /// (`use_fallback`), signs off a missing review (`approve` on
    /// `review_approval_unknown`), or resets or goes past a spent limit
    /// (`retry` on `retries_exhausted` or `loop_budget_exhausted`, `repair`
    /// on `done_checks_failed`, `reverify` on `change_unverified`), or
    /// whose route, once the run has used its `max_loops`, goes back to the
    /// same or an earlier stage, or tries the stage again once its
    /// `max_retries` are spent, or ends the run (`halt`, or an escalation
    /// that ends it), or completes it from a wait that stands for open
    /// findings (`review_approval_unknown`, `done_checks_failed`,
    /// `change_unverified`), with the same `400 approval_requires_user`;
    /// `"auto"` may pick every other option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<AnsweredBy>,
    /// Resume a client-suspended or interrupted run (with no `wait_id`) within
    /// the bounded suspension window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_state: Option<ResumeState>,
    /// Only with `resume_state`, at a step of a run on the cells: `true`
    /// when the step waits for a person in a card on the computer, `false`
    /// when it no longer does. While it waits, the cell never closes or
    /// deletes the run for being quiet. The receipt of the step ends it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_waits_for_person: Option<bool>,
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
    /// The flow (playbook) the run executes: its workflow id. Pack-engine
    /// runs set it on every event; absent on events recorded before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    /// The flow version the run is pinned to (`major.minor.patch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_version: Option<String>,
    /// The pack version the run is pinned to (`pack_id@version`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_version: Option<String>,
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
    /// Tamma engine 20 (#869): the cell could not read the run's earlier
    /// events, so `events` is not its whole history. Until the cell replaces
    /// the unreadable list, `events` is empty; once it has, the new list
    /// starts with a `run.history_incomplete` event. Sent with an empty list
    /// too. Left out when false: absent means the history is complete.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_incomplete: bool,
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
    /// As on the wait itself ([`AwaitHumanDirective::purpose`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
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
    /// The locked hash this answer is for (Tamma #800).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binds: Option<HashBinding>,
    /// Tamma #803: the question as a template. The client fills it and shows
    /// it instead of `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_fill: Option<FillTemplate>,
    /// Tamma #803: questions the client shows from its own output. The
    /// answers stay on the computer; only the choice is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions_from: Option<QuestionsFrom>,
    /// Tamma #803: the stages whose output the two fields above need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_stages: Option<Vec<String>>,
    /// Tamma #803: Desktop keeps free-text answers on the computer and sends
    /// only the choice. The cell sets it on a wait with `questions_from`;
    /// left out when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_stays_local: Option<bool>,
    /// Tamma engine 20: what Tamma chose where nobody stated a preference
    /// ([`Assumption`]). Passed on unchanged; left out when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<Vec<Assumption>>,
    /// Tamma engine 22: as [`AwaitHumanDirective::measured_failure`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_failure: Option<crate::MeasuredFailure>,
}

/// Why a cell could not read what a listed run waits for (Tamma #888).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnreadableReason {
    /// What is stored does not match the cell's types: a newer cell wrote
    /// it before a rollback, or it is damaged.
    NotDecodable,
    /// Reading it failed in another way.
    NotReadable,
}

impl UnreadableReason {
    /// As it is on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            UnreadableReason::NotDecodable => "not_decodable",
            UnreadableReason::NotReadable => "not_readable",
        }
    }
}

/// A value this version does not know, in any shape, is left out: it must
/// never lose the run it stands on.
fn known_or_none<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).ok())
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
    /// Since when the step waits for a person in a card on the computer,
    /// while the client says so ([`RespondRequest::step_waits_for_person`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_waits_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<ActiveWait>,
    /// Tamma #888: the cell cannot read the step or wait this run is at, so
    /// a `human` run has no `wait` here. Only ever `true`; left out for a
    /// run the cell can read.
    #[serde(
        default,
        deserialize_with = "known_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub decision_unreadable: Option<bool>,
    /// Why, only with `decision_unreadable`; left out when this gateway
    /// does not know the cell's reason.
    #[serde(
        default,
        deserialize_with = "known_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub decision_unreadable_reason: Option<UnreadableReason>,
    /// Unfinished child runs (`waiting_for: children`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ActiveRun>,
    /// While a stage waits for children (a `sub_flow` or a fan-out, Tamma
    /// #846): where each child stands, until it ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_states: Option<Vec<ChildState>>,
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
    /// A run that fits the request is not in the list, so one that is
    /// missing may still be open.
    pub more: bool,
}

/// End a root or child run the caller owns. Answers its terminal decision:
/// `halt` with code `cancelled`, or how the run had already ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelRunRequest {
    pub run_token: String,
}

/// `POST /v1/workflows/open`: everything the seat still has open, on
/// whatever computer it was started.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenRunsRequest {
    /// The last run of the page before; absent for the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<OpenRunsAfter>,
}

/// Where a page of open runs starts: behind the run with these two values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenRunsAfter {
    pub waiting_since_ms: u64,
    pub run_id: String,
}

/// An unfinished root run, for a person who looks for what still waits. No
/// question, step or token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenRun {
    pub run_id: String,
    pub workflow_id: String,
    pub workflow_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    /// Empty when the cell cannot read what the run is at.
    pub stage_id: String,
    pub stage_label: String,
    /// What the root run is at.
    pub waiting_for: WaitingFor,
    /// A person is asked, by the run or by a run below it, or a step waits
    /// for one in a card on the computer. That one has no `wait_kind`.
    pub waits_for_person: bool,
    /// Of the oldest open question, like the two after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_kind: Option<HumanWaitKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<String>,
    /// When the oldest open question was asked; without one, when the run
    /// last moved.
    pub waiting_since_ms: u64,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenRunsResponse {
    pub protocol_version: String,
    /// The longest waiting first, at most [`limits::MAX_OPEN_RUNS`].
    pub runs: Vec<OpenRun>,
    /// There are more behind the last one: ask again with `after`.
    pub more: bool,
    /// A run was reported that this gateway cannot show: the list is not
    /// everything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}

/// `POST /v1/workflows/open/cancel`: end a root run of the seat, with the
/// runs below it, by the `run_id` of [`OpenRun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelOpenRunRequest {
    pub run_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CancelOpenRunOutcome {
    /// Cancelled, by this call or an earlier cancel.
    Cancelled,
    /// The run had ended another way.
    AlreadyEnded,
}

/// How a run ended that a cancel found over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunEnding {
    Complete,
    /// Verified, and nothing was delivered.
    NotDelivered,
    Escalate,
    Halt,
}

/// Says that the run is over and what it leaves. Its proof goes to who has
/// its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelOpenRunResponse {
    pub protocol_version: String,
    pub run_id: String,
    pub outcome: CancelOpenRunOutcome,
    /// With `already_ended`: how, when the cell can tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<RunEnding>,
    /// The `reason_code` or the halt's `code` of that ending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_code: Option<String>,
    /// The actions the run had reported as done: they stay done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub done_actions: Vec<String>,
    /// As [`HaltReason::open_actions`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_actions: Vec<String>,
}

/// `POST /v1/workflows/continue`: the seat goes on with a run, root or
/// child, after its computer lost the last answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinueRunRequest {
    pub run_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContinueRunOutcome {
    /// [`ContinueRunResponse::next`] is where the run stands.
    Continued,
    /// The run is over. No token.
    AlreadyEnded,
}

/// Where a run stands. The run did not move: what `next` asks for may have
/// been done before the answer was lost, so the client checks that before it
/// does a step again that changes something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinueRunResponse {
    pub protocol_version: String,
    pub run_id: String,
    pub outcome: ContinueRunOutcome,
    /// With `continued`: the run's current step, question or child runs, and
    /// the only token (and child tokens) that still count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Box<NextStepResponse>>,
    /// With `already_ended`: as in [`CancelOpenRunResponse`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<RunEnding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_code: Option<String>,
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
    /// Of a stage that waits for children (a `sub_flow` or a fan-out,
    /// Tamma #846): every unfinished child, and with `for_each` the ended
    /// ones of the round too. `children` then holds only those at a step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_states: Option<Vec<ChildState>>,
    /// Tamma #806: one child per target, `mode` and `on_error` as the
    /// stage says. The fan-in receipt has `items`, one for each child of
    /// this answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<ForEach>,
    /// With `for_each`: caps on the output that stays on the computer
    /// (`local` only). Only the client checks them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Box<StepOutput>>,
    /// A later stage starts a flow for each target this child lists: the
    /// child's receipt says how many in [`StepReceipt::targets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_targets: Option<bool>,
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
    /// Of a `sub_flow`: the child's inputs, fixed text from the parent's
    /// flow file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<BTreeMap<String, String>>,
    /// Of a `sub_flow`: earlier stages of the parent whose outputs the
    /// client hands to the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_stages: Option<Vec<String>>,
    /// Of a `sub_flow` with `for_each` (Tamma #806): the target this child
    /// is for, `target-0` up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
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
    /// With `not_delivered` only, when there is more to say (Tamma #803):
    /// `undo_failed`. Left out otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<NotDeliveredReason>,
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
    /// Tamma #805: a flow the client may offer the person next, on the
    /// version the run pinned. Only on a run that completed; nothing starts
    /// it by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_flow: Option<NextFlow>,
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
    /// Tamma engine 20: what Tamma chose where nobody stated a preference
    /// ([`Assumption`]). Passed on unchanged; left out when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<Vec<Assumption>>,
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
    /// Why, when the code does not say it.
    #[serde(
        default,
        deserialize_with = "known_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason_code: Option<HaltReasonCode>,
    /// The cell ended the run while a step with these actions was handed
    /// out, in it or below it, and no receipt had come: they may have been
    /// done all the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_actions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HaltReasonCode {
    /// With `run_expired`: the computer sent no news of the run for too long
    /// (24 hours), so the cell closed it.
    NoNews,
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
    /// The run is pinned to a workflow version this gateway is too old to
    /// run. The run is unchanged and resumes after an upgrade. HTTP 503.
    #[serde(rename = "WORKFLOW.NEEDS_GATEWAY")]
    WorkflowNeedsGateway,
    /// The flow is held back (being rewritten): new runs may not start on
    /// it, and no other flow is chosen. Runs already going carry on. HTTP 409.
    #[serde(rename = "WORKFLOW.NOT_AVAILABLE")]
    WorkflowNotAvailable,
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
    /// The Elsa cell sent an exact call `type` this gateway does not read;
    /// the message names the type. HTTP 502.
    #[serde(rename = "CELL.UNKNOWN_CALL_TYPE")]
    CellUnknownCallType,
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
    use std::collections::BTreeMap;

    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    use super::{
        AnsweredBy, Assumption, AutonomyLevel, BudgetHint, CellPool, ChildOutcome, ChildState,
        DocumentSummary, EscalationDirective, EvaluateKind, ExactCall, HaltReason, HumanWaitKind,
        IssueContext, ModelTier, OpenRunsAfter, ProviderOffer, ResumeState, Role, RunContext,
        SeatTier, StepReceipt, WaitOption, WaitQuestion,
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
    /// Every unfinished root run of the caller ([`InternalCellOpenRunsRequest`]
    /// → [`InternalOpenRunsResponse`]). Older cells answer `404`.
    pub const PATH_OPEN: &str = "/internal/brain/v1/workflows/open";
    /// Where a run stands ([`InternalCellContinueRequest`] →
    /// [`InternalCellDirectiveResponse`]). Older cells answer `404`.
    pub const PATH_CONTINUE: &str = "/internal/brain/v1/workflows/continue";
    pub const PATH_CANCEL: &str = "/internal/brain/v1/workflows/cancel";
    pub const PATH_ERASE_SEAT: &str = "/internal/brain/v1/seats/erase";
    /// The workflows a start from this caller could pin
    /// ([`InternalCellCatalogRequest`] → [`InternalCellCatalogResponse`]). A
    /// cell without the route (`404`) has none to list.
    pub const PATH_WORKFLOW_CATALOG: &str = "/internal/brain/v1/workflows/catalog";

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
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellStartRequest {
        /// Gateway run id (opaque to the cell; for correlation only).
        pub run_id: String,
        pub caller: InternalCaller,
        pub workflow_id: String,
        pub issue: IssueContext,
        /// Negotiated wire protocol version (`"v1"` or `"v2"`, omitted = `"v1"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub protocol_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
        /// The client's `capabilities`, as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        /// The start's `inputs` (Tamma #800), as the client sent them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub inputs: Option<BTreeMap<String, String>>,
        /// Tamma engine 22: the start's `measured_failure`, as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub measured_failure: Option<crate::MeasuredFailure>,
    }

    /// What a start from this caller could pin: the start's caller, protocol
    /// and capabilities, without a workflow.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellCatalogRequest {
        pub caller: InternalCaller,
        /// Negotiated wire protocol version, as on a start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub protocol_version: Option<String>,
        /// The client's `capabilities`, as a start would send them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
    }

    /// The cell's catalog. The gateway checks its bounds, sorts it by `id`
    /// and adds `tier` and the neutral `unavailable_reason`. Out of bounds as
    /// a whole (too many entries, `pack_version`, an id twice) it is refused;
    /// an entry out of bounds is left out and the rest listed.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellCatalogResponse {
        /// The pack version (`pack_id@version`) a new run pins. Required;
        /// missing or null, the answer is refused whole.
        pub pack_version: String,
        /// At most [`super::MAX_CATALOG_WORKFLOWS`].
        #[schemars(length(max = 512))]
        pub workflows: Vec<InternalCatalogWorkflow>,
        /// The cell starts a run without a title, summary or original
        /// request. Left out when `false`, as by an older cell.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub start_without_text: bool,
    }

    /// One workflow in an [`InternalCellCatalogResponse`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCatalogWorkflow {
        pub id: String,
        pub title: String,
        /// Required; missing or null, the entry is left out.
        pub workflow_version: String,
        pub delivers_changes: bool,
        /// Each once, in stage order.
        pub roles: Vec<Role>,
        /// Decided by the same code as a start.
        pub available: bool,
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
        /// Tamma engine 22: the known capabilities the client declared on
        /// this request ([`super::known_capabilities`] of its header), an
        /// empty list when it declared none. The cell ends disputes for the
        /// rest of the run without `refusal_dispute`. Never the run's sealed
        /// set. Left out, the cell keeps what the start declared: only where
        /// the cell would move another run than this one, or on a request
        /// of the gateway's own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        /// Tamma engine 26: whether the client declared
        /// [`super::CAPABILITY_APPROVAL_CHANGES`] on this request, for every
        /// run (`capabilities` is left out for most children). A run that has
        /// it answers `false` with `422 client_update_required` and takes
        /// nothing; left out, nobody asked and it goes on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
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
        /// Structured output schema identifier (e.g. `"review_vote"`, `"review_findings"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output_schema: Option<String>,
        /// Explicit review-vote operation flag (Story D15-2).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub review_vote: Option<bool>,
        /// Brain-supplied tracker labels on `labels.write` stages (Story D15-2b).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub labels: Option<Vec<String>>,
        /// Earlier stages whose output the client adds to this step, as on
        /// [`crate::StepDirective::reads_stages`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reads_stages: Option<Vec<String>>,
        /// Passed to the client unchanged.
        #[serde(flatten)]
        pub extras: super::StepExtras,
    }

    impl InternalStep {
        /// Every key the gateway reads on a step. The gateway logs any other
        /// key a cell sends; the contract fixture test keeps this list equal
        /// to the fields above.
        pub const KEYS: [&'static str; 31] = [
            "stage_id",
            "role",
            "recommended_tier",
            "brief",
            "acceptance_checks",
            "exact_calls",
            "max_retries",
            "output_schema",
            "review_vote",
            "labels",
            "reads_stages",
            "step_kind",
            "narration",
            "timeout_ms",
            "poll_interval_ms",
            "retry_policy",
            "approval_policy",
            "for_each",
            "output",
            "hash",
            "brief_fill",
            "after_calls",
            "seats",
            "pass",
            "count_targets",
            "prompt",
            "read_only",
            "refusal",
            "rework",
            "accepts_action_outcomes",
            "accepts_checks_absent",
        ];
    }

    /// A child instance started by the cell for a fan-out.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalChildSpawn {
        pub elsa_instance_id: String,
        pub bookmark_token: String,
        pub workflow_id: String,
        pub role: Role,
        pub step: InternalStep,
        /// Of a `sub_flow`: the child's inputs, fixed text from the parent's
        /// flow file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub inputs: Option<BTreeMap<String, String>>,
        /// Of a `sub_flow`: earlier stages of the parent whose outputs the
        /// client hands to the child.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reads_stages: Option<Vec<String>>,
        /// Of a `sub_flow` with `for_each`: the target this child is for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub target: Option<String>,
    }

    fn is_false(b: &bool) -> bool {
        !*b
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
        /// The respond's `reason_code` (Tamma #803), instead of `choice`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason_code: Option<super::FillReasonCode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answered_by: Option<AnsweredBy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resume_state: Option<ResumeState>,
        /// As in the client's respond. A cell before it ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub step_waits_for_person: Option<bool>,
        /// True when the gateway determined the client's bounded suspension
        /// window expired; instructs the cell to terminate the parked instance
        /// cleanly (`wait_expired` / `run_expired`) and record `run.finished`.
        #[serde(default, skip_serializing_if = "is_false")]
        pub expired: bool,
        /// Tamma engine 22: as [`InternalCellNextStepRequest::capabilities`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub capabilities: Option<Vec<String>>,
        /// As [`InternalCellNextStepRequest::approval_changes`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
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
        /// What the wait is for, beside its kind: `approval`,
        /// `technical_stop` or `question`. Left out, or not one the client
        /// knows, means that the person answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub purpose: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expires_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub questions: Option<Vec<WaitQuestion>>,
        /// The locked hash this approval is for (Tamma #800).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub binds: Option<super::HashBinding>,
        /// Tamma #803: the question as a template. The client fills it and shows
        /// it instead of `question`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub question_fill: Option<super::FillTemplate>,
        /// Tamma #803: questions the client shows from its own output. The
        /// answers stay on the computer; only the choice is sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub questions_from: Option<super::QuestionsFrom>,
        /// Tamma #803: the stages whose output the two fields above need.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reads_stages: Option<Vec<String>>,
        /// Tamma #803: Desktop keeps free-text answers on the computer and sends
        /// only the choice. The cell sets it on a wait with `questions_from`;
        /// left out when not set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub answer_stays_local: Option<bool>,
        /// Tamma engine 20: what Tamma chose where nobody stated a preference
        /// ([`Assumption`]). Passed on unchanged; left out when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub assumptions: Option<Vec<Assumption>>,
        /// Tamma engine 22: on `needs_debug`, the failure to start
        /// `desktop-debug` with. Passed on unchanged within its shape.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub measured_failure: Option<crate::MeasuredFailure>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(remote = "Self")]
    #[serde(tag = "kind", content = "body", rename_all = "snake_case")]
    pub enum InternalCellDecision {
        Execute(InternalStep),
        /// `desktop-requirements` sends a body; every other workflow sends none.
        Complete(#[serde(default)] Option<InternalCompleteBody>),
        /// Verified change finished without delivery (all delivery actions
        /// denied, or one refused in a child flow, Tamma #803). The body
        /// only when the undo after a refusal failed; none otherwise.
        NotDelivered(#[serde(default)] Option<NotDeliveredBody>),
        Escalate(EscalationDirective),
        Halt(HaltReason),
        SpawnSubWorkflows {
            /// Parent stage awaiting fan-in.
            stage_id: String,
            await_all: bool,
            children: Vec<InternalChildSpawn>,
            /// Of a stage that waits for children (a `sub_flow` or a
            /// fan-out, Tamma #846): every unfinished child, by its
            /// `elsa_instance_id`, and with `for_each` the ended ones of the
            /// round too. `children` then holds only those at a step.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            child_states: Option<Vec<ChildState>>,
            /// Tamma #806: one child per target.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            for_each: Option<super::ForEach>,
            /// With `for_each`: caps on the output that stays on the
            /// computer (`local` only).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            output: Option<Box<super::StepOutput>>,
            /// A later stage starts a flow for each target a child lists.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            count_targets: Option<bool>,
        },
        AwaitHuman(InternalAwaitHuman),
    }

    /// `{"kind":"not_delivered"}` and `{"kind":"complete"}` with no body
    /// are sent as the cell sends them: without a `body` key.
    impl Serialize for InternalCellDecision {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let bare = match self {
                Self::NotDelivered(None) => Some("not_delivered"),
                Self::Complete(None) => Some("complete"),
                _ => None,
            };
            match bare {
                Some(kind) => {
                    let mut m = s.serialize_map(Some(1))?;
                    m.serialize_entry("kind", kind)?;
                    m.end()
                }
                None => InternalCellDecision::serialize(self, s),
            }
        }
    }

    impl<'de> Deserialize<'de> for InternalCellDecision {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            InternalCellDecision::deserialize(d)
        }
    }

    /// The body of a `not_delivered` decision (Tamma #803).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct NotDeliveredBody {
        pub reason_code: super::NotDeliveredReason,
    }

    /// Response to `start` and `next-step`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellDirectiveResponse {
        /// Elsa workflow instance id (sealed into the run token; never shown
        /// to clients).
        pub elsa_instance_id: String,
        /// Opaque Elsa bookmark to resume from (sealed; never shown).
        pub bookmark_token: String,
        /// Workflow definition version the instance runs (pinned).
        pub workflow_version: String,
        /// Deployment/package version of the cell's workflow set.
        pub pack_version: String,
        pub decision: InternalCellDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
        /// On a start: whether the pinned workflow version has a stage that
        /// delivers the change. Passed to the client's
        /// [`super::StartRunResponse::delivers_changes`]; left out, unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub delivers_changes: Option<bool>,
        /// Tamma engine 26: on a start only, `true` when the cell enabled
        /// `approval_changes` on this run. Left out when the run did not opt
        /// in (older cell, non-opting flow, or client without the capability).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
        /// Tamma engine 21 (#856): with an ending only, and only ever
        /// `true`: the cell ended the run (a cancel of it or its parent, a
        /// wait or step that ran out of time, the cell's deadline), so no
        /// receipt or answer with that ending is on its way. Left out, a
        /// receipt or an answer ended it, or the cell does not know.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ended_by_cell: Option<bool>,
        /// Tamma engine 23 (#889): with an ending only: the ids of the
        /// stages where a person chose to go on, or to finish, while
        /// something found was still open, each once and in order; left out
        /// when there is none. Any JSON reads here, so that a malformed list
        /// never loses the ending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<Vec<String>>")]
        pub accepted_open_findings: Option<serde_json::Value>,
        /// On a cancel by `run_id` alone: the actions that the receipts of
        /// the run and of those below it reported as done.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub done_actions: Vec<String>,
    }

    /// Body of a `complete` decision (`desktop-requirements`).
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
        /// Tamma #805: the flow the client may offer next (only the root
        /// run of a catalog flow that completed has one).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub next_flow: Option<super::NextFlow>,
        /// Tamma engine 20: what Tamma chose where nobody stated a preference
        /// ([`Assumption`]). Passed on unchanged; left out when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub assumptions: Option<Vec<Assumption>>,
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
        /// As [`InternalCellNextStepRequest::approval_changes`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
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
        /// Since when the step waits for a person on the computer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub step_waits_since_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub decision: Option<InternalCellDecision>,
        /// Tamma #888: `true` when the cell cannot read what it stored for
        /// the run's step or wait; `decision` is then left out.
        #[serde(
            default,
            deserialize_with = "super::known_or_none",
            skip_serializing_if = "Option::is_none"
        )]
        pub decision_unreadable: Option<bool>,
        /// Why; a reason this gateway does not know is read as left out.
        #[serde(
            default,
            deserialize_with = "super::known_or_none",
            skip_serializing_if = "Option::is_none"
        )]
        pub decision_unreadable_reason: Option<super::UnreadableReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub child_instance_ids: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub children: Option<Vec<InternalActiveRun>>,
        /// While a stage waits for children (a `sub_flow` or a fan-out,
        /// Tamma #846): where each child stands, by its `elsa_instance_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub child_states: Option<Vec<ChildState>>,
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
        /// Left out by a cell from before it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub more: Option<bool>,
    }

    /// The owning seat ends a root or child run (a parent's unfinished
    /// children too). Answers a terminal directive: `halt` (`cancelled`), or
    /// the run's earlier outcome when it had already ended.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellCancelRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        /// From the run's token. Without it the seat cancels one of its root
        /// runs by `run_id`; a cell without [`PATH_OPEN`] refuses that.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub elsa_instance_id: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellContinueRequest {
        pub run_id: String,
        pub caller: InternalCaller,
        pub elsa_instance_id: String,
        /// As [`InternalCellNextStepRequest::approval_changes`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalCellOpenRunsRequest {
        pub caller: InternalCaller,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub after: Option<OpenRunsAfter>,
        /// As [`InternalCellNextStepRequest::approval_changes`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub approval_changes: Option<bool>,
    }

    /// One open run as the cell reports it.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalOpenRun {
        pub run_id: String,
        pub workflow_id: String,
        pub workflow_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub flow_id: Option<String>,
        pub stage_id: String,
        pub stage_label: String,
        /// `human`, `step` or `children`.
        pub waiting_for: String,
        pub waits_for_person: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub wait_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub action_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub wait_id: Option<String>,
        pub waiting_since_ms: u64,
        pub started_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub run_context: Option<RunContext>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InternalOpenRunsResponse {
        #[serde(default)]
        pub protocol_version: String,
        pub runs: Vec<InternalOpenRun>,
        pub more: bool,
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
    /// Set with `WORKFLOW.NEEDS_GATEWAY`: the gateway needed, `>=X.Y.Z`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_gateway: Option<String>,
    /// Set with a `step_needs_client_update:` refusal: the capability this
    /// request lacks. Left out when no capability names the step (a
    /// `local_flow.run` with a `flow` no rule names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_capability: Option<String>,
    /// Set with a `503 CELL.UNAVAILABLE` for a flow that this flow runs
    /// (the cell's `subflow_unavailable`, Tamma engine 21): why the cell
    /// cannot run it (`store_unreachable`, `cell_error`, ...). Left out when
    /// the cell gave no reason this gateway knows. For diagnosis only: the
    /// client retries whatever it says. Also set with `409 conflict:
    /// run_unreadable` (Tamma #888): why the cell cannot read the run, an
    /// [`UnreadableReason`]; left out in the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
