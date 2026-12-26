//! Receipts of the `desktop-triage` cell workflow (Tamma PR #608) and the
//! `changed` flag of the issue cycle's `sync` stage (Tamma PR #610).
//!
//! Triage receipts carry stage names and fixed label values only, never
//! issue text: every field is an exact-string allowlist, a bool or a bounded
//! integer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::v1::StepReceipt;

/// Workflow id of the Desktop triage cell workflow.
pub const DESKTOP_TRIAGE_WORKFLOW_ID: &str = "desktop-triage";

/// Workflow id of the Lite triage playbook (Story D15-3).
pub const LITE_TRIAGE_WORKFLOW_ID: &str = "lite-triage";

/// Structured `output_schema` value for specialist review-vote steps (Story D15-2).
pub const REVIEW_VOTE_OUTPUT_SCHEMA: &str = "review_vote";

/// Legacy v1/v2 security review stage id (kept as alias for `decision.review.pentester`).
pub const LEGACY_SECURITY_REVIEW_STAGE: &str = "decision.review.security";

/// Canonical v3 pentester review stage id (Story D15-2).
pub const PENTESTER_REVIEW_STAGE: &str = "decision.review.pentester";

/// Stage id whose receipt may carry `changed`.
pub const SYNC_STAGE_ID: &str = "sync";
/// The stages that do the work, so may do it again for a change the person
/// asked for ([`crate::StepRework`]) and say so with `changed`.
pub const WORK_STAGES: [&str; 6] = ["implement", "repair", "red", "green", "refactor", "fix"];

/// Every `desktop-triage` stage id (including canonical v3 stages and the
/// legacy `decision.review.security` alias).
pub const DESKTOP_TRIAGE_STAGES: &[&str] = &[
    "triage.mark",
    "triage.context",
    "ambiguity.score",
    "ambiguity.ask",
    "ambiguity.fold",
    "decision.ac",
    "decision.draft",
    "decision.review.developer",
    "decision.review.tester",
    "decision.review.pentester",
    "decision.review.security",
    "decision.review.devops",
    "split.decompose",
    "split.review.product_owner",
    "split.review.tester",
    "split.review.pentester",
    "split.review.devops",
    "split.decide",
    "split.create",
    "labels.write",
    "triage.unmark",
];

/// Every `lite-triage` stage id (Story D15-3: strict subset of `desktop-triage`,
/// zero Full-only roles).
pub const LITE_TRIAGE_STAGES: &[&str] = &[
    "triage.mark",
    "ambiguity.score",
    "ambiguity.ask",
    "ambiguity.fold",
    "decision.ac",
    "decision.draft",
    "labels.write",
    "triage.unmark",
];

/// Deterministic bookkeeping triage stages (zero LLM calls; `executed_role` must be omitted).
pub const TRIAGE_BOOKKEEPING_STAGES: &[&str] = &[
    "triage.mark",
    "split.create",
    "labels.write",
    "triage.unmark",
];

/// Top-level `StepReceipt` fields allowed for `desktop-triage` AI turns.
pub const ALLOWED_RECEIPT_FIELDS: &[&str] =
    &["status", "review_approved", "triage", "executed_role"];

/// Top-level `StepReceipt` fields allowed for `lite-triage` AI turns (Story D15-3).
pub const LITE_TRIAGE_ALLOWED_RECEIPT_FIELDS: &[&str] = &["status", "triage", "executed_role"];

/// Top-level `StepReceipt` fields allowed for triage bookkeeping stages
/// (`executed_role` omitted because zero provider turns run).
pub const TRIAGE_BOOKKEEPING_ALLOWED_RECEIPT_FIELDS: &[&str] = &["status", "triage"];

