//! The workflow backend: the tenant's pinned .NET `Tamma.ElsaServer` cell,
//! reached over signed internal HTTP.
//!
//! Handlers only ever call it *after* the request has been authenticated,
//! entitlement-checked and rate-limited, so a Free-tier seat can never cause
//! traffic to an Elsa cell.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{de::DeserializeOwned, Serialize};
use tamma_brain_core::{
    auth::AuthContext,
    cells::{CellDirectory, CellServiceKey, SignedRequest},
    engine::{
        compact_issue, derive_step_id, finalize_directive, genesis_hash, require_current_client,
        validate_receipt, verify_child_proofs, Advanced, DirectiveParts, Engine,
    },
    store::{bookmark_tag, IdemKey, IdemOutcome, IdempotencyStore, Op, PositionWrite, RunPosition},
    token::{
        CellCursor, CompactIssue, PendingWait, RunClaims, FLAG_APPROVAL_CHANGES,
        FLAG_AWAITING_HUMAN, FLAG_COMPLETED, FLAG_ESCALATED, FLAG_HALTED, FLAG_PROTOCOL_V2,
        FLAG_REWORK_STEP, FLAG_TERMINAL, MAX_PENDING_CHILDREN,
    },
    util::{
        check_direction_answer, ct_eq, is_hex_sha256, is_valid_id, sanitize_line, sanitize_text,
        sha256,
    },
    CoreError, CoreResult,
};
use tamma_brain_protocol::{
    admin::{CellInfo, CellStatus},
    assumptions_bounded, check_capabilities, inputs_ok,
    internal::{
        InternalActiveRun, InternalAwaitHuman, InternalCaller, InternalCatalogWorkflow,
        InternalCellActiveRequest, InternalCellCancelRequest, InternalCellCatalogRequest,
        InternalCellContinueRequest, InternalCellDecision, InternalCellDirectiveResponse,
        InternalCellEraseSeatRequest, InternalCellEvaluateRequest, InternalCellEventsRequest,
        InternalCellNextStepRequest, InternalCellOpenRunsRequest, InternalCellOrcRequest,
        InternalCellRespondRequest, InternalCellStartRequest, InternalChildResult,
        InternalCompleteBody, InternalEraseSeatResponse, InternalOpenRun, InternalOpenRunsResponse,
        InternalStep, ERROR_SEAT_BUSY, HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID,
        HEADER_TS, PATH_ACTIVE, PATH_CANCEL, PATH_CONTINUE, PATH_ERASE_SEAT, PATH_EVALUATE,
        PATH_EVENTS, PATH_NEXT_STEP, PATH_OPEN, PATH_ORC_DECIDE, PATH_RESPOND, PATH_START,
        PATH_START_ONCE, PATH_WORKFLOW_CATALOG,
    },
    is_sha256_hex, limits as L, receipt_result_ok,
    triage::{
        answer_may_cross, check_receipt_fields, check_receipt_fields_for_rework,
        is_allowed_tamma_label, is_closed_vocabulary_workflow, needs_run_context,
    },
    trim_assumption_extras, ActiveRun, ActiveRunsRequest, ActiveRunsResponse, ActiveWait,
    AnsweredBy, Assumption, AwaitHumanDirective, CancelOpenRunOutcome, CancelOpenRunResponse,
    CellPool, ChildRunState, ChildState, ContinueRunOutcome, ContinueRunResponse, Decision,
    DocumentSummary, EscalationDirective, EvaluateRequest, EvaluateResponse, ExactCall, Finding,
    HaltCode, HaltReason, IssueContext, NextStepRequest, NextStepResponse, OpenRun, OpenRunsAfter,
    OpenRunsResponse, OrcDecideRequest, OrcDecideResponse, RespondRequest, ResumeState, RunContext,
    RunEnding, RunEventsRequest, RunEventsResponse, RunOutcome, RunSummary, SeatTier,
    SpawnSubWorkflows, StartRunRequest, StartRunResponse, StepDirective, SubWorkflowSpawn,
    UnreadableReason, WaitOption, WaitQuestion, WaitingFor, WorkflowCatalogEntry,
    WorkflowCatalogResponse, WorkflowTier, CELL_ERROR_CLIENT_UPDATE_REQUIRED,
    MAX_CATALOG_RESPONSE_BYTES, MAX_CATALOG_WORKFLOWS, MAX_FOR_EACH_TARGETS, PROTOCOL_VERSION,
    PROTOCOL_VERSION_V2, PROTOCOL_VERSION_V3, WORKFLOW_UNAVAILABLE_REASON,
};
use tamma_brain_protocol::{
    client_declares, is_refusal_disputed, triage::DESKTOP_CODING_WORKFLOW_ID,
    triage::DESKTOP_DEBUG_WORKFLOW_ID, CAPABILITY_APPROVAL_CHANGES, CAPABILITY_REFUSAL_DISPUTE,
    CAPABILITY_REFUSAL_FLOWS, CELL_ERROR_NO_MEASURED_FAILURE,
    CELL_ERROR_UNEXPECTED_MEASURED_FAILURE, STAGE_REFUSAL_FLOW,
};
use tamma_brain_protocol::{
    target_number, ForEach, ForEachMode, ForEachOnError, StepOutput, StepPrompt, MAX_FOR_EACH_FLOWS,
};
use uuid::Uuid;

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

/// Most bytes one byte of text takes once a cell's JSON writer escapes it:
/// a one-byte character such as `<` or a control character as `\u00XX`.
const MAX_ESCAPE_PER_BYTE: usize = 6;
/// Most bytes one character takes escaped: a character outside the BMP as
/// two `\uXXXX`.
const MAX_ESCAPE_PER_CHAR: usize = 12;

/// Upper bound on a cell answer (Tamma engine 13): for each child of the
/// largest spawn ([`MAX_PENDING_CHILDREN`]), a prompt at
/// [`L::MAX_PROMPT_TEXT_BYTES`] and a brief and acceptance checks at
/// [`MAX_BRIEF_CHARS`], [`MAX_ACCEPTANCE_CHECKS`] × [`MAX_CHECK_CHARS`],
/// all escaped at worst, and 1 MiB for everything else. 11,984,896 bytes
/// (about 11.4 MiB). The catalog keeps its own bound.
pub const MAX_CELL_ANSWER_BYTES: usize = 1024 * 1024
    + MAX_PENDING_CHILDREN
        * (L::MAX_PROMPT_TEXT_BYTES * MAX_ESCAPE_PER_BYTE
            + (MAX_BRIEF_CHARS + MAX_ACCEPTANCE_CHECKS * MAX_CHECK_CHARS) * MAX_ESCAPE_PER_CHAR);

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
            max_response_bytes: MAX_CELL_ANSWER_BYTES,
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
    /// The shared idempotency store: where each child run stands
    /// ([`IdempotencyStore::run_mark`]), to mint its token again.
    positions: Arc<dyn IdempotencyStore>,
}

/// How long a client waits before asking again when the store cannot say
/// where a child is.
const STORE_RETRY_MS: u64 = 1_000;

fn opaque_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_graphic())
}

/// Most inputs a `sub_flow` child takes, the longest value in UTF-16 code
/// units, and the longest stage id a child reads, as the cell checks a flow
/// file (`CatalogFlowPolicy.SubFlows.cs`, `CatalogFlowPolicy.cs`).
const MAX_SUB_FLOW_INPUTS: usize = 16;
const MAX_SUB_FLOW_INPUT_UTF16: usize = 500;
const MAX_SUB_FLOW_READ_ID: usize = 64;

/// Inputs the cell gives a child of a stage that runs a flow per target
/// itself, when the child declares them (Tamma #806): its target's number
/// and how many there are, in digits. The parent's flow may not give them,
/// so they come on top of its [`MAX_SUB_FLOW_INPUTS`].
const TARGET_INPUT_INDEX: &str = "index";
const TARGET_INPUT_COUNT: &str = "count";

/// A `sub_flow` child's `inputs` and `reads_stages` within the cell's own
/// bounds: they reach the client unchanged, or the answer is refused.
/// `target` is the child's target number and the stage's `max`, for a
/// child of a stage with `for_each`.
fn valid_sub_flow_fields(
    ch: &tamma_brain_protocol::internal::InternalChildSpawn,
    target: Option<(usize, usize)>,
) -> bool {
    // `[a-z][a-z0-9_]{0,63}`.
    let name_ok = |n: &str| {
        n.len() <= 64
            && n.starts_with(|c: char| c.is_ascii_lowercase())
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    // Fixed text of one line: no run-time data (`{`, `}`) goes to a child.
    let value_ok = |v: &str| {
        v.encode_utf16().count() <= MAX_SUB_FLOW_INPUT_UTF16
            && !v.chars().any(|c| c.is_control() || c == '{' || c == '}')
    };
    // A number as the cell writes it: digits, no leading zero.
    let number = |v: &str| {
        {
            (v.len() == 1 || !v.starts_with('0'))
                && v.len() <= 2
                && v.bytes().all(|b| b.is_ascii_digit())
        }
        .then(|| v.parse::<usize>().ok())
        .flatten()
    };
    let inputs_ok = ch.inputs.as_ref().map_or(true, |m| {
        let given = |n: &&String| {
            target.is_none()
                || (n.as_str() != TARGET_INPUT_INDEX && n.as_str() != TARGET_INPUT_COUNT)
        };
        let target_ok = target.map_or(true, |(at, max)| {
            m.get(TARGET_INPUT_INDEX)
                .map_or(true, |v| number(v) == Some(at))
                && m.get(TARGET_INPUT_COUNT).map_or(true, |v| {
                    number(v).is_some_and(|count| at < count && count <= max)
                })
        });
        m.keys().filter(given).count() <= MAX_SUB_FLOW_INPUTS
            && m.iter().all(|(n, v)| name_ok(n) && value_ok(v))
            && target_ok
    });
    // A stage id (letters, digits, `.`, `_`, `-`, `:`), at most 64; ASCII
    // only, as every stage id the gateway passes on.
    let read_ok = |r: &str| r.len() <= MAX_SUB_FLOW_READ_ID && is_valid_id(r);
    let reads_ok = ch.reads_stages.as_ref().map_or(true, |rs| {
        rs.len() <= tamma_brain_core::catalog::floors::MAX_READS_STAGES
            && rs
                .iter()
                .enumerate()
                .all(|(i, r)| read_ok(r) && !rs[..i].contains(r))
    });
    inputs_ok && reads_ok
}

/// An ending the cell makes on its own, never from a client's receipt or
/// answer: a cancel (this one, an earlier one, the parent's), a wait timer
/// and the parked-run sweep (`wait_expired`, `run_expired`), also when a
/// flow's route escalates with one of those codes after its timer.
fn is_own_ending(d: &InternalCellDecision) -> bool {
    match d {
        InternalCellDecision::Halt(h) => matches!(
            h.code,
            HaltCode::Cancelled | HaltCode::WaitExpired | HaltCode::RunExpired
        ),
        InternalCellDecision::Escalate(e) => {
            matches!(e.reason_code.as_str(), "wait_expired" | "run_expired")
        }
        _ => false,
    }
}

/// Whether the cell ended the run on its own: it says so (`ended_by_cell`,
/// Tamma engine 21), or the decision is one only the cell makes
/// ([`is_own_ending`], for a cell before engine 21). `ended_by_cell` is
/// only ever `true`, and only with an ending: anything else is the cell's
/// fault (`502`).
fn cell_ended(r: &InternalCellDirectiveResponse) -> CoreResult<bool> {
    match r.ended_by_cell {
        None => Ok(is_own_ending(&r.decision)),
        Some(true) if is_ending(&r.decision) => Ok(true),
        Some(_) => Err(upstream("cell returned ended_by_cell out of bounds")),
    }
}

/// Most stages a cell's flow has (`CatalogFlowPolicy.MaxStages`), so the most
/// `accepted_open_findings` names.
const MAX_ACCEPTED_STAGES: usize = 64;

/// The stages where a person accepted open findings, for the client beside
/// the ending the cell answers with (Tamma engine 23): one or more stage
/// ids, each once. A list that is anything else, or beside no ending, is
/// left out and logged, never its content: the ending must not be lost over
/// a note on it.
fn accepted_open_findings(r: &mut InternalCellDirectiveResponse) -> Option<Vec<String>> {
    let list = r.accepted_open_findings.take()?;
    let stages = serde_json::from_value::<Vec<String>>(list)
        .ok()
        .filter(|ids| {
            is_ending(&r.decision)
                && (1..=MAX_ACCEPTED_STAGES).contains(&ids.len())
                && ids
                    .iter()
                    .enumerate()
                    .all(|(i, id)| is_valid_id(id) && !ids[..i].contains(id))
        });
    if stages.is_none() {
        tracing::warn!("cell returned accepted_open_findings out of bounds; left out");
    }
    stages
}

/// Whether the gateway itself keeps a wait of `workflow_id` raised for
/// `reason` for the person: `desktop-coding`'s
/// [`WAIT_REASON_RED_TESTS_EDITED`], as the cell's own rule has it
/// (`OnlyAPersonAnswers`, Tamma engine 21). The one place that says so: such
/// a wait is sealed in the run token ([`PendingWait::of_cell`]), and no other
/// is, and [`is_persons_wait`] refuses anyone else's answer to it.
///
/// [`WAIT_REASON_RED_TESTS_EDITED`]: tamma_brain_protocol::WAIT_REASON_RED_TESTS_EDITED
fn only_the_person_answers(workflow_id: &str, reason: &str) -> bool {
    workflow_id == tamma_brain_protocol::triage::DESKTOP_CODING_WORKFLOW_ID
        && reason == tamma_brain_protocol::WAIT_REASON_RED_TESTS_EDITED
}

/// Whether `claims` are at the wait `wait_id` and only the person answers
/// it. An older gateway carries a sealed wait along to later steps and
/// waits, so it counts only while the run waits, and only for the wait it
/// names (a run never uses a wait id twice). A token with none says nothing:
/// the cell decides.
fn is_persons_wait(claims: &RunClaims, wait_id: &str) -> bool {
    claims.is_awaiting_human()
        && claims.pending_wait.as_ref().is_some_and(|w| {
            w.wait_id == wait_id && only_the_person_answers(&claims.workflow_id, &w.reason_code)
        })
}

/// Whether `d` ends the run (any terminal decision).
fn is_ending(d: &InternalCellDecision) -> bool {
    matches!(
        d,
        InternalCellDecision::Halt(_)
            | InternalCellDecision::Complete(_)
            | InternalCellDecision::NotDelivered(_)
            | InternalCellDecision::Escalate(_)
    )
}

/// The retryable `503` for a store that cannot answer.
fn store_retry() -> CoreError {
    CoreError::StoreUnavailable {
        retry_after_ms: STORE_RETRY_MS,
    }
}

/// Whether `ended` is the end of `parent`'s part `id`, for the same owner.
fn ended_part_of(parent: &RunClaims, id: Uuid, ended: &RunClaims) -> bool {
    ended.is_terminal()
        && ended.run_id == id
        && ended.parent_run_id == Some(parent.run_id)
        && ended.tenant_id == parent.tenant_id
        && ended.seat_id == parent.seat_id
        && ended.pool == parent.pool
}

/// A run's terminal record, as the answer it is.
fn stored_answer(record: Arc<[u8]>) -> CoreResult<Advanced> {
    let response: NextStepResponse = serde_json::from_slice(&record)
        .map_err(|_| CoreError::Internal("unreadable terminal record".into()))?;
    Ok(Advanced {
        response,
        next_stage_id: None,
        watermark_ids: Vec::new(),
        stored: Some(record),
    })
}

/// `child_states` from a cell within bounds: at most
/// [`MAX_PENDING_CHILDREN`], each naming an instance id the gateway accepts
/// once, and a target (Tamma #806) as the cell names one; `ended` only for
/// a child with a target, which only a stage with `for_each` has.
fn child_states_ok(states: &[ChildState]) -> bool {
    states.len() <= MAX_PENDING_CHILDREN
        && states.iter().enumerate().all(|(i, s)| {
            opaque_ok(&s.child_run_id, MAX_INSTANCE_ID_CHARS)
                && !states[..i].iter().any(|o| o.child_run_id == s.child_run_id)
                && s.target
                    .as_deref()
                    .map_or(s.state != ChildRunState::Ended, |t| {
                        target_number(t, MAX_FOR_EACH_FLOWS).is_some()
                    })
        })
}

/// `child_states` as the client sees them: each child named by its client
/// run id, never by its `elsa_instance_id`. A child `id_of` cannot name is
/// left out. `None` when none is left.
fn public_child_states(
    states: Vec<ChildState>,
    id_of: impl Fn(&str) -> Option<Uuid>,
) -> Option<Vec<ChildState>> {
    let named: Vec<ChildState> = states
        .into_iter()
        .filter_map(|s| {
            let id = id_of(&s.child_run_id)?.to_string();
            Some(ChildState::new(id, s.state, s.target))
        })
        .collect();
    (!named.is_empty()).then_some(named)
}

/// The fields of a spawn answer for a stage that runs one child flow per
/// target (Tamma #806, engine 11). They reach the client unchanged, or the
/// answer is refused.
struct PerTarget {
    for_each: Option<ForEach>,
    output: Option<Box<StepOutput>>,
    count_targets: Option<bool>,
}

impl PerTarget {
    /// The answer as the cell makes it (`CatalogFlowPolicy.EachChild.cs`,
    /// `ValidateForEach`, `ValidateSubFlows`):
    ///
    /// * Each child at a step listed once.
    /// * With `for_each`: 1 to [`MAX_FOR_EACH_FLOWS`] targets, an `output`
    ///   of `local` caps only, every child and child state for one target
    ///   below `max`, each target for one child, and each child at a step
    ///   `running` in `child_states` (so never `ended`). A sequential stage
    ///   runs one child at a time, and no `count_targets`.
    /// * Without it: no `output`, and no child with a target (so none
    ///   `ended`, [`child_states_ok`]).
    /// * `count_targets` only ever `true`: on the ordinary child that makes
    ///   the list.
    fn fits(
        &self,
        children: &[tamma_brain_protocol::internal::InternalChildSpawn],
        states: &[ChildState],
    ) -> bool {
        if self.count_targets == Some(false) {
            return false;
        }
        // The bridge lists each child once, from one record per child.
        if children.iter().enumerate().any(|(i, c)| {
            children[..i]
                .iter()
                .any(|o| o.elsa_instance_id == c.elsa_instance_id)
        }) {
            return false;
        }
        let Some(e) = &self.for_each else {
            return self.output.is_none()
                && children.iter().all(|c| c.target.is_none())
                && states.iter().all(|s| s.target.is_none());
        };
        let max = e.max as usize;
        let output_ok = self.output.as_deref().map_or(true, |o| {
            o.report.is_none()
                && o.result_from.is_none()
                && o.rules.is_none()
                && o.repair_turns.is_none()
                && output_in_bounds(o)
        });
        // Each child named once per target and each target for one child,
        // whether it is at a step, in `child_states`, or both.
        let mut targets: Vec<(&str, usize)> = Vec::new();
        let named = children
            .iter()
            .map(|c| (c.elsa_instance_id.as_str(), c.target.as_deref()))
            .chain(
                states
                    .iter()
                    .map(|s| (s.child_run_id.as_str(), s.target.as_deref())),
            );
        for (inst, target) in named {
            let Some(n) = target.and_then(|t| target_number(t, max)) else {
                return false;
            };
            match targets.iter().find(|(i, _)| *i == inst) {
                Some((_, m)) if *m != n => return false,
                Some(_) => {}
                None if targets.iter().any(|(_, m)| *m == n) => return false,
                None => targets.push((inst, n)),
            }
        }
        // The bridge builds both lists from the same records
        // (`SubFlowEnvelopeAsync`): a child at a step is `running`.
        let states_match = children.iter().all(|c| {
            states
                .iter()
                .any(|s| s.child_run_id == c.elsa_instance_id && s.state == ChildRunState::Running)
        });
        // Only an ordinary child that makes the list counts its targets
        // (`SubFlowJson`); a flow per target never does.
        for_each_in_bounds(e, MAX_FOR_EACH_FLOWS)
            && output_ok
            && states_match
            && self.count_targets.is_none()
            && (e.mode == ForEachMode::Parallel || targets.len() <= 1)
    }

    /// A child's target number and the stage's `max`, once [`Self::fits`].
    fn target_of(
        &self,
        ch: &tamma_brain_protocol::internal::InternalChildSpawn,
    ) -> Option<(usize, usize)> {
        let max = self.for_each.as_ref()?.max as usize;
        Some((target_number(ch.target.as_deref()?, max)?, max))
    }
}

/// The client run ids of the children a spawn answer names, and the children
/// the parent waits for after it.
struct ChildIds {
    /// Each child of the answer the gateway can name, with its run id. A
    /// child left out here is not shown to the client at all: the client
    /// keeps the id and token it holds for it.
    named: Vec<(String, Uuid)>,
    /// What the parent waits for: each with its instance when known.
    pending: Vec<(Option<String>, Uuid)>,
}

/// Names the children `instances` of a spawn answer at `stage_id` (each
/// once, in order).
///
/// A child keeps the id the parent's token holds for it: the one its
/// instance map gives, or the id derived from the parent's run id and its
/// instance ([`Engine::child_run_id`]) when the token holds that one. A
/// token from before the map holds random ids only, and nothing says which
/// instance each is, so they are never paired by position: only when the
/// token waits for one such child and the answer names one child the token
/// does not hold are the two paired. Otherwise no child the token cannot
/// name is shown, no new id is handed out, and the parent keeps its ids;
/// the client keeps the child tokens it holds. Any other child is new and
/// gets the derived id.
///
/// The parent then waits for the named children and, at the same stage,
/// for the ones it waited for that the answer no longer names (they ended,
/// and their completion proofs may still come at fan-in).
fn child_run_ids(
    engine: &Engine,
    parent: &RunClaims,
    stage_id: &str,
    instances: &[String],
) -> ChildIds {
    let same_stage = parent.cell.as_ref().is_some_and(|c| c.stage_id == stage_id);
    let held_by_map = |inst: &str| {
        parent
            .pending_child_instances
            .iter()
            .position(|p| p == inst)
            .and_then(|at| parent.pending_children.get(at).copied())
    };
    let derived = |inst: &str| engine.child_run_id(&parent.run_id, inst);
    // Each instance with the id the token holds for it, if any.
    let held: Vec<(String, Option<Uuid>)> = instances
        .iter()
        .map(|inst| {
            let id = held_by_map(inst).or_else(|| {
                let d = derived(inst);
                parent.pending_children.contains(&d).then_some(d)
            });
            (inst.clone(), id)
        })
        .collect();
    // Ids the token holds that no instance above accounts for.
    let unclaimed: Vec<(Option<String>, Uuid)> = if same_stage {
        parent
            .pending_children
            .iter()
            .enumerate()
            .filter(|(_, id)| !held.iter().any(|(_, h)| *h == Some(**id)))
            .map(|(at, id)| (parent.pending_child_instances.get(at).cloned(), *id))
            .collect()
    } else {
        Vec::new()
    };
    // Random ids from before the map: they could be any of the children
    // the token does not hold.
    let legacy: Vec<Uuid> = unclaimed
        .iter()
        .filter(|(inst, _)| inst.is_none())
        .map(|(_, id)| *id)
        .collect();
    let unheld = held.iter().filter(|(_, id)| id.is_none()).count();
    let pair = legacy.len() == 1 && unheld == 1;
    let mut named = Vec::with_capacity(held.len());
    let mut pending = Vec::with_capacity(held.len() + unclaimed.len());
    for (inst, id) in held {
        let id = match id {
            Some(id) => Some(id),
            None if pair => Some(legacy[0]),
            None if legacy.is_empty() => Some(derived(&inst)),
            None => None,
        };
        if let Some(id) = id {
            pending.push((Some(inst.clone()), id));
            named.push((inst, id));
        }
    }
    for (inst, id) in unclaimed {
        if !(pair && inst.is_none()) {
            pending.push((inst, id));
        }
    }
    ChildIds { named, pending }
}

fn unavailable() -> CoreError {
    CoreError::CellUnavailable {
        retry_after_ms: tamma_brain_core::cells::DEFAULT_CELL_RETRY_AFTER_MS,
    }
}

fn upstream(msg: &'static str) -> CoreError {
    CoreError::CellUpstream(msg.to_string())
}

/// The kind of a cell body's decode error, for the log: `syntax` (not
/// JSON), `eof` (cut short), `data` (JSON, not the contract) or `io`.
fn decode_kind(e: &serde_json::Error) -> &'static str {
    use serde_json::error::Category;
    match e.classify() {
        Category::Io => "io",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "eof",
    }
}

/// Where in a cell body the typed decode of `T` failed (`decision.body.steps[0]`),
/// for the log. The body's own text never appears: a segment is written only
/// when it is a field name of `T`'s protocol types (from its JSON schema); a
/// key of a dynamic map is `{key}`, any other variant `{variant}`, an array
/// index `[n]`, and the path stops at 16 segments.
fn decode_path<T: DeserializeOwned + schemars::JsonSchema>(buf: &[u8]) -> String {
    use serde_path_to_error::Segment;
    let mut de = serde_json::Deserializer::from_slice(buf);
    let Err(e) = serde_path_to_error::deserialize::<_, T>(&mut de) else {
        return "?".into();
    };
    let names = field_names::<T>();
    let known = |k: &str, placeholder: &str| {
        if names.contains(k) {
            k.to_string()
        } else {
            placeholder.to_string()
        }
    };
    let field = |k: &str| known(k, "{key}");
    let mut out = String::new();
    for (i, seg) in e.path().iter().enumerate() {
        if i == 16 {
            out.push_str(".…");
            break;
        }
        match seg {
            Segment::Seq { index } => out.push_str(&format!("[{index}]")),
            Segment::Map { key } => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(&field(key));
            }
            Segment::Enum { variant } => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(&known(variant, "{variant}"));
            }
            Segment::Unknown => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push('?');
            }
        }
    }
    if out.is_empty() {
        ".".into()
    } else {
        out
    }
}

