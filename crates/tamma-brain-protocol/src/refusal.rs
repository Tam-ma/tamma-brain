//! Tamma engine 22 (#875, #877, #878): a refusal of `desktop-coding` that
//! is checked and can be disputed, for a client that declares
//! [`CAPABILITY_REFUSAL_DISPUTE`] at start, and the two flows a disputed
//! refusal can start, for one that also declares
//! [`CAPABILITY_REFUSAL_FLOWS`].
//!
//! Every value is an id, a closed code, a hash or a count: the claim, the
//! reason and the references stay on the client's computer. The gateway
//! passes each on unchanged and checks only its shape (ids, hashes, the
//! form of a code, counts and list sizes): which codes exist, and what they
//! mean, is the cell's (it answers `400 invalid_receipt`). What the cell
//! sends of them is held back from a client that did not declare the
//! capability on the request; what a client sends is passed on, since the
//! cell itself reads the request's capabilities.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Client capability: the client checks a disputed refusal itself
/// (`dispute`, `verification`, the call `verify_refusal`) and can answer
/// the `desktop-coding` question [`WAIT_REFUSAL_DISPUTED`], also of a child
/// run. The cell reads it at start and on every next-step and respond: when
/// it is missing there, disputes are off for the rest of the run. So the
/// gateway forwards what each request declares, never adds it, and never
/// keeps it in the run token.
pub const CAPABILITY_REFUSAL_DISPUTE: &str = "refusal_dispute";

/// Client capability: the client runs the flows a disputed refusal starts
/// ([`REFUSAL_FLOWS`]) and adds their texts from its own store. Only with
/// [`CAPABILITY_REFUSAL_DISPUTE`]; read by the cell and forwarded by the
/// gateway in the same way.
pub const CAPABILITY_REFUSAL_FLOWS: &str = "refusal_flows";

/// The stage a `desktop-coding` run waits at while a flow of a disputed
/// refusal runs: `spawn_sub_workflows` with that one child.
pub const STAGE_REFUSAL_FLOW: &str = "refusal_flow";

/// The flow that asks about the requirement (`question_code`).
pub const FLOW_REQUIREMENT_QUESTION: &str = "requirement-question";
/// The flow that looks for a missing tool (`needed_for`, `missing_code`).
pub const FLOW_TOOL_AVAILABILITY: &str = "tool-availability";
/// The flows a disputed refusal can start.
pub const REFUSAL_FLOWS: [&str; 2] = [FLOW_REQUIREMENT_QUESTION, FLOW_TOOL_AVAILABILITY];

/// Whether `inputs` are the closed ones the cell starts `workflow_id`, one
/// of [`REFUSAL_FLOWS`], with: each a code or an id, never a text, and no
/// other input. The client adds the question, the tool and the reason from
/// its own store.
pub fn refusal_flow_inputs_ok(
    workflow_id: &str,
    inputs: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    let Some(inputs) = inputs else { return false };
    let codes: &[&str] = match workflow_id {
        FLOW_REQUIREMENT_QUESTION => &["question_code"],
        FLOW_TOOL_AVAILABILITY => &["needed_for", "missing_code"],
        _ => return false,
    };
    codes.iter().all(|k| inputs.contains_key(*k))
        && inputs.iter().all(|(k, v)| match k.as_str() {
            "question_code" => {
                codes.contains(&k.as_str())
                    && matches!(v.as_str(), "requirement_unclear" | "requirement_conflict")
            }
            "missing_code" => {
                codes.contains(&k.as_str())
                    && matches!(v.as_str(), "exit_127" | "unavailable_check")
            }
            "needed_for" => {
                // The stages whose result `desktop-coding` can refuse.
                codes.contains(&k.as_str())
                    && matches!(v.as_str(), "red" | "green" | "refactor" | "verify")
            }
            "from_run_id" => run_id_ok(v),
            _ => false,
        })
}

/// The capability a client that declares `declared` lacks to be handed the
/// `spawn_sub_workflows` of `workflow_id` at `stage_id`: a disputed
/// refusal's flow needs [`CAPABILITY_REFUSAL_FLOWS`]. A stage of that name
/// in any other flow is that flow's own.
pub fn refusal_flow_lacks(
    workflow_id: &str,
    stage_id: &str,
    declared: Option<&[String]>,
) -> Option<&'static str> {
    if workflow_id != crate::triage::DESKTOP_CODING_WORKFLOW_ID || stage_id != STAGE_REFUSAL_FLOW {
        return None;
    }
    [CAPABILITY_REFUSAL_DISPUTE, CAPABILITY_REFUSAL_FLOWS]
        .into_iter()
        .find(|c| !crate::client_declares(declared, c))
}

/// An id as a run has one: letters, digits, `-` and `_`.
fn run_id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The wait about a disputed refusal: its options are marked, and the
/// marks always hold (an `answered_by: auto` answer to an option without
/// `orchestrator`, or one that does not say who answered, is the cell's
/// `400 approval_requires_user`, whether the client declares
/// `marked_answers` or not). The cell never marks `abort` or
/// `refusal_wrong`. The gateway keeps no rule of its own: a run that can
/// raise this wait needs engine 22, so no older cell ever answers for it.
pub const WAIT_REFUSAL_DISPUTED: &str = "refusal_disputed";

