//! Loopback mock of a `.NET Tamma.ElsaServer` cell.
//!
//! It enforces the same contract a real cell must: every request carries a
//! valid HMAC-SHA256 service signature for **its own pool's** key, and
//! `X-Tamma-Pool` / `X-Tamma-Cell-Id` must name this cell. Anything else is
//! refused (401 / 403) and counted, so tests can prove the gateway never
//! sends cross-pool or unsigned traffic.
//!
//! Workflow behaviour (deterministic, in-memory):
//! * `start` → `execute(plan)`
//! * `plan` → `execute(implement)`, or for workflow `fanout-review` a
//!   `spawn_sub_workflows` of two child instances (`implement`)
//! * `implement` → `complete`
//! * fan-in on `fan` with every child completed → `complete`
//! * `desktop-requirements`: `plan` with verdict `clarify` → `await_human`
//!   with `questions`; any other verdict → `complete` with a body. Every
//!   answer echoes the start's `run_context`.
//! * `active` lists the caller's unfinished root instances; `cancel` halts
//!   a root or child instance (`cancelled`) and, for a root, its children;
//!   404 for another seat. A repeat cancel returns the final directive; an
//!   instance that finished without a recorded outcome answers 409.
//! * `seats/erase` deletes every instance of the caller's tenant + seat
//!   (roots and their children) and answers `{"erased":true,"deleted":n}`;
//!   [`MockCell::busy_next`] makes it answer `503 seat_busy` first.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

