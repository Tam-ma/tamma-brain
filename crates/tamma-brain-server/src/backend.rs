//! Workflow execution backends.
//!
//! The gateway (auth, entitlement, rate limits, DPoP, run-token sealing,
//! idempotency, watermarking) is identical for every backend; only *who
//! decides the next step* differs:
//!
//! * [`PackEngineBackend`] — the in-process deterministic pack engine
//!   (default; `TAMMA_BRAIN_BACKEND=pack`).
//! * [`ElsaCellBackend`] — forwards to the tenant's pinned .NET
//!   `Tamma.ElsaServer` cell over signed internal HTTP
//!   (`TAMMA_BRAIN_BACKEND=elsa_cells`).
//!
//! Handlers only ever call a backend *after* the request has been
//! authenticated, entitlement-checked and rate-limited, so a Free-tier seat
//! can never cause traffic to an Elsa cell.

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{de::DeserializeOwned, Serialize};
use tamma_brain_core::{
    auth::AuthContext,
    cells::{CellDirectory, CellServiceKey, SignedRequest},
    engine::{
        compact_issue, derive_step_id, finalize_directive, genesis_hash, validate_receipt,
        verify_child_proofs, Advanced, DirectiveParts, Engine,
    },
    run_events::RunScopedEvent,
    store::InMemoryRunEventLog,
    token::{
        CellCursor, CompactIssue, RunClaims, FLAG_AWAITING_HUMAN, FLAG_COMPLETED, FLAG_ESCALATED,
        FLAG_EXT_FULL_V3_CAP, FLAG_EXT_PERSISTENT_MASK, FLAG_EXT_PROTOCOL_V3,
        FLAG_EXT_WAIT_ANSWER_STAYS_LOCAL, FLAG_HALTED, FLAG_NOT_DELIVERED, FLAG_PROTOCOL_V2,
        FLAG_TERMINAL, MAX_PENDING_CHILDREN,
    },
    util::{ct_eq, is_hex_sha256, is_valid_id, sanitize_line, sanitize_text, sha256},
    CoreError, CoreResult,
};
use tamma_brain_protocol::{
    admin::{CellInfo, CellStatus},
    check_capabilities, client_accepts_full_v3, client_accepts_optional_max_turns,
    internal::{
        InternalActiveRun, InternalActiveRunsResponse, InternalAwaitHuman, InternalCaller,
        InternalCellActiveRequest, InternalCellCancelRequest, InternalCellDecision,
        InternalCellDirectiveResponse, InternalCellEraseSeatRequest, InternalCellEvaluateRequest,
        InternalCellEventsRequest, InternalCellFireTriggerRequest, InternalCellInterveneRequest,
        InternalCellNextStepRequest, InternalCellOrcRequest, InternalCellPendingTriggersRequest,
        InternalCellRespondRequest, InternalCellStartRequest, InternalCellTriggerDecision,
        InternalChildResult, InternalCompleteBody, InternalEraseSeatResponse, InternalStep,
        ERROR_SEAT_BUSY, HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID, HEADER_TS,
        PATH_ACTIVE, PATH_CANCEL, PATH_ERASE_SEAT, PATH_EVALUATE, PATH_EVENTS, PATH_INTERVENE,
        PATH_NEXT_STEP, PATH_ORC_DECIDE, PATH_RESPOND, PATH_START, PATH_TRIGGERS_FIRE,
        PATH_TRIGGERS_PENDING,
    },
    limits as L,
    triage::{
        answers_stay_local, check_receipt_fields, is_closed_vocabulary_workflow, needs_run_context,
        requires_full_v3,
    },
    ActiveRun, ActiveRunsRequest, ActiveRunsResponse, ActiveWait, AwaitHumanDirective,
    CancelRunRequest, CellPool, Decision, DocumentSummary, DueTrigger, EscalationDirective,
    EvaluateRequest, EvaluateResponse, ExactCall, Finding, FireTriggerRequest, HaltCode,
    HaltReason, InsistenceContext, InterveneRequest, InterveneResponse, IssueContext, NarrationCue,
    NextStepRequest, NextStepResponse, OrcDecideRequest, OrcDecideResponse, PendingTriggerKind,
    PendingTriggersRequest, PendingTriggersResponse, RespondRequest, RunContext, RunEventsRequest,
    RunEventsResponse, RunOutcome, RunSummary, SeatTier, SpawnSubWorkflows, StageRef,
    StartRunRequest, StartRunResponse, StepDirective, SubWorkflowSpawn, TriggerDecision,
    WaitOption, WaitQuestion, WaitingFor, PROTOCOL_VERSION, PROTOCOL_VERSION_V2,
    PROTOCOL_VERSION_V3,
};
use uuid::Uuid;

/// Boxed `Send` future (keeps the trait object-safe).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Which backend is serving workflow decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Pack,
    ElsaCells,
}

/// Executes workflow decisions for already-authenticated, entitled callers.
///
/// `advance`, `evaluate` and `orc_decide` receive claims that the gateway has
/// already opened and bound to the caller (seat, device **and pool**).
pub trait WorkflowBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    /// Total run TTL (ms) enforced for client-suspended resumes and completion proofs.
    fn run_ttl_ms(&self) -> u64 {
        24 * 60 * 60_000
    }

    /// Drop expired in-memory state (run events). Called by the gateway's
    /// maintenance task, so it expires even when no run is started.
    fn purge_expired(&self, _now_ms: u64) -> usize {
        0
    }

    /// Persist per-run lifecycle events once the caller has atomically claimed
    /// the step in the idempotency / high-water store. No-op for Elsa cells,
    /// which maintain their own event ledger.
    fn record_events(&self, _events: Vec<RunScopedEvent>, _now_ms: u64) {}

    fn start<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a StartRunRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<StartRunResponse>>;

    fn advance<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a NextStepRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>>;

    fn respond<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a RespondRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>>;

    fn events<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a RunEventsRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<RunEventsResponse>>;

    fn evaluate<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a EvaluateRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<EvaluateResponse>>;

    fn orc_decide<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a OrcDecideRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<OrcDecideResponse>>;

    /// The seat's unfinished root runs. The pack engine keeps none
    /// server-side, so it answers an empty list.
    fn active<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        _req: &'a ActiveRunsRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<ActiveRunsResponse>> {
        Box::pin(std::future::ready(Ok(ActiveRunsResponse {
            protocol_version: PROTOCOL_VERSION_V2.into(),
            runs: Vec::new(),
        })))
    }

    /// Account deletion: delete the seat's runs wherever this backend keeps
    /// them. `Ok` only when every place confirmed; any doubt is an error so
    /// the caller does not report the seat erased. The pack engine keeps no
    /// per-seat run state server-side (its run events are keyed by run and
    /// expire), so it has nothing to erase.
    fn erase_seat<'a>(
        &'a self,
        _tenant: &'a str,
        _seat: &'a str,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<SeatErasure>> {
        Box::pin(std::future::ready(Ok(SeatErasure::default())))
    }

    /// End a root or child run (`halt`, code `cancelled`), or report how it
    /// already ended.
    fn cancel<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        _claims: RunClaims,
        _req: &'a CancelRunRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        Box::pin(std::future::ready(Err(CoreError::UnsupportedInPool)))
    }

    /// Evaluate a Full-mode v3 trigger (`POST /v1/triggers/fire`).
    fn fire_trigger<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        _req: &'a FireTriggerRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<TriggerDecision>> {
        Box::pin(std::future::ready(Err(CoreError::UnsupportedInPool)))
    }

    /// Poll promoted Full-mode v3 pending triggers (`POST /v1/triggers/pending`).
    fn pending_triggers<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        _req: &'a PendingTriggersRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<PendingTriggersResponse>> {
        Box::pin(std::future::ready(Err(CoreError::UnsupportedInPool)))
    }

    /// Deliver a mid-run user intervention (`POST /v1/workflows/intervene`).
    fn intervene<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        _claims: RunClaims,
        _req: &'a InterveneRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<InterveneResponse>> {
        Box::pin(std::future::ready(Err(CoreError::UnsupportedInPool)))
    }
}

/// What a backend's seat erase did. Counts only, no identifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeatErasure {
    /// Cells that confirmed the erase.
    pub cells: usize,
    /// Workflow instances the cells deleted.
    pub deleted: u64,
}

/// Bounded retry of a cell's `503 seat_busy` during a seat erase.
#[derive(Debug, Clone, Copy)]
pub struct EraseRetry {
    /// Calls per cell, the first included.
    pub max_attempts: u32,
    /// Wait before the second call; doubles after each busy answer.
    pub first_backoff: Duration,
    pub max_backoff: Duration,
    /// Wall-clock budget for the cells (every attempt and wait; each
    /// attempt's HTTP timeout is what is left of it, since a cell may hold a
    /// busy answer for 2 s per locked run). Kept under the erase route's
    /// timeout ([`ERASE_ROUTE_TIMEOUT`](crate::routes::ERASE_ROUTE_TIMEOUT))
    /// so the caller gets a clean 503.
    pub deadline: Duration,
}

impl Default for EraseRetry {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            first_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
            deadline: Duration::from_secs(15),
        }
    }
}

// ---------------------------------------------------------------------------
// Pack engine
// ---------------------------------------------------------------------------

/// In-process deterministic pack engine (zero-network, sub-millisecond).
/// Serves Tamma AI Lite: human waits, resumes, per-action delivery outcomes and
/// run events are implemented here on the same protocol as the Elsa cells.
pub struct PackEngineBackend {
    engine: Arc<Engine>,
    events: InMemoryRunEventLog,
    starts: std::sync::atomic::AtomicU64,
}

impl PackEngineBackend {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            events: InMemoryRunEventLog::default(),
            starts: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn record(&self, events: Vec<RunScopedEvent>, now_ms: u64) {
        for (run_id, ev) in events {
            self.events.append(&run_id, ev, now_ms);
        }
    }
}

impl WorkflowBackend for PackEngineBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Pack
    }

    fn run_ttl_ms(&self) -> u64 {
        tamma_brain_core::store::DEFAULT_HIGH_WATER_TTL_MS
    }

    fn purge_expired(&self, now_ms: u64) -> usize {
        self.events.purge_expired(now_ms)
    }

    fn record_events(&self, events: Vec<RunScopedEvent>, now_ms: u64) {
        self.record(events, now_ms);
    }

    fn start<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a StartRunRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<StartRunResponse>> {
        let res = self.engine.start_run(ctx, req, now_ms);
        if res.is_ok() {
            let n = self
                .starts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n % 1024 == 1023 {
                self.events.purge_expired(now_ms);
            }
        }
        Box::pin(std::future::ready(res))
    }

    fn advance<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a NextStepRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        if claims.cell.is_some() {
            // A token minted by the Elsa backend cannot drive the pack engine.
            return Box::pin(std::future::ready(Err(CoreError::InvalidRunToken)));
        }
        Box::pin(std::future::ready(self.engine.advance(claims, req, now_ms)))
    }

    fn respond<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a RespondRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        if claims.cell.is_some() {
            return Box::pin(std::future::ready(Err(CoreError::InvalidRunToken)));
        }
        Box::pin(std::future::ready(self.engine.respond(claims, req, now_ms)))
    }

    fn events<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a RunEventsRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<RunEventsResponse>> {
        if claims.cell.is_some() {
            return Box::pin(std::future::ready(Err(CoreError::InvalidRunToken)));
        }
        let run_id = claims.run_id.to_string();
        Box::pin(std::future::ready(Ok(RunEventsResponse {
            run_context: None,
            protocol_version: claims.protocol_version().into(),
            events: self.events.list(&run_id, req.after_seq, now_ms),
            run_id,
            workflow_version: claims.workflow_version.clone(),
        })))
    }

    fn evaluate<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a EvaluateRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<EvaluateResponse>> {
        Box::pin(std::future::ready(self.engine.evaluate(claims, req)))
    }

    fn orc_decide<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a OrcDecideRequest,
        _now_ms: u64,
    ) -> BoxFut<'a, CoreResult<OrcDecideResponse>> {
        Box::pin(std::future::ready(self.engine.orc_decide(claims, req)))
    }

    fn cancel<'a>(
        &'a self,
        _ctx: &'a AuthContext,
        claims: RunClaims,
        _req: &'a CancelRunRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        if claims.cell.is_some() {
            return Box::pin(std::future::ready(Err(CoreError::InvalidRunToken)));
        }
        Box::pin(std::future::ready(self.engine.cancel(claims, now_ms)))
    }
}

