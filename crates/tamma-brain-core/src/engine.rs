//! Deterministic workflow engine.
//!
//! Every decision is a pure function of `(pinned workflow, sealed run claims,
//! receipt, now)`. There is no per-run server state: the next cursor is sealed
//! into a fresh run token, so any replica can serve any step.
//!
//! Hot-path cost: one AEAD open, one hash of the receipt, one brief render,
//! one HMAC for the watermark and one AEAD seal — tens of microseconds.

use std::{collections::HashSet, sync::Arc};

use tamma_brain_protocol::{
    limits as L,
    triage::{
        answer_may_cross, check_receipt_fields, is_closed_vocabulary_workflow, labels_for_decision,
        TriageClarity, LITE_TRIAGE_WORKFLOW_ID,
    },
    ActionOutcome, AnsweredBy, AutonomyLevel, AwaitHumanDirective, BudgetHint, ChildOutcome,
    ChildState, Decision, EscalationDirective, EvaluateKind, EvaluateRequest, EvaluateResponse,
    Finding, GateVerdict, HaltCode, HaltReason, HumanWaitKind, IssueContext, ModelTier,
    NextStepRequest, NextStepResponse, OrcDecideRequest, OrcDecideResponse, ProviderSelection,
    ReceiptStatus, RespondRequest, ReviewApproval, Role, RunOutcome, RunSummary, SpawnSubWorkflows,
    StartRunRequest, StartRunResponse, StepDirective, StepReceipt, SubWorkflowSpawn, WaitOption,
    PROTOCOL_VERSION, PROTOCOL_VERSION_V2, PROTOCOL_VERSION_V3,
};
use uuid::Uuid;

use crate::{
    auth::AuthContext,
    compiler::{compile_brief, BriefContext},
    pack::{
        Band, CompiledPack, CompiledStage, CompiledWorkflow, PlaybookRegistry, StageKind, Target,
    },
    stage_prompt::PromptTexts,
    token::{
        CompactIssue, PendingWait, RunClaims, TokenCodec, FLAG_AWAITING_HUMAN, FLAG_COMPLETED,
        FLAG_ESCALATED, FLAG_HALTED, FLAG_NOT_DELIVERED, FLAG_PROTOCOL_V2, FLAG_TERMINAL,
        MAX_TOKEN_CHARS, MAX_TOKEN_USER_ENTRIES,
    },
    util::{
        check_direction_answer, ct_eq, is_hex_sha256, is_valid_id, sanitize_line, sanitize_text,
        sha256,
    },
    watermark::Watermarker,
    CoreError, CoreResult,
};

/// Classified result of a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Revise,
    Blocked,
    /// Review/integrate stage received missing (`None`) `review_approved`.
    ReviewApprovalUnknown,
    /// Deliver stage: the requested action waits for the user's approval.
    ActionNeedsApproval,
    /// Deliver stage: the requested action was denied (not a run failure).
    DeliveryDenied,
    /// Deliver stage: the change failed its done checks before the action, so nothing was
    /// delivered (receipt notes [`PREMERGE_FAILED`]). A verification failure, not a failed
    /// delivery: it is repaired, not retried.
    ChecksFailed,
}

/// Parse and validate negotiated wire protocol version (`"v1"`, `"v2"`, or `"v3"`).
pub fn parse_protocol_version(body: Option<&str>, header: Option<&str>) -> CoreResult<u8> {
    if let (Some(b), Some(h)) = (body, header) {
        if b != h {
            return Err(CoreError::BadRequest(
                "protocol_version in body and header must match".into(),
            ));
        }
    }
    match body.or(header) {
        None | Some(PROTOCOL_VERSION) => Ok(1),
        Some(PROTOCOL_VERSION_V2) => Ok(2),
        Some(PROTOCOL_VERSION_V3) => Ok(3),
        Some(_) => Err(CoreError::BadRequest(
            "unsupported protocol_version (expected v1, v2, or v3)".into(),
        )),
    }
}

pub struct Engine {
    registry: Arc<PlaybookRegistry>,
    tokens: Arc<TokenCodec>,
    watermark: Arc<Watermarker>,
    /// The stage prompt texts this engine's steps may send (engine 6): for
    /// new runs, the trusted index's; for a run, those it pinned.
    prompts: Arc<PromptTexts>,
}

/// Result of `advance` or `respond`, with metadata for audit/events/telemetry.
pub struct Advanced {
    pub response: NextStepResponse,
    pub next_stage_id: Option<String>,
    pub watermark_ids: Vec<String>,
    /// The run's terminal record as stored, when this answer is it (a cell
    /// run's one ending): sent as these bytes, never encoded again.
    pub stored: Option<std::sync::Arc<[u8]>>,
}

fn genesis(run_id: &Uuid) -> [u8; 32] {
    sha256(&[b"tamma-brain:receipt-genesis", run_id.as_bytes()])
}

fn tier_up(t: ModelTier) -> ModelTier {
    match t {
        ModelTier::Fast => ModelTier::Balanced,
        _ => ModelTier::Frontier,
    }
}

fn tier_down(t: ModelTier) -> ModelTier {
    match t {
        ModelTier::Frontier => ModelTier::Balanced,
        _ => ModelTier::Fast,
    }
}

fn tier_rank(t: ModelTier) -> i32 {
    match t {
        ModelTier::Fast => 0,
        ModelTier::Balanced => 1,
        ModelTier::Frontier => 2,
    }
}

const TITLE_BOUNDS: &str = "issue.title must be 1..=256 chars";

/// Validate and compact a client issue.
pub fn compact_issue(issue: &IssueContext) -> CoreResult<CompactIssue> {
    require_title(issue)?;
    compact_issue_title_optional(issue)
}

/// Refuse an issue without a title, also one that is empty once cleaned up,
/// or with a title that is too long.
pub fn require_title(issue: &IssueContext) -> CoreResult<()> {
    if sanitize_line(&issue.title, L::MAX_TITLE_CHARS).is_empty()
        || issue.title.chars().count() > L::MAX_TITLE_CHARS
    {
        return Err(CoreError::BadRequest(TITLE_BOUNDS.into()));
    }
    Ok(())
}

/// [`compact_issue`] for a client that may keep the title to itself.
pub fn compact_issue_title_optional(issue: &IssueContext) -> CoreResult<CompactIssue> {
    let bad = |m: &str| CoreError::BadRequest(m.to_string());
    if issue.title.chars().count() > L::MAX_TITLE_CHARS {
        return Err(bad("issue.title must be at most 256 chars"));
    }
    if issue.summary.chars().count() > L::MAX_SUMMARY_CHARS {
        return Err(bad("issue.summary too long"));
    }
    if issue.labels.len() > L::MAX_LABELS
        || issue
            .labels
            .iter()
            .any(|l| l.chars().count() > L::MAX_LABEL_CHARS)
    {
        return Err(bad("too many or too long labels"));
    }
    if issue
        .language
        .as_deref()
        .is_some_and(|l| l.chars().count() > 32)
    {
        return Err(bad("issue.language too long"));
    }
    Ok(CompactIssue {
        title: sanitize_line(&issue.title, L::MAX_TITLE_CHARS),
        summary: sanitize_text(&issue.summary, L::MAX_SUMMARY_CHARS),
        labels: issue
            .labels
            .iter()
            .map(|l| sanitize_line(l, L::MAX_LABEL_CHARS))
            .filter(|l| !l.is_empty())
            .collect(),
        language: issue.language.as_deref().map(|l| sanitize_line(l, 32)),
    })
}

/// Bound-check a receipt (never trusts sizes from the client).
pub fn validate_receipt(r: &StepReceipt) -> CoreResult<()> {
    let bad = |m: &str| CoreError::BadRequest(m.to_string());
    if r.documents.len() > L::MAX_DOCUMENTS {
        return Err(bad("too many documents"));
    }
    for d in &r.documents {
        if !is_hex_sha256(&d.sha256) {
            return Err(bad("document sha256 must be 64 lowercase hex chars"));
        }
        if d.summary.chars().count() > L::MAX_DOCUMENT_SUMMARY_CHARS {
            return Err(bad("document summary too long"));
        }
    }
    if r.notes
        .as_deref()
        .is_some_and(|n| n.chars().count() > L::MAX_NOTES_CHARS)
    {
        return Err(bad("notes too long"));
    }
    if r.child_summaries.len() > L::MAX_CHILD_SUMMARIES {
        return Err(bad("too many child summaries"));
    }
    if r.child_summaries
        .iter()
        .any(|c| c.child_run_id.len() > 64 || c.completion_proof.len() > MAX_TOKEN_CHARS)
    {
        return Err(bad("invalid child summary"));
    }
    if let Some(key) = &r.action_key {
        if !is_valid_id(key) || key.len() > 64 {
            return Err(bad("invalid action_key"));
        }
    }
    if r.result
        .as_deref()
        .is_some_and(|s| !tamma_brain_protocol::receipt_result_ok(s))
    {
        return Err(bad("result must match ^[a-z][a-z0-9_-]{0,31}$"));
    }
    // The cell's own bounds on the closed values of Tamma #799 and #800,
    // with the cell's codes. Whether the step asked for them, and the
    // items' ids, are the cell's (or the pack's) to judge.
    if r.items
        .as_ref()
        .is_some_and(|i| i.len() > tamma_brain_protocol::MAX_FOR_EACH_TARGETS)
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_ITEMS));
    }
    if r.report
        .as_ref()
        .is_some_and(|rep| !tamma_brain_protocol::report_ok(rep))
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_REPORT));
    }
    if r.hashes
        .as_ref()
        .is_some_and(|h| !tamma_brain_protocol::hashes_ok(h))
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_HASHES));
    }
    // Tamma #803: at most four calls, `call-0` … each once. Their statuses
    // and a `reason_code` are closed types, refused at parse.
    if r.calls
        .as_ref()
        .is_some_and(|c| !tamma_brain_protocol::calls_ok(c))
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_CALLS));
    }
    // Tamma #805: no count below zero, at most six seats in all.
    if r.votes
        .as_ref()
        .is_some_and(|v| !tamma_brain_protocol::votes_ok(v))
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_VOTES));
    }
    // Tamma #806: a count of 0 to 1,000,000. Zero or more than a stage
    // takes fails that stage, not the receipt.
    if r.targets
        .is_some_and(|n| !tamma_brain_protocol::targets_ok(n))
    {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_TARGETS));
    }
    // Tamma engine 22: a refusal, a dispute, a verification and
    // `coding.measured_seq` within the cell's bounds. Their codes and
    // hashes are never logged.
    if !r.refusals().is_valid() {
        return Err(bad(tamma_brain_protocol::ERROR_INVALID_RECEIPT));
    }
    if r.checks_absent.len() > tamma_brain_protocol::MAX_CHECKS_ABSENT {
        return Err(bad(tamma_brain_protocol::CELL_ERROR_INVALID_CHECKS_ABSENT));
    }
    Ok(())
}

/// A pack has no step with a text to fill, calls after its turn (Tamma
/// #803) or seats (Tamma #805), so the pack engine refuses what a client
/// sends for them with the cell's codes for such a step (a pack flow is
/// not a catalog flow), never takes them silently. The same on every path
/// that reads a receipt. The one exception (engine 6): a `failed` receipt
/// of a step whose stage names a prompt may say why with
/// `prompt.template_invalid`; it then counts as any failed step.
fn refuse_catalog_only_fields(r: &StepReceipt, has_prompt: bool) -> CoreResult<()> {
    let prompt_failed = has_prompt
        && r.status == ReceiptStatus::Failed
        && r.reason_code == Some(tamma_brain_protocol::FillReasonCode::PromptTemplateInvalid);
    let code = if r.action_outcome == Some(ActionOutcome::NothingToDo) {
        // Tamma #893: only a cell's `commit` stage may have nothing to do.
        "action_outcome nothing_to_do is only valid at a commit stage"
    } else if r.reason_code.is_some() && !prompt_failed {
        tamma_brain_protocol::CELL_ERROR_INVALID_REASON_CODE
    } else if r.calls.is_some() {
        tamma_brain_protocol::CELL_ERROR_UNEXPECTED_CALLS
    } else if r.votes.is_some() {
        tamma_brain_protocol::CELL_ERROR_UNEXPECTED_VOTES
    } else if r.targets.is_some() {
        tamma_brain_protocol::CELL_ERROR_UNEXPECTED_TARGETS
    } else if r.refusals().any() {
        // Engine 22: a pack never refuses a change, so there is nothing
        // to dispute or to report a refusal of.
        tamma_brain_protocol::CELL_ERROR_UNEXPECTED_DISPUTE
    } else if r
        .items
        .iter()
        .flatten()
        .any(|i| i.reason_code == Some(tamma_brain_protocol::TargetReasonCode::MergeConflict))
    {
        // Only a child flow of a stage that runs one per target completes
        // with a part that could not be merged; a pack has none.
        tamma_brain_protocol::CELL_ERROR_INVALID_ITEMS
    } else {
        return Ok(());
    };
    Err(CoreError::BadRequest(code.into()))
}

/// Receipt `notes` code of a deliver step whose done checks (acceptance criteria evidence,
/// tests, …) failed on the change before the action, so nothing was delivered.
pub const PREMERGE_FAILED: &str = "git_action.premerge_failed";

/// Reason (and human-wait reason code) for a change that failed its done checks at delivery.
const DONE_CHECKS_FAILED: &str = "done_checks_failed";

/// Human-wait reason code (engine 7) for a delivery whose change must be
/// checked again (`needs_revision`, e.g. `git_action.unverified_change`)
/// once the run's loop budget is spent.
pub const CHANGE_UNVERIFIED: &str = "change_unverified";

/// The wait choice that sends an unverified change round once more.
const REVERIFY: &str = "reverify";