use axum::http::StatusCode;
use axum::{
    body::{to_bytes, Body},
    extract::{DefaultBodyLimit, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde_json::{json, Value};
use tamma_brain_core::cells::{CellServiceKey, SignedRequest};
use tamma_brain_protocol::{
    internal::{
        InternalActiveRun, InternalActiveRunsResponse, InternalAwaitHuman,
        InternalCellActiveRequest, InternalCellCancelRequest, InternalCellDecision,
        InternalCellDirectiveResponse, InternalCellEraseSeatRequest, InternalCellEvaluateRequest,
        InternalCellEventsRequest, InternalCellFireTriggerRequest, InternalCellInterveneRequest,
        InternalCellNextStepRequest, InternalCellOrcRequest, InternalCellPendingTriggersRequest,
        InternalCellRespondRequest, InternalCellStartRequest, InternalChildSpawn,
        InternalCompleteBody, InternalEraseSeatResponse, InternalStep, ERROR_SEAT_BUSY,
        HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID, HEADER_TS, PATH_ACTIVE,
        PATH_CANCEL, PATH_ERASE_SEAT, PATH_EVALUATE, PATH_EVENTS, PATH_INTERVENE, PATH_NEXT_STEP,
        PATH_ORC_DECIDE, PATH_RESPOND, PATH_START, PATH_TRIGGERS_FIRE, PATH_TRIGGERS_PENDING,
    },
    ActionOutcome, CellPool, ChildOutcome, DocumentKind, DocumentSummary, EscalationDirective,
    EvaluateResponse, ExactCall, GateVerdict, HaltCode, HaltReason, HumanWaitKind, ModelTier,
    OrcDecideResponse, RequirementsVerdict, Role, RunContext, RunEvent, RunEventsResponse,
    TriggerKind, WaitOption, WaitQuestion,
};

use super::{Clock, BASE_MS};

pub const MOCK_BRIEF_MARKER: &str = "Elsa activity brief";

/// Same bound the gateway applies to client bodies.
const MAX_BODY_BYTES: usize = tamma_brain_protocol::limits::MAX_BODY_BYTES;

/// Tenant id whose HMAC signature the middleware has verified.
#[derive(Debug, Clone)]
struct VerifiedTenant(String);

#[derive(Debug, Clone)]
pub struct Hit {
    pub path: String,
    pub tenant_id: String,
    pub body: Value,
}

#[derive(Debug, Clone)]
struct Instance {
    workflow_id: String,
    bookmark: String,
    stage: String,
    children: Vec<String>,
    pending_wait: Option<String>,
    events: Vec<RunEvent>,
    /// Root runs only: (run_id, tenant, seat, run_context).
    root: Option<(String, String, String, Option<RunContext>)>,
    last_wait: Option<InternalAwaitHuman>,
    finished: bool,
    /// Child instances only: the parent's instance id.
    parent: Option<String>,
    /// How a cancelled instance ended (returned by a repeat cancel).
    outcome: Option<InternalCellDecision>,
}

struct Inner {
    pool: CellPool,
    cell_id: String,
    key: CellServiceKey,
    clock: OnceLock<Clock>,
    hits: Mutex<Vec<Hit>>,
    rejected: AtomicU64,
    seq: AtomicU64,
    instances: Mutex<HashMap<String, Instance>>,
    /// When non-zero, the next request returns this status.
    fail_with: AtomicU16,
    /// When set, the next request returns `(status, json_body)`.
    fail_error: Mutex<Option<(u16, Value)>>,
    /// When set, the next owner cancel answers with this decision.
    cancel_reply: Mutex<Option<InternalCellDecision>>,
    /// When set, the next `next-step` answers with this decision.
    next_reply: Mutex<Option<InternalCellDecision>>,
    /// Seat erases still to answer `503 seat_busy`.
    busy: AtomicU32,
    /// When set, the next `start` answers with `(decision, resolved workflow_id, extras)`.
    start_reply: Mutex<Option<StartReply>>,
    /// When set, the next `triggers/fire` answers with this raw JSON body.
    trigger_reply: Mutex<Option<Value>>,
    /// When set, the next `triggers/pending` answers with this raw JSON body.
    pending_reply: Mutex<Option<Value>>,
}

/// A scripted `start` answer (v3 tests).
#[derive(Clone, Default)]
pub struct StartReply {
    pub decision: Option<InternalCellDecision>,
    pub workflow_id: Option<String>,
    pub narration: Option<Value>,
}

#[derive(Clone)]
pub struct MockCell {
    inner: Arc<Inner>,
    pub cell_id: String,
    pub pool: CellPool,
    pub base_url: String,
}

impl MockCell {
    /// Start a mock cell on `127.0.0.1:<ephemeral>` with the pool's key material.
    pub async fn spawn(cell_id: &str, pool: CellPool, key_material: &[u8]) -> Self {
        let inner = Arc::new(Inner {
            pool,
            cell_id: cell_id.to_string(),
            key: CellServiceKey::new(key_material).expect("key"),
            clock: OnceLock::new(),
            hits: Mutex::new(Vec::new()),
            rejected: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            instances: Mutex::new(HashMap::new()),
            fail_with: AtomicU16::new(0),
            fail_error: Mutex::new(None),
            cancel_reply: Mutex::new(None),
            next_reply: Mutex::new(None),
            busy: AtomicU32::new(0),
            start_reply: Mutex::new(None),
            trigger_reply: Mutex::new(None),
            pending_reply: Mutex::new(None),
        });
        let app = Router::new()
            .route(PATH_START, post(start))
            .route(PATH_NEXT_STEP, post(next))
            .route(PATH_RESPOND, post(respond_wait))
            .route(PATH_EVENTS, post(get_events))
            .route(PATH_EVALUATE, post(evaluate))
            .route(PATH_ORC_DECIDE, post(orc_decide))
            .route(PATH_ACTIVE, post(active))
            .route(PATH_CANCEL, post(cancel))
            .route(PATH_ERASE_SEAT, post(erase_seat))
            .route(PATH_TRIGGERS_FIRE, post(fire_trigger))
            .route(PATH_TRIGGERS_PENDING, post(pending_triggers))
            .route(PATH_INTERVENE, post(intervene))
            .layer(middleware::from_fn_with_state(inner.clone(), verify))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            inner,
            cell_id: cell_id.to_string(),
            pool,
            base_url: format!("http://{addr}"),
        }
    }

    pub fn set_clock(&self, clock: Clock) {
        let _ = self.inner.clock.set(clock);
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.inner.hits.lock().expect("lock").clone()
    }

    pub fn hit_count(&self) -> usize {
        self.inner.hits.lock().expect("lock").len()
    }

    pub fn rejected(&self) -> u64 {
        self.inner.rejected.load(Ordering::Relaxed)
    }

    pub fn fail_next_with(&self, status: u16) {
        self.inner.fail_with.store(status, Ordering::Relaxed);
    }

    pub fn fail_next_with_error(&self, status: u16, error: &str) {
        self.fail_next_with_body(status, json!({ "error": error }));
    }

    pub fn fail_next_with_body(&self, status: u16, body: Value) {
        *self.inner.fail_error.lock().expect("lock") = Some((status, body));
    }

    /// The next owner cancel answers with `decision` (a run that already
    /// ended some other way, or a misbehaving cell).
    pub fn cancel_next_with(&self, decision: InternalCellDecision) {
        *self.inner.cancel_reply.lock().expect("lock") = Some(decision);
    }

    /// The next `next-step` answers with `decision`.
    pub fn next_step_with(&self, decision: InternalCellDecision) {
        *self.inner.next_reply.lock().expect("lock") = Some(decision);
    }

    /// The next `start` answers with `reply` (v3 preflight / resolved id).
    pub fn start_with(&self, reply: StartReply) {
        *self.inner.start_reply.lock().expect("lock") = Some(reply);
    }

    /// The next `triggers/fire` answers with this raw body.
    pub fn trigger_with(&self, body: Value) {
        *self.inner.trigger_reply.lock().expect("lock") = Some(body);
    }

    /// The next `triggers/pending` answers with this raw body.
    pub fn pending_with(&self, body: Value) {
        *self.inner.pending_reply.lock().expect("lock") = Some(body);
    }

    /// The next `n` seat erases answer `503 {"error":"seat_busy"}`.
    pub fn busy_next(&self, n: u32) {
        self.inner.busy.store(n, Ordering::Relaxed);
    }

    /// Instances (roots and children) owned by `tenant` + `seat`.
    pub fn instances_of(&self, tenant: &str, seat: &str) -> usize {
        let m = self.inner.instances.lock().expect("lock");
        m.values().filter(|i| owned_by(&m, i, tenant, seat)).count()
    }

    /// Hits on `path`.
    pub fn hits_on(&self, path: &str) -> Vec<Hit> {
        self.hits().into_iter().filter(|h| h.path == path).collect()
    }

    /// Drop every stored workflow instance, simulating cell retention pruning.
    pub fn prune_instances(&self) {
        self.inner.instances.lock().expect("lock").clear();
    }

    /// Every instance id and bookmark this cell has issued.
    pub fn internals(&self) -> Vec<String> {
        let m = self.inner.instances.lock().expect("lock");
        m.iter()
            .flat_map(|(id, i)| [id.clone(), i.bookmark.clone()])
            .collect()
    }
}

/// A non-terminal `execute` decision (for refusal tests).
pub fn execute(stage: &str) -> InternalCellDecision {
    InternalCellDecision::Execute(step(stage, "next"))
}

fn step(stage: &str, title: &str) -> InternalStep {
    InternalStep {
        stage_id: stage.into(),
        role: if stage == "plan" {
            Role::Planner
        } else {
            Role::Implementer
        },
        recommended_tier: ModelTier::Balanced,
        brief: format!("# {stage}\n\n{MOCK_BRIEF_MARKER} for: {title}\n"),
        acceptance_checks: vec![format!("{stage} documented")],
        exact_calls: vec![ExactCall::ProviderTurn {
            role: Role::Implementer,
            tier: ModelTier::Balanced,
            allowed_tools: vec!["read".into()],
            max_turns: None,
            timeout_ms: None,
        }],
        max_retries: 2,
        approval_policy: None,
        narration: None,
        output_schema: None,
        poll_interval_ms: None,
        retry_policy: None,
        review_vote: None,
        step_kind: None,
        timeout_ms: None,
    }
}

fn reject(inner: &Inner, status: StatusCode) -> Response {
    inner.rejected.fetch_add(1, Ordering::Relaxed);
    (status, Json(json!({"error": "refused"}))).into_response()
}

/// Service-auth middleware: enforce pool/cell headers and the HMAC
/// signature over the exact body bytes, then re-attach the body for the
/// typed `Json<T>` handlers.
async fn verify(State(inner): State<Arc<Inner>>, req: Request, next: Next) -> Response {
    let (mut parts, body) = req.into_parts();
    let h = |n: &str| {
        parts
            .headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    // Pool enforcement first: a cell only ever serves its own pool.
    if h(HEADER_POOL) != inner.pool.as_str() || h(HEADER_CELL_ID) != inner.cell_id {
        return reject(&inner, StatusCode::FORBIDDEN);
    }
    let Ok(ts) = h(HEADER_TS).parse::<u64>() else {
        return reject(&inner, StatusCode::UNAUTHORIZED);
    };
    let Ok(bytes) = to_bytes(body, MAX_BODY_BYTES).await else {
        return reject(&inner, StatusCode::PAYLOAD_TOO_LARGE);
    };
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    let tenant = h(HEADER_TENANT_ID);
    let signed = SignedRequest {
        method: parts.method.as_str(),
        path: parts.uri.path(),
        pool: inner.pool,
        cell_id: &inner.cell_id,
        tenant_id: &tenant,
        body: &bytes,
    };
    if !inner.key.verify(&signed, ts, &h(HEADER_SIG), now, 30_000) {
        return reject(&inner, StatusCode::UNAUTHORIZED);
    }
    parts.extensions.insert(VerifiedTenant(tenant));
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// Record a verified, typed request; returns an injected failure if armed.
fn record<T: serde::Serialize>(
    inner: &Inner,
    path: &str,
    tenant: &str,
    req: &T,
) -> Option<Response> {
    inner.hits.lock().expect("lock").push(Hit {
        path: path.into(),
        tenant_id: tenant.into(),
        body: serde_json::to_value(req).unwrap_or(Value::Null),
    });
    if let Some((code, body)) = inner.fail_error.lock().expect("lock").take() {
        return Some(
            (
                StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(body),
            )
                .into_response(),
        );
    }
    match inner.fail_with.swap(0, Ordering::Relaxed) {
        0 => None,
        code => Some(
            StatusCode::from_u16(code)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                .into_response(),
        ),
    }
}

async fn evaluate(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellEvaluateRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_EVALUATE, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || !known(&inner, &req.elsa_instance_id, &req.bookmark_token)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    Json(EvaluateResponse {
        protocol_version: "cell".into(),
        kind: req.kind,
        verdict: GateVerdict::Pass,
        score: 0.8,
        proceed_autonomously: true,
        findings: vec![],
    })
    .into_response()
}

async fn orc_decide(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellOrcRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_ORC_DECIDE, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || !known(&inner, &req.elsa_instance_id, &req.bookmark_token)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let stage = inner
        .instances
        .lock()
        .expect("lock")
        .get(&req.elsa_instance_id)
        .map(|i| i.stage.clone())
        .unwrap_or_default();
    Json(OrcDecideResponse {
        protocol_version: "cell".into(),
        stage_id: stage,
        role: Role::Implementer,
        tier: ModelTier::Balanced,
        selection: None,
        fallbacks: vec![],
        rationale_code: "elsa_policy".into(),
    })
    .into_response()
}

fn known(inner: &Inner, instance: &str, bookmark: &str) -> bool {
    inner
        .instances
        .lock()
        .expect("lock")
        .get(instance)
        .is_some_and(|i| i.bookmark == bookmark)
}

fn new_instance(inner: &Inner, workflow_id: &str, stage: &str) -> (String, String) {
    let n = inner.seq.fetch_add(1, Ordering::Relaxed);
    let id = format!("elsa-{}-{}-{n}", inner.pool.as_str(), inner.cell_id);
    let bookmark = format!("bookmark-{id}-{stage}");
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    inner.instances.lock().expect("lock").insert(
        id.clone(),
        Instance {
            workflow_id: workflow_id.into(),
            bookmark: bookmark.clone(),
            stage: stage.into(),
            children: vec![],
            pending_wait: None,
            root: None,
            last_wait: None,
            finished: false,
            parent: None,
            outcome: None,
            events: vec![RunEvent {
                acceptance: None,
                origin: None,
                seq: 1,
                at_ms: now,
                kind: "run.started".into(),
                stage_id: Some(stage.into()),
                from_stage: None,
                to_stage: None,
                action_key: None,
                action_outcome: None,
                wait_id: None,
                choice: None,
                answered_by: None,
                outcome: None,
                reason_code: None,
            }],
        },
    );
    (id, bookmark)
}

/// Record `children` as `parent`'s fan-out.
fn adopt(inner: &Inner, parent: &str, children: Vec<String>) {
    let mut m = inner.instances.lock().expect("lock");
    for c in &children {
        if let Some(i) = m.get_mut(c) {
            i.parent = Some(parent.to_string());
        }
    }
    if let Some(i) = m.get_mut(parent) {
        i.children = children;
    }
}

fn respond(id: String, bookmark: String, decision: InternalCellDecision) -> Response {
    respond_ctx(id, bookmark, decision, None)
}

fn respond_ctx(
    id: String,
    bookmark: String,
    decision: InternalCellDecision,
    run_context: Option<RunContext>,
) -> Response {
    Json(InternalCellDirectiveResponse {
        run_context,
        elsa_instance_id: id,
        bookmark_token: bookmark,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision,
        narration: None,
        remaining_stages: Vec::new(),
        skipped_stage: None,
        workflow_id: None,
    })
    .into_response()
}

async fn start(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellStartRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_START, &tenant, &req) {
        return fail;
    }
    let inner = &*inner;
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if req.workflow_id == "unknown-workflow" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if req.workflow_id == "desktop-requirements" && req.run_context.is_none() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(reply) = inner.start_reply.lock().expect("lock").take() {
        return scripted_start(inner, &req, reply);
    }
    let (id, bookmark) = new_instance(inner, &req.workflow_id, "plan");
    if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
        i.root = Some((
            req.run_id.clone(),
            req.caller.tenant_id.clone(),
            req.caller.seat_id.clone(),
            req.run_context.clone(),
        ));
    }
    respond_ctx(
        id,
        bookmark,
        InternalCellDecision::Execute(step("plan", &req.issue.title)),
        req.run_context,
    )
}

fn advance_bookmark(inner: &Inner, id: &str, stage: &str) -> String {
    let mut m = inner.instances.lock().expect("lock");
    let i = m.get_mut(id).expect("instance");
    i.stage = stage.into();
    i.bookmark = format!("bookmark-{id}-{stage}");
    i.bookmark.clone()
}

async fn next(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellNextStepRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_NEXT_STEP, &tenant, &req) {
        return fail;
    }
    let inner = &*inner;
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(inst) = inner
        .instances
        .lock()
        .expect("lock")
        .get(&req.elsa_instance_id)
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown_instance"})),
        )
            .into_response();
    };
    if inst.finished || inst.bookmark != req.bookmark_token || inst.stage != req.stage_id {
        return StatusCode::CONFLICT.into_response();
    }
    if let Some(d) = inner.next_reply.lock().expect("lock").take() {
        let bm = advance_bookmark(inner, &req.elsa_instance_id, &inst.stage);
        if let InternalCellDecision::AwaitHuman(ref w) = d {
            if let Some(i) = inner
                .instances
                .lock()
                .expect("lock")
                .get_mut(&req.elsa_instance_id)
            {
                i.pending_wait = Some(w.wait_id.clone());
                i.last_wait = Some(w.clone());
            }
        }
        return respond(req.elsa_instance_id, bm, d);
    }
    // The gateway must never forward raw completion proofs.
    if !req.receipt.child_summaries.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let id = req.elsa_instance_id.clone();
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    if req.receipt.action_outcome == Some(ActionOutcome::NeedsApproval) {
        let bm = advance_bookmark(inner, &id, &inst.stage);
        let wait_id = format!("wait-{}-1", inst.stage);
        if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
            i.pending_wait = Some(wait_id.clone());
            let seq = i.events.len() as u32 + 1;
            i.events.push(RunEvent {
                acceptance: None,
                origin: None,
                seq,
                at_ms: now,
                kind: "run.awaiting_human".into(),
                stage_id: Some(inst.stage.clone()),
                from_stage: None,
                to_stage: None,
                action_key: req.receipt.action_key.clone(),
                action_outcome: None,
                wait_id: Some(wait_id.clone()),
                choice: None,
                answered_by: None,
                outcome: None,
                reason_code: None,
            });
        }
        return respond(
            id,
            bm,
            InternalCellDecision::AwaitHuman(InternalAwaitHuman {
                questions: None,
                wait_id,
                stage_id: inst.stage,
                kind: HumanWaitKind::ActionApproval,
                reason_code: Some("action_approval_required".into()),
                question: "Approve action?".into(),
                options: vec![
                    WaitOption {
                        id: "approve".into(),
                        label: "Approve".into(),
                    },
                    WaitOption {
                        id: "deny".into(),
                        label: "Deny".into(),
                    },
                ],
                action_key: req.receipt.action_key,
                assumed: None,
                assumption_reason: None,
                expires_at_ms: Some(now + 60_000),
                allow_auto_answer: false,
                answer_stays_local: false,
                insistence: None,
                narration: None,
                poll_interval_ms: None,
            }),
        );
    }
    if req.receipt.action_outcome == Some(ActionOutcome::Denied) {
        let bm = advance_bookmark(inner, &id, "done");
        return respond(id, bm, InternalCellDecision::NotDelivered);
    }
    match inst.stage.as_str() {
        "plan" if inst.workflow_id == "desktop-requirements" => {
            let ctx = inst.root.as_ref().and_then(|r| r.3.clone());
            let clarify = req.receipt.requirements.as_ref().and_then(|r| r.verdict)
                == Some(RequirementsVerdict::Clarify);
            if clarify {
                let bm = advance_bookmark(inner, &id, "requirements.ask");
                let wait = InternalAwaitHuman {
                    wait_id: "wait-requirements.ask-1".into(),
                    stage_id: "requirements.ask".into(),
                    kind: HumanWaitKind::Question,
                    reason_code: Some("requirements_unclear".into()),
                    question: "Two things to settle".into(),
                    options: vec![],
                    action_key: None,
                    assumed: None,
                    assumption_reason: None,
                    expires_at_ms: None,
                    questions: Some(vec![WaitQuestion {
                        id: Some("q1".into()),
                        text: "Which platforms?".into(),
                        options: vec!["macOS".into(), "Windows".into()],
                    }]),
                    allow_auto_answer: false,
                    answer_stays_local: false,
                    insistence: None,
                    narration: None,
                    poll_interval_ms: None,
                };
                if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                    i.pending_wait = Some(wait.wait_id.clone());
                    i.last_wait = Some(wait.clone());
                }
                return respond_ctx(id, bm, InternalCellDecision::AwaitHuman(wait), ctx);
            }
            let bm = advance_bookmark(inner, &id, "done");
            if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                i.finished = true;
            }
            respond_ctx(
                id,
                bm,
                InternalCellDecision::Complete(Some(InternalCompleteBody {
                    coding: None,
                    fix: None,
                    regression_test: None,
                    stage_id: Some("requirements.write".into()),
                    document: Some(DocumentSummary {
                        kind: DocumentKind::Other,
                        sha256: "a".repeat(64),
                        byte_len: 42,
                        summary: "requirements".into(),
                    }),
                    assumed: true,
                    next_workflow_id: Some("desktop-issue-cycle".into()),
                    assumption_reason: None,
                    narration: None,
                })),
                ctx,
            )
        }
        "plan" if inst.workflow_id == "desktop-debug" => {
            let ctx = inst.root.as_ref().and_then(|r| r.3.clone());
            let reproduced = req
                .receipt
                .debug
                .as_ref()
                .and_then(|d| d.get("reproduced"))
                .and_then(Value::as_bool);
            if reproduced == Some(false) {
                let bm = advance_bookmark(inner, &id, "reproduce");
                let wait = InternalAwaitHuman {
                    wait_id: "wait-reproduce-1".into(),
                    stage_id: "reproduce".into(),
                    kind: HumanWaitKind::Question,
                    reason_code: Some("not_reproduced".into()),
                    question: "The bug did not reproduce.".into(),
                    options: vec![
                        WaitOption {
                            id: "more_info".into(),
                            label: "Add more information".into(),
                        },
                        WaitOption {
                            id: "no_repro".into(),
                            label: "Go on without a reproduction".into(),
                        },
                    ],
                    action_key: None,
                    assumed: None,
                    assumption_reason: None,
                    expires_at_ms: None,
                    questions: None,
                    allow_auto_answer: false,
                    answer_stays_local: false,
                    insistence: None,
                    narration: None,
                    poll_interval_ms: None,
                };
                if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                    i.pending_wait = Some(wait.wait_id.clone());
                    i.last_wait = Some(wait.clone());
                }
                return respond_ctx(id, bm, InternalCellDecision::AwaitHuman(wait), ctx);
            }
            let bm = advance_bookmark(inner, &id, "done");
            let doc = |kind, n| DocumentSummary {
                kind,
                sha256: "b".repeat(64),
                byte_len: n,
                summary: String::new(),
            };
            respond_ctx(
                id,
                bm,
                InternalCellDecision::Complete(Some(InternalCompleteBody {
                    coding: None,
                    stage_id: Some("complete".into()),
                    document: Some(doc(DocumentKind::Summary, 2210)),
                    assumed: false,
                    next_workflow_id: None,
                    fix: Some(doc(DocumentKind::Patch, 940)),
                    regression_test: Some(doc(DocumentKind::TestReport, 610)),
                    assumption_reason: None,
                    narration: None,
                })),
                ctx,
            )
        }
        "plan" if inst.workflow_id == "triage-names-debug" => {
            let bm = advance_bookmark(inner, &id, "done");
            respond(
                id,
                bm,
                InternalCellDecision::Complete(Some(InternalCompleteBody {
                    coding: None,
                    stage_id: None,
                    document: None,
                    assumed: false,
                    next_workflow_id: Some("desktop-debug".into()),
                    fix: None,
                    regression_test: None,
                    assumption_reason: None,
                    narration: None,
                })),
            )
        }
        "plan" if inst.workflow_id == "desktop-coding" => {
            let ctx = inst.root.as_ref().and_then(|r| r.3.clone());
            let failed = req
                .receipt
                .coding
                .as_ref()
                .and_then(|c| c.get("tests_failed"))
                .and_then(Value::as_u64);
            if failed == Some(0) {
                let bm = advance_bookmark(inner, &id, "green");
                let wait = InternalAwaitHuman {
                    wait_id: "wait-green-1".into(),
                    stage_id: "green".into(),
                    kind: HumanWaitKind::Escalation,
                    reason_code: Some("needs_debug".into()),
                    question: "Green failed 3 times. Find the root cause?".into(),
                    options: vec![
                        WaitOption {
                            id: "retry".into(),
                            label: "Retry with the root cause".into(),
                        },
                        WaitOption {
                            id: "abort".into(),
                            label: "Stop".into(),
                        },
                    ],
                    action_key: None,
                    assumed: None,
                    assumption_reason: None,
                    expires_at_ms: None,
                    questions: None,
                    allow_auto_answer: false,
                    answer_stays_local: false,
                    insistence: None,
                    narration: None,
                    poll_interval_ms: None,
                };
                if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                    i.pending_wait = Some(wait.wait_id.clone());
                    i.last_wait = Some(wait.clone());
                }
                return respond_ctx(id, bm, InternalCellDecision::AwaitHuman(wait), ctx);
            }
            let bm = advance_bookmark(inner, &id, "done");
            let coding = json!({"tests_written": 3, "red_tests_failed": 3, "red_rewrites": 0,
                "red_tests_changed": false, "debug_rounds": 0,
                "checks": [{"stage_id": "red", "id": "tests_fail_first", "status": "done",
                    "evidence": "cargo test output that must not reach the client"}]});
            respond_ctx(
                id,
                bm,
                InternalCellDecision::Complete(Some(InternalCompleteBody {
                    stage_id: Some("complete".into()),
                    document: None,
                    assumed: false,
                    next_workflow_id: None,
                    fix: None,
                    regression_test: None,
                    coding: coding.as_object().cloned(),
                    assumption_reason: None,
                    narration: None,
                })),
                ctx,
            )
        }
        "plan" if inst.workflow_id == "coding-fanout" => {
            let (cid, cbm) = new_instance(inner, "desktop-coding", "red");
            let bm = advance_bookmark(inner, &id, "fan");
            adopt(inner, &id, vec![cid.clone()]);
            respond(
                id,
                bm,
                InternalCellDecision::SpawnSubWorkflows {
                    stage_id: "fan".into(),
                    await_all: true,
                    children: vec![InternalChildSpawn {
                        elsa_instance_id: cid,
                        bookmark_token: cbm,
                        workflow_id: "desktop-coding".into(),
                        role: Role::Planner,
                        step: step("red", "write the failing tests"),
                    }],
                },
            )
        }
        "red" => {
            let bm = advance_bookmark(inner, &id, "done");
            if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                i.finished = true;
                i.outcome = Some(InternalCellDecision::Complete(None));
            }
            respond(id, bm, InternalCellDecision::Complete(None))
        }
        "plan" if inst.workflow_id == "fanout-review" => {
            let mut children = Vec::new();
            let mut child_ids = Vec::new();
            for _ in 0..2 {
                let (cid, cbm) = new_instance(inner, "panel-reviewer", "implement");
                child_ids.push(cid.clone());
                children.push(InternalChildSpawn {
                    elsa_instance_id: cid,
                    bookmark_token: cbm,
                    workflow_id: "panel-reviewer".into(),
                    role: Role::Reviewer,
                    step: step("implement", "child review"),
                });
            }
            let bm = advance_bookmark(inner, &id, "fan");
            adopt(inner, &id, child_ids);
            respond(
                id,
                bm,
                InternalCellDecision::SpawnSubWorkflows {
                    stage_id: "fan".into(),
                    await_all: true,
                    children,
                },
            )
        }
        // Tamma #737: a run that finishes in one step and records on
        // `run.finished` whether its acceptance was judged (an
        // `acceptance` receipt) or not.
        "plan" if inst.workflow_id == "acceptance-cycle" => {
            let bm = advance_bookmark(inner, &id, "done");
            let judged = if req.receipt.acceptance.is_some() {
                "judged"
            } else {
                "not_judged"
            };
            if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                i.finished = true;
                let seq = i.events.len() as u32 + 1;
                i.events.push(RunEvent {
                    acceptance: Some(judged.into()),
                    origin: None,
                    seq,
                    at_ms: now,
                    kind: "run.finished".into(),
                    stage_id: Some("done".into()),
                    from_stage: None,
                    to_stage: None,
                    action_key: None,
                    action_outcome: None,
                    wait_id: None,
                    choice: None,
                    answered_by: None,
                    outcome: Some("succeeded".into()),
                    reason_code: None,
                });
            }
            respond(id, bm, InternalCellDecision::Complete(None))
        }
        "plan" if inst.workflow_id == "v2-leak-stage" => {
            let bm = advance_bookmark(inner, &id, "open_pull_request");
            respond(
                id,
                bm,
                InternalCellDecision::Execute(step("open_pull_request", "leaked v2 stage")),
            )
        }
        "plan" => {
            let bm = advance_bookmark(inner, &id, "implement");
            respond(
                id,
                bm,
                InternalCellDecision::Execute(step("implement", "follow-up")),
            )
        }
        "implement" => {
            let bm = advance_bookmark(inner, &id, "done");
            respond(id, bm, InternalCellDecision::Complete(None))
        }
        "fan" => {
            let mut got: Vec<String> = req
                .children
                .iter()
                .map(|c| c.elsa_instance_id.clone())
                .collect();
            got.sort();
            let mut want = inst.children.clone();
            want.sort();
            if got != want {
                return StatusCode::CONFLICT.into_response();
            }
            if req
                .children
                .iter()
                .any(|c| c.outcome != ChildOutcome::Completed)
            {
                let bm = advance_bookmark(inner, &id, "done");
                return respond(
                    id,
                    bm,
                    InternalCellDecision::Escalate(EscalationDirective {
                        stage_id: "fan".into(),
                        reason_code: "child_not_completed".into(),
                        message: "a child run did not complete".into(),
                    }),
                );
            }
            let bm = advance_bookmark(inner, &id, "done");
            respond(id, bm, InternalCellDecision::Complete(None))
        }
        _ => StatusCode::CONFLICT.into_response(),
    }
}

