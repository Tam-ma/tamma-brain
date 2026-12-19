//! Receipts of the `git-commit-push` and `repo-hygiene` workflows (contract v1).
//!
//! Source of truth: `Tam-ma/tamma-desktop` `docs/spec/REPO-HYGIENE-CONTRACT.md`.
//! Every value here is an exact-string allowlist, a bounded integer or a
//! canonical UUID, so no field can carry a path, a file name, a glob, a diff
//! or a commit message.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::v1::StepReceipt;

/// Upper bound on every hygiene count.
pub const MAX_HYGIENE_COUNT: u32 = 100_000;

/// Workflow ids (both version `1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoWorkflowId {
    GitCommitPush,
    RepoHygiene,
}

/// Step ids of both workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoStepId {
    Stage,
    HygieneCheck,
    Approve,
    Commit,
    Push,
    Report,
    Propose,
    Apply,
}

/// Every step outcome and workflow outcome of both workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoOutcome {
    // Step outcomes.
    Staged,
    NothingToCommit,
    Failed,
    Clean,
    GapsFound,
    SecretStaged,
    SecretTracked,
    Proposed,
    NothingToPropose,
    NotNeeded,
    WaitingApproval,
    Approved,
    Declined,
    Applied,
    Skipped,
    ProposalChanged,
    Committed,
    Pushed,
    NotRequested,
    BlockedSecret,
    Reported,
    // Workflow-only outcomes (`repo-hygiene`).
    Fixed,
    NeedsYou,
    SecretTrackedRotate,
}

/// What started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoTrigger {
    // `repo-hygiene`
    ProjectAdded,
    ProjectOpened,
    Schedule,
    ChatRequest,
    // `git-commit-push`
    AgentCommit,
    AgentPush,
}

/// Who asked for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RepoSource {
    AgentTool,
    Workflow,
    Brain,
}

impl RepoWorkflowId {
    /// Steps of this workflow, in order.
    pub const fn steps(self) -> &'static [RepoStepId] {
        use RepoStepId::*;
        match self {
            Self::GitCommitPush => &[Stage, HygieneCheck, Approve, Commit, Push, Report],
            Self::RepoHygiene => &[HygieneCheck, Propose, Approve, Apply, Report],
        }
    }

    /// Workflow outcomes of this workflow.
    pub const fn outcomes(self) -> &'static [RepoOutcome] {
        use RepoOutcome::*;
        match self {
            Self::GitCommitPush => &[
                Committed,
                Pushed,
                NothingToCommit,
                BlockedSecret,
                WaitingApproval,
                Declined,
                Failed,
            ],
            Self::RepoHygiene => &[Clean, Fixed, NeedsYou, SecretTrackedRotate, Failed],
        }
    }

    /// Triggers that may start this workflow.
    pub const fn triggers(self) -> &'static [RepoTrigger] {
        use RepoTrigger::*;
        match self {
            Self::GitCommitPush => &[AgentCommit, AgentPush],
            Self::RepoHygiene => &[ProjectAdded, ProjectOpened, Schedule, ChatRequest],
        }
    }

    /// Whether `outcome` is a valid receipt outcome for `step` of this
    /// workflow: one of the step's outcomes, or, at `report`, one of the
    /// workflow outcomes.
    pub fn accepts(self, step: RepoStepId, outcome: RepoOutcome) -> bool {
        self.steps().contains(&step)
            && (step.outcomes().contains(&outcome)
                || (step == RepoStepId::Report && self.outcomes().contains(&outcome)))
    }
}

impl RepoStepId {
    /// Step outcomes of this step.
    pub const fn outcomes(self) -> &'static [RepoOutcome] {
        use RepoOutcome::*;
        match self {
            Self::Stage => &[Staged, NothingToCommit, Failed],
            Self::HygieneCheck => &[Clean, GapsFound, SecretStaged, SecretTracked, Failed],
            Self::Propose => &[Proposed, NothingToPropose],
            Self::Approve => &[NotNeeded, WaitingApproval, Approved, Declined],
            Self::Apply => &[Applied, Skipped, ProposalChanged, Failed],
            Self::Commit => &[Committed, Failed],
            Self::Push => &[Pushed, NotRequested, BlockedSecret, Failed],
            Self::Report => &[Reported],
        }
    }
}