/// Whether a wait of `workflow_id` raised for `reason_code` is the one
/// about a disputed refusal.
pub fn is_refusal_disputed(workflow_id: &str, reason_code: Option<&str>) -> bool {
    workflow_id == crate::triage::DESKTOP_CODING_WORKFLOW_ID
        && reason_code == Some(WAIT_REFUSAL_DISPUTED)
}

/// The stage a disputed refusal is checked at, with the one call
/// [`crate::ExactCall::VerifyRefusal`] and no model turn.
pub const STAGE_VERIFY_REFUSAL: &str = "verify_refusal";

/// Cell `400` codes of engine 22. The client sees them unchanged.
pub const ENGINE_22_CELL_ERRORS: [&str; 4] = [
    CELL_ERROR_OUTCOME_NOT_ALLOWED,
    CELL_ERROR_UNEXPECTED_DISPUTE,
    CELL_ERROR_NO_MEASURED_FAILURE,
    CELL_ERROR_UNEXPECTED_MEASURED_FAILURE,
];
/// An answer to [`WAIT_REFUSAL_DISPUTED`] that the wait does not offer.
pub const CELL_ERROR_OUTCOME_NOT_ALLOWED: &str = "outcome_not_allowed";
/// `refusal`, `dispute` or `verification` on another workflow.
pub const CELL_ERROR_UNEXPECTED_DISPUTE: &str = "unexpected_dispute";
/// `measured_failure` in which nothing failed, or malformed.
pub const CELL_ERROR_NO_MEASURED_FAILURE: &str = "no_measured_failure";
/// `measured_failure` on a start of another workflow than `desktop-debug`.
pub const CELL_ERROR_UNEXPECTED_MEASURED_FAILURE: &str = "unexpected_measured_failure";
/// The cell's code for a receipt field in a shape it does not take, which
/// the gateway also gives one out of [`StepReceiptRefusals::is_valid`].
pub const ERROR_INVALID_RECEIPT: &str = "invalid_receipt";

/// Most of a list (facts, outcomes, checks) and the highest count the cell
/// takes (`DesktopCodingPolicy.MaxChecks`, `MaxCount`).
pub const MAX_REFUSAL_LIST: usize = 16;
pub const MAX_REFUSAL_COUNT: i64 = 10_000;
/// Most outcomes a verification allows.
pub const MAX_ALLOWED_OUTCOMES: usize = 8;

/// `^rf-[0-9a-f]{16}$`: an id the cell makes.
pub fn refusal_id_ok(s: &str) -> bool {
    id_ok(s, "rf-")
}

/// `^dp-[0-9a-f]{16}$`: an id the client makes.
pub fn dispute_id_ok(s: &str) -> bool {
    id_ok(s, "dp-")
}

fn id_ok(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// 64 hex digits.
pub fn sha256_ok(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The form of a code, a stage or a check id: `^[a-z][a-z_]{0,31}$`.
pub fn refusal_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || *c == b'_')
}

fn count_ok(n: i64) -> bool {
    (0..=MAX_REFUSAL_COUNT).contains(&n)
}

fn checks_ok(ids: &[String]) -> bool {
    ids.len() <= MAX_REFUSAL_LIST && ids.iter().all(|c| refusal_name_ok(c) && c != "lint")
}

fn sha_or_none(s: &Option<String>) -> bool {
    s.as_deref().map_or(true, sha256_ok)
}

/// The refusal a step answers (`refusal` on the step).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepRefusal {
    pub refusal_id: String,
    pub code: String,
    pub stage: String,
    /// The cell's own count of the receipts so far.
    pub step_seq: u32,
    pub subject_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_seq: Option<u32>,
    pub dispute_allowed: bool,
    /// On the `red_review` step a dispute led to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispute_id: Option<String>,
}

impl StepRefusal {
    pub fn is_valid(&self) -> bool {
        refusal_id_ok(&self.refusal_id)
            && refusal_name_ok(&self.code)
            && refusal_name_ok(&self.stage)
            && sha256_ok(&self.subject_sha256)
            && self.dispute_id.as_deref().map_or(true, dispute_id_ok)
    }
}

/// A refusal the client made itself (`refusal` on a receipt).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefusalReport {
    pub code: String,
    pub subject_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_seq: Option<u32>,
}

/// The agent disputes the refusal its step answers (`dispute`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefusalDispute {
    pub refusal_id: String,
    pub dispute_id: String,
    pub claim_code: String,
    pub evidence_sha256: String,
    pub evidence_count: i64,
    /// The hash of the stated reason for a change to the tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_sha256: Option<String>,
}

/// The client's verdict on a disputed refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalVerdict {
    Lifted,
    Upheld,
    Inconclusive,
}