/// Every object property name in `T`'s JSON schema: the protocol's own field
/// names. A dynamic map's keys are data (`additionalProperties`), never these.
fn field_names<T: schemars::JsonSchema>() -> std::collections::BTreeSet<String> {
    fn collect(v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
        match v {
            serde_json::Value::Object(m) => {
                if let Some(serde_json::Value::Object(props)) = m.get("properties") {
                    out.extend(props.keys().cloned());
                }
                m.values().for_each(|x| collect(x, out));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|x| collect(x, out)),
            _ => {}
        }
    }
    let mut out = std::collections::BTreeSet::new();
    if let Ok(schema) = serde_json::to_value(schemars::schema_for!(T)) {
        collect(&schema, &mut out);
    }
    out
}

/// The innermost cause of a transport error (`connection reset`, `stream
/// closed because of a broken pipe`): the error kind, without the URL.
fn transport_cause(e: &reqwest::Error) -> String {
    let Some(mut cause) = std::error::Error::source(e) else {
        return "request".into();
    };
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string().chars().take(120).collect()
}

/// A success status whose body could not be read whole, for the log.
fn log_unread_body(cell: &CellInfo, path: &'static str, status: u16, e: &CoreError) {
    let reason = match e {
        CoreError::CellUpstream(r) => r.as_str(),
        CoreError::CellUnavailable { .. } => "body read timed out",
        _ => "body unreadable",
    };
    tracing::warn!(
        cell_id = %cell.cell_id,
        endpoint = path,
        status,
        reason,
        "elsa cell body could not be read"
    );
}

/// Why a cell body did not decode: an exact call of a type this gateway does
/// not read gets its own closed code naming the type; anything else stays a
/// generic contract error.
fn decode_error(buf: &[u8]) -> CoreError {
    match serde_json::from_slice::<serde_json::Value>(buf)
        .ok()
        .as_ref()
        .and_then(unknown_call_type)
    {
        Some(name) => {
            let err = CoreError::unknown_call_type(&name);
            // Only the sanitized name is logged.
            tracing::warn!(error = %err, "elsa cell sent an unknown exact call type");
            err
        }
        None => upstream("cell response did not match contract"),
    }
}

/// The first exact call `type` that is not one of [`ExactCall::TYPES`], in
/// the steps of a cell decision: an `execute` body, or the children of a
/// `spawn_sub_workflows` body. Nothing else is searched.
pub(crate) fn unknown_call_type(v: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let decision = v.get("decision")?;
    let body = decision.get("body")?;
    let steps: Vec<&Value> = match decision.get("kind").and_then(Value::as_str)? {
        "execute" => vec![body],
        "spawn_sub_workflows" => body
            .get("children")
            .and_then(Value::as_array)
            .map(|cs| cs.iter().filter_map(|c| c.get("step")).collect())
            .unwrap_or_default(),
        _ => return None,
    };
    steps
        .into_iter()
        .filter_map(|s| s.get("exact_calls").and_then(Value::as_array))
        .flatten()
        .find_map(|call| match call.get("type") {
            Some(Value::String(t)) if !ExactCall::TYPES.contains(&t.as_str()) => Some(t.clone()),
            _ => None,
        })
}

/// The typed decode of a cell's success body ([`ElsaCellBackend::call`]).
/// A `not_delivered` body is typed (Tamma #803), so it decodes as it is and
/// one out of bounds is malformed: no retry without it. A field named twice
/// fails the typed decode too.
fn decode_body<Resp: DeserializeOwned + schemars::JsonSchema>(
    cell: &CellInfo,
    path: &'static str,
    status: u16,
    buf: &[u8],
) -> CoreResult<Resp> {
    let out = match serde_json::from_slice(buf) {
        Ok(out) => out,
        Err(e) => {
            let at = decode_path::<Resp>(buf);
            tracing::warn!(
                cell_id = %cell.cell_id,
                endpoint = path,
                status,
                body_bytes = buf.len(),
                decode_kind = decode_kind(&e),
                decode_path = %at,
                line = e.line(),
                column = e.column(),
                "elsa cell response did not decode"
            );
            return Err(decode_error(buf));
        }
    };
    warn_unknown_step_keys(buf);
    Ok(out)
}

/// Log step keys of a decoded cell response that the gateway does not read.
fn warn_unknown_step_keys(buf: &[u8]) {
    use serde_json::Value;
    let Ok(v) = serde_json::from_slice::<Value>(buf) else {
        return;
    };
    let Some(decision) = v.get("decision") else {
        return;
    };
    let body = decision.get("body");
    let steps: Vec<&Value> = match decision.get("kind").and_then(Value::as_str) {
        Some("execute") => body.into_iter().collect(),
        Some("spawn_sub_workflows") => body
            .and_then(|b| b.get("children"))
            .and_then(Value::as_array)
            .map(|cs| cs.iter().filter_map(|c| c.get("step")).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    for step in steps.into_iter().filter_map(Value::as_object) {
        for key in step
            .keys()
            .filter(|k| !InternalStep::KEYS.contains(&k.as_str()))
        {
            let shown = if key.len() <= 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                key.as_str()
            } else {
                "(unreadable)"
            };
            tracing::warn!(
                field = shown,
                "elsa cell sent a step field the gateway does not read"
            );
        }
    }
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
    /// Why a `503 flow_unavailable` or `subflow_unavailable`, or a `409 run_unreadable`, was
    /// refused. Any JSON value, so a malformed one never hides `error`; read only through
    /// [`CellErrorCodeBody::flow_reason`] and [`CellErrorCodeBody::unreadable_reason`].
    #[serde(default)]
    reason: Option<serde_json::Value>,
}

/// Reads a bounded error body for `PATH_START_ONCE` in `StableStartMode::On`,
/// returning `Err(())` if the response stream is cut off or unreadable so the
/// caller maps it to retryable `503`.
async fn read_start_error_body(
    resp: &mut reqwest::Response,
) -> Result<Option<CellErrorCodeBody>, ()> {
    let mut err_buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if err_buf.len() + chunk.len() > 4096 {
                    return Err(());
                }
                err_buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return Err(()),
        }
    }
    if err_buf.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice::<CellErrorCodeBody>(&err_buf)
        .map(Some)
        .map_err(|_| ())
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

    /// The `reason` as one of [`CELL_FLOW_REASONS`]; `None` for an unknown,
    /// missing or non-string one. Never the cell's own string.
    fn flow_reason(&self) -> Option<&'static str> {
        let reason = self.reason.as_ref().and_then(serde_json::Value::as_str)?;
        CELL_FLOW_REASONS.iter().copied().find(|k| *k == reason)
    }

    /// The `reason` of a `409 run_unreadable`; `None` for an unknown,
    /// missing or non-string one.
    fn unreadable_reason(&self) -> Option<UnreadableReason> {
        // Only a string: serde also takes an object naming one.
        let reason = self.reason.as_ref().filter(|r| r.is_string())?;
        serde_json::from_value(reason.clone()).ok()
    }
}

/// The code of a cell's `503` when it has no version of a flow to start
/// (Tamma `BrainCellBridgeService.FlowUnavailable`).
const CELL_ERROR_FLOW_UNAVAILABLE: &str = "flow_unavailable";

/// The same for a flow the flow runs (Tamma engine 21: with the same
/// `reason`). Read as [`CELL_ERROR_FLOW_UNAVAILABLE`] is; where it stays a
/// `503`, the client is told the reason ([`CoreError::SubflowUnavailable`]).
const CELL_ERROR_SUBFLOW_UNAVAILABLE: &str = "subflow_unavailable";

/// The cell's `flow_unavailable` reasons (Tamma `Tamma.FlowStore.BrainFlowReasons`):
/// the only values the gateway logs or passes on. Anything else is logged as
/// `other`.
const CELL_FLOW_REASONS: [&str; 15] = [
    "store_unreachable",
    "store_access_denied",
    "store_empty",
    "store_not_configured",
    "index_malformed",
    "bad_signature",
    "wrong_store",
    "index_went_back",
    "index_changed_without_new_number",
    "definition_missing",
    "wrong_hash",
    "cell_error",
    "store_not_checked_yet",
    "not_in_store",
    "no_valid_version",
];

/// The `flow_unavailable` reasons of a start that won't pass until the flow
/// store changes or the cell next checks it: the cell's index has no valid
/// version of the flow. On a start only, the client sees
/// `WORKFLOW.NOT_AVAILABLE` with no retry-after; every other reason, and
/// these on any other call, stay `CELL.UNAVAILABLE`.
const CELL_FLOW_REASONS_NOT_AVAILABLE: [&str; 2] = ["not_in_store", "no_valid_version"];

fn workflow_not_available() -> CoreError {
    CoreError::NotAvailable("This workflow is not available right now.".into())
}

/// A cell's `409` as the client sees it (Tamma #806): status 409 always.
/// `WORKFLOW.NOT_AVAILABLE` and `instance_finished` have public codes of
/// their own; `run_unreadable` and `needs_newer_cell` are kinds of their own
/// ([`left_for_another_cell`]). The cell's other documented conflict codes
/// reach the client as the message's code, as its `400` codes do. Anything
/// else is the generic conflict.
fn cell_conflict(body: Option<&CellErrorCodeBody>) -> CoreError {
    use tamma_brain_protocol::{
        CELL_CONFLICT_CODES, CELL_CONFLICT_INSTANCE_FINISHED, CELL_CONFLICT_NEEDS_NEWER_CELL,
        CELL_CONFLICT_RUN_REPLACED, CELL_CONFLICT_RUN_UNREADABLE,
        CELL_CONFLICT_WORKFLOW_NOT_AVAILABLE,
    };
    let Some(code) = body.and_then(|b| CELL_CONFLICT_CODES.iter().find(|c| b.has_code(c)).copied())
    else {
        return CoreError::Conflict("workflow cell rejected the step");
    };
    match code {
        CELL_CONFLICT_WORKFLOW_NOT_AVAILABLE => workflow_not_available(),
        CELL_CONFLICT_INSTANCE_FINISHED => CoreError::InstanceFinished,
        CELL_CONFLICT_RUN_REPLACED => CoreError::TokenReplaced,
        CELL_CONFLICT_RUN_UNREADABLE => CoreError::RunUnreadable {
            reason: body.and_then(CellErrorCodeBody::unreadable_reason),
        },
        CELL_CONFLICT_NEEDS_NEWER_CELL => CoreError::NeedsNewerCell,
        code => CoreError::Conflict(code),
    }
}

/// Whether the cell refused the run because it cannot read it or is too old
/// for it, and left it as it is for a cell that can. A cell too old says so
/// before it looks whether the run has ended.
fn left_for_another_cell(e: &CoreError) -> bool {
    matches!(
        e,
        CoreError::RunUnreadable { .. } | CoreError::NeedsNewerCell
    )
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

/// A client's `assumptions` (Tamma engine 20) to pass to the cell: as sent,
/// whatever its shape, since the cell normalises it (#862) and never
/// refuses over it. Never a refusal here either. Only its size is capped
/// ([`L::MAX_CLIENT_ASSUMPTIONS_BYTES`]). A list over the cap first loses
/// each item too large to fit even alone with the closing note, then the
/// items whose `keeps_existing` is exactly `true`, last first, then the
/// others, last first, and ends with one item saying how many were left out
/// (`keeps_existing: false`, so the person is asked), all within the cap. A
/// non-list over the cap is dropped: the cell takes a non-list as none.
/// Only counts and sizes are logged, never the text.
fn client_assumptions(
    v: Option<&serde_json::Value>,
    on: &'static str,
) -> Option<serde_json::Value> {
    let v = v?;
    let size = |v: &serde_json::Value| serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
    let cap = L::MAX_CLIENT_ASSUMPTIONS_BYTES;
    let sent_bytes = size(v);
    if sent_bytes <= cap {
        return Some(v.clone());
    }
    let Some(items) = v.as_array() else {
        tracing::warn!(
            on,
            sent_bytes,
            cap,
            "client assumptions over the size cap, not a list: dropped"
        );
        return None;
    };
    let keeps =
        |i: &serde_json::Value| i.get("keeps_existing") == Some(&serde_json::Value::Bool(true));
    let sizes: Vec<usize> = items.iter().map(size).collect();
    // The closing note's size: its fixed part and the count's digits. A
    // count of one has its own wording.
    let note_one = size(&left_out_note(1));
    let note_many = size(&left_out_note(10)).saturating_sub(2);
    let note_size = |n: usize| match n {
        0 => 0,
        1 => note_one,
        n => note_many + n.checked_ilog10().map_or(1, |d| d as usize + 1),
    };
    // `[a,b,c]`: the brackets, each item and a comma between two, with the
    // closing note when anything was left out.
    let fits = |body: usize, kept: usize, left_out: usize| {
        let n = kept + usize::from(left_out > 0);
        body.saturating_add(2 + note_size(left_out) + n.saturating_sub(1)) <= cap
    };
    // An item that cannot fit even alone with the closing note (at its
    // largest count) goes first: kept, it would take every later item
    // with it.
    let alone = |s: usize| fits(s, 1, items.len());
    let order = (0..items.len())
        .filter(|&i| !alone(sizes[i]))
        .chain(
            (0..items.len())
                .rev()
                .filter(|&i| alone(sizes[i]) && keeps(&items[i])),
        )
        .chain(
            (0..items.len())
                .rev()
                .filter(|&i| alone(sizes[i]) && !keeps(&items[i])),
        );
    let too_large_items = sizes.iter().filter(|&&s| !alone(s)).count();
    let mut kept = vec![true; items.len()];
    let mut body = sizes.iter().fold(0usize, |a, b| a.saturating_add(*b));
    let mut left_out = 0;
    for i in order {
        if left_out >= too_large_items && fits(body, items.len() - left_out, left_out) {
            break;
        }
        kept[i] = false;
        body = body.saturating_sub(sizes[i]);
        left_out += 1;
    }
    let mut out: Vec<serde_json::Value> = items
        .iter()
        .zip(&kept)
        .filter(|(_, k)| **k)
        .map(|(i, _)| i.clone())
        .collect();
    out.push(left_out_note(left_out));
    let out = serde_json::Value::Array(out);
    tracing::warn!(
        on,
        sent_items = items.len(),
        kept_items = items.len() - left_out,
        too_large_items,
        sent_bytes,
        kept_bytes = size(&out),
        cap,
        "client assumptions over the size cap"
    );
    Some(out)
}

/// The item that ends a client's list trimmed to the size cap: how many
/// were left out, as a choice that may change behaviour, so the person is
/// asked. Its fixed `about` lets the cell's merge keep one such note, not
/// pile them up.
fn left_out_note(n: usize) -> serde_json::Value {
    let description = if n == 1 {
        "1 more assumption was left out because the list was too long.".to_owned()
    } else {
        format!("{n} more assumptions were left out because the list was too long.")
    };
    serde_json::json!({
        "about": "assumptions left out",
        "description": description,
        "keeps_existing": false,
    })
}

/// The capabilities a next-step or respond of `claims`' run passes to the
/// cell (Tamma engine 22): those this gateway knows of what the request
/// itself declares, an empty list when it declares none, and never the
/// run's sealed set. So a client that stops declaring `refusal_dispute` or
/// `refusal_flows` ends the open dispute or its flow, and the request is
/// answered with the step the run then goes on at.
///
/// `None` (the cell keeps what it has) where the cell would move another
/// run than this one, to a step no token could reach:
///
/// * a request to a flow a refusal started, or to one below it: the cell
///   would cancel that flow and move the coding run above. Only
///   `desktop-coding` has refusals, so any other child run passes nothing.
///   The coding run's own next request ends it.
/// * any request of a run that waits for children: it would move a child
///   that is about a dispute, also from a next-step that reports only some
///   of them (the cell reads the capabilities first). That child's own next
///   request ends it. A coding run that waits for its refusal's flow moves
///   itself, so it passes them.
fn capabilities_for_cell(claims: &RunClaims, declared: &[String]) -> Option<Vec<String>> {
    let coding = claims.workflow_id == DESKTOP_CODING_WORKFLOW_ID;
    if claims.parent_run_id.is_some() && !coding {
        return None;
    }
    let at_flow = coding
        && claims
            .cell
            .as_ref()
            .is_some_and(|c| c.stage_id == STAGE_REFUSAL_FLOW);
    if !claims.pending_children.is_empty() && !at_flow {
        return None;
    }
    tamma_brain_protocol::known_capabilities(Some(declared))
}

/// What a request for a run says of `approval_changes` (Tamma engine 26):
/// always, a child's and a waiting parent's too, since it ends nothing. The
/// cell refuses a run that has it before it takes anything.
fn says_approval_changes(declared: &[String]) -> Option<bool> {
    Some(client_declares(Some(declared), CAPABILITY_APPROVAL_CHANGES))
}

/// Whether the cell may have moved `claims`' run on by itself because the
/// request, with the capabilities `sent`, no longer declares what an open
/// dispute needs ([`capabilities_for_cell`]).
fn may_end_a_dispute(claims: &RunClaims, sent: Option<&[String]>) -> bool {
    claims.workflow_id == DESKTOP_CODING_WORKFLOW_ID
        && sent.is_some()
        && [CAPABILITY_REFUSAL_DISPUTE, CAPABILITY_REFUSAL_FLOWS]
            .iter()
            .any(|c| !client_declares(sent, c))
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
                && !o.label.chars().any(char::is_control)
                && o.action_key.as_deref().map_or(true, is_valid_id)
        })
        && w.purpose.as_deref().map_or(true, is_valid_id)
        && w.action_key.as_deref().map_or(true, is_valid_id)
        && w.assumption_reason.as_deref().map_or(true, is_valid_id)
        && w.reason_code.as_deref().map_or(true, is_valid_id)
        // Tamma engine 20: on the wait, never in a question object.
        && assumptions_bounded(w.assumptions.as_deref())
        && w.questions.as_ref().map_or(true, |qs| {
            qs.len() <= L::MAX_WAIT_QUESTIONS && qs.iter().all(WaitQuestion::is_bounded)
        })
        && w.binds.as_ref().map_or(true, |b| {
            receipt_result_ok(&b.name) && is_sha256_hex(&b.sha256)
        })
        // Tamma #803, within the cell's own bounds.
        && w.question_fill
            .as_ref()
            .map_or(true, |q| fill_ok(q, tamma_brain_protocol::MAX_QUESTION_FILL_CHARS))
        && w.questions_from
            .as_ref()
            .map_or(true, |q| is_valid_id(&q.stage) && receipt_result_ok(&q.field))
        && w.reads_stages.as_ref().map_or(true, |rs| {
            (1..=tamma_brain_core::catalog::floors::MAX_READS_STAGES).contains(&rs.len())
                && rs
                    .iter()
                    .enumerate()
                    .all(|(i, r)| is_valid_id(r) && !rs[..i].contains(r))
        })
        // Engine 22: a measured failure in the cell's shape.
        && w.measured_failure
            .as_ref()
            .map_or(true, tamma_brain_protocol::MeasuredFailure::is_valid)
}

/// Option labels are the flow's fixed text: checked by [`valid_wait`] (one
/// line, bounded) and passed on unchanged, never rewritten. An option's
/// `orchestrator` flag (engine 15) goes on with it: whether an
/// `answered_by: auto` answer may pick it is the cell's to decide. So does
/// `approves` (Tamma #892): whether picking it is an approval.
fn wait_options(options: Vec<WaitOption>) -> Vec<WaitOption> {
    options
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
    next_workflow_id: Option<String>,
    next_flow: Option<tamma_brain_protocol::NextFlow>,
    fix: Option<DocumentSummary>,
    regression_test: Option<DocumentSummary>,
    coding: Option<serde_json::Map<String, serde_json::Value>>,
    assumptions: Option<Vec<Assumption>>,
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
    // Tamma #805: a flow id and the `x.y.z` the run pinned, as the cell
    // makes them.
    let next_flow_ok = b
        .next_flow
        .as_ref()
        .map_or(true, tamma_brain_protocol::next_flow_ok);
    if !id_ok(&b.stage_id)
        || !id_ok(&b.next_workflow_id)
        || !coding_ok
        || !next_flow_ok
        || !assumptions_bounded(b.assumptions.as_deref())
    {
        return Err(upstream("cell returned an invalid complete body"));
    }
    Ok(CompleteParts {
        assumptions: trim_assumption_extras(b.assumptions),
        stage_id: b.stage_id,
        document: complete_doc(b.document)?,
        assumed: b.assumed,
        next_workflow_id: b.next_workflow_id,
        next_flow: b.next_flow,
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

/// A cell's `/workflows/active` answer with each run left as JSON, so that
/// each run that does not decode is counted. The envelope is as strict as
/// [`tamma_brain_protocol::internal::InternalActiveRunsResponse`]: not an object, or `runs` missing
/// or not an array, refuses the whole answer.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ActiveRunsWire {
    #[serde(default)]
    #[allow(dead_code)]
    protocol_version: String,
    runs: Vec<serde_json::Value>,
    #[serde(default)]
    more: Option<bool>,
}

/// Most drop lines logged for one cell answer; past them one summary line
/// gives the count, so a faulty cell cannot flood the log.
const MAX_ACTIVE_DROP_LOGS: u64 = 4;

/// The entries of one cell's `/workflows/active` answer left out: a run or
/// a child that did not decode (`reason = "decode"`) or broke the bounds
/// (`reason = "bounds"`). Each is counted in the gateway's metric as it is
/// dropped, and logged with the cell, the entry (`run` or `child`), the
/// reason, its `kind` (a fixed label) and the run id when it is a UUID:
/// never a value of the body.
struct ActiveDrops<'a> {
    cell: &'a CellInfo,
    metrics: &'a crate::metrics::Metrics,
    dropped: u64,
    /// An open run or child is missing, and not only for the list's size.
    incomplete: bool,
    /// The cell has more runs than a list holds.
    cut: bool,
}

impl<'a> ActiveDrops<'a> {
    fn new(cell: &'a CellInfo, metrics: &'a crate::metrics::Metrics) -> Self {
        Self {
            cell,
            metrics,
            dropped: 0,
            incomplete: false,
            cut: false,
        }
    }

    fn drop_entry(
        &mut self,
        entry: &'static str,
        reason: &'static str,
        kind: &'static str,
        run_id: Option<Uuid>,
    ) {
        self.metrics.active_runs_dropped(1);
        self.dropped += 1;
        self.incomplete = true;
        if self.dropped <= MAX_ACTIVE_DROP_LOGS {
            tracing::warn!(
                cell_id = %self.cell.cell_id,
                endpoint = PATH_ACTIVE,
                entry,
                reason,
                kind,
                run_id = run_id.map(|id| id.to_string()),
                "elsa cell active run dropped"
            );
        }
    }

    /// The summary line, when more were dropped than were logged.
    fn finish(self) {
        if self.dropped > MAX_ACTIVE_DROP_LOGS {
            tracing::warn!(
                cell_id = %self.cell.cell_id,
                endpoint = PATH_ACTIVE,
                dropped = self.dropped,
                unlogged = self.dropped - MAX_ACTIVE_DROP_LOGS,
                "elsa cell active runs dropped"
            );
        }
    }
}

/// The runs of a cell's `/workflows/active` answer (the first
/// [`L::MAX_ACTIVE_RUNS`]), each decoded on its own. A run that does not
/// decode (a decision `kind`, a child state or a strict type's key this
/// gateway does not know) is dropped ([`ActiveDrops`]); so is a child
/// entry, alone: its run is kept without it.
fn decode_active_runs(
    cell: &CellInfo,
    status: u16,
    buf: &[u8],
    drops: &mut ActiveDrops<'_>,
) -> CoreResult<Vec<InternalActiveRun>> {
    // Serde reads a struct from a JSON list too (`[]` as an empty answer):
    // only an object is an answer here.
    if buf.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        tracing::warn!(
            cell_id = %cell.cell_id,
            endpoint = PATH_ACTIVE,
            status,
            body_bytes = buf.len(),
            decode_kind = "not_an_object",
            "elsa cell response did not decode"
        );
        return Err(upstream("cell response did not match contract"));
    }
    let wire: ActiveRunsWire = decode_body(cell, PATH_ACTIVE, status, buf)?;
    // A cell from before `more` leaves runs out and does not say so. One
    // with a full list has cut it; else it left out a run it could not show.
    let more = wire.more.unwrap_or(true);
    drops.cut |=
        wire.runs.len() > L::MAX_ACTIVE_RUNS || (more && wire.runs.len() == L::MAX_ACTIVE_RUNS);
    drops.incomplete |= more && wire.runs.len() < L::MAX_ACTIVE_RUNS;
    Ok(wire
        .runs
        .into_iter()
        .take(L::MAX_ACTIVE_RUNS)
        .filter_map(|v| decode_active_run(v, "run", drops))
        .collect())
}