/// Where a deliver stage sends a change that failed its done checks: where the workflow's
/// last verify stage before it sends a failed verification. `None` when no earlier verify stage routes a failure back by `goto`.
/// Whether a client declaring `capabilities` may start a new run of `wf`,
/// once a start has resolved it in `pack`: what the start checks of the
/// workflow itself. Lite's catalog lists a workflow by the same check.
pub fn new_run_allowed(
    pack: &CompiledPack,
    wf: &CompiledWorkflow,
    capabilities: Option<&[String]>,
) -> CoreResult<()> {
    if wf.child_only {
        return Err(CoreError::NotFound("workflow".into()));
    }
    // An older client would run such steps without what they read, in the
    // workflow or in any child it can start.
    if pack.reads_stages_from(&wf.workflow_id)
        && !tamma_brain_protocol::client_declares(
            capabilities,
            tamma_brain_protocol::CAPABILITY_READS_STAGES,
        )
    {
        return Err(CoreError::ClientLacks(
            tamma_brain_protocol::CAPABILITY_READS_STAGES,
        ));
    }
    // Nor would it run a step with the prompt its stage names (engine 6).
    if !pack.prompts_from(&wf.workflow_id).is_empty()
        && !tamma_brain_protocol::client_declares(
            capabilities,
            tamma_brain_protocol::CAPABILITY_STAGE_PROMPTS,
        )
    {
        return Err(CoreError::ClientLacks(
            tamma_brain_protocol::CAPABILITY_STAGE_PROMPTS,
        ));
    }
    Ok(())
}

pub fn checks_failed_target(wf: &CompiledWorkflow, stage_idx: u16) -> Option<Target> {
    wf.stages
        .get(..stage_idx as usize)?
        .iter()
        .rev()
        .find(|s| s.kind == StageKind::Verify)
        .map(|s| s.on_fail)
        .filter(|t| matches!(t, Target::Goto(_)))
}

/// Where answering a human wait with `choice` sends the run at once, and why.
/// `None` when it does the same stage again or ends the run (`abort`).
pub fn choice_target(
    wf: &CompiledWorkflow,
    stage_idx: u16,
    reason: &str,
    choice: &str,
) -> Option<(Target, &'static str)> {
    let stage = wf.stages.get(stage_idx as usize)?;
    match (reason, choice) {
        ("action_needs_approval", "deny") | (_, USE_FALLBACK) => {
            Some((stage.on_denied, "delivery_denied"))
        }
        // One more repair round for a change that still fails its done checks.
        (DONE_CHECKS_FAILED, "repair") => {
            checks_failed_target(wf, stage_idx).map(|t| (t, DONE_CHECKS_FAILED))
        }
        // One more round through the stage's own `on_revise` (engine 7).
        (CHANGE_UNVERIFIED, REVERIFY) => stage
            .on_revise
            .filter(|_| stage.revises_delivery)
            .map(|t| (t, "revision_requested")),
        ("review_approval_unknown", "approve") => Some((stage.on_pass, "approved_by_human")),
        ("review_approval_unknown", "request_changes") => Some((
            stage.on_revise.unwrap_or(stage.on_fail),
            "changes_requested_by_human",
        )),
        ("clarifying_questions", "answer") => Some((stage.on_pass, "answered")),
        ("clarifying_questions", "skip") => {
            Some((stage.on_revise.unwrap_or(stage.on_pass), "skipped"))
        }
        ("clarifying_questions", "needs-human") => {
            let target = if stage.on_fail != Target::Retry {
                stage.on_fail
            } else {
                stage.on_exhausted
            };
            Some((target, "user_asked_for_human"))
        }
        _ => None,
    }
}

/// Whether an automatic answer (`answered_by: auto`) may pick `choice` at a
/// Lite wait of `kind` raised for `reason_code`. An answer is judged by what
/// it does, and `auto` may not do any of these:
///
/// - **end the run**: `abort`, at any wait;
/// - **approve or decline an action**: any answer to an action approval
///   (`approve` runs it, `deny` declines it, and its only other choice is
///   `abort`);
/// - **decline the delivery**: `use_fallback`, which takes the `on_denied`
///   route;
/// - **sign off a change no review approved**: `approve` at a
///   `review_approval_unknown` wait;
/// - **reset or go past a spent limit**: `retry` at `retries_exhausted`
///   (resets the retry count), `retry` at `loop_budget_exhausted` (lowers the
///   loop count), `repair` at `done_checks_failed` and `reverify` at
///   `change_unverified` (each a round past `max_loops`).
///
/// Everything else stays automatic: `request_changes`, a question's answers,
/// and `retry` and `resume` at a wait not raised because a limit is spent
/// (`blocked`, `review_approval_unknown`, the default escalation), within
/// the run's loop budget ([`auto_may_answer`]). The engine refuses the
/// others with `approval_requires_user`; a runner that plays the person
/// answers those as `user`.
pub fn auto_may_choose(kind: HumanWaitKind, reason_code: &str, choice: &str) -> bool {
    let ends_run = choice == "abort";
    let answers_approval = kind == HumanWaitKind::ActionApproval;
    let declines_delivery = choice == USE_FALLBACK;
    let signs_off_review = reason_code == "review_approval_unknown" && choice == "approve";
    let passes_a_spent_limit = matches!(
        (reason_code, choice),
        ("retries_exhausted", "retry")
            | ("loop_budget_exhausted", "retry")
            | (DONE_CHECKS_FAILED, "repair")
            | (CHANGE_UNVERIFIED, REVERIFY)
    );
    !(ends_run || answers_approval || declines_delivery || signs_off_review || passes_a_spent_limit)
}

/// Where a run stands at a wait, as far as an answer's route depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitPlace {
    pub stage_idx: u16,
    pub loop_count: u8,
    pub retry_count: u8,
    /// Nesting depth of the run (`0` for a root run).
    pub depth: u8,
    pub is_v2: bool,
}

impl WaitPlace {
    pub fn of(claims: &RunClaims) -> Self {
        Self {
            stage_idx: claims.stage_idx,
            loop_count: claims.loop_count,
            retry_count: claims.retry_count,
            depth: claims.depth,
            is_v2: claims.is_v2(),
        }
    }
}

/// How a route ends, once [`resolve_route`] has followed its redirects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteEnd {
    /// Issue the stage at `stage_idx`.
    Execute,
    /// Spawn the fan-out at `stage_idx`.
    Spawn,
    Complete,
    Escalate,
    /// End the run by policy; `depth` when the depth limit said so.
    Halt {
        depth: bool,
    },
}

/// Where [`Engine::route`] takes a target: the one reading of a route, so a
/// check made before an answer is carried out cannot drift from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Routed {
    pub end: RouteEnd,
    pub stage_idx: u16,
    /// The stage's retry count once the route is taken.
    pub retry_count: u8,
    /// Rounds the route starts: each goto to the same or an earlier stage.
    pub loops: u8,
    /// Whether it ends in another attempt at a stage (a `retry`).
    pub retried: bool,
    pub reason: &'static str,
}

/// Follow `target` from `at` as [`Engine::route`] does: a `retry` past the
/// stage's budget with a non-terminal fallback goes to `on_exhausted`, and a
/// goto to a fan-out at the depth limit to its `on_depth_limit`. `None` when
/// it does not settle (a pathological pack).
pub fn resolve_route(
    wf: &CompiledWorkflow,
    at: WaitPlace,
    mut target: Target,
    mut reason: &'static str,
) -> Option<Routed> {
    let (mut idx, mut retry, mut loops) = (at.stage_idx, at.retry_count, 0u8);
    let done = |end, idx, retry, loops, retried, reason| {
        Some(Routed {
            end,
            stage_idx: idx,
            retry_count: retry,
            loops,
            retried,
            reason,
        })
    };
    // Bounded: depth-limit and non-terminal retry-fallback redirects resolve
    // in a handful of hops; a cap guards against pathological packs.
    for _ in 0..8 {
        let cur = wf.stages.get(idx as usize)?;
        match target {
            Target::Retry => {
                if has_non_terminal_retry_fallback(cur, at.is_v2) && retry >= cur.max_retries {
                    target = cur.on_exhausted;
                    reason = "retries_exhausted";
                    continue;
                }
                let retry = retry.saturating_add(1);
                return done(RouteEnd::Execute, idx, retry, loops, true, reason);
            }
            Target::Goto(j) => {
                if j <= idx {
                    loops = loops.saturating_add(1);
                }
                idx = j;
                retry = 0;
                let dest = wf.stages.get(j as usize)?;
                if dest.kind != StageKind::Fanout {
                    return done(RouteEnd::Execute, idx, retry, loops, false, reason);
                }
                if at.depth.saturating_add(1) > L::MAX_WORKFLOW_DEPTH {
                    target = dest.on_depth_limit;
                    reason = "max_workflow_depth";
                    if target == Target::Halt {
                        let end = RouteEnd::Halt { depth: true };
                        return done(end, idx, retry, loops, false, reason);
                    }
                    continue;
                }
                return done(RouteEnd::Spawn, idx, retry, loops, false, reason);
            }
            Target::Complete => return done(RouteEnd::Complete, idx, retry, loops, false, reason),
            Target::Escalate => return done(RouteEnd::Escalate, idx, retry, loops, false, reason),
            Target::Halt => {
                let end = RouteEnd::Halt { depth: false };
                return done(end, idx, retry, loops, false, reason);
            }
        }
    }
    None
}

/// Whether an automatic answer may pick `choice` at a Lite wait of `kind`,
/// raised for `reason_code`, with the run at `at` in `wf`:
/// [`auto_may_choose`], and nothing the flow's route makes a spent limit's.
/// The route is read as [`Engine::route`] reads it ([`resolve_route`]):
///
/// - **a round past `max_loops`**: a route that ends up at the same or an
///   earlier stage (directly, through a retry fallback, or through a fan-out's
///   `on_depth_limit`), whatever the choice (`request_changes`, a question's
///   `answer`, `skip` or `needs-human`), once the run has used its loops;
/// - **an attempt past `max_retries`**: a route that ends in another attempt
///   at the stage (`request_changes` on a stage whose `on_fail` is `retry`),
///   once the stage's retry count has reached its budget. Within it, the
///   attempt adds to the count, as #129's automatic retry does.
/// - **an end of the run**: a route that halts, or an escalation that ends
///   the run (v1, where `escalate` is terminal; on v2 it is a wait), as
///   `abort` is;
/// - **finishing with known open findings**: a route to `complete` from a
///   wait that stands for them ([`has_open_findings`]).
///
/// Within those budgets the choice stays automatic (#125), and so does a
/// route to `complete` from any other wait.
/// [`Engine::respond`] checks this before it records anything; the flow
/// runner asks it too, with what it can see of the run.
pub fn auto_may_answer(
    wf: &CompiledWorkflow,
    at: WaitPlace,
    kind: HumanWaitKind,
    reason_code: &str,
    choice: &str,
) -> bool {
    if !auto_may_choose(kind, reason_code, choice) {
        return false;
    }
    let Some((target, why)) = choice_target(wf, at.stage_idx, reason_code, choice) else {
        return true;
    };
    let Some(r) = resolve_route(wf, at, target, why) else {
        // The engine refuses a route that does not settle anyway.
        return true;
    };
    // In u16: a u8 sum would stop at 255 and never pass a `max_loops` of 255.
    let past_loops = r.loops > 0
        && u16::from(at.loop_count) + u16::from(r.loops) > u16::from(wf.limits.max_loops);
    let past_retries = r.retried
        && wf
            .stages
            .get(r.stage_idx as usize)
            .is_some_and(|s| r.retry_count.saturating_sub(1) >= s.max_retries);
    // Ending the run is the person's, as `abort` is: a route that halts, or
    // an escalation that ends the run (v1; on v2 it is a wait).
    let ends_run = match r.end {
        RouteEnd::Halt { .. } => true,
        RouteEnd::Escalate => !at.is_v2,
        _ => false,
    };
    let completes_with_open_findings =
        r.end == RouteEnd::Complete && has_open_findings(reason_code);
    !(past_loops || past_retries || ends_run || completes_with_open_findings)
}

/// Whether a wait raised for `reason_code` stands for known open findings, so
/// that finishing the work from it (a route to `complete`) is the person's:
/// a review with no approval (`review_approval_unknown`), a change that
/// still fails its done checks (`done_checks_failed`), or one no longer
/// verified (`change_unverified`).
fn has_open_findings(reason_code: &str) -> bool {
    matches!(
        reason_code,
        "review_approval_unknown" | DONE_CHECKS_FAILED | CHANGE_UNVERIFIED
    )
}

/// What answering a pack wait with `choice` does to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitAnswer {
    /// Move to another stage (the flow's route for this choice).
    Route(Target, &'static str),
    /// End the run.
    Abort,
    /// Carry out the action the wait asked approval for.
    RunAction,
    /// Give the same stage a fresh attempt.
    Reissue,
}

/// The one place a wait answer is read: [`Engine::respond`] both checks who
/// may give it and carries it out from this. An answer approves an action
/// when the wait is an action approval (its stored `kind`) and the choice is
/// neither routed by the flow (`choice_target`, e.g. `deny` to `on_denied`)
/// nor `abort`: it is the answer that lets the Desktop perform the action.
fn classify_answer(
    wf: &CompiledWorkflow,
    stage_idx: u16,
    pw: &PendingWait,
    choice: &str,
) -> WaitAnswer {
    if choice == "abort" {
        return WaitAnswer::Abort;
    }
    if let Some((target, why)) = choice_target(wf, stage_idx, &pw.reason_code, choice) {
        return WaitAnswer::Route(target, why);
    }
    if pw.kind == HumanWaitKind::ActionApproval {
        WaitAnswer::RunAction
    } else {
        WaitAnswer::Reissue
    }
}

