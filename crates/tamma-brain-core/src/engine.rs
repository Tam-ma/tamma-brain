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
    check_autonomy_dial, limits as L, ActionOutcome, AutonomyLevel, AwaitHumanDirective,
    BudgetHint, ChildOutcome, Decision, EscalationDirective, EvaluateKind, EvaluateRequest,
    EvaluateResponse, Finding, GateVerdict, HaltCode, HaltReason, HumanWaitKind, IssueContext,
    ModelTier, NarrationCue, NextStepRequest, NextStepResponse, OrcDecideRequest,
    OrcDecideResponse, ProviderSelection, ReceiptStatus, RespondRequest, ReviewApproval, Role,
    RunOutcome, RunSummary, SpawnSubWorkflows, StartRunRequest, StartRunResponse,
    StepApprovalPolicy, StepDirective, StepKind, StepReceipt, StepRetryPolicy, SubWorkflowSpawn,
    WaitOption, PROTOCOL_VERSION, PROTOCOL_VERSION_V2,
};
use uuid::Uuid;

use crate::{
    auth::AuthContext,
    compiler::{compile_brief, BriefContext},
    pack::{
        Band, CompiledPack, CompiledStage, CompiledWorkflow, PlaybookRegistry, StageKind, Target,
    },
    token::{
        CompactIssue, PendingWait, RunClaims, TokenCodec, FLAG_AWAITING_HUMAN, FLAG_COMPLETED,
        FLAG_ESCALATED, FLAG_EXT_PERSISTENT_MASK, FLAG_HALTED, FLAG_NOT_DELIVERED,
        FLAG_PROTOCOL_V2, FLAG_TERMINAL, MAX_TOKEN_CHARS, MAX_TOKEN_USER_ENTRIES,
    },
    util::{ct_eq, is_hex_sha256, is_valid_id, sanitize_line, sanitize_text, sha256},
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

/// Parse and validate negotiated wire protocol version (`"v1"` or `"v2"`).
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
        Some(_) => Err(CoreError::BadRequest(
            "unsupported protocol_version (expected v1 or v2)".into(),
        )),
    }
}

pub struct Engine {
    registry: Arc<PlaybookRegistry>,
    tokens: TokenCodec,
    watermark: Watermarker,
}