/// One entry of an active list ([`decode_active_runs`]); `entry` is `run` or
/// `child`, for the log.
fn decode_active_run(
    mut v: serde_json::Value,
    entry: &'static str,
    drops: &mut ActiveDrops<'_>,
) -> Option<InternalActiveRun> {
    use serde_json::Value;
    let run_id = v
        .get("run_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    // Children decode one by one below; any other `children` (`null`, or
    // not a list) is left to the run's own decode.
    let children = match v.as_object_mut() {
        Some(m) if m.get("children").is_some_and(Value::is_array) => match m.remove("children") {
            Some(Value::Array(cs)) => Some(cs),
            _ => None,
        },
        _ => None,
    };
    let mut run = match serde_json::from_value::<InternalActiveRun>(v) {
        Ok(run) => run,
        Err(e) => {
            drops.drop_entry(entry, "decode", decode_kind(&e), run_id);
            return None;
        }
    };
    if let Some(cs) = children {
        run.children = Some(
            cs.into_iter()
                .filter_map(|c| decode_active_run(c, "child", drops))
                .collect(),
        );
    }
    Some(run)
}

/// What the client declares that a run's open wait may need.
#[derive(Clone, Copy)]
struct ClientCan {
    /// `refusal_dispute`.
    disputes: bool,
    /// `approval_changes`.
    approval_changes: bool,
}

/// One cell-reported run as a client sees it: no instance ids, no
/// bookmarks. `None` drops a run that breaks the bounds, counted and logged
/// in `drops` (`reason = "bounds"`); a child that breaks them is dropped
/// alone.
fn public_active_run(
    r: InternalActiveRun,
    engine: &Engine,
    can: ClientCan,
    drops: &mut ActiveDrops<'_>,
) -> Option<ActiveRun> {
    // A client's run id is a UUID; only then can its children be named.
    let me = Uuid::parse_str(&r.run_id).ok();
    public_run(r, me, engine, 0, can, drops)
}

/// [`public_active_run`] of a run whose client run id is `me`, `depth`
/// levels below the root; `can`: what the client declares. Its children and `child_states` are named by the
/// run ids the client got for them ([`Engine::child_run_id`]), which a
/// run-token key rotation never changes.
///
/// A child that an older gateway gave a random id (before child ids were
/// derived; no Full flow ran children then) cannot be told apart here: the
/// cell's state says nothing of it. Such a child is shown under its derived
/// id, which the client never got; the client keeps the id it holds and
/// ignores a child id it does not know.
fn public_run(
    r: InternalActiveRun,
    me: Option<Uuid>,
    engine: &Engine,
    depth: u8,
    can: ClientCan,
    drops: &mut ActiveDrops<'_>,
) -> Option<ActiveRun> {
    let entry = if depth == 0 { "run" } else { "child" };
    let run_id = Uuid::parse_str(&r.run_id).ok();
    let mut out_of_bounds = |kind| {
        drops.drop_entry(entry, "bounds", kind, run_id);
        None
    };
    let Ok(waiting_for) = serde_json::from_value::<WaitingFor>(r.waiting_for.as_str().into())
    else {
        return out_of_bounds("waiting_for");
    };
    // A start gives every run a UUID, and only in this spelling is it the
    // id that the client holds.
    if run_id.map(|id| id.to_string()).as_deref() != Some(r.run_id.as_str())
        || !is_valid_id(&r.workflow_id)
        || !opaque_ok(&r.workflow_version, MAX_VERSION_CHARS)
        || !is_valid_id(&r.stage_id)
    {
        return out_of_bounds("ids");
    }
    let mut disputed = false;
    let wait = match r.decision {
        Some(InternalCellDecision::AwaitHuman(w)) if waiting_for == WaitingFor::Human => {
            if !valid_wait(&w) {
                return out_of_bounds("wait");
            }
            disputed = is_refusal_disputed(&r.workflow_id, w.reason_code.as_deref());
            let assumed = w.assumed.filter(|a| *a);
            let assumption_reason = assumed.and(w.assumption_reason);
            Some(ActiveWait {
                assumptions: trim_assumption_extras(w.assumptions),
                wait_id: w.wait_id,
                stage_id: w.stage_id,
                kind: w.kind,
                purpose: w.purpose,
                reason_code: w.reason_code,
                question: sanitize_text(&w.question, L::MAX_QUESTION_CHARS),
                options: wait_options(w.options),
                questions: wait_questions(w.questions),
                action_key: w.action_key,
                assumed,
                assumption_reason,
                // As next-step sends it: `0` is no deadline.
                expires_at_ms: Some(wait_expiry(w.expires_at_ms)),
                binds: w.binds,
                question_fill: w.question_fill,
                questions_from: w.questions_from,
                reads_stages: w.reads_stages,
                answer_stays_local: w.answer_stays_local,
                measured_failure: w.measured_failure.filter(|_| can.disputes),
            })
        }
        _ => None,
    }
    // Engine 22: held back, as on a next-step. The run stays listed: a
    // resume without the capability moves it on.
    .filter(|_| can.disputes || !disputed)
    // Engine 26: the same for a client that cannot change something first.
    .filter(|w| {
        can.approval_changes
            || !tamma_brain_protocol::offers_changes(
                w.kind,
                w.options.iter().map(|o| o.id.as_str()),
            )
    });
    if r.child_states
        .as_deref()
        .is_some_and(|s| !child_states_ok(s))
    {
        return out_of_bounds("child_states");
    }
    // Cells report child entries under the root's run id: each is renamed
    // to the id the client holds for it, from its own instance.
    let (children, child_states) = match me {
        Some(me) => {
            let mut children = Vec::new();
            for (i, mut c) in r.children.into_iter().flatten().enumerate() {
                let kind = if i >= MAX_PENDING_CHILDREN {
                    "children_cap"
                } else if depth >= L::MAX_WORKFLOW_DEPTH {
                    "depth"
                } else if !opaque_ok(&c.elsa_instance_id, MAX_INSTANCE_ID_CHARS) {
                    "instance_id"
                } else {
                    let id = engine.child_run_id(&me, &c.elsa_instance_id);
                    c.run_id = id.to_string();
                    children.extend(public_run(c, Some(id), engine, depth + 1, can, drops));
                    continue;
                };
                drops.drop_entry("child", "bounds", kind, None);
            }
            let states = r
                .child_states
                .and_then(|s| public_child_states(s, |inst| Some(engine.child_run_id(&me, inst))));
            (children, states)
        }
        None => (Vec::new(), None),
    };
    let unreadable = r.decision_unreadable == Some(true);
    Some(ActiveRun {
        run_id: r.run_id,
        workflow_id: r.workflow_id,
        workflow_version: r.workflow_version,
        stage_id: r.stage_id,
        stage_label: sanitize_line(&r.stage_label, L::MAX_ID_CHARS),
        waiting_for,
        step_waits_since_ms: r.step_waits_since_ms,
        wait,
        decision_unreadable: unreadable.then_some(true),
        decision_unreadable_reason: r.decision_unreadable_reason.filter(|_| unreadable),
        children,
        child_states,
        round: r.round,
        run_context: bounded_context(r.run_context),
        started_at_ms: r.started_at_ms,
        updated_at_ms: r.updated_at_ms,
    })
}

/// A cell-reported open run as a client sees it. `None` for one that breaks
/// the bounds. A run whose step cannot be read has no stage, and is listed.
fn public_open_run(r: InternalOpenRun) -> Option<OpenRun> {
    let waiting_for = serde_json::from_value(r.waiting_for.as_str().into()).ok()?;
    if Uuid::parse_str(&r.run_id).is_err()
        || !is_valid_id(&r.workflow_id)
        || !opaque_ok(&r.workflow_version, MAX_VERSION_CHARS)
        || !(r.stage_id.is_empty() || is_valid_id(&r.stage_id))
    {
        return None;
    }
    Some(OpenRun {
        run_id: r.run_id,
        workflow_id: r.workflow_id,
        workflow_version: r.workflow_version,
        flow_id: r.flow_id.filter(|id| is_valid_id(id)),
        stage_id: r.stage_id,
        stage_label: sanitize_line(&r.stage_label, L::MAX_ID_CHARS),
        waiting_for,
        waits_for_person: r.waits_for_person,
        // One this gateway does not know is left out, never the run.
        wait_kind: r
            .wait_kind
            .and_then(|k| serde_json::from_value(k.into()).ok()),
        reason_code: r.reason_code.filter(|c| is_valid_id(c)),
        action_key: r.action_key.filter(|k| is_valid_id(k)),
        wait_id: r.wait_id.filter(|w| is_valid_id(w)),
        waiting_since_ms: r.waiting_since_ms,
        started_at_ms: r.started_at_ms,
        run_context: bounded_context(r.run_context),
    })
}

/// The kind of an ending, and its code when it has one.
fn how_it_ended(d: &InternalCellDecision) -> (Option<RunEnding>, Option<String>) {
    match d {
        InternalCellDecision::Complete(_) => (Some(RunEnding::Complete), None),
        InternalCellDecision::NotDelivered(_) => (Some(RunEnding::NotDelivered), None),
        InternalCellDecision::Escalate(e) => {
            let code = Some(e.reason_code.clone()).filter(|c| is_valid_id(c));
            (Some(RunEnding::Escalate), code)
        }
        InternalCellDecision::Halt(h) => {
            let code = serde_json::to_value(h.code).ok();
            let code = code.and_then(|c| c.as_str().map(str::to_string));
            (Some(RunEnding::Halt), code)
        }
        _ => (None, None),
    }
}

fn already_ended(
    run_id: Uuid,
    (ended, ended_code): (Option<RunEnding>, Option<String>),
) -> ContinueRunResponse {
    ContinueRunResponse {
        protocol_version: PROTOCOL_VERSION_V2.into(),
        run_id: run_id.to_string(),
        outcome: ContinueRunOutcome::AlreadyEnded,
        next: None,
        ended,
        ended_code,
    }
}

/// The action keys a cell lists that a client can take.
fn action_keys(keys: &[String]) -> Vec<String> {
    let known = keys.iter().filter(|k| is_valid_id(k));
    known.take(MAX_CALL_LIST).cloned().collect()
}

fn caller(ctx: &AuthContext) -> InternalCaller {
    InternalCaller {
        tenant_id: ctx.tenant_id.clone(),
        seat_id: ctx.seat_id.clone(),
        seat_tier: ctx.seat_tier,
        pool: ctx.pool,
    }
}

/// Longest wait a cell may set on a step or call (24 h).
const MAX_STEP_WAIT_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_CALL_LIST: usize = 32;
const MAX_LINE_CHARS: usize = 256;
const MAX_HINT_CHARS: usize = 512;

/// One line of at most `max` chars, no control characters.
fn line_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}

/// Text of at most `max` chars; newlines and tabs allowed.
fn text_ok(s: &str, max: usize) -> bool {
    s.chars().count() <= max
        && !s
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// A template the client fills, checked as the cell checks it (Tamma #803
/// `ValidateTemplate`): at most `max` UTF-16 units before filling, and at
/// least one `{stage.field}` or `{input.field}` placeholder with no stray
/// brace left over. The stage part may hold dots; the field is a result
/// name. The cell has no control-character rule, so neither does this.
fn fill_ok(t: &tamma_brain_protocol::FillTemplate, max: usize) -> bool {
    t.fill.encode_utf16().count() <= max && placeholders_ok(&t.fill)
}

/// The cell's placeholder read (`\{([^{}]*)\}`, then no brace may remain):
/// true when there is at least one placeholder and every one is valid.
fn placeholders_ok(s: &str) -> bool {
    let mut found = 0usize;
    let mut rest = s;
    loop {
        let Some(open) = rest.find(['{', '}']) else {
            return found > 0;
        };
        if rest.as_bytes()[open] == b'}' {
            return false;
        }
        let after = &rest[open + 1..];
        let Some(close) = after.find(['{', '}']) else {
            return false;
        };
        if after.as_bytes()[close] == b'{' {
            return false;
        }
        let inner = &after[..close];
        let ok = inner.rfind('.').is_some_and(|dot| {
            dot > 0 && tamma_brain_protocol::receipt_result_ok(&inner[dot + 1..])
        });
        if !ok {
            return false;
        }
        found += 1;
        rest = &after[close + 1..];
    }
}

/// Longest literal param text, in UTF-16 units as the cell counts it
/// (`string.Length` against the catalog's `max_chars`; `file_issue`'s
/// `body` takes 4000).
const MAX_PARAM_TEXT_CHARS: usize = 4_000;

/// A literal param text: 1 to [`MAX_PARAM_TEXT_CHARS`] UTF-16 units; line
/// breaks and tabs allowed, no other control character.
/// Stricter than the cell, which lets BEL, DEL or U+0085 through: on
/// purpose, as this text goes to a tracker.
fn param_text_ok(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() <= MAX_PARAM_TEXT_CHARS
        && !s
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// Most params one call names. The activity catalog's keys take three at
/// most (`file_issue`: title, body, labels); this is only a floor against a
/// cell that sends a heap of them.
const MAX_CALL_PARAMS: usize = 8;

/// A call's `params` as the cell's checker makes them (`ValidateParam`):
/// each name an id; each value a bool, a literal text ([`param_text_ok`]),
/// a fill, a list of 1 to [`tamma_brain_protocol::MAX_CALL_LIST_VALUES`]
/// texts or fills, or (Tamma engine 14) a `from` ([`data_from_ok`]), never
/// inside a list.
/// Which names and values a key takes is the activity catalog's: data the
/// cell checks, never coded here.
fn params_ok(params: &BTreeMap<String, serde_json::Value>) -> bool {
    use serde_json::Value;
    let fill = |v: &Value| {
        v.as_object().is_some_and(|o| {
            o.len() == 1
                && o.get("fill").and_then(Value::as_str).is_some_and(|f| {
                    fill_ok(
                        &tamma_brain_protocol::FillTemplate { fill: f.into() },
                        tamma_brain_protocol::MAX_FILL_CHARS,
                    )
                })
        })
    };
    let one = |v: &Value| v.as_str().is_some_and(param_text_ok) || fill(v);
    let from = |v: &Value| {
        v.as_object().is_some_and(|o| {
            o.len() == 1
                && o.get("from")
                    .and_then(Value::as_str)
                    .is_some_and(data_from_ok)
        })
    };
    params.len() <= MAX_CALL_PARAMS
        && params.iter().all(|(name, v)| {
            receipt_result_ok(name)
                && match v {
                    Value::Bool(_) => true,
                    // Engine 18: a whole number (`forge.pr.checks.wait`'s
                    // `deadline_minutes`, a `pr` by number). The cell checks
                    // each key's own range; never a fraction or below 0,
                    // and never past `i64::MAX`, as the cell reads Int64.
                    Value::Number(n) => n.as_u64().is_some_and(|n| n <= i64::MAX as u64),
                    Value::Array(list) => {
                        (1..=tamma_brain_protocol::MAX_CALL_LIST_VALUES).contains(&list.len())
                            && list.iter().all(one)
                    }
                    other => one(other) || from(other),
                }
        })
}

/// A `{"from": "<stage_id>.<field>"}` path (Tamma engine 14): the list at
/// `field` of an earlier stage's reply, which only the client has. Split at
/// the last dot, as the cell's `CatalogPlaceholders.Split` and
/// [`placeholders_ok`] do: the stage is a stage id ([`is_valid_id`], which
/// may hold dots, as a `reads_stages` entry may), the field a result name
/// ([`receipt_result_ok`], which never does). Neither side may be empty.
/// The cell checks that the stage is one the step reads; the gateway only
/// bounds the path and never logs it.
fn data_from_ok(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(stage, field)| is_valid_id(stage) && receipt_result_ok(field))
}

fn wait_ok(ms: Option<u64>) -> bool {
    ms.map_or(true, |n| (1..=MAX_STEP_WAIT_MS).contains(&n))
}

fn list_ok(items: &[String], max_items: usize, max_chars: usize) -> bool {
    items.len() <= max_items && items.iter().all(|i| line_ok(i, max_chars))
}

/// Bounds on every exact call a cell sends. Calls pass to the client
/// unchanged, so anything out of bounds refuses the step.
fn call_in_bounds(c: &ExactCall) -> bool {
    match c {
        ExactCall::ProviderTurn {
            max_turns,
            timeout_ms,
            skill,
            ..
        } => {
            // Same range as Lite packs: omitted means no limit, explicit is 1..=500.
            max_turns.map_or(true, |n| (1..=L::MAX_PROVIDER_TURNS).contains(&n))
                && wait_ok(*timeout_ms)
                && skill
                    .as_deref()
                    .map_or(true, |s| line_ok(s, L::MAX_ID_CHARS))
        }
        ExactCall::VerifyGate { checks, .. } => checks.as_ref().map_or(true, |cs| {
            cs.len() <= MAX_CALL_LIST
                && cs
                    .iter()
                    .all(|c| line_ok(&c.check_id, L::MAX_ID_CHARS) && wait_ok(c.timeout_ms))
        }),
        ExactCall::GitAction {
            base_ref, params, ..
        } => {
            base_ref
                .as_deref()
                .map_or(true, |r| line_ok(r, MAX_LINE_CHARS))
                // Engine 21: as a tracker_action's. The fields of their own
                // are never a param too.
                && params.as_ref().map_or(true, |p| {
                    params_ok(p) && !p.contains_key("base_ref") && !p.contains_key("allow_detached")
                })
        }
        ExactCall::McpTool { .. } => true,
        ExactCall::FileIssue {
            kind,
            title,
            body,
            labels,
            doc_location_hint,
            code_comment,
            when,
            finding_ids,
        } => {
            line_ok(kind, L::MAX_ID_CHARS)
                && line_ok(title, MAX_LINE_CHARS)
                && text_ok(body, MAX_BRIEF_CHARS)
                && list_ok(labels, L::MAX_LABELS, L::MAX_LABEL_CHARS)
                && text_ok(doc_location_hint, MAX_HINT_CHARS)
                && !doc_location_hint.contains(['\n', '\r'])
                && text_ok(&code_comment.prefix, L::MAX_ID_CHARS)
                && !code_comment.prefix.contains(['\n', '\r'])
                && list_ok(&code_comment.sites, MAX_CALL_LIST, MAX_HINT_CHARS)
                && line_ok(when, L::MAX_ID_CHARS)
                && list_ok(finding_ids, MAX_FINDINGS, L::MAX_ID_CHARS)
        }
        ExactCall::ProjectProbe { probes } => probes.len() <= MAX_CALL_LIST,
        ExactCall::HygieneAction { .. } => true,
        ExactCall::DoneFacts { checks } => list_ok(checks, MAX_CALL_LIST, L::MAX_ID_CHARS),
        ExactCall::TrackerAction { action, params } | ExactCall::ForgeAction { action, params } => {
            line_ok(action, L::MAX_ID_CHARS) && params.as_ref().map_or(true, params_ok)
        }
        // Engine 22: the ids and the evidence hash in the cell's shapes.
        ExactCall::VerifyRefusal {
            refusal_id,
            dispute_id,
            evidence_sha256,
        } => {
            tamma_brain_protocol::refusal_id_ok(refusal_id)
                && tamma_brain_protocol::dispute_id_ok(dispute_id)
                && tamma_brain_protocol::sha256_ok(evidence_sha256)
        }
    }
}

/// Most names a step's `accepts_action_outcomes` holds.
const MAX_ACCEPTED_OUTCOMES: usize = 16;

fn extras_in_bounds(x: &tamma_brain_protocol::StepExtras) -> bool {
    wait_ok(x.timeout_ms)
        && wait_ok(x.poll_interval_ms)
        && x.narration.as_ref().map_or(true, |n| {
            line_ok(&n.label, MAX_LINE_CHARS)
                && text_ok(&n.message, MAX_MESSAGE_CHARS)
                && n.why
                    .as_deref()
                    .map_or(true, |w| text_ok(w, MAX_MESSAGE_CHARS))
        })
        && x.retry_policy.as_ref().map_or(true, |r| {
            // max_retries and max_turn_resumes: any byte Elsa sends.
            r.backoff_base_ms <= MAX_STEP_WAIT_MS && r.backoff_max_ms <= MAX_STEP_WAIT_MS
        })
        && x.approval_policy.as_ref().map_or(true, |a| {
            a.action_id
                .as_deref()
                .map_or(true, |id| line_ok(id, L::MAX_ID_CHARS))
        })
        // The cell's own bounds (`CatalogFlowPolicy.ValidateForEach`): a
        // stage id of at most 64, and 1 to 32 targets.
        // A step's `for_each` stays sequential and stops at the first
        // failure: the other ways are only for a flow per target (#806).
        && x.for_each.as_ref().map_or(true, |e| {
            for_each_in_bounds(e, MAX_FOR_EACH_TARGETS)
                && e.mode == ForEachMode::Sequential
                && e.on_error == ForEachOnError::Stop
        })
        // Tamma #806: only ever `true`.
        && x.count_targets != Some(false)
        // Engine 17: only ever `true`; passed on unchanged, never dropped.
        && x.read_only != Some(false)
        // Engine 13: 1 to 8 parts, names and texts within bounds; outside
        // them the step is refused (502), as labels and reads_stages are.
        // Neither the names nor the texts are ever logged.
        && x.prompt.as_deref().map_or(true, StepPrompt::is_valid)
        && x.output.as_deref().map_or(true, output_in_bounds)
        && x.hash.as_deref().map_or(true, hash_in_bounds)
        && x.brief_fill
            .as_ref()
            .map_or(true, |b| fill_ok(b, tamma_brain_protocol::MAX_FILL_CHARS))
        // Engine 22: a refusal in the cell's shape; its code is never logged.
        && x.refusal.as_deref().map_or(true, tamma_brain_protocol::StepRefusal::is_valid)
        // Engine 26: two ids; a new reason passes.
        && x.rework.as_deref().map_or(true, |r| is_valid_id(&r.reason) && is_valid_id(&r.wait_id))
        // Tamma #893: a short list of ids. Which names there are is the
        // cell's and the client's to know, so an unknown one passes.
        && x.accepts_action_outcomes.len() <= MAX_ACCEPTED_OUTCOMES
        && x.accepts_action_outcomes.iter().all(|n| is_valid_id(n))
}

/// A `for_each` as the cell's checker takes it
/// (`CatalogFlowPolicy.ValidateForEach`): a stage id of at most 64, and 1 to
/// `max` targets (32 on a step, 8 with `sub_flow`).
fn for_each_in_bounds(e: &tamma_brain_protocol::ForEach, max: usize) -> bool {
    e.from_stage.len() <= MAX_SUB_FLOW_READ_ID
        && is_valid_id(&e.from_stage)
        && (1..=max as u32).contains(&e.max)
}

/// A step's `hash` as the cell makes it (`ValidateHashes`, `StepHashOf`):
/// exactly one of `lock` and `match`, naming an id; with `match` always the
/// locked value, as a SHA-256 in lower-case hex, and with `lock` none.
fn hash_in_bounds(h: &tamma_brain_protocol::StepHash) -> bool {
    match (h.lock.as_deref(), h.matches.as_deref()) {
        (Some(name), None) => receipt_result_ok(name) && h.sha256.is_none(),
        // The cell always sends the locked value with `match` (`StepHashOf`;
        // `MatchProblem` refuses a stage with nothing locked).
        (None, Some(name)) => {
            receipt_result_ok(name) && h.sha256.as_deref().is_some_and(is_sha256_hex)
        }
        _ => false,
    }
}

/// Most values one `enum` of a step's report lists (the cell's
/// `MaxResults`).
const MAX_REPORT_ENUM_VALUES: usize = 16;
/// Most items and characters a `local` field may cap (the cell's
/// `MaxLocalItems`, `MaxLocalChars`).
const MAX_LOCAL_ITEMS: u64 = 100;
const MAX_LOCAL_CHARS: u64 = 10_000;
/// A rule's result that fails the attempt.
const RULE_FAILED: &str = "failed";

/// A step's `output` as the cell's checker takes it (`ValidateOutputs`,
/// Tamma #800): a cell answer it would never make is the cell's fault
/// (`502`), never passed to the client. What needs the stage itself (its
/// `result` list, gates) stays the cell's to judge.
fn output_in_bounds(o: &tamma_brain_protocol::StepOutput) -> bool {
    use tamma_brain_protocol::ReportField;
    if o.report.is_none() && o.local.is_none() {
        return false;
    }
    let empty = Default::default();
    let report = o.report.as_ref().unwrap_or(&empty);
    let one_type = |f: &ReportField| {
        [
            f.values.is_some(),
            f.count == Some(true),
            f.bool == Some(true),
            f.sha256 == Some(true),
        ]
        .into_iter()
        .filter(|t| *t)
        .count()
            == 1
    };
    let enum_ok = |vs: &Vec<String>| {
        (1..=MAX_REPORT_ENUM_VALUES).contains(&vs.len())
            && vs.iter().all(|v| receipt_result_ok(v))
            && vs.iter().collect::<std::collections::BTreeSet<_>>().len() == vs.len()
    };
    let report_ok = o.report.as_ref().map_or(true, |r| {
        (1..=tamma_brain_protocol::MAX_REPORT_FIELDS).contains(&r.len())
            && r.iter().all(|(k, f)| {
                receipt_result_ok(k) && one_type(f) && f.values.as_ref().map_or(true, enum_ok)
            })
    });
    let result_from_ok = o.result_from.as_deref().map_or(true, |from| {
        report.get(from).is_some_and(|f| f.values.is_some())
    });
    // With `result_from`, its enum is the stage's result set (the cell
    // checks they are equal), so a rule's result is one of it or `failed`.
    // Without it the stage's set is not on the step: only the shape is
    // checked here.
    let results = o
        .result_from
        .as_deref()
        .and_then(|from| report.get(from))
        .and_then(|f| f.values.as_ref());
    let rules_ok = o.rules.as_ref().map_or(true, |rs| {
        (1..=tamma_brain_protocol::MAX_OUTPUT_RULES).contains(&rs.len())
            && rs.iter().all(|r| {
                (r.result == RULE_FAILED
                    || (receipt_result_ok(&r.result)
                        && results.map_or(true, |vs| vs.contains(&r.result))))
                    && condition_ok(&r.condition, report)
            })
    });
    let local_ok = o.local.as_ref().map_or(true, |l| {
        (1..=tamma_brain_protocol::MAX_OUTPUT_LOCAL_FIELDS).contains(&l.len())
            && l.iter()
                .all(|(k, v)| receipt_result_ok(k) && local_field_ok(k, v))
    });
    let repair_ok = o
        .repair_turns
        .map_or(true, |n| n <= tamma_brain_protocol::MAX_REPAIR_TURNS);
    report_ok && result_from_ok && rules_ok && local_ok && repair_ok
}

/// A count as the cell reads one (`CatalogReport.CountOf`).
fn report_count(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .filter(|n| *n <= u64::from(tamma_brain_protocol::MAX_REPORT_COUNT))
}

/// One rule's `if` (`IsCondition`): one operator with two operands, the
/// first naming a reported field of the operator's type: `eq`, `ne`, `gt`,
/// `lte` on a count, against a count or another count field; `is` on a bool,
/// against `true` or `false`; `in` on an enum, against some of its values.
fn condition_ok(
    condition: &BTreeMap<String, serde_json::Value>,
    report: &BTreeMap<String, tamma_brain_protocol::ReportField>,
) -> bool {
    let mut ops = condition.iter();
    let (Some((op, operands)), None) = (ops.next(), ops.next()) else {
        return false;
    };
    let Some([first, other]) = operands.as_array().map(Vec::as_slice) else {
        return false;
    };
    let field_of = |v: &serde_json::Value| v.as_str().and_then(|name| report.get(name));
    let Some(field) = field_of(first) else {
        return false;
    };
    match op.as_str() {
        "eq" | "ne" | "gt" | "lte" => {
            field.count == Some(true)
                && (report_count(other).is_some()
                    || field_of(other).is_some_and(|f| f.count == Some(true)))
        }
        "is" => field.bool == Some(true) && other.is_boolean(),
        "in" => field.values.as_ref().is_some_and(|values| {
            other.as_array().is_some_and(|picked| {
                !picked.is_empty()
                    && picked
                        .iter()
                        .all(|p| p.as_str().is_some_and(|p| values.iter().any(|v| v == p)))
            })
        }),
        _ => false,
    }
}

/// One field of `local` (`ValidateLocal`): `sections` and `documents` list
/// 1 to 16 ids; any other has `max_items` (1 to 100), `max_chars` (1 to
/// 10000) or both, and nothing else. No client supports `sections` and
/// `documents`. They pass here because the cell lets a flow have them: the
/// client refuses the step, and the cell is not at fault (`502`).
fn local_field_ok(name: &str, v: &serde_json::Value) -> bool {
    if matches!(name, "sections" | "documents") {
        return v.as_array().is_some_and(|ids| {
            (1..=tamma_brain_protocol::MAX_OUTPUT_LOCAL_FIELDS).contains(&ids.len())
                && ids
                    .iter()
                    .all(|id| id.as_str().is_some_and(receipt_result_ok))
        });
    }
    v.as_object().is_some_and(|caps| {
        !caps.is_empty()
            && caps.iter().all(|(cap, n)| {
                let most = match cap.as_str() {
                    "max_items" => MAX_LOCAL_ITEMS,
                    "max_chars" => MAX_LOCAL_CHARS,
                    _ => return false,
                };
                report_count(n).is_some_and(|n| (1..=most).contains(&n))
            })
    })
}

/// A review's `seats` and `pass` as the cell makes them (Tamma #805,
/// `CatalogFlowPolicy.ValidateSeats` and `StepFor`): both or neither; 1 to
/// [`tamma_brain_protocol::MAX_SEATS`] different canonical roles; only on a
/// review (`review_vote: true`). Which roles sit is the flow's data.
fn seats_in_bounds(step: &InternalStep) -> bool {
    match (&step.extras.seats, step.extras.pass) {
        (None, None) => true,
        (Some(seats), Some(_)) => {
            (1..=tamma_brain_protocol::MAX_SEATS).contains(&seats.len())
                && seats
                    .iter()
                    .enumerate()
                    .all(|(i, r)| !r.is_legacy() && !seats[..i].contains(r))
                && step.review_vote == Some(true)
        }
        _ => false,
    }
}

/// Tamma #803: the last 1 to 4 calls run after the model's turn, so a
/// provider turn comes before them, each is an action the cell lets run
/// after (`CatalogCalls`), and a fan-out step has none.
fn after_calls_ok(step: &InternalStep, n: u8) -> bool {
    let n = usize::from(n);
    let calls = &step.exact_calls;
    if !(1..=tamma_brain_protocol::MAX_AFTER_CALLS).contains(&n)
        || n >= calls.len()
        || step.extras.for_each.is_some()
    {
        return false;
    }
    let (before, after) = calls.split_at(calls.len() - n);
    before
        .iter()
        .any(|c| matches!(c, ExactCall::ProviderTurn { .. }))
        && after.iter().all(|c| {
            matches!(
                c,
                ExactCall::VerifyGate { .. }
                    | ExactCall::GitAction { .. }
                    | ExactCall::TrackerAction { .. }
                    | ExactCall::ForgeAction { .. }
                    | ExactCall::HygieneAction { .. }
                    | ExactCall::ProjectProbe { .. }
            )
        })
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
        && step.exact_calls.iter().all(call_in_bounds)
        && extras_in_bounds(&step.extras)
        && step_part_is_brief(step)
        && step
            .extras
            .after_calls
            .map_or(true, |n| after_calls_ok(step, n))
        && seats_in_bounds(step)
        && step.max_retries <= MAX_STEP_RETRIES
        && step.output_schema.as_deref().map_or(true, is_valid_id)
        && step.labels.as_ref().map_or(true, |ls| {
            ls.len() <= L::MAX_LABELS
                && ls.iter().all(|l| {
                    l.chars().count() <= L::MAX_LABEL_CHARS
                        && is_valid_id(l)
                        && (step.stage_id != "labels.write" || is_allowed_tamma_label(l))
                })
        })
        && step.reads_stages.as_ref().map_or(true, |rs| {
            rs.len() <= tamma_brain_core::catalog::floors::MAX_READS_STAGES
                && rs
                    .iter()
                    .enumerate()
                    .all(|(i, r)| is_valid_id(r) && *r != step.stage_id && !rs[..i].contains(r))
        });
    if ok {
        Ok(())
    } else {
        Err(upstream("cell returned an out-of-bounds step"))
    }
}

/// Engine 13: the cell sends the stage's brief as the prompt's `step` part,
/// exactly; the gateway then puts the watermarked brief in both
/// ([`tamma_brain_core::engine::with_step_part`]). Anything else is the
/// cell's fault (`502`).
fn step_part_is_brief(step: &InternalStep) -> bool {
    step.extras.prompt.as_deref().map_or(true, |p| {
        let mut steps = p.parts.iter().filter_map(|part| match part {
            tamma_brain_protocol::PromptPart::Step { text } => Some(text),
            _ => None,
        });
        matches!((steps.next(), steps.next()), (Some(text), None) if *text == step.brief)
    })
}

fn validate_envelope(r: &InternalCellDirectiveResponse) -> CoreResult<()> {
    cell_ended(r)?;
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

/// A cell's catalog answer as the gateway reads it: the answer as a whole
/// typed (a `pack_version` string, a list), each entry still JSON, so one
/// entry out of bounds is left out rather than refusing the rest.
/// [`InternalCellCatalogResponse`] is the contract.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CellCatalogWire {
    pack_version: String,
    workflows: Vec<serde_json::Value>,
}

/// Why one catalog entry was left out, for the log (never its text).
fn catalog_entry_fault(w: &InternalCatalogWorkflow) -> Option<&'static str> {
    if !is_valid_id(&w.id) {
        return Some("id");
    }
    if w.title.trim().is_empty()
        || w.title.chars().count() > L::MAX_TITLE_CHARS
        || w.title.chars().any(char::is_control)
    {
        return Some("title");
    }
    if !opaque_ok(&w.workflow_version, MAX_VERSION_CHARS) {
        return Some("workflow_version");
    }
    if w.roles
        .iter()
        .enumerate()
        .any(|(i, r)| w.roles[..i].contains(r))
    {
        return Some("roles");
    }
    None
}