// ---------------------------------------------------------------------------
// Elsa cells
// ---------------------------------------------------------------------------

/// Bounds on what an Elsa cell may return.
const MAX_INSTANCE_ID_CHARS: usize = 128;
const MAX_BOOKMARK_CHARS: usize = 1024;
const MAX_VERSION_CHARS: usize = 64;
const MAX_BRIEF_CHARS: usize = 32_000;
const MAX_ACCEPTANCE_CHECKS: usize = 32;
const MAX_CHECK_CHARS: usize = 512;
const MAX_STEP_RETRIES: u8 = 10;
const MAX_FINDINGS: usize = 32;
const MAX_MESSAGE_CHARS: usize = 1_000;

/// Stages introduced in protocol v2 that v1 clients must NEVER receive.
const V2_ONLY_STAGES: &[&str] = &["push", "open_pull_request", "open_pr", "merge"];

/// Configuration for [`ElsaCellBackend`].
pub struct ElsaCellSettings {
    /// Pooled client from [`build_cell_http_client`].
    pub http: reqwest::Client,
    /// HMAC service key for the Desktop pool.
    pub desktop_key: Option<CellServiceKey>,
    /// HMAC service key for the SaaS pool (distinct from Desktop's).
    pub saas_key: Option<CellServiceKey>,
    /// Lifetime of a non-terminal step token.
    pub step_ttl_ms: u64,
    /// Bounded window within which a client-suspended or interrupted run may
    /// resume via `POST /v1/workflows/respond { resume_state }`.
    pub suspension_ttl_ms: u64,
    /// Total run budget (also the lifetime of terminal completion proofs).
    pub run_ttl_ms: u64,
    /// Upper bound on a cell response body.
    pub max_response_bytes: usize,
    /// Retry of `seat_busy` during a seat erase.
    pub erase_retry: EraseRetry,
}

impl ElsaCellSettings {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            desktop_key: None,
            saas_key: None,
            step_ttl_ms: 60 * 60_000,
            // Aligned with `step_ttl_ms` so a client-suspended resume window matches the step lifetime.
            suspension_ttl_ms: 60 * 60_000,
            run_ttl_ms: 24 * 60 * 60_000,
            max_response_bytes: 1024 * 1024,
            erase_retry: EraseRetry::default(),
        }
    }
}

/// Build the pooled gateway → cell HTTP client.
///
/// rustls only (no OpenSSL), HTTP/2 via ALPN on TLS (or prior knowledge for
/// h2c cells), **no redirects** and **no ambient proxies** (`HTTP(S)_PROXY`
/// is ignored so internal traffic can never be diverted), bounded connect and
/// total timeouts.
pub fn build_cell_http_client(
    connect_timeout: Duration,
    request_timeout: Duration,
    http2_prior_knowledge: bool,
) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(64)
        .tcp_nodelay(true)
        .user_agent("tamma-brain-gateway");
    if http2_prior_knowledge {
        b = b.http2_prior_knowledge();
    }
    b.build()
        .map_err(|_| "failed to build the Elsa cell HTTP client".to_string())
}

/// Forwards verified requests to the tenant's pinned Elsa cell.
pub struct ElsaCellBackend {
    engine: Arc<Engine>,
    cells: Arc<CellDirectory>,
    s: ElsaCellSettings,
}

fn opaque_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_graphic())
}

fn unavailable() -> CoreError {
    CoreError::CellUnavailable {
        retry_after_ms: tamma_brain_core::cells::DEFAULT_CELL_RETRY_AFTER_MS,
    }
}

fn upstream(msg: &'static str) -> CoreError {
    CoreError::CellUpstream(msg.to_string())
}

/// Expiry of a wait the cell asked for. `None` or `0` means no deadline (`0`),
/// passed through so clients never treat an unbounded wait as expired.
fn wait_expiry(cell_expires_at_ms: Option<u64>) -> u64 {
    cell_expires_at_ms.unwrap_or(0)
}

#[derive(serde::Deserialize)]
struct CellErrorCodeBody {
    /// Primary error code field emitted by `BrainCellEndpoints` (`{"error":"unknown_instance"}`).
    #[serde(default)]
    error: Option<String>,
    /// Legacy fallback error code field (`{"code":"unknown_instance"}`).
    #[serde(default)]
    code: Option<String>,
}

impl CellErrorCodeBody {
    /// Returns whichever of `code` or `error` is a valid identifier, preferring `code` so
    /// free-text `error` messages never mask a structured `code`.
    fn valid_code(self) -> Option<String> {
        self.code
            .filter(|c| is_valid_id(c))
            .or_else(|| self.error.filter(|e| is_valid_id(e)))
    }

    /// Whether either `error` or `code` matches `expected`.
    fn has_code(&self, expected: &str) -> bool {
        self.error.as_deref() == Some(expected) || self.code.as_deref() == Some(expected)
    }
}

async fn read_cell_error_body(resp: &mut reqwest::Response) -> Option<CellErrorCodeBody> {
    let mut err_buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if err_buf.len() + chunk.len() > 4096 {
            break;
        }
        err_buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<CellErrorCodeBody>(&err_buf).ok()
}

/// A `run_context` the cell echoed, or nothing if it is out of bounds.
fn bounded_context(c: Option<RunContext>) -> Option<RunContext> {
    c.filter(RunContext::is_bounded)
}

fn valid_narration(n: &NarrationCue) -> bool {
    !n.label.trim().is_empty()
        && n.label.chars().count() <= L::MAX_NARRATION_LABEL_CHARS
        && !n.message.trim().is_empty()
        && n.message.chars().count() <= L::MAX_NARRATION_MESSAGE_CHARS
        && n.why
            .as_deref()
            .map_or(true, |w| w.chars().count() <= L::MAX_NARRATION_WHY_CHARS)
}

fn sanitize_narration(n: NarrationCue) -> NarrationCue {
    NarrationCue {
        label: sanitize_line(&n.label, L::MAX_NARRATION_LABEL_CHARS),
        message: sanitize_text(&n.message, L::MAX_NARRATION_MESSAGE_CHARS),
        why: n.why.map(|w| sanitize_text(&w, L::MAX_NARRATION_WHY_CHARS)),
        importance: n.importance,
    }
}

fn valid_insistence(i: &InsistenceContext) -> bool {
    !i.why.trim().is_empty()
        && i.why.chars().count() <= L::MAX_INSISTENCE_CHARS
        && !i.risk_summary.trim().is_empty()
        && i.risk_summary.chars().count() <= L::MAX_INSISTENCE_CHARS
}

fn sanitize_insistence(i: InsistenceContext) -> InsistenceContext {
    InsistenceContext {
        level: i.level,
        why: sanitize_text(&i.why, L::MAX_INSISTENCE_CHARS),
        risk_summary: sanitize_text(&i.risk_summary, L::MAX_INSISTENCE_CHARS),
        is_follow_up: i.is_follow_up,
    }
}

fn valid_stage_ref(s: &StageRef) -> bool {
    is_valid_id(&s.stage_id)
        && !s.label.trim().is_empty()
        && s.label.chars().count() <= L::MAX_NARRATION_LABEL_CHARS
}

fn sanitize_stage_ref(s: StageRef) -> StageRef {
    StageRef {
        stage_id: s.stage_id,
        label: sanitize_line(&s.label, L::MAX_NARRATION_LABEL_CHARS),
    }
}

fn sanitize_stage_refs(stages: Vec<StageRef>) -> CoreResult<Vec<StageRef>> {
    if stages.len() > L::MAX_REMAINING_STAGES || !stages.iter().all(valid_stage_ref) {
        return Err(upstream("cell returned invalid remaining_stages"));
    }
    Ok(stages.into_iter().map(sanitize_stage_ref).collect())
}

fn build_await_human_directive(
    wait: InternalAwaitHuman,
    step_seq: u32,
    is_v3: bool,
) -> AwaitHumanDirective {
    let wire_expires_at_ms = wait_expiry(wait.expires_at_ms);
    let options = wait_options(wait.options);
    let assumed = wait.assumed.filter(|a| *a);
    let assumption_reason = assumed.and(wait.assumption_reason);
    AwaitHumanDirective {
        questions: wait_questions(wait.questions),
        wait_id: wait.wait_id,
        step_seq,
        stage_id: wait.stage_id,
        kind: wait.kind,
        reason_code: wait
            .reason_code
            .as_deref()
            .map(|r| sanitize_line(r, L::MAX_ID_CHARS)),
        question: sanitize_text(&wait.question, L::MAX_QUESTION_CHARS),
        options,
        action_key: wait.action_key,
        assumed,
        assumption_reason,
        expires_at_ms: wire_expires_at_ms,
        allow_auto_answer: is_v3 && wait.allow_auto_answer,
        answer_stays_local: is_v3 && wait.answer_stays_local,
        insistence: if is_v3 {
            wait.insistence.map(sanitize_insistence)
        } else {
            None
        },
        narration: if is_v3 {
            wait.narration.map(sanitize_narration)
        } else {
            None
        },
        poll_interval_ms: if is_v3 { wait.poll_interval_ms } else { None },
    }
}

fn build_complete_summary(
    claims: &RunClaims,
    parts: Option<CompleteParts>,
    is_v2_or_higher: bool,
    is_v3: bool,
) -> RunSummary {
    RunSummary {
        assumed: parts.as_ref().map(|p| p.assumed),
        assumption_reason: if is_v3 {
            parts.as_ref().and_then(|p| p.assumption_reason.clone())
        } else {
            None
        },
        narration: if is_v3 {
            parts.as_ref().and_then(|p| p.narration.clone())
        } else {
            None
        },
        stage_id: parts.as_ref().and_then(|p| p.stage_id.clone()),
        next_workflow_id: parts.as_ref().and_then(|p| p.next_workflow_id.clone()),
        document: parts.as_ref().and_then(|p| p.document.clone()),
        fix: parts.as_ref().and_then(|p| p.fix.clone()),
        regression_test: parts.as_ref().and_then(|p| p.regression_test.clone()),
        coding: parts.and_then(|p| p.coding),
        run_id: claims.run_id.to_string(),
        parent_run_id: claims.parent_run_id.map(|p| p.to_string()),
        steps_executed: claims.total_steps,
        receipt_chain_hash: hex::encode(claims.prev_receipt_hash),
        outcome: if is_v2_or_higher {
            Some(RunOutcome::Succeeded)
        } else {
            None
        },
    }
}