async fn respond_wait(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellRespondRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_RESPOND, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(inst) = inner
        .instances
        .lock()
        .expect("lock")
        .get(&req.elsa_instance_id)
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown_instance"})),
        )
            .into_response();
    };
    if inst.bookmark != req.bookmark_token {
        return StatusCode::CONFLICT.into_response();
    }
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    if let Some(rs) = req.resume_state {
        if inst.pending_wait.is_some() {
            return StatusCode::CONFLICT.into_response();
        }
        if req.expired {
            let bm = advance_bookmark(&inner, &req.elsa_instance_id, "done");
            if let Some(i) = inner
                .instances
                .lock()
                .expect("lock")
                .get_mut(&req.elsa_instance_id)
            {
                let seq = i.events.len() as u32 + 1;
                i.events.push(RunEvent {
                    acceptance: None,
                    origin: None,
                    seq,
                    at_ms: now,
                    kind: "run.finished".into(),
                    stage_id: Some("done".into()),
                    from_stage: None,
                    to_stage: None,
                    action_key: None,
                    action_outcome: None,
                    wait_id: None,
                    choice: None,
                    answered_by: None,
                    outcome: Some("halted".into()),
                    reason_code: Some("wait_expired".into()),
                });
            }
            return respond(
                req.elsa_instance_id,
                bm,
                InternalCellDecision::Halt(HaltReason {
                    code: HaltCode::WaitExpired,
                    message: format!("run {:?} window expired", rs),
                    remaining_stages: Vec::new(),
                }),
            );
        }
        let bm = advance_bookmark(&inner, &req.elsa_instance_id, &inst.stage);
        if let Some(i) = inner
            .instances
            .lock()
            .expect("lock")
            .get_mut(&req.elsa_instance_id)
        {
            let seq = i.events.len() as u32 + 1;
            i.events.push(RunEvent {
                acceptance: None,
                origin: None,
                seq,
                at_ms: now,
                kind: "run.resumed".into(),
                stage_id: Some(inst.stage.clone()),
                from_stage: None,
                to_stage: None,
                action_key: None,
                action_outcome: None,
                wait_id: None,
                choice: None,
                answered_by: req.answered_by,
                outcome: None,
                reason_code: Some(format!("{rs:?}").to_lowercase()),
            });
        }
        return respond(
            req.elsa_instance_id,
            bm,
            InternalCellDecision::Execute(step(&inst.stage, "resumed")),
        );
    }
    let (Some(wait_id), Some(choice)) = (req.wait_id.as_deref(), req.choice.as_deref()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if inst.pending_wait.as_deref() != Some(wait_id) {
        return StatusCode::CONFLICT.into_response();
    }
    let bm = advance_bookmark(&inner, &req.elsa_instance_id, &inst.stage);
    if let Some(i) = inner
        .instances
        .lock()
        .expect("lock")
        .get_mut(&req.elsa_instance_id)
    {
        i.pending_wait = None;
        let seq = i.events.len() as u32 + 1;
        i.events.push(RunEvent {
            acceptance: None,
            origin: None,
            seq,
            at_ms: now,
            kind: "run.resumed".into(),
            stage_id: Some(inst.stage.clone()),
            from_stage: None,
            to_stage: None,
            action_key: None,
            action_outcome: None,
            wait_id: Some(wait_id.to_string()),
            choice: Some(choice.to_string()),
            answered_by: req.answered_by,
            outcome: None,
            reason_code: None,
        });
    }
    if choice == "deny" {
        return respond(req.elsa_instance_id, bm, InternalCellDecision::NotDelivered);
    }
    respond(
        req.elsa_instance_id,
        bm,
        InternalCellDecision::Execute(step(&inst.stage, "approved")),
    )
}