/// Classify a deliver-stage receipt by its single per-action outcome.
///
/// `done` → `Pass`, `needs_approval` → `ActionNeedsApproval` (human wait),
/// `denied` → `DeliveryDenied` (the stage's `on_denied` fallback). A missing
/// outcome, a different `action_key`, or a failed step is a failed attempt.
/// `needs_revision` is `Revise` on a stage that follows `on_revise` for it
/// (engine 7, [`CompiledStage::revises_delivery`]), a failed attempt on any other.
fn classify_delivery(stage: &CompiledStage, r: &StepReceipt) -> Outcome {
    if r.status == ReceiptStatus::Failed && r.notes.as_deref() == Some(PREMERGE_FAILED) {
        return Outcome::ChecksFailed;
    }
    if r.status == ReceiptStatus::NeedsRevision && stage.revises_delivery {
        return Outcome::Revise;
    }
    if matches!(
        r.status,
        ReceiptStatus::Failed | ReceiptStatus::NeedsRevision
    ) {
        return Outcome::Fail;
    }
    let Some(action) = stage.delivery_action else {
        return Outcome::Fail;
    };
    let Some(outcome) = r.action_outcome else {
        // No outcome reported: a blocked step pauses, anything else failed.
        return if r.status == ReceiptStatus::Blocked {
            Outcome::Blocked
        } else {
            Outcome::Fail
        };
    };
    // An outcome without a key, or for another action, is a failed attempt.
    if r.action_key.as_deref() != Some(action.action_key()) {
        return Outcome::Fail;
    }
    match outcome {
        ActionOutcome::Done => Outcome::Pass,
        ActionOutcome::NeedsApproval => Outcome::ActionNeedsApproval,
        ActionOutcome::Denied => Outcome::DeliveryDenied,
        // Refused before it gets here ([`refuse_catalog_only_fields`]); never
        // a delivery all the same.
        ActionOutcome::NothingToDo => Outcome::Fail,
    }
}

/// Drop every approval the person gave a deliver stage of `wf` (ledger
/// entries `<stage_id>:approve`, with or without an answer): it was given for
/// content that is no longer the change, so a later delivery asks again.
fn forget_delivery_approvals(wf: &CompiledWorkflow, c: &mut RunClaims) {
    let approval = |entry: &str| {
        wf.stages
            .iter()
            .filter(|s| s.kind == StageKind::Deliver)
            .any(|s| {
                entry
                    .strip_prefix(s.stage_id.as_str())
                    .and_then(|rest| rest.strip_prefix(":approve"))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
            })
    };
    c.user_decisions.retain(|e| !approval(e));
}

/// Replace the outcome/pause flags while keeping the negotiated protocol bit.
fn set_flags(c: &mut RunClaims, flags: u8) {
    c.flags = (c.flags & FLAG_PROTOCOL_V2) | flags;
}

/// Checks among `build`, `lint`, `typecheck` that `stage` asks for and accepts
/// in `checks_absent` when a project does not define them. `lint` only where the
/// stage requires `lint_pass`: elsewhere its result decides nothing.
pub fn stage_accepts_checks_absent(
    stage: &CompiledStage,
) -> Vec<tamma_brain_protocol::AbsentCheck> {
    use tamma_brain_protocol::{AbsentCheck, ExactCall};
    let mut out = Vec::new();
    for call in &stage.exact_calls {
        if let ExactCall::VerifyGate {
            required_checks, ..
        } = call
        {
            for name in required_checks {
                if let Some(check) = AbsentCheck::from_check_name(name) {
                    let decides = check != AbsentCheck::Lint || stage.requires.lint_pass;
                    if decides && !out.contains(&check) {
                        out.push(check);
                    }
                }
            }
        }
    }
    if stage.requires.lint_pass && !out.contains(&AbsentCheck::Lint) {
        out.push(AbsentCheck::Lint);
    }
    out
}

/// Absent-check names both announced on the issued step and accepted on `r`.
/// A contradictory lint report (`lint_passed: Some(true)` with announced `lint`
/// absent) returns `lint` alone, so the next brief can name the contradiction;
/// `lint` is left out when `lint_passed: Some(false)`.
pub fn accepted_checks_absent(
    issued_accepts: &[tamma_brain_protocol::AbsentCheck],
    r: &StepReceipt,
) -> Vec<tamma_brain_protocol::AbsentCheck> {
    use tamma_brain_protocol::AbsentCheck;
    if issued_accepts.is_empty() || r.checks_absent.is_empty() {
        return Vec::new();
    }
    let mut accepted = Vec::new();
    for check in &r.checks_absent {
        if issued_accepts.contains(check) && !accepted.contains(check) {
            accepted.push(*check);
        }
    }
    if accepted.contains(&AbsentCheck::Lint) {
        match r.lint_passed {
            Some(true) => return vec![AbsentCheck::Lint],
            Some(false) => accepted.retain(|c| *c != AbsentCheck::Lint),
            None => {}
        }
    }
    accepted
}

/// Classify a receipt against a (non fan-out) stage's requirements.
///
/// `v2` selects the v2 review rule: a missing `review_approved` pauses for an
/// explicit human decision. v1 runs keep the original rule (missing = failed
/// attempt, retried within the stage budget), since Desktop v0.1.x sends `None`
/// when no reviewer reported a verdict.
pub fn classify(stage: &CompiledStage, r: &StepReceipt, v2: bool) -> Outcome {
    classify_with_accepts(stage, r, v2, &stage_accepts_checks_absent(stage))
}

/// Classify a receipt using the absent-check names actually announced when the
/// step was issued.
pub fn classify_with_accepts(
    stage: &CompiledStage,
    r: &StepReceipt,
    v2: bool,
    issued_accepts: &[tamma_brain_protocol::AbsentCheck],
) -> Outcome {
    if stage.kind == StageKind::Deliver {
        return classify_delivery(stage, r);
    }
    let revise_or_fail = if stage.on_revise.is_some() {
        Outcome::Revise
    } else {
        Outcome::Fail
    };
    match r.status {
        ReceiptStatus::Blocked => Outcome::Blocked,
        ReceiptStatus::Failed => Outcome::Fail,
        ReceiptStatus::NeedsRevision => revise_or_fail,
        ReceiptStatus::Succeeded => {
            let req = &stage.requires;
            if req.tests_pass && r.tests_passed != Some(true) {
                return Outcome::Fail;
            }
            if req.lint_pass {
                let lint_absent = issued_accepts.contains(&tamma_brain_protocol::AbsentCheck::Lint)
                    && r.checks_absent
                        .contains(&tamma_brain_protocol::AbsentCheck::Lint);
                // Exactly one of the two: passed, or absent as the step allows.
                let lint_ok = match r.lint_passed {
                    Some(true) => !lint_absent,
                    Some(false) => false,
                    None => lint_absent,
                };
                if !lint_ok {
                    return Outcome::Fail;
                }
            }
            if !req.documents.iter().all(|k| {
                let aliases = req
                    .document_aliases
                    .get(k)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                r.documents.iter().any(|d| d.kind.satisfies(*k, aliases))
            }) {
                return Outcome::Fail;
            }
            if stage.kind == StageKind::Review {
                return match r.review_approval() {
                    ReviewApproval::Approved => Outcome::Pass,
                    ReviewApproval::ChangesRequested => revise_or_fail,
                    ReviewApproval::Unknown if v2 => Outcome::ReviewApprovalUnknown,
                    ReviewApproval::Unknown => Outcome::Fail,
                };
            }
            if r.triage.and_then(|t| t.clarity) == Some(TriageClarity::Ambiguous) {
                return revise_or_fail;
            }
            Outcome::Pass
        }
    }
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    let mut h = hex::encode(bytes);
    h.truncate(n);
    h
}

impl Engine {
    pub fn new(
        registry: Arc<PlaybookRegistry>,
        tokens: TokenCodec,
        watermark: Watermarker,
    ) -> Self {
        Self {
            registry,
            tokens: Arc::new(tokens),
            watermark: Arc::new(watermark),
            prompts: Arc::default(),
        }
    }

    /// The same engine, whose steps send `prompts`.
    pub fn with_prompts(&self, prompts: Arc<PromptTexts>) -> Self {
        Self {
            registry: self.registry.clone(),
            tokens: self.tokens.clone(),
            watermark: self.watermark.clone(),
            prompts,
        }
    }

    /// The stage prompt texts this engine's steps send.
    pub fn prompts(&self) -> &Arc<PromptTexts> {
        &self.prompts
    }

    /// Whether every prompt a new run of `wf` can need is here and within
    /// bounds: otherwise the flow is not offered ([`CoreError::NotAvailable`]).
    pub fn prompts_ready(&self, pack: &CompiledPack, wf: &CompiledWorkflow) -> CoreResult<()> {
        if self.prompts.ready_for(pack, &wf.workflow_id) {
            Ok(())
        } else {
            Err(crate::stage_prompt::unavailable())
        }
    }

    /// Stage id the run's token currently points at (empty if its pinned
    /// pack or stage is no longer known).
    pub fn stage_id_of(&self, claims: &RunClaims) -> String {
        self.registry
            .resolve_pinned(
                &claims.pack_version,
                &claims.workflow_id,
                &claims.workflow_version,
            )
            .ok()
            .and_then(|(_, wf)| {
                wf.stages
                    .get(claims.stage_idx as usize)
                    .map(|s| s.stage_id.clone())
            })
            .unwrap_or_default()
    }

    pub fn registry(&self) -> &Arc<PlaybookRegistry> {
        &self.registry
    }

    pub fn watermarker(&self) -> &Watermarker {
        &self.watermark
    }

    pub fn tokens(&self) -> &TokenCodec {
        &self.tokens
    }

    /// The run id of the Elsa child `instance` of `parent`
    /// ([`Watermarker::child_run_id`]): stable across run-token key
    /// rotations.
    pub fn child_run_id(&self, parent: &uuid::Uuid, instance: &str) -> uuid::Uuid {
        self.watermark.child_run_id(parent, instance)
    }

    // -----------------------------------------------------------------------
    // Start
    // -----------------------------------------------------------------------

    pub fn start_run(
        &self,
        auth: &AuthContext,
        req: &StartRunRequest,
        now_ms: u64,
    ) -> CoreResult<StartRunResponse> {
        let pv = parse_protocol_version(req.protocol_version.as_deref(), None)?;
        self.start_run_with_protocol(auth, req, pv, now_ms)
    }

    pub fn start_run_with_protocol(
        &self,
        auth: &AuthContext,
        req: &StartRunRequest,
        protocol_version: u8,
        now_ms: u64,
    ) -> CoreResult<StartRunResponse> {
        if !is_valid_id(&req.workflow_id) {
            return Err(CoreError::BadRequest("invalid workflow_id".into()));
        }
        require_current_client(req)?;
        // Tamma engine 22: no pack flow starts from a measured failure.
        if req.measured_failure.is_some() {
            return Err(CoreError::BadRequest(
                tamma_brain_protocol::CELL_ERROR_UNEXPECTED_MEASURED_FAILURE.into(),
            ));
        }
        let issue = compact_issue(&req.issue)?;
        let (pack, wf) = self.registry.resolve_new_for_protocol(
            &auth.tenant_id,
            &req.workflow_id,
            protocol_version,
        )?;
        new_run_allowed(&pack, &wf, req.capabilities.as_deref())?;
        // Every prompt it can need is here before anything starts.
        self.prompts_ready(&pack, &wf)?;
        let run_id = Uuid::new_v4();
        let mut claims = RunClaims {
            run_id,
            tenant_id: auth.tenant_id.clone(),
            seat_id: auth.seat_id.clone(),
            device_id: auth.device_id.clone(),
            workflow_id: wf.workflow_id.clone(),
            workflow_version: wf.version.clone(),
            pack_version: pack.version_tag.clone(),
            stage_idx: wf.entry,
            step_seq: 1,
            retry_count: 0,
            loop_count: 0,
            total_steps: 0,
            flags: if protocol_version >= 2 {
                FLAG_PROTOCOL_V2
            } else {
                0
            },
            prev_receipt_hash: genesis(&run_id),
            parent_run_id: None,
            root_run_id: None,
            depth: 0,
            pending_children: Vec::new(),
            pending_child_instances: Vec::new(),
            pending_child_spawns: Vec::new(),
            run_started_ms: now_ms,
            issued_at_ms: now_ms,
            expires_at_ms: step_expiry(&wf, now_ms),
            issue,
            pool: auth.pool,
            cell_id: None,
            cell: None,
            pending_wait: None,
            user_decisions: Vec::new(),
            optional_max_turns: tamma_brain_protocol::client_accepts_optional_max_turns(
                req.capabilities.as_deref(),
            ),
            protocol_v3: protocol_version >= 3,
            ran_stages: 0,
            tracks_ran: wf.has_forward_reads(),
            sealed_capabilities: 0,
            continued_at_ms: 0,
            step_accepts_checks_absent: Vec::new(),
        };
        let directive = self.compile_directive(&pack, &wf, &claims, None, &[], None, now_ms)?;
        claims.step_accepts_checks_absent = directive.extras.accepts_checks_absent.clone();
        mark_ran(&wf, &mut claims);
        Ok(StartRunResponse {
            run_context: None,
            protocol_version: claims.protocol_version().into(),
            run_id: run_id.to_string(),
            pack_version: pack.version_tag.clone(),
            workflow_version: wf.version.clone(),
            run_token: self.tokens.seal(&claims)?,
            directive,
            delivers_changes: Some(wf.delivers_changes()),
        })
    }

    /// Open a run token and check it is bound to the caller's seat + device.
    ///
    /// Single-step tokens enforce `expires_at_ms` (clients recover expired step
    /// tokens via `POST /v1/workflows/respond { resume_state }`). Stateless
    /// pack/Lite tokens are also bounded by `DEFAULT_HIGH_WATER_TTL_MS` from
    /// `issued_at_ms` so a consumed or pre-cancel token can never replay after
    /// its high-water mark is evicted.
    pub fn open_bound(
        &self,
        auth: &AuthContext,
        sealed: &str,
        now_ms: u64,
    ) -> CoreResult<RunClaims> {
        let c = self.open_bound_unchecked_expiry(auth, sealed)?;
        Self::check_step_expiry(&c, now_ms)?;
        Ok(c)
    }