/// Closed set of `tamma:` labels that Brain may supply on `labels.write` (Story D15-2b).
pub const ALLOWED_TAMMA_LABELS: &[&str] = &[
    "tamma:triaging",
    "tamma:split",
    "tamma:auto",
    "tamma:assist",
    "tamma:needs-human",
    "tamma:error",
    "tamma:p0",
    "tamma:p1",
    "tamma:p2",
    "tamma:p3",
    "tamma:ui-bug",
    "tamma:backend-bug",
    "tamma:security-bug",
    "tamma:feature",
    "tamma:docs",
    "tamma:design",
    "tamma:test",
    "tamma:investigation",
    "tamma:chore",
    "tamma:question",
    "tamma:cause-unknown",
];

/// Whether `label` is in [`ALLOWED_TAMMA_LABELS`].
pub fn is_allowed_tamma_label(label: &str) -> bool {
    ALLOWED_TAMMA_LABELS.contains(&label)
}

/// Whether `stage_id` is a deterministic triage bookkeeping stage (zero LLM turns).
pub fn is_triage_bookkeeping_stage(stage_id: &str) -> bool {
    TRIAGE_BOOKKEEPING_STAGES.contains(&stage_id)
}

/// Whether `stage_id` is a specialist review-vote stage in `desktop-triage`
/// (`decision.review.*`, `split.review.*`, or `split.decide`).
pub fn is_desktop_triage_review_stage(stage_id: &str) -> bool {
    matches!(
        stage_id,
        "decision.review.developer"
            | "decision.review.tester"
            | "decision.review.pentester"
            | "decision.review.security"
            | "decision.review.devops"
            | "split.review.product_owner"
            | "split.review.tester"
            | "split.review.pentester"
            | "split.review.devops"
            | "split.decide"
    )
}

