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
    limits as L, AutonomyLevel, BudgetHint, ChildOutcome, Decision, EscalationDirective,
    EvaluateKind, EvaluateRequest, EvaluateResponse, Finding, GateVerdict, HaltCode, HaltReason,
    IssueContext, ModelTier, NextStepRequest, NextStepResponse, OrcDecideRequest,
    OrcDecideResponse, ProviderSelection, ReceiptStatus, Role, RunSummary, SpawnSubWorkflows,
    StartRunRequest, StartRunResponse, StepDirective, StepReceipt, SubWorkflowSpawn,
    PROTOCOL_VERSION,
};
use uuid::Uuid;

use crate::{
    auth::AuthContext,
    compiler::{compile_brief, BriefContext},
    pack::{
        Band, CompiledPack, CompiledStage, CompiledWorkflow, PlaybookRegistry, StageKind, Target,
    },
    token::{
        CompactIssue, RunClaims, TokenCodec, FLAG_COMPLETED, FLAG_ESCALATED, FLAG_HALTED,
        FLAG_TERMINAL, MAX_TOKEN_CHARS,
    },
    util::{ct_eq, is_hex_sha256, is_valid_id, sanitize_line, sanitize_text, sha256},
    watermark::Watermarker,
    CoreError, CoreResult,
};

/// Classified result of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Revise,
    Blocked,
}

pub struct Engine {
    registry: Arc<PlaybookRegistry>,
    tokens: TokenCodec,
    watermark: Watermarker,
}

/// Result of `advance`, with metadata for audit/telemetry.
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
    Ok(())
}