    /// The expiry [`Self::open_bound`] enforces, for a token opened with
    /// [`Self::open_bound_unchecked_expiry`]: a request served from the
    /// idempotency cache (within its replay window) skips it, and every
    /// other request must pass it.
    ///
    /// For full (cell) runs (`c.cell.is_some()`), the step token's age does
    /// not refuse the request: the cell's bookmark, the gateway's kept
    /// position (until the root run ends), and the terminal record (retained
    /// for 7 days after the root run ends) hold the run's state. Lite runs
    /// (`c.cell.is_none()`) keep their expiry rules unchanged.
    pub fn check_step_expiry(c: &RunClaims, now_ms: u64) -> CoreResult<()> {
        if c.cell.is_some() {
            return Ok(());
        }
        if !c.is_terminal()
            && now_ms
                >= c.issued_at_ms
                    .saturating_add(crate::store::DEFAULT_HIGH_WATER_TTL_MS)
        {
            return Err(CoreError::RunTokenExpired);
        }
        let exempt_expiry =
            c.expires_at_ms == 0 || !c.pending_children.is_empty() || c.is_awaiting_human();
        if !exempt_expiry && now_ms >= c.expires_at_ms {
            return Err(CoreError::RunTokenExpired);
        }
        Ok(())
    }

    /// Open a run token and verify its pool, seat, and device binding without
    /// enforcing the idle expiry window. Callers MUST enforce
    /// [`Self::check_resume_expiry`] for any request that is not served from the
    /// idempotency cache.
    pub fn open_bound_unchecked_expiry(
        &self,
        auth: &AuthContext,
        sealed: &str,
    ) -> CoreResult<RunClaims> {
        let c = self.tokens.open_unchecked_expiry(sealed)?;
        c.require_known_root()?;
        Self::check_binding(auth, &c)?;
        Ok(c)
    }

    /// Enforce the stateless idle expiry window for a resume token opened with
    /// [`Self::open_bound_unchecked_expiry`].
    pub fn check_resume_expiry(c: &RunClaims, now_ms: u64, max_idle_ms: u64) -> CoreResult<()> {
        if c.cell.is_none() && !c.is_terminal() {
            let window = if max_idle_ms == 0 {
                crate::store::DEFAULT_HIGH_WATER_TTL_MS
            } else {
                max_idle_ms.min(crate::store::DEFAULT_HIGH_WATER_TTL_MS)
            };
            if now_ms >= c.issued_at_ms.saturating_add(window) {
                return Err(CoreError::RunTokenExpired);
            }
        }
        Ok(())
    }

    /// Open a run token for `respond`, `events`, or `cancel`.
    ///
    /// For stateless pack/Lite runs (`cell.is_none()`), non-terminal tokens
    /// are accepted within `max_idle_ms` (capped at `DEFAULT_HIGH_WATER_TTL_MS`)
    /// from `issued_at_ms` so a pre-cancel or already-consumed token can never
    /// revive a run after its high-water mark is evicted. Active runs refresh
    /// `issued_at_ms` on every step, wait, or resume, so work continues
    /// unboundedly without any total run TTL.
    pub fn open_bound_for_resume(
        &self,
        auth: &AuthContext,
        sealed: &str,
        now_ms: u64,
        max_idle_ms: u64,
    ) -> CoreResult<RunClaims> {
        let c = self.open_bound_unchecked_expiry(auth, sealed)?;
        Self::check_resume_expiry(&c, now_ms, max_idle_ms)?;
        Ok(c)
    }

    /// The token of a run's head, for its seat on any of its computers.
    /// Another tenant, seat or pool gets what a run that does not exist gets.
    pub fn open_for_seat(&self, auth: &AuthContext, sealed: &str) -> CoreResult<RunClaims> {
        // One that cannot be opened (a key that is gone) says nothing of the
        // caller's own token.
        let c = self
            .tokens
            .open_unchecked_expiry(sealed)
            .map_err(|_| CoreError::UnknownInstance)?;
        c.require_known_root()?;
        let owns = c.pool == auth.pool
            && (ct_eq(c.tenant_id.as_bytes(), auth.tenant_id.as_bytes())
                & ct_eq(c.seat_id.as_bytes(), auth.seat_id.as_bytes()));
        if owns {
            Ok(c)
        } else {
            Err(CoreError::UnknownInstance)
        }
    }

    fn check_binding(auth: &AuthContext, c: &RunClaims) -> CoreResult<()> {
        // Pin-on-start: the sealed pool is authentic, so a mismatch is a
        // cross-surface resume attempt and is refused before anything else.
        if c.pool != auth.pool {
            return Err(CoreError::PoolMismatch);
        }
        let bound = ct_eq(c.tenant_id.as_bytes(), auth.tenant_id.as_bytes())
            & ct_eq(c.seat_id.as_bytes(), auth.seat_id.as_bytes())
            & ct_eq(c.device_id.as_bytes(), auth.device_id.as_bytes());
        if !bound {
            return Err(CoreError::Forbidden(
                "run token is bound to another seat or device",
            ));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Advance
    // -----------------------------------------------------------------------

    pub fn advance(
        &self,
        claims: RunClaims,
        req: &NextStepRequest,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::Conflict("run already finished"));
        }
        if claims.is_awaiting_human() {
            return Err(CoreError::Conflict(
                "run is awaiting human response; call /v1/workflows/respond",
            ));
        }
        if req.step_seq != claims.step_seq {
            return Err(CoreError::StaleStep);
        }
        let (pack, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        let stage = wf
            .stages
            .get(claims.stage_idx as usize)
            .ok_or(CoreError::InvalidRunToken)?;
        if !ct_eq(req.stage_id.as_bytes(), stage.stage_id.as_bytes()) {
            return Err(CoreError::StaleStep);
        }
        validate_receipt(&req.receipt)?;
        refuse_catalog_only_fields(&req.receipt, stage.prompt.is_some())?;
        check_receipt_fields(&claims.workflow_id, &req.stage_id, &req.receipt)
            .map_err(|m| CoreError::BadRequest(m.into()))?;

        let canonical =
            serde_json::to_vec(&req.receipt).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut next = claims.clone();
        next.prev_receipt_hash = sha256(&[&claims.prev_receipt_hash, &canonical]);
        next.total_steps = claims.total_steps.saturating_add(1);
        next.step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        next.pending_children.clear();
        next.step_accepts_checks_absent.clear();
        next.issued_at_ms = now_ms;

        let prior_absent = accepted_checks_absent(&claims.step_accepts_checks_absent, &req.receipt);
        let outcome = if stage.kind == StageKind::Fanout {
            self.fan_in(&claims, stage, &req.receipt, now_ms)?
        } else {
            if !req.receipt.child_summaries.is_empty() {
                return Err(CoreError::BadRequest(
                    "child_summaries are only valid at fan-in".into(),
                ));
            }
            if stage.kind != StageKind::Deliver && req.receipt.action_outcome.is_some() {
                return Err(CoreError::BadRequest(
                    "action_outcome is only valid at a deliver stage".into(),
                ));
            }
            classify_with_accepts(
                stage,
                &req.receipt,
                claims.is_v2(),
                &claims.step_accepts_checks_absent,
            )
        };
        let (target, reason) = match outcome {
            Outcome::Pass
                if claims.workflow_id == LITE_TRIAGE_WORKFLOW_ID
                    && stage.stage_id == "ambiguity.ask"
                    && claims.is_v2() =>
            {
                (Target::Escalate, "clarifying_questions")
            }
            Outcome::Pass => (stage.on_pass, "stage_passed"),
            Outcome::Fail => (stage.on_fail, "stage_failed"),
            // A delivery whose change must be checked again (engine 7): back
            // through the flow's own stages, never with an approval given for
            // the earlier content, while the run's loop budget lasts.
            Outcome::Revise if stage.kind == StageKind::Deliver => {
                forget_delivery_approvals(&wf, &mut next);
                // The compiler allows only a goto back to an earlier,
                // non-deliver stage here, so every round is a loop.
                match stage.on_revise {
                    Some(t @ Target::Goto(_)) if claims.loop_count < wf.limits.max_loops => {
                        (t, "revision_requested")
                    }
                    Some(Target::Goto(_)) => (Target::Escalate, CHANGE_UNVERIFIED),
                    _ => {
                        return Err(CoreError::Internal(
                            "deliver stage revises without a goto".into(),
                        ))
                    }
                }
            }
            Outcome::Revise => (
                stage.on_revise.unwrap_or(stage.on_fail),
                "revision_requested",
            ),
            Outcome::Blocked => (Target::Escalate, "blocked"),
            Outcome::ReviewApprovalUnknown => (Target::Escalate, "review_approval_unknown"),
            Outcome::ActionNeedsApproval => (Target::Escalate, "action_needs_approval"),
            Outcome::DeliveryDenied => (stage.on_denied, "delivery_denied"),
            // Back to repair, like a failed verification, while the run's loop budget lasts
            // (each round is a backward loop); then the person decides.
            Outcome::ChecksFailed => match checks_failed_target(&wf, claims.stage_idx) {
                Some(t) if claims.loop_count < wf.limits.max_loops => (t, DONE_CHECKS_FAILED),
                Some(_) => (Target::Escalate, DONE_CHECKS_FAILED),
                None => (stage.on_fail, "stage_failed"),
            },
        };
        self.route(
            &pack,
            &wf,
            next,
            target,
            reason,
            Some(&req.receipt),
            &prior_absent,
            now_ms,
        )
    }

    // -----------------------------------------------------------------------
    // Respond / Resume (human waits, suspended, interrupted)
    // -----------------------------------------------------------------------

    pub fn respond(
        &self,
        claims: RunClaims,
        req: &RespondRequest,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::Conflict("run already finished"));
        }
        // v1 runs never hold a human wait, so only `resume_state` applies to
        // them (as on Elsa cells): an expired resume halts with `run_expired`.
        let bad = |m: &str| CoreError::BadRequest(m.to_string());
        if req
            .answer
            .as_deref()
            .is_some_and(|a| a.chars().count() > L::MAX_ANSWER_CHARS)
        {
            return Err(bad("answer too long"));
        }
        let id_ok = |v: &Option<String>| {
            v.as_deref()
                .map_or(true, |x| !x.is_empty() && x.len() <= L::MAX_ID_CHARS)
        };
        if !id_ok(&req.wait_id) || !id_ok(&req.choice) {
            return Err(bad("invalid wait_id or choice"));
        }
        if req.resume_state.is_some() && (req.wait_id.is_some() || req.choice.is_some()) {
            return Err(bad(
                "resume_state cannot be combined with wait_id or choice",
            ));
        }
        // Lite has no clean-up of quiet runs to hold back.
        if req.step_waits_for_person.is_some() {
            return Err(bad("step_waits_for_person is for runs on the full Brain"));
        }
        // Tamma #803: a reason the client could not show a wait stands in
        // for the choice. No pack wait has a text to fill or questions to
        // show, so it is refused with the cell's code for such a wait.
        if req.reason_code.is_some() {
            if req.choice.is_some() || req.answer.is_some() || req.resume_state.is_some() {
                return Err(bad(
                    "reason_code is sent instead of choice, never with choice, answer or resume_state",
                ));
            }
            return Err(bad(tamma_brain_protocol::CELL_ERROR_UNEXPECTED_REASON_CODE));
        }
        let (pack, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        let stage = wf
            .stages
            .get(claims.stage_idx as usize)
            .ok_or(CoreError::InvalidRunToken)?;

        let canonical = serde_json::to_vec(req).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut next = claims.clone();
        next.prev_receipt_hash = sha256(&[&claims.prev_receipt_hash, &canonical]);
        next.total_steps = claims.total_steps.saturating_add(1);
        next.step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        next.issued_at_ms = now_ms;

        // Case 1: answering the active human wait.
        if let Some(pw) = claims
            .pending_wait
            .clone()
            .filter(|_| claims.is_awaiting_human())
        {
            // A resume at a wait (the Desktop after a restart) is a read: it
            // takes no step and moves nothing. It gets the same wait again,
            // under the same `wait_id` and `step_seq`, rebuilt from the token
            // and the pinned stage, so Lite keeps no run state at rest.
            if req.resume_state.is_some() {
                return self.reshow_wait(&claims, &wf, &pw);
            }
            let wait_id = req
                .wait_id
                .as_deref()
                .ok_or_else(|| bad("wait_id is required"))?;
            if !ct_eq(wait_id.as_bytes(), pw.wait_id.as_bytes()) {
                return Err(CoreError::StaleStep);
            }
            let choice = req
                .choice
                .as_deref()
                .ok_or_else(|| bad("choice is required"))?;
            if !pw.options.iter().any(|o| o == choice) {
                return Err(bad("choice is not an option of this wait"));
            }
            let answer = classify_answer(&wf, claims.stage_idx, &pw, choice);
            // A safety floor for every run and pack ([`auto_may_answer`]).
            // These are the person's, never `auto`'s:
            // - the floor ([`auto_may_choose`]): approving, declining,
            //   falling back, `abort`, and the extra round `reverify` gives;
            // - sending the run round past `max_loops`;
            // - another attempt at a stage past its `max_retries`;
            // - ending the run: a route that halts (a fan-out's depth limit
            //   too), or an escalation that ends it (v1);
            // - completing the run from a wait that stands for open findings.
            // Checked before anything is recorded: a refused answer changes
            // nothing.
            // If Lite ever serves desktop-coding or desktop-debug, it must honour `orchestrator: true` per option, as the cells do: the Orchestrator answers their approvals with `auto`.
            if req.answered_by == Some(AnsweredBy::Auto)
                && !auto_may_answer(
                    &wf,
                    WaitPlace::of(&claims),
                    pw.kind,
                    &pw.reason_code,
                    choice,
                )
            {
                return Err(bad(tamma_brain_protocol::CELL_ERROR_APPROVAL_REQUIRES_USER));
            }
            check_direction_answer(
                &claims.workflow_id,
                Some(choice),
                req.answered_by,
                req.answer.as_deref(),
            )?;
            // An automatic retry / resume at a wait not raised because a
            // limit is spent keeps the stage's retry count (#125): it adds to
            // it as a failed attempt does, and gets an attempt only while the
            // count is below `max_retries`. Past it (as a stage with no
            // non-terminal fallback can be, after failed attempts) it grants
            // nothing and the person decides (`retries_exhausted`).
            let auto_reissue = answer == WaitAnswer::Reissue
                && req.answered_by == Some(AnsweredBy::Auto)
                && !matches!(
                    pw.reason_code.as_str(),
                    "retries_exhausted" | "loop_budget_exhausted"
                );
            let auto_spent = auto_reissue && claims.retry_count >= stage.max_retries;
            let entry = match req
                .answer
                .as_deref()
                .filter(|a| answer_may_cross(&claims.workflow_id, Some(choice), a))
                .map(|a| sanitize_line(a, 200))
            {
                Some(ans) if !ans.is_empty() => format!("{}:{choice}: {ans}", stage.stage_id),
                _ => format!("{}:{choice}", stage.stage_id),
            };
            // Only an answer that is carried out goes into the brief.
            if !auto_spent {
                push_bounded(&mut next.user_decisions, entry);
            }
            set_flags(&mut next, 0);
            next.pending_wait = None;

            return match answer {
                WaitAnswer::Route(target, why) => {
                    self.route(&pack, &wf, next, target, why, None, &[], now_ms)
                }
                WaitAnswer::Abort => {
                    self.terminal(next, &wf, FLAG_ESCALATED, "aborted_by_human", now_ms)
                }
                // Approved: re-issue the deliver step. The approval is recorded in
                // the brief's human guidance; the Desktop now performs the action.
                WaitAnswer::RunAction => {
                    next.retry_count = 0;
                    self.execute(&pack, &wf, next, None, &[], None, now_ms)
                }
                // The budget is spent: the person decides. The run waits; it
                // does not end.
                WaitAnswer::Reissue if auto_spent => {
                    self.await_human(next, &wf, "retries_exhausted", now_ms)
                }
                // Another attempt within the budget, counted.
                WaitAnswer::Reissue if auto_reissue => {
                    next.retry_count = next.retry_count.saturating_add(1);
                    self.reissue(&pack, &wf, stage, next, now_ms)
                }
                WaitAnswer::Reissue => {
                    // A person's retry / resume (or one at a spent limit's
                    // wait): a fresh attempt at the stage.
                    next.retry_count = 0;
                    if pw.reason_code == "loop_budget_exhausted" {
                        next.loop_count = next.loop_count.saturating_sub(1);
                    }
                    self.reissue(&pack, &wf, stage, next, now_ms)
                }
            };
        }

        // Case 2: resuming a client-side suspended or interrupted run within
        // its bounded window.
        if req.resume_state.is_none() {
            return Err(CoreError::Conflict(
                "run is not awaiting a human answer; send resume_state to resume a suspended or interrupted run",
            ));
        }
        // `resume_state` is a client claim the stateless pack engine cannot
        // verify, so it is limited to what a suspended or interrupted run can
        // be: a single in-progress step. A run parked at fan-in waits for child
        // completion receipts instead. Each resume re-issues the step and
        // renews its step expiry; unfinished runs never halt on a time or step
        // budget.
        if !claims.pending_children.is_empty() {
            return Err(CoreError::Conflict(
                "run is waiting for child runs; send their completion receipts",
            ));
        }
        // v1 briefs never carried human guidance; keeping v1 tokens free of the
        // v3 section also keeps them readable by older gateways.
        if let Some(ans) = req
            .answer
            .as_deref()
            .filter(|a| claims.is_v2() && answer_may_cross(&claims.workflow_id, None, a))
            .map(|a| sanitize_line(a, 200))
        {
            if !ans.is_empty() {
                push_bounded(
                    &mut next.user_decisions,
                    format!("{}:resume: {ans}", stage.stage_id),
                );
            }
        }
        self.reissue(&pack, &wf, stage, next, now_ms)
    }