/// Exact calls as a run of the negotiated protocol may receive them.
///
/// v3 runs get every call as the cell sent it. v1/v2 clients decode the
/// pre-v3 `ExactCall` shape with `deny_unknown_fields`, so the v3-only
/// optional fields (`ProviderTurn.timeout_ms`, `VerifyGate.checks`,
/// `GitAction.base_ref` / `allow_detached`) are dropped, and a v3-only call
/// kind (`project_probe`, `hygiene_action`, `done_facts`, `tracker_action`)
/// is refused as an upstream contract violation.
fn exact_calls_for_protocol(calls: &[ExactCall], is_v3: bool) -> CoreResult<Vec<ExactCall>> {
    if is_v3 {
        return Ok(calls.to_vec());
    }
    calls
        .iter()
        .map(|c| match c {
            ExactCall::ProviderTurn {
                role,
                tier,
                allowed_tools,
                max_turns,
                ..
            } => Ok(ExactCall::ProviderTurn {
                role: *role,
                tier: *tier,
                allowed_tools: allowed_tools.clone(),
                max_turns: *max_turns,
                timeout_ms: None,
            }),
            ExactCall::VerifyGate {
                gate_id,
                required_checks,
                ..
            } => Ok(ExactCall::VerifyGate {
                gate_id: gate_id.clone(),
                required_checks: required_checks.clone(),
                checks: Vec::new(),
            }),
            ExactCall::GitAction { action_key, .. } => Ok(ExactCall::GitAction {
                action_key: action_key.clone(),
                base_ref: None,
                allow_detached: None,
            }),
            ExactCall::McpTool { .. } => Ok(c.clone()),
            ExactCall::ProjectProbe { .. }
            | ExactCall::HygieneAction { .. }
            | ExactCall::DoneFacts { .. }
            | ExactCall::TrackerAction { .. } => Err(upstream(
                "cell returned a v3-only exact call for a pre-v3 run",
            )),
        })
        .collect()
}

fn valid_wait(w: &InternalAwaitHuman) -> bool {
    is_valid_id(&w.wait_id)
        && is_valid_id(&w.stage_id)
        && w.question.chars().count() <= L::MAX_QUESTION_CHARS
        && w.options.len() <= L::MAX_WAIT_OPTIONS
        && w.options.iter().all(|o| {
            is_valid_id(&o.id)
                && !o.label.trim().is_empty()
                && o.label.chars().count() <= L::MAX_WAIT_OPTION_LABEL_CHARS
        })
        && w.action_key.as_deref().map_or(true, is_valid_id)
        && w.assumption_reason.as_deref().map_or(true, is_valid_id)
        && w.reason_code.as_deref().map_or(true, is_valid_id)
        && w.questions.as_ref().map_or(true, |qs| {
            qs.len() <= L::MAX_WAIT_QUESTIONS && qs.iter().all(WaitQuestion::is_bounded)
        })
        && w.insistence.as_ref().map_or(true, valid_insistence)
        && w.narration.as_ref().map_or(true, valid_narration)
}

fn wait_options(options: Vec<WaitOption>) -> Vec<WaitOption> {
    options
        .into_iter()
        .map(|o| WaitOption {
            id: o.id,
            label: sanitize_line(&o.label, L::MAX_WAIT_OPTION_LABEL_CHARS),
        })
        .collect()
}

fn wait_questions(qs: Option<Vec<WaitQuestion>>) -> Vec<WaitQuestion> {
    qs.unwrap_or_default()
        .into_iter()
        .map(|q| WaitQuestion {
            id: q.id.map(|i| sanitize_line(&i, L::MAX_ID_CHARS)),
            text: sanitize_text(&q.text, L::MAX_QUESTION_CHARS),
            options: q
                .options
                .iter()
                .map(|o| sanitize_line(o, L::MAX_WAIT_QUESTION_OPTION_CHARS))
                .collect(),
        })
        .collect()
}

/// Checked and sanitized `complete` body of a `desktop-requirements` run.
/// Checked and sanitized `complete` body (`desktop-requirements`,
/// `desktop-debug`, and triage naming `desktop-debug`).
struct CompleteParts {
    stage_id: Option<String>,
    document: Option<DocumentSummary>,
    assumed: bool,
    assumption_reason: Option<String>,
    narration: Option<NarrationCue>,
    next_workflow_id: Option<String>,
    fix: Option<DocumentSummary>,
    regression_test: Option<DocumentSummary>,
    coding: Option<serde_json::Map<String, serde_json::Value>>,
}

fn complete_doc(d: Option<DocumentSummary>) -> CoreResult<Option<DocumentSummary>> {
    match d {
        None => Ok(None),
        Some(d)
            if is_hex_sha256(&d.sha256)
                && d.summary.chars().count() <= L::MAX_DOCUMENT_SUMMARY_CHARS =>
        {
            Ok(Some(DocumentSummary {
                summary: sanitize_text(&d.summary, L::MAX_DOCUMENT_SUMMARY_CHARS),
                ..d
            }))
        }
        Some(_) => Err(upstream("cell returned an invalid complete body")),
    }
}

/// Evidence text stays on the computer: drop any `evidence` key a cell puts
/// in a coding result, at any depth.
fn strip_evidence(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            m.remove("evidence");
            m.values_mut().for_each(strip_evidence);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(strip_evidence),
        _ => {}
    }
}

fn complete_body(b: InternalCompleteBody) -> CoreResult<CompleteParts> {
    let id_ok = |v: &Option<String>| v.as_deref().map_or(true, is_valid_id);
    let coding_ok = b.coding.as_ref().map_or(true, |c| {
        serde_json::to_vec(c).is_ok_and(|v| v.len() <= L::MAX_CODING_RESULT_BYTES)
    });
    let narration_ok = b.narration.as_ref().map_or(true, valid_narration);
    if !id_ok(&b.stage_id)
        || !id_ok(&b.next_workflow_id)
        || !id_ok(&b.assumption_reason)
        || !coding_ok
        || !narration_ok
    {
        return Err(upstream("cell returned an invalid complete body"));
    }
    Ok(CompleteParts {
        stage_id: b.stage_id,
        document: complete_doc(b.document)?,
        assumed: b.assumed,
        assumption_reason: b.assumption_reason,
        narration: b.narration.map(sanitize_narration),
        next_workflow_id: b.next_workflow_id,
        fix: complete_doc(b.fix)?,
        regression_test: complete_doc(b.regression_test)?,
        coding: b.coding.map(|c| {
            let mut v = serde_json::Value::Object(c);
            strip_evidence(&mut v);
            match v {
                serde_json::Value::Object(m) => m,
                _ => serde_json::Map::new(),
            }
        }),
    })
}

/// One cell-reported run as a client sees it: no instance ids, no
/// bookmarks. `None` drops a run that breaks the bounds.
fn public_active_run(r: InternalActiveRun) -> Option<ActiveRun> {
    let waiting_for: WaitingFor = serde_json::from_value(r.waiting_for.as_str().into()).ok()?;
    if !is_valid_id(&r.run_id)
        || !is_valid_id(&r.workflow_id)
        || !opaque_ok(&r.workflow_version, MAX_VERSION_CHARS)
        || !is_valid_id(&r.stage_id)
    {
        return None;
    }
    let wait = match r.decision {
        Some(InternalCellDecision::AwaitHuman(w)) if waiting_for == WaitingFor::Human => {
            if !valid_wait(&w) {
                return None;
            }
            let assumed = w.assumed.filter(|a| *a);
            let assumption_reason = assumed.and(w.assumption_reason);
            Some(ActiveWait {
                wait_id: w.wait_id,
                stage_id: w.stage_id,
                kind: w.kind,
                reason_code: w.reason_code,
                question: sanitize_text(&w.question, L::MAX_QUESTION_CHARS),
                options: wait_options(w.options),
                questions: wait_questions(w.questions),
                action_key: w.action_key,
                assumed,
                assumption_reason,
                expires_at_ms: w.expires_at_ms.filter(|e| *e > 0),
            })
        }
        _ => None,
    };
    // Cells report child entries under the root's run id, which matches no
    // child token the client holds, so they are left out until cells and
    // gateway share child ids. `waiting_for: children` still says why.
    Some(ActiveRun {
        run_id: r.run_id,
        workflow_id: r.workflow_id,
        workflow_version: r.workflow_version,
        stage_id: r.stage_id,
        stage_label: sanitize_line(&r.stage_label, L::MAX_ID_CHARS),
        waiting_for,
        wait,
        children: Vec::new(),
        round: r.round,
        run_context: bounded_context(r.run_context),
        started_at_ms: r.started_at_ms,
        updated_at_ms: r.updated_at_ms,
    })
}

fn caller(ctx: &AuthContext) -> InternalCaller {
    InternalCaller {
        tenant_id: ctx.tenant_id.clone(),
        seat_id: ctx.seat_id.clone(),
        seat_tier: ctx.seat_tier,
        pool: ctx.pool,
    }
}

fn validate_step(step: &InternalStep) -> CoreResult<()> {
    let ok = is_valid_id(&step.stage_id)
        && step.brief.chars().count() <= MAX_BRIEF_CHARS
        && step.acceptance_checks.len() <= MAX_ACCEPTANCE_CHECKS
        && step
            .acceptance_checks
            .iter()
            .all(|c| c.chars().count() <= MAX_CHECK_CHARS)
        && step.exact_calls.len() <= L::MAX_EXACT_CALLS
        && step.exact_calls.iter().all(|c| match c {
            // Same range as Lite packs: omitted means no limit, explicit is 1..=500.
            ExactCall::ProviderTurn { max_turns, .. } => {
                max_turns.map_or(true, |n| (1..=L::MAX_PROVIDER_TURNS).contains(&n))
            }
            ExactCall::VerifyGate {
                gate_id,
                required_checks,
                checks,
            } => {
                is_valid_id(gate_id)
                    && required_checks.len() <= L::MAX_CHECK_SPECS
                    && checks.len() <= L::MAX_CHECK_SPECS
                    && checks.iter().all(|ck| is_valid_id(&ck.check_id))
            }
            ExactCall::GitAction {
                action_key,
                base_ref,
                ..
            } => {
                is_valid_id(action_key)
                    && base_ref
                        .as_deref()
                        .map_or(true, |r| !r.is_empty() && r.len() <= L::MAX_ID_CHARS)
            }
            ExactCall::McpTool { .. } => true,
            ExactCall::ProjectProbe { probes } => probes.len() <= L::MAX_PROBES,
            ExactCall::HygieneAction { .. } => true,
            ExactCall::DoneFacts { checks } => {
                checks.len() <= L::MAX_DONE_CHECKS && checks.iter().all(|c| is_valid_id(c))
            }
            ExactCall::TrackerAction { action } => is_valid_id(action),
        })
        && step.max_retries <= MAX_STEP_RETRIES
        && step.narration.as_ref().map_or(true, valid_narration)
        && step.approval_policy.as_ref().map_or(true, |p| {
            p.action_id.as_deref().map_or(true, is_valid_id)
                && p.action_level
                    .map_or(true, |lvl| lvl <= L::MAX_AUTONOMY_DIAL)
        })
        && step
            .output_schema
            .as_deref()
            .map_or(true, |s| !s.is_empty() && s.len() <= L::MAX_ID_CHARS);
    if ok {
        Ok(())
    } else {
        Err(upstream("cell returned an out-of-bounds step"))
    }
}

fn validate_envelope(r: &InternalCellDirectiveResponse) -> CoreResult<()> {
    if opaque_ok(&r.elsa_instance_id, MAX_INSTANCE_ID_CHARS)
        && opaque_ok(&r.bookmark_token, MAX_BOOKMARK_CHARS)
        && opaque_ok(&r.workflow_version, MAX_VERSION_CHARS)
        && opaque_ok(&r.pack_version, MAX_VERSION_CHARS)
    {
        Ok(())
    } else {
        Err(upstream("cell returned an invalid instance envelope"))
    }
}

impl ElsaCellBackend {
    pub fn new(engine: Arc<Engine>, cells: Arc<CellDirectory>, settings: ElsaCellSettings) -> Self {
        Self {
            engine,
            cells,
            s: settings,
        }
    }