/// Result of `advance` or `respond`, with metadata for audit/events/telemetry.
pub struct Advanced {
    pub response: NextStepResponse,
    pub next_stage_id: Option<String>,
    pub watermark_ids: Vec<String>,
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

/// Validate and compact a client issue.
pub fn compact_issue(issue: &IssueContext) -> CoreResult<CompactIssue> {
    let bad = |m: &str| CoreError::BadRequest(m.to_string());
    if issue.title.trim().is_empty() || issue.title.chars().count() > L::MAX_TITLE_CHARS {
        return Err(bad("issue.title must be 1..=256 chars"));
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
    check_autonomy_dial(r.autonomy_dial).map_err(bad)?;
    if let Some(pf) = &r.project_facts {
        pf.validate().map_err(bad)?;
    }
    if let Some(results) = &r.check_results {
        if results.len() > L::MAX_CHECK_RESULTS || results.iter().any(|c| !is_valid_id(&c.check_id))
        {
            return Err(bad("invalid check_results"));
        }
    }
    if let Some(done) = &r.done_checks {
        if done.len() > L::MAX_DONE_CHECKS
            || done.iter().any(|d| {
                !is_valid_id(&d.gate_id)
                    || d.reason_code.as_deref().is_some_and(|rc| !is_valid_id(rc))
            })
        {
            return Err(bad("invalid done_checks"));
        }
    }
    if let Some(tools) = &r.unsupported_tools {
        if tools.len() > L::MAX_SUPPORTED_TOOLS
            || tools
                .iter()
                .any(|t| t.is_empty() || t.len() > L::MAX_ID_CHARS)
        {
            return Err(bad("invalid unsupported_tools"));
        }
    }
    Ok(())
}

/// Receipt `notes` code of a deliver step whose done checks (acceptance criteria evidence,
/// tests, …) failed on the change before the action, so nothing was delivered.
pub const PREMERGE_FAILED: &str = "git_action.premerge_failed";

/// Reason (and human-wait reason code) for a change that failed its done checks at delivery.
const DONE_CHECKS_FAILED: &str = "done_checks_failed";

/// Where a deliver stage sends a change that failed its done checks: where the workflow's
/// last verify stage before it sends a failed verification (`repair` in `issue-to-pr`, `fix`
/// in `bugfix-fast`). `None` when no earlier verify stage routes a failure back by `goto`.
fn checks_failed_target(wf: &CompiledWorkflow, stage_idx: u16) -> Option<Target> {
    wf.stages
        .get(..stage_idx as usize)?
        .iter()
        .rev()
        .find(|s| s.kind == StageKind::Verify)
        .map(|s| s.on_fail)
        .filter(|t| matches!(t, Target::Goto(_)))
}

/// Classify a deliver-stage receipt by its single per-action outcome.
///
/// `done` → `Pass`, `needs_approval` → `ActionNeedsApproval` (human wait),
/// `denied` → `DeliveryDenied` (the stage's `on_denied` fallback). A missing
/// outcome, a different `action_key`, or a failed step is a failed attempt.
fn classify_delivery(stage: &CompiledStage, r: &StepReceipt) -> Outcome {
    if r.status == ReceiptStatus::Failed && r.notes.as_deref() == Some(PREMERGE_FAILED) {
        return Outcome::ChecksFailed;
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
    }
}

/// Replace the outcome/pause flags while keeping the negotiated protocol bits.
fn set_flags(c: &mut RunClaims, flags: u8) {
    c.flags = (c.flags & FLAG_PROTOCOL_V2) | flags;
    c.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
}

/// Classify a receipt against a (non fan-out) stage's requirements.
///
/// `v2` selects the v2 review rule: a missing `review_approved` pauses for an
/// explicit human decision. v1 runs keep the original rule (missing = failed
/// attempt, retried within the stage budget), since Desktop v0.1.x sends `None`
/// when no reviewer reported a verdict.
pub fn classify(stage: &CompiledStage, r: &StepReceipt, v2: bool) -> Outcome {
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
            if (req.tests_pass && r.tests_passed != Some(true))
                || (req.lint_pass && r.lint_passed != Some(true))
            {
                return Outcome::Fail;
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
            tokens,
            watermark,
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
        let issue = compact_issue(&req.issue)?;
        let (pack, wf) = self.registry.resolve_new_for_protocol(
            &auth.tenant_id,
            &req.workflow_id,
            protocol_version,
        )?;
        if wf.child_only {
            return Err(CoreError::NotFound("workflow".into()));
        }
        let run_id = Uuid::new_v4();
        let claims = RunClaims {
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
            depth: 0,
            pending_children: Vec::new(),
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
            flags_ext: 0,
        };
        let directive = self.compile_directive(&pack, &wf, &claims, None, now_ms)?;
        Ok(StartRunResponse {
            run_context: None,
            protocol_version: claims.protocol_version().into(),
            run_id: run_id.to_string(),
            workflow_id: None,
            pack_version: pack.version_tag.clone(),
            workflow_version: wf.version.clone(),
            run_token: self.tokens.seal(&claims)?,
            directive: Some(directive),
            decision: None,
            narration: None,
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
        let c = self.tokens.open_unchecked_expiry(sealed)?;
        Self::check_binding(auth, &c)?;
        if c.cell.is_none()
            && !c.is_terminal()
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
        Ok(c)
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
        next.issued_at_ms = now_ms;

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
            classify(stage, &req.receipt, claims.is_v2())
        };
        let (target, reason) = match outcome {
            Outcome::Pass => (stage.on_pass, "stage_passed"),
            Outcome::Fail => (stage.on_fail, "stage_failed"),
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
        self.route(&pack, &wf, next, target, reason, Some(&req.receipt), now_ms)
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
            if req.resume_state.is_some() {
                return Err(CoreError::Conflict(
                    "run is awaiting a human answer; send wait_id and choice",
                ));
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
            let entry = match req.answer.as_deref().map(|a| sanitize_line(a, 200)) {
                Some(ans) if !ans.is_empty() => format!("{}:{choice}: {ans}", stage.stage_id),
                _ => format!("{}:{choice}", stage.stage_id),
            };
            push_bounded(&mut next.user_decisions, entry);
            set_flags(&mut next, 0);
            next.pending_wait = None;

            return match (pw.reason_code.as_str(), choice) {
                (_, "abort") => {
                    self.terminal(next, &wf, FLAG_ESCALATED, "aborted_by_human", now_ms)
                }
                // Approved: re-issue the deliver step. The approval is recorded in
                // the brief's human guidance; the Desktop now performs the action.
                ("action_needs_approval", "approve") => {
                    next.retry_count = 0;
                    self.execute(&pack, &wf, next, None, now_ms)
                }
                ("action_needs_approval", "deny") | (_, USE_FALLBACK) => self.route(
                    &pack,
                    &wf,
                    next,
                    stage.on_denied,
                    "delivery_denied",
                    None,
                    now_ms,
                ),
                // One more repair round for a change that still fails its done checks.
                (DONE_CHECKS_FAILED, "repair") => match checks_failed_target(&wf, claims.stage_idx)
                {
                    Some(target) => {
                        self.route(&pack, &wf, next, target, DONE_CHECKS_FAILED, None, now_ms)
                    }
                    None => self.reissue(&pack, &wf, stage, next, now_ms),
                },
                ("review_approval_unknown", "approve") => self.route(
                    &pack,
                    &wf,
                    next,
                    stage.on_pass,
                    "approved_by_human",
                    None,
                    now_ms,
                ),
                ("review_approval_unknown", "request_changes") => self.route(
                    &pack,
                    &wf,
                    next,
                    stage.on_revise.unwrap_or(stage.on_fail),
                    "changes_requested_by_human",
                    None,
                    now_ms,
                ),
                _ => {
                    // retry / resume: grant a fresh attempt at the same stage.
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
            .filter(|_| claims.is_v2())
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
            self.execute(pack, wf, next, None, now_ms)
        }
    }

    /// Follow `target` from the current stage of `next` to a decision.
    #[allow(clippy::too_many_arguments)]
    fn route(
        &self,
        pack: &CompiledPack,
        wf: &Arc<CompiledWorkflow>,
        mut next: RunClaims,
        mut target: Target,
        mut reason: &'static str,
        prior: Option<&StepReceipt>,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        // Bounded: depth-limit and non-terminal retry-fallback redirects resolve
        // in a handful of hops; a cap guards against pathological packs.
        for _ in 0..8 {
            let cur = &wf.stages[next.stage_idx as usize];
            match target {
                Target::Retry => {
                    if has_non_terminal_retry_fallback(cur, next.is_v2())
                        && next.retry_count >= cur.max_retries
                    {
                        target = cur.on_exhausted;
                        reason = "retries_exhausted";
                        continue;
                    }
                    next.retry_count = next.retry_count.saturating_add(1);
                    return self.execute(pack, wf, next, prior, now_ms);
                }
                Target::Goto(j) => {
                    if j <= next.stage_idx {
                        next.loop_count = next.loop_count.saturating_add(1);
                    }
                    next.stage_idx = j;
                    next.retry_count = 0;
                    let dest = &wf.stages[j as usize];
                    if dest.kind != StageKind::Fanout {
                        return self.execute(pack, wf, next, prior, now_ms);
                    }
                    if next.depth.saturating_add(1) > L::MAX_WORKFLOW_DEPTH {
                        target = dest.on_depth_limit;
                        reason = "max_workflow_depth";
                        if target == Target::Halt {
                            return self.terminal_halt(
                                next,
                                wf,
                                HaltCode::PolicyViolation,
                                "maximum workflow depth reached",
                                now_ms,
                            );
                        }
                        continue;
                    }
                    return self.spawn(pack, wf, next, now_ms);
                }
                Target::Complete => return self.terminal(next, wf, FLAG_COMPLETED, reason, now_ms),
                Target::Escalate => {
                    if next.is_v2() {
                        return self.await_human(next, wf, reason, now_ms);
                    }
                    return self.terminal(next, wf, FLAG_ESCALATED, reason, now_ms);
                }
                Target::Halt => {
                    return self.terminal_halt(
                        next,
                        wf,
                        HaltCode::PolicyViolation,
                        "workflow halted by policy",
                        now_ms,
                    )
                }
            }
        }
        Err(CoreError::Internal("routing did not converge".into()))
    }

    fn execute(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        mut next: RunClaims,
        prior: Option<&StepReceipt>,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        next.expires_at_ms = step_expiry(wf, now_ms);
        let directive = self.compile_directive(pack, wf, &next, prior, now_ms)?;
        let wm = directive.watermark_id.clone();
        let stage_id = directive.stage_id.clone();
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision: Decision::Execute(directive),
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: Some(stage_id),
            watermark_ids: vec![wm],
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
        let (kind, question, mut options) =
            human_wait_prompt(&stage_id, reason, action_key.as_deref());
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
        set_flags(&mut next, FLAG_AWAITING_HUMAN);
        next.expires_at_ms = wait_expires_at_ms;
        next.pending_wait = Some(PendingWait {
            wait_id: wait_id.clone(),
            kind,
            reason_code: reason.into(),
            action_key: action_key.clone(),
            wait_expires_at_ms,
            options: options.iter().map(|o| o.id.clone()).collect(),
        });
        let directive = AwaitHumanDirective {
            questions: Vec::new(),
            wait_id,
            step_seq: next.step_seq,
            stage_id: stage_id.clone(),
            kind,
            reason_code: Some(reason.into()),
            question,
            options,
            action_key,
            assumed: None,
            assumption_reason: None,
            expires_at_ms: wait_expires_at_ms,
            allow_auto_answer: false,
            answer_stays_local: false,
            insistence: None,
            narration: None,
            poll_interval_ms: None,
        };
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision: Decision::AwaitHuman(directive),
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: Some(stage_id),
            watermark_ids: Vec::new(),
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
            remaining_stages: Vec::new(),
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
        next.pending_wait = None;
        // Terminal tokens double as child completion proofs and event cursors:
        // never expire them on wall-clock time.
        next.expires_at_ms = 0;
        let stage_id = wf.stages[next.stage_idx as usize].stage_id.clone();
        let decision = match outcome_flag {
            FLAG_COMPLETED => Decision::Complete(RunSummary {
                coding: None,
                fix: None,
                regression_test: None,
                stage_id: None,
                assumed: None,
                assumption_reason: None,
                narration: None,
                document: None,
                next_workflow_id: None,
                run_id: next.run_id.to_string(),
                parent_run_id: next.parent_run_id.map(|p| p.to_string()),
                steps_executed: next.total_steps.max(next.step_seq.saturating_sub(1)),
                receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                outcome: next.is_v2_or_higher().then_some(if not_delivered {
                    RunOutcome::NotDelivered
                } else {
                    RunOutcome::Succeeded
                }),
            }),
            FLAG_ESCALATED => Decision::Escalate(EscalationDirective {
                stage_id,
                reason_code: reason.into(),
                message: match reason {
                    "retries_exhausted" => "The stage did not succeed within its retry budget.",
                    "loop_budget_exhausted" => "The run exceeded its repair/review loop budget.",
                    DONE_CHECKS_FAILED => "The change still fails its done checks after the repair rounds the run allows.",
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
                remaining_stages: Vec::new(),
            }),
        };
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version: next.protocol_version().into(),
                run_token: self.tokens.seal(&next)?,
                decision,
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: None,
            watermark_ids: Vec::new(),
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
            let child = RunClaims {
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
                depth: child_depth,
                pending_children: Vec::new(),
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
                flags_ext: parent.flags_ext & FLAG_EXT_PERSISTENT_MASK,
            };
            let directive = self.compile_directive(pack, child_wf, &child, None, now_ms)?;
            watermark_ids.push(directive.watermark_id.clone());
            children.push(SubWorkflowSpawn {
                child_run_id: child_id.to_string(),
                child_run_token: self.tokens.seal(&child)?,
                workflow_id: child_wf.workflow_id.clone(),
                role: sp.role,
                depth: child_depth,
                directive,
            });
            ids.push(child_id);
        }
        parent.pending_children = ids;
        // Parents waiting on long-running children have no expiry deadline.
        parent.expires_at_ms = 0;
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version: parent.protocol_version().into(),
                run_token: self.tokens.seal(&parent)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: parent.step_seq,
                    stage_id: stage.stage_id.clone(),
                    await_all: stage.await_all,
                    children,
                }),
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: Some(stage.stage_id.clone()),
            watermark_ids,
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

    fn compile_directive(
        &self,
        pack: &CompiledPack,
        wf: &CompiledWorkflow,
        claims: &RunClaims,
        prior: Option<&StepReceipt>,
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
                step_kind: None,
                narration: None,
                timeout_ms: None,
                poll_interval_ms: None,
                retry_policy: None,
                approval_policy: None,
                output_schema: None,
                review_vote: None,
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
        let (_, wf) = self.registry.resolve_pinned(
            &claims.pack_version,
            &claims.workflow_id,
            &claims.workflow_version,
        )?;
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
                validate_receipt(r)?;
                let (s, f) = score_plan(r);
                (s, f, &g.plan)
            }
            EvaluateKind::Gate => {
                let r = need_receipt()?;
                validate_receipt(r)?;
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
    pub step_kind: Option<StepKind>,
    pub narration: Option<NarrationCue>,
    pub timeout_ms: Option<u64>,
    pub poll_interval_ms: Option<u64>,
    pub retry_policy: Option<StepRetryPolicy>,
    pub approval_policy: Option<StepApprovalPolicy>,
    pub output_schema: Option<String>,
    pub review_vote: Option<bool>,
}

/// Fallback `max_turns` for older Desktop clients (and in-flight runs started
/// before `CAPABILITY_OPTIONAL_MAX_TURNS`) whose `ExactCall::ProviderTurn`
/// decoder requires the field, used when a stage has no specific historical
/// budget. New clients declaring `optional_max_turns` receive `None` (field
/// omitted on the wire).
pub const LEGACY_DEFAULT_MAX_TURNS: u16 = 40;

/// Historical per-(workflow, stage, provider call) `max_turns` compatibility table for legacy
/// Desktop clients that require an integer `max_turns` field on `ExactCall::ProviderTurn`.
///
/// Generated directly from the pre-change Lite reference packs (`pack.json` / `pack-1.1.0.json`)
/// and Full Brain Elsa cell policies (`DesktopCyclePolicy`, `DesktopCodingPolicy`,
/// `DesktopDebugPolicy`, `DesktopRequirementsPolicy`, `DesktopTriagePolicy`,
/// `DesktopReviewSettle`). The Elsa rows were checked against Tam-ma/tamma at `50fce92c^`
/// (the last commit before those policies dropped fixed turn limits). Only invoked when `!claims.optional_max_turns` and the backend
/// emitted `max_turns: None`; new clients never receive these numbers.
pub fn legacy_max_turns_for_call(
    workflow_id: &str,
    stage_id: &str,
    role: Role,
    provider_call_index: usize,
) -> u16 {
    let wf = workflow_id.trim().to_ascii_lowercase();
    let st = stage_id.trim().to_ascii_lowercase();
    match (wf.as_str(), st.as_str()) {
        // Lite reference packs (`pack.json` and `pack-1.1.0.json`)
        ("issue-to-pr", "implement") => 60,
        ("issue-to-pr", "verify") => 20,
        ("issue-to-pr", "review") => 30,
        ("issue-to-pr", "clarify" | "plan" | "repair") => 40,
        ("bugfix-fast", "reproduce" | "fix" | "check") => 40,
        ("parallel-feature", "plan" | "delegate" | "integrate") => 40,
        ("subtask", "execute" | "check") => 40,
        ("recursive-decompose", "assess" | "split" | "solve" | "merge") => 40,

        // Full Brain: DesktopCyclePolicy (`desktop-issue-cycle`, `desktop-subtask`)
        ("desktop-issue-cycle" | "desktop-subtask", "plan") => 24,
        ("desktop-issue-cycle" | "desktop-subtask", "implement") => 60,
        ("desktop-issue-cycle" | "desktop-subtask", "repair" | "sync") => 40,
        ("desktop-issue-cycle" | "desktop-subtask", "review") => 24,
        ("desktop-issue-cycle" | "desktop-subtask", "accept") => {
            match (role, provider_call_index) {
                (Role::Tester, 0) => 24,
                (Role::Reviewer, _) => 12,
                (_, 0) => 24,
                _ => 12,
            }
        }

        // Full Brain: DesktopCodingPolicy (`desktop-coding`)
        ("desktop-coding", "design") => 24,
        ("desktop-coding", "red") => 40,
        ("desktop-coding", "green") => 60,
        ("desktop-coding", "red_review") => 16,
        ("desktop-coding", "refactor") => 40,
        ("desktop-coding", "verify" | "self_review") => 24,

        // Full Brain: DesktopDebugPolicy (`desktop-debug`)
        ("desktop-debug", "intake" | "root_cause") => 12,
        ("desktop-debug", "gather" | "instrument") => 32,
        ("desktop-debug", "reproduce" | "experiment") => 40,
        ("desktop-debug", "hypothesize" | "verify" | "review") => 24,
        ("desktop-debug", "root_cause_review") => 16,
        ("desktop-debug", "fix") => 60,

        // Full Brain: DesktopRequirementsPolicy (`desktop-requirements`)
        ("desktop-requirements", "assess" | "ask" | "incorporate") => 8,
        ("desktop-requirements", "write") => 16,

        // Full Brain: DesktopTriagePolicy (`desktop-triage`)
        ("desktop-triage", "triage.context") => 24,
        (
            "desktop-triage",
            "ambiguity.score" | "ambiguity.ask" | "ambiguity.fold" | "decision.ac",
        ) => 8,
        ("desktop-triage", "decision.draft") => 12,
        ("desktop-triage", s) if s.starts_with("decision.review.") => 16,
        ("desktop-triage", "split.decompose") => 16,

        // Shared DesktopReviewSettle stages across any workflow
        (_, "settle" | "settle_orchestrator") => 8,

        // Any other workflow/stage defaults to the historical fallback (40).
        _ => LEGACY_DEFAULT_MAX_TURNS,
    }
}

/// The single path every directive takes to the client, whichever backend
/// produced it: append the per-seat watermark, materialize a wire-compatible
/// `max_turns` ONLY for legacy clients that have not declared
/// `optional_max_turns`, compute `directive_hash` and stamp the expiry from
/// the sealed claims.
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
        step_kind,
        narration,
        timeout_ms,
        poll_interval_ms,
        retry_policy,
        approval_policy,
        output_schema,
        review_vote,
    } = parts;
    let exact_calls: Vec<tamma_brain_protocol::ExactCall> = if claims.optional_max_turns {
        exact_calls.to_vec()
    } else {
        let mut provider_call_idx = 0usize;
        exact_calls
            .iter()
            .cloned()
            .map(|call| match call {
                tamma_brain_protocol::ExactCall::ProviderTurn {
                    role,
                    tier,
                    allowed_tools,
                    max_turns,
                    timeout_ms,
                } => {
                    let idx = provider_call_idx;
                    provider_call_idx += 1;
                    tamma_brain_protocol::ExactCall::ProviderTurn {
                        role,
                        tier,
                        allowed_tools,
                        max_turns: Some(max_turns.unwrap_or_else(|| {
                            legacy_max_turns_for_call(&claims.workflow_id, stage_id, role, idx)
                        })),
                        timeout_ms,
                    }
                }
                other => other,
            })
            .collect()
    };
    let (agreements, watermark_id) =
        watermark.embed(&claims.tenant_id, &claims.seat_id, &step_id, now_ms);
    brief.push('\n');
    brief.push_str(&agreements);
    let exact = serde_json::to_vec(&exact_calls).map_err(|e| CoreError::Internal(e.to_string()))?;
    let checks = acceptance_checks.join("\u{1f}");
    let has_v3_fields = step_kind.is_some()
        || narration.is_some()
        || timeout_ms.is_some()
        || poll_interval_ms.is_some()
        || retry_policy.is_some()
        || approval_policy.is_some()
        || output_schema.is_some()
        || review_vote.is_some();
    let v3_meta = if has_v3_fields {
        serde_json::to_vec(&(
            step_kind,
            &narration,
            timeout_ms,
            poll_interval_ms,
            &retry_policy,
            &approval_policy,
            &output_schema,
            review_vote,
        ))
        .map_err(|e| CoreError::Internal(e.to_string()))?
    } else {
        Vec::new()
    };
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
    ];
    let role_tier = format!("{role:?}{tier:?}");
    hash_parts.extend_from_slice(&[
        role_tier.as_bytes(),
        b"\0",
        brief.as_bytes(),
        b"\0",
        checks.as_bytes(),
        b"\0",
        &exact,
        &max_retries_bytes,
        &expires_bytes,
    ]);
    if has_v3_fields {
        hash_parts.push(b"\0v3\0");
        hash_parts.push(&v3_meta);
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
        step_kind,
        narration,
        timeout_ms,
        poll_interval_ms,
        retry_policy,
        approval_policy,
        output_schema,
        review_vote,
    })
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
        let flags_outcome = if child.flags & FLAG_COMPLETED != 0 {
            ChildOutcome::Completed
        } else if child.flags & FLAG_ESCALATED != 0 {
            ChildOutcome::Escalated
        } else {
            ChildOutcome::Halted
        };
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
fn has_non_terminal_retry_fallback(stage: &CompiledStage, is_v2: bool) -> bool {
    match stage.on_exhausted {
        Target::Goto(_) => true,
        Target::Escalate => {
            stage.kind == StageKind::Deliver && is_v2 && stage.on_denied != Target::Escalate
        }
        Target::Complete | Target::Retry | Target::Halt => false,
    }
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

fn option(id: &str, label: &str) -> WaitOption {
    WaitOption {
        id: id.into(),
        label: label.into(),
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
                option("approve", "Approve and run it"),
                option("deny", "Deny (use the fallback)"),
                option("abort", "Cancel request"),
            ],
        ),
        "review_approval_unknown" => (
            HumanWaitKind::Escalation,
            format!("Stage '{stage_id}' did not report review approval. Choose how to proceed."),
            vec![
                option("approve", "Approve and continue"),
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