/// Top-level `StepReceipt` field allowlist for a triage `(workflow_id, stage_id)`.
/// Returns `None` if the workflow or stage is not a recognized triage stage.
pub fn allowed_receipt_fields(
    workflow_id: &str,
    stage_id: &str,
) -> Option<&'static [&'static str]> {
    if workflow_id == DESKTOP_TRIAGE_WORKFLOW_ID {
        if !DESKTOP_TRIAGE_STAGES.contains(&stage_id) {
            return None;
        }
        return Some(if is_triage_bookkeeping_stage(stage_id) {
            TRIAGE_BOOKKEEPING_ALLOWED_RECEIPT_FIELDS
        } else {
            ALLOWED_RECEIPT_FIELDS
        });
    }
    if workflow_id == LITE_TRIAGE_WORKFLOW_ID {
        if !LITE_TRIAGE_STAGES.contains(&stage_id) {
            return None;
        }
        return Some(if is_triage_bookkeeping_stage(stage_id) {
            TRIAGE_BOOKKEEPING_ALLOWED_RECEIPT_FIELDS
        } else {
            LITE_TRIAGE_ALLOWED_RECEIPT_FIELDS
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TriageClarity {
    Clear,
    Ambiguous,
}

impl TriageClarity {
    pub const fn as_str(self) -> &'static str {
        match self {
            TriageClarity::Clear => "clear",
            TriageClarity::Ambiguous => "ambiguous",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TriageKind {
    UiBug,
    BackendBug,
    SecurityBug,
    Feature,
    Docs,
    Design,
    Test,
    Investigation,
    Chore,
    Question,
}

impl TriageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            TriageKind::UiBug => "ui-bug",
            TriageKind::BackendBug => "backend-bug",
            TriageKind::SecurityBug => "security-bug",
            TriageKind::Feature => "feature",
            TriageKind::Docs => "docs",
            TriageKind::Design => "design",
            TriageKind::Test => "test",
            TriageKind::Investigation => "investigation",
            TriageKind::Chore => "chore",
            TriageKind::Question => "question",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TriagePriority {
    P0,
    P1,
    P2,
    P3,
}

impl TriagePriority {
    pub const fn as_str(self) -> &'static str {
        match self {
            TriagePriority::P0 => "p0",
            TriagePriority::P1 => "p1",
            TriagePriority::P2 => "p2",
            TriagePriority::P3 => "p3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TriageAutomation {
    Auto,
    Assist,
    NeedsHuman,
}

impl TriageAutomation {
    pub const fn as_str(self) -> &'static str {
        match self {
            TriageAutomation::Auto => "auto",
            TriageAutomation::Assist => "assist",
            TriageAutomation::NeedsHuman => "needs-human",
        }
    }
}

/// What a `desktop-triage` step reports. Every field is optional; each stage
/// reads the ones it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriageReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clarity: Option<TriageClarity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TriageKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<TriagePriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation: Option<TriageAutomation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Any non-negative count: the cell splits into 2–8 children and falls
    /// back to "no split" for any other count, so the gateway must not refuse it.
    pub child_count: Option<u32>,
    /// `decision.draft`: a bug whose cause is not known (the run then names
    /// `desktop-debug` as `next_workflow_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause_unknown: Option<bool>,
}

/// Compute the exact Brain-supplied `tamma:` labels for a `decision.draft`
/// receipt (`kind` and `automation` required). Returns `None` when the draft
/// is incomplete so the caller can fall back to `tamma:needs-human` / `tamma:error`.
pub fn labels_for_decision(t: &TriageReceipt) -> Option<Vec<String>> {
    let kind = t.kind?;
    let automation = t.automation?;
    let mut labels = vec![format!("tamma:{}", kind.as_str())];
    if let Some(priority) = t.priority {
        labels.push(format!("tamma:{}", priority.as_str()));
    }
    labels.push(format!("tamma:{}", automation.as_str()));
    if t.split == Some(true) && t.child_count.unwrap_or(0) > 0 {
        labels.push("tamma:split".to_string());
    }
    if t.cause_unknown == Some(true) {
        labels.push("tamma:cause-unknown".to_string());
    }
    Some(labels)
}

/// Gateway check of a `/next-step` receipt's `triage`, `executed_role` (on
/// triage bookkeeping stages) and `changed` fields against the run's workflow
/// and current stage.
///
/// - `desktop-triage` / `lite-triage` runs: the stage must belong to that
///   triage workflow, `notes`, `documents` and `action_key` / `action_outcome`
///   must be absent, and bookkeeping stages (`triage.mark`, `split.create`,
///   `labels.write`, `triage.unmark`) must omit `executed_role` (while AI
///   turns preserve it).
/// - Any other workflow: `triage` must be absent.
/// - `changed` is only valid on the `sync` stage.
pub fn check_step_receipt(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    check_step_receipt_with(workflow_id, stage_id, r, false)
}

fn check_step_receipt_with(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
    allow_work_changed: bool,
) -> Result<(), &'static str> {
    if workflow_id == DESKTOP_TRIAGE_WORKFLOW_ID {
        if !DESKTOP_TRIAGE_STAGES.contains(&stage_id) {
            return Err("stage is not a desktop-triage stage");
        }
        if r.notes.is_some()
            || !r.documents.is_empty()
            || r.action_key.is_some()
            || r.action_outcome.is_some()
        {
            return Err("desktop-triage receipts carry no notes, documents or actions");
        }
        if is_triage_bookkeeping_stage(stage_id) && r.executed_role.is_some() {
            return Err("triage bookkeeping receipts must omit executed_role");
        }
    } else if workflow_id == LITE_TRIAGE_WORKFLOW_ID {
        if !LITE_TRIAGE_STAGES.contains(&stage_id) {
            return Err("stage is not a lite-triage stage");
        }
        if r.notes.is_some()
            || !r.documents.is_empty()
            || r.action_key.is_some()
            || r.action_outcome.is_some()
        {
            return Err("lite-triage receipts carry no notes, documents or actions");
        }
        if is_triage_bookkeeping_stage(stage_id) && r.executed_role.is_some() {
            return Err("triage bookkeeping receipts must omit executed_role");
        }
    } else if r.triage.is_some() {
        return Err("triage receipt fields are only valid for desktop-triage or lite-triage");
    }
    if r.changed.is_some()
        && stage_id != SYNC_STAGE_ID
        && (!allow_work_changed
            || is_closed_vocabulary_workflow(workflow_id)
            || !WORK_STAGES.contains(&stage_id))
    {
        return Err("changed is only valid on the sync stage");
    }
    Ok(())
}

/// Workflows whose receipts may carry only allowlisted values: no free text
/// reaches their cell, so `/evaluate` (which forwards issue text and
/// unchecked receipts) is refused for them.
pub fn is_closed_vocabulary_workflow(workflow_id: &str) -> bool {
    workflow_id == DESKTOP_TRIAGE_WORKFLOW_ID
        || workflow_id == LITE_TRIAGE_WORKFLOW_ID
        || serde_json::from_value::<crate::repo_hygiene::RepoWorkflowId>(workflow_id.into()).is_ok()
}

/// Workflow whose receipts may carry `requirements` (Tamma #626).
pub const DESKTOP_REQUIREMENTS_WORKFLOW_ID: &str = "desktop-requirements";

/// `requirements` only on `desktop-requirements` runs, with bounded
/// questions. The cell checks the rest.
pub fn check_requirements(workflow_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    let Some(req) = &r.requirements else {
        return Ok(());
    };
    if workflow_id != DESKTOP_REQUIREMENTS_WORKFLOW_ID {
        return Err("requirements are only valid for desktop-requirements");
    }
    if req.questions.as_ref().is_some_and(|qs| {
        qs.len() > crate::limits::MAX_WAIT_QUESTIONS
            || !qs.iter().all(crate::v1::WaitQuestion::is_bounded)
    }) {
        return Err("requirements questions are out of bounds");
    }
    Ok(())
}

/// Workflow whose receipts may carry `debug` (Tamma #627).
pub const DESKTOP_DEBUG_WORKFLOW_ID: &str = "desktop-debug";

/// Stages whose `debug` receipt may set `instrumentation_added`. The cell
/// applies that flag before it branches on the stage, so the gateway keeps
/// it to its stages.
pub const DEBUG_INSTRUMENT_STAGES: &[&str] = &["instrument", "experiment"];

/// `debug` only on `desktop-debug` runs, bounded in size, and
/// `instrumentation_added` only at its stages. The other values are the
/// cell's to check.
pub fn check_debug(workflow_id: &str, stage_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    let Some(debug) = &r.debug else {
        return Ok(());
    };
    if workflow_id != DESKTOP_DEBUG_WORKFLOW_ID {
        return Err("debug is only valid for desktop-debug");
    }
    let len = serde_json::to_vec(debug).map_or(usize::MAX, |b| b.len());
    if len > crate::limits::MAX_DEBUG_RECEIPT_BYTES {
        return Err("debug receipt is too large");
    }
    if debug.contains_key("instrumentation_added") && !DEBUG_INSTRUMENT_STAGES.contains(&stage_id) {
        return Err("instrumentation_added is only valid at instrument and experiment");
    }
    Ok(())
}

/// Workflows whose wait answers stay on the computer: the gateway forwards
/// the chosen option, never the answer text.
pub fn answers_stay_local(workflow_id: &str) -> bool {
    workflow_id == DESKTOP_DEBUG_WORKFLOW_ID
        || workflow_id == DESKTOP_REQUIREMENTS_WORKFLOW_ID
        || workflow_id == DESKTOP_TRIAGE_WORKFLOW_ID
        || workflow_id == LITE_TRIAGE_WORKFLOW_ID
}

/// Prefix of the salted hash a `desktop-debug` client sends on `retry` to tell
/// the cell a direction document exists on the computer (Tamma #918).
const DIRECTION_DOCUMENT_HASH_PREFIX: &str = "direction document sha256:";

/// Whether `answer` is an exact `direction document sha256:<64 lowercase hex>`
/// marker (no extra whitespace, no different case, no surrounding text).
pub fn is_direction_document_hash(answer: &str) -> bool {
    answer
        .strip_prefix(DIRECTION_DOCUMENT_HASH_PREFIX)
        .is_some_and(crate::is_sha256_hex)
}

/// Whether `choice` is `retry` the way the cell reads it: trimmed and in any
/// case.
pub fn is_retry_choice(choice: Option<&str>) -> bool {
    choice.is_some_and(|c| c.trim().eq_ignore_ascii_case("retry"))
}

/// Whether `answer` on a `respond` for `workflow_id` and `choice` may cross to
/// the cell or engine.
///
/// Workflows where [`answers_stay_local`] holds drop answer text, with one
/// exception (Tamma #918): on `desktop-debug`, choice `retry` with an answer
/// of exactly `direction document sha256:<64 lowercase hex>` passes on
/// unchanged.
pub fn answer_may_cross(workflow_id: &str, choice: Option<&str>, answer: &str) -> bool {
    if !answers_stay_local(workflow_id) {
        return true;
    }
    workflow_id == DESKTOP_DEBUG_WORKFLOW_ID
        && is_retry_choice(choice)
        && is_direction_document_hash(answer)
}

/// Workflow whose receipts may carry `coding` (Tamma #628). It runs as a
/// root or as a child of `desktop-issue-cycle`.
pub const DESKTOP_CODING_WORKFLOW_ID: &str = "desktop-coding";

/// `coding` only on `desktop-coding` runs, and bounded in size. Its values
/// are the cell's to check.
pub fn check_coding(workflow_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    let Some(coding) = &r.coding else {
        return Ok(());
    };
    if workflow_id != DESKTOP_CODING_WORKFLOW_ID {
        return Err("coding is only valid for desktop-coding");
    }
    let len = serde_json::to_vec(coding).map_or(usize::MAX, |b| b.len());
    if len > crate::limits::MAX_CODING_RECEIPT_BYTES {
        return Err("coding receipt is too large");
    }
    Ok(())
}

/// Workflows that need protocol v2 and a `run_context` when started as a
/// root (`start` only ever starts roots; children come from the cell).
pub fn needs_run_context(workflow_id: &str) -> bool {
    workflow_id == DESKTOP_REQUIREMENTS_WORKFLOW_ID
        || workflow_id == DESKTOP_DEBUG_WORKFLOW_ID
        || workflow_id == DESKTOP_CODING_WORKFLOW_ID
}

/// `review_issues` within the cell's limits: at most
/// [`MAX_REVIEW_ISSUES`](crate::limits::MAX_REVIEW_ISSUES) items, each
/// field at most [`MAX_REVIEW_ISSUE_CHARS`](crate::limits::MAX_REVIEW_ISSUE_CHARS)
/// UTF-16 code units (the cell's `string.Length`). The cell refuses a
/// receipt over them; the values are the cell's to check.
pub fn check_review_issues(r: &StepReceipt) -> Result<(), &'static str> {
    let Some(issues) = &r.review_issues else {
        return Ok(());
    };
    if issues.len() > crate::limits::MAX_REVIEW_ISSUES {
        return Err("too many review_issues");
    }
    let too_long = |f: &Option<String>| {
        f.as_deref()
            .is_some_and(|s| s.encode_utf16().count() > crate::limits::MAX_REVIEW_ISSUE_CHARS)
    };
    if issues
        .iter()
        .any(|i| too_long(&i.id) || too_long(&i.severity) || too_long(&i.category))
    {
        return Err("review_issues field too long");
    }
    Ok(())
}

/// Every gateway receipt-field check: repo hygiene, triage and `changed`,
/// then requirements, debug, coding and review issues.
pub fn check_receipt_fields(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    check_receipt_fields_with(workflow_id, stage_id, r, false)
}

/// As [`check_receipt_fields`], allowing `changed` on [`WORK_STAGES`] for a
/// rework step of a run that opted into `approval_changes`.
pub fn check_receipt_fields_for_rework(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    check_receipt_fields_with(workflow_id, stage_id, r, true)
}

fn check_receipt_fields_with(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
    allow_work_changed: bool,
) -> Result<(), &'static str> {
    crate::repo_hygiene::check_step_receipt(workflow_id, stage_id, r)?;
    check_step_receipt_with(workflow_id, stage_id, r, allow_work_changed)?;
    check_requirements(workflow_id, r)?;
    check_debug(workflow_id, stage_id, r)?;
    check_coding(workflow_id, r)?;
    check_review_issues(r)
}