    fn key(&self, pool: CellPool) -> CoreResult<&CellServiceKey> {
        match pool {
            CellPool::Desktop => self.s.desktop_key.as_ref(),
            CellPool::Saas => self.s.saas_key.as_ref(),
        }
        .ok_or_else(|| CoreError::Internal("no service key configured for cell pool".into()))
    }

    /// Signed POST to a cell, with bounded body read and clean error mapping.
    async fn call<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        cell: &CellInfo,
        expected_pool: CellPool,
        path: &'static str,
        tenant_id: &str,
        body: &Req,
        now_ms: u64,
    ) -> CoreResult<Resp> {
        if cell.pool != expected_pool {
            return Err(CoreError::PoolMismatch);
        }
        let bytes = serde_json::to_vec(body).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut resp = self
            .send(cell, path, tenant_id, bytes, now_ms, None)
            .await?;
        let status = resp.status().as_u16();
        match status {
            200..=299 => {}
            400 => {
                let detail = read_cell_error_body(&mut resp)
                    .await
                    .and_then(CellErrorCodeBody::valid_code)
                    .unwrap_or_else(|| "rejected by workflow cell".into());
                return Err(CoreError::BadRequest(detail));
            }
            403 => return Err(CoreError::Forbidden("forbidden by workflow cell")),
            404 => {
                // Distinguish retention-pruned / missing instances (`unknown_instance`)
                // from unknown workflow ids so clients can restart cleanly.
                if read_cell_error_body(&mut resp)
                    .await
                    .is_some_and(|b| b.has_code("unknown_instance"))
                {
                    return Err(CoreError::UnknownInstance);
                }
                return Err(CoreError::NotFound("workflow".into()));
            }
            409 => return Err(CoreError::Conflict("workflow cell rejected the step")),
            422 => return Err(CoreError::UnsupportedInPool),
            410 => return Err(CoreError::VersionRetired),
            502..=504 => {
                tracing::warn!(cell_id = %cell.cell_id, status, "elsa cell unavailable");
                return Err(unavailable());
            }
            _ => {
                tracing::warn!(cell_id = %cell.cell_id, status, "elsa cell error status");
                return Err(upstream("cell returned an error status"));
            }
        }
        let buf = self.read_body(resp).await?;
        serde_json::from_slice(&buf).map_err(|_| upstream("cell response did not match contract"))
    }

    /// Sign `bytes` for `cell` and POST them. Transport failures map to
    /// `CellUnavailable` (connect / timeout) or `CellUpstream`.
    async fn send(
        &self,
        cell: &CellInfo,
        path: &'static str,
        tenant_id: &str,
        bytes: Vec<u8>,
        now_ms: u64,
        timeout: Option<Duration>,
    ) -> CoreResult<reqwest::Response> {
        let key = self.key(cell.pool)?;
        let sig = key.sign(
            &SignedRequest {
                method: "POST",
                path,
                pool: cell.pool,
                cell_id: &cell.cell_id,
                tenant_id,
                body: &bytes,
            },
            now_ms,
        );
        let mut url = String::with_capacity(cell.base_url.len() + path.len());
        url.push_str(&cell.base_url);
        url.push_str(path);
        let mut req = self.s.http.post(url);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        req.header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(HEADER_SIG, sig.sig)
            .header(HEADER_TS, sig.ts_ms.to_string())
            .header(HEADER_POOL, cell.pool.as_str())
            .header(HEADER_CELL_ID, cell.cell_id.as_str())
            .header(HEADER_TENANT_ID, tenant_id)
            .body(bytes)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(cell_id = %cell.cell_id, pool = cell.pool.as_str(), timeout = e.is_timeout(), connect = e.is_connect(), "elsa cell request failed");
                if e.is_connect() || e.is_timeout() {
                    unavailable()
                } else {
                    upstream("cell transport error")
                }
            })
    }

    /// Read a success body, bounded by `max_response_bytes`.
    async fn read_body(&self, mut resp: reqwest::Response) -> CoreResult<Vec<u8>> {
        if resp
            .content_length()
            .is_some_and(|n| n > self.s.max_response_bytes as u64)
        {
            return Err(upstream("cell response too large"));
        }
        let mut buf = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if buf.len() + chunk.len() > self.s.max_response_bytes {
                        return Err(upstream("cell response too large"));
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) if e.is_timeout() => return Err(unavailable()),
                Err(_) => return Err(upstream("cell response truncated")),
            }
        }
        Ok(buf)
    }

    /// Erase the seat on every registered cell of both pools: its runs may
    /// be on any cell its tenant was pinned to over time, in either pool if
    /// its surface changed. Offline cells are included (their data still
    /// exists), so an unreachable cell fails the erase. Cells run in
    /// parallel; each retries `seat_busy` with bounded backoff.
    async fn erase_seat_impl(
        &self,
        tenant: &str,
        seat: &str,
        now_ms: u64,
    ) -> CoreResult<SeatErasure> {
        let started = Instant::now();
        // A cell registered on another replica in the last sync interval may
        // already hold the seat's runs: read the shared registry first, and
        // fail closed if it cannot be read.
        let cells = self.cells.clone();
        match tokio::task::spawn_blocking(move || cells.sync_from_registry()).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                tracing::warn!("seat erase: cell registry unreadable");
                return Err(unavailable());
            }
        }
        let mut targets = Vec::new();
        for pool in [CellPool::Desktop, CellPool::Saas] {
            targets.extend(self.cells.list_pool(pool));
        }
        let deadline = self.s.erase_retry.deadline;
        let answers = futures_util::future::join_all(targets.iter().map(|cell| async move {
            // A pool we cannot sign for is a pool we cannot erase.
            if self.key(cell.pool).is_err() {
                return Err("no_key");
            }
            let body = InternalCellEraseSeatRequest {
                caller: InternalCaller {
                    tenant_id: tenant.to_string(),
                    seat_id: seat.to_string(),
                    // The cell checks tenant and pool only; the tier of an
                    // account being deleted is not known here.
                    seat_tier: SeatTier::Pro,
                    pool: cell.pool,
                },
            };
            tokio::time::timeout(
                deadline,
                self.erase_on_cell(cell, tenant, &body, now_ms, started),
            )
            .await
            .unwrap_or(Err("deadline"))
        }))
        .await;
        let mut done = SeatErasure::default();
        let mut failed = 0usize;
        for (cell, answer) in targets.iter().zip(answers) {
            match answer {
                Ok(n) => {
                    done.cells += 1;
                    done.deleted = done.deleted.saturating_add(n);
                }
                Err(reason) => {
                    failed += 1;
                    tracing::warn!(cell_id = %cell.cell_id, pool = cell.pool.as_str(), reason, "cell did not confirm seat erase");
                }
            }
        }
        if failed > 0 {
            return Err(unavailable());
        }
        Ok(done)
    }

    /// One cell's erase with `seat_busy` retries. `Ok(deleted)` only on a
    /// confirmed `{"erased": true}`; `Err` names why not (no identifiers).
    async fn erase_on_cell(
        &self,
        cell: &CellInfo,
        tenant: &str,
        body: &InternalCellEraseSeatRequest,
        now_ms: u64,
        started: Instant,
    ) -> Result<u64, &'static str> {
        let bytes = serde_json::to_vec(body).map_err(|_| "encode")?;
        let r = self.s.erase_retry;
        let mut backoff = r.first_backoff;
        for attempt in 1..=r.max_attempts.max(1) {
            // Sign each attempt with a fresh timestamp.
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let ts = now_ms.saturating_add(elapsed);
            let left = r.deadline.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err("deadline");
            }
            match self.erase_once(cell, tenant, bytes.clone(), ts, left).await {
                Ok(n) => return Ok(n),
                Err("seat_busy") if attempt < r.max_attempts => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(r.max_backoff);
                }
                Err(e) => return Err(e),
            }
        }
        Err("seat_busy")
    }

    async fn erase_once(
        &self,
        cell: &CellInfo,
        tenant: &str,
        bytes: Vec<u8>,
        ts_ms: u64,
        timeout: Duration,
    ) -> Result<u64, &'static str> {
        let mut resp = self
            .send(cell, PATH_ERASE_SEAT, tenant, bytes, ts_ms, Some(timeout))
            .await
            .map_err(|_| "transport")?;
        match resp.status().as_u16() {
            200..=299 => {
                let buf = self.read_body(resp).await.map_err(|_| "body")?;
                match serde_json::from_slice::<InternalEraseSeatResponse>(&buf) {
                    Ok(r) if r.erased => Ok(r.deleted),
                    Ok(_) => Err("not_erased"),
                    Err(_) => Err("contract"),
                }
            }
            503 => {
                let mut err_buf = Vec::new();
                while let Ok(Some(chunk)) = resp.chunk().await {
                    if err_buf.len() + chunk.len() > 4096 {
                        break;
                    }
                    err_buf.extend_from_slice(&chunk);
                }
                let busy = serde_json::from_slice::<CellErrorCodeBody>(&err_buf)
                    .ok()
                    .is_some_and(|b| {
                        b.error.as_deref() == Some(ERROR_SEAT_BUSY)
                            || b.code.as_deref() == Some(ERROR_SEAT_BUSY)
                    });
                Err(if busy { "seat_busy" } else { "unavailable" })
            }
            404 => Err("no_route"),
            _ => Err("status"),
        }
    }

    fn expiry(&self, _c: &RunClaims, now_ms: u64) -> u64 {
        now_ms.saturating_add(self.s.step_ttl_ms)
    }

    /// Watermark + hash an Elsa-produced step for the seat in `claims`.
    fn directive(
        &self,
        claims: &RunClaims,
        step: &InternalStep,
        now_ms: u64,
    ) -> CoreResult<StepDirective> {
        validate_step(step)?;
        let checks: Vec<String> = step
            .acceptance_checks
            .iter()
            .map(|c| sanitize_line(c, MAX_CHECK_CHARS))
            .collect();
        let is_v3 = claims.is_v3();
        let exact_calls = exact_calls_for_protocol(&step.exact_calls, is_v3)?;
        finalize_directive(
            self.engine.watermarker(),
            claims,
            DirectiveParts {
                step_id: derive_step_id(claims, &step.stage_id),
                stage_id: &step.stage_id,
                role: step.role,
                tier: step.recommended_tier,
                brief: sanitize_text(&step.brief, MAX_BRIEF_CHARS),
                acceptance_checks: &checks,
                exact_calls: &exact_calls,
                max_retries: step.max_retries,
                pack_version: &claims.pack_version,
                workflow_version: &claims.workflow_version,
                step_kind: if is_v3 { step.step_kind } else { None },
                narration: if is_v3 {
                    step.narration.clone().map(sanitize_narration)
                } else {
                    None
                },
                timeout_ms: if is_v3 { step.timeout_ms } else { None },
                poll_interval_ms: if is_v3 { step.poll_interval_ms } else { None },
                retry_policy: if is_v3 {
                    step.retry_policy.clone()
                } else {
                    None
                },
                approval_policy: if is_v3 {
                    step.approval_policy.clone()
                } else {
                    None
                },
                // `output_schema` and `review_vote` are needed on v2+ (D15-2 triage specialist votes).
                output_schema: step
                    .output_schema
                    .as_deref()
                    .map(|s| sanitize_line(s, L::MAX_ID_CHARS)),
                review_vote: step.review_vote,
            },
            now_ms,
        )
    }

    fn pinned_cell(&self, claims: &RunClaims) -> CoreResult<(CellInfo, CellCursor)> {
        let (Some(cell_id), Some(cursor)) = (&claims.cell_id, &claims.cell) else {
            // Pack-engine token presented to the Elsa backend.
            return Err(CoreError::InvalidRunToken);
        };
        Ok((
            self.cells.route_pinned(claims.pool, cell_id)?,
            cursor.clone(),
        ))
    }

    fn terminal(
        &self,
        mut next: RunClaims,
        outcome_flag: u8,
        decision: Decision,
        _now_ms: u64,
    ) -> CoreResult<Advanced> {
        next.flags = (next.flags & FLAG_PROTOCOL_V2) | FLAG_TERMINAL | outcome_flag;
        next.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
        next.expires_at_ms = 0;
        let protocol_version = next.protocol_version().to_string();
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version,
                run_token: self.engine.tokens().seal(&next)?,
                decision,
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: None,
            watermark_ids: Vec::new(),
        })
    }

    /// Turn a cell decision into a client decision + sealed cursor, echoing
    /// the run's `run_context` and v3 metadata.
    fn apply(
        &self,
        next: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        self.apply_inner(next, resp, now_ms, false)
    }

    fn apply_inner(
        &self,
        next: RunClaims,
        mut resp: InternalCellDirectiveResponse,
        now_ms: u64,
        allow_budget_halt: bool,
    ) -> CoreResult<Advanced> {
        let is_v2_or_higher = next.is_v2_or_higher();
        let is_v3 = next.is_v3();
        // run_context is a v2+ field: a v1 client never sees it.
        let run_context = bounded_context(resp.run_context.take()).filter(|_| is_v2_or_higher);
        let remaining_stages = if is_v3 {
            sanitize_stage_refs(std::mem::take(&mut resp.remaining_stages))?
        } else {
            Vec::new()
        };
        let skipped_stage = if is_v3 {
            match resp.skipped_stage.take() {
                Some(s) if valid_stage_ref(&s) => Some(sanitize_stage_ref(s)),
                Some(_) => return Err(upstream("cell returned an invalid skipped_stage")),
                None => None,
            }
        } else {
            None
        };
        let narration = if is_v3 {
            match resp.narration.take() {
                Some(n) if valid_narration(&n) => Some(sanitize_narration(n)),
                Some(_) => return Err(upstream("cell returned an invalid narration")),
                None => None,
            }
        } else {
            None
        };
        let mut adv = self.apply_decision(next, resp, now_ms, allow_budget_halt)?;
        adv.response.run_context = run_context;
        adv.response.remaining_stages = remaining_stages;
        adv.response.skipped_stage = skipped_stage;
        adv.response.narration = narration;
        Ok(adv)
    }

    fn apply_decision(
        &self,
        mut next: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
        allow_budget_halt: bool,
    ) -> CoreResult<Advanced> {
        validate_envelope(&resp)?;
        // The run stays pinned to its original versions.
        if !ct_eq(
            resp.workflow_version.as_bytes(),
            next.workflow_version.as_bytes(),
        ) || !ct_eq(resp.pack_version.as_bytes(), next.pack_version.as_bytes())
        {
            return Err(upstream("cell changed the pinned workflow version"));
        }
        let is_v2_or_higher = next.is_v2_or_higher();
        let is_v3 = next.is_v3();
        let protocol_version = next.protocol_version().to_string();
        let instance = resp.elsa_instance_id;
        let bookmark = resp.bookmark_token;
        match resp.decision {
            InternalCellDecision::Execute(step) => {
                // Full v1 gating (defense-in-depth): v1 clients must NEVER receive v2 delivery stages.
                if !is_v2_or_higher && V2_ONLY_STAGES.contains(&step.stage_id.as_str()) {
                    return Err(upstream("cell returned a v2-only stage for a v1 run"));
                }
                next.flags &= !FLAG_AWAITING_HUMAN;
                next.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
                next.cell = Some(CellCursor {
                    elsa_instance_id: instance,
                    bookmark_token: bookmark,
                    stage_id: step.stage_id.clone(),
                });
                next.expires_at_ms = self.expiry(&next, now_ms);
                let directive = self.directive(&next, &step, now_ms)?;
                let wm = directive.watermark_id.clone();
                let stage = directive.stage_id.clone();
                Ok(Advanced {
                    response: NextStepResponse {
                        run_context: None,
                        protocol_version,
                        run_token: self.engine.tokens().seal(&next)?,
                        decision: Decision::Execute(directive),
                        remaining_stages: Vec::new(),
                        skipped_stage: None,
                        narration: None,
                    },
                    next_stage_id: Some(stage),
                    watermark_ids: vec![wm],
                })
            }
            InternalCellDecision::AwaitHuman(wait) => {
                if !valid_wait(&wait) {
                    return Err(upstream("cell returned an invalid await_human directive"));
                }
                // Defense-in-depth: v1 clients must NEVER receive `await_human`.
                if !is_v2_or_higher {
                    let d = Decision::Escalate(EscalationDirective {
                        stage_id: sanitize_line(&wait.stage_id, L::MAX_ID_CHARS),
                        reason_code: wait
                            .reason_code
                            .as_deref()
                            .map(|r| sanitize_line(r, L::MAX_ID_CHARS))
                            .unwrap_or_else(|| "await_human_requires_v2".into()),
                        message: sanitize_text(&wait.question, MAX_MESSAGE_CHARS),
                    });
                    return self.terminal(next, FLAG_ESCALATED, d, now_ms);
                }
                next.flags = FLAG_PROTOCOL_V2 | FLAG_AWAITING_HUMAN;
                next.flags_ext = (next.flags_ext & FLAG_EXT_PERSISTENT_MASK)
                    | if is_v3 && wait.answer_stays_local {
                        FLAG_EXT_WAIT_ANSWER_STAYS_LOCAL
                    } else {
                        0
                    };
                next.cell = Some(CellCursor {
                    elsa_instance_id: instance,
                    bookmark_token: bookmark,
                    stage_id: wait.stage_id.clone(),
                });
                // Human waits have no token deadline (`expires_at_ms == 0`),
                // and `expires_at_ms == 0` / `None` from the cell passes
                // through as `0` (no wait deadline).
                next.expires_at_ms = 0;
                let stage = wait.stage_id.clone();
                let directive = build_await_human_directive(wait, next.step_seq, is_v3);
                Ok(Advanced {
                    response: NextStepResponse {
                        run_context: None,
                        protocol_version,
                        run_token: self.engine.tokens().seal(&next)?,
                        decision: Decision::AwaitHuman(directive),
                        remaining_stages: Vec::new(),
                        skipped_stage: None,
                        narration: None,
                    },
                    next_stage_id: Some(stage),
                    watermark_ids: Vec::new(),
                })
            }
            InternalCellDecision::Complete(body) => {
                let parts = match body {
                    Some(b) if is_v2_or_higher => Some(complete_body(b)?),
                    _ => None,
                };
                let summary = build_complete_summary(&next, parts, is_v2_or_higher, is_v3);
                self.terminal(next, FLAG_COMPLETED, Decision::Complete(summary), now_ms)
            }
            InternalCellDecision::NotDelivered => {
                // Full v1 gating: v1 clients must NEVER receive v2-only `not_delivered`.
                if !is_v2_or_higher {
                    return Err(upstream("cell returned not_delivered for a v1 run"));
                }
                let summary = RunSummary {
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
                    steps_executed: next.total_steps,
                    receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                    outcome: Some(RunOutcome::NotDelivered),
                };
                self.terminal(next, FLAG_COMPLETED, Decision::Complete(summary), now_ms)
            }
            InternalCellDecision::Escalate(e) => {
                let d = Decision::Escalate(EscalationDirective {
                    stage_id: sanitize_line(&e.stage_id, L::MAX_ID_CHARS),
                    reason_code: sanitize_line(&e.reason_code, L::MAX_ID_CHARS),
                    message: sanitize_text(&e.message, MAX_MESSAGE_CHARS),
                });
                self.terminal(next, FLAG_ESCALATED, d, now_ms)
            }
            InternalCellDecision::Halt(h) => {
                // v1 and child runs may still legitimately halt at their caps,
                // and an older cell during rollout may already have consumed
                // its bookmark before returning a budget halt. Never turn
                // legitimate upstream terminals into 502; log unexpectedly
                // halted v2+ roots for observability and pass the terminal
                // directive through cleanly.
                if !allow_budget_halt && is_v2_or_higher && next.parent_run_id.is_none() {
                    let explicit_wait_timeout = next
                        .issue
                        .labels
                        .iter()
                        .any(|l| l.starts_with("wait-timeout:"));
                    if matches!(h.code, HaltCode::StepBudgetExhausted | HaltCode::RunExpired)
                        || (h.code == HaltCode::WaitExpired && !explicit_wait_timeout)
                    {
                        tracing::warn!(
                            run_id = %next.run_id,
                            code = ?h.code,
                            "elsa cell returned unexpected budget halt for v2+ root run"
                        );
                    }
                }
                let code = match h.code {
                    HaltCode::WaitExpired if !is_v2_or_higher => HaltCode::RunExpired,
                    HaltCode::Cancelled if !is_v2_or_higher => HaltCode::PolicyViolation,
                    c => c,
                };
                let remaining_stages = if is_v3 {
                    sanitize_stage_refs(h.remaining_stages)?
                } else {
                    Vec::new()
                };
                let d = Decision::Halt(HaltReason {
                    code,
                    message: sanitize_text(&h.message, MAX_MESSAGE_CHARS),
                    remaining_stages,
                });
                self.terminal(next, FLAG_HALTED, d, now_ms)
            }
            InternalCellDecision::SpawnSubWorkflows {
                stage_id,
                await_all,
                children,
            } => self.spawn(
                next, instance, bookmark, stage_id, await_all, children, now_ms,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &self,
        mut parent: RunClaims,
        instance: String,
        bookmark: String,
        stage_id: String,
        await_all: bool,
        children: Vec<tamma_brain_protocol::internal::InternalChildSpawn>,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if !is_valid_id(&stage_id) || children.is_empty() || children.len() > MAX_PENDING_CHILDREN {
            return Err(upstream("cell returned an invalid fan-out"));
        }
        let depth = parent.depth.saturating_add(1);
        if depth > L::MAX_WORKFLOW_DEPTH {
            let d = Decision::Halt(HaltReason {
                code: HaltCode::PolicyViolation,
                message: "maximum workflow depth reached".into(),
                remaining_stages: Vec::new(),
            });
            return self.terminal(parent, FLAG_HALTED, d, now_ms);
        }
        let mut out = Vec::with_capacity(children.len());
        let mut ids = Vec::with_capacity(children.len());
        let mut watermark_ids = Vec::with_capacity(children.len());
        for ch in children {
            if !opaque_ok(&ch.elsa_instance_id, MAX_INSTANCE_ID_CHARS)
                || !opaque_ok(&ch.bookmark_token, MAX_BOOKMARK_CHARS)
                || !is_valid_id(&ch.workflow_id)
            {
                return Err(upstream("cell returned an invalid child"));
            }
            let child_id = Uuid::new_v4();
            // Parent → child routing: same pool, same pinned cell.
            let mut child = RunClaims {
                run_id: child_id,
                tenant_id: parent.tenant_id.clone(),
                seat_id: parent.seat_id.clone(),
                device_id: parent.device_id.clone(),
                workflow_id: ch.workflow_id.clone(),
                workflow_version: parent.workflow_version.clone(),
                pack_version: parent.pack_version.clone(),
                stage_idx: 0,
                step_seq: 1,
                retry_count: 0,
                loop_count: 0,
                total_steps: 0,
                flags: parent.flags & FLAG_PROTOCOL_V2,
                prev_receipt_hash: genesis_hash(&child_id),
                parent_run_id: Some(parent.run_id),
                depth,
                pending_children: Vec::new(),
                run_started_ms: now_ms,
                issued_at_ms: now_ms,
                expires_at_ms: 0,
                issue: parent.issue.clone(),
                pool: parent.pool,
                cell_id: parent.cell_id.clone(),
                cell: Some(CellCursor {
                    elsa_instance_id: ch.elsa_instance_id,
                    bookmark_token: ch.bookmark_token,
                    stage_id: ch.step.stage_id.clone(),
                }),
                pending_wait: None,
                user_decisions: Vec::new(),
                optional_max_turns: parent.optional_max_turns,
                flags_ext: parent.flags_ext & FLAG_EXT_PERSISTENT_MASK,
            };
            child.expires_at_ms = self.expiry(&child, now_ms);
            let directive = self.directive(&child, &ch.step, now_ms)?;
            watermark_ids.push(directive.watermark_id.clone());
            out.push(SubWorkflowSpawn {
                child_run_id: child_id.to_string(),
                child_run_token: self.engine.tokens().seal(&child)?,
                workflow_id: ch.workflow_id,
                role: ch.role,
                depth,
                directive,
            });
            ids.push(child_id);
        }
        parent.pending_children = ids;
        parent.flags &= !FLAG_AWAITING_HUMAN;
        parent.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
        parent.cell = Some(CellCursor {
            elsa_instance_id: instance,
            bookmark_token: bookmark,
            stage_id: stage_id.clone(),
        });
        parent.expires_at_ms = 0;
        let protocol_version = parent.protocol_version().to_string();
        Ok(Advanced {
            response: NextStepResponse {
                run_context: None,
                protocol_version,
                run_token: self.engine.tokens().seal(&parent)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: parent.step_seq,
                    stage_id: stage_id.clone(),
                    await_all,
                    children: out,
                }),
                remaining_stages: Vec::new(),
                skipped_stage: None,
                narration: None,
            },
            next_stage_id: Some(stage_id),
            watermark_ids,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_start_response(
        &self,
        ctx: &AuthContext,
        run_id: Uuid,
        req_workflow_id: &str,
        issue: CompactIssue,
        is_v2_or_higher: bool,
        is_v3: bool,
        has_full_v3: bool,
        optional_max_turns: bool,
        allow_preflight_decisions: bool,
        cell_id: &str,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
    ) -> CoreResult<StartRunResponse> {
        validate_envelope(&resp)?;
        let resolved_workflow_id = match resp.workflow_id.as_deref() {
            Some(wf) => {
                if !is_valid_id(wf) || wf == "auto" {
                    return Err(upstream("cell returned an invalid resolved workflow_id"));
                }
                wf.to_string()
            }
            None => {
                if req_workflow_id == "auto" {
                    return Err(upstream(
                        "cell must return resolved workflow_id for auto start",
                    ));
                }
                req_workflow_id.to_string()
            }
        };
        let narration = if is_v3 {
            match resp.narration {
                Some(n) if valid_narration(&n) => Some(sanitize_narration(n)),
                Some(_) => return Err(upstream("cell returned an invalid narration")),
                None => None,
            }
        } else {
            None
        };
        let negotiated = if is_v3 {
            PROTOCOL_VERSION_V3
        } else if is_v2_or_higher {
            PROTOCOL_VERSION_V2
        } else {
            PROTOCOL_VERSION
        };
        let base_flags_ext = if is_v3 {
            FLAG_EXT_PROTOCOL_V3 | if has_full_v3 { FLAG_EXT_FULL_V3_CAP } else { 0 }
        } else {
            0
        };
        let run_context = bounded_context(resp.run_context).filter(|_| is_v2_or_higher);
        let mut claims = RunClaims {
            run_id,
            tenant_id: ctx.tenant_id.clone(),
            seat_id: ctx.seat_id.clone(),
            device_id: ctx.device_id.clone(),
            workflow_id: resolved_workflow_id.clone(),
            workflow_version: resp.workflow_version,
            pack_version: resp.pack_version,
            stage_idx: 0,
            step_seq: 1,
            retry_count: 0,
            loop_count: 0,
            total_steps: 0,
            flags: if is_v2_or_higher { FLAG_PROTOCOL_V2 } else { 0 },
            prev_receipt_hash: genesis_hash(&run_id),
            parent_run_id: None,
            depth: 0,
            pending_children: Vec::new(),
            run_started_ms: now_ms,
            issued_at_ms: now_ms,
            expires_at_ms: 0,
            issue,
            pool: ctx.pool,
            cell_id: Some(cell_id.to_string()),
            cell: None,
            pending_wait: None,
            user_decisions: Vec::new(),
            optional_max_turns,
            flags_ext: base_flags_ext,
        };
        let resp_workflow_id = is_v3.then_some(resolved_workflow_id);
        match resp.decision {
            InternalCellDecision::Execute(step) => {
                if !is_v2_or_higher && V2_ONLY_STAGES.contains(&step.stage_id.as_str()) {
                    return Err(upstream("cell returned a v2-only stage for a v1 run"));
                }
                claims.cell = Some(CellCursor {
                    elsa_instance_id: resp.elsa_instance_id,
                    bookmark_token: resp.bookmark_token,
                    stage_id: step.stage_id.clone(),
                });
                claims.expires_at_ms = self.expiry(&claims, now_ms);
                let directive = self.directive(&claims, &step, now_ms)?;
                let decision = is_v3.then(|| Decision::Execute(directive.clone()));
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: Some(directive),
                    decision,
                    narration,
                })
            }
            InternalCellDecision::AwaitHuman(wait) if is_v3 && allow_preflight_decisions => {
                if !valid_wait(&wait) {
                    return Err(upstream("cell returned an invalid await_human directive"));
                }
                claims.flags = FLAG_PROTOCOL_V2 | FLAG_AWAITING_HUMAN;
                if wait.answer_stays_local {
                    claims.flags_ext |= FLAG_EXT_WAIT_ANSWER_STAYS_LOCAL;
                }
                claims.cell = Some(CellCursor {
                    elsa_instance_id: resp.elsa_instance_id,
                    bookmark_token: resp.bookmark_token,
                    stage_id: wait.stage_id.clone(),
                });
                claims.expires_at_ms = 0;
                let directive = build_await_human_directive(wait, claims.step_seq, true);
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: None,
                    decision: Some(Decision::AwaitHuman(directive)),
                    narration,
                })
            }
            InternalCellDecision::Complete(body) if is_v3 && allow_preflight_decisions => {
                let parts = match body {
                    Some(b) => Some(complete_body(b)?),
                    None => None,
                };
                claims.flags = FLAG_PROTOCOL_V2 | FLAG_TERMINAL | FLAG_COMPLETED;
                claims.expires_at_ms = 0;
                let summary = build_complete_summary(&claims, parts, true, true);
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: None,
                    decision: Some(Decision::Complete(summary)),
                    narration,
                })
            }
            InternalCellDecision::NotDelivered if is_v3 && allow_preflight_decisions => {
                claims.flags =
                    FLAG_PROTOCOL_V2 | FLAG_TERMINAL | FLAG_COMPLETED | FLAG_NOT_DELIVERED;
                claims.expires_at_ms = 0;
                let summary = RunSummary {
                    coding: None,
                    fix: None,
                    regression_test: None,
                    stage_id: None,
                    assumed: None,
                    assumption_reason: None,
                    narration: None,
                    document: None,
                    next_workflow_id: None,
                    run_id: claims.run_id.to_string(),
                    parent_run_id: None,
                    steps_executed: 0,
                    receipt_chain_hash: hex::encode(claims.prev_receipt_hash),
                    outcome: Some(RunOutcome::NotDelivered),
                };
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: None,
                    decision: Some(Decision::Complete(summary)),
                    narration,
                })
            }
            InternalCellDecision::Halt(h) if is_v3 && allow_preflight_decisions => {
                claims.flags = FLAG_PROTOCOL_V2 | FLAG_TERMINAL | FLAG_HALTED;
                claims.expires_at_ms = 0;
                let remaining_stages = sanitize_stage_refs(h.remaining_stages)?;
                let halt = HaltReason {
                    code: h.code,
                    message: sanitize_text(&h.message, MAX_MESSAGE_CHARS),
                    remaining_stages,
                };
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: None,
                    decision: Some(Decision::Halt(halt)),
                    narration,
                })
            }
            InternalCellDecision::Escalate(e) if is_v3 && allow_preflight_decisions => {
                claims.flags = FLAG_PROTOCOL_V2 | FLAG_TERMINAL | FLAG_ESCALATED;
                claims.expires_at_ms = 0;
                let esc = EscalationDirective {
                    stage_id: sanitize_line(&e.stage_id, L::MAX_ID_CHARS),
                    reason_code: sanitize_line(&e.reason_code, L::MAX_ID_CHARS),
                    message: sanitize_text(&e.message, MAX_MESSAGE_CHARS),
                };
                Ok(StartRunResponse {
                    run_context,
                    protocol_version: negotiated.into(),
                    run_id: run_id.to_string(),
                    workflow_id: resp_workflow_id,
                    pack_version: claims.pack_version.clone(),
                    workflow_version: claims.workflow_version.clone(),
                    run_token: self.engine.tokens().seal(&claims)?,
                    directive: None,
                    decision: Some(Decision::Escalate(esc)),
                    narration,
                })
            }
            _ => Err(upstream("cell start must return an execute decision")),
        }
    }

    async fn start_impl(
        &self,
        ctx: &AuthContext,
        req: &StartRunRequest,
        now_ms: u64,
    ) -> CoreResult<StartRunResponse> {
        if !is_valid_id(&req.workflow_id) {
            return Err(CoreError::BadRequest("invalid workflow_id".into()));
        }
        let (is_v2_or_higher, is_v3, negotiated) = match req.protocol_version.as_deref() {
            None | Some(PROTOCOL_VERSION) => (false, false, PROTOCOL_VERSION),
            Some(PROTOCOL_VERSION_V2) => (true, false, PROTOCOL_VERSION_V2),
            Some(PROTOCOL_VERSION_V3) => (true, true, PROTOCOL_VERSION_V3),
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version must be 'v1', 'v2', or 'v3'".into(),
                ))
            }
        };
        let issue = compact_issue(&req.issue)?;
        check_capabilities(req).map_err(|m| CoreError::BadRequest(m.into()))?;
        if let Some(facts) = &req.client_facts {
            facts
                .validate()
                .map_err(|m| CoreError::BadRequest(m.into()))?;
        }
        let has_full_v3 = client_accepts_full_v3(req.capabilities.as_deref());
        if requires_full_v3(&req.workflow_id) && (!is_v3 || !has_full_v3) {
            return Err(CoreError::BadRequest(
                "this workflow requires protocol_version v3 and capability full_v3".into(),
            ));
        }
        if needs_run_context(&req.workflow_id) && (!is_v2_or_higher || req.run_context.is_none()) {
            return Err(CoreError::BadRequest(
                "this workflow needs protocol_version v2 and a run_context".into(),
            ));
        }
        if let Some(c) = &req.run_context {
            if !is_v2_or_higher {
                return Err(CoreError::BadRequest(
                    "run_context requires protocol_version v2".into(),
                ));
            }
            if !c.is_bounded() {
                return Err(CoreError::BadRequest("invalid run_context".into()));
            }
        }
        // Strict pool isolation: placement only ever looks at ctx.pool.
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let run_id = Uuid::new_v4();
        let body = InternalCellStartRequest {
            capabilities: req.capabilities.clone(),
            run_context: req.run_context.clone(),
            run_id: run_id.to_string(),
            caller: caller(ctx),
            workflow_id: req.workflow_id.clone(),
            issue: IssueContext {
                title: issue.title.clone(),
                summary: issue.summary.clone(),
                labels: issue.labels.clone(),
                language: issue.language.clone(),
            },
            protocol_version: Some(negotiated.into()),
            client_facts: req.client_facts.clone(),
        };
        let resp: InternalCellDirectiveResponse = self
            .call(&cell, ctx.pool, PATH_START, &ctx.tenant_id, &body, now_ms)
            .await?;
        let optional_max_turns = client_accepts_optional_max_turns(req.capabilities.as_deref());
        self.build_start_response(
            ctx,
            run_id,
            &req.workflow_id,
            issue,
            is_v2_or_higher,
            is_v3,
            has_full_v3,
            optional_max_turns,
            has_full_v3,
            &cell.cell_id,
            resp,
            now_ms,
        )
    }

    async fn advance_impl(
        &self,
        ctx: &AuthContext,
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
        let (cell, cursor) = self.pinned_cell(&claims)?;
        if req.step_seq != claims.step_seq
            || !ct_eq(req.stage_id.as_bytes(), cursor.stage_id.as_bytes())
        {
            return Err(CoreError::StaleStep);
        }
        // Check step_seq overflow BEFORE mutating or consuming the upstream
        // Elsa bookmark so a rejected request leaves the cell untouched.
        let next_step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        validate_receipt(&req.receipt)?;
        check_receipt_fields(&claims.workflow_id, &req.stage_id, &req.receipt)
            .map_err(|m| CoreError::BadRequest(m.into()))?;
        // Fan-in: the gateway authenticates completion proofs itself and
        // forwards only verified child instance ids.
        let children = if req.receipt.child_summaries.is_empty() {
            if !claims.pending_children.is_empty() {
                return Err(CoreError::Conflict(
                    "awaiting child run completion receipts",
                ));
            }
            Vec::new()
        } else {
            if claims.pending_children.is_empty() {
                return Err(CoreError::BadRequest(
                    "child_summaries are only valid at fan-in".into(),
                ));
            }
            verify_child_proofs(
                self.engine.tokens(),
                &claims,
                &req.receipt.child_summaries,
                now_ms,
            )?
            .into_iter()
            .map(|(child, outcome)| {
                child
                    .cell
                    .map(|c| InternalChildResult {
                        elsa_instance_id: c.elsa_instance_id,
                        outcome,
                    })
                    .ok_or_else(|| CoreError::BadRequest("invalid child completion proof".into()))
            })
            .collect::<CoreResult<Vec<_>>>()?
        };
        let mut receipt = req.receipt.clone();
        receipt.child_summaries.clear();
        let body = InternalCellNextStepRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            step_seq: req.step_seq,
            stage_id: req.stage_id.clone(),
            receipt,
            children,
        };
        let resp: InternalCellDirectiveResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_NEXT_STEP,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        let canonical =
            serde_json::to_vec(&req.receipt).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut next = claims.clone();
        next.prev_receipt_hash = sha256(&[&claims.prev_receipt_hash, &canonical]);
        next.total_steps = claims.total_steps.saturating_add(1);
        next.step_seq = next_step_seq;
        next.pending_children.clear();
        next.issued_at_ms = now_ms;
        self.apply(next, resp, now_ms)
    }

    async fn respond_impl(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &RespondRequest,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::Conflict("run already finished"));
        }
        if req
            .answer
            .as_deref()
            .is_some_and(|a| a.chars().count() > L::MAX_ANSWER_CHARS)
        {
            return Err(CoreError::BadRequest("answer too long".into()));
        }
        let (wait_id, choice, expired) = if req.resume_state.is_some() {
            if req.wait_id.is_some() || req.choice.is_some() {
                return Err(CoreError::BadRequest(
                    "resume_state must not be combined with wait_id or choice".into(),
                ));
            }
            if claims.is_awaiting_human() {
                return Err(CoreError::Conflict(
                    "run is awaiting human response; supply wait_id and choice",
                ));
            }
            // Never expire a suspended or interrupted run (e.g. while all
            // client agent accounts are waiting for usage limits to reset):
            // always forward `expired: false` so the cell resumes cleanly.
            (None, None, false)
        } else {
            if !claims.is_awaiting_human() {
                return Err(CoreError::Conflict("run is not awaiting human response"));
            }
            let (Some(w), Some(c)) = (req.wait_id.as_deref(), req.choice.as_deref()) else {
                return Err(CoreError::BadRequest(
                    "wait_id and choice are required when answering an active wait".into(),
                ));
            };
            if !is_valid_id(w) || !is_valid_id(c) {
                return Err(CoreError::BadRequest("invalid wait_id or choice".into()));
            }
            (Some(w.to_string()), Some(c.to_string()), false)
        };
        let (cell, cursor) = self.pinned_cell(&claims)?;
        let next_step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        let body = InternalCellRespondRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            wait_id,
            choice,
            // Answers to requirements, triage, debug, and any v3 wait with
            // `FLAG_EXT_WAIT_ANSWER_STAYS_LOCAL` stay on the computer; only the choice crosses.
            answer: req
                .answer
                .as_deref()
                .filter(|_| {
                    !answers_stay_local(&claims.workflow_id) && !claims.wait_answer_stays_local()
                })
                .map(|a| sanitize_text(a, L::MAX_ANSWER_CHARS)),
            answered_by: req.answered_by,
            resume_state: req.resume_state,
            expired,
        };
        let resp: InternalCellDirectiveResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_RESPOND,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        let mut next = claims;
        next.step_seq = next_step_seq;
        next.issued_at_ms = now_ms;
        next.flags &= !FLAG_AWAITING_HUMAN;
        next.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
        self.apply(next, resp, now_ms)
    }

    async fn events_impl(
        &self,
        ctx: &AuthContext,
        claims: &RunClaims,
        req: &RunEventsRequest,
        now_ms: u64,
    ) -> CoreResult<RunEventsResponse> {
        let (cell, cursor) = self.pinned_cell(claims)?;
        let body = InternalCellEventsRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            after_seq: req.after_seq,
        };
        let mut resp: RunEventsResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_EVENTS,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        if resp.events.len() > L::MAX_RUN_EVENTS {
            return Err(upstream("cell returned too many run events"));
        }
        resp.protocol_version = claims.protocol_version().into();
        resp.run_context =
            bounded_context(resp.run_context.take()).filter(|_| claims.is_v2_or_higher());
        if !claims.is_v2_or_higher() {
            // v1 event shape: no origin, no context events.
            resp.events.retain(|e| !e.kind.starts_with("run.context"));
            resp.events.iter_mut().for_each(|e| e.origin = None);
        }
        resp.run_id = claims.run_id.to_string();
        resp.workflow_version = claims.workflow_version.clone();
        Ok(resp)
    }

    async fn evaluate_impl(
        &self,
        ctx: &AuthContext,
        claims: &RunClaims,
        req: &EvaluateRequest,
        now_ms: u64,
    ) -> CoreResult<EvaluateResponse> {
        if is_closed_vocabulary_workflow(&claims.workflow_id) {
            return Err(CoreError::BadRequest(
                "evaluate is not available for this workflow".into(),
            ));
        }
        let (cell, cursor) = self.pinned_cell(claims)?;
        if let Some(r) = &req.receipt {
            validate_receipt(r)?;
            check_receipt_fields(&claims.workflow_id, &cursor.stage_id, r)
                .map_err(|m| CoreError::BadRequest(m.into()))?;
        }
        let issue = match &req.issue {
            Some(i) => {
                let c = compact_issue(i)?;
                Some(IssueContext {
                    title: c.title,
                    summary: c.summary,
                    labels: c.labels,
                    language: c.language,
                })
            }
            None => None,
        };
        let body = InternalCellEvaluateRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            kind: req.kind,
            autonomy: req.autonomy,
            issue,
            receipt: req.receipt.clone(),
        };
        let mut resp: EvaluateResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_EVALUATE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        if resp.kind != req.kind || !resp.score.is_finite() || resp.findings.len() > MAX_FINDINGS {
            return Err(upstream("cell returned an invalid evaluation"));
        }
        resp.protocol_version = PROTOCOL_VERSION.into();
        resp.score = resp.score.clamp(0.0, 1.0);
        resp.findings = resp
            .findings
            .into_iter()
            .map(|f| Finding {
                code: sanitize_line(&f.code, L::MAX_ID_CHARS),
                message: sanitize_text(&f.message, MAX_MESSAGE_CHARS),
            })
            .collect();
        Ok(resp)
    }

    async fn active_impl(
        &self,
        ctx: &AuthContext,
        req: &ActiveRunsRequest,
        now_ms: u64,
    ) -> CoreResult<ActiveRunsResponse> {
        let ok = |v: &Option<String>| {
            v.as_deref().map_or(true, |s| {
                !s.is_empty() && s.len() <= L::MAX_RUN_CONTEXT_FIELD_CHARS
            })
        };
        if !ok(&req.device_id) || !ok(&req.thread_id) || !ok(&req.project_id) {
            return Err(CoreError::BadRequest("invalid active-runs filter".into()));
        }
        let body = InternalCellActiveRequest {
            caller: caller(ctx),
            device_id: req.device_id.clone(),
            thread_id: req.thread_id.clone(),
            project_id: req.project_id.clone(),
        };
        // A seat's runs live on whichever cells of its pool it was pinned
        // to over time, so ask every reachable cell of that pool only.
        let cells: Vec<CellInfo> = self
            .cells
            .list_pool(ctx.pool)
            .into_iter()
            .filter(|c| c.status != CellStatus::Offline)
            .collect();
        // Ask the cells concurrently; each call has the cell timeout.
        let answers = futures_util::future::join_all(cells.iter().map(|cell| {
            self.call::<_, InternalActiveRunsResponse>(
                cell,
                ctx.pool,
                PATH_ACTIVE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
        }))
        .await;
        let mut runs = Vec::new();
        for answer in answers {
            match answer {
                Ok(r) => runs.extend(
                    r.runs
                        .into_iter()
                        .take(L::MAX_ACTIVE_RUNS)
                        .filter_map(public_active_run),
                ),
                // A cell without the route yet has no runs to report.
                Err(CoreError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        runs.sort_by_key(|r| std::cmp::Reverse(r.updated_at_ms));
        runs.truncate(L::MAX_ACTIVE_RUNS);
        Ok(ActiveRunsResponse {
            protocol_version: PROTOCOL_VERSION_V2.into(),
            runs,
        })
    }

    async fn cancel_impl(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &CancelRunRequest,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::InstanceFinished);
        }
        // Root and child runs alike: a child's token is pinned to the child's
        // own cell and instance, and the cell checks the owner (Tamma #633).
        let (cell, cursor) = self.pinned_cell(&claims)?;
        let next_step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        let body = InternalCellCancelRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            stopped_hygiene_seq: req.stopped_hygiene_seq,
        };
        let resp: InternalCellDirectiveResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_CANCEL,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await
            // The token held here is not terminal, so a cell conflict means
            // the run finished meanwhile (`instance_finished`). Newer cells
            // answer with the final directive instead.
            .map_err(|e| match e {
                CoreError::Conflict(_) => CoreError::InstanceFinished,
                e => e,
            })?;
        // The cell answers with how the run ended: `halt (cancelled)` when this
        // call ended it, or its earlier outcome when it had already finished.
        if !matches!(
            &resp.decision,
            InternalCellDecision::Halt(_)
                | InternalCellDecision::Complete(_)
                | InternalCellDecision::NotDelivered
                | InternalCellDecision::Escalate(_)
        ) {
            return Err(upstream("cell cancel must return a terminal directive"));
        }
        let mut next = claims;
        next.step_seq = next_step_seq;
        next.issued_at_ms = now_ms;
        self.apply_inner(next, resp, now_ms, true)
    }

    async fn fire_trigger_impl(
        &self,
        ctx: &AuthContext,
        req: &FireTriggerRequest,
        now_ms: u64,
    ) -> CoreResult<TriggerDecision> {
        req.validate()
            .map_err(|m| CoreError::BadRequest(m.into()))?;
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let run_id = Uuid::new_v4();
        let body = InternalCellFireTriggerRequest {
            run_id: run_id.to_string(),
            caller: caller(ctx),
            device_id: ctx.device_id.clone(),
            trigger: req.trigger,
            run_context: req.run_context.clone(),
            trigger_fire_id: req.trigger_fire_id.clone(),
            queue_id: req.queue_id.clone(),
            pull_facts: req.pull_facts.clone(),
            client_request_id: req.client_request_id.clone(),
            capabilities: req.capabilities.clone(),
            client_facts: req.client_facts.clone(),
            protocol_version: Some(PROTOCOL_VERSION_V3.into()),
        };
        let resp: InternalCellTriggerDecision = self
            .call(
                &cell,
                ctx.pool,
                PATH_TRIGGERS_FIRE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        let sanitize_opt_narration = |n: Option<NarrationCue>| -> CoreResult<Option<NarrationCue>> {
            match n {
                Some(cue) if valid_narration(&cue) => Ok(Some(sanitize_narration(cue))),
                Some(_) => Err(upstream("cell returned an invalid narration")),
                None => Ok(None),
            }
        };
        match resp {
            InternalCellTriggerDecision::StartRun(cell_resp) => {
                let has_full_v3 = client_accepts_full_v3(req.capabilities.as_deref());
                let optional_max_turns =
                    client_accepts_optional_max_turns(req.capabilities.as_deref());
                let start = self.build_start_response(
                    ctx,
                    run_id,
                    "auto",
                    CompactIssue::default(),
                    true,
                    true,
                    has_full_v3,
                    optional_max_turns,
                    true,
                    &cell.cell_id,
                    *cell_resp,
                    now_ms,
                )?;
                Ok(TriggerDecision::StartRun(Box::new(start)))
            }
            InternalCellTriggerDecision::AttachExisting {
                run_id,
                workflow_id,
                narration,
            } => {
                if !is_valid_id(&run_id) || !is_valid_id(&workflow_id) {
                    return Err(upstream(
                        "cell returned invalid attach_existing trigger decision",
                    ));
                }
                Ok(TriggerDecision::AttachExisting {
                    run_id,
                    workflow_id,
                    narration: sanitize_opt_narration(narration)?,
                })
            }
            InternalCellTriggerDecision::Queued {
                queue_id,
                workflow_id,
                position,
                narration,
            } => {
                if !is_valid_id(&queue_id) || !is_valid_id(&workflow_id) {
                    return Err(upstream("cell returned invalid queued trigger decision"));
                }
                Ok(TriggerDecision::Queued {
                    queue_id,
                    workflow_id,
                    position,
                    narration: sanitize_opt_narration(narration)?,
                })
            }
            InternalCellTriggerDecision::Deferred {
                retry_after_ms,
                reason_code,
                narration,
            } => {
                if !is_valid_id(&reason_code) {
                    return Err(upstream("cell returned invalid deferred trigger decision"));
                }
                Ok(TriggerDecision::Deferred {
                    retry_after_ms,
                    reason_code,
                    narration: sanitize_opt_narration(narration)?,
                })
            }
            InternalCellTriggerDecision::NoOp {
                reason_code,
                narration,
            } => {
                if !is_valid_id(&reason_code) {
                    return Err(upstream("cell returned invalid no_op trigger decision"));
                }
                Ok(TriggerDecision::NoOp {
                    reason_code,
                    narration: sanitize_opt_narration(narration)?,
                })
            }
        }
    }

    async fn pending_triggers_impl(
        &self,
        ctx: &AuthContext,
        req: &PendingTriggersRequest,
        now_ms: u64,
    ) -> CoreResult<PendingTriggersResponse> {
        if !is_valid_id(&req.device_id) {
            return Err(CoreError::BadRequest("invalid device_id".into()));
        }
        if !ct_eq(req.device_id.as_bytes(), ctx.device_id.as_bytes()) {
            return Err(CoreError::Forbidden(
                "pending triggers device_id must match authenticated device",
            ));
        }
        if req.project_ids.len() > L::MAX_PROJECT_IDS
            || req
                .project_ids
                .iter()
                .any(|p| p.is_empty() || p.len() > L::MAX_RUN_CONTEXT_FIELD_CHARS)
        {
            return Err(CoreError::BadRequest("invalid project_ids".into()));
        }
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let body = InternalCellPendingTriggersRequest {
            caller: caller(ctx),
            device_id: ctx.device_id.clone(),
            project_ids: req.project_ids.clone(),
        };
        let resp: PendingTriggersResponse = self
            .call(
                &cell,
                ctx.pool,
                PATH_TRIGGERS_PENDING,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        if resp.due.len() > L::MAX_DUE_TRIGGERS {
            return Err(upstream("cell returned too many pending triggers"));
        }
        let mut due = Vec::with_capacity(resp.due.len());
        for item in resp.due {
            let queue_id_ok = match (item.kind, item.queue_id.as_deref()) {
                (PendingTriggerKind::QueuedWork, Some(q)) => is_valid_id(q),
                (PendingTriggerKind::PullHygieneFollowUp, None) => true,
                _ => false,
            };
            if !is_valid_id(&item.trigger_fire_id)
                || item.project_id.is_empty()
                || item.project_id.len() > L::MAX_RUN_CONTEXT_FIELD_CHARS
                || !is_valid_id(&item.workflow_id)
                || !queue_id_ok
                || !valid_narration(&item.narration)
            {
                return Err(upstream("cell returned invalid due trigger"));
            }
            due.push(DueTrigger {
                kind: item.kind,
                trigger_fire_id: item.trigger_fire_id,
                project_id: item.project_id,
                workflow_id: item.workflow_id,
                queue_id: item.queue_id,
                narration: sanitize_narration(item.narration),
            });
        }
        Ok(PendingTriggersResponse {
            protocol_version: PROTOCOL_VERSION_V3.into(),
            due,
            next_poll_ms: resp.next_poll_ms,
        })
    }

    async fn intervene_impl(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &InterveneRequest,
        now_ms: u64,
    ) -> CoreResult<InterveneResponse> {
        if claims.is_terminal() {
            return Err(CoreError::Conflict("run already finished"));
        }
        if !claims.is_v3() {
            return Err(CoreError::BadRequest(
                "intervene requires protocol_version v3".into(),
            ));
        }
        if req.instruction.chars().count() > L::MAX_INTERVENTION_INSTRUCTION_CHARS {
            return Err(CoreError::BadRequest("instruction too long".into()));
        }
        let (cell, cursor) = self.pinned_cell(&claims)?;
        let next_step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        let body = InternalCellInterveneRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            kind: req.kind,
            instruction: sanitize_text(&req.instruction, L::MAX_INTERVENTION_INSTRUCTION_CHARS),
            client_request_id: req.client_request_id.clone(),
        };
        let resp: InternalCellDirectiveResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_INTERVENE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        let mut next = claims;
        next.step_seq = next_step_seq;
        next.issued_at_ms = now_ms;
        next.flags &= !FLAG_AWAITING_HUMAN;
        next.flags_ext &= FLAG_EXT_PERSISTENT_MASK;
        let adv = self.apply(next, resp, now_ms)?;
        Ok(InterveneResponse {
            protocol_version: adv.response.protocol_version,
            run_token: adv.response.run_token,
            decision: adv.response.decision,
            narration: adv.response.narration,
            remaining_stages: adv.response.remaining_stages,
        })
    }

    async fn orc_impl(
        &self,
        ctx: &AuthContext,
        claims: &RunClaims,
        req: &OrcDecideRequest,
        now_ms: u64,
    ) -> CoreResult<OrcDecideResponse> {
        let (cell, cursor) = self.pinned_cell(claims)?;
        if req.providers.len() > L::MAX_PROVIDERS
            || req
                .providers
                .iter()
                .any(|p| p.models.len() > L::MAX_MODELS_PER_PROVIDER)
        {
            return Err(CoreError::BadRequest("too many providers or models".into()));
        }
        let body = InternalCellOrcRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            providers: req.providers.clone(),
            budget: req.budget,
            previous_provider: req.previous_provider.clone(),
        };
        let mut resp: OrcDecideResponse = self
            .call(
                &cell,
                claims.pool,
                PATH_ORC_DECIDE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await?;
        if resp.fallbacks.len() > L::MAX_PROVIDERS * L::MAX_MODELS_PER_PROVIDER {
            return Err(upstream("cell returned an invalid orc decision"));
        }
        resp.protocol_version = PROTOCOL_VERSION.into();
        Ok(resp)
    }
}

impl WorkflowBackend for ElsaCellBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::ElsaCells
    }

    fn run_ttl_ms(&self) -> u64 {
        self.s.run_ttl_ms
    }

    fn start<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a StartRunRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<StartRunResponse>> {
        Box::pin(self.start_impl(ctx, req, now_ms))
    }

    fn advance<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a NextStepRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        Box::pin(self.advance_impl(ctx, claims, req, now_ms))
    }

    fn respond<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a RespondRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        Box::pin(self.respond_impl(ctx, claims, req, now_ms))
    }

    fn events<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a RunEventsRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<RunEventsResponse>> {
        Box::pin(self.events_impl(ctx, claims, req, now_ms))
    }

    fn evaluate<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a EvaluateRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<EvaluateResponse>> {
        Box::pin(self.evaluate_impl(ctx, claims, req, now_ms))
    }

    fn orc_decide<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: &'a RunClaims,
        req: &'a OrcDecideRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<OrcDecideResponse>> {
        Box::pin(self.orc_impl(ctx, claims, req, now_ms))
    }

    fn active<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a ActiveRunsRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<ActiveRunsResponse>> {
        Box::pin(self.active_impl(ctx, req, now_ms))
    }

    fn cancel<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a CancelRunRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<Advanced>> {
        Box::pin(self.cancel_impl(ctx, claims, req, now_ms))
    }

    fn fire_trigger<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a FireTriggerRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<TriggerDecision>> {
        Box::pin(self.fire_trigger_impl(ctx, req, now_ms))
    }

    fn pending_triggers<'a>(
        &'a self,
        ctx: &'a AuthContext,
        req: &'a PendingTriggersRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<PendingTriggersResponse>> {
        Box::pin(self.pending_triggers_impl(ctx, req, now_ms))
    }

    fn intervene<'a>(
        &'a self,
        ctx: &'a AuthContext,
        claims: RunClaims,
        req: &'a InterveneRequest,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<InterveneResponse>> {
        Box::pin(self.intervene_impl(ctx, claims, req, now_ms))
    }

    fn erase_seat<'a>(
        &'a self,
        tenant: &'a str,
        seat: &'a str,
        now_ms: u64,
    ) -> BoxFut<'a, CoreResult<SeatErasure>> {
        Box::pin(self.erase_seat_impl(tenant, seat, now_ms))
    }
}

#[cfg(test)]
mod wait_expiry_tests {
    use super::wait_expiry;

    #[test]
    fn none_or_zero_means_no_deadline() {
        assert_eq!(wait_expiry(None), 0);
        assert_eq!(wait_expiry(Some(0)), 0);
        assert_eq!(wait_expiry(Some(500)), 500);
        assert_eq!(wait_expiry(Some(5_000)), 5_000);
    }
}