/// A non-negative count no larger than [`MAX_HYGIENE_COUNT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u32", into = "u32")]
pub struct HygieneCount(#[schemars(range(min = 0, max = 100000))] u32);

impl HygieneCount {
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for HygieneCount {
    type Error = CountTooLarge;
    fn try_from(v: u32) -> Result<Self, Self::Error> {
        if v <= MAX_HYGIENE_COUNT {
            Ok(Self(v))
        } else {
            Err(CountTooLarge)
        }
    }
}

impl From<HygieneCount> for u32 {
    fn from(c: HygieneCount) -> u32 {
        c.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountTooLarge;

impl fmt::Display for CountTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "count exceeds {MAX_HYGIENE_COUNT}")
    }
}

/// Counts per category. Never paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HygieneCounts {
    pub secret: HygieneCount,
    pub generated: HygieneCount,
    pub local: HygieneCount,
}

/// Opaque run id: a canonical hyphenated UUID v7 (the Desktop `workflow_id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct RepoRunId(
    #[schemars(regex(
        pattern = r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-7[0-9a-fA-F]{3}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"
    ))]
    String,
);

impl RepoRunId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoRunId {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        let ok = s.len() == 36
            && s.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                14 => b == b'7',
                _ => b.is_ascii_hexdigit(),
            });
        if ok {
            Ok(Self(s))
        } else {
            Err("run_id must be a canonical UUID v7")
        }
    }
}

impl From<RepoRunId> for String {
    fn from(r: RepoRunId) -> String {
        r.0
    }
}

/// The only shape that crosses to Brain from these workflows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RepoHygieneReceiptWire")]
pub struct RepoHygieneReceipt {
    pub workflow_id: RepoWorkflowId,
    pub run_id: RepoRunId,
    pub step_id: RepoStepId,
    pub outcome: RepoOutcome,
    pub counts: HygieneCounts,
    pub rules_added: HygieneCount,
    pub files_untracked: HygieneCount,
}

/// Wire form of [`RepoHygieneReceipt`], before the step/outcome check.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RepoHygieneReceiptWire {
    workflow_id: RepoWorkflowId,
    run_id: RepoRunId,
    step_id: RepoStepId,
    outcome: RepoOutcome,
    counts: HygieneCounts,
    rules_added: HygieneCount,
    files_untracked: HygieneCount,
}

impl TryFrom<RepoHygieneReceiptWire> for RepoHygieneReceipt {
    type Error = &'static str;
    fn try_from(w: RepoHygieneReceiptWire) -> Result<Self, Self::Error> {
        if !w.workflow_id.steps().contains(&w.step_id) {
            return Err("step_id is not a step of workflow_id");
        }
        if !w.workflow_id.accepts(w.step_id, w.outcome) {
            return Err("outcome is not allowed for this step");
        }
        Ok(Self {
            workflow_id: w.workflow_id,
            run_id: w.run_id,
            step_id: w.step_id,
            outcome: w.outcome,
            counts: w.counts,
            rules_added: w.rules_added,
            files_untracked: w.files_untracked,
        })
    }
}

impl JsonSchema for RepoHygieneReceipt {
    fn schema_name() -> String {
        "RepoHygieneReceipt".into()
    }
    fn json_schema(gen: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        RepoHygieneReceiptWire::json_schema(gen)
    }
}