async fn get_events(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellEventsRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_EVENTS, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(inst) = inner
        .instances
        .lock()
        .expect("lock")
        .get(&req.elsa_instance_id)
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown_instance"})),
        )
            .into_response();
    };
    let events = inst
        .events
        .into_iter()
        .filter(|e| e.seq > req.after_seq)
        .collect();
    Json(RunEventsResponse {
        run_context: None,
        protocol_version: "v1".into(),
        run_id: req.run_id,
        workflow_version: "2.3.0".into(),
        events,
    })
    .into_response()
}

async fn active(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellActiveRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_ACTIVE, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let runs = inner
        .instances
        .lock()
        .expect("lock")
        .iter()
        .filter(|(_, i)| !i.finished)
        .filter_map(|(id, i)| {
            let (run_id, t, seat, ctx) = i.root.clone()?;
            if t != req.caller.tenant_id || seat != req.caller.seat_id {
                return None;
            }
            if req
                .thread_id
                .as_ref()
                .is_some_and(|th| ctx.as_ref().map_or(true, |c| &c.thread_id != th))
            {
                return None;
            }
            let human = i.pending_wait.is_some();
            Some(InternalActiveRun {
                run_id,
                elsa_instance_id: id.clone(),
                workflow_id: i.workflow_id.clone(),
                workflow_version: "2.3.0".into(),
                stage_id: i.stage.clone(),
                stage_label: "Ask \u{7}questions".into(),
                waiting_for: if human { "human" } else { "step" }.into(),
                decision: i
                    .last_wait
                    .clone()
                    .filter(|_| human)
                    .map(InternalCellDecision::AwaitHuman),
                child_instance_ids: Some(vec![]),
                children: None,
                round: u32::from(human),
                bookmark_token: i.bookmark.clone(),
                run_context: ctx,
                started_at_ms: BASE_MS,
                updated_at_ms: BASE_MS + i.events.len() as u64,
            })
        })
        .collect();
    Json(InternalActiveRunsResponse {
        protocol_version: "v2".into(),
        runs,
    })
    .into_response()
}