    /// Explicitly cancel a non-terminal run (root or child), whether in-flight,
    /// awaiting human input, suspended, or waiting for child runs.
    pub fn cancel(&self, claims: RunClaims, now_ms: u64) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::InstanceFinished);
        }
        let (_, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        let mut next = claims.clone();
        next.step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        next.total_steps = claims.total_steps.saturating_add(1);
        next.pending_children.clear();
        next.pending_wait = None;
        next.issued_at_ms = now_ms;
        let code = if next.is_v2() {
            HaltCode::Cancelled
        } else {
            HaltCode::PolicyViolation
        };
        self.terminal_halt(
            next,
            &wf,
            code,
            "The request was cancelled by the user.",
            now_ms,
        )
    }

    /// Where a run stands, given again: its open wait, its step, or the child
    /// runs it waits for. Nothing is advanced: the same `step_seq`, `step_id`
    /// and counts, with a new step expiry. As after a resume, a step's brief
    /// has no part from the receipt before it.
    ///
    /// `children` are the claims of the pending children that are at a step,
    /// and `states` how each unfinished or ended child stands.
    pub fn stand(
        &self,
        claims: RunClaims,
        children: Vec<RunClaims>,
        states: Vec<ChildState>,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        let (pack, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        if let Some(pw) = claims
            .pending_wait
            .clone()
            .filter(|_| claims.is_awaiting_human())
        {
            return self.reshow_wait(&claims, &wf, &pw);
        }
        if claims.pending_children.is_empty() {
            return self.execute(&pack, &wf, claims, None, &[], None, now_ms);
        }
        let stage = wf
            .stages
            .get(claims.stage_idx as usize)
            .ok_or(CoreError::InvalidRunToken)?;
        let mut spawned = Vec::with_capacity(children.len());
        for mut child in children {
            let at = claims
                .pending_children
                .iter()
                .position(|id| *id == child.run_id);
            let sp = at.and_then(|i| stage.spawn.get(i));
            let sp = sp.ok_or(CoreError::InvalidRunToken)?;
            // Children are pinned to the parent's pack version.
            let child_wf = pack
                .workflows
                .get(&child.workflow_id)
                .ok_or(CoreError::InvalidRunToken)?;
            child.expires_at_ms = step_expiry(child_wf, now_ms);
            let directive =
                self.compile_directive(&pack, child_wf, &child, None, &[], None, now_ms)?;
            child.step_accepts_checks_absent = directive.extras.accepts_checks_absent.clone();
            spawned.push(SubWorkflowSpawn {
                child_run_id: child.run_id.to_string(),
                child_run_token: self.tokens.seal(&child)?,
                workflow_id: child.workflow_id.clone(),
                role: sp.role,
                depth: child.depth,
                directive,
                inputs: None,
                reads_stages: None,
                target: None,
            });
        }
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: claims.protocol_version().into(),
                run_token: self.tokens.seal(&claims)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: claims.step_seq,
                    stage_id: stage.stage_id.clone(),
                    await_all: stage.await_all,
                    children: spawned,
                    child_states: Some(states),
                    for_each: None,
                    output: None,
                    count_targets: None,
                }),
            },
            next_stage_id: Some(stage.stage_id.clone()),
            watermark_ids: Vec::new(),
            stored: None,
        })
    }

    /// Re-issue the current stage (execute, or re-spawn for a fan-out).
    fn reissue(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        stage: &CompiledStage,
        next: RunClaims,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if stage.kind == StageKind::Fanout {
            self.spawn(pack, wf, next, now_ms)
        } else {
            self.execute(pack, wf, next, None, &[], None, now_ms)
        }
    }

    /// Follow `target` from the current stage of `next` to a decision.
    #[allow(clippy::too_many_arguments)]
    fn route(
        &self,
        pack: &CompiledPack,
        wf: &Arc<CompiledWorkflow>,
        mut next: RunClaims,
        target: Target,
        reason: &'static str,
        prior: Option<&StepReceipt>,
        prior_checks_absent: &[tamma_brain_protocol::AbsentCheck],
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        let r = resolve_route(wf, WaitPlace::of(&next), target, reason)
            .ok_or_else(|| CoreError::Internal("routing did not converge".into()))?;
        next.loop_count = next.loop_count.saturating_add(r.loops);
        next.stage_idx = r.stage_idx;
        next.retry_count = r.retry_count;
        match r.end {
            RouteEnd::Execute => self.execute(
                pack,
                wf,
                next,
                prior,
                prior_checks_absent,
                Some(r.reason),
                now_ms,
            ),
            RouteEnd::Spawn => self.spawn(pack, wf, next, now_ms),
            RouteEnd::Complete => self.terminal(next, wf, FLAG_COMPLETED, r.reason, now_ms),
            RouteEnd::Escalate if next.is_v2() => self.await_human(next, wf, r.reason, now_ms),
            RouteEnd::Escalate => self.terminal(next, wf, FLAG_ESCALATED, r.reason, now_ms),
            RouteEnd::Halt { depth } => self.terminal_halt(
                next,
                wf,
                HaltCode::PolicyViolation,
                if depth {
                    "maximum workflow depth reached"
                } else {
                    "workflow halted by policy"
                },
                now_ms,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        mut next: RunClaims,
        prior: Option<&StepReceipt>,
        prior_checks_absent: &[tamma_brain_protocol::AbsentCheck],
        transition_reason: Option<&str>,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        next.expires_at_ms = step_expiry(wf, now_ms);
        let directive = self.compile_directive(
            pack,
            wf,
            &next,
            prior,
            prior_checks_absent,
            transition_reason,
            now_ms,
        )?;
        next.step_accepts_checks_absent = directive.extras.accepts_checks_absent.clone();
        mark_ran(wf, &mut next);
        let wm = directive.watermark_id.clone();
        let stage_id = directive.stage_id.clone();
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision: Decision::Execute(directive),
            },
            next_stage_id: Some(stage_id),
            watermark_ids: vec![wm],
            stored: None,
        })
    }

    fn await_human(
        &self,
        mut next: RunClaims,
        wf: &CompiledWorkflow,
        reason: &'static str,
        _now_ms: u64,
    ) -> CoreResult<Advanced> {
        let stage = &wf.stages[next.stage_idx as usize];
        let stage_id = stage.stage_id.clone();
        let wait_id = format!(
            "wait_{}",
            hex_prefix(
                &sha256(&[
                    next.run_id.as_bytes(),
                    &next.step_seq.to_le_bytes(),
                    stage_id.as_bytes(),
                ]),
                16
            )
        );
        // Human waits have no deadline (`expires_at_ms == 0`): work waits until
        // the user responds or explicitly cancels.
        let wait_expires_at_ms = 0;
        let action_key = if reason == "action_needs_approval" {
            stage.delivery_action.map(|a| a.action_key().to_string())
        } else {
            None
        };
        let (kind, question, options) = wait_prompt(stage, reason, action_key.as_deref());
        set_flags(&mut next, FLAG_AWAITING_HUMAN);
        next.step_accepts_checks_absent.clear();
        next.expires_at_ms = wait_expires_at_ms;
        next.pending_wait = Some(PendingWait {
            wait_id: wait_id.clone(),
            kind,
            reason_code: reason.into(),
            action_key: action_key.clone(),
            wait_expires_at_ms,
            options: options.iter().map(|o| o.id.clone()).collect(),
        });
        let directive = wait_directive(
            wait_id,
            next.step_seq,
            stage_id.clone(),
            kind,
            reason.into(),
            question,
            options,
            action_key,
            wait_expires_at_ms,
        );
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision: Decision::AwaitHuman(directive),
            },
            next_stage_id: Some(stage_id),
            watermark_ids: Vec::new(),
            stored: None,
        })
    }

    /// The open wait of `claims`, as `await_human` showed it: same `wait_id`,
    /// `step_seq`, question and options. Nothing is advanced, so the token
    /// sealed here carries the same claims; the caller may answer with the
    /// client's own token instead.
    fn reshow_wait(
        &self,
        claims: &RunClaims,
        wf: &CompiledWorkflow,
        pw: &PendingWait,
    ) -> CoreResult<Advanced> {
        let stage = wf
            .stages
            .get(claims.stage_idx as usize)
            .ok_or(CoreError::InvalidRunToken)?;
        let (_, question, mut options) =
            wait_prompt(stage, &pw.reason_code, pw.action_key.as_deref());
        // The token's options are the ones an answer is checked against, so
        // only those are shown (the same list, from the same pinned stage).
        options.retain(|o| pw.options.contains(&o.id));
        let directive = wait_directive(
            pw.wait_id.clone(),
            claims.step_seq,
            stage.stage_id.clone(),
            pw.kind,
            pw.reason_code.clone(),
            question,
            options,
            pw.action_key.clone(),
            pw.wait_expires_at_ms,
        );
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: claims.protocol_version().into(),
                run_token: self.tokens.seal(claims)?,
                decision: Decision::AwaitHuman(directive),
            },
            next_stage_id: Some(stage.stage_id.clone()),
            watermark_ids: Vec::new(),
            stored: None,
        })
    }

    fn terminal_halt(
        &self,
        next: RunClaims,
        wf: &CompiledWorkflow,
        code: HaltCode,
        message: &str,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        let mut a = self.terminal(next, wf, FLAG_HALTED, "halted", now_ms)?;
        a.response.decision = Decision::Halt(HaltReason {
            code,
            message: message.into(),
            reason_code: None,
            open_actions: Vec::new(),
        });
        Ok(a)
    }

    fn terminal(
        &self,
        mut next: RunClaims,
        wf: &CompiledWorkflow,
        outcome_flag: u8,
        reason: &'static str,
        _now_ms: u64,
    ) -> CoreResult<Advanced> {
        // A run that ends because its last delivery option was denied is a
        // normal finish, reported as `not_delivered` rather than `succeeded`.
        let not_delivered = outcome_flag == FLAG_COMPLETED && reason == "delivery_denied";
        let extra = if not_delivered { FLAG_NOT_DELIVERED } else { 0 };
        set_flags(&mut next, FLAG_TERMINAL | outcome_flag | extra);
        next.step_accepts_checks_absent.clear();
        next.pending_wait = None;
        // Terminal tokens double as child completion proofs and event cursors:
        // never expire them on wall-clock time.
        next.expires_at_ms = 0;
        let stage_id = wf.stages[next.stage_idx as usize].stage_id.clone();
        let decision = match outcome_flag {
            FLAG_COMPLETED => Decision::Complete(RunSummary {
                assumptions: None,
                coding: None,
                fix: None,
                regression_test: None,
                stage_id: None,
                // A pack offers no next flow (Tamma #805).
                next_flow: None,
                assumed: None,
                document: None,
                next_workflow_id: None,
                run_id: next.run_id.to_string(),
                parent_run_id: next.parent_run_id.map(|p| p.to_string()),
                steps_executed: next.total_steps.max(next.step_seq.saturating_sub(1)),
                receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                outcome: next.is_v2().then_some(if not_delivered {
                    RunOutcome::NotDelivered
                } else {
                    RunOutcome::Succeeded
                }),
                // A pack has no undo after a refusal.
                reason_code: None,
            }),
            FLAG_ESCALATED => Decision::Escalate(EscalationDirective {
                stage_id,
                reason_code: reason.into(),
                message: match reason {
                    "retries_exhausted" => "The stage did not succeed within its retry budget.",
                    "loop_budget_exhausted" => "The run exceeded its repair/review loop budget.",
                    DONE_CHECKS_FAILED => "The change still fails its done checks after the repair rounds the run allows.",
                    CHANGE_UNVERIFIED => "The change is no longer verified, and the run has used the rounds it allows to check it again.",
                    "blocked" => "The step reported it is blocked and needs human input.",
                    "review_approval_unknown" => "Review approval is unknown (missing review_approved); explicit approval is required.",
                    "aborted_by_human" => "The request was cancelled by the user.",
                    "max_workflow_depth" => "Sub-workflow depth limit reached.",
                    _ => "Human review required.",
                }
                .into(),
            }),
            _ => Decision::Halt(HaltReason {
                code: HaltCode::PolicyViolation,
                message: "halted".into(),
                reason_code: None,
             open_actions: Vec::new(),
}),
        };
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision,
            },
            next_stage_id: None,
            watermark_ids: Vec::new(),
            stored: None,
        })
    }

    // -----------------------------------------------------------------------
    // Sub-workflows
    // -----------------------------------------------------------------------

    fn spawn(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        mut parent: RunClaims,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        let stage = &wf.stages[parent.stage_idx as usize];
        let child_depth = parent.depth + 1;
        let mut children = Vec::with_capacity(stage.spawn.len());
        let mut ids = Vec::with_capacity(stage.spawn.len());
        let mut watermark_ids = Vec::with_capacity(stage.spawn.len());
        for sp in &stage.spawn {
            // Children are pinned to the parent's pack version.
            let child_wf = pack.workflows.get(&sp.workflow_id).ok_or_else(|| {
                CoreError::Internal("child workflow missing from pinned pack".into())
            })?;
            let child_id = Uuid::new_v4();
            let mut issue = parent.issue.clone();
            issue.title = sanitize_line(
                &format!("{} — {}", parent.issue.title, sp.label),
                L::MAX_TITLE_CHARS,
            );
            let mut child = RunClaims {
                run_id: child_id,
                tenant_id: parent.tenant_id.clone(),
                seat_id: parent.seat_id.clone(),
                device_id: parent.device_id.clone(),
                workflow_id: child_wf.workflow_id.clone(),
                workflow_version: child_wf.version.clone(),
                pack_version: pack.version_tag.clone(),
                stage_idx: child_wf.entry,
                step_seq: 1,
                retry_count: 0,
                loop_count: 0,
                total_steps: 0,
                flags: parent.flags & FLAG_PROTOCOL_V2,
                prev_receipt_hash: genesis(&child_id),
                parent_run_id: Some(parent.run_id),
                root_run_id: (child_depth >= 2).then(|| parent.root_run_id()),
                depth: child_depth,
                pending_children: Vec::new(),
                pending_child_instances: Vec::new(),
                pending_child_spawns: Vec::new(),
                run_started_ms: now_ms,
                issued_at_ms: now_ms,
                expires_at_ms: step_expiry(child_wf, now_ms),
                issue,
                pool: parent.pool,
                cell_id: parent.cell_id.clone(),
                cell: None,
                pending_wait: None,
                user_decisions: Vec::new(),
                optional_max_turns: parent.optional_max_turns,
                protocol_v3: parent.protocol_v3,
                ran_stages: 0,
                tracks_ran: child_wf.has_forward_reads(),
                sealed_capabilities: parent.sealed_capabilities,
                continued_at_ms: parent.continued_at_ms,
                step_accepts_checks_absent: Vec::new(),
            };
            let directive =
                self.compile_directive(pack, child_wf, &child, None, &[], None, now_ms)?;
            child.step_accepts_checks_absent = directive.extras.accepts_checks_absent.clone();
            mark_ran(child_wf, &mut child);
            watermark_ids.push(directive.watermark_id.clone());
            children.push(SubWorkflowSpawn {
                child_run_id: child_id.to_string(),
                child_run_token: self.tokens.seal(&child)?,
                workflow_id: child_wf.workflow_id.clone(),
                role: sp.role,
                depth: child_depth,
                directive,
                inputs: None,
                reads_stages: None,
                target: None,
            });
            ids.push(child_id);
        }
        parent.pending_children = ids;
        parent.step_accepts_checks_absent.clear();
        mark_ran(wf, &mut parent);
        // Parents waiting on long-running children have no expiry deadline.
        parent.expires_at_ms = 0;
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version: parent.protocol_version().into(),
                run_token: self.tokens.seal(&parent)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: parent.step_seq,
                    stage_id: stage.stage_id.clone(),
                    await_all: stage.await_all,
                    children,
                    child_states: None,
                    for_each: None,
                    output: None,
                    count_targets: None,
                }),
            },
            next_stage_id: Some(stage.stage_id.clone()),
            watermark_ids,
            stored: None,
        })
    }

    /// Verify child completion proofs at a fan-out stage.
    fn fan_in(
        &self,
        parent: &RunClaims,
        stage: &CompiledStage,
        r: &StepReceipt,
        now_ms: u64,
    ) -> CoreResult<Outcome> {
        if parent.pending_children.is_empty() {
            return Err(CoreError::Conflict("no child runs pending"));
        }
        let verified = verify_child_proofs(&self.tokens, parent, &r.child_summaries, now_ms)?;
        let all_completed = verified.iter().all(|(_, o)| *o == ChildOutcome::Completed);
        let seen = verified.len();
        if seen == 0 || (stage.await_all && seen != parent.pending_children.len()) {
            return Err(CoreError::Conflict(
                "awaiting child run completion receipts",
            ));
        }
        Ok(if all_completed {
            Outcome::Pass
        } else {
            Outcome::Fail
        })
    }

    // -----------------------------------------------------------------------
    // Directive compilation
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn compile_directive(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        claims: &RunClaims,
        prior: Option<&StepReceipt>,
        prior_checks_absent: &[tamma_brain_protocol::AbsentCheck],
        transition_reason: Option<&str>,
        now_ms: u64,
    ) -> CoreResult<StepDirective> {
        let stage = &wf.stages[claims.stage_idx as usize];
        let template = stage
            .template
            .as_ref()
            .ok_or_else(|| CoreError::Internal("executable stage without template".into()))?;
        let step_id = derive_step_id(claims, &stage.stage_id);
        let max_attempts = if has_non_terminal_retry_fallback(stage, claims.is_v2()) {
            stage.max_retries.saturating_add(1)
        } else {
            0
        };
        let ctx = BriefContext {
            issue: &claims.issue,
            prior,
            prior_checks_absent,
            attempt: claims.retry_count.saturating_add(1),
            max_attempts,
            user_decisions: &claims.user_decisions,
        };
        let brief = compile_brief(
            &stage.title,
            stage.role,
            template,
            &stage.acceptance_checks,
            &ctx,
        );
        let prompt_head = self.prompts.head_for(stage)?;
        let labels = if claims.workflow_id == LITE_TRIAGE_WORKFLOW_ID
            && stage.stage_id == "labels.write"
        {
            match transition_reason {
                Some("user_asked_for_human") => Some(vec!["tamma:needs-human".to_string()]),
                Some("retries_exhausted" | "stage_failed") => Some(vec!["tamma:error".to_string()]),
                _ => prior
                    .and_then(|p| p.triage)
                    .as_ref()
                    .and_then(labels_for_decision),
            }
        } else {
            None
        };
        let accepts_checks_absent = stage_accepts_checks_absent(stage);
        let stage_extras = if accepts_checks_absent.is_empty() {
            None
        } else {
            Some(tamma_brain_protocol::StepExtras {
                accepts_checks_absent,
                ..tamma_brain_protocol::StepExtras::NONE
            })
        };
        finalize_directive(
            &self.watermark,
            claims,
            DirectiveParts {
                step_id,
                stage_id: &stage.stage_id,
                role: stage.role,
                tier: stage.tier,
                brief,
                acceptance_checks: &stage.acceptance_checks,
                exact_calls: &stage.exact_calls,
                max_retries: stage.max_retries,
                pack_version: &pack.version_tag,
                workflow_version: &wf.version,
                output_schema: None,
                review_vote: None,
                labels: labels.as_deref(),
                reads_stages: &reads_to_send(wf, claims),
                extras: stage_extras.as_ref().unwrap_or(&NO_EXTRAS),
                prompt_head,
            },
            now_ms,
        )
    }

    // -----------------------------------------------------------------------
    // Evaluate
    // -----------------------------------------------------------------------

    pub fn evaluate(
        &self,
        claims: &RunClaims,
        req: &EvaluateRequest,
    ) -> CoreResult<EvaluateResponse> {
        if is_closed_vocabulary_workflow(&claims.workflow_id) {
            return Err(CoreError::BadRequest(
                "evaluate is not available for this workflow".into(),
            ));
        }
        let (_, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        // Any receipt given is checked, whatever the kind reads, and refused
        // as on next-step.
        if let Some(r) = &req.receipt {
            validate_receipt(r)?;
            refuse_catalog_only_fields(r, false)?;
        }
        let g = &wf.gates;
        let need_receipt = || {
            req.receipt
                .as_ref()
                .ok_or_else(|| CoreError::BadRequest("receipt required for this evaluation".into()))
        };
        let (score, findings, band): (f32, Vec<Finding>, &Band) = match req.kind {
            EvaluateKind::Ambiguity => {
                let issue = match &req.issue {
                    Some(i) => compact_issue(i)?,
                    None => claims.issue.clone(),
                };
                let (s, f) = score_ambiguity(&issue);
                (s, f, &g.ambiguity)
            }
            EvaluateKind::PlanCritique => {
                let r = need_receipt()?;
                let (s, f) = score_plan(r);
                (s, f, &g.plan)
            }
            EvaluateKind::Gate => {
                let r = need_receipt()?;
                let (s, f) = score_gate(r, claims.is_v2());
                (s, f, &g.gate)
            }
        };
        let score = (score.clamp(0.0, 1.0) * 100.0).round() / 100.0;
        let current_is_review = wf
            .stages
            .get(claims.stage_idx as usize)
            .is_some_and(|s| s.kind == StageKind::Review);
        let missing_review_on_review_stage = claims.is_v2()
            && req.kind == EvaluateKind::Gate
            && current_is_review
            && req
                .receipt
                .as_ref()
                .is_some_and(|r| r.review_approval() == ReviewApproval::Unknown);
        let verdict = if missing_review_on_review_stage {
            GateVerdict::Escalate
        } else if score >= band.pass_at {
            GateVerdict::Pass
        } else if score >= band.revise_at {
            GateVerdict::Revise
        } else {
            GateVerdict::Escalate
        };
        let proceed_autonomously = verdict == GateVerdict::Pass
            && match req.autonomy {
                AutonomyLevel::Supervised => false,
                AutonomyLevel::Guided => score >= g.autonomy.guided,
                AutonomyLevel::Autonomous => score >= g.autonomy.autonomous,
            };
        Ok(EvaluateResponse {
            protocol_version: claims.protocol_version().into(),
            kind: req.kind,
            verdict,
            score,
            proceed_autonomously,
            findings,
        })
    }

    // -----------------------------------------------------------------------
    // Orc steering
    // -----------------------------------------------------------------------

    pub fn orc_decide(
        &self,
        claims: &RunClaims,
        req: &OrcDecideRequest,
    ) -> CoreResult<OrcDecideResponse> {
        if claims.is_terminal() {
            return Err(CoreError::Conflict("run already finished"));
        }
        if req.providers.len() > L::MAX_PROVIDERS
            || req.providers.iter().any(|p| {
                !is_valid_id(&p.provider)
                    || p.models.len() > L::MAX_MODELS_PER_PROVIDER
                    || p.models.iter().any(|m| {
                        m.model_id.is_empty()
                            || m.model_id.len() > L::MAX_ID_CHARS
                            || m.cost_weight.is_some_and(|c| !c.is_finite() || c < 0.0)
                    })
            })
        {
            return Err(CoreError::BadRequest("invalid provider offers".into()));
        }
        let (pack, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
        let stage = wf
            .stages
            .get(claims.stage_idx as usize)
            .ok_or(CoreError::InvalidRunToken)?;
        let role = if stage.kind == StageKind::Fanout {
            Role::Orchestrator
        } else {
            stage.role
        };

        let mut tier = stage.tier;
        let mut rationale = "stage_default";
        if claims.retry_count > 0 || claims.loop_count > 1 {
            tier = tier_up(tier);
            rationale = "retry_escalation";
        }
        match req.budget {
            Some(BudgetHint::Economy) if role != Role::Reviewer && rationale == "stage_default" => {
                tier = tier_down(tier);
                rationale = "budget_economy";
            }
            Some(BudgetHint::Premium) => {
                tier = tier_up(tier);
                if rationale == "stage_default" {
                    rationale = "budget_premium";
                }
            }
            _ => {}
        }

        let prefs = pack
            .orc
            .role_providers
            .get(&role)
            .cloned()
            .unwrap_or_default();
        let avoid = (role == Role::Reviewer && pack.orc.cross_provider_review)
            .then_some(req.previous_provider.as_deref())
            .flatten();
        let mut cands: Vec<(u8, i32, usize, f32, &str, &str, ModelTier)> = req
            .providers
            .iter()
            .filter(|p| p.healthy)
            .flat_map(|p| {
                p.models.iter().map(|m| {
                    (
                        u8::from(avoid == Some(p.provider.as_str())),
                        (tier_rank(m.tier) - tier_rank(tier)).abs() * 2
                            + i32::from(tier_rank(m.tier) < tier_rank(tier)),
                        prefs
                            .iter()
                            .position(|x| *x == p.provider)
                            .unwrap_or(prefs.len()),
                        m.cost_weight.unwrap_or(1.0),
                        p.provider.as_str(),
                        m.model_id.as_str(),
                        m.tier,
                    )
                })
            })
            .collect();
        cands.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.total_cmp(&b.3))
                .then(a.4.cmp(b.4))
                .then(a.5.cmp(b.5))
        });
        let mut sel = cands.iter().map(|c| ProviderSelection {
            provider: c.4.to_string(),
            model_id: c.5.to_string(),
            tier: c.6,
        });
        let selection = sel.next();
        if selection
            .as_ref()
            .is_some_and(|s| avoid == Some(s.provider.as_str()))
        {
            rationale = "cross_provider_unavailable";
        } else if avoid.is_some() && selection.is_some() && rationale == "stage_default" {
            rationale = "cross_provider_review";
        }
        Ok(OrcDecideResponse {
            protocol_version: claims.protocol_version().into(),
            stage_id: stage.stage_id.clone(),
            role,
            tier,
            selection,
            fallbacks: sel.take(3).collect(),
            rationale_code: if cands.is_empty() {
                "no_healthy_provider".into()
            } else {
                rationale.into()
            },
        })
    }
}