/// Classify a receipt against a (non fan-out) stage's requirements.
pub fn classify(stage: &CompiledStage, r: &StepReceipt) -> Outcome {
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
            if !req
                .documents
                .iter()
                .all(|k| r.documents.iter().any(|d| d.kind == *k))
            {
                return Outcome::Fail;
            }
            if stage.kind == StageKind::Review {
                return match r.review_approved {
                    Some(true) => Outcome::Pass,
                    Some(false) => revise_or_fail,
                    None => Outcome::Fail,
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
        if !is_valid_id(&req.workflow_id) {
            return Err(CoreError::BadRequest("invalid workflow_id".into()));
        }
        let issue = compact_issue(&req.issue)?;
        let (pack, wf) = self
            .registry
            .resolve_new(&auth.tenant_id, &req.workflow_id)?;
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
            flags: 0,
            prev_receipt_hash: genesis(&run_id),
            parent_run_id: None,
            depth: 0,
            pending_children: Vec::new(),
            run_started_ms: now_ms,
            issued_at_ms: now_ms,
            expires_at_ms: step_expiry(&wf, now_ms, now_ms),
            issue,
            pool: auth.pool,
            cell_id: None,
            cell: None,
        };
        let directive = self.compile_directive(&pack, &wf, &claims, None, now_ms)?;
        Ok(StartRunResponse {
            protocol_version: PROTOCOL_VERSION.into(),
            run_id: run_id.to_string(),
            pack_version: pack.version_tag.clone(),
            workflow_version: wf.version.clone(),
            run_token: self.tokens.seal(&claims)?,
            directive,
        })
    }

    /// Open a run token and check it is bound to the caller's seat + device.
    pub fn open_bound(
        &self,
        auth: &AuthContext,
        sealed: &str,
        now_ms: u64,
    ) -> CoreResult<RunClaims> {
        let c = self.tokens.open(sealed, now_ms)?;
        Self::verify_binding(auth, c)
    }

    /// Open a run token for `POST /v1/workflows/respond` with `resume_state`,
    /// allowing an expired step token through as long as the run is still
    /// within its total `run_ttl_ms` so the gateway can notify the cell to
    /// terminate the parked workflow cleanly with `wait_expired` / `run_expired`.
    pub fn open_bound_for_resume(
        &self,
        auth: &AuthContext,
        sealed: &str,
        now_ms: u64,
        run_ttl_ms: u64,
    ) -> CoreResult<RunClaims> {
        let c = self.tokens.open_unchecked_expiry(sealed)?;
        let c = Self::verify_binding(auth, c)?;
        if now_ms >= c.run_started_ms.saturating_add(run_ttl_ms) {
            return Err(CoreError::RunTokenExpired);
        }
        Ok(c)
    }

    fn verify_binding(auth: &AuthContext, c: RunClaims) -> CoreResult<RunClaims> {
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
        Ok(c)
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
        next.step_seq = claims.step_seq.saturating_add(1);
        next.pending_children.clear();
        next.issued_at_ms = now_ms;

        if now_ms >= claims.run_started_ms.saturating_add(wf.limits.run_ttl_ms) {
            return self.terminal_halt(
                next,
                &wf,
                HaltCode::RunExpired,
                "run exceeded its time budget",
                now_ms,
            );
        }
        if next.total_steps >= wf.limits.max_total_steps {
            return self.terminal_halt(
                next,
                &wf,
                HaltCode::StepBudgetExhausted,
                "run exceeded its step budget",
                now_ms,
            );
        }

        let outcome = if stage.kind == StageKind::Fanout {
            self.fan_in(&claims, stage, &req.receipt, now_ms)?
        } else {
            if !req.receipt.child_summaries.is_empty() {
                return Err(CoreError::BadRequest(
                    "child_summaries are only valid at fan-in".into(),
                ));
            }
            classify(stage, &req.receipt)
        };
        let (target, reason) = match outcome {
            Outcome::Pass => (stage.on_pass, "stage_passed"),
            Outcome::Fail => (stage.on_fail, "stage_failed"),
            Outcome::Revise => (
                stage.on_revise.unwrap_or(stage.on_fail),
                "revision_requested",
            ),
            Outcome::Blocked => (Target::Escalate, "blocked"),
        };
        self.route(&pack, &wf, next, target, reason, Some(&req.receipt), now_ms)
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
        // Bounded: depth-limit redirects and exhausted retries resolve in a
        // handful of hops; a cap guards against pathological packs.
        for _ in 0..8 {
            let cur = &wf.stages[next.stage_idx as usize];
            match target {
                Target::Retry => {
                    if next.retry_count < cur.max_retries {
                        next.retry_count += 1;
                        return self.execute(pack, wf, next, prior, now_ms);
                    }
                    target = cur.on_exhausted;
                    reason = "retries_exhausted";
                }
                Target::Goto(j) => {
                    if j <= next.stage_idx {
                        next.loop_count = next.loop_count.saturating_add(1);
                        if next.loop_count > wf.limits.max_loops {
                            target = Target::Escalate;
                            reason = "loop_budget_exhausted";
                            continue;
                        }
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
                Target::Escalate => return self.terminal(next, wf, FLAG_ESCALATED, reason, now_ms),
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
        next.expires_at_ms = step_expiry(wf, next.run_started_ms, now_ms);
        let directive = self.compile_directive(pack, wf, &next, prior, now_ms)?;
        let wm = directive.watermark_id.clone();
        let stage_id = directive.stage_id.clone();
        Ok(Advanced {
            response: NextStepResponse {
                protocol_version: PROTOCOL_VERSION.into(),
                run_token: self.tokens.seal(&next)?,
                decision: Decision::Execute(directive),
            },
            next_stage_id: Some(stage_id),
            watermark_ids: vec![wm],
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
        });
        Ok(a)
    }

    fn terminal(
        &self,
        mut next: RunClaims,
        wf: &CompiledWorkflow,
        outcome_flag: u8,
        reason: &'static str,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        next.flags = FLAG_TERMINAL | outcome_flag;
        // Terminal tokens double as child completion proofs: give the parent
        // the full run budget to collect sibling results.
        next.expires_at_ms = now_ms.saturating_add(wf.limits.run_ttl_ms);
        let stage_id = wf.stages[next.stage_idx as usize].stage_id.clone();
        let decision = match outcome_flag {
            FLAG_COMPLETED => Decision::Complete(RunSummary {
                run_id: next.run_id.to_string(),
                parent_run_id: next.parent_run_id.map(|p| p.to_string()),
                steps_executed: next.total_steps as u32,
                receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                outcome: None,
            }),
            FLAG_ESCALATED => Decision::Escalate(EscalationDirective {
                stage_id,
                reason_code: reason.into(),
                message: match reason {
                    "retries_exhausted" => "The stage did not succeed within its retry budget.",
                    "loop_budget_exhausted" => "The run exceeded its repair/review loop budget.",
                    "blocked" => "The step reported it is blocked and needs human input.",
                    "max_workflow_depth" => "Sub-workflow depth limit reached.",
                    _ => "Human review required.",
                }
                .into(),
            }),
            _ => Decision::Halt(HaltReason {
                code: HaltCode::PolicyViolation,
                message: "halted".into(),
            }),
        };
        Ok(Advanced {
            response: NextStepResponse {
                protocol_version: PROTOCOL_VERSION.into(),
                run_token: self.tokens.seal(&next)?,
                decision,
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
                flags: 0,
                prev_receipt_hash: genesis(&child_id),
                parent_run_id: Some(parent.run_id),
                depth: child_depth,
                pending_children: Vec::new(),
                run_started_ms: now_ms,
                issued_at_ms: now_ms,
                expires_at_ms: step_expiry(child_wf, now_ms, now_ms),
                issue,
                pool: parent.pool,
                cell_id: parent.cell_id.clone(),
                cell: None,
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
        // The parent waits for its children: keep it alive for the run budget.
        parent.expires_at_ms = parent.run_started_ms.saturating_add(wf.limits.run_ttl_ms);
        Ok(Advanced {
            response: NextStepResponse {
                protocol_version: PROTOCOL_VERSION.into(),
                run_token: self.tokens.seal(&parent)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: parent.step_seq,
                    stage_id: stage.stage_id.clone(),
                    await_all: stage.await_all,
                    children,
                }),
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
        let ctx = BriefContext {
            issue: &claims.issue,
            prior,
            attempt: claims.retry_count + 1,
            max_attempts: stage.max_retries + 1,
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
                let (s, f) = score_gate(r);
                (s, f, &g.gate)
            }
        };
        let score = (score.clamp(0.0, 1.0) * 100.0).round() / 100.0;
        let verdict = if score >= band.pass_at {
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
            protocol_version: PROTOCOL_VERSION.into(),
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
            protocol_version: PROTOCOL_VERSION.into(),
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
}

/// The single path every directive takes to the client, whichever backend
/// produced it: append the per-seat watermark, compute `directive_hash` and
/// stamp the expiry from the sealed claims.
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
    } = parts;
    let (agreements, watermark_id) =
        watermark.embed(&claims.tenant_id, &claims.seat_id, &step_id, now_ms);
    brief.push('\n');
    brief.push_str(&agreements);
    let exact = serde_json::to_vec(exact_calls).map_err(|e| CoreError::Internal(e.to_string()))?;
    let checks = acceptance_checks.join("\u{1f}");
    let directive_hash = hex::encode(sha256(&[
        step_id.as_bytes(),
        b"\0",
        &claims.step_seq.to_le_bytes(),
        stage_id.as_bytes(),
        b"\0",
        pack_version.as_bytes(),
        b"\0",
        workflow_version.as_bytes(),
        b"\0",
        format!("{role:?}{tier:?}").as_bytes(),
        b"\0",
        brief.as_bytes(),
        b"\0",
        checks.as_bytes(),
        b"\0",
        &exact,
        &[max_retries],
        &claims.expires_at_ms.to_le_bytes(),
    ]));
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
        exact_calls: exact_calls.to_vec(),
        max_retries,
        directive_hash,
        expires_at_ms: claims.expires_at_ms,
        watermark_id,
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
        let child = tokens
            .open(&s.completion_proof, now_ms)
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

fn step_expiry(wf: &CompiledWorkflow, run_started_ms: u64, now_ms: u64) -> u64 {
    bounded_expiry(
        wf.limits.step_ttl_ms,
        wf.limits.run_ttl_ms,
        run_started_ms,
        now_ms,
    )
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

/// Quality gate over a step receipt.
pub fn score_gate(r: &StepReceipt) -> (f32, Vec<Finding>) {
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
    if r.review_approved != Some(false) {
        s += 0.1;
    } else {
        f.push(finding(
            "review_changes_requested",
            "Review requested changes.",
        ));
    }
    (s.clamp(0.0, 1.0), f)
}

#[cfg(test)]
mod tests;