async fn cancel(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellCancelRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_CANCEL, &tenant, &req) {
        return fail;
    }
    let mut m = inner.instances.lock().expect("lock");
    let Some(i) = m.get(&req.elsa_instance_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown_instance"})),
        )
            .into_response();
    };
    // A child is owned by its parent's seat; the gateway assigns child
    // run ids, so only a root's run id is checked here.
    let (root, is_child) = match &i.parent {
        Some(p) => (m.get(p).and_then(|p| p.root.clone()), true),
        None => (i.root.clone(), false),
    };
    let Some((run_id, t, seat, ctx)) = root else {
        return StatusCode::CONFLICT.into_response();
    };
    if t != req.caller.tenant_id
        || seat != req.caller.seat_id
        || (!is_child && run_id != req.run_id)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ctx = if is_child { None } else { ctx };
    let bookmark = i.bookmark.clone();
    let children = i.children.clone();
    if let Some(d) = inner.cancel_reply.lock().expect("lock").take() {
        return respond_ctx(req.elsa_instance_id.clone(), bookmark, d, ctx);
    }
    if i.finished {
        return match i.outcome.clone() {
            Some(d) => respond_ctx(req.elsa_instance_id.clone(), bookmark, d, ctx),
            None => StatusCode::CONFLICT.into_response(),
        };
    }
    let halted = InternalCellDecision::Halt(HaltReason {
        code: HaltCode::Cancelled,
        message: "cancelled by the user".into(),
        remaining_stages: Vec::new(),
    });
    // Cancelling a parent halts its unfinished children too.
    for id in children.iter().chain([&req.elsa_instance_id]) {
        if let Some(i) = m.get_mut(id).filter(|i| !i.finished) {
            i.finished = true;
            i.outcome = Some(halted.clone());
        }
    }
    respond_ctx(req.elsa_instance_id.clone(), bookmark, halted, ctx)
}