/// Opaque, deterministic step id for `(run, step_seq, stage)`.
pub fn derive_step_id(claims: &RunClaims, stage_id: &str) -> String {
    format!(
        "stp_{}",
        hex_prefix(
            &sha256(&[
                claims.run_id.as_bytes(),
                &claims.step_seq.to_le_bytes(),
                stage_id.as_bytes()
            ]),
            20
        )
    )
}

/// Pack steps set no extras.
pub static NO_EXTRAS: tamma_brain_protocol::StepExtras = tamma_brain_protocol::StepExtras::NONE;

/// Content of a step before server-side watermarking and hashing.
pub struct DirectiveParts<'a> {
    pub step_id: String,
    pub stage_id: &'a str,
    pub role: Role,
    pub tier: ModelTier,
    /// Brief without the working-agreements block.
    pub brief: String,
    pub acceptance_checks: &'a [String],
    pub exact_calls: &'a [tamma_brain_protocol::ExactCall],
    pub max_retries: u8,
    pub pack_version: &'a str,
    pub workflow_version: &'a str,
    pub output_schema: Option<&'a str>,
    pub review_vote: Option<bool>,
    pub labels: Option<&'a [String]>,
    /// Earlier stages whose output the client adds; empty for none.
    pub reads_stages: &'a [String],
    /// Optional step fields a cell set; passed on unchanged.
    pub extras: &'a tamma_brain_protocol::StepExtras,
    /// A pack stage's prompt parts before the step's own text (engine 6):
    /// the step's `prompt` is these and then the final compiled brief.
    /// Empty for none, and always for a cell's step.
    pub prompt_head: Vec<tamma_brain_protocol::PromptPart>,
}