/// Gateway check of a `/next-step` receipt against the run's workflow and
/// current stage.
///
/// - Runs of `git-commit-push` / `repo-hygiene`: the stage must be a step of
///   the workflow, `outcome` (when present) must be allowed for that step,
///   and `notes`, `documents` and `action_key` / `action_outcome` must be absent.
/// - Runs of any other workflow: the hygiene fields must be absent.
pub fn check_step_receipt(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    let has_hygiene = r.outcome.is_some()
        || r.counts.is_some()
        || r.rules_added.is_some()
        || r.files_untracked.is_some();
    let wf = match serde_json::from_value::<RepoWorkflowId>(workflow_id.into()) {
        Ok(wf) => wf,
        Err(_) if has_hygiene => {
            return Err("hygiene receipt fields are only valid for repo workflows")
        }
        Err(_) => return Ok(()),
    };
    let step = serde_json::from_value::<RepoStepId>(stage_id.into())
        .ok()
        .filter(|s| wf.steps().contains(s))
        .ok_or("stage is not a step of this workflow")?;
    if r.outcome.is_some_and(|o| !wf.accepts(step, o)) {
        return Err("outcome is not allowed for this step");
    }
    if r.notes.is_some()
        || !r.documents.is_empty()
        || r.action_key.is_some()
        || r.action_outcome.is_some()
    {
        return Err("repo workflow receipts carry no notes, documents or actions");
    }
    Ok(())
}

/// Map a `new-project` hygiene stage id to its underlying [`RepoStepId`].
pub fn new_project_hygiene_step(stage_id: &str) -> Option<RepoStepId> {
    match stage_id {
        "hygiene_scan" => Some(RepoStepId::HygieneCheck),
        "hygiene_propose" => Some(RepoStepId::Propose),
        "hygiene_apply" => Some(RepoStepId::Apply),
        _ => None,
    }
}

/// Gateway check of nested `StepReceipt.hygiene` for `new-project` hygiene stages.
///
/// - Status-only failure exception (checked BEFORE nested extraction): on
///   `new-project` hygiene stages (`hygiene_scan`, `hygiene_propose`,
///   `hygiene_apply`), a `ReceiptStatus::Failed` receipt with `hygiene: None`
///   and all top-level hygiene fields `None` is accepted so stages without a
///   `Failed` outcome or with out-of-range counts can fail closed cleanly.
/// - Otherwise `StepReceipt.hygiene` is allowed ONLY on `new-project` hygiene
///   stages (and required on non-`Failed` receipts for those stages), with
///   `h.workflow_id == RepoWorkflowId::RepoHygiene`, `h.step_id == mapped_step`,
///   and `RepoWorkflowId::RepoHygiene.accepts(mapped_step, h.outcome)`.
pub fn check_nested_hygiene(
    workflow_id: &str,
    stage_id: &str,
    r: &StepReceipt,
) -> Result<(), &'static str> {
    let has_top_level = r.outcome.is_some()
        || r.counts.is_some()
        || r.rules_added.is_some()
        || r.files_untracked.is_some();
    if workflow_id == crate::triage::NEW_PROJECT_WORKFLOW_ID {
        if let Some(mapped_step) = new_project_hygiene_step(stage_id) {
            if has_top_level {
                return Err("hygiene receipt fields are only valid for repo workflows");
            }
            if r.status == crate::v1::ReceiptStatus::Failed && r.hygiene.is_none() {
                return Ok(());
            }
            let Some(h) = &r.hygiene else {
                return Err("nested hygiene receipt is required for new-project hygiene stages");
            };
            if h.workflow_id != RepoWorkflowId::RepoHygiene {
                return Err("nested hygiene receipt must have workflow_id repo-hygiene");
            }
            if h.step_id != mapped_step {
                return Err("nested hygiene receipt step_id does not match stage");
            }
            if !RepoWorkflowId::RepoHygiene.accepts(mapped_step, h.outcome) {
                return Err("nested hygiene receipt outcome is not allowed for this step");
            }
            return Ok(());
        }
    }
    if r.hygiene.is_some() {
        return Err("nested hygiene receipt is only valid for new-project hygiene stages");
    }
    Ok(())
}