/// Whether `i` (a root, or a child through its parent) belongs to the seat.
fn owned_by(m: &HashMap<String, Instance>, i: &Instance, tenant: &str, seat: &str) -> bool {
    let root = match &i.parent {
        Some(p) => m.get(p),
        None => Some(i),
    };
    root.and_then(|r| r.root.as_ref())
        .is_some_and(|(_, t, s, _)| t == tenant && s == seat)
}

async fn erase_seat(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellEraseSeatRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_ERASE_SEAT, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut left = inner.busy.load(Ordering::Relaxed);
    let mut busy = false;
    while left > 0 {
        match inner
            .busy
            .compare_exchange(left, left - 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => {
                busy = true;
                break;
            }
            Err(now) => left = now,
        }
    }
    if busy {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": ERROR_SEAT_BUSY})),
        )
            .into_response();
    }
    let mut m = inner.instances.lock().expect("lock");
    let doomed: Vec<String> = m
        .iter()
        .filter(|(_, i)| owned_by(&m, i, &req.caller.tenant_id, &req.caller.seat_id))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &doomed {
        m.remove(id);
    }
    Json(InternalEraseSeatResponse {
        protocol_version: Some("cell".into()),
        erased: true,
        deleted: doomed.len() as u64,
    })
    .into_response()
}