/// Refuse a run from a client that does not declare `optional_max_turns`:
/// it cannot read a provider turn without a turn limit, and turn limits
/// come only from the flow itself.
pub fn require_current_client(req: &StartRunRequest) -> CoreResult<()> {
    if tamma_brain_protocol::client_accepts_optional_max_turns(req.capabilities.as_deref()) {
        Ok(())
    } else {
        Err(CoreError::ClientUpdateRequired)
    }
}

/// Refuse to move a run on (next step, answer to a wait) whose client did
/// not declare `optional_max_turns`: a run an older client started before
/// the refusal. Checked before any replay or state change; the run can
/// still be read and cancelled.
pub fn require_current_run(claims: &RunClaims) -> CoreResult<()> {
    if claims.optional_max_turns {
        Ok(())
    } else {
        Err(CoreError::ClientUpdateRequired)
    }
}

/// A run whose start declared a gated capability
/// ([`tamma_brain_protocol::SEALED_STEP_CAPABILITIES`], kept in its token) is
/// moved on, answered or resumed only by a request that declares it too:
/// otherwise [`CoreError::StepNeedsClientUpdate`], before anything is asked
/// of a cell, stored or counted against the run. A run that kept none
/// (every token from before them) passes.
pub fn require_sealed_capabilities(claims: &RunClaims, declared: &[String]) -> CoreResult<()> {
    match claims.sealed_capability_lacking(declared) {
        Some(c) => Err(CoreError::StepNeedsClientUpdate(Some(c))),
        None => Ok(()),
    }
}

/// The single path every directive takes to the client, whichever backend
/// produced it: append the per-seat watermark, compute `directive_hash` and
/// stamp the expiry from the sealed claims. A run whose client did not
/// declare `optional_max_turns` (started before that was required) gets an
/// update refusal for any provider turn without a limit of its own.
pub fn finalize_directive(
    watermark: &Watermarker,
    claims: &RunClaims,
    parts: DirectiveParts<'_>,
    now_ms: u64,
) -> CoreResult<StepDirective> {
    let DirectiveParts {
        step_id,
        stage_id,
        role,
        tier,
        mut brief,
        acceptance_checks,
        exact_calls,
        max_retries,
        pack_version,
        workflow_version,
        output_schema,
        review_vote,
        labels,
        reads_stages,
        extras,
        prompt_head,
    } = parts;
    let unlimited = exact_calls.iter().any(|call| {
        matches!(
            call,
            tamma_brain_protocol::ExactCall::ProviderTurn {
                max_turns: None,
                ..
            }
        )
    });
    if unlimited && !claims.optional_max_turns {
        return Err(CoreError::ClientUpdateRequired);
    }
    let exact_calls = exact_calls.to_vec();
    let (agreements, watermark_id) =
        watermark.embed(&claims.tenant_id, &claims.seat_id, &step_id, now_ms);
    brief.push('\n');
    brief.push_str(&agreements);
    let exact = serde_json::to_vec(&exact_calls).map_err(|e| CoreError::Internal(e.to_string()))?;
    let checks = acceptance_checks.join("\u{1f}");
    let role_tier = format!("{role:?}{tier:?}");
    let step_seq_bytes = claims.step_seq.to_le_bytes();
    let max_retries_bytes = [max_retries];
    let expires_bytes = claims.expires_at_ms.to_le_bytes();
    let mut hash_parts: Vec<&[u8]> = vec![
        step_id.as_bytes(),
        b"\0",
        &step_seq_bytes,
        stage_id.as_bytes(),
        b"\0",
        pack_version.as_bytes(),
        b"\0",
        workflow_version.as_bytes(),
        b"\0",
        role_tier.as_bytes(),
        b"\0",
        brief.as_bytes(),
        b"\0",
        checks.as_bytes(),
        b"\0",
        &exact,
        &max_retries_bytes,
        &expires_bytes,
    ];
    let review_vote_byte = [u8::from(review_vote.unwrap_or(false))];
    let labels_joined = labels.map(|ls| ls.join("\u{1f}"));
    let reads_joined = reads_stages.join("\u{1f}");
    if output_schema.is_some()
        || review_vote.is_some()
        || labels.is_some()
        || !reads_stages.is_empty()
    {
        hash_parts.push(b"\0");
        hash_parts.push(output_schema.unwrap_or_default().as_bytes());
        hash_parts.push(b"\0");
        if review_vote.is_some() {
            hash_parts.push(&review_vote_byte);
        }
        hash_parts.push(b"\0");
        if let Some(joined) = labels_joined.as_deref() {
            hash_parts.push(joined.as_bytes());
        }
        if !reads_stages.is_empty() {
            hash_parts.push(b"\0");
            hash_parts.push(reads_joined.as_bytes());
        }
    }
    // A prompt's `step` part is the brief as the client gets it, watermark
    // included, whoever made the prompt: a pack stage's (Lite) ends with it,
    // and a cell's step part is set to it (engine 13). Both within bounds.
    let extras = match crate::stage_prompt::finish(prompt_head, &brief)? {
        None => with_step_part(extras, &brief)?,
        Some(prompt) => tamma_brain_protocol::StepExtras {
            prompt: Some(Box::new(prompt)),
            ..extras.clone()
        },
    };
    // Hashed only when set, so steps without extras keep their hash.
    let extras_json = if extras.is_empty() {
        None
    } else {
        Some(serde_json::to_vec(&extras).map_err(|e| CoreError::Internal(e.to_string()))?)
    };
    if let Some(json) = extras_json.as_deref() {
        hash_parts.push(b"\0extras\0");
        hash_parts.push(json);
    }
    let directive_hash = hex::encode(sha256(&hash_parts));
    Ok(StepDirective {
        step_id,
        step_seq: claims.step_seq,
        stage_id: stage_id.to_string(),
        pack_version: pack_version.to_string(),
        workflow_version: workflow_version.to_string(),
        role,
        recommended_tier: tier,
        compiled_brief: brief,
        acceptance_checks: acceptance_checks.to_vec(),
        exact_calls,
        max_retries,
        directive_hash,
        expires_at_ms: claims.expires_at_ms,
        watermark_id,
        output_schema: output_schema.map(str::to_string),
        review_vote,
        labels: labels.map(<[String]>::to_vec),
        reads_stages: (!reads_stages.is_empty()).then(|| reads_stages.to_vec()),
        extras,
    })
}

/// `extras` with its prompt's `step` part (engine 13) set to `brief`, the
/// brief the client gets, watermark included: the client fails a step
/// whose step part is not its brief, byte for byte. Every directive takes
/// this through [`finalize_directive`], so the hash covers the part as
/// sent. A prompt without exactly one `step` part, or one past its bounds
/// once the part holds the watermarked brief, is the cell's fault (`502`);
/// the producer has already checked that the part it got equals the brief
/// before the watermark. Neither names nor texts are logged.
pub fn with_step_part(
    extras: &tamma_brain_protocol::StepExtras,
    brief: &str,
) -> CoreResult<tamma_brain_protocol::StepExtras> {
    use tamma_brain_protocol::PromptPart;
    let mut extras = extras.clone();
    let Some(prompt) = extras.prompt.as_deref_mut() else {
        return Ok(extras);
    };
    let mut steps = prompt.parts.iter_mut().filter_map(|p| match p {
        PromptPart::Step { text } => Some(text),
        _ => None,
    });
    let (Some(text), None) = (steps.next(), steps.next()) else {
        return Err(CoreError::CellUpstream(
            "a step prompt without exactly one step part".into(),
        ));
    };
    brief.clone_into(text);
    if !prompt.is_valid() {
        return Err(CoreError::CellUpstream(
            "a step prompt past its bounds with the watermarked brief".into(),
        ));
    }
    Ok(extras)
}

/// How the run of a terminal token ended.
pub fn ended_as(claims: &RunClaims) -> ChildOutcome {
    if claims.flags & FLAG_COMPLETED != 0 {
        ChildOutcome::Completed
    } else if claims.flags & FLAG_ESCALATED != 0 {
        ChildOutcome::Escalated
    } else {
        ChildOutcome::Halted
    }
}

/// Authenticate child completion proofs submitted at fan-in. Each proof must
/// be a terminal token of a pending child of `parent`, on the same seat, pool
/// and cell, with an outcome matching the claimed one; duplicates rejected.
pub fn verify_child_proofs(
    tokens: &TokenCodec,
    parent: &RunClaims,
    summaries: &[tamma_brain_protocol::ChildRunSummary],
    now_ms: u64,
) -> CoreResult<Vec<(RunClaims, ChildOutcome)>> {
    let invalid = || CoreError::BadRequest("invalid child completion proof".into());
    let mut seen: HashSet<Uuid> = HashSet::new();
    let mut out = Vec::with_capacity(summaries.len());
    for s in summaries {
        // Terminal child completion proofs are AEAD-authenticated, bound to
        // this parent's `pending_children`, and single-use at fan-in; do not
        // expire an early sibling's proof while a slower sibling is still running.
        let _ = now_ms;
        let child = tokens
            .open_unchecked_expiry(&s.completion_proof)
            .map_err(|_| invalid())?;
        let flags_outcome = ended_as(&child);
        let ok = child.is_terminal()
            && child.parent_run_id == Some(parent.run_id)
            && ct_eq(child.tenant_id.as_bytes(), parent.tenant_id.as_bytes())
            && ct_eq(child.seat_id.as_bytes(), parent.seat_id.as_bytes())
            && child.pool == parent.pool
            && child.cell_id == parent.cell_id
            && child.run_id.to_string() == s.child_run_id
            && parent.pending_children.contains(&child.run_id)
            && flags_outcome == s.outcome;
        if !ok || !seen.insert(child.run_id) {
            return Err(invalid());
        }
        out.push((child, flags_outcome));
    }
    Ok(out)
}