/// What the client measured about a disputed refusal (`verification`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefusalVerification {
    pub refusal_id: String,
    pub dispute_id: String,
    pub verdict: RefusalVerdict,
    pub facts: Vec<RefusalFact>,
    pub measured_seq: u32,
    pub evidence_sha256: String,
    pub allowed_outcomes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<RefusalMeasurement>,
}

/// Of a document fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalFactKind {
    Requirement,
    Design,
}

/// Of a command fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Absent,
    Denied,
    Failing,
}

/// One fact of a verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefusalFact {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RefusalFactKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_state: Option<ToolState>,
    /// Of a missing tool (Tamma engine 23): the hash of its bare program
    /// name, made by the client; the name is not sent. Passed on as sent and
    /// never judged here: the cell counts one in any other spelling, or on a
    /// fact about something else, as absent and takes the receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
}

/// The test run of a verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RefusalMeasurement {
    pub tests_total: i64,
    pub tests_failed: i64,
    /// Failed checklist items of `verify`, without lint.
    pub failed_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub red_tests_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_sha256: Option<String>,
}

/// The measured failure behind a `needs_debug` wait, and what a start of
/// `desktop-debug` may carry. Never made from a refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MeasuredFailure {
    pub measured_seq: u32,
    pub stage: String,
    pub tests_total: i64,
    pub tests_failed: i64,
    pub failed_checks: Vec<String>,
    pub red_tests_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_sha256: Option<String>,
}

impl MeasuredFailure {
    /// Its shape (the cell decides whether something failed:
    /// `400 no_measured_failure`).
    pub fn is_valid(&self) -> bool {
        refusal_name_ok(&self.stage)
            && count_ok(self.tests_total)
            && count_ok(self.tests_failed)
            && checks_ok(&self.failed_checks)
            && sha256_ok(&self.red_tests_sha256)
            && sha_or_none(&self.change_sha256)
    }
}

impl RefusalReport {
    pub fn is_valid(&self) -> bool {
        refusal_name_ok(&self.code) && sha256_ok(&self.subject_sha256)
    }
}

impl RefusalDispute {
    pub fn is_valid(&self) -> bool {
        refusal_id_ok(&self.refusal_id)
            && dispute_id_ok(&self.dispute_id)
            && refusal_name_ok(&self.claim_code)
            && sha256_ok(&self.evidence_sha256)
            && (1..=MAX_REFUSAL_LIST as i64).contains(&self.evidence_count)
            && sha_or_none(&self.reason_sha256)
    }
}

impl RefusalFact {
    /// Its shape, but for `tool_sha256`, which never refuses a receipt.
    pub fn is_valid(&self) -> bool {
        refusal_name_ok(&self.code)
            && sha_or_none(&self.expected_sha256)
            && sha_or_none(&self.observed_sha256)
            && self.count.map_or(true, count_ok)
    }
}

impl RefusalMeasurement {
    pub fn is_valid(&self) -> bool {
        count_ok(self.tests_total)
            && count_ok(self.tests_failed)
            && checks_ok(&self.failed_checks)
            && sha_or_none(&self.red_tests_sha256)
            && sha_or_none(&self.change_sha256)
    }
}

impl RefusalVerification {
    pub fn is_valid(&self) -> bool {
        refusal_id_ok(&self.refusal_id)
            && dispute_id_ok(&self.dispute_id)
            && sha256_ok(&self.evidence_sha256)
            && self.facts.len() <= MAX_REFUSAL_LIST
            && self.facts.iter().all(RefusalFact::is_valid)
            && self.allowed_outcomes.len() <= MAX_ALLOWED_OUTCOMES
            && self.allowed_outcomes.iter().all(|o| refusal_name_ok(o))
            && self
                .measured
                .as_ref()
                .map_or(true, RefusalMeasurement::is_valid)
    }
}

/// The engine 22 fields of a receipt, borrowed: what
/// [`crate::StepReceipt`] carries about a refusal.
pub struct StepReceiptRefusals<'a> {
    pub refusal: Option<&'a RefusalReport>,
    pub dispute: Option<&'a RefusalDispute>,
    pub verification: Option<&'a RefusalVerification>,
    /// `coding.measured_seq`, when the receipt's `coding` has the key.
    pub measured_seq: Option<&'a serde_json::Value>,
}

impl StepReceiptRefusals<'_> {
    /// Whether the receipt says anything about a refusal: what the cell
    /// answers `400 unexpected_dispute` to on any workflow but
    /// `desktop-coding` (`coding.measured_seq` is not part of that).
    pub fn any(&self) -> bool {
        self.refusal.is_some() || self.dispute.is_some() || self.verification.is_some()
    }

    /// Their shape. `coding.measured_seq` is a whole number from 0 to
    /// `u32::MAX`, or `null`, as the cell reads it.
    pub fn is_valid(&self) -> bool {
        self.refusal.map_or(true, RefusalReport::is_valid)
            && self.dispute.map_or(true, RefusalDispute::is_valid)
            && self
                .verification
                .map_or(true, RefusalVerification::is_valid)
            && self.measured_seq.map_or(true, |v| {
                v.is_null() || v.as_u64().is_some_and(|n| n <= u32::MAX as u64)
            })
    }
}
