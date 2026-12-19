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

/// Workflow id of the unified Full-mode v3 work workflow.
pub const DESKTOP_WORK_WORKFLOW_ID: &str = "desktop-work";

/// Workflow id of the Full-mode v3 project onboarding workflow.
pub const NEW_PROJECT_WORKFLOW_ID: &str = "new-project";

/// Stage id whose receipt may carry `changed`.
pub const SYNC_STAGE_ID: &str = "sync";

/// Every `desktop-triage` stage id (`decision.review.security` kept as legacy alias).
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
    "split.create",
    "labels.write",
    "triage.unmark",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TriageClarity {
    Clear,
    Ambiguous,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TriagePriority {
    P0,
    P1,
    P2,
    P3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TriageAutomation {
    Auto,
    Assist,
    NeedsHuman,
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

/// Gateway check of a `/next-step` receipt's `triage` and `changed` fields
/// against the run's workflow and current stage.
///
/// - `desktop-triage` runs: the stage must be a triage stage, and `notes`,
///   `documents` and `action_key` / `action_outcome` must be absent.
/// - Any other workflow: `triage` must be absent.
/// - `changed` is only valid on the `sync` stage.
pub fn check_step_receipt(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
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
    } else if r.triage.is_some() {
        let allowed_in_work =
            workflow_id == DESKTOP_WORK_WORKFLOW_ID && DESKTOP_TRIAGE_STAGES.contains(&stage_id);
        if !allowed_in_work {
            return Err("triage receipt fields are only valid for desktop-triage");
        }
    }
    if r.changed.is_some() && stage_id != SYNC_STAGE_ID {
        return Err("changed is only valid on the sync stage");
    }
    Ok(())
}

/// Workflows whose receipts may carry only allowlisted values: no free text
/// reaches their cell, so `/evaluate` (which forwards issue text and
/// unchecked receipts) is refused for them.
pub fn is_closed_vocabulary_workflow(workflow_id: &str) -> bool {
    workflow_id == DESKTOP_TRIAGE_WORKFLOW_ID
        || serde_json::from_value::<crate::repo_hygiene::RepoWorkflowId>(workflow_id.into()).is_ok()
}

/// Workflow whose receipts may carry `requirements` (Tamma #626).
pub const DESKTOP_REQUIREMENTS_WORKFLOW_ID: &str = "desktop-requirements";

/// Whether `stage_id` belongs to the requirements phase inside `desktop-work`.
pub fn is_requirements_phase_stage(stage_id: &str) -> bool {
    matches!(stage_id, "assess" | "ask" | "incorporate" | "write")
        || stage_id.starts_with("requirements.")
}

/// Whether `stage_id` belongs to the debug phase inside `desktop-work`.
pub fn is_debug_phase_stage(stage_id: &str) -> bool {
    matches!(
        stage_id,
        "intake"
            | "gather"
            | "reproduce"
            | "hypothesize"
            | "instrument"
            | "experiment"
            | "root_cause"
            | "root_cause_review"
            | "fix"
            | "verify"
            | "review"
    ) || stage_id.starts_with("debug.")
}

/// Whether `stage_id` belongs to the coding phase inside `desktop-work`.
pub fn is_coding_phase_stage(stage_id: &str) -> bool {
    matches!(
        stage_id,
        "design" | "red" | "red_review" | "green" | "refactor" | "verify" | "self_review"
    ) || stage_id.starts_with("coding.")
}

/// `requirements` only on `desktop-requirements` runs (or the requirements phase
/// of `desktop-work`), with bounded questions. The cell checks the rest.
pub fn check_requirements(workflow_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    check_requirements_for_stage(workflow_id, "", r)
}

/// Phase-scoped variant of [`check_requirements`] for `desktop-work`.
pub fn check_requirements_for_stage(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    let Some(req) = &r.requirements else {
        return Ok(());
    };
    let allowed = workflow_id == DESKTOP_REQUIREMENTS_WORKFLOW_ID
        || (workflow_id == DESKTOP_WORK_WORKFLOW_ID && is_requirements_phase_stage(stage_id));
    if !allowed {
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
pub const DEBUG_INSTRUMENT_STAGES: &[&str] = &[
    "instrument",
    "experiment",
    "debug.instrument",
    "debug.experiment",
];

/// `debug` only on `desktop-debug` runs (or the debug phase of `desktop-work`),
/// bounded in size, and `instrumentation_added` only at its stages. The other
/// values are the cell's to check.
pub fn check_debug(workflow_id: &str, stage_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    let Some(debug) = &r.debug else {
        return Ok(());
    };
    let allowed = workflow_id == DESKTOP_DEBUG_WORKFLOW_ID
        || (workflow_id == DESKTOP_WORK_WORKFLOW_ID && is_debug_phase_stage(stage_id));
    if !allowed {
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
}

/// Workflow whose receipts may carry `coding` (Tamma #628). It runs as a
/// root or as a child of `desktop-issue-cycle`.
pub const DESKTOP_CODING_WORKFLOW_ID: &str = "desktop-coding";

/// `coding` only on `desktop-coding` runs (or the coding phase of `desktop-work`),
/// and bounded in size. Its values are the cell's to check.
pub fn check_coding(workflow_id: &str, r: &StepReceipt) -> Result<(), &'static str> {
    check_coding_for_stage(workflow_id, "", r)
}

/// Phase-scoped variant of [`check_coding`] for `desktop-work`.
pub fn check_coding_for_stage(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    let Some(coding) = &r.coding else {
        return Ok(());
    };
    let allowed = workflow_id == DESKTOP_CODING_WORKFLOW_ID
        || (workflow_id == DESKTOP_WORK_WORKFLOW_ID && is_coding_phase_stage(stage_id));
    if !allowed {
        return Err("coding is only valid for desktop-coding");
    }
    let len = serde_json::to_vec(coding).map_or(usize::MAX, |b| b.len());
    if len > crate::limits::MAX_CODING_RECEIPT_BYTES {
        return Err("coding receipt is too large");
    }
    Ok(())
}

/// Workflows that require protocol v3 and the `full_v3` capability.
pub fn requires_full_v3(workflow_id: &str) -> bool {
    workflow_id == "auto"
        || workflow_id == DESKTOP_WORK_WORKFLOW_ID
        || workflow_id == NEW_PROJECT_WORKFLOW_ID
}

/// Workflows that need protocol v2 (or higher) and a `run_context` when started
/// as a root (`start` only ever starts roots; children come from the cell).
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

/// Every gateway receipt-field check: repo hygiene (standalone & nested),
/// triage and `changed`, requirements, debug, coding, review issues, and
/// strict `autonomy_dial` (`0..=100`).
pub fn check_receipt_fields(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    crate::v1::check_autonomy_dial(r.autonomy_dial)?;
    crate::repo_hygiene::check_step_receipt(workflow_id, stage_id, r)?;
    crate::repo_hygiene::check_nested_hygiene(workflow_id, stage_id, r)?;
    check_step_receipt(workflow_id, stage_id, r)?;
    check_requirements_for_stage(workflow_id, stage_id, r)?;
    check_debug(workflow_id, stage_id, r)?;
    check_coding_for_stage(workflow_id, stage_id, r)?;
    check_review_issues(r)
}