/// Expiry of the next step token: one step TTL, capped by the run budget.
pub fn bounded_expiry(step_ttl_ms: u64, run_ttl_ms: u64, run_started_ms: u64, now_ms: u64) -> u64 {
    now_ms
        .saturating_add(step_ttl_ms)
        .min(run_started_ms.saturating_add(run_ttl_ms))
}

/// Genesis receipt-chain hash for a new run.
pub fn genesis_hash(run_id: &Uuid) -> [u8; 32] {
    genesis(run_id)
}

/// Whether a stage's `on_exhausted` target is a non-terminal recovery or
/// fallback transition (rather than a terminal halt/escalation that would
/// abandon unfinished work).
pub fn has_non_terminal_retry_fallback(stage: &CompiledStage, is_v2: bool) -> bool {
    match stage.on_exhausted {
        Target::Goto(_) => true,
        Target::Escalate => {
            stage.kind == StageKind::Deliver && is_v2 && stage.on_denied != Target::Escalate
        }
        Target::Complete | Target::Retry | Target::Halt => false,
    }
}

/// Remember that the run's current stage was issued, when an earlier stage
/// reads it (`reads_stages`): only then is it named before it runs again.
fn mark_ran(wf: &CompiledWorkflow, claims: &mut RunClaims) {
    let i = claims.stage_idx as usize;
    if claims.tracks_ran && i < 64 && wf.read_before_it_runs(i) {
        claims.ran_stages |= 1u64 << i;
    }
}

/// The stages the current step names to the client. A stage that comes later
/// in the workflow is left out until the run has looped back from it, since
/// it has no output yet; every other declared stage is named, even without an
/// output, so the client's fail-closed check catches a real gap.
pub(crate) fn reads_to_send(wf: &CompiledWorkflow, claims: &RunClaims) -> Vec<String> {
    let cur = claims.stage_idx as usize;
    let Some(stage) = wf.stages.get(cur) else {
        return Vec::new();
    };
    // A run from before the history was kept: name everything, as then.
    if !claims.tracks_ran {
        return stage.reads_stages.clone();
    }
    stage
        .reads_stages
        .iter()
        .filter(
            |id| match wf.stages.iter().position(|s| &s.stage_id == *id) {
                Some(j) if j < cur => true,
                Some(j) => j < 64 && claims.ran_stages & (1u64 << j) != 0,
                None => false,
            },
        )
        .cloned()
        .collect()
}

fn step_expiry(wf: &CompiledWorkflow, now_ms: u64) -> u64 {
    now_ms.saturating_add(wf.limits.step_ttl_ms)
}

fn finding(code: &str, message: &str) -> Finding {
    Finding {
        code: code.into(),
        message: message.into(),
    }
}

fn contains_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| hay.contains(n))
}

/// Heuristic clarity score for an issue (deterministic, explainable).
pub fn score_ambiguity(issue: &CompactIssue) -> (f32, Vec<Finding>) {
    let mut s = 0.0f32;
    let mut f = Vec::new();
    let summary = issue.summary.to_lowercase();
    let all = format!("{} {}", issue.title.to_lowercase(), summary);
    if issue.title.split_whitespace().count() >= 4 {
        s += 0.15;
    } else {
        f.push(finding(
            "title_too_short",
            "Use a descriptive title of at least four words.",
        ));
    }
    match issue.summary.chars().count() {
        n if n >= 400 => s += 0.3,
        n if n >= 120 => s += 0.2,
        n if n >= 40 => s += 0.1,
        _ => f.push(finding(
            "missing_description",
            "Describe the problem and the desired outcome.",
        )),
    }
    if contains_any(
        &summary,
        &[
            "expected",
            "should",
            "acceptance",
            "must",
            "steps to reproduce",
            "repro",
        ],
    ) {
        s += 0.2;
    } else {
        f.push(finding(
            "missing_acceptance_criteria",
            "State the expected behaviour or acceptance criteria.",
        ));
    }
    if contains_any(&issue.summary, &["\n- ", "\n* ", "\n1.", "\n1)"]) {
        s += 0.1;
    }
    if contains_any(
        &all,
        &[
            "`",
            ".rs",
            ".ts",
            ".py",
            ".go",
            "/",
            "error",
            "exception",
            "stack trace",
            "line ",
        ],
    ) {
        s += 0.15;
    } else {
        f.push(finding(
            "no_concrete_references",
            "Reference files, errors or components involved.",
        ));
    }
    if !issue.labels.is_empty() {
        s += 0.1;
    }
    let vague = [
        "somehow",
        "maybe",
        "etc",
        "something",
        "stuff",
        "asap",
        "whatever",
        "some kind of",
        "probably",
    ]
    .iter()
    .filter(|w| all.contains(*w))
    .count();
    if vague > 0 {
        s -= (0.08 * vague as f32).min(0.3);
        f.push(finding(
            "vague_language",
            "Replace vague wording with specific requirements.",
        ));
    }
    if all.matches('?').count() > 2 {
        s -= 0.1;
        f.push(finding(
            "open_questions",
            "Resolve open questions before implementation.",
        ));
    }
    (s.clamp(0.0, 1.0), f)
}

/// Heuristic plan critique over the plan document digest.
pub fn score_plan(r: &StepReceipt) -> (f32, Vec<Finding>) {
    use tamma_brain_protocol::DocumentKind;
    let Some(plan) = r.documents.iter().find(|d| d.kind == DocumentKind::Plan) else {
        return (
            0.0,
            vec![finding("plan_missing", "No plan document was reported.")],
        );
    };
    let mut s = 0.0f32;
    let mut f = Vec::new();
    let text = format!("{} {}", plan.summary, r.notes.as_deref().unwrap_or("")).to_lowercase();
    s += if plan.summary.chars().count() >= 80 {
        0.25
    } else {
        0.1
    };
    if contains_any(&text, &["test"]) {
        s += 0.2;
    } else {
        f.push(finding(
            "plan_missing_tests",
            "Explain how each change will be tested.",
        ));
    }
    if contains_any(&text, &["risk", "rollback", "revert"]) {
        s += 0.2;
    } else {
        f.push(finding(
            "plan_missing_risks",
            "Call out risks and the rollback path.",
        ));
    }
    if contains_any(&text, &["1.", "1)", "step", "first", "then"]) {
        s += 0.2;
    } else {
        f.push(finding(
            "plan_missing_steps",
            "Break the plan into ordered steps.",
        ));
    }
    if contains_any(
        &text,
        &[
            "file",
            "module",
            "/",
            ".rs",
            ".ts",
            "component",
            "crate",
            "package",
        ],
    ) {
        s += 0.15;
    } else {
        f.push(finding(
            "plan_missing_scope",
            "Name the files or modules that will change.",
        ));
    }
    (s.clamp(0.0, 1.0), f)
}

/// Quality gate over a step receipt. `v2` applies the explicit-approval rule
/// (see [`classify`]); v1 scores a missing verdict as not-rejected, as before.
pub fn score_gate(r: &StepReceipt, v2: bool) -> (f32, Vec<Finding>) {
    let mut f = Vec::new();
    if r.status == ReceiptStatus::Blocked {
        return (0.0, vec![finding("step_blocked", "The step is blocked.")]);
    }
    let mut s = 0.0f32;
    if r.status == ReceiptStatus::Succeeded {
        s += 0.3;
    } else {
        f.push(finding(
            "step_not_successful",
            "The step did not report success.",
        ));
    }
    match r.tests_passed {
        Some(true) => s += 0.3,
        Some(false) => f.push(finding("tests_failing", "Tests are failing.")),
        None => f.push(finding(
            "tests_not_reported",
            "Test results were not reported.",
        )),
    }
    match r.lint_passed {
        Some(true) => s += 0.2,
        Some(false) => f.push(finding("lint_failing", "Lint is failing.")),
        None => f.push(finding(
            "lint_not_reported",
            "Lint results were not reported.",
        )),
    }
    if !r.documents.is_empty() {
        s += 0.1;
    }
    match r.review_approval() {
        ReviewApproval::Approved => s += 0.1,
        ReviewApproval::ChangesRequested => f.push(finding(
            "review_changes_requested",
            "Review requested changes.",
        )),
        ReviewApproval::Unknown if !v2 => s += 0.1,
        ReviewApproval::Unknown => f.push(finding(
            "review_approval_unknown",
            "Review approval was not reported (unknown); explicit approval is required.",
        )),
    }
    (s.clamp(0.0, 1.0), f)
}

fn push_bounded(ledger: &mut Vec<String>, item: String) {
    if ledger.len() >= MAX_TOKEN_USER_ENTRIES {
        ledger.remove(0);
    }
    ledger.push(item);
}

/// Wait option on deliver-stage escalations: take the stage's `on_denied` route.
const USE_FALLBACK: &str = "use_fallback";

/// Lite's own waits are the person's alone: never `orchestrator`.
fn option(id: &str, label: &str) -> WaitOption {
    WaitOption {
        id: id.into(),
        label: label.into(),
        orchestrator: false,
        approves: false,
        action_key: None,
    }
}

/// The option that says yes to what the wait asks: the action of an action
/// approval, or a change whose review gave no verdict. Every other option of
/// Lite's (another attempt, another round, an answer, a fallback, a refusal)
/// is not an approval, and a client reads a missing `approves` as that.
fn approval(id: &str, label: &str) -> WaitOption {
    WaitOption {
        approves: true,
        action_key: None,
        ..option(id, label)
    }
}

/// Kind, question and options of the wait `stage` raises for `reason`:
/// the same for the same pinned stage, so a resume shows the same wait.
fn wait_prompt(
    stage: &CompiledStage,
    reason: &str,
    action_key: Option<&str>,
) -> (HumanWaitKind, String, Vec<WaitOption>) {
    let (kind, question, mut options) = human_wait_prompt(&stage.stage_id, reason, action_key);
    // A deliver action that cannot succeed (e.g. a push with no remote) must
    // not dead-end in `escalated`: offer the stage's denied route, which ends
    // in a local merge or a clear `not_delivered`.
    // Not offered when the denied route itself escalates: it would only
    // re-open the same wait.
    if stage.kind == StageKind::Deliver
        && reason != "action_needs_approval"
        && stage.on_denied != Target::Escalate
    {
        let at = options.len().saturating_sub(1); // keep "abort" last
        options.insert(
            at,
            option(USE_FALLBACK, "Skip this action (use the fallback)"),
        );
    }
    (kind, question, options)
}

/// A pack wait as the Desktop is shown it.
#[allow(clippy::too_many_arguments)]
fn wait_directive(
    wait_id: String,
    step_seq: u32,
    stage_id: String,
    kind: HumanWaitKind,
    reason_code: String,
    question: String,
    options: Vec<WaitOption>,
    action_key: Option<String>,
    expires_at_ms: u64,
) -> AwaitHumanDirective {
    AwaitHumanDirective {
        measured_failure: None,
        assumptions: None,
        questions: Vec::new(),
        wait_id,
        step_seq,
        stage_id,
        kind,
        purpose: None,
        reason_code: Some(reason_code),
        question,
        options,
        action_key,
        assumed: None,
        assumption_reason: None,
        expires_at_ms,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
    }
}

/// Wait kind, question and stable options for a human wait raised for `reason`.
fn human_wait_prompt(
    stage_id: &str,
    reason: &str,
    action_key: Option<&str>,
) -> (HumanWaitKind, String, Vec<WaitOption>) {
    match reason {
        "action_needs_approval" => (
            HumanWaitKind::ActionApproval,
            format!(
                "Stage '{stage_id}' requests '{}', which is above your automation level. Approve it?",
                action_key.unwrap_or("delivery")
            ),
            vec![
                approval("approve", "Approve and run it"),
                option("deny", "Deny (use the fallback)"),
                option("abort", "Cancel request"),
            ],
        ),
        "review_approval_unknown" => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' did not report review approval. Choose how to proceed."),
            vec![
                approval("approve", "Approve and continue"),
                option("request_changes", "Request changes"),
                option("retry", "Re-run review"),
                option("abort", "Cancel request"),
            ],
        ),
        "blocked" => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' is blocked and needs your input to continue."),
            vec![
                option("resume", "Continue with my guidance"),
                option("retry", "Retry stage"),
                option("abort", "Cancel request"),
            ],
        ),
        "retries_exhausted" => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' did not succeed within its retry budget."),
            vec![
                option("retry", "Grant another attempt"),
                option("abort", "Cancel request"),
            ],
        ),
        DONE_CHECKS_FAILED => (
            HumanWaitKind::Escalation,
            format!(
                "The change still fails Tamma's done checks at stage '{stage_id}' after the repair rounds this run allows, so nothing was delivered. Allow one more repair round?"
            ),
            vec![
                option("repair", "Allow one more repair round"),
                option("abort", "Cancel request"),
            ],
        ),
        CHANGE_UNVERIFIED => (
            HumanWaitKind::Escalation,
            format!(
                "The change at stage '{stage_id}' is no longer verified (its checkout was removed or changed since it was checked), and this run has used the rounds it allows to check it again, so nothing was delivered. Check the change again and go through the stages before delivery once more?"
            ),
            vec![
                option(REVERIFY, "Check the change again"),
                option("abort", "Cancel request"),
            ],
        ),
        "clarifying_questions" => (
            HumanWaitKind::Question,
            "Tamma has clarifying questions about this issue (shown in the triage thread). Answer them, skip to carry on as written, or hand the issue to a person.".into(),
            vec![
                option("answer", "Answer the questions"),
                option("skip", "Skip: carry on as written"),
                option("needs-human", "Hand to a person"),
            ],
        ),
        "loop_budget_exhausted" => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' exceeded the repair/review loop budget."),
            vec![
                option("retry", "Allow one more loop"),
                option("abort", "Cancel request"),
            ],
        ),
        _ => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' needs your confirmation before continuing."),
            vec![
                option("resume", "Continue"),
                option("retry", "Retry"),
                option("abort", "Cancel request"),
            ],
        ),
    }
}

#[cfg(test)]
mod tests;