/// The public catalog from a cell's: each id once, sorted by id,
/// `tier: "full"`, and the neutral reason on what is not available.
///
/// The answer as a whole out of bounds (more than [`MAX_CATALOG_WORKFLOWS`]
/// entries, a `pack_version` out of bounds, an id twice) is refused whole.
/// An entry out of bounds (its shape, id, title, version or roles) is left
/// out and logged by index and reason, with its id only when that is a
/// valid id; the rest is listed.
fn public_catalog(
    resp: CellCatalogWire,
    cell_id: &str,
    protocol_version: &str,
) -> CoreResult<WorkflowCatalogResponse> {
    let invalid = || {
        tracing::warn!(
            cell_id,
            endpoint = PATH_WORKFLOW_CATALOG,
            "elsa cell workflow catalog out of bounds"
        );
        upstream("cell returned an invalid workflow catalog")
    };
    if resp.workflows.len() > MAX_CATALOG_WORKFLOWS
        || !opaque_ok(&resp.pack_version, MAX_VERSION_CHARS)
    {
        return Err(invalid());
    }
    // An id twice is the answer's fault, whatever else is wrong with
    // either entry.
    let mut ids: Vec<&str> = resp
        .workflows
        .iter()
        .filter_map(|v| v.get("id").and_then(serde_json::Value::as_str))
        .filter(|id| is_valid_id(id))
        .collect();
    ids.sort_unstable();
    if ids.windows(2).any(|p| p[0] == p[1]) {
        return Err(invalid());
    }
    let mut workflows = Vec::with_capacity(resp.workflows.len());
    for (index, raw) in resp.workflows.into_iter().enumerate() {
        let valid_id = raw
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| is_valid_id(id))
            .map(str::to_string);
        let fault = match serde_json::from_value::<InternalCatalogWorkflow>(raw) {
            Ok(w) => match catalog_entry_fault(&w) {
                None => {
                    workflows.push(WorkflowCatalogEntry {
                        unavailable_reason: (!w.available)
                            .then(|| WORKFLOW_UNAVAILABLE_REASON.to_string()),
                        id: w.id,
                        title: w.title,
                        workflow_version: Some(w.workflow_version),
                        tier: WorkflowTier::Full,
                        delivers_changes: w.delivers_changes,
                        roles: w.roles,
                        available: w.available,
                    });
                    continue;
                }
                Some(fault) => fault,
            },
            Err(_) => "shape",
        };
        tracing::warn!(
            cell_id,
            endpoint = PATH_WORKFLOW_CATALOG,
            index,
            reason = fault,
            workflow_id = valid_id.as_deref().unwrap_or("-"),
            "elsa cell workflow catalog entry left out"
        );
    }
    workflows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(WorkflowCatalogResponse {
        protocol_version: protocol_version.into(),
        pack_version: (!workflows.is_empty()).then_some(resp.pack_version),
        workflows,
    })
}