/// A started instance answering with a scripted v3 start decision.
fn scripted_start(inner: &Inner, req: &InternalCellStartRequest, reply: StartReply) -> Response {
    let decision = reply
        .decision
        .unwrap_or_else(|| InternalCellDecision::Execute(step("plan", &req.issue.title)));
    let wf = reply
        .workflow_id
        .clone()
        .unwrap_or_else(|| req.workflow_id.clone());
    let stage = match &decision {
        InternalCellDecision::Execute(s) => s.stage_id.clone(),
        InternalCellDecision::AwaitHuman(w) => w.stage_id.clone(),
        _ => "done".into(),
    };
    let (id, bookmark) = new_instance(inner, &wf, &stage);
    if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
        i.root = Some((
            req.run_id.clone(),
            req.caller.tenant_id.clone(),
            req.caller.seat_id.clone(),
            req.run_context.clone(),
        ));
        if let InternalCellDecision::AwaitHuman(w) = &decision {
            i.pending_wait = Some(w.wait_id.clone());
            i.last_wait = Some(w.clone());
        }
    }
    let mut body = serde_json::to_value(InternalCellDirectiveResponse {
        run_context: req.run_context.clone(),
        elsa_instance_id: id,
        bookmark_token: bookmark,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision,
        narration: None,
        remaining_stages: Vec::new(),
        skipped_stage: None,
        workflow_id: reply.workflow_id,
    })
    .expect("ser");
    if let Some(n) = reply.narration {
        body["narration"] = n;
    }
    Json(body).into_response()
}

async fn fire_trigger(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellFireTriggerRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_TRIGGERS_FIRE, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(body) = inner.trigger_reply.lock().expect("lock").take() {
        return Json(body).into_response();
    }
    if req.trigger != TriggerKind::ProjectAdded {
        return Json(json!({"kind": "no_op", "body": {"reason_code": "nothing_to_do"}}))
            .into_response();
    }
    let (id, bookmark) = new_instance(&inner, "new-project", "plan");
    if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
        i.root = Some((
            req.run_id.clone(),
            req.caller.tenant_id.clone(),
            req.caller.seat_id.clone(),
            Some(req.run_context.clone()),
        ));
    }
    let resp = InternalCellDirectiveResponse {
        run_context: Some(req.run_context.clone()),
        elsa_instance_id: id,
        bookmark_token: bookmark,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision: InternalCellDecision::Execute(step("plan", "new project")),
        narration: None,
        remaining_stages: Vec::new(),
        skipped_stage: None,
        workflow_id: Some("new-project".into()),
    };
    Json(json!({"kind": "start_run", "body": resp})).into_response()
}

async fn pending_triggers(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellPendingTriggersRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_TRIGGERS_PENDING, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let body = inner
        .pending_reply
        .lock()
        .expect("lock")
        .take()
        .unwrap_or_else(|| json!({"protocol_version": "v3", "due": [], "next_poll_ms": 30000}));
    Json(body).into_response()
}

/// `intervene`: skips the current stage and moves to `implement`.
async fn intervene(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellInterveneRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_INTERVENE, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(inst) = inner
        .instances
        .lock()
        .expect("lock")
        .get(&req.elsa_instance_id)
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "unknown_instance"})),
        )
            .into_response();
    };
    if inst.finished || inst.bookmark != req.bookmark_token {
        return StatusCode::CONFLICT.into_response();
    }
    let bm = advance_bookmark(&inner, &req.elsa_instance_id, "implement");
    if let Some(i) = inner
        .instances
        .lock()
        .expect("lock")
        .get_mut(&req.elsa_instance_id)
    {
        i.pending_wait = None;
    }
    let mut body = serde_json::to_value(InternalCellDirectiveResponse {
        run_context: None,
        elsa_instance_id: req.elsa_instance_id,
        bookmark_token: bm,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision: InternalCellDecision::Execute(step("implement", "after intervention")),
        narration: None,
        remaining_stages: Vec::new(),
        skipped_stage: None,
        workflow_id: None,
    })
    .expect("ser");
    body["skipped_stage"] = json!({"stage_id": inst.stage, "label": "Skipped stage"});
    body["remaining_stages"] = json!([{"stage_id": "implement", "label": "Implement"}]);
    body["narration"] = json!({"label": "Intervention", "message": "Skipping as asked."});
    Json(body).into_response()
}