/// Domain-separated deterministic `run_id` for a `START` carrying a
/// `client_request_id`.
///
/// Joins `(pool, tenant_id, seat_id, client_request_id)` with 4-byte big-endian
/// length prefixes under a fixed domain label, hashes with SHA-256, and formats
/// the first 16 bytes as a valid RFC 9562 v5 UUID. `device_id` is deliberately
/// excluded so a repeated start from another device of the same seat resolves
/// to the same run id and is refused with `409 run_owned_by_other_device`.
pub fn derive_start_run_id(
    pool: CellPool,
    tenant_id: &str,
    seat_id: &str,
    client_request_id: &str,
) -> Uuid {
    let mut parts: Vec<&[u8]> = Vec::with_capacity(9);
    let pool_s = pool.as_str();
    let l0 = (pool_s.len() as u32).to_be_bytes();
    let l1 = (tenant_id.len() as u32).to_be_bytes();
    let l2 = (seat_id.len() as u32).to_be_bytes();
    let l3 = (client_request_id.len() as u32).to_be_bytes();
    parts.push(b"tamma-brain:start-run-id:v1");
    parts.push(&l0);
    parts.push(pool_s.as_bytes());
    parts.push(&l1);
    parts.push(tenant_id.as_bytes());
    parts.push(&l2);
    parts.push(seat_id.as_bytes());
    parts.push(&l3);
    parts.push(client_request_id.as_bytes());
    let digest = sha256(&parts);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Opaque tag for a `device_id` sent to the cell's start ledger (never the raw
/// `device_id`).
pub fn start_device_tag(device_id: &str) -> String {
    hex::encode(sha256(&[
        b"tamma-brain:start-device:v1\0",
        device_id.as_bytes(),
    ]))
}

fn map_uncertain_start_err(e: CoreError) -> CoreError {
    match e {
        CoreError::CellUpstream(_) | CoreError::UnknownCallType(_) => unavailable(),
        other => other,
    }
}

/// Outcome of calling `ElsaCellBackend::start_with_id` on `PATH_START_ONCE`.
pub enum StartOutcome {
    /// Step 1 `Execute` directive ready for this device.
    Started {
        response: Box<StartRunResponse>,
        is_new: bool,
    },
    /// Run already moved past its first directive, or its first directive is
    /// `AwaitHuman` / `SpawnSubWorkflows`.
    AlreadyAdvanced { run_id: String, is_new: bool },
    /// Run belongs to another device of the same seat.
    OtherDevice { run_id: String, is_new: bool },
    /// Run ended, was cancelled, or was pruned on the cell.
    Ended,
    /// Sent `only_existing: true` and the cell reported `404 unknown_start`.
    UnknownStart,
}

enum CellStartReply {
    Directive(Box<InternalCellDirectiveResponse>),
    AlreadyAdvanced,
    OtherDevice,
    UnknownStart,
    Mismatch,
    Ended,
}

impl ElsaCellBackend {
    /// Total run TTL (ms) enforced for client-suspended resumes and completion proofs.
    pub fn run_ttl_ms(&self) -> u64 {
        self.s.run_ttl_ms
    }

    pub fn new(
        engine: Arc<Engine>,
        cells: Arc<CellDirectory>,
        settings: ElsaCellSettings,
        positions: Arc<dyn IdempotencyStore>,
    ) -> Self {
        Self {
            engine,
            cells,
            positions,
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

    /// Signed POST to `PATH_START_ONCE` when `TAMMA_BRAIN_STABLE_STARTS` is
    /// enabled for this pool. Uses the shared logging and decode path; maps
    /// uncertain outcomes (5xx, timeout, cut-off, undecodable) to retryable
    /// `503` while keeping `429` as `429`.
    async fn call_start(
        &self,
        cell: &CellInfo,
        expected_pool: CellPool,
        tenant_id: &str,
        body: &InternalCellStartRequest,
        now_ms: u64,
    ) -> CoreResult<CellStartReply> {
        if cell.pool != expected_pool {
            return Err(CoreError::PoolMismatch);
        }
        let bytes = serde_json::to_vec(body).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut resp = match self
            .send(cell, PATH_START_ONCE, tenant_id, bytes, now_ms, None)
            .await
        {
            Ok(r) => r,
            Err(CoreError::CellUpstream(_)) | Err(CoreError::UnknownCallType(_)) => {
                return Err(unavailable());
            }
            Err(e) => return Err(e),
        };
        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let buf = match self
                    .read_body_max(resp, self.s.max_response_bytes)
                    .await
                    .inspect_err(|e| log_unread_body(cell, PATH_START_ONCE, status, e))
                {
                    Ok(b) => b,
                    Err(_) => return Err(unavailable()),
                };
                if tamma_brain_protocol::refuse_duplicate_keys(&buf)
                    == Err(tamma_brain_protocol::ERROR_DUPLICATE_KEY)
                {
                    tracing::warn!(
                        cell_id = %cell.cell_id,
                        endpoint = PATH_START_ONCE,
                        status,
                        body_bytes = buf.len(),
                        decode_kind = "duplicate_key",
                        "elsa cell response did not decode"
                    );
                    return Err(unavailable());
                }
                let directive = match decode_body::<InternalCellDirectiveResponse>(
                    cell,
                    PATH_START_ONCE,
                    status,
                    &buf,
                ) {
                    Ok(d) => d,
                    Err(_) => return Err(unavailable()),
                };
                Ok(CellStartReply::Directive(Box::new(directive)))
            }
            400 => {
                let detail = read_start_error_body(&mut resp)
                    .await
                    .map_err(|_| unavailable())?
                    .and_then(CellErrorCodeBody::valid_code)
                    .unwrap_or_else(|| "rejected by workflow cell".into());
                Err(CoreError::BadRequest(detail))
            }
            404 => {
                let err_body = read_start_error_body(&mut resp)
                    .await
                    .map_err(|_| unavailable())?;
                if body.only_existing == Some(true)
                    && err_body
                        .as_ref()
                        .is_some_and(|b| b.has_code("unknown_start"))
                {
                    return Ok(CellStartReply::UnknownStart);
                }
                if err_body
                    .as_ref()
                    .is_some_and(|b| b.has_code("workflow_not_found"))
                {
                    return Err(CoreError::NotFound("workflow".into()));
                }
                // Route missing on an older cell (or unrecognized 404): nothing
                // was created, answer retryable 503.
                tracing::warn!(
                    cell_id = %cell.cell_id,
                    endpoint = PATH_START_ONCE,
                    status,
                    "elsa cell unavailable"
                );
                Err(unavailable())
            }
            409 => {
                let err_body = read_start_error_body(&mut resp)
                    .await
                    .map_err(|_| unavailable())?;
                if let Some(ref b) = err_body {
                    if b.has_code("start_request_mismatch") {
                        return Ok(CellStartReply::Mismatch);
                    }
                    if b.has_code("instance_finished") {
                        return Ok(CellStartReply::Ended);
                    }
                    if b.has_code("run_owned_by_other_device") {
                        return Ok(CellStartReply::OtherDevice);
                    }
                    if b.has_code("run_already_advanced") {
                        return Ok(CellStartReply::AlreadyAdvanced);
                    }
                    return Err(cell_conflict(Some(b)));
                }
                Err(cell_conflict(None))
            }
            410 => Err(CoreError::VersionRetired),
            422 => {
                if read_start_error_body(&mut resp)
                    .await
                    .map_err(|_| unavailable())?
                    .is_some_and(|b| b.has_code(CELL_ERROR_CLIENT_UPDATE_REQUIRED))
                {
                    return Err(CoreError::CellClientUpdateRequired);
                }
                Err(CoreError::UnsupportedInPool)
            }
            429 => {
                let retry_after_ms = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|s| s.saturating_mul(1_000))
                    .unwrap_or(tamma_brain_core::cells::DEFAULT_CELL_RETRY_AFTER_MS);
                Err(CoreError::RateLimited { retry_after_ms })
            }
            503 => {
                let err_body = read_start_error_body(&mut resp).await.ok().flatten();
                let subflow = err_body
                    .as_ref()
                    .is_some_and(|b| b.has_code(CELL_ERROR_SUBFLOW_UNAVAILABLE));
                let known = err_body
                    .as_ref()
                    .filter(|b| subflow || b.has_code(CELL_ERROR_FLOW_UNAVAILABLE))
                    .map(CellErrorCodeBody::flow_reason);
                let reason = known.map(|r| r.unwrap_or("other"));
                if let Some(reason) = reason.filter(|r| CELL_FLOW_REASONS_NOT_AVAILABLE.contains(r))
                {
                    tracing::warn!(
                        cell_id = %cell.cell_id,
                        endpoint = PATH_START_ONCE,
                        status,
                        reason,
                        "elsa cell has no version of the flow"
                    );
                } else {
                    tracing::warn!(cell_id = %cell.cell_id, status, reason, "elsa cell unavailable");
                }
                Err(unavailable())
            }
            502 | 504 => {
                tracing::warn!(cell_id = %cell.cell_id, status, "elsa cell unavailable");
                Err(unavailable())
            }
            _ => {
                tracing::warn!(
                    cell_id = %cell.cell_id,
                    endpoint = PATH_START_ONCE,
                    status,
                    body_bytes = resp.content_length(),
                    "elsa cell error status"
                );
                Err(unavailable())
            }
        }
    }

    async fn call<Req: Serialize, Resp: DeserializeOwned + schemars::JsonSchema>(
        &self,
        cell: &CellInfo,
        expected_pool: CellPool,
        path: &'static str,
        tenant_id: &str,
        body: &Req,
        now_ms: u64,
    ) -> CoreResult<Resp> {
        let (buf, status) = self
            .call_body(cell, expected_pool, path, tenant_id, body, now_ms)
            .await?;
        decode_body(cell, path, status, &buf)
    }

    /// [`Self::call`] up to the typed decode: the success body, within its
    /// size bound and with no key named twice, and its status.
    async fn call_body<Req: Serialize>(
        &self,
        cell: &CellInfo,
        expected_pool: CellPool,
        path: &'static str,
        tenant_id: &str,
        body: &Req,
        now_ms: u64,
    ) -> CoreResult<(Vec<u8>, u16)> {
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
            409 => {
                let body = read_cell_error_body(&mut resp).await;
                return Err(cell_conflict(body.as_ref()));
            }
            422 => {
                // Tamma #799: a flow that uses `for_each` refuses a client
                // that does not declare it. The client must see that code.
                if read_cell_error_body(&mut resp)
                    .await
                    .is_some_and(|b| b.has_code(CELL_ERROR_CLIENT_UPDATE_REQUIRED))
                {
                    return Err(CoreError::CellClientUpdateRequired);
                }
                return Err(CoreError::UnsupportedInPool);
            }
            410 => return Err(CoreError::VersionRetired),
            503 => {
                // Only a start maps a refusal: on a step, an answer or a
                // cancel the run exists and the call may pass on a retry.
                let body = read_cell_error_body(&mut resp).await;
                let subflow = body
                    .as_ref()
                    .is_some_and(|b| b.has_code(CELL_ERROR_SUBFLOW_UNAVAILABLE));
                let known = body
                    .as_ref()
                    .filter(|b| subflow || b.has_code(CELL_ERROR_FLOW_UNAVAILABLE))
                    .map(CellErrorCodeBody::flow_reason);
                let reason = known.map(|r| r.unwrap_or("other"));
                if let Some(reason) = reason
                    .filter(|r| path == PATH_START && CELL_FLOW_REASONS_NOT_AVAILABLE.contains(r))
                {
                    tracing::warn!(
                        cell_id = %cell.cell_id,
                        endpoint = path,
                        status,
                        reason,
                        "elsa cell has no version of the flow"
                    );
                    return Err(workflow_not_available());
                }
                tracing::warn!(cell_id = %cell.cell_id, status, reason, "elsa cell unavailable");
                if subflow {
                    return Err(CoreError::SubflowUnavailable {
                        retry_after_ms: tamma_brain_core::cells::DEFAULT_CELL_RETRY_AFTER_MS,
                        reason: known.flatten(),
                    });
                }
                return Err(unavailable());
            }
            502 | 504 => {
                tracing::warn!(cell_id = %cell.cell_id, status, "elsa cell unavailable");
                return Err(unavailable());
            }
            _ => {
                tracing::warn!(
                    cell_id = %cell.cell_id,
                    endpoint = path,
                    status,
                    body_bytes = resp.content_length(),
                    "elsa cell error status"
                );
                return Err(upstream("cell returned an error status"));
            }
        }
        // A catalog answer may list 512 workflows: it has its own bound.
        // Every other answer keeps `max_response_bytes`.
        let max = if path == PATH_WORKFLOW_CATALOG {
            MAX_CATALOG_RESPONSE_BYTES
        } else {
            self.s.max_response_bytes
        };
        let buf = self
            .read_body_max(resp, max)
            .await
            .inspect_err(|e| log_unread_body(cell, path, status, e))?;
        // A key named twice inside a free-form value (a call's `params`,
        // such as two `from`) passes the typed decode, which keeps the last;
        // the cell's checker never makes one, so the answer is refused
        // whole. Only a repeat is refused here: a body that is not JSON
        // fails the typed decode below, as before.
        if tamma_brain_protocol::refuse_duplicate_keys(&buf)
            == Err(tamma_brain_protocol::ERROR_DUPLICATE_KEY)
        {
            tracing::warn!(
                cell_id = %cell.cell_id,
                endpoint = path,
                status,
                body_bytes = buf.len(),
                decode_kind = "duplicate_key",
                "elsa cell response did not decode"
            );
            return Err(decode_error(&buf));
        }
        Ok((buf, status))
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
                tracing::warn!(
                    cell_id = %cell.cell_id,
                    pool = cell.pool.as_str(),
                    endpoint = path,
                    timeout = e.is_timeout(),
                    connect = e.is_connect(),
                    request = e.is_request(),
                    body = e.is_body(),
                    cause = %transport_cause(&e),
                    "elsa cell request failed"
                );
                if e.is_connect() || e.is_timeout() {
                    unavailable()
                } else {
                    upstream("cell transport error")
                }
            })
    }

    /// Read a success body, bounded by `max_response_bytes`.
    async fn read_body(&self, resp: reqwest::Response) -> CoreResult<Vec<u8>> {
        self.read_body_max(resp, self.s.max_response_bytes).await
    }

    /// Read a success body of at most `max` bytes.
    async fn read_body_max(&self, mut resp: reqwest::Response, max: usize) -> CoreResult<Vec<u8>> {
        if resp.content_length().is_some_and(|n| n > max as u64) {
            return Err(upstream("cell response too large"));
        }
        let mut buf = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if buf.len() + chunk.len() > max {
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
    pub async fn erase_seat(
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
                exact_calls: &step.exact_calls,
                max_retries: step.max_retries,
                pack_version: &claims.pack_version,
                workflow_version: &claims.workflow_version,
                output_schema: step.output_schema.as_deref(),
                review_vote: step.review_vote,
                labels: step.labels.as_deref(),
                reads_stages: step.reads_stages.as_deref().unwrap_or_default(),
                extras: &step.extras,
                prompt_head: Vec::new(),
            },
            now_ms,
        )
    }

    /// The cell ended the run on its own (see [`is_own_ending`]). Its one
    /// terminal record answers: claimed here by the first request to see
    /// the ending, sealed from the run's kept position (its chain head and
    /// counts), never from `request`'s chain, so any of the run's tokens
    /// gets the same proof. Without a kept position, only the run's newest
    /// token may seal; any other is a retryable `503`, never a guess.
    fn own_ending(
        &self,
        request: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
        allow_budget_halt: bool,
    ) -> CoreResult<Advanced> {
        let scope = *request.run_id.as_bytes();
        if let Some(record) = self.positions.terminal(&scope).map_err(|_| store_retry())? {
            return stored_answer(record);
        }
        // Only fill in a missing terminal record while the run still has an
        // open head; once both head and terminal are gone (for example after
        // the 7-day retention), the run is already over for the gateway.
        if self
            .positions
            .head(&scope)
            .map_err(|_| store_retry())?
            .is_none()
        {
            return Err(CoreError::InstanceFinished);
        }
        let mark = self
            .positions
            .run_mark(&scope, now_ms)
            .map_err(|_| store_retry())?;
        let mut next = request;
        match mark.position {
            Some(p) => {
                next.step_seq = p.step_seq;
                next.prev_receipt_hash = p.prev_receipt_hash;
                next.total_steps = p.total_steps;
                next.run_started_ms = p.run_started_ms;
            }
            None => {
                let newest = match mark.high_water {
                    Some(h) => h.checked_add(1) == Some(next.step_seq),
                    None => next.step_seq == 1,
                };
                if !newest {
                    // Another request may have claimed the ending (and
                    // taken the position) since the read above: answer with
                    // its record. Only with none is this worth a retry.
                    return match self.positions.terminal(&scope).map_err(|_| store_retry())? {
                        Some(record) => stored_answer(record),
                        None => Err(store_retry()),
                    };
                }
            }
        }
        next.step_seq = next
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        next.issued_at_ms = now_ms;
        next.flags &= !FLAG_AWAITING_HUMAN;
        let (tenant, seat, root_scope, is_root) = (
            next.tenant_id.clone(),
            next.seat_id.clone(),
            *next.root_run_id().as_bytes(),
            next.parent_run_id.is_none(),
        );
        let adv = self.apply_inner(next, resp, now_ms, allow_budget_halt, false, true)?;
        let body: Arc<[u8]> = serde_json::to_vec(&adv.response)
            .map_err(|e| CoreError::Internal(e.to_string()))?
            .into();
        let owner = tamma_brain_core::store::RunOwner {
            tenant: &tenant,
            seat: &seat,
            root_scope,
            is_root,
        };
        let Some(won) = self
            .positions
            .claim_terminal_for_seat(&scope, body.clone(), owner, now_ms)
            .map_err(|_| store_retry())?
        else {
            return Err(CoreError::Unauthorized("device has been revoked"));
        };
        // Only a run that is not over can go on; the record says that anyway.
        let _ = self.positions.head_drop(&scope);
        if won == body {
            Ok(Advanced {
                stored: Some(won),
                ..adv
            })
        } else {
            stored_answer(won)
        }
    }

    /// The run's recorded ending (its terminal record, claimed once), or,
    /// while none has landed, `409 instance_finished` with no token.
    fn recorded_ending(&self, claims: &RunClaims) -> CoreResult<Advanced> {
        match self
            .positions
            .terminal(claims.run_id.as_bytes())
            .map_err(|_| store_retry())?
        {
            Some(record) => stored_answer(record),
            None => Err(CoreError::InstanceFinished),
        }
    }

    /// The run's recorded ending, or the cell's refusal `e` while it has
    /// none.
    fn recorded_ending_or(&self, claims: &RunClaims, e: CoreError) -> CoreResult<Advanced> {
        match self.recorded_ending(claims) {
            Err(CoreError::InstanceFinished) => Err(e),
            r => r,
        }
    }

    /// How a run the cell reports finished (`409 instance_finished` to a
    /// receipt) ended: its recorded ending, else what a resume reads from
    /// the cell. A finished instance never runs again, so that resume
    /// changes no state there (the bridge only resends the run's end
    /// events): it answers with an ending it replays, or
    /// `409 instance_finished`. Only an ending the cell made itself
    /// (`is_own_ending`) is sealed here; any other replayed ending (a routed
    /// flow's `not_delivered`, `undo_failed`, ...) may still race an answer
    /// on its way, so with no record it stays `409 instance_finished`
    /// (Tamma #856).
    async fn ended(
        &self,
        ctx: &AuthContext,
        claims: &RunClaims,
        now_ms: u64,
        stable_on: bool,
    ) -> CoreResult<Advanced> {
        match self.recorded_ending(claims) {
            Err(CoreError::InstanceFinished) => {}
            r => return r,
        }
        let (cell, cursor) = self.pinned_cell(claims)?;
        let body = InternalCellRespondRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            wait_id: None,
            choice: None,
            reason_code: None,
            answer: None,
            answered_by: None,
            resume_state: Some(ResumeState::Interrupted),
            step_waits_for_person: None,
            expired: false,
            capabilities: None,
            approval_changes: None,
            owner_since: stable_on.then_some(claims.continued_at_ms),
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
            .await
            .map_err(|e| match e {
                // Anything but an ending: the run is finished all the same.
                CoreError::Conflict(_) => CoreError::InstanceFinished,
                e if left_for_another_cell(&e) => CoreError::InstanceFinished,
                e => e,
            })?;
        if cell_ended(&resp)? {
            return self.own_ending(claims.clone(), resp, now_ms, false);
        }
        self.recorded_ending(claims)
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
        next.expires_at_ms = 0;
        let protocol_version = next.protocol_version().to_string();
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version,
                run_token: self.engine.tokens().seal(&next)?,
                decision,
            },
            next_stage_id: None,
            watermark_ids: Vec::new(),
            stored: None,
        })
    }

    /// Validates a step without registering a watermark attribution; used only
    /// when sealing heads for a non-execute start response that returns
    /// `409 run_already_advanced` and discards the step directive.
    fn directive_unattributed(
        &self,
        claims: &RunClaims,
        step: &InternalStep,
    ) -> CoreResult<StepDirective> {
        validate_step(step)?;
        let checks: Vec<String> = step
            .acceptance_checks
            .iter()
            .map(|c| sanitize_line(c, MAX_CHECK_CHARS))
            .collect();
        Ok(StepDirective {
            step_id: derive_step_id(claims, &step.stage_id),
            step_seq: claims.step_seq,
            stage_id: step.stage_id.clone(),
            role: step.role,
            recommended_tier: step.recommended_tier,
            compiled_brief: sanitize_text(&step.brief, MAX_BRIEF_CHARS),
            acceptance_checks: checks,
            exact_calls: step.exact_calls.clone(),
            max_retries: step.max_retries,
            expires_at_ms: claims.expires_at_ms,
            pack_version: claims.pack_version.clone(),
            workflow_version: claims.workflow_version.clone(),
            watermark_id: String::new(),
            directive_hash: String::new(),
            output_schema: step.output_schema.clone(),
            review_vote: step.review_vote,
            labels: step.labels.clone(),
            reads_stages: step.reads_stages.clone(),
            extras: step.extras.clone(),
        })
    }

    /// Turn a cell decision into a client decision + sealed cursor, echoing
    /// the run's `run_context`.
    fn apply(
        &self,
        next: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        self.apply_inner(next, resp, now_ms, false, false, true)
    }

    fn apply_inner(
        &self,
        next: RunClaims,
        mut resp: InternalCellDirectiveResponse,
        now_ms: u64,
        allow_budget_halt: bool,
        goes_on: bool,
        record_watermark: bool,
    ) -> CoreResult<Advanced> {
        // run_context is a v2 field: a v1 client never sees it.
        let run_context = bounded_context(resp.run_context.take()).filter(|_| next.is_v2());
        let accepted = accepted_open_findings(&mut resp);
        let mut adv = self.apply_decision(
            next,
            resp,
            now_ms,
            allow_budget_halt,
            goes_on,
            record_watermark,
        )?;
        adv.response.run_context = run_context;
        adv.response.accepted_open_findings = accepted;
        Ok(adv)
    }

    fn apply_decision(
        &self,
        mut next: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
        allow_budget_halt: bool,
        goes_on: bool,
        record_watermark: bool,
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
        let is_v2 = next.is_v2();
        let protocol_version = next.protocol_version().to_string();
        let instance = resp.elsa_instance_id;
        let bookmark = resp.bookmark_token;
        // The wait just answered, if one was kept: a new one is kept below.
        next.pending_wait = None;
        match resp.decision {
            InternalCellDecision::Execute(step) => {
                // Full v1 gating (defense-in-depth): v1 clients must NEVER receive v2 delivery stages.
                if !is_v2 && V2_ONLY_STAGES.contains(&step.stage_id.as_str()) {
                    return Err(upstream("cell returned a v2-only stage for a v1 run"));
                }
                next.flags &= !(FLAG_AWAITING_HUMAN | FLAG_REWORK_STEP);
                if step.extras.rework.is_some() {
                    next.flags |= FLAG_REWORK_STEP;
                }
                next.cell = Some(CellCursor {
                    elsa_instance_id: instance,
                    bookmark_token: bookmark,
                    stage_id: step.stage_id.clone(),
                });
                next.expires_at_ms = self.expiry(&next, now_ms);
                let directive = if record_watermark {
                    self.directive(&next, &step, now_ms)?
                } else {
                    self.directive_unattributed(&next, &step)?
                };
                let wm = directive.watermark_id.clone();
                let stage = directive.stage_id.clone();
                Ok(Advanced {
                    response: NextStepResponse {
                        accepted_open_findings: None,
                        run_context: None,
                        protocol_version,
                        run_token: self.engine.tokens().seal(&next)?,
                        decision: Decision::Execute(directive),
                    },
                    next_stage_id: Some(stage),
                    watermark_ids: if record_watermark {
                        vec![wm]
                    } else {
                        Vec::new()
                    },
                    stored: None,
                })
            }
            InternalCellDecision::AwaitHuman(wait) => {
                if !valid_wait(&wait) {
                    return Err(upstream("cell returned an invalid await_human directive"));
                }
                // Defense-in-depth: v1 clients must NEVER receive `await_human`.
                if !is_v2 {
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
                next.flags =
                    (next.flags & FLAG_APPROVAL_CHANGES) | FLAG_PROTOCOL_V2 | FLAG_AWAITING_HUMAN;
                next.cell = Some(CellCursor {
                    elsa_instance_id: instance,
                    bookmark_token: bookmark,
                    stage_id: wait.stage_id.clone(),
                });
                // Human waits have no token deadline (`expires_at_ms == 0`),
                // and `expires_at_ms == 0` / `None` from the cell passes
                // through as `0` (no wait deadline).
                next.expires_at_ms = 0;
                let wire_expires_at_ms = wait_expiry(wait.expires_at_ms);
                let stage = wait.stage_id.clone();
                let options = wait_options(wait.options);
                let assumed = wait.assumed.filter(|a| *a);
                let assumption_reason = assumed.and(wait.assumption_reason);
                let reason_code = wait
                    .reason_code
                    .as_deref()
                    .map(|r| sanitize_line(r, L::MAX_ID_CHARS));
                next.pending_wait = reason_code
                    .clone()
                    .filter(|r| only_the_person_answers(&next.workflow_id, r))
                    .map(|r| PendingWait::of_cell(wait.wait_id.clone(), wait.kind, r));
                let directive = AwaitHumanDirective {
                    assumptions: trim_assumption_extras(wait.assumptions),
                    questions: wait_questions(wait.questions),
                    wait_id: wait.wait_id,
                    step_seq: next.step_seq,
                    stage_id: wait.stage_id,
                    kind: wait.kind,
                    purpose: wait.purpose,
                    reason_code,
                    question: sanitize_text(&wait.question, L::MAX_QUESTION_CHARS),
                    options,
                    action_key: wait.action_key,
                    assumed,
                    assumption_reason,
                    expires_at_ms: wire_expires_at_ms,
                    binds: wait.binds,
                    question_fill: wait.question_fill,
                    questions_from: wait.questions_from,
                    reads_stages: wait.reads_stages,
                    answer_stays_local: wait.answer_stays_local,
                    measured_failure: wait.measured_failure,
                };
                Ok(Advanced {
                    response: NextStepResponse {
                        accepted_open_findings: None,
                        run_context: None,
                        protocol_version,
                        run_token: self.engine.tokens().seal(&next)?,
                        decision: Decision::AwaitHuman(directive),
                    },
                    next_stage_id: Some(stage),
                    watermark_ids: Vec::new(),
                    stored: None,
                })
            }
            InternalCellDecision::Complete(body) => {
                // Tamma #805: the cell offers a next flow only when a root
                // run ends (`NextFlowOfAsync` drops it below one).
                if next.parent_run_id.is_some()
                    && body.as_ref().is_some_and(|b| b.next_flow.is_some())
                {
                    return Err(upstream("cell offered a next flow below a root run"));
                }
                let parts = match body {
                    Some(b) if is_v2 => Some(complete_body(b)?),
                    _ => None,
                };
                let summary = RunSummary {
                    assumptions: parts.as_ref().and_then(|p| p.assumptions.clone()),
                    assumed: parts.as_ref().map(|p| p.assumed),
                    stage_id: parts.as_ref().and_then(|p| p.stage_id.clone()),
                    next_workflow_id: parts.as_ref().and_then(|p| p.next_workflow_id.clone()),
                    next_flow: parts.as_ref().and_then(|p| p.next_flow.clone()),
                    document: parts.as_ref().and_then(|p| p.document.clone()),
                    fix: parts.as_ref().and_then(|p| p.fix.clone()),
                    regression_test: parts.as_ref().and_then(|p| p.regression_test.clone()),
                    coding: parts.and_then(|p| p.coding),
                    run_id: next.run_id.to_string(),
                    parent_run_id: next.parent_run_id.map(|p| p.to_string()),
                    steps_executed: next.total_steps,
                    receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                    outcome: if is_v2 {
                        Some(RunOutcome::Succeeded)
                    } else {
                        None
                    },
                    reason_code: None,
                };
                self.terminal(next, FLAG_COMPLETED, Decision::Complete(summary), now_ms)
            }
            InternalCellDecision::NotDelivered(body) => {
                // Full v1 gating: v1 clients must NEVER receive v2-only `not_delivered`.
                if !is_v2 {
                    return Err(upstream("cell returned not_delivered for a v1 run"));
                }
                let summary = RunSummary {
                    assumptions: None,
                    coding: None,
                    fix: None,
                    regression_test: None,
                    stage_id: None,
                    next_flow: None,
                    assumed: None,
                    document: None,
                    next_workflow_id: None,
                    run_id: next.run_id.to_string(),
                    parent_run_id: next.parent_run_id.map(|p| p.to_string()),
                    steps_executed: next.total_steps,
                    receipt_chain_hash: hex::encode(next.prev_receipt_hash),
                    outcome: Some(RunOutcome::NotDelivered),
                    // Tamma #803: only when the undo after a refusal failed.
                    reason_code: body.map(|b| b.reason_code),
                };
                // The cell counts a child's not_delivered as not completed
                // (`SubFlowResultOf`), so its proof says escalated and the
                // parent's fan-in claims it so; a root run reads completed.
                let flag = if next.parent_run_id.is_some() {
                    FLAG_ESCALATED
                } else {
                    FLAG_COMPLETED
                };
                self.terminal(next, flag, Decision::Complete(summary), now_ms)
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
                // halted v2 roots for observability and pass the terminal
                // directive through cleanly.
                if !allow_budget_halt && is_v2 && next.parent_run_id.is_none() {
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
                            "elsa cell returned unexpected budget halt for v2 root run"
                        );
                    }
                }
                let code = match h.code {
                    HaltCode::WaitExpired if !is_v2 => HaltCode::RunExpired,
                    HaltCode::Cancelled if !is_v2 => HaltCode::PolicyViolation,
                    c => c,
                };
                let d = Decision::Halt(HaltReason {
                    code,
                    message: sanitize_text(&h.message, MAX_MESSAGE_CHARS),
                    reason_code: h.reason_code,
                    open_actions: action_keys(&h.open_actions),
                });
                self.terminal(next, FLAG_HALTED, d, now_ms)
            }
            InternalCellDecision::SpawnSubWorkflows {
                stage_id,
                await_all,
                children,
                child_states,
                for_each,
                output,
                count_targets,
            } => self.spawn(
                next,
                instance,
                bookmark,
                stage_id,
                await_all,
                children,
                child_states,
                PerTarget {
                    for_each,
                    output,
                    count_targets,
                },
                now_ms,
                goes_on,
                record_watermark,
            ),
        }
    }

    /// `goes_on`: the run goes on under a new token. A child that is not
    /// where its position says is then listed as running, without a token: it
    /// goes on by its own id, which claims the step. Else that is a `503`.
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &self,
        mut parent: RunClaims,
        instance: String,
        bookmark: String,
        stage_id: String,
        await_all: bool,
        children: Vec<tamma_brain_protocol::internal::InternalChildSpawn>,
        mut child_states: Option<Vec<ChildState>>,
        each: PerTarget,
        now_ms: u64,
        goes_on: bool,
        record_watermark: bool,
    ) -> CoreResult<Advanced> {
        if !is_valid_id(&stage_id)
            || children.len() > MAX_PENDING_CHILDREN
            || child_states.as_deref().is_some_and(|s| !child_states_ok(s))
            || !each.fits(&children, child_states.as_deref().unwrap_or_default())
        {
            return Err(upstream("cell returned an invalid fan-out"));
        }
        // No child at a step is Tamma #798's re-ask, and only with an
        // unfinished child to wait for; any other empty fan-out is broken.
        // A run that goes on may have only ended children: the parent then
        // waits for its fan-in ([`Self::give_proofs`]).
        let only_ended = goes_on && !parent.pending_children.is_empty();
        if children.is_empty()
            && child_states.as_deref().map_or(true, <[_]>::is_empty)
            && !only_ended
        {
            return Err(upstream("cell returned an invalid fan-out"));
        }
        let depth = parent.depth.saturating_add(1);
        if depth > L::MAX_WORKFLOW_DEPTH {
            let d = Decision::Halt(HaltReason {
                code: HaltCode::PolicyViolation,
                message: "maximum workflow depth reached".into(),
                reason_code: None,
                open_actions: Vec::new(),
            });
            return self.terminal(parent, FLAG_HALTED, d, now_ms);
        }
        // Engine 22: the flow a disputed refusal starts, alone and with
        // codes only. Any other input is the cell's fault; never logged.
        if parent.workflow_id == DESKTOP_CODING_WORKFLOW_ID
            && stage_id == STAGE_REFUSAL_FLOW
            && (children.len() > 1
                || !children.iter().all(|ch| {
                    tamma_brain_protocol::refusal_flow_inputs_ok(
                        &ch.workflow_id,
                        ch.inputs.as_ref(),
                    )
                }))
        {
            return Err(upstream("cell returned an invalid refusal flow"));
        }
        for ch in &children {
            if !opaque_ok(&ch.elsa_instance_id, MAX_INSTANCE_ID_CHARS)
                || !opaque_ok(&ch.bookmark_token, MAX_BOOKMARK_CHARS)
                || !is_valid_id(&ch.workflow_id)
                || !valid_sub_flow_fields(ch, each.target_of(ch))
            {
                return Err(upstream("cell returned an invalid child"));
            }
        }
        // Every child the answer names: those at a step, then the others
        // still running.
        let mut named: Vec<String> = Vec::new();
        for inst in children
            .iter()
            .map(|c| &c.elsa_instance_id)
            .chain(child_states.iter().flatten().map(|s| &s.child_run_id))
        {
            if !named.contains(inst) {
                named.push(inst.clone());
            }
        }
        let ids = child_run_ids(&self.engine, &parent, &stage_id, &named);
        if ids.pending.len() > MAX_PENDING_CHILDREN {
            return Err(upstream("cell returned an invalid fan-out"));
        }
        let id_of = |inst: &str| ids.named.iter().find(|(i, _)| i == inst).map(|(_, id)| *id);
        // The bookmark each child the parent already waits for was spawned
        // at (v7 only), and the one each new child is spawned at now.
        let spawned_at = |id: &Uuid| {
            let at = parent.pending_children.iter().position(|p| p == id)?;
            parent.pending_child_spawns.get(at).copied()
        };
        let mut new_spawns: Vec<(Uuid, [u8; 16])> = Vec::new();
        let mut out = Vec::with_capacity(children.len());
        let mut watermark_ids = Vec::with_capacity(children.len());
        for ch in children {
            // A child of an old token the gateway cannot name: the client
            // keeps the token it holds for it.
            let Some(child_id) = id_of(&ch.elsa_instance_id) else {
                continue;
            };
            let here = bookmark_tag(&ch.bookmark_token);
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
                flags: (parent.flags & (FLAG_PROTOCOL_V2 | FLAG_APPROVAL_CHANGES))
                    | if ch.step.extras.rework.is_some() {
                        FLAG_REWORK_STEP
                    } else {
                        0
                    },
                prev_receipt_hash: genesis_hash(&child_id),
                parent_run_id: Some(parent.run_id),
                root_run_id: (depth >= 2).then(|| parent.root_run_id()),
                depth,
                pending_children: Vec::new(),
                pending_child_instances: Vec::new(),
                pending_child_spawns: Vec::new(),
                run_started_ms: now_ms,
                issued_at_ms: now_ms,
                expires_at_ms: 0,
                issue: parent.issue.clone(),
                pool: parent.pool,
                cell_id: parent.cell_id.clone(),
                cell: Some(CellCursor {
                    elsa_instance_id: ch.elsa_instance_id.clone(),
                    bookmark_token: ch.bookmark_token,
                    stage_id: ch.step.stage_id.clone(),
                }),
                pending_wait: None,
                user_decisions: Vec::new(),
                optional_max_turns: parent.optional_max_turns,
                protocol_v3: parent.protocol_v3,
                ran_stages: 0,
                tracks_ran: false,
                sealed_capabilities: parent.sealed_capabilities,
                continued_at_ms: parent.continued_at_ms,
            };
            // A child the parent already waits for may have gone on since
            // its first token: its token is minted where it is, or not at
            // all. A new child is never looked up.
            if parent.pending_children.contains(&child_id) {
                match self.at_position(&mut child, here, spawned_at(&child_id), now_ms) {
                    Err(CoreError::StoreUnavailable { .. }) if goes_on => {
                        let states = child_states.get_or_insert_with(Vec::new);
                        if !states.iter().any(|s| s.child_run_id == ch.elsa_instance_id) {
                            states.push(ChildState::new(
                                ch.elsa_instance_id,
                                ChildRunState::Running,
                                ch.target,
                            ));
                        }
                        continue;
                    }
                    r => r?,
                }
            } else {
                new_spawns.push((child_id, here));
            }
            child.expires_at_ms = self.expiry(&child, now_ms);
            let directive = if record_watermark {
                self.directive(&child, &ch.step, now_ms)?
            } else {
                self.directive_unattributed(&child, &ch.step)?
            };
            if record_watermark {
                watermark_ids.push(directive.watermark_id.clone());
            }
            out.push(SubWorkflowSpawn {
                child_run_id: child_id.to_string(),
                child_run_token: self.engine.tokens().seal(&child)?,
                workflow_id: ch.workflow_id,
                role: ch.role,
                depth,
                directive,
                inputs: ch.inputs,
                reads_stages: ch.reads_stages,
                target: ch.target,
            });
        }
        let public_states = child_states.and_then(|s| public_child_states(s, id_of));
        // Kept for each child, known or new; all zeros where the gateway
        // never saw it at its first step (it never gets a first token).
        parent.pending_child_spawns = ids
            .pending
            .iter()
            .map(|(_, id)| {
                spawned_at(id)
                    .or_else(|| new_spawns.iter().find(|(n, _)| n == id).map(|(_, t)| *t))
                    .unwrap_or([0; 16])
            })
            .collect();
        parent.pending_children = ids.pending.iter().map(|(_, id)| *id).collect();
        // The map only when every child is in it; a token with any child
        // known by id alone is sealed as before (no v7).
        parent.pending_child_instances = ids
            .pending
            .into_iter()
            .map(|(inst, _)| inst)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        parent.flags &= !(FLAG_AWAITING_HUMAN | FLAG_REWORK_STEP);
        parent.cell = Some(CellCursor {
            elsa_instance_id: instance,
            bookmark_token: bookmark,
            stage_id: stage_id.clone(),
        });
        parent.expires_at_ms = 0;
        let protocol_version = parent.protocol_version().to_string();
        Ok(Advanced {
            response: NextStepResponse {
                accepted_open_findings: None,
                run_context: None,
                protocol_version,
                run_token: self.engine.tokens().seal(&parent)?,
                decision: Decision::SpawnSubWorkflows(SpawnSubWorkflows {
                    step_seq: parent.step_seq,
                    stage_id: stage_id.clone(),
                    await_all,
                    children: out,
                    child_states: public_states,
                    for_each: each.for_each,
                    output: each.output,
                    count_targets: each.count_targets,
                }),
            },
            next_stage_id: Some(stage_id),
            watermark_ids,
            stored: None,
        })
    }

    /// Puts `child`, a fresh token at the cell's current step (bookmark
    /// tag `here`), where the child run stands, or refuses with a retryable
    /// `503`; an answer is never given without the child's token, and never
    /// with one the child could not use.
    ///
    /// * A position kept at this very bookmark: the token goes on from it
    ///   (the step after it, its receipt chain, its count), if the mark, while
    ///   it lives, is the step that position followed.
    /// * Nothing kept at all, and the cell still at the bookmark the child was
    ///   spawned at (`spawned`, from the parent's token): it never advanced,
    ///   so it gets its first token again.
    /// * Anything else is a step in flight, a write not yet made or lost, or
    ///   records gone with the child advanced: `503`. A missing record never
    ///   counts as a fresh child.
    fn at_position(
        &self,
        child: &mut RunClaims,
        here: [u8; 16],
        spawned: Option<[u8; 16]>,
        now_ms: u64,
    ) -> CoreResult<()> {
        let unavailable = || CoreError::StoreUnavailable {
            retry_after_ms: STORE_RETRY_MS,
        };
        let scope = child.run_id.as_bytes();
        let mark = self
            .positions
            .run_mark(scope, now_ms)
            .map_err(|_| unavailable())?;
        // Never older than the token the child itself went on with.
        if let Some(h) = self.positions.head(scope).map_err(|_| unavailable())? {
            child.continued_at_ms = child.continued_at_ms.max(h.since_ms);
        }
        match (mark.high_water, mark.position) {
            (h, Some(p))
                if p.bookmark == here
                    && p.step_seq > p.answered
                    && h.map_or(true, |h| h == p.answered) =>
            {
                child.step_seq = p.step_seq;
                child.prev_receipt_hash = p.prev_receipt_hash;
                child.total_steps = p.total_steps;
                child.run_started_ms = p.run_started_ms;
                Ok(())
            }
            (None, None) if spawned.is_some_and(|s| s == here && s != [0; 16]) => Ok(()),
            _ => {
                tracing::info!(
                    "re-ask of a child whose position does not match the cell's bookmark"
                );
                Err(unavailable())
            }
        }
    }

    /// Validates a `StartRunRequest` before any cell is called and returns the
    /// compacted issue context so the caller does not compact it twice.
    pub fn validate_start_request(&self, req: &StartRunRequest) -> CoreResult<CompactIssue> {
        if !is_valid_id(&req.workflow_id) {
            return Err(CoreError::BadRequest("invalid workflow_id".into()));
        }
        require_current_client(req)?;
        let is_v2 = match req.protocol_version.as_deref() {
            None | Some(PROTOCOL_VERSION) => false,
            Some(PROTOCOL_VERSION_V2 | PROTOCOL_VERSION_V3) => true,
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version must be 'v1', 'v2', or 'v3'".into(),
                ))
            }
        };
        let issue = compact_issue(&req.issue)?;
        check_capabilities(req).map_err(|m| CoreError::BadRequest(m.into()))?;
        if req.inputs.as_ref().is_some_and(|i| !inputs_ok(i)) {
            return Err(CoreError::BadRequest("invalid_inputs".into()));
        }
        if req.measured_failure.as_ref().is_some_and(|f| !f.is_valid()) {
            return Err(CoreError::BadRequest(
                if req.workflow_id == DESKTOP_DEBUG_WORKFLOW_ID {
                    CELL_ERROR_NO_MEASURED_FAILURE
                } else {
                    CELL_ERROR_UNEXPECTED_MEASURED_FAILURE
                }
                .into(),
            ));
        }
        if needs_run_context(&req.workflow_id) && (!is_v2 || req.run_context.is_none()) {
            return Err(CoreError::BadRequest(
                "this workflow needs protocol_version v2 and a run_context".into(),
            ));
        }
        if let Some(c) = &req.run_context {
            if !is_v2 {
                return Err(CoreError::BadRequest(
                    "run_context requires protocol_version v2".into(),
                ));
            }
            if !c.is_bounded() {
                return Err(CoreError::BadRequest("invalid run_context".into()));
            }
        }
        Ok(issue)
    }

    /// Legacy `start` path used when `TAMMA_BRAIN_STABLE_STARTS` is off for
    /// `ctx.pool` or when `client_request_id` is absent. Sends no new fields
    /// and uses the shared `call` logging and decoding path directly.
    pub async fn start(
        &self,
        ctx: &AuthContext,
        req: &StartRunRequest,
        now_ms: u64,
    ) -> CoreResult<StartRunResponse> {
        let issue = self.validate_start_request(req)?;
        let (is_v2, is_v3, negotiated) = match req.protocol_version.as_deref() {
            None | Some(PROTOCOL_VERSION) => (false, false, PROTOCOL_VERSION),
            Some(PROTOCOL_VERSION_V2) => (true, false, PROTOCOL_VERSION_V2),
            Some(PROTOCOL_VERSION_V3) => (true, true, PROTOCOL_VERSION_V3),
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version must be 'v1', 'v2', or 'v3'".into(),
                ))
            }
        };
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let run_id = Uuid::new_v4();
        let body = InternalCellStartRequest {
            capabilities: tamma_brain_protocol::known_capabilities(req.capabilities.as_deref()),
            run_context: req.run_context.clone(),
            run_id: run_id.to_string(),
            caller: caller(ctx),
            workflow_id: req.workflow_id.clone(),
            issue: IssueContext {
                assumptions: client_assumptions(req.issue.assumptions.as_ref(), "start"),
                title: issue.title.clone(),
                summary: issue.summary.clone(),
                labels: issue.labels.clone(),
                language: issue.language.clone(),
            },
            protocol_version: Some(negotiated.into()),
            inputs: req.inputs.clone(),
            measured_failure: req.measured_failure.clone(),
            start_hash: None,
            start_device: None,
            only_existing: None,
        };
        let resp: InternalCellDirectiveResponse = self
            .call(&cell, ctx.pool, PATH_START, &ctx.tenant_id, &body, now_ms)
            .await?;
        validate_envelope(&resp)?;
        let InternalCellDecision::Execute(step) = &resp.decision else {
            return Err(upstream("cell start must return an execute decision"));
        };
        let mut claims = RunClaims {
            run_id,
            tenant_id: ctx.tenant_id.clone(),
            seat_id: ctx.seat_id.clone(),
            device_id: ctx.device_id.clone(),
            workflow_id: req.workflow_id.clone(),
            workflow_version: resp.workflow_version.clone(),
            pack_version: resp.pack_version.clone(),
            stage_idx: 0,
            step_seq: 1,
            retry_count: 0,
            loop_count: 0,
            total_steps: 0,
            flags: if is_v2 {
                FLAG_PROTOCOL_V2
                    | if resp.approval_changes == Some(true) {
                        FLAG_APPROVAL_CHANGES
                    } else {
                        0
                    }
                    | if step.extras.rework.is_some() {
                        FLAG_REWORK_STEP
                    } else {
                        0
                    }
            } else {
                0
            },
            prev_receipt_hash: genesis_hash(&run_id),
            parent_run_id: None,
            root_run_id: None,
            depth: 0,
            pending_children: Vec::new(),
            pending_child_instances: Vec::new(),
            pending_child_spawns: Vec::new(),
            run_started_ms: now_ms,
            issued_at_ms: now_ms,
            expires_at_ms: 0,
            issue,
            pool: ctx.pool,
            cell_id: Some(cell.cell_id.clone()),
            cell: Some(CellCursor {
                elsa_instance_id: resp.elsa_instance_id.clone(),
                bookmark_token: resp.bookmark_token.clone(),
                stage_id: step.stage_id.clone(),
            }),
            pending_wait: None,
            user_decisions: Vec::new(),
            optional_max_turns: tamma_brain_protocol::client_accepts_optional_max_turns(
                req.capabilities.as_deref(),
            ),
            protocol_v3: is_v3,
            ran_stages: 0,
            tracks_ran: false,
            continued_at_ms: 0,
            sealed_capabilities: tamma_brain_core::token::seal_capabilities(
                req.capabilities.as_deref(),
            ),
        };
        claims.expires_at_ms = self.expiry(&claims, now_ms);
        let directive = self.directive(&claims, step, now_ms)?;
        Ok(StartRunResponse {
            run_context: bounded_context(resp.run_context.clone()).filter(|_| is_v2),
            protocol_version: negotiated.into(),
            run_id: run_id.to_string(),
            pack_version: claims.pack_version.clone(),
            workflow_version: claims.workflow_version.clone(),
            run_token: self.engine.tokens().seal(&claims)?,
            directive,
            delivers_changes: resp.delivers_changes,
        })
    }

    /// Start path when `TAMMA_BRAIN_STABLE_STARTS` is `on` for `ctx.pool`:
    /// calls `PATH_START_ONCE` with a derived `run_id`, translates the cell's
    /// answer, and commits heads atomically via [`IdempotencyStore::head_commit_batch`].
    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_id(
        &self,
        ctx: &AuthContext,
        req: &StartRunRequest,
        issue: CompactIssue,
        run_id: Uuid,
        start_hash: [u8; 32],
        only_existing: bool,
        merged_caps: &[String],
        now_ms: u64,
    ) -> CoreResult<StartOutcome> {
        let req_negotiated = match req.protocol_version.as_deref() {
            None | Some(PROTOCOL_VERSION) => PROTOCOL_VERSION,
            Some(PROTOCOL_VERSION_V2) => PROTOCOL_VERSION_V2,
            Some(PROTOCOL_VERSION_V3) => PROTOCOL_VERSION_V3,
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version must be 'v1', 'v2', or 'v3'".into(),
                ))
            }
        };
        let scope = *run_id.as_bytes();
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let body = InternalCellStartRequest {
            capabilities: tamma_brain_protocol::known_capabilities(req.capabilities.as_deref()),
            run_context: req.run_context.clone(),
            run_id: run_id.to_string(),
            caller: caller(ctx),
            workflow_id: req.workflow_id.clone(),
            issue: IssueContext {
                assumptions: client_assumptions(req.issue.assumptions.as_ref(), "start"),
                title: issue.title.clone(),
                summary: issue.summary.clone(),
                labels: issue.labels.clone(),
                language: issue.language.clone(),
            },
            protocol_version: Some(req_negotiated.into()),
            inputs: req.inputs.clone(),
            measured_failure: req.measured_failure.clone(),
            start_hash: Some(hex::encode(start_hash)),
            start_device: Some(start_device_tag(&ctx.device_id)),
            only_existing: only_existing.then_some(true),
        };
        let reply = self
            .call_start(&cell, ctx.pool, &ctx.tenant_id, &body, now_ms)
            .await?;
        match reply {
            CellStartReply::UnknownStart => Ok(StartOutcome::UnknownStart),
            CellStartReply::Mismatch => Err(CoreError::StartRequestMismatch),
            CellStartReply::Ended => Ok(StartOutcome::Ended),
            CellStartReply::OtherDevice => Ok(StartOutcome::OtherDevice {
                run_id: run_id.to_string(),
                is_new: false,
            }),
            CellStartReply::AlreadyAdvanced => Ok(StartOutcome::AlreadyAdvanced {
                run_id: run_id.to_string(),
                is_new: false,
            }),
            CellStartReply::Directive(resp) => {
                validate_envelope(&resp).map_err(|_| unavailable())?;
                let (Some(repeated), Some(capabilities), Some(protocol_version), Some(owner_since)) = (
                    resp.repeated,
                    resp.capabilities.as_ref(),
                    resp.protocol_version.as_deref(),
                    resp.owner_since,
                ) else {
                    tracing::warn!(
                        cell_id = %cell.cell_id,
                        endpoint = PATH_START_ONCE,
                        "elsa cell start-once response missing required metadata fields"
                    );
                    return Err(unavailable());
                };
                let is_new = !repeated;
                if is_ending(&resp.decision) {
                    return Ok(StartOutcome::Ended);
                }
                let (is_v2, is_v3, negotiated) = match protocol_version {
                    PROTOCOL_VERSION => (false, false, PROTOCOL_VERSION),
                    PROTOCOL_VERSION_V2 => (true, false, PROTOCOL_VERSION_V2),
                    PROTOCOL_VERSION_V3 => (true, true, PROTOCOL_VERSION_V3),
                    _ => return Err(unavailable()),
                };
                let eff_caps = Some(capabilities.as_slice());
                let base_flags = if is_v2 {
                    FLAG_PROTOCOL_V2
                        | if resp.approval_changes == Some(true) {
                            FLAG_APPROVAL_CHANGES
                        } else {
                            0
                        }
                } else {
                    0
                };
                let opt_max_turns =
                    tamma_brain_protocol::client_accepts_optional_max_turns(eff_caps);
                let sealed_caps = tamma_brain_core::token::seal_capabilities(eff_caps);
                let owner = tamma_brain_core::store::RunOwner {
                    tenant: &ctx.tenant_id,
                    seat: &ctx.seat_id,
                    root_scope: scope,
                    is_root: true,
                };

                match &resp.decision {
                    InternalCellDecision::Execute(step) => {
                        let mut claims = RunClaims {
                            run_id,
                            tenant_id: ctx.tenant_id.clone(),
                            seat_id: ctx.seat_id.clone(),
                            device_id: ctx.device_id.clone(),
                            workflow_id: req.workflow_id.clone(),
                            workflow_version: resp.workflow_version.clone(),
                            pack_version: resp.pack_version.clone(),
                            stage_idx: 0,
                            step_seq: 1,
                            retry_count: 0,
                            loop_count: 0,
                            total_steps: 0,
                            flags: base_flags
                                | if is_v2 && step.extras.rework.is_some() {
                                    FLAG_REWORK_STEP
                                } else {
                                    0
                                },
                            prev_receipt_hash: genesis_hash(&run_id),
                            parent_run_id: None,
                            root_run_id: None,
                            depth: 0,
                            pending_children: Vec::new(),
                            pending_child_instances: Vec::new(),
                            pending_child_spawns: Vec::new(),
                            run_started_ms: now_ms,
                            issued_at_ms: now_ms,
                            expires_at_ms: 0,
                            issue,
                            pool: ctx.pool,
                            cell_id: Some(cell.cell_id.clone()),
                            cell: Some(CellCursor {
                                elsa_instance_id: resp.elsa_instance_id.clone(),
                                bookmark_token: resp.bookmark_token.clone(),
                                stage_id: step.stage_id.clone(),
                            }),
                            pending_wait: None,
                            user_decisions: Vec::new(),
                            optional_max_turns: opt_max_turns,
                            protocol_v3: is_v3,
                            ran_stages: 0,
                            tracks_ran: false,
                            continued_at_ms: owner_since,
                            sealed_capabilities: sealed_caps,
                        };
                        claims.expires_at_ms = self.expiry(&claims, now_ms);
                        tamma_brain_core::engine::require_current_run(&claims)?;
                        tamma_brain_core::engine::require_sealed_capabilities(
                            &claims,
                            merged_caps,
                        )?;
                        validate_step(step).map_err(map_uncertain_start_err)?;
                        if let Some(lack) = tamma_brain_protocol::step_lacks(
                            &step.extras,
                            &step.exact_calls,
                            Some(merged_caps),
                        ) {
                            return Err(CoreError::StepNeedsClientUpdate(match lack {
                                tamma_brain_protocol::StepLack::Capability(c) => Some(c),
                                tamma_brain_protocol::StepLack::UnknownParam { .. }
                                | tamma_brain_protocol::StepLack::UnknownCall { .. } => None,
                            }));
                        }
                        let head_token = self.kept(claims.clone())?;
                        match self
                            .positions
                            .head_commit_batch(owner, owner_since, &[(scope, head_token.as_str())])
                            .map_err(|_| unavailable())?
                        {
                            tamma_brain_core::store::HeadCommit::SeatErased => {
                                return Err(CoreError::Unauthorized("device has been revoked"));
                            }
                            tamma_brain_core::store::HeadCommit::Committed => {}
                            tamma_brain_core::store::HeadCommit::NewerExists(existing) => {
                                let existing_claims = self
                                    .engine
                                    .tokens()
                                    .open_unchecked_expiry(&existing.token)
                                    .map_err(|_| unavailable())?;
                                if existing_claims.device_id != ctx.device_id {
                                    return Ok(StartOutcome::OtherDevice {
                                        run_id: run_id.to_string(),
                                        is_new,
                                    });
                                }
                                return Err(CoreError::TokenReplaced);
                            }
                        }
                        let directive = self
                            .directive(&claims, step, now_ms)
                            .map_err(map_uncertain_start_err)?;
                        let run_token = self.engine.tokens().seal(&claims)?;
                        Ok(StartOutcome::Started {
                            response: Box::new(StartRunResponse {
                                run_context: bounded_context(resp.run_context.clone())
                                    .filter(|_| is_v2),
                                protocol_version: negotiated.into(),
                                run_id: run_id.to_string(),
                                pack_version: claims.pack_version.clone(),
                                workflow_version: claims.workflow_version.clone(),
                                run_token,
                                directive,
                                delivers_changes: resp.delivers_changes,
                            }),
                            is_new,
                        })
                    }
                    InternalCellDecision::AwaitHuman(_)
                    | InternalCellDecision::SpawnSubWorkflows { .. } => {
                        if !is_v2 {
                            return Err(CoreError::BadRequest(
                                "workflow requires protocol_version v2".into(),
                            ));
                        }
                        let claims = RunClaims {
                            run_id,
                            tenant_id: ctx.tenant_id.clone(),
                            seat_id: ctx.seat_id.clone(),
                            device_id: ctx.device_id.clone(),
                            workflow_id: req.workflow_id.clone(),
                            workflow_version: resp.workflow_version.clone(),
                            pack_version: resp.pack_version.clone(),
                            stage_idx: 0,
                            step_seq: 1,
                            retry_count: 0,
                            loop_count: 0,
                            total_steps: 0,
                            flags: base_flags,
                            prev_receipt_hash: genesis_hash(&run_id),
                            parent_run_id: None,
                            root_run_id: None,
                            depth: 0,
                            pending_children: Vec::new(),
                            pending_child_instances: Vec::new(),
                            pending_child_spawns: Vec::new(),
                            run_started_ms: now_ms,
                            issued_at_ms: now_ms,
                            expires_at_ms: 0,
                            issue,
                            pool: ctx.pool,
                            cell_id: Some(cell.cell_id.clone()),
                            cell: Some(CellCursor {
                                elsa_instance_id: resp.elsa_instance_id.clone(),
                                bookmark_token: resp.bookmark_token.clone(),
                                stage_id: "start".to_string(),
                            }),
                            pending_wait: None,
                            user_decisions: Vec::new(),
                            optional_max_turns: opt_max_turns,
                            protocol_v3: is_v3,
                            ran_stages: 0,
                            tracks_ran: false,
                            continued_at_ms: owner_since,
                            sealed_capabilities: sealed_caps,
                        };
                        tamma_brain_core::engine::require_current_run(&claims)?;
                        tamma_brain_core::engine::require_sealed_capabilities(
                            &claims,
                            merged_caps,
                        )?;
                        let adv = self
                            .apply_inner(claims, *resp, now_ms, false, false, false)
                            .map_err(map_uncertain_start_err)?;
                        crate::routes::refuse_lacking(
                            &adv.response,
                            &req.workflow_id,
                            merged_caps,
                        )?;
                        let adv_claims = self
                            .engine
                            .tokens()
                            .open_unchecked_expiry(&adv.response.run_token)?;
                        let mut batch_owned: Vec<([u8; 16], String)> = Vec::new();
                        batch_owned.push((scope, self.kept(adv_claims)?));
                        if let Decision::SpawnSubWorkflows(s) = &adv.response.decision {
                            for child in &s.children {
                                let child_claims = self
                                    .engine
                                    .tokens()
                                    .open_unchecked_expiry(&child.child_run_token)?;
                                let cscope = *child_claims.run_id.as_bytes();
                                batch_owned.push((cscope, self.kept(child_claims)?));
                            }
                        }
                        let batch_refs: Vec<([u8; 16], &str)> =
                            batch_owned.iter().map(|(s, t)| (*s, t.as_str())).collect();
                        match self
                            .positions
                            .head_commit_batch(owner, owner_since, &batch_refs)
                            .map_err(|_| unavailable())?
                        {
                            tamma_brain_core::store::HeadCommit::SeatErased => {
                                return Err(CoreError::Unauthorized("device has been revoked"));
                            }
                            tamma_brain_core::store::HeadCommit::Committed => {}
                            tamma_brain_core::store::HeadCommit::NewerExists(existing) => {
                                let existing_claims = self
                                    .engine
                                    .tokens()
                                    .open_unchecked_expiry(&existing.token)
                                    .map_err(|_| unavailable())?;
                                if existing_claims.device_id != ctx.device_id {
                                    return Ok(StartOutcome::OtherDevice {
                                        run_id: run_id.to_string(),
                                        is_new,
                                    });
                                }
                                return Err(CoreError::TokenReplaced);
                            }
                        }
                        Ok(StartOutcome::AlreadyAdvanced {
                            run_id: run_id.to_string(),
                            is_new,
                        })
                    }
                    _ => Ok(StartOutcome::Ended),
                }
            }
        }
    }

    /// The workflows a start from this client could pin, from the cell a
    /// start would go to. `probe` carries only the negotiated protocol and
    /// capabilities. A cell without the route lists nothing.
    pub async fn catalog(
        &self,
        ctx: &AuthContext,
        probe: &StartRunRequest,
        now_ms: u64,
    ) -> CoreResult<WorkflowCatalogResponse> {
        let negotiated = match probe.protocol_version.as_deref() {
            None | Some(PROTOCOL_VERSION) => PROTOCOL_VERSION,
            Some(PROTOCOL_VERSION_V2) => PROTOCOL_VERSION_V2,
            Some(PROTOCOL_VERSION_V3) => PROTOCOL_VERSION_V3,
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version must be 'v1', 'v2', or 'v3'".into(),
                ))
            }
        };
        check_capabilities(probe).map_err(|m| CoreError::BadRequest(m.into()))?;
        // Strict pool isolation, and the cell a start would pin.
        let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
        let body = InternalCellCatalogRequest {
            caller: caller(ctx),
            protocol_version: Some(negotiated.into()),
            capabilities: tamma_brain_protocol::known_capabilities(probe.capabilities.as_deref()),
        };
        match self
            .call::<_, CellCatalogWire>(
                &cell,
                ctx.pool,
                PATH_WORKFLOW_CATALOG,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await
        {
            Ok(resp) => public_catalog(resp, &cell.cell_id, negotiated),
            // An older cell image without the route lists nothing.
            Err(CoreError::NotFound(_) | CoreError::UnknownInstance) => {
                Ok(WorkflowCatalogResponse {
                    protocol_version: negotiated.into(),
                    pack_version: None,
                    workflows: Vec::new(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// `declared`: the capabilities in the request's headers.
    pub async fn advance(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &NextStepRequest,
        declared: &[String],
        now_ms: u64,
        stable_on: bool,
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
        let allow_rework_changed = claims.has_approval_changes()
            && claims.is_rework_step()
            && client_declares(Some(declared), CAPABILITY_APPROVAL_CHANGES);
        if allow_rework_changed {
            check_receipt_fields_for_rework(&claims.workflow_id, &req.stage_id, &req.receipt)
        } else {
            check_receipt_fields(&claims.workflow_id, &req.stage_id, &req.receipt)
        }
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
        receipt.assumptions = client_assumptions(req.receipt.assumptions.as_ref(), "next_step");
        let body = InternalCellNextStepRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            step_seq: req.step_seq,
            stage_id: req.stage_id.clone(),
            receipt,
            children,
            capabilities: capabilities_for_cell(&claims, declared),
            approval_changes: says_approval_changes(declared),
            owner_since: stable_on.then_some(claims.continued_at_ms),
        };
        let resp: CoreResult<InternalCellDirectiveResponse> = self
            .call(
                &cell,
                claims.pool,
                PATH_NEXT_STEP,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await;
        // The run had already ended (`409 instance_finished`): the receipt
        // gets that ending, never a proof built on it.
        let resp = match resp {
            Err(CoreError::InstanceFinished) => {
                return self.ended(ctx, &claims, now_ms, stable_on).await
            }
            // It may have ended too: the run's recorded ending, if it has one.
            Err(e) if left_for_another_cell(&e) => return self.recorded_ending_or(&claims, e),
            r => r?,
        };
        // An ending the cell made on its own: the run's one record, never
        // a proof built on this receipt.
        if cell_ended(&resp)? {
            return self.own_ending(claims, resp, now_ms, false);
        }
        let canonical =
            serde_json::to_vec(&req.receipt).map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut next = claims.clone();
        next.prev_receipt_hash = sha256(&[&claims.prev_receipt_hash, &canonical]);
        next.total_steps = claims.total_steps.saturating_add(1);
        next.step_seq = next_step_seq;
        next.clear_pending_children();
        next.issued_at_ms = now_ms;
        self.apply(next, resp, now_ms)
    }

    /// `declared` as for [`Self::advance`].
    pub async fn respond(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &RespondRequest,
        declared: &[String],
        now_ms: u64,
        stable_on: bool,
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
        // Tamma #803: a reason the client could not show the wait stands in
        // for the choice, never with one, an answer or a resume.
        if req.reason_code.is_some()
            && (req.choice.is_some() || req.answer.is_some() || req.resume_state.is_some())
        {
            return Err(CoreError::BadRequest(
                "reason_code is sent instead of choice, never with choice, answer or resume_state"
                    .into(),
            ));
        }
        if req.step_waits_for_person.is_some()
            && (req.resume_state.is_none() || claims.is_awaiting_human())
        {
            return Err(CoreError::BadRequest(
                "step_waits_for_person is sent with resume_state, at a step".into(),
            ));
        }
        let (wait_id, choice, expired) = if req.resume_state.is_some() {
            if req.wait_id.is_some() || req.choice.is_some() {
                return Err(CoreError::BadRequest(
                    "resume_state must not be combined with wait_id or choice".into(),
                ));
            }
            if claims.is_awaiting_human() {
                return self
                    .resume_at_wait(ctx, claims, req, declared, now_ms, stable_on)
                    .await;
            }
            // Never expire a suspended or interrupted run (e.g. while all
            // client agent accounts are waiting for usage limits to reset):
            // always forward `expired: false` so the cell resumes cleanly.
            (None, None, false)
        } else {
            if !claims.is_awaiting_human() {
                return Err(CoreError::Conflict("run is not awaiting human response"));
            }
            let Some(w) = req.wait_id.as_deref() else {
                return Err(CoreError::BadRequest(
                    "wait_id and choice are required when answering an active wait".into(),
                ));
            };
            let choice = match (req.choice.as_deref(), req.reason_code) {
                (Some(c), None) => Some(c),
                (None, Some(_)) => None,
                _ => {
                    return Err(CoreError::BadRequest(
                        "wait_id and choice are required when answering an active wait".into(),
                    ))
                }
            };
            if !is_valid_id(w) || choice.is_some_and(|c| !is_valid_id(c)) {
                return Err(CoreError::BadRequest("invalid wait_id or choice".into()));
            }
            // The person's alone. A cell from before engine 21, after a
            // rollback, would take any answer, so it is not asked.
            if choice.is_some()
                && req.answered_by != Some(AnsweredBy::User)
                && is_persons_wait(&claims, w)
            {
                return Err(CoreError::BadRequest(
                    tamma_brain_protocol::CELL_ERROR_APPROVAL_REQUIRES_USER.into(),
                ));
            }
            (Some(w.to_string()), choice.map(str::to_string), false)
        };
        // Checked on the raw answer before filtering, sanitising, or calling
        // the cell (Tamma #918).
        check_direction_answer(
            &claims.workflow_id,
            choice.as_deref(),
            req.answered_by,
            req.answer.as_deref(),
        )?;
        let (cell, cursor) = self.pinned_cell(&claims)?;
        let next_step_seq = claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        let held = (
            cursor.elsa_instance_id.clone(),
            cursor.bookmark_token.clone(),
        );
        let sent = capabilities_for_cell(&claims, declared);
        // Answers to requirements, triage and debug waits stay on the
        // computer; only the choice crosses (except a desktop-debug `retry`
        // carrying an exact direction document hash, Tamma #918).
        let answer = req
            .answer
            .as_deref()
            .filter(|a| answer_may_cross(&claims.workflow_id, choice.as_deref(), a))
            .map(|a| sanitize_text(a, L::MAX_ANSWER_CHARS));
        let body = InternalCellRespondRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            wait_id,
            choice,
            reason_code: req.reason_code,
            answer,
            answered_by: req.answered_by,
            resume_state: req.resume_state,
            step_waits_for_person: req.step_waits_for_person,
            expired,
            capabilities: sent.clone(),
            approval_changes: says_approval_changes(declared),
            owner_since: stable_on.then_some(claims.continued_at_ms),
        };
        let resp: CoreResult<InternalCellDirectiveResponse> = self
            .call(
                &cell,
                claims.pool,
                PATH_RESPOND,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await;
        // A run that has ended, with an ending the bridge does not replay
        // (`409 instance_finished`: a cancel, or a step's answer), or that
        // the cell is too old to read (`needs_newer_cell`, after a
        // rollback) or cannot read (`run_unreadable`): the run's recorded
        // ending, if it has one.
        let resp = match resp {
            Err(e @ (CoreError::InstanceFinished | CoreError::Conflict(_))) => {
                return self.recorded_ending_or(&claims, e)
            }
            Err(e) if left_for_another_cell(&e) => return self.recorded_ending_or(&claims, e),
            r => r?,
        };
        // A resume the cell answers with the step it was at, under the same
        // bookmark (`Execute`, or a `sub_flow` parent's spawn), re-emits that
        // step: the token stays at its step, on its chain, and the route
        // claims nothing. A receipt for that step can still answer it.
        let reemitted = req.resume_state.is_some()
            && (resp.elsa_instance_id.as_str(), resp.bookmark_token.as_str())
                == (held.0.as_str(), held.1.as_str())
            && matches!(
                resp.decision,
                InternalCellDecision::Execute(_) | InternalCellDecision::SpawnSubWorkflows { .. }
            );
        // A resume carries no answer, so it never moves the run's chain on.
        // The bridge answers one with anything else only when the run has
        // already moved without it. An ending the cell made itself (its
        // timer, the parked-run sweep: `is_own_ending`) is sealed once, from
        // the run's kept position. Any other replayed ending gets the run's
        // recorded ending, never a proof built on this old token. That is
        // usually the record a receipt or an answer claimed, but not always:
        // a routed flow can also end on the cell's side (`not_delivered`
        // from the sweep or a step's expiry, `undo_failed`, a timed-out wait
        // routed to another ending) and nothing records that here. It is not
        // sealed, since an answer may still be on its way, so it stays
        // `409 instance_finished` (Tamma #856). A run still alive at another
        // step moved on: ask again with the newest token.
        if req.resume_state.is_some() && !reemitted {
            if cell_ended(&resp)? {
                return self.own_ending(claims, resp, now_ms, false);
            }
            if is_ending(&resp.decision) {
                return self.recorded_ending(&claims);
            }
            if may_end_a_dispute(&claims, sent.as_deref()) {
                return self.moved_by_resume(claims, resp, now_ms);
            }
            return Err(CoreError::Conflict(
                "the run moved on; ask again with its newest token",
            ));
        }
        // A late answer to a wait the cell's timer ended, or to a run it
        // cancelled, gets that ending replayed: it goes through the run's
        // one claim, and never seals its own proof.
        if cell_ended(&resp)? {
            return self.own_ending(claims, resp, now_ms, false);
        }
        let mut next = claims;
        if !reemitted {
            next.step_seq = next_step_seq;
        }
        next.issued_at_ms = now_ms;
        next.flags &= !FLAG_AWAITING_HUMAN;
        self.apply(next, resp, now_ms)
    }

    /// Engine 22: this resume itself moved the run on, since its client no
    /// longer declares what the open dispute needed. The run's next step is
    /// the answer, claimed as an answer to the step it was at is; a resume
    /// brings no receipt, so the chain and the count stay. The route let
    /// only the newest token come this far.
    fn moved_by_resume(
        &self,
        mut next: RunClaims,
        resp: InternalCellDirectiveResponse,
        now_ms: u64,
    ) -> CoreResult<Advanced> {
        next.step_seq = next
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        next.issued_at_ms = now_ms;
        next.flags &= !FLAG_AWAITING_HUMAN;
        next.clear_pending_children();
        self.apply(next, resp, now_ms)
    }

    /// A resume with a wait's token. The run's recorded ending, if it has
    /// one, or one the cell now says it made ([`Self::left_the_wait`]).
    /// A run the cell cannot read or is too old for is refused by that name.
    /// Anything else is refused as ever: the wait is open, an answer may
    /// still be on its way, the cell is from before engine 21 and never says
    /// so (a run there learns its ending through its answer), or the cell
    /// cannot be asked or its answer cannot be read. Nothing is recorded
    /// then, and the next resume asks again.
    async fn resume_at_wait(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        req: &RespondRequest,
        declared: &[String],
        now_ms: u64,
        stable_on: bool,
    ) -> CoreResult<Advanced> {
        match self.recorded_ending(&claims) {
            Err(CoreError::InstanceFinished) => {}
            r => return r,
        }
        match self
            .left_the_wait(ctx, &claims, req, declared, now_ms, stable_on)
            .await
        {
            Ok(Some(ended)) => return Ok(ended),
            Ok(None) => {}
            // The cell cannot read the run, or is too old for it (after a
            // rollback): no answer could go through either.
            Err(e) if left_for_another_cell(&e) => return self.recorded_ending_or(&claims, e),
            // Out of service, down, or an answer that cannot be read.
            Err(
                e @ (CoreError::CellUnavailable { .. }
                | CoreError::SubflowUnavailable { .. }
                | CoreError::CellUpstream(_)
                | CoreError::UnknownCallType(_)),
            ) => tracing::warn!(
                endpoint = PATH_RESPOND,
                status = e.http_status(),
                "elsa cell could not answer a resume at a wait; refused as an open wait"
            ),
            // The gateway's own: its store, the token, the step limit.
            Err(e) => return Err(e),
        }
        // Another request may have recorded the ending meanwhile.
        match self.recorded_ending(&claims) {
            Err(CoreError::InstanceFinished) => {
                Err(CoreError::Conflict(tamma_brain_core::error::AWAITING_HUMAN))
            }
            r => r,
        }
    }

    /// Asks the cell whether the run left the wait it was at: how it ended,
    /// or, at a disputed refusal, the step this resume itself moved it to
    /// ([`Self::moved_by_resume`]). From engine 21 it answers
    /// any resume of a finished run with its ending, and one it says it made
    /// itself (`ended_by_cell`: the wait's timer, a cancel whose reply was
    /// lost) is sealed as the run's one record. `None` for any other answer,
    /// the cell's own refusals (`not_resumable`, ...) included, so an error
    /// is the cell's only if it could not answer, else the gateway's own.
    async fn left_the_wait(
        &self,
        ctx: &AuthContext,
        claims: &RunClaims,
        req: &RespondRequest,
        declared: &[String],
        now_ms: u64,
        stable_on: bool,
    ) -> CoreResult<Option<Advanced>> {
        let (cell, cursor) = self.pinned_cell(claims)?;
        let sent = capabilities_for_cell(claims, declared);
        let body = InternalCellRespondRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: cursor.elsa_instance_id,
            bookmark_token: cursor.bookmark_token,
            wait_id: None,
            choice: None,
            reason_code: None,
            answer: None,
            answered_by: None,
            resume_state: req.resume_state,
            step_waits_for_person: None,
            expired: false,
            capabilities: sent.clone(),
            approval_changes: says_approval_changes(declared),
            owner_since: stable_on.then_some(claims.continued_at_ms),
        };
        let resp: CoreResult<InternalCellDirectiveResponse> = self
            .call(
                &cell,
                claims.pool,
                PATH_RESPOND,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await;
        let resp = match resp {
            Err(e) if left_for_another_cell(&e) => return Err(e),
            Err(e @ CoreError::CellClientUpdateRequired) => return Err(e),
            Err(e) if e.http_status() < 500 && !matches!(e, CoreError::PoolMismatch) => {
                return Ok(None)
            }
            r => r?,
        };
        if !is_ending(&resp.decision) && may_end_a_dispute(claims, sent.as_deref()) {
            return self.moved_by_resume(claims.clone(), resp, now_ms).map(Some);
        }
        if resp.ended_by_cell.is_none() || !cell_ended(&resp)? {
            return Ok(None);
        }
        self.own_ending(claims.clone(), resp, now_ms, false)
            .map(Some)
    }

    pub async fn events(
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
        // Tamma engine 20 (#869): `history_incomplete` passes on unchanged,
        // on v2 and v1, whatever `events` holds: it is empty until the cell
        // replaces the unreadable list, then starts with a
        // `run.history_incomplete` event. No kind is filtered but v1's
        // `run.context` events. A cell before #869 answers an unreadable list
        // as an empty one with no flag.
        resp.run_context = bounded_context(resp.run_context.take()).filter(|_| claims.is_v2());
        if !claims.is_v2() {
            // v1 event shape: no origin, no context events.
            resp.events.retain(|e| !e.kind.starts_with("run.context"));
            resp.events.iter_mut().for_each(|e| e.origin = None);
        }
        resp.run_id = claims.run_id.to_string();
        resp.workflow_version = claims.workflow_version.clone();
        Ok(resp)
    }

    pub async fn evaluate(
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
                    assumptions: client_assumptions(i.assumptions.as_ref(), "evaluate"),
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
            receipt: req.receipt.clone().map(|mut r| {
                r.assumptions = client_assumptions(r.assumptions.as_ref(), "evaluate");
                r
            }),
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

    /// The seat's unfinished runs on every reachable cell of its pool: every
    /// one, or a retryable error. A run or child that does not decode or
    /// breaks the bounds is counted in `metrics` as it is dropped
    /// ([`ActiveDrops`]), and there is no list without it.
    pub async fn active(
        &self,
        ctx: &AuthContext,
        req: &ActiveRunsRequest,
        declared: &[String],
        now_ms: u64,
        metrics: &crate::metrics::Metrics,
    ) -> CoreResult<ActiveRunsResponse> {
        let can = ClientCan {
            disputes: client_declares(Some(declared), CAPABILITY_REFUSAL_DISPUTE),
            approval_changes: client_declares(Some(declared), CAPABILITY_APPROVAL_CHANGES),
        };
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
            approval_changes: says_approval_changes(declared),
        };
        // A seat's runs live on whichever cells of its pool it was pinned
        // to over time, so ask every reachable cell of that pool only.
        let cells = self.cells_of(ctx.pool);
        if cells.is_empty() {
            return Err(unavailable());
        }
        // Ask the cells concurrently; each call has the cell timeout. The
        // answer's size and repeated keys are checked whole, as for any
        // call; then each run decodes on its own ([`decode_active_runs`]).
        let body = &body;
        // Each answer's drops are counted in its own call, so the count
        // holds when another cell's call fails the request.
        let answers = futures_util::future::join_all(cells.iter().map(|cell| async move {
            let (buf, status) = self
                .call_body(cell, ctx.pool, PATH_ACTIVE, &ctx.tenant_id, body, now_ms)
                .await?;
            let mut drops = ActiveDrops::new(cell, metrics);
            let runs = decode_active_runs(cell, status, &buf, &mut drops).map(|runs| {
                runs.into_iter()
                    .filter_map(|run| public_active_run(run, &self.engine, can, &mut drops))
                    .collect::<Vec<_>>()
            });
            // A cut list names 50 runs; with one twice, it lost another.
            let distinct = |runs: &Vec<ActiveRun>| {
                let ids: std::collections::HashSet<_> = runs.iter().map(|r| &r.run_id).collect();
                ids.len()
            };
            let short = runs
                .as_ref()
                .is_ok_and(|r| drops.cut && distinct(r) < L::MAX_ACTIVE_RUNS);
            let (incomplete, cut) = (drops.incomplete || short, drops.cut);
            drops.finish();
            runs.map(|runs| (runs, incomplete, cut))
        }))
        .await;
        let mut runs = Vec::new();
        let (mut incomplete, mut more) = (false, false);
        for answer in answers {
            match answer {
                Ok((r, i, cut)) => {
                    runs.extend(r);
                    incomplete |= i;
                    more |= cut;
                }
                // A cell without the route yet cannot say what it has.
                Err(CoreError::NotFound(_)) => incomplete = true,
                Err(e) => return Err(e),
            }
        }
        runs.sort_by_key(|r| std::cmp::Reverse(r.updated_at_ms));
        // The cells of a pool can be on one database, and then each reports
        // every run.
        let mut seen = std::collections::HashSet::new();
        runs.retain(|r: &ActiveRun| seen.insert(r.run_id.clone()));
        more |= runs.len() > L::MAX_ACTIVE_RUNS;
        // An incomplete answer fails. Only a full list may say `more`, and
        // the list of one thread never does.
        if incomplete || (more && req.thread_id.is_some()) {
            return Err(unavailable());
        }
        runs.truncate(L::MAX_ACTIVE_RUNS);
        Ok(ActiveRunsResponse {
            protocol_version: PROTOCOL_VERSION_V2.into(),
            runs,
            more,
        })
    }

    /// The cells of `pool` that can be asked. The cells of a pool share its
    /// database, so the others see the runs an offline one was running. A
    /// cell with a database of its own must not be set offline while it has
    /// open runs: they would be missing from these answers.
    fn cells_of(&self, pool: CellPool) -> Vec<CellInfo> {
        self.cells
            .list_pool(pool)
            .into_iter()
            .filter(|c| c.status != CellStatus::Offline)
            .collect()
    }

    /// Every open run of the seat, the longest waiting first. All or
    /// nothing: a person must not take a run the gateway could not see for
    /// one that is over.
    pub async fn open_runs(
        &self,
        ctx: &AuthContext,
        after: Option<OpenRunsAfter>,
        declared: &[String],
        now_ms: u64,
        metrics: &crate::metrics::Metrics,
    ) -> CoreResult<OpenRunsResponse> {
        let body = InternalCellOpenRunsRequest {
            caller: caller(ctx),
            after,
            approval_changes: says_approval_changes(declared),
        };
        let cells = self.cells_of(ctx.pool);
        if cells.is_empty() {
            return Err(unavailable());
        }
        let body = &body;
        let answers = futures_util::future::join_all(cells.iter().map(|cell| async move {
            let answer: CoreResult<InternalOpenRunsResponse> = self
                .call(cell, ctx.pool, PATH_OPEN, &ctx.tenant_id, body, now_ms)
                .await;
            match answer {
                // A cell from before the route cannot say what it has.
                Err(CoreError::NotFound(_)) => Err(unavailable()),
                r => r,
            }
        }))
        .await;
        let mut runs = Vec::new();
        let (mut more, mut incomplete) = (false, false);
        for answer in answers {
            let answer = answer?;
            more |= answer.more;
            for run in answer.runs {
                match public_open_run(run) {
                    Some(run) => runs.push(run),
                    None => {
                        incomplete = true;
                        metrics.active_runs_dropped(1);
                        tracing::warn!(endpoint = PATH_OPEN, "elsa cell open run dropped");
                    }
                }
            }
        }
        runs.sort_by(|a, b| (a.waiting_since_ms, &a.run_id).cmp(&(b.waiting_since_ms, &b.run_id)));
        let mut seen = std::collections::HashSet::new();
        runs.retain(|r| seen.insert(r.run_id.clone()));
        more |= runs.len() > L::MAX_OPEN_RUNS;
        runs.truncate(L::MAX_OPEN_RUNS);
        // `after` is the last run of a page, so a page without one is the
        // last: a client must not ask for the same page for ever.
        more &= !runs.is_empty();
        Ok(OpenRunsResponse {
            protocol_version: PROTOCOL_VERSION_V2.into(),
            runs,
            more,
            incomplete,
        })
    }

    /// Cancels a root run of the seat by its id. Nothing is sealed here: a
    /// client with the run's token gets the ending and its proof when it
    /// asks, as after any cancel it did not make itself.
    pub async fn cancel_open_run(
        &self,
        ctx: &AuthContext,
        run_id: Uuid,
        now_ms: u64,
    ) -> CoreResult<CancelOpenRunResponse> {
        let body = InternalCellCancelRequest {
            run_id: run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: None,
            owner_since: None,
        };
        let cells = self.cells_of(ctx.pool);
        if cells.is_empty() {
            return Err(unavailable());
        }
        // The first cell that can end the run answers. "Unknown" needs all of
        // them. A cell may be too old for a run that the next one can end. If
        // that one is down, trying again can help; if not, the refusal says why.
        let (mut refused, mut failed) = (None, None);
        for cell in &cells {
            let answer: CoreResult<InternalCellDirectiveResponse> = self
                .call(cell, ctx.pool, PATH_CANCEL, &ctx.tenant_id, &body, now_ms)
                .await;
            let (mut open, mut done) = (Vec::new(), Vec::new());
            let (mut ended, mut ended_code) = (None, None);
            let outcome = match answer {
                Ok(r) if !is_ending(&r.decision) => {
                    return Err(upstream("cell cancel must return a terminal directive"))
                }
                Ok(r) => {
                    done = action_keys(&r.done_actions);
                    if let InternalCellDecision::Halt(h) = &r.decision {
                        open = action_keys(&h.open_actions);
                    }
                    match &r.decision {
                        InternalCellDecision::Halt(h) if h.code == HaltCode::Cancelled => {
                            CancelOpenRunOutcome::Cancelled
                        }
                        other => {
                            (ended, ended_code) = how_it_ended(other);
                            CancelOpenRunOutcome::AlreadyEnded
                        }
                    }
                }
                Err(CoreError::InstanceFinished) => CancelOpenRunOutcome::AlreadyEnded,
                Err(CoreError::UnknownInstance) => continue,
                // A cell from before the call wants the instance.
                Err(CoreError::BadRequest(_) | CoreError::NotFound(_)) => {
                    failed = Some(unavailable());
                    continue;
                }
                // The run is there, and this cell leaves it.
                Err(e) if matches!(e, CoreError::Conflict(_)) || left_for_another_cell(&e) => {
                    refused.get_or_insert(e);
                    continue;
                }
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            };
            return Ok(CancelOpenRunResponse {
                protocol_version: PROTOCOL_VERSION_V2.into(),
                run_id: run_id.to_string(),
                outcome,
                ended,
                ended_code,
                done_actions: done,
                open_actions: open,
            });
        }
        Err(failed.or(refused).unwrap_or(CoreError::UnknownInstance))
    }

    /// Whether `claims` is of a token the run left behind when it went on
    /// under a new one.
    pub fn require_not_replaced(&self, claims: &RunClaims) -> CoreResult<()> {
        let head = self.positions.head(claims.run_id.as_bytes());
        match head.map_err(|_| store_retry())? {
            Some(h) if claims.continued_at_ms < h.since_ms => Err(CoreError::TokenReplaced),
            _ => Ok(()),
        }
    }

    /// Notes what a client was given, so that the run, and each child of
    /// this answer, can go on when the answer is lost. Before the answer is
    /// recorded or sent. `false` when the run went on under a new token while
    /// this call was with the cell: the answer is recorded, since the run is
    /// there now, but it is not this client's any more.
    pub fn note_heads(&self, run_token: &str, children: &[SubWorkflowSpawn]) -> CoreResult<bool> {
        let mut own = true;
        let children = children.iter().map(|c| c.child_run_token.as_str());
        for (i, sealed) in std::iter::once(run_token).chain(children).enumerate() {
            let claims = self.engine.tokens().open_unchecked_expiry(sealed)?;
            if !claims.is_terminal() {
                let (scope, since_ms) = (*claims.run_id.as_bytes(), claims.continued_at_ms);
                let (tenant, seat, root_scope, is_root) = (
                    claims.tenant_id.clone(),
                    claims.seat_id.clone(),
                    *claims.root_run_id().as_bytes(),
                    claims.parent_run_id.is_none(),
                );
                let owner = tamma_brain_core::store::RunOwner {
                    tenant: &tenant,
                    seat: &seat,
                    root_scope,
                    is_root,
                };
                let noted = self
                    .positions
                    .head_note_for_seat(&scope, &self.kept(claims)?, since_ms, owner)
                    .map_err(|_| store_retry())?;
                own &= noted || i > 0;
            }
        }
        Ok(own)
    }

    /// The unfinished runs below `claims` that got no token with it: their
    /// older ones stop as well, and each goes on by its own id.
    fn replace_below(
        &self,
        claims: &RunClaims,
        given: &[Uuid],
        since_ms: u64,
        depth: u8,
    ) -> CoreResult<()> {
        for id in &claims.pending_children {
            let scope = id.as_bytes();
            let head = self.positions.head(scope).map_err(|_| store_retry())?;
            let Some(head) = head.filter(|_| !given.contains(id)) else {
                continue;
            };
            let since_ms = since_ms.max(head.since_ms.saturating_add(1));
            let owner = tamma_brain_core::store::RunOwner {
                tenant: &claims.tenant_id,
                seat: &claims.seat_id,
                root_scope: *claims.root_run_id().as_bytes(),
                is_root: false,
            };
            self.positions
                .head_raise_for_seat(scope, since_ms, owner)
                .map_err(|_| store_retry())?;
            if depth < L::MAX_WORKFLOW_DEPTH {
                let child = self.engine.tokens().open_unchecked_expiry(&head.token)?;
                self.replace_below(&child, given, since_ms, depth + 1)?;
            }
        }
        Ok(())
    }

    /// `claims` sealed to be kept: without the request, which only a run on
    /// Lite needs in its token.
    fn kept(&self, mut claims: RunClaims) -> CoreResult<String> {
        claims.issue = CompactIssue::default();
        self.engine.tokens().seal(&claims)
    }

    /// Read-only lookup of the sealed claims for a `continue` call from the
    /// gateway's stored run head, so callers can inspect the pinned cell or
    /// flow/root metadata before waiting or calling the cell. Returns `None`
    /// if the run is already terminal, unknown, or unreadable.
    pub fn continue_claims(&self, ctx: &AuthContext, run_id: Uuid) -> Option<RunClaims> {
        let scope = *run_id.as_bytes();
        if self.positions.terminal(&scope).ok().flatten().is_some() {
            return None;
        }
        let head = self.positions.head(&scope).ok()??;
        self.engine.open_for_seat(ctx, &head.token).ok()
    }

    /// Read-only lookup of the cell id a `continue` call is pinned to, so a
    /// closed-pool wait can wait for that run's own cell before consuming
    /// `continue_limiter`. Returns `None` if the run is already terminal,
    /// unknown, or unreadable (leaving `continue_run` to handle it normally).
    pub fn continue_pinned_cell(&self, ctx: &AuthContext, run_id: Uuid) -> Option<String> {
        self.continue_claims(ctx, run_id).and_then(|c| c.cell_id)
    }

    /// The seat goes on with a run, root or child, under a new token: at the
    /// step, question or children the cell says it is at. The run does not
    /// move. From here on every older token of it is refused, and with it
    /// those of the children in the answer.
    pub async fn continue_run(
        &self,
        ctx: &AuthContext,
        run_id: Uuid,
        declared: &[String],
        now_ms: u64,
        stable_on: bool,
    ) -> CoreResult<ContinueRunResponse> {
        let scope = *run_id.as_bytes();
        if let Some(record) = self.positions.terminal(&scope).map_err(|_| store_retry())? {
            let ended = stored_answer(record)?.response;
            self.engine.open_for_seat(ctx, &ended.run_token)?;
            return Ok(already_ended(
                run_id,
                tamma_brain_core::run_events::how_it_ended(&ended.decision),
            ));
        }
        let head = self.positions.head(&scope).map_err(|_| store_retry())?;
        if !stable_on {
            let head = head.ok_or(CoreError::UnknownInstance)?;
            let mut claims = self.engine.open_for_seat(ctx, &head.token)?;
            tamma_brain_core::engine::require_current_run(&claims)?;
            tamma_brain_core::engine::require_sealed_capabilities(&claims, declared)?;
            let (cell, cursor) = self.pinned_cell(&claims)?;
            let body = InternalCellContinueRequest {
                run_id: run_id.to_string(),
                caller: caller(ctx),
                elsa_instance_id: Some(cursor.elsa_instance_id.clone()),
                approval_changes: says_approval_changes(declared),
                start_device: None,
                owner_since: None,
            };
            let resp: CoreResult<InternalCellDirectiveResponse> = self
                .call(
                    &cell,
                    claims.pool,
                    PATH_CONTINUE,
                    &ctx.tenant_id,
                    &body,
                    now_ms,
                )
                .await;
            let resp = match resp {
                Err(CoreError::NotFound(_)) => return Err(unavailable()),
                Err(CoreError::InstanceFinished) => return Ok(already_ended(run_id, (None, None))),
                Err(CoreError::UnknownInstance) => {
                    let _ = self.positions.head_drop(&scope);
                    return Err(CoreError::UnknownInstance);
                }
                r => r?,
            };
            if is_ending(&resp.decision) {
                return Ok(already_ended(run_id, how_it_ended(&resp.decision)));
            }
            let here = bookmark_tag(&resp.bookmark_token);
            let mark = self
                .positions
                .run_mark(&scope, now_ms)
                .map_err(|_| store_retry())?;
            let mut unrecorded = None;
            match (mark.position, mark.high_water) {
                (Some(p), _) => {
                    claims.step_seq = p.step_seq;
                    claims.prev_receipt_hash = p.prev_receipt_hash;
                    claims.total_steps = p.total_steps;
                    claims.run_started_ms = p.run_started_ms;
                    if p.bookmark != here {
                        unrecorded = Some(p.step_seq);
                    }
                }
                (None, None) => {
                    if bookmark_tag(&cursor.bookmark_token) != here {
                        unrecorded = Some(claims.step_seq);
                    }
                }
                (None, Some(_)) => return Err(store_retry()),
            }
            if unrecorded.is_some() {
                claims.prev_receipt_hash =
                    sha256(&[&claims.prev_receipt_hash, b"\0continued\0", &here]);
                claims.total_steps = claims.total_steps.saturating_add(1);
                claims.step_seq = claims
                    .step_seq
                    .checked_add(1)
                    .ok_or(CoreError::Conflict("step sequence limit reached"))?;
                claims.clear_pending_children();
            }
            claims.device_id = ctx.device_id.clone();
            claims.flags &= !FLAG_AWAITING_HUMAN;
            let workflow_id = claims.workflow_id.clone();
            let mut since_ms = now_ms
                .max(head.since_ms.saturating_add(1))
                .max(claims.continued_at_ms.saturating_add(1));
            claims.issued_at_ms = now_ms;
            claims.continued_at_ms = since_ms;
            let at = |claims| self.apply_inner(claims, resp.clone(), now_ms, false, true, true);
            let mut next = at(claims.clone())?.response;
            if let Decision::SpawnSubWorkflows(s) = &next.decision {
                let mut newest = 0;
                for c in &s.children {
                    let id = Uuid::parse_str(&c.child_run_id)
                        .map_err(|e| CoreError::Internal(format!("child run id: {e}")))?;
                    let head = self.positions.head(id.as_bytes());
                    newest = newest.max(head.map_err(|_| store_retry())?.map_or(0, |h| h.since_ms));
                }
                if newest >= since_ms {
                    since_ms = newest.saturating_add(1);
                    claims.continued_at_ms = since_ms;
                    next = at(claims)?.response;
                }
            }
            crate::routes::refuse_lacking(&next, &workflow_id, declared)?;
            let now_at = self
                .engine
                .tokens()
                .open_unchecked_expiry(&next.run_token)?;
            if let Some(step_seq) = unrecorded {
                let position = RunPosition {
                    answered: step_seq,
                    step_seq: now_at.step_seq,
                    prev_receipt_hash: now_at.prev_receipt_hash,
                    total_steps: now_at.total_steps,
                    run_started_ms: now_at.run_started_ms,
                    bookmark: here,
                };
                let key = IdemKey {
                    scope,
                    step_seq,
                    op: Op::Respond,
                };
                let fingerprint = sha256(&[b"continued\0", &here]);
                let write = PositionWrite::Set(&position);
                let owner = tamma_brain_core::store::RunOwner {
                    tenant: &ctx.tenant_id,
                    seat: &ctx.seat_id,
                    root_scope: *now_at.root_run_id().as_bytes(),
                    is_root: now_at.parent_run_id.is_none(),
                };
                match self.positions.store_at_for_seat(
                    key,
                    fingerprint,
                    Arc::from(&b"{}"[..]),
                    write,
                    owner,
                    now_ms,
                ) {
                    IdemOutcome::Miss => {}
                    IdemOutcome::SeatErased => {
                        return Err(CoreError::Unauthorized("device has been revoked"))
                    }
                    _ => return Err(store_retry()),
                }
            }
            let renew = |claims: RunClaims| {
                let scope = *claims.run_id.as_bytes();
                let (tenant, seat, root_scope, is_root) = (
                    claims.tenant_id.clone(),
                    claims.seat_id.clone(),
                    *claims.root_run_id().as_bytes(),
                    claims.parent_run_id.is_none(),
                );
                let owner = tamma_brain_core::store::RunOwner {
                    tenant: &tenant,
                    seat: &seat,
                    root_scope,
                    is_root,
                };
                let token = self.kept(claims)?;
                match self
                    .positions
                    .head_renew_for_seat(&scope, &token, since_ms, owner)
                {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(CoreError::TokenReplaced),
                    Err(_) => Err(store_retry()),
                }
            };
            let parent = now_at.clone();
            renew(now_at)?;
            let mut given = Vec::new();
            if let Decision::SpawnSubWorkflows(s) = &next.decision {
                for child in &s.children {
                    let child = self
                        .engine
                        .tokens()
                        .open_unchecked_expiry(&child.child_run_token)?;
                    given.push(child.run_id);
                    renew(child)?;
                }
            }
            self.replace_below(&parent, &given, since_ms, parent.depth)?;
            if let Decision::SpawnSubWorkflows(s) = &mut next.decision {
                self.give_proofs(&parent, s)?;
            }
            return Ok(ContinueRunResponse {
                protocol_version: PROTOCOL_VERSION_V2.into(),
                run_id: run_id.to_string(),
                outcome: ContinueRunOutcome::Continued,
                next: Some(Box::new(next)),
                ended: None,
                ended_code: None,
            });
        }

        // Stable-starts mode: cell enforces ownership (`start_device`, `owner_since`)
        // and supports continuing by `run_id` even when Redis has no head.
        let (cell, existing_claims, existing_cursor, req_owner_since) = match head {
            Some(h) => {
                // An unreadable/corrupt stored head is a transient store/key error (503),
                // never a false 404 unknown_instance.
                let claims = self
                    .engine
                    .tokens()
                    .open_unchecked_expiry(&h.token)
                    .map_err(|_| store_retry())?;
                if claims.pool != ctx.pool
                    || claims.tenant_id != ctx.tenant_id
                    || claims.seat_id != ctx.seat_id
                {
                    return Err(CoreError::UnknownInstance);
                }
                tamma_brain_core::engine::require_current_run(&claims)?;
                tamma_brain_core::engine::require_sealed_capabilities(&claims, declared)?;
                let (cell, cursor) = self.pinned_cell(&claims)?;
                let req_since = h.since_ms.max(claims.continued_at_ms);
                (cell, Some(claims), Some(cursor), Some(req_since))
            }
            None => {
                let cell = self.cells.assign_tenant(ctx.pool, &ctx.tenant_id)?;
                (cell, None, None, None)
            }
        };
        let body = InternalCellContinueRequest {
            run_id: run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: existing_cursor.as_ref().map(|c| c.elsa_instance_id.clone()),
            approval_changes: says_approval_changes(declared),
            start_device: Some(start_device_tag(&ctx.device_id)),
            owner_since: req_owner_since,
        };
        let resp: CoreResult<InternalCellDirectiveResponse> = self
            .call(
                &cell,
                ctx.pool,
                PATH_CONTINUE,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await;
        let resp = match resp {
            Err(CoreError::NotFound(_)) => return Err(unavailable()),
            Err(CoreError::InstanceFinished) => return Ok(already_ended(run_id, (None, None))),
            Err(CoreError::UnknownInstance) => {
                let _ = self.positions.head_drop(&scope);
                return Err(CoreError::UnknownInstance);
            }
            r => r?,
        };
        if is_ending(&resp.decision) {
            return Ok(already_ended(run_id, how_it_ended(&resp.decision)));
        }
        validate_envelope(&resp)?;
        let (Some(since_ms), Some(capabilities), Some(protocol_version)) = (
            resp.owner_since,
            resp.capabilities.as_ref(),
            resp.protocol_version.as_deref(),
        ) else {
            tracing::warn!(
                cell_id = %cell.cell_id,
                endpoint = PATH_CONTINUE,
                "elsa cell continue response missing required ownership metadata"
            );
            return Err(unavailable());
        };

        let here = bookmark_tag(&resp.bookmark_token);
        let mut unrecorded = None;
        let claims = match (existing_claims, existing_cursor) {
            (Some(mut claims), Some(cursor)) => {
                let mark = self
                    .positions
                    .run_mark(&scope, now_ms)
                    .map_err(|_| store_retry())?;
                match (mark.position, mark.high_water) {
                    (Some(p), _) => {
                        claims.step_seq = p.step_seq;
                        claims.prev_receipt_hash = p.prev_receipt_hash;
                        claims.total_steps = p.total_steps;
                        claims.run_started_ms = p.run_started_ms;
                        if p.bookmark != here {
                            unrecorded = Some(p.step_seq);
                        }
                    }
                    (None, None) => {
                        if bookmark_tag(&cursor.bookmark_token) != here {
                            unrecorded = Some(claims.step_seq);
                        }
                    }
                    (None, Some(_)) => return Err(store_retry()),
                }
                if unrecorded.is_some() {
                    claims.prev_receipt_hash =
                        sha256(&[&claims.prev_receipt_hash, b"\0continued\0", &here]);
                    claims.total_steps = claims.total_steps.saturating_add(1);
                    claims.step_seq = claims
                        .step_seq
                        .checked_add(1)
                        .ok_or(CoreError::Conflict("step sequence limit reached"))?;
                    claims.clear_pending_children();
                }
                claims.device_id = ctx.device_id.clone();
                claims.flags &= !FLAG_AWAITING_HUMAN;
                claims.issued_at_ms = now_ms;
                claims.continued_at_ms = since_ms;
                claims
            }
            _ => {
                // Headless continue (e.g. after Redis flush): reconstruct claims
                // from the cell's authoritative directive and ownership metadata.
                let (is_v2, is_v3) = match protocol_version {
                    PROTOCOL_VERSION => (false, false),
                    PROTOCOL_VERSION_V2 => (true, false),
                    PROTOCOL_VERSION_V3 => (true, true),
                    _ => return Err(unavailable()),
                };
                let eff_caps = Some(capabilities.as_slice());
                let workflow_id = resp
                    .workflow_version
                    .split('@')
                    .next()
                    .filter(|s| !s.is_empty() && is_valid_id(s))
                    .unwrap_or("continued")
                    .to_string();
                let rebuilt = RunClaims {
                    run_id,
                    tenant_id: ctx.tenant_id.clone(),
                    seat_id: ctx.seat_id.clone(),
                    device_id: ctx.device_id.clone(),
                    workflow_id,
                    workflow_version: resp.workflow_version.clone(),
                    pack_version: resp.pack_version.clone(),
                    stage_idx: 0,
                    step_seq: 1,
                    retry_count: 0,
                    loop_count: 0,
                    total_steps: 0,
                    flags: if is_v2 {
                        FLAG_PROTOCOL_V2
                            | if resp.approval_changes == Some(true) {
                                FLAG_APPROVAL_CHANGES
                            } else {
                                0
                            }
                    } else {
                        0
                    },
                    prev_receipt_hash: genesis_hash(&run_id),
                    parent_run_id: None,
                    root_run_id: None,
                    depth: 0,
                    pending_children: Vec::new(),
                    pending_child_instances: Vec::new(),
                    pending_child_spawns: Vec::new(),
                    run_started_ms: now_ms,
                    issued_at_ms: now_ms,
                    expires_at_ms: 0,
                    issue: CompactIssue::default(),
                    pool: ctx.pool,
                    cell_id: Some(cell.cell_id.clone()),
                    cell: Some(CellCursor {
                        elsa_instance_id: resp.elsa_instance_id.clone(),
                        bookmark_token: resp.bookmark_token.clone(),
                        stage_id: "continued".to_string(),
                    }),
                    pending_wait: None,
                    user_decisions: Vec::new(),
                    optional_max_turns: tamma_brain_protocol::client_accepts_optional_max_turns(
                        eff_caps,
                    ),
                    protocol_v3: is_v3,
                    ran_stages: 0,
                    tracks_ran: false,
                    continued_at_ms: since_ms,
                    sealed_capabilities: tamma_brain_core::token::seal_capabilities(eff_caps),
                };
                tamma_brain_core::engine::require_current_run(&rebuilt)?;
                tamma_brain_core::engine::require_sealed_capabilities(&rebuilt, declared)?;
                rebuilt
            }
        };
        let workflow_id = claims.workflow_id.clone();
        let mut next = self
            .apply_inner(claims, resp, now_ms, false, true, true)?
            .response;
        crate::routes::refuse_lacking(&next, &workflow_id, declared)?;

        let now_at = self
            .engine
            .tokens()
            .open_unchecked_expiry(&next.run_token)?;
        if let Some(step_seq) = unrecorded {
            let position = RunPosition {
                answered: step_seq,
                step_seq: now_at.step_seq,
                prev_receipt_hash: now_at.prev_receipt_hash,
                total_steps: now_at.total_steps,
                run_started_ms: now_at.run_started_ms,
                bookmark: here,
            };
            let key = IdemKey {
                scope,
                step_seq,
                op: Op::Respond,
            };
            let fingerprint = sha256(&[b"continued\0", &here]);
            let write = PositionWrite::Set(&position);
            let owner = tamma_brain_core::store::RunOwner {
                tenant: &ctx.tenant_id,
                seat: &ctx.seat_id,
                root_scope: *now_at.root_run_id().as_bytes(),
                is_root: now_at.parent_run_id.is_none(),
            };
            match self.positions.store_at_for_seat(
                key,
                fingerprint,
                Arc::from(&b"{}"[..]),
                write,
                owner,
                now_ms,
            ) {
                IdemOutcome::Miss => {}
                IdemOutcome::SeatErased => {
                    return Err(CoreError::Unauthorized("device has been revoked"))
                }
                _ => return Err(store_retry()),
            }
        }
        let parent = now_at.clone();
        let owner = tamma_brain_core::store::RunOwner {
            tenant: &ctx.tenant_id,
            seat: &ctx.seat_id,
            root_scope: *parent.root_run_id().as_bytes(),
            is_root: parent.parent_run_id.is_none(),
        };
        let mut batch_owned: Vec<([u8; 16], String)> = Vec::new();
        batch_owned.push((*parent.run_id.as_bytes(), self.kept(now_at)?));
        let mut given = Vec::new();
        if let Decision::SpawnSubWorkflows(s) = &next.decision {
            for child in &s.children {
                let child = self
                    .engine
                    .tokens()
                    .open_unchecked_expiry(&child.child_run_token)?;
                given.push(child.run_id);
                batch_owned.push((*child.run_id.as_bytes(), self.kept(child)?));
            }
        }
        let batch_refs: Vec<([u8; 16], &str)> =
            batch_owned.iter().map(|(s, t)| (*s, t.as_str())).collect();
        match self
            .positions
            .head_commit_batch(owner, since_ms, &batch_refs)
            .map_err(|_| store_retry())?
        {
            tamma_brain_core::store::HeadCommit::Committed => {}
            tamma_brain_core::store::HeadCommit::NewerExists(_) => {
                return Err(CoreError::TokenReplaced);
            }
            tamma_brain_core::store::HeadCommit::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"));
            }
        }
        self.replace_below(&parent, &given, since_ms, parent.depth)?;
        if let Decision::SpawnSubWorkflows(s) = &mut next.decision {
            self.give_proofs(&parent, s)?;
        }
        Ok(ContinueRunResponse {
            protocol_version: PROTOCOL_VERSION_V2.into(),
            run_id: run_id.to_string(),
            outcome: ContinueRunOutcome::Continued,
            next: Some(Box::new(next)),
            ended: None,
            ended_code: None,
        })
    }

    /// The completion proofs of the children `parent` waits for that ended:
    /// its computer lost them with the answers they came in, and the parent
    /// cannot take the results in without them. A record that cannot be read,
    /// or is not of that child, gives none and does not keep the parent.
    fn give_proofs(&self, parent: &RunClaims, spawn: &mut SpawnSubWorkflows) -> CoreResult<()> {
        for id in &parent.pending_children {
            let record = self.positions.terminal(id.as_bytes());
            let Some(record) = record.map_err(|_| store_retry())? else {
                continue;
            };
            let opened = stored_answer(record).and_then(|a| {
                let proof = a.response.run_token;
                let ended = self.engine.tokens().open_unchecked_expiry(&proof)?;
                Ok((proof, ended))
            });
            let Some((proof, ended)) = opened.ok().filter(|(_, e)| ended_part_of(parent, *id, e))
            else {
                tracing::warn!(
                    "continue: a part's end cannot be read; the parent goes on without its proof"
                );
                continue;
            };
            let child_run_id = id.to_string();
            spawn.children.retain(|c| c.child_run_id != child_run_id);
            let states = spawn.child_states.get_or_insert_with(Vec::new);
            let at = states.iter().position(|s| s.child_run_id == child_run_id);
            let at = at.unwrap_or_else(|| {
                states.push(ChildState::new(child_run_id, ChildRunState::Ended, None));
                states.len() - 1
            });
            states[at].state = ChildRunState::Ended;
            states[at].outcome = Some(tamma_brain_core::engine::ended_as(&ended));
            states[at].completion_proof = Some(proof);
        }
        Ok(())
    }

    pub async fn cancel(
        &self,
        ctx: &AuthContext,
        claims: RunClaims,
        now_ms: u64,
        stable_on: bool,
    ) -> CoreResult<Advanced> {
        if claims.is_terminal() {
            return Err(CoreError::InstanceFinished);
        }
        // Root and child runs alike: a child's token is pinned to the child's
        // own cell and instance, and the cell checks the owner (Tamma #633).
        let (cell, cursor) = self.pinned_cell(&claims)?;
        // Refused before the cell is asked: an ending needs a next step.
        claims
            .step_seq
            .checked_add(1)
            .ok_or(CoreError::Conflict("step sequence limit reached"))?;
        let body = InternalCellCancelRequest {
            run_id: claims.run_id.to_string(),
            caller: caller(ctx),
            elsa_instance_id: Some(cursor.elsa_instance_id),
            owner_since: stable_on.then_some(claims.continued_at_ms),
        };
        let resp: CoreResult<InternalCellDirectiveResponse> = self
            .call(
                &cell,
                claims.pool,
                PATH_CANCEL,
                &ctx.tenant_id,
                &body,
                now_ms,
            )
            .await;
        let resp = match resp {
            // Of the conflicts only `409 instance_finished` says that the run
            // has ended; it goes to the client as it is. After any other the
            // run is still open, and the client must know that its cancel did
            // not happen: the run's recorded ending, if it has one, else the
            // cell's refusal. The cells up to engine 22 give a cancel one
            // conflict, `needs_newer_cell` (after a rollback), and answer a
            // finished run with its ending. Tamma #888's cancels a run it
            // cannot read.
            Err(e @ (CoreError::Conflict(_) | CoreError::NotAvailable(_))) => {
                return self.recorded_ending_or(&claims, e)
            }
            Err(e) if left_for_another_cell(&e) => return self.recorded_ending_or(&claims, e),
            r => r?,
        };
        // The cell answers with how the run ended: `halt (cancelled)` when this
        // call ended it, or its earlier outcome when it had already finished.
        if !is_ending(&resp.decision) {
            return Err(upstream("cell cancel must return a terminal directive"));
        }
        // One terminal record per run. The cell's own endings (this
        // cancel, an earlier one, the parent's, its timers and sweep) are
        // sealed once, from the run's kept position, whichever of its
        // tokens asks. Any other ending came from a receipt or an answer,
        // which claimed the record with its step: that record, or, while
        // it has not landed, `409 instance_finished`. Never a second proof.
        if cell_ended(&resp)? {
            return self.own_ending(claims, resp, now_ms, true);
        }
        self.recorded_ending(&claims)
    }

    pub async fn orc_decide(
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

#[cfg(test)]
mod decode_path_tests {
    use std::collections::BTreeMap;

    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::decode_path;

    #[allow(dead_code)]
    #[derive(Deserialize, JsonSchema)]
    struct Reply {
        known: Inner,
    }

    #[allow(dead_code)]
    #[derive(Deserialize, JsonSchema)]
    struct Inner {
        #[serde(default)]
        inputs: BTreeMap<String, String>,
        #[serde(default)]
        steps: Vec<Step>,
    }

    #[allow(dead_code)]
    #[derive(Deserialize, JsonSchema)]
    struct Step {
        name: String,
    }

    #[test]
    fn a_key_of_a_dynamic_map_is_never_logged() {
        let body = br#"{"known": {"inputs": {"private_customer_id_5e1d": 42}}}"#;
        assert_eq!(decode_path::<Reply>(body), "known.inputs.{key}");
    }

    #[test]
    fn field_names_and_indexes_are_logged() {
        let body = br#"{"known": {"steps": [{"name": "a"}, {"name": 7}]}}"#;
        assert_eq!(decode_path::<Reply>(body), "known.steps[1].name");
    }
}

#[cfg(test)]
mod active_decode_tests {
    use serde_json::{json, Value};
    use tamma_brain_protocol::{
        admin::{CellInfo, CellStatus},
        internal::{InternalActiveRun, InternalActiveRunsResponse},
        CellPool,
    };

    use super::{decode_active_runs, ActiveDrops, MAX_ACTIVE_DROP_LOGS};
    use crate::metrics::Metrics;

    fn cell() -> CellInfo {
        CellInfo {
            cell_id: "cell-test".into(),
            pool: CellPool::Desktop,
            base_url: "http://cell.invalid".into(),
            region: String::new(),
            status: CellStatus::Active,
            weight: 1,
            max_tenants: 0,
        }
    }

    fn fixture() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schemas/contract/brain-protocol-contract.v1.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
    }

    /// Decode `body` per run; the runs and how many were dropped.
    fn decode(body: &[u8]) -> Result<(Vec<InternalActiveRun>, u64), String> {
        let (cell, metrics) = (cell(), Metrics::new());
        let mut drops = ActiveDrops::new(&cell, &metrics);
        let runs = decode_active_runs(&cell, 200, body, &mut drops).map_err(|e| e.to_string())?;
        Ok((runs, drops.dropped))
    }

    /// A list where every run is valid decodes as before: the same runs as
    /// the whole-answer decode, serialized to the same bytes.
    #[test]
    fn a_list_of_valid_runs_decodes_as_before() {
        let f = fixture();
        let mut runs = f["active_runs"].as_array().expect("active_runs").clone();
        let wait = f["waits"]["kinds"]
            .as_array()
            .expect("kinds")
            .iter()
            .find(|w| w.get("binds").is_some())
            .expect("binds")
            .clone();
        let mut human = runs[0].clone();
        human["waiting_for"] = json!("human");
        human["decision"] = json!({"kind": "await_human", "body": wait});
        let mut child = runs[1].clone();
        child["children"] = json!([]);
        human["children"] = json!([child, runs[0].clone()]);
        runs.push(human);
        let mut null_children = runs[0].clone();
        null_children["children"] = Value::Null;
        runs.push(null_children);
        // At a step, with a run context: each `execute` of the fixture.
        for (i, d) in f["decisions"]
            .as_array()
            .expect("decisions")
            .iter()
            .filter(|d| d["kind"] == "execute")
            .enumerate()
        {
            let mut step = runs[0].clone();
            step["waiting_for"] = json!("step");
            step["decision"] = d.clone();
            step["run_context"] = f["run_contexts"][i % 3].clone();
            runs.push(step);
        }
        let body =
            serde_json::to_vec(&json!({"protocol_version": "v2", "runs": runs})).expect("body");

        let whole: InternalActiveRunsResponse = serde_json::from_slice(&body).expect("whole");
        assert!(whole.runs.iter().any(|r| r.run_context.is_some()));
        let (each, dropped) = decode(&body).expect("each");
        assert_eq!(dropped, 0);
        assert_eq!(each, whole.runs);
        assert_eq!(
            serde_json::to_vec(&each).expect("each bytes"),
            serde_json::to_vec(&whole.runs).expect("whole bytes")
        );
    }

    #[test]
    fn a_malformed_envelope_is_refused_whole() {
        for body in [
            json!([]),
            json!("runs"),
            json!({"runs": {}}),
            json!({"runs": "x"}),
            json!({"runs": null}),
            json!({"protocol_version": 2, "runs": []}),
        ] {
            let bytes = serde_json::to_vec(&body).expect("body");
            assert!(decode(&bytes).is_err(), "{body}");
        }
    }

    /// One bad run is dropped and counted; a bad child is dropped alone and
    /// its run kept; a `children` that is not a list drops its run.
    #[test]
    fn a_bad_run_or_child_is_dropped_alone() {
        let f = fixture();
        let good = f["active_runs"][0].clone();
        let mut bad_kind = good.clone();
        bad_kind["decision"] = json!({"kind": "made_up_kind", "body": {}});
        let mut bad_state = good.clone();
        bad_state["child_states"] = json!([{"child_run_id": "inst-x", "state": "made_up"}]);
        let mut parent = good.clone();
        parent["children"] = json!([good.clone(), bad_state.clone()]);
        let mut bad_children = good.clone();
        bad_children["children"] = json!({});
        let runs = json!([good, bad_kind, parent, bad_state, bad_children]);
        let body = serde_json::to_vec(&json!({"runs": runs})).expect("body");
        let (each, dropped) = decode(&body).expect("each");
        assert_eq!(dropped, 4);
        assert_eq!(each.len(), 2);
        assert_eq!(each[1].children.as_ref().map(Vec::len), Some(1));
    }

    /// Each drop is counted in the gateway's metric as it happens.
    #[test]
    fn each_drop_is_counted_as_it_happens() {
        let (cell, metrics) = (cell(), Metrics::new());
        let mut drops = ActiveDrops::new(&cell, &metrics);
        for _ in 0..MAX_ACTIVE_DROP_LOGS + 3 {
            drops.drop_entry("run", "bounds", "waiting_for", None);
        }
        drops.finish();
        assert!(metrics.render(0, 0).lines().any(|l| l
            == format!(
                "tamma_brain_active_runs_dropped_total {}",
                MAX_ACTIVE_DROP_LOGS + 3
            )));
    }
}
