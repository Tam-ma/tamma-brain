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
//! * fan-in on `fan` with every child completed → `complete`; a claim
//!   that differs from how a child ended → `409 child_outcome_mismatch`;
//!   a child that ended `not_delivered` ends the parent so. Every fan-in
//!   end finishes the parent and records how (`nested-fanout` nests one).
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
    time::Duration,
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
use tamma_brain_core::cells::{CellDirectory, CellServiceKey, SignedRequest};
use tamma_brain_protocol::{
    admin::AdminRegisterCellRequest,
    internal::{
        InternalActiveRun, InternalActiveRunsResponse, InternalAwaitHuman,
        InternalCellActiveRequest, InternalCellCancelRequest, InternalCellCatalogRequest,
        InternalCellContinueRequest, InternalCellDecision, InternalCellDirectiveResponse,
        InternalCellEraseSeatRequest, InternalCellEvaluateRequest, InternalCellEventsRequest,
        InternalCellNextStepRequest, InternalCellOpenRunsRequest, InternalCellOrcRequest,
        InternalCellRespondRequest, InternalCellStartRequest, InternalChildSpawn,
        InternalCompleteBody, InternalEraseSeatResponse, InternalOpenRun, InternalOpenRunsResponse,
        InternalStep, ERROR_SEAT_BUSY, HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID,
        HEADER_TS, PATH_ACTIVE, PATH_CANCEL, PATH_CONTINUE, PATH_ERASE_SEAT, PATH_EVALUATE,
        PATH_EVENTS, PATH_NEXT_STEP, PATH_OPEN, PATH_ORC_DECIDE, PATH_RESPOND, PATH_START,
        PATH_START_ONCE, PATH_WORKFLOW_CATALOG,
    },
    ActionOutcome, CellPool, ChildOutcome, DocumentKind, DocumentSummary, EscalationDirective,
    EvaluateResponse, ExactCall, GateVerdict, HaltCode, HaltReason, HumanWaitKind, ModelTier,
    OrcDecideResponse, RequirementsVerdict, Role, RunContext, RunEvent, RunEventsResponse,
    WaitOption, WaitQuestion,
};

use tamma_brain_server::backend::{build_cell_http_client, ElsaCellSettings};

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
    /// The bookmark before the last advance (for a stale re-ask).
    prev_bookmark: Option<String>,
    /// How a cancelled instance ended (returned by a repeat cancel).
    outcome: Option<InternalCellDecision>,
    /// Tamma #806: a child's target, in a stage that runs a flow per target.
    target: Option<usize>,
    /// Tamma #806: an `each-parallel` or `each-sequential` parent's targets.
    each: Option<Each>,
}

/// A stage that runs one child flow per target: how many targets, whether
/// all at once, and the next target a sequential stage starts.
#[derive(Debug, Clone, Copy)]
struct Each {
    parallel: bool,
    count: usize,
    next: usize,
}

struct Inner {
    pool: CellPool,
    cell_id: String,
    key: CellServiceKey,
    clock: OnceLock<Clock>,
    hits: Mutex<Vec<Hit>>,
    rejected: AtomicU64,
    seq: AtomicU64,
    /// The cell whose database this one uses too ([`MockCell::share_database_of`]).
    shared: Mutex<Option<Arc<Inner>>>,
    instances: Mutex<HashMap<String, Instance>>,
    /// When non-zero, the next request returns this status.
    fail_with: AtomicU16,
    /// When set, the next request returns `(status, json_body)`.
    fail_error: Mutex<Option<(u16, Value)>>,
    /// The next answer as raw JSON text, escaped as the test wrote it.
    fail_text: Mutex<Option<(u16, String)>>,
    /// If set, `start` creates the instance first and then fails with this HTTP status.
    fail_after_start_create: Mutex<Option<u16>>,
    /// Contract start ledger keyed by `(tenant_id, run_id)` (never deleted by
    /// retention/prune/cancel, mirrors PostgreSQL).
    start_ledger: Mutex<HashMap<(String, String), MockStartLedger>>,
    /// If set, the next `start` produces this first directive instead of `Execute`
    /// (e.g. `AwaitHuman` or `SpawnSubWorkflows`).
    start_first_directive: Mutex<Option<InternalCellDecision>>,
    /// If true, the next `start` omits `repeated` from its JSON response.
    omit_repeated_start: std::sync::atomic::AtomicBool,
    /// If true, `PATH_START_ONCE` answers 404 as an older cell without the route.
    disable_start_once: std::sync::atomic::AtomicBool,
    /// Per instance: since when its step waits for a person, as reported.
    step_waits: Mutex<HashMap<String, u64>>,
    /// More runs for every `/workflows/open`.
    open_extra: Mutex<Option<Vec<InternalOpenRun>>>,
    /// When set, the next owner cancel answers with this decision.
    cancel_reply: Mutex<Option<InternalCellDecision>>,
    /// When set, the next `next-step` answers with this decision.
    next_reply: Mutex<Option<InternalCellDecision>>,
    /// When set, the next `respond` (an answer or a resume) answers with
    /// this decision.
    respond_reply: Mutex<Option<InternalCellDecision>>,
    /// When set, the next resume moves the run on to this decision, also
    /// from an open wait (see [`MockCell::resume_moves_to`]).
    resume_moves: Mutex<Option<InternalCellDecision>>,
    /// `child_states` on every run `/workflows/active` reports.
    active_child_states: Mutex<Option<Vec<tamma_brain_protocol::ChildState>>>,
    /// `children` entries on every run `/workflows/active` reports.
    active_children: Mutex<Option<Vec<InternalActiveRun>>>,
    /// A `subflow-parent` re-ask reports its child as waiting for a person
    /// (no child at a step) instead of at its step.
    reask_child_waiting: std::sync::atomic::AtomicBool,
    /// A `subflow-parent` re-ask reports its child as running its own
    /// children (a nested spawn): not at a step, and not waiting for a
    /// person, as the bridge reports such a child.
    reask_child_nested: std::sync::atomic::AtomicBool,
    /// An approval of a `subflow-parent`'s wait starts its child (its
    /// `sub_flow` stage), as an answer that spawns.
    wait_answer_spawns: std::sync::atomic::AtomicBool,
    /// The next `subflow-parent` re-ask reports its child where it was
    /// before its last step: a re-ask the cell answered just before another
    /// replica's step of the child went through.
    stale_reask: std::sync::atomic::AtomicBool,
    /// A per-target parent's re-ask lists its children last first.
    reask_reversed: std::sync::atomic::AtomicBool,
    /// Seat erases still to answer `503 seat_busy`.
    busy: AtomicU32,
    /// How long every request takes, in milliseconds.
    delay_ms: AtomicU64,
    /// A resume of a finished instance answers with how it ended, as the
    /// bridge does for an ending it marks replayable.
    replay_endings: std::sync::atomic::AtomicBool,
    /// Conflicts carry the bridge's codes, and a respond to a finished
    /// instance answers as the bridge does: its ending when that is one
    /// the bridge replays, else `409 instance_finished`.
    bridge_conflicts: std::sync::atomic::AtomicBool,
    /// Tamma engine 21 (#856): a respond to a finished instance answers as
    /// the bridge then does, and an ending the cell made says
    /// `ended_by_cell` (see [`MockCell::engine_21_endings`]).
    engine_21_endings: std::sync::atomic::AtomicBool,
    /// The instances the cell ended itself (a cancel, a timer, the sweep).
    ended_by_cell: Mutex<std::collections::HashSet<String>>,
    /// The next `respond` is answered at once and its reply held back this
    /// long (milliseconds): a reply still on its way while others go on.
    respond_reply_delay_ms: AtomicU64,
    /// The next resume (`true`) or answer (`false`) is done at once, and
    /// its reply held back until the test opens the gate.
    respond_gate: Mutex<Option<(bool, RespondGate)>>,
    /// The next verified request (any path) runs in the cell and its reply is
    /// held back until the test opens the gate.
    request_gate: Mutex<Option<RespondGate>>,
    /// Requests still to hold at the rendezvous, and the barrier they meet
    /// at: each waits there until all have arrived, so they provably run
    /// at the same time.
    rendezvous: Mutex<Option<(u32, Arc<tokio::sync::Barrier>)>>,
    /// The next owner cancel that answers `not_delivered` carries this body
    /// (as newer cells send it).
    not_delivered_body: Mutex<Option<Value>>,
    duplicate_instance_id: Mutex<Option<String>>,
    /// `delivers_changes` on every start answer (left out when `None`).
    start_delivers_changes: Mutex<Option<bool>>,
    /// When true, behaves as an engine-25 cell that never enables `approval_changes` on start.
    engine_25: std::sync::atomic::AtomicBool,
    /// How `/workflows/catalog` answers: `(status, body)`. `None`: `404`
    /// with no body, as a cell image without the route.
    catalog_reply: Mutex<Option<(u16, Value)>>,
    /// When set, `/workflows/catalog` answers `(status, text)` as written,
    /// before `catalog_reply`.
    catalog_text: Mutex<Option<(u16, String)>>,
    /// Per tenant, before `catalog_reply`.
    catalog_by_tenant: Mutex<HashMap<String, (u16, Value)>>,
}

/// A reply the stand-in cell holds back until the test says so: the
/// request it holds is known to be done in the cell, whatever the machine's
/// speed.
#[derive(Clone, Default)]
pub struct RespondGate {
    held: Arc<tokio::sync::Notify>,
    opened: Arc<tokio::sync::Notify>,
}

impl RespondGate {
    /// Waits until the cell has done the request and holds its reply.
    pub async fn held(&self) {
        tokio::time::timeout(Duration::from_secs(30), self.held.notified())
            .await
            .expect("the request never reached the cell");
    }

    /// Lets the reply go.
    pub fn open(&self) {
        self.opened.notify_one();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockStartState {
    Creating,
    Created,
    Ended,
}

#[derive(Debug, Clone)]
struct MockStartLedger {
    seat_id: String,
    start_hash: Option<String>,
    start_device: Option<String>,
    owner_since: u64,
    instance_id: Option<String>,
    state: MockStartState,
    first_bookmark: Option<String>,
    first_child_bookmarks: Vec<(String, String)>,
    delivers_changes: Option<bool>,
    approval_changes: Option<bool>,
    first_spawn: Option<InternalCellDecision>,
    capabilities: Option<Vec<String>>,
    protocol_version: Option<String>,
}

/// One stand-in cell in each pool, for tests of the gateway itself.
#[derive(Clone)]
pub struct Pools {
    pub desktop: MockCell,
    pub saas: MockCell,
    keys: [Vec<u8>; 2],
}

impl Pools {
    pub fn start() -> Self {
        let keys = [CellServiceKey::generate().1, CellServiceKey::generate().1];
        Self {
            desktop: MockCell::spawn("stand-in-desktop", CellPool::Desktop, &keys[0]),
            saas: MockCell::spawn("stand-in-saas", CellPool::Saas, &keys[1]),
            keys,
        }
    }

    pub fn join(&self, cells: &CellDirectory) {
        for c in [&self.desktop, &self.saas] {
            cells.seed_cell(&c.registration()).expect("cell");
        }
    }

    pub fn settings(&self) -> ElsaCellSettings {
        let second = Duration::from_secs(1);
        let http = build_cell_http_client(second, 3 * second, true).expect("http");
        let mut s = ElsaCellSettings::new(http);
        s.desktop_key = CellServiceKey::new(&self.keys[0]);
        s.saas_key = CellServiceKey::new(&self.keys[1]);
        s
    }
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
    pub fn spawn(cell_id: &str, pool: CellPool, key_material: &[u8]) -> Self {
        let inner = Arc::new(Inner {
            pool,
            cell_id: cell_id.to_string(),
            key: CellServiceKey::new(key_material).expect("key"),
            clock: OnceLock::new(),
            hits: Mutex::new(Vec::new()),
            rejected: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            shared: Mutex::new(None),
            instances: Mutex::new(HashMap::new()),
            fail_with: AtomicU16::new(0),
            fail_error: Mutex::new(None),
            fail_text: Mutex::new(None),
            step_waits: Mutex::new(HashMap::new()),
            open_extra: Mutex::new(None),
            cancel_reply: Mutex::new(None),
            next_reply: Mutex::new(None),
            respond_reply: Mutex::new(None),
            resume_moves: Mutex::new(None),
            active_child_states: Mutex::new(None),
            active_children: Mutex::new(None),
            reask_child_waiting: std::sync::atomic::AtomicBool::new(false),
            reask_child_nested: std::sync::atomic::AtomicBool::new(false),
            wait_answer_spawns: std::sync::atomic::AtomicBool::new(false),
            stale_reask: std::sync::atomic::AtomicBool::new(false),
            reask_reversed: std::sync::atomic::AtomicBool::new(false),
            busy: AtomicU32::new(0),
            delay_ms: AtomicU64::new(0),
            replay_endings: std::sync::atomic::AtomicBool::new(false),
            bridge_conflicts: std::sync::atomic::AtomicBool::new(false),
            engine_21_endings: std::sync::atomic::AtomicBool::new(false),
            ended_by_cell: Mutex::new(std::collections::HashSet::new()),
            respond_reply_delay_ms: AtomicU64::new(0),
            respond_gate: Mutex::new(None),
            request_gate: Mutex::new(None),
            rendezvous: Mutex::new(None),
            not_delivered_body: Mutex::new(None),
            duplicate_instance_id: Mutex::new(None),
            start_delivers_changes: Mutex::new(None),
            engine_25: std::sync::atomic::AtomicBool::new(false),
            catalog_reply: Mutex::new(None),
            catalog_text: Mutex::new(None),
            catalog_by_tenant: Mutex::new(HashMap::new()),
            fail_after_start_create: Mutex::new(None),
            start_ledger: Mutex::new(HashMap::new()),
            start_first_directive: Mutex::new(None),
            omit_repeated_start: std::sync::atomic::AtomicBool::new(false),
            disable_start_once: std::sync::atomic::AtomicBool::new(false),
        });
        let app = Router::new()
            .route(PATH_START, post(start))
            .route(PATH_START_ONCE, post(start_once))
            .route(PATH_NEXT_STEP, post(next))
            .route(PATH_RESPOND, post(respond_wait))
            .route(PATH_EVENTS, post(get_events))
            .route(PATH_EVALUATE, post(evaluate))
            .route(PATH_ORC_DECIDE, post(orc_decide))
            .route(PATH_ACTIVE, post(active))
            .route(PATH_OPEN, post(open_runs))
            .route(PATH_CANCEL, post(cancel))
            .route(PATH_CONTINUE, post(continue_run))
            .route(PATH_ERASE_SEAT, post(erase_seat))
            .route(PATH_WORKFLOW_CATALOG, post(workflow_catalog))
            .layer(middleware::from_fn_with_state(inner.clone(), verify))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(inner.clone());
        let listener =
            std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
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

    pub fn registration(&self) -> AdminRegisterCellRequest {
        AdminRegisterCellRequest {
            cell_id: self.cell_id.clone(),
            pool: self.pool,
            base_url: self.base_url.clone(),
            region: "test-1".into(),
            weight: 100,
            max_tenants: 0,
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

    /// Create the root instance on the next `start`, then answer with `status`
    /// (simulates a 5xx or dropped reply after the cell committed the run).
    pub fn fail_after_creating_start_once(&self, status: u16) {
        *self.inner.fail_after_start_create.lock().expect("lock") = Some(status);
    }

    /// Make the next `start` return `decision` as its first directive (e.g.
    /// `AwaitHuman` or `SpawnSubWorkflows`) and record it on the instance so
    /// `continue` returns the same directive.
    pub fn start_next_with(&self, decision: InternalCellDecision) {
        *self.inner.start_first_directive.lock().expect("lock") = Some(decision);
    }

    /// Omit `repeated` on the next `start` response (simulates a cell that
    /// does not yet support the start-ledger response fields).
    pub fn omit_repeated_next_start(&self) {
        self.inner
            .omit_repeated_start
            .store(true, Ordering::Relaxed);
    }

    /// Simulate an older cell that does not serve `PATH_START_ONCE` (404).
    pub fn disable_start_once_route(&self) {
        self.inner.disable_start_once.store(true, Ordering::Relaxed);
    }

    /// Seed an interrupted (`Creating`) start-ledger entry with no usable run
    /// (simulates a cell killed mid-start before finishing creation).
    pub fn seed_creating_start(
        &self,
        tenant_id: &str,
        seat_id: &str,
        run_id: &str,
        start_hash: &str,
        start_device: &str,
    ) {
        let db = database_of(&self.inner);
        db.start_ledger.lock().expect("lock").insert(
            (tenant_id.to_string(), run_id.to_string()),
            MockStartLedger {
                seat_id: seat_id.to_string(),
                start_hash: Some(start_hash.to_string()),
                start_device: Some(start_device.to_string()),
                owner_since: 0,
                instance_id: None,
                state: MockStartState::Creating,
                first_bookmark: None,
                first_child_bookmarks: Vec::new(),
                delivers_changes: None,
                approval_changes: None,
                first_spawn: None,
                capabilities: None,
                protocol_version: None,
            },
        );
    }

    pub fn fail_next_with_error(&self, status: u16, error: &str) {
        self.fail_next_with_body(status, json!({ "error": error }));
    }

    pub fn fail_next_with_body(&self, status: u16, body: Value) {
        *self.inner.fail_error.lock().expect("lock") = Some((status, body));
    }

    /// Behave as an engine-25 cell that never enables `approval_changes` on start.
    pub fn engine_25(&self) {
        self.inner.engine_25.store(true, Ordering::Relaxed);
    }

    /// The next answer is `text` as sent, byte for byte (such as JSON with
    /// every non-ASCII character escaped, as .NET writes it).
    pub fn fail_next_with_text(&self, status: u16, text: String) {
        *self.inner.fail_text.lock().expect("lock") = Some((status, text));
    }

    /// The next owner cancel answers with `decision` (a run that already
    /// ended some other way, or a misbehaving cell).
    pub fn cancel_next_with(&self, decision: InternalCellDecision) {
        *self.inner.cancel_reply.lock().expect("lock") = Some(decision);
    }

    /// Every start answer carries `delivers_changes` (`None`: left out).
    pub fn start_delivers_changes(&self, delivers: Option<bool>) {
        *self.inner.start_delivers_changes.lock().expect("lock") = delivers;
    }

    /// `/workflows/catalog` answers `status` with `body` (`None`: `404`).
    pub fn catalog_reply(&self, reply: Option<(u16, Value)>) {
        *self.inner.catalog_reply.lock().expect("lock") = reply;
    }

    /// `/workflows/catalog` answers `tenant` with `status` and `body`
    /// (`None`: as for every tenant).
    pub fn catalog_reply_for(&self, tenant: &str, reply: Option<(u16, Value)>) {
        let mut m = self.inner.catalog_by_tenant.lock().expect("lock");
        match reply {
            Some(r) => m.insert(tenant.to_string(), r),
            None => m.remove(tenant),
        };
    }

    /// `/workflows/catalog` answers `status` with `text` as written (JSON
    /// the stand-in would not write itself, such as escaped characters).
    pub fn catalog_reply_text(&self, reply: Option<(u16, String)>) {
        *self.inner.catalog_text.lock().expect("lock") = reply;
    }

    /// The next `next-step` answers with `decision`.
    pub fn next_step_with(&self, decision: InternalCellDecision) {
        *self.inner.next_reply.lock().expect("lock") = Some(decision);
    }

    /// The next `respond`, an answer or a resume, answers with `decision`.
    pub fn respond_with(&self, decision: InternalCellDecision) {
        *self.inner.respond_reply.lock().expect("lock") = Some(decision);
    }

    /// The next resume moves the run on to `decision` with a new bookmark,
    /// also from an open wait: a Tamma engine 22 cell, when the resume no
    /// longer declares what the open dispute needs.
    pub fn resume_moves_to(&self, decision: InternalCellDecision) {
        *self.inner.resume_moves.lock().expect("lock") = Some(decision);
    }

    /// Every run `/workflows/active` reports carries `states`.
    pub fn active_children(&self, children: Option<Vec<InternalActiveRun>>) {
        *self.inner.active_children.lock().expect("lock") = children;
    }

    /// The next `subflow-parent` re-ask reports its child at the bookmark
    /// it had before its last step.
    pub fn stale_reask_once(&self) {
        self.inner
            .stale_reask
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A per-target parent's re-asks list its children last first.
    pub fn reask_reversed(&self, reversed: bool) {
        self.inner.reask_reversed.store(reversed, Ordering::Relaxed);
    }

    /// A `subflow-parent` re-ask reports its child as running children of
    /// its own (no child at a step; its state `running`).
    pub fn reask_child_nested(&self, nested: bool) {
        self.inner
            .reask_child_nested
            .store(nested, Ordering::Relaxed);
    }

    /// An approval of a `subflow-parent`'s wait starts its child.
    pub fn wait_answer_spawns(&self, on: bool) {
        self.inner.wait_answer_spawns.store(on, Ordering::Relaxed);
    }

    pub fn reask_child_waiting(&self, waiting: bool) {
        self.inner
            .reask_child_waiting
            .store(waiting, Ordering::Relaxed);
    }

    pub fn active_child_states(&self, states: Option<Vec<tamma_brain_protocol::ChildState>>) {
        *self.inner.active_child_states.lock().expect("lock") = states;
    }

    /// The next `n` seat erases answer `503 {"error":"seat_busy"}`.
    pub fn busy_next(&self, n: u32) {
        self.inner.busy.store(n, Ordering::Relaxed);
    }

    /// A resume of a finished instance answers with how it ended (the
    /// bridge's replayable endings), not a bare `409`.
    pub fn replay_endings(&self, on: bool) {
        self.inner.replay_endings.store(on, Ordering::Relaxed);
    }

    /// Conflicts carry the bridge's codes (`instance_finished`,
    /// `stale_bookmark`), and a respond to a finished instance answers as
    /// the bridge does (`BrainCellBridgeService.RespondAsync`): with how it
    /// ended when that is an ending the bridge replays (`wait_expired`,
    /// `run_expired`, or any with [`MockCell::replay_endings`]), else
    /// `409 instance_finished`.
    pub fn bridge_conflicts(&self, on: bool) {
        self.inner.bridge_conflicts.store(on, Ordering::Relaxed);
    }

    /// Every unfinished root instance ends on its own with `decision` (the
    /// parked-run sweep, as the cell ends a run).
    pub fn end_roots_with(&self, decision: InternalCellDecision) {
        let mut m = self.inner.instances.lock().expect("lock");
        let mut by_cell = self.inner.ended_by_cell.lock().expect("lock");
        for (id, i) in m
            .iter_mut()
            .filter(|(_, i)| i.parent.is_none() && !i.finished)
        {
            i.finished = true;
            i.pending_wait = None;
            i.outcome = Some(decision.clone());
            by_cell.insert(id.clone());
        }
    }

    /// As a Tamma engine 21 bridge (#856): a respond to a finished
    /// instance answers with its ending, with `ended_by_cell: true` when
    /// the cell ended it itself (a cancel, [`MockCell::end_roots_with`],
    /// [`MockCell::end_children_with`]). A resume always gets it; an answer
    /// only one the cell ended (else `409 instance_finished`, as a
    /// next-step always is, with [`MockCell::bridge_conflicts`]). A cancel
    /// says it on the ending it makes or repeats.
    pub fn engine_21_endings(&self, on: bool) {
        self.inner.engine_21_endings.store(on, Ordering::Relaxed);
    }

    /// The next `respond` is done at once, and its reply reaches the
    /// gateway only `delay` later.
    pub fn delay_next_respond_reply(&self, delay: Duration) {
        let ms = delay.as_millis() as u64;
        self.inner
            .respond_reply_delay_ms
            .store(ms, Ordering::Relaxed);
    }

    /// The next resume is done at once, and its reply reaches the gateway
    /// only once the gate is opened. Answers pass it by.
    pub fn hold_next_resume_reply(&self) -> RespondGate {
        self.hold_reply(true)
    }

    /// The same for the next answer to a wait; resumes pass it by.
    pub fn hold_next_answer_reply(&self) -> RespondGate {
        self.hold_reply(false)
    }

    /// The next request on any route executes in the cell, and its HTTP reply
    /// is held back until the returned gate is opened.
    pub fn hold_next_request(&self) -> RespondGate {
        let gate = RespondGate::default();
        *self.inner.request_gate.lock().expect("lock") = Some(gate.clone());
        gate
    }

    fn hold_reply(&self, resume: bool) -> RespondGate {
        let gate = RespondGate::default();
        *self.inner.respond_gate.lock().expect("lock") = Some((resume, gate.clone()));
        gate
    }

    /// The next `n` requests wait inside the cell until all `n` have
    /// arrived (at most 5 s; one that waits longer is answered `500`), so
    /// they provably overlap.
    pub fn rendezvous(&self, n: u32) {
        *self.inner.rendezvous.lock().expect("lock") =
            Some((n, Arc::new(tokio::sync::Barrier::new(n as usize))));
    }

    /// Every unfinished child instance ends on its own with `decision` (a
    /// wait timer or the parked-run sweep, as the cell ends a run).
    pub fn end_children_with(&self, decision: InternalCellDecision) {
        let mut m = self.inner.instances.lock().expect("lock");
        let mut by_cell = self.inner.ended_by_cell.lock().expect("lock");
        for (id, i) in m
            .iter_mut()
            .filter(|(_, i)| i.parent.is_some() && !i.finished)
        {
            i.finished = true;
            i.pending_wait = None;
            i.outcome = Some(decision.clone());
            by_cell.insert(id.clone());
        }
    }

    /// The next owner cancel that answers `not_delivered` sends `body` with it.
    pub fn not_delivered_body(&self, body: Value) {
        *self.inner.not_delivered_body.lock().expect("lock") = Some(body);
    }

    /// The next owner cancel that answers `not_delivered` with a body also
    /// names a second `elsa_instance_id` (a duplicate key, first).
    pub fn duplicate_instance_id_next_cancel(&self, other: &str) {
        *self.inner.duplicate_instance_id.lock().expect("lock") = Some(other.to_string());
    }

    /// Every request takes `delay` from now on.
    pub fn slow_down(&self, delay: Duration) {
        let ms = delay.as_millis() as u64;
        self.inner.delay_ms.store(ms, Ordering::Relaxed);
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

    /// Records `ended` as how every finished child instance ended, as if
    /// the cell's own record differed from the proof a client holds.
    pub fn record_child_outcomes(&self, ended: InternalCellDecision) {
        let mut m = self.inner.instances.lock().expect("lock");
        for i in m.values_mut().filter(|i| i.finished && i.parent.is_some()) {
            i.outcome = Some(ended.clone());
        }
    }

    /// The two cells of a pool are on one database: this one lists and
    /// cancels the runs of `other`.
    pub fn share_database_of(&self, other: &MockCell) {
        *self.inner.shared.lock().expect("lock") = Some(other.inner.clone());
    }

    /// `/workflows/open` lists these too.
    pub fn also_open(&self, runs: Vec<InternalOpenRun>) {
        *self.inner.open_extra.lock().expect("lock") = Some(runs);
    }

    /// Drop every stored workflow instance, simulating cell retention pruning.
    pub fn prune_instances(&self) {
        self.inner.instances.lock().expect("lock").clear();
    }

    /// Drop every stored workflow instance and start-ledger row, simulating a
    /// fresh empty cell database.
    pub fn clear_database(&self) {
        let db = database_of(&self.inner);
        db.start_ledger.lock().expect("lock").clear();
        db.instances.lock().expect("lock").clear();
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
            skill: None,
        }],
        max_retries: 2,
        output_schema: None,
        review_vote: None,
        labels: None,
        reads_stages: None,
        extras: Default::default(),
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
    let delay = inner.delay_ms.load(Ordering::Relaxed);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let meet = {
        let mut r = inner.rendezvous.lock().expect("lock");
        match r.as_mut() {
            Some((left, barrier)) if *left > 0 => {
                *left -= 1;
                Some(barrier.clone())
            }
            _ => None,
        }
    };
    if let Some(barrier) = meet {
        if tokio::time::timeout(Duration::from_secs(5), barrier.wait())
            .await
            .is_err()
        {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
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
    let resp = next
        .run(Request::from_parts(parts, Body::from(bytes)))
        .await;
    let gate = inner.request_gate.lock().expect("lock").take();
    if let Some(gate) = gate {
        gate.held.notify_one();
        gate.opened.notified().await;
    }
    resp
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
    if let Some((code, text)) = inner.fail_text.lock().expect("lock").take() {
        return Some(
            (
                StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                text,
            )
                .into_response(),
        );
    }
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
            prev_bookmark: None,
            outcome: None,
            target: None,
            each: None,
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
                flow_id: None,
                flow_version: None,
                pack_version: None,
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
    Json(directive(id, bookmark, decision, run_context)).into_response()
}

fn directive(
    id: String,
    bookmark: String,
    decision: InternalCellDecision,
    run_context: Option<RunContext>,
) -> InternalCellDirectiveResponse {
    InternalCellDirectiveResponse {
        run_context,
        elsa_instance_id: id,
        bookmark_token: bookmark,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision,
        delivers_changes: None,
        approval_changes: None,
        ended_by_cell: None,
        accepted_open_findings: None,
        done_actions: Vec::new(),
        repeated: None,
        start_device: None,
        capabilities: None,
        protocol_version: None,
        owner_since: None,
    }
}

fn with_start_meta(
    mut dir: InternalCellDirectiveResponse,
    repeated: Option<bool>,
    start_device: Option<String>,
    capabilities: Option<Vec<String>>,
    protocol_version: Option<String>,
    owner_since: Option<u64>,
) -> Response {
    dir.repeated = repeated;
    dir.start_device = start_device;
    dir.capabilities = capabilities;
    dir.protocol_version = protocol_version;
    dir.owner_since = owner_since;
    Json(dir).into_response()
}

/// An ending as an engine 21 cell answers it: `ended_by_cell: true` when
/// the cell ended the instance itself.
fn ending(
    id: String,
    bookmark: String,
    decision: InternalCellDecision,
    by_cell: bool,
    run_context: Option<RunContext>,
) -> Response {
    let mut d = directive(id, bookmark, decision, run_context);
    d.ended_by_cell = by_cell.then_some(true);
    Json(d).into_response()
}

async fn start(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellStartRequest>,
) -> Response {
    start_impl(inner, tenant, req, false).await
}

async fn start_once(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellStartRequest>,
) -> Response {
    if inner.disable_start_once.load(Ordering::Relaxed) {
        return StatusCode::NOT_FOUND.into_response();
    }
    start_impl(inner, tenant, req, true).await
}

async fn start_impl(
    inner: Arc<Inner>,
    tenant: String,
    req: InternalCellStartRequest,
    once: bool,
) -> Response {
    let path = if once { PATH_START_ONCE } else { PATH_START };
    if let Some(fail) = record(&inner, path, &tenant, &req) {
        return fail;
    }
    let db = database_of(&inner);
    let inner = &*inner;
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if once && (req.start_hash.is_none() || req.start_device.is_none()) {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    let omit_repeated = inner.omit_repeated_start.swap(false, Ordering::Relaxed);
    let ledger_key = (req.caller.tenant_id.clone(), req.run_id.clone());
    let mut ledger = db.start_ledger.lock().expect("lock");
    if let Some(entry) = ledger.get(&ledger_key).cloned() {
        // Seat ownership check.
        if entry.seat_id != req.caller.seat_id {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "run_id_conflict"})),
            )
                .into_response();
        }
        // Request hash check.
        if let (Some(stored), Some(sent)) = (&entry.start_hash, &req.start_hash) {
            if stored != sent {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "start_request_mismatch"})),
                )
                    .into_response();
            }
        }
        // Ended check.
        if entry.state == MockStartState::Ended {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "instance_finished"})),
            )
                .into_response();
        }
        if entry.state == MockStartState::Created {
            let (inst_opt, child_progressed) = {
                let m = db.instances.lock().expect("lock");
                let inst_opt = entry
                    .instance_id
                    .as_deref()
                    .and_then(|iid| m.get(iid).cloned());
                let child_progressed = entry.first_child_bookmarks.iter().any(|(cid, bm)| {
                    m.get(cid)
                        .map_or(true, |ci| ci.finished || ci.bookmark != *bm)
                });
                (inst_opt, child_progressed)
            };
            let Some(inst) = inst_opt else {
                if let Some(e) = ledger.get_mut(&ledger_key) {
                    e.state = MockStartState::Ended;
                }
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "instance_finished"})),
                )
                    .into_response();
            };
            if inst.finished {
                if let Some(e) = ledger.get_mut(&ledger_key) {
                    e.state = MockStartState::Ended;
                }
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "instance_finished"})),
                )
                    .into_response();
            }
            // Device ownership check.
            if once && entry.start_device != req.start_device {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "error": "run_owned_by_other_device",
                        "run_id": req.run_id,
                    })),
                )
                    .into_response();
            }
            let iid = entry.instance_id.clone().expect("instance_id");
            let (_, _, _, ctx) = inst.root.as_ref().expect("root");
            // Moved on past first directive (or a spawned child moved on) -> 409 run_already_advanced.
            if entry.first_bookmark.as_deref() != Some(inst.bookmark.as_str()) || child_progressed {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"error": "run_already_advanced"})),
                )
                    .into_response();
            }
            // Capability check before handing out directive.
            if once {
                let caller_caps = req.capabilities.as_deref().unwrap_or(&[]);
                if let Some(req_caps) = entry.capabilities.as_deref() {
                    if req_caps
                        .iter()
                        .any(|c| !caller_caps.iter().any(|cc| cc == c))
                    {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(serde_json::json!({"error": "client_update_required"})),
                        )
                            .into_response();
                    }
                }
            }
            // Still at first directive -> 200 with repeated: true and stored metadata.
            let repeated = (!omit_repeated && once).then_some(true);
            let ret_caps = once.then(|| entry.capabilities.clone().unwrap_or_default());
            let ret_proto = once.then(|| {
                entry
                    .protocol_version
                    .clone()
                    .unwrap_or_else(|| "v2".into())
            });
            let ret_owner_since = once.then_some(entry.owner_since);
            let ret_dev = once.then(|| entry.start_device.clone()).flatten();
            let decision = if inst.pending_wait.is_some() {
                InternalCellDecision::AwaitHuman(inst.last_wait.expect("open wait"))
            } else if inst.stage == "fan" {
                let first_spawn = entry.first_spawn.clone();
                drop(ledger);
                if let Some(spawn_dec) = first_spawn {
                    return with_start_meta(
                        InternalCellDirectiveResponse {
                            delivers_changes: entry.delivers_changes,
                            approval_changes: entry.approval_changes,
                            ..directive(iid, inst.bookmark, spawn_dec, ctx.clone())
                        },
                        repeated,
                        ret_dev,
                        ret_caps,
                        ret_proto,
                        ret_owner_since,
                    );
                }
                return if inst.each.is_some() {
                    each_answer(&db, iid, inst.bookmark)
                } else {
                    subflow_answer(&db, iid, inst.bookmark)
                };
            } else {
                let replay_step = if inst.stage == "triage.mark" {
                    InternalStep {
                        stage_id: "triage.mark".into(),
                        role: Role::Orchestrator,
                        recommended_tier: ModelTier::Fast,
                        brief: "Add tamma:triaging.".into(),
                        acceptance_checks: vec!["label added".into()],
                        exact_calls: vec![],
                        max_retries: 2,
                        output_schema: None,
                        review_vote: None,
                        labels: None,
                        reads_stages: None,
                        extras: Default::default(),
                    }
                } else {
                    step(&inst.stage, &req.issue.title)
                };
                InternalCellDecision::Execute(replay_step)
            };
            return with_start_meta(
                InternalCellDirectiveResponse {
                    delivers_changes: entry.delivers_changes,
                    approval_changes: entry.approval_changes,
                    ..directive(iid, inst.bookmark, decision, ctx.clone())
                },
                repeated,
                ret_dev,
                ret_caps,
                ret_proto,
                ret_owner_since,
            );
        }
        // Unfinished Creating entry: check workflow admission before creating,
        // and let this caller take ownership under the same lock.
        if req.workflow_id == "unknown-workflow" {
            return if once {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "workflow_not_found"})),
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        }
        if req.workflow_id == "desktop-requirements" && req.run_context.is_none() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if let Some(e) = ledger.get_mut(&ledger_key) {
            e.start_device = req.start_device.clone();
            e.capabilities = Some(req.capabilities.clone().unwrap_or_default());
            e.protocol_version = Some(req.protocol_version.clone().unwrap_or_else(|| "v2".into()));
        }
    } else {
        if req.only_existing == Some(true) {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "unknown_start"})),
            )
                .into_response();
        }
        if req.workflow_id == "unknown-workflow" {
            return if once {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "workflow_not_found"})),
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        }
        if req.workflow_id == "desktop-requirements" && req.run_context.is_none() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        ledger.insert(
            ledger_key.clone(),
            MockStartLedger {
                seat_id: req.caller.seat_id.clone(),
                start_hash: req.start_hash.clone(),
                start_device: req.start_device.clone(),
                owner_since: 0,
                instance_id: None,
                state: MockStartState::Creating,
                first_bookmark: None,
                first_child_bookmarks: Vec::new(),
                delivers_changes: None,
                approval_changes: None,
                first_spawn: None,
                capabilities: Some(req.capabilities.clone().unwrap_or_default()),
                protocol_version: Some(req.protocol_version.clone().unwrap_or_else(|| "v2".into())),
            },
        );
    }

    let first_stage = if req.workflow_id == "desktop-triage" {
        "triage.mark"
    } else {
        "plan"
    };
    let (id, bookmark) = new_instance(&db, &req.workflow_id, first_stage);
    if let Some(i) = db.instances.lock().expect("lock").get_mut(&id) {
        i.root = Some((
            req.run_id.clone(),
            req.caller.tenant_id.clone(),
            req.caller.seat_id.clone(),
            req.run_context.clone(),
        ));
    }
    let override_decision = inner.start_first_directive.lock().expect("lock").take();
    let mut first_child_bookmarks = Vec::new();
    let decision = if let Some(mut d) = override_decision {
        if let InternalCellDecision::AwaitHuman(ref w) = d {
            if let Some(i) = db.instances.lock().expect("lock").get_mut(&id) {
                i.pending_wait = Some(w.wait_id.clone());
                i.last_wait = Some(w.clone());
            }
        } else if let InternalCellDecision::SpawnSubWorkflows {
            ref mut children, ..
        } = d
        {
            let mut cids = Vec::new();
            for ch in children.iter_mut() {
                let (cid, cbm) = new_instance(&db, &ch.workflow_id, &ch.step.stage_id);
                if let Some(ci) = db.instances.lock().expect("lock").get_mut(&cid) {
                    ci.parent = Some(id.clone());
                }
                ch.elsa_instance_id = cid.clone();
                ch.bookmark_token = cbm.clone();
                first_child_bookmarks.push((cid.clone(), cbm));
                cids.push(cid);
            }
            if let Some(i) = db.instances.lock().expect("lock").get_mut(&id) {
                i.stage = "fan".into();
                i.children = cids;
            }
        }
        d
    } else {
        let first_step = if req.workflow_id == "desktop-triage" {
            InternalStep {
                stage_id: "triage.mark".into(),
                role: Role::Orchestrator,
                recommended_tier: ModelTier::Fast,
                brief: "Add tamma:triaging.".into(),
                acceptance_checks: vec!["label added".into()],
                exact_calls: vec![],
                max_retries: 2,
                output_schema: None,
                review_vote: None,
                labels: None,
                reads_stages: None,
                extras: Default::default(),
            }
        } else {
            step("plan", &req.issue.title)
        };
        InternalCellDecision::Execute(first_step)
    };
    let delivers_changes = *inner.start_delivers_changes.lock().expect("lock");
    let asks_approvals = matches!(
        req.workflow_id.as_str(),
        "single-issue-cycle"
            | "desktop-issue-cycle"
            | "desktop-issue-subtask"
            | "desktop-coding"
            | "desktop-debug"
    );
    let approval_changes = (!inner.engine_25.load(Ordering::Relaxed)
        && asks_approvals
        && req.protocol_version.as_deref() != Some("v1")
        && tamma_brain_protocol::client_declares(
            req.capabilities.as_deref(),
            tamma_brain_protocol::CAPABILITY_APPROVAL_CHANGES,
        ))
    .then_some(true);
    let (ret_caps, ret_proto, ret_owner_since, ret_dev) = {
        let e = ledger.get_mut(&ledger_key).expect("ledger entry");
        e.owner_since = now.max(e.owner_since.saturating_add(1));
        e.instance_id = Some(id.clone());
        e.state = MockStartState::Created;
        e.first_bookmark = Some(bookmark.clone());
        e.first_child_bookmarks = first_child_bookmarks;
        e.delivers_changes = delivers_changes;
        e.approval_changes = approval_changes;
        e.first_spawn = matches!(decision, InternalCellDecision::SpawnSubWorkflows { .. })
            .then(|| decision.clone());
        (
            e.capabilities.clone(),
            e.protocol_version.clone(),
            e.owner_since,
            e.start_device.clone(),
        )
    };
    drop(ledger);
    if let Some(status) = inner.fail_after_start_create.lock().expect("lock").take() {
        return StatusCode::from_u16(status)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response();
    }
    with_start_meta(
        InternalCellDirectiveResponse {
            delivers_changes,
            approval_changes,
            ..directive(id, bookmark, decision, req.run_context)
        },
        (!omit_repeated && once).then_some(false),
        once.then_some(ret_dev).flatten(),
        once.then_some(ret_caps).flatten(),
        once.then_some(ret_proto).flatten(),
        once.then_some(ret_owner_since),
    )
}

async fn workflow_catalog(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellCatalogRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_WORKFLOW_CATALOG, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some((status, text)) = inner.catalog_text.lock().expect("lock").clone() {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            text,
        )
            .into_response();
    }
    let own = inner
        .catalog_by_tenant
        .lock()
        .expect("lock")
        .get(&tenant)
        .cloned();
    match own.or_else(|| inner.catalog_reply.lock().expect("lock").clone()) {
        Some((status, body)) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(body),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A `sub_flow` parent's spawn answer: its one child at its step, or, when
/// the child waits for a person, no child at a step and only its state.
fn subflow_answer(inner: &Inner, parent: String, bookmark: String) -> Response {
    let m = inner.instances.lock().expect("lock");
    // Tamma #806: a `list-parent`'s child makes the list a later stage runs
    // a flow per target over, so it counts them (`SubFlowJson`).
    let counts = (m[&parent].workflow_id == "list-parent").then_some(true);
    let cid = m[&parent].children[0].clone();
    let child = m[&cid].clone();
    drop(m);
    // A child at a wait for a person is not at a step, as in the bridge.
    let waiting = inner.reask_child_waiting.load(Ordering::Relaxed) || child.pending_wait.is_some();
    let stale = inner.stale_reask.swap(false, Ordering::Relaxed);
    let child_bookmark = match (&child.prev_bookmark, stale) {
        (Some(prev), true) => prev.clone(),
        _ => child.bookmark.clone(),
    };
    let state = if waiting {
        tamma_brain_protocol::ChildRunState::WaitingForPerson
    } else {
        tamma_brain_protocol::ChildRunState::Running
    };
    let nested = inner.reask_child_nested.load(Ordering::Relaxed);
    let children = if waiting || nested || child.finished {
        vec![]
    } else {
        vec![InternalChildSpawn {
            elsa_instance_id: cid.clone(),
            bookmark_token: child_bookmark,
            workflow_id: "desktop-coding".into(),
            role: Role::Developer,
            step: step(&child.stage, "the child flow's step"),
            inputs: None,
            reads_stages: None,
            target: None,
        }]
    };
    let states =
        (!child.finished).then(|| vec![tamma_brain_protocol::ChildState::new(cid, state, None)]);
    respond(
        parent,
        bookmark,
        InternalCellDecision::SpawnSubWorkflows {
            stage_id: "fan".into(),
            await_all: true,
            children,
            child_states: states,
            for_each: None,
            output: None,
            count_targets: counts,
        },
    )
}

/// Tamma #806: starts the children of a per-target parent's round (all
/// targets left, or the next one), each at its first step.
fn start_round(inner: &Inner, parent: &str) {
    let each = inner.instances.lock().expect("lock")[parent]
        .each
        .expect("a per-target parent");
    let round: Vec<usize> = if each.parallel {
        (each.next..each.count).collect()
    } else {
        vec![each.next]
    };
    let mut ids = Vec::new();
    for n in &round {
        let (cid, _) = new_instance(inner, "desktop-coding", "red");
        inner
            .instances
            .lock()
            .expect("lock")
            .get_mut(&cid)
            .expect("child")
            .target = Some(*n);
        ids.push(cid);
    }
    if let Some(e) = inner
        .instances
        .lock()
        .expect("lock")
        .get_mut(parent)
        .and_then(|p| p.each.as_mut())
    {
        e.next += round.len();
    }
    adopt(inner, parent, ids);
}

/// Tamma #806: a per-target parent's spawn answer, as the bridge builds it
/// (`SubFlowEnvelopeAsync`): every child of the round in `child_states`,
/// ended ones too, and those at a step in `children` with their target and
/// the cell's `index` and `count` inputs.
fn each_answer(inner: &Inner, parent: String, bookmark: String) -> Response {
    let m = inner.instances.lock().expect("lock");
    let each = m[&parent].each.expect("a per-target parent");
    let mut round: Vec<(String, Instance)> = m[&parent]
        .children
        .iter()
        .map(|c| (c.clone(), m[c].clone()))
        .collect();
    drop(m);
    if inner.reask_reversed.load(Ordering::Relaxed) {
        round.reverse();
    }
    let target = |c: &Instance| format!("target-{}", c.target.expect("target"));
    let mut children = Vec::new();
    let mut states = Vec::new();
    for (cid, c) in round {
        let state = if c.finished {
            tamma_brain_protocol::ChildRunState::Ended
        } else if c.pending_wait.is_some() {
            tamma_brain_protocol::ChildRunState::WaitingForPerson
        } else {
            children.push(InternalChildSpawn {
                elsa_instance_id: cid.clone(),
                bookmark_token: c.bookmark.clone(),
                workflow_id: "desktop-coding".into(),
                role: Role::Developer,
                step: step(&c.stage, "the part's step"),
                inputs: Some(
                    [
                        ("index".to_string(), c.target.expect("target").to_string()),
                        ("count".to_string(), each.count.to_string()),
                    ]
                    .into(),
                ),
                reads_stages: None,
                target: Some(target(&c)),
            });
            tamma_brain_protocol::ChildRunState::Running
        };
        let target = Some(target(&c));
        states.push(tamma_brain_protocol::ChildState::new(cid, state, target));
    }
    respond(
        parent,
        bookmark,
        InternalCellDecision::SpawnSubWorkflows {
            stage_id: "fan".into(),
            await_all: true,
            children,
            child_states: Some(states),
            for_each: Some(tamma_brain_protocol::ForEach {
                from_stage: "plan".into(),
                max: 8,
                mode: if each.parallel {
                    tamma_brain_protocol::ForEachMode::Parallel
                } else {
                    tamma_brain_protocol::ForEachMode::Sequential
                },
                on_error: tamma_brain_protocol::ForEachOnError::Continue,
            }),
            output: None,
            count_targets: None,
        },
    )
}

/// Ends an instance with `ended`, as the direct paths do: it is finished
/// (no longer active) and a parent's fan-in reads how it ended.
fn finish(inner: &Inner, id: String, ended: InternalCellDecision) -> Response {
    let bm = advance_bookmark(inner, &id, "done");
    if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
        i.finished = true;
        i.outcome = Some(ended.clone());
    }
    respond(id, bm, ended)
}

/// A `409` as the bridge sends one: `{"error": code}`.
fn bridge_conflict(code: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({ "error": code })),
    )
        .into_response()
}

fn advance_bookmark(inner: &Inner, id: &str, stage: &str) -> String {
    let mut m = inner.instances.lock().expect("lock");
    let i = m.get_mut(id).expect("instance");
    i.stage = stage.into();
    // Like Elsa: every suspension has its own bookmark, even at the same
    // stage again.
    let n = inner.seq.fetch_add(1, Ordering::Relaxed);
    i.prev_bookmark = Some(std::mem::replace(
        &mut i.bookmark,
        format!("bookmark-{id}-{stage}-{n}"),
    ));
    i.bookmark.clone()
}

/// Checks the cell's start ledger `owner_since` for `instance_id` (walking up
/// to its root if it is a child). Returns `true` if `req_owner_since` is older
/// than the current `owner_since` (caller must refuse with `409 run_replaced`).
fn is_owner_replaced(
    db: &Inner,
    tenant: &str,
    instance_id: &str,
    req_owner_since: Option<u64>,
) -> bool {
    let Some(sent) = req_owner_since else {
        return false;
    };
    let root_run_id = {
        let m = db.instances.lock().expect("lock");
        let mut cur = m.get(instance_id);
        let mut depth = 0;
        while let Some(i) = cur {
            if let Some(p) = &i.parent {
                if depth >= 8 {
                    break;
                }
                depth += 1;
                cur = m.get(p);
            } else {
                break;
            }
        }
        cur.and_then(|r| r.root.as_ref()).map(|r| r.0.clone())
    };
    let Some(root_run_id) = root_run_id else {
        return false;
    };
    let ledger = db.start_ledger.lock().expect("lock");
    ledger
        .get(&(tenant.to_string(), root_run_id))
        .is_some_and(|e| e.owner_since > sent)
}

async fn next(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellNextStepRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_NEXT_STEP, &tenant, &req) {
        return fail;
    }
    let db = database_of(&inner);
    let inner = &*inner;
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(inst) = db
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
    if is_owner_replaced(&db, &tenant, &req.elsa_instance_id, req.owner_since) {
        return bridge_conflict("run_replaced");
    }
    if inner.bridge_conflicts.load(Ordering::Relaxed) {
        if inst.finished {
            return bridge_conflict("instance_finished");
        }
        if inst.bookmark != req.bookmark_token || inst.stage != req.stage_id {
            return bridge_conflict("stale_bookmark");
        }
    }
    if inst.finished || inst.bookmark != req.bookmark_token || inst.stage != req.stage_id {
        return StatusCode::CONFLICT.into_response();
    }
    if let Some(d) = inner.next_reply.lock().expect("lock").take() {
        let next_stage = match &d {
            InternalCellDecision::Execute(s) => s.stage_id.as_str(),
            _ => inst.stage.as_str(),
        };
        let bm = advance_bookmark(inner, &req.elsa_instance_id, next_stage);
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
                flow_id: None,
                flow_version: None,
                pack_version: None,
            });
        }
        return respond(
            id,
            bm,
            InternalCellDecision::AwaitHuman(InternalAwaitHuman {
                purpose: None,
                assumptions: None,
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
                        orchestrator: false,
                        approves: false,
                        action_key: None,
                    },
                    WaitOption {
                        id: "deny".into(),
                        label: "Deny".into(),
                        orchestrator: false,
                        approves: false,
                        action_key: None,
                    },
                ],
                action_key: req.receipt.action_key,
                assumed: None,
                assumption_reason: None,
                expires_at_ms: Some(now + 60_000),
                binds: None,
                question_fill: None,
                questions_from: None,
                reads_stages: None,
                answer_stays_local: None,
                measured_failure: None,
            }),
        );
    }
    if req.receipt.action_outcome == Some(ActionOutcome::Denied) {
        // Tamma #803: notes `undo_failed` stand for a refusal whose undo
        // failed. The run ends, and a parent reads how at fan-in.
        let body = (req.receipt.notes.as_deref() == Some("undo_failed")).then_some(
            tamma_brain_protocol::internal::NotDeliveredBody {
                reason_code: tamma_brain_protocol::NotDeliveredReason::UndoFailed,
            },
        );
        let ended = InternalCellDecision::NotDelivered(body);
        let bm = advance_bookmark(inner, &id, "done");
        if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
            i.finished = true;
            i.outcome = Some(ended.clone());
        }
        return respond(id, bm, ended);
    }
    match inst.stage.as_str() {
        "plan" if inst.workflow_id == "desktop-requirements" => {
            let ctx = inst.root.as_ref().and_then(|r| r.3.clone());
            let clarify = req.receipt.requirements.as_ref().and_then(|r| r.verdict)
                == Some(RequirementsVerdict::Clarify);
            if clarify {
                let bm = advance_bookmark(inner, &id, "requirements.ask");
                let wait = InternalAwaitHuman {
                    purpose: None,
                    assumptions: None,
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
                    binds: None,
                    question_fill: None,
                    questions_from: None,
                    reads_stages: None,
                    answer_stays_local: None,
                    measured_failure: None,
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
                    assumptions: None,
                    next_flow: None,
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
                    purpose: None,
                    assumptions: None,
                    wait_id: "wait-reproduce-1".into(),
                    stage_id: "reproduce".into(),
                    kind: HumanWaitKind::Question,
                    reason_code: Some("not_reproduced".into()),
                    question: "The bug did not reproduce.".into(),
                    options: vec![
                        WaitOption {
                            id: "more_info".into(),
                            label: "Add more information".into(),
                            orchestrator: false,
                            approves: false,
                            action_key: None,
                        },
                        WaitOption {
                            id: "no_repro".into(),
                            label: "Go on without a reproduction".into(),
                            orchestrator: false,
                            approves: false,
                            action_key: None,
                        },
                    ],
                    action_key: None,
                    assumed: None,
                    assumption_reason: None,
                    expires_at_ms: None,
                    questions: None,
                    binds: None,
                    question_fill: None,
                    questions_from: None,
                    reads_stages: None,
                    answer_stays_local: None,
                    measured_failure: None,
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
                    assumptions: None,
                    next_flow: None,
                    coding: None,
                    stage_id: Some("complete".into()),
                    document: Some(doc(DocumentKind::Summary, 2210)),
                    assumed: false,
                    next_workflow_id: None,
                    fix: Some(doc(DocumentKind::Patch, 940)),
                    regression_test: Some(doc(DocumentKind::TestReport, 610)),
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
                    assumptions: None,
                    next_flow: None,
                    coding: None,
                    stage_id: None,
                    document: None,
                    assumed: false,
                    next_workflow_id: Some("desktop-debug".into()),
                    fix: None,
                    regression_test: None,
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
                    purpose: None,
                    assumptions: None,
                    wait_id: "wait-green-1".into(),
                    stage_id: "green".into(),
                    kind: HumanWaitKind::Escalation,
                    reason_code: Some("needs_debug".into()),
                    question: "Green failed 3 times. Find the root cause?".into(),
                    options: vec![
                        WaitOption {
                            id: "retry".into(),
                            label: "Retry with the root cause".into(),
                            orchestrator: false,
                            approves: false,
                            action_key: None,
                        },
                        WaitOption {
                            id: "abort".into(),
                            label: "Stop".into(),
                            orchestrator: false,
                            approves: false,
                            action_key: None,
                        },
                    ],
                    action_key: None,
                    assumed: None,
                    assumption_reason: None,
                    expires_at_ms: None,
                    questions: None,
                    binds: None,
                    question_fill: None,
                    questions_from: None,
                    reads_stages: None,
                    answer_stays_local: None,
                    measured_failure: None,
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
                    assumptions: None,
                    next_flow: None,
                    stage_id: Some("complete".into()),
                    document: None,
                    assumed: false,
                    next_workflow_id: None,
                    fix: None,
                    regression_test: None,
                    coding: coding.as_object().cloned(),
                })),
                ctx,
            )
        }
        // Tamma #806: a stage that runs one child flow per target, as many
        // as the plan's receipt counted.
        "plan" if inst.workflow_id == "each-parallel" || inst.workflow_id == "each-sequential" => {
            let count = req.receipt.targets.map_or(3, |n| n as usize);
            if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                i.each = Some(Each {
                    parallel: inst.workflow_id == "each-parallel",
                    count,
                    next: 0,
                });
            }
            start_round(inner, &id);
            let bm = advance_bookmark(inner, &id, "fan");
            each_answer(inner, id, bm)
        }
        // Tamma #798: a `sub_flow` stage runs one child flow.
        "plan" if inst.workflow_id == "subflow-parent" || inst.workflow_id == "list-parent" => {
            let (cid, _) = new_instance(inner, "desktop-coding", "red");
            let bm = advance_bookmark(inner, &id, "fan");
            adopt(inner, &id, vec![cid]);
            subflow_answer(inner, id, bm)
        }
        // A flow whose child fans out in its turn (a refusal two down).
        "plan" if inst.workflow_id == "nested-fanout" => {
            let (cid, cbm) = new_instance(inner, "coding-fanout", "plan");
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
                        workflow_id: "coding-fanout".into(),
                        role: Role::Planner,
                        step: step("plan", "plan the child flow"),
                        inputs: None,
                        reads_stages: None,
                        target: None,
                    }],
                    child_states: None,
                    for_each: None,
                    output: None,
                    count_targets: None,
                },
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
                        inputs: None,
                        reads_stages: None,
                        target: None,
                    }],
                    child_states: None,
                    for_each: None,
                    output: None,
                    count_targets: None,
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
                    inputs: None,
                    reads_stages: None,
                    target: None,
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
                    child_states: None,
                    for_each: None,
                    output: None,
                    count_targets: None,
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
                    flow_id: None,
                    flow_version: None,
                    pack_version: None,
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
        "triage.mark" => finish(inner, id, InternalCellDecision::Complete(None)),
        "fan" => {
            // Tamma #806: `targets` only where the spawn asked for them
            // (`BrainCellBridgeService`: `unexpected_targets`).
            if req.receipt.targets.is_some() && inst.workflow_id != "list-parent" {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "unexpected_targets"})),
                )
                    .into_response();
            }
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
            // The cell's rule (`SubFlowResultOf`, Tamma #803): only a child
            // that ended `complete` is completed; a client that says
            // otherwise is `409 child_outcome_mismatch`.
            let ended: Vec<Option<InternalCellDecision>> = {
                let m = inner.instances.lock().expect("lock");
                req.children
                    .iter()
                    .map(|c| m.get(&c.elsa_instance_id).and_then(|i| i.outcome.clone()))
                    .collect()
            };
            // (A child this mock finished without recording how is left
            // to the claim, as before.)
            for (c, ended) in req.children.iter().zip(&ended) {
                let Some(ended) = ended else { continue };
                let completed = matches!(ended, InternalCellDecision::Complete(_));
                if completed != (c.outcome == ChildOutcome::Completed) {
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "child_outcome_mismatch"})),
                    )
                        .into_response();
                }
            }
            // Tamma #806: one item per child of the round. Only a child that
            // completed succeeds, or fails with `merge_conflict`
            // (`409 child_outcome_mismatch` otherwise).
            if let Some(each) = inst.each {
                let m = inner.instances.lock().expect("lock");
                let items = req.receipt.items.clone().unwrap_or_default();
                let mut failed = false;
                for (c, ended) in req.children.iter().zip(&ended) {
                    let id = format!("target-{}", m[&c.elsa_instance_id].target.expect("target"));
                    let Some(item) = items.iter().find(|i| i.id == id) else {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({"error": "invalid_items"})),
                        )
                            .into_response();
                    };
                    let completed = matches!(ended, Some(InternalCellDecision::Complete(_)));
                    let merge = item.reason_code
                        == Some(tamma_brain_protocol::TargetReasonCode::MergeConflict);
                    if completed
                        != (item.status == tamma_brain_protocol::TargetStatus::Succeeded || merge)
                    {
                        return (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({"error": "child_outcome_mismatch"})),
                        )
                            .into_response();
                    }
                    failed |= item.status != tamma_brain_protocol::TargetStatus::Succeeded;
                }
                drop(m);
                if items.len() != req.children.len() {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"error": "invalid_items"})),
                    )
                        .into_response();
                }
                if !failed && each.next < each.count {
                    start_round(inner, &id);
                    let bm = advance_bookmark(inner, &id, "fan");
                    return each_answer(inner, id, bm);
                }
                return finish(
                    inner,
                    id,
                    if failed {
                        InternalCellDecision::Escalate(EscalationDirective {
                            stage_id: "fan".into(),
                            reason_code: "targets_failed".into(),
                            message: "a part did not succeed".into(),
                        })
                    } else {
                        InternalCellDecision::Complete(None)
                    },
                );
            }
            // A refused delivery in a child ends the parent `not_delivered`,
            // before any route (with `undo_failed` when the child's undo
            // failed).
            if let Some(body) = ended.iter().find_map(|e| match e {
                Some(InternalCellDecision::NotDelivered(body)) => Some(body.clone()),
                _ => None,
            }) {
                return finish(inner, id, InternalCellDecision::NotDelivered(body));
            }
            if req
                .children
                .iter()
                .any(|c| c.outcome != ChildOutcome::Completed)
            {
                return finish(
                    inner,
                    id,
                    InternalCellDecision::Escalate(EscalationDirective {
                        stage_id: "fan".into(),
                        reason_code: "child_not_completed".into(),
                        message: "a child run did not complete".into(),
                    }),
                );
            }
            finish(inner, id, InternalCellDecision::Complete(None))
        }
        _ => StatusCode::CONFLICT.into_response(),
    }
}

async fn respond_wait(
    State(inner): State<Arc<Inner>>,
    tenant: Extension<VerifiedTenant>,
    req: Json<InternalCellRespondRequest>,
) -> Response {
    let resume = req.resume_state.is_some();
    let reply = respond_now(State(inner.clone()), tenant, req).await;
    let gate = {
        let mut g = inner.respond_gate.lock().expect("lock");
        match &*g {
            Some((of_resume, _)) if *of_resume == resume => g.take(),
            _ => None,
        }
    };
    if let Some((_, gate)) = gate {
        gate.held.notify_one();
        gate.opened.notified().await;
    }
    let delay = inner.respond_reply_delay_ms.swap(0, Ordering::Relaxed);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    reply
}

async fn respond_now(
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
    let db = database_of(&inner);
    let Some(inst) = db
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
    if is_owner_replaced(&db, &tenant, &req.elsa_instance_id, req.owner_since) {
        return bridge_conflict("run_replaced");
    }
    if inst.finished && inner.engine_21_endings.load(Ordering::Relaxed) {
        let by_cell = inner
            .ended_by_cell
            .lock()
            .expect("lock")
            .contains(&req.elsa_instance_id);
        return match inst.outcome.clone() {
            Some(ended) if by_cell || req.resume_state.is_some() => {
                ending(req.elsa_instance_id, inst.bookmark, ended, by_cell, None)
            }
            _ => bridge_conflict("instance_finished"),
        };
    }
    // The bridge replays a replayable ending to any respond (a resume or a
    // late answer to a wait), whatever its bookmark: the instance has
    // finished.
    if inst.finished && inner.replay_endings.load(Ordering::Relaxed) {
        if let Some(ended) = inst.outcome.clone() {
            return respond(req.elsa_instance_id, inst.bookmark, ended);
        }
    }
    if inner.bridge_conflicts.load(Ordering::Relaxed) {
        if inst.finished {
            return match inst.outcome.clone() {
                Some(
                    ended @ InternalCellDecision::Halt(HaltReason {
                        code: HaltCode::WaitExpired | HaltCode::RunExpired,
                        ..
                    }),
                ) => respond(req.elsa_instance_id, inst.bookmark, ended),
                _ => bridge_conflict("instance_finished"),
            };
        }
        if inst.bookmark != req.bookmark_token {
            return bridge_conflict("stale_bookmark");
        }
    }
    if req.resume_state.is_some() {
        let moves = inner.resume_moves.lock().expect("lock").take();
        if let Some(d) = moves {
            let stage = match &d {
                InternalCellDecision::Execute(s) => s.stage_id.clone(),
                _ => inst.stage.clone(),
            };
            let bm = advance_bookmark(&inner, &req.elsa_instance_id, &stage);
            if let Some(i) = inner
                .instances
                .lock()
                .expect("lock")
                .get_mut(&req.elsa_instance_id)
            {
                i.pending_wait = None;
            }
            return respond(req.elsa_instance_id, bm, d);
        }
    }
    if inst.bookmark != req.bookmark_token {
        return StatusCode::CONFLICT.into_response();
    }
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    if let Some(rs) = req.resume_state {
        if inst.pending_wait.is_some() {
            return bridge_conflict("not_resumable");
        }
        let mut waits = inner.step_waits.lock().expect("lock");
        match req.step_waits_for_person {
            Some(true) => {
                waits.entry(req.elsa_instance_id.clone()).or_insert(now);
            }
            Some(false) => {
                waits.remove(&req.elsa_instance_id);
            }
            None => {}
        }
        drop(waits);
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
                    flow_id: None,
                    flow_version: None,
                    pack_version: None,
                });
            }
            return respond(
                req.elsa_instance_id,
                bm,
                InternalCellDecision::Halt(HaltReason {
                    code: HaltCode::WaitExpired,
                    message: format!("run {:?} window expired", rs),
                    reason_code: None,
                    open_actions: Vec::new(),
                }),
            );
        }
        // Tamma #798: asking again where a `sub_flow` parent is answers
        // its spawn again, with the same child.
        if (inst.workflow_id == "subflow-parent" || inst.workflow_id == "list-parent")
            && inst.stage == "fan"
        {
            return subflow_answer(&inner, req.elsa_instance_id, inst.bookmark);
        }
        if inst.each.is_some() && inst.stage == "fan" {
            return each_answer(&inner, req.elsa_instance_id, inst.bookmark);
        }
        // The cell answers the step again with its existing bookmark.
        let bm = inst.bookmark.clone();
        if let Some(d) = take_respond_reply(&inner, &req.elsa_instance_id) {
            return respond(req.elsa_instance_id, bm, d);
        }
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
                flow_id: None,
                flow_version: None,
                pack_version: None,
            });
        }
        return respond(
            req.elsa_instance_id,
            bm,
            InternalCellDecision::Execute(step(&inst.stage, "resumed")),
        );
    }
    // Tamma #803: a reason the client could not show the wait stands in
    // for the choice, as the cell takes it.
    let reason = req
        .reason_code
        .and_then(|r| serde_json::to_value(r).ok())
        .and_then(|r| r.as_str().map(str::to_owned));
    let (Some(wait_id), Some(choice)) = (
        req.wait_id.as_deref(),
        req.choice.as_deref().or(reason.as_deref()),
    ) else {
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
            flow_id: None,
            flow_version: None,
            pack_version: None,
        });
    }
    if let Some(d) = take_respond_reply(&inner, &req.elsa_instance_id) {
        return respond(req.elsa_instance_id, bm, d);
    }
    if choice == "deny" {
        return respond(
            req.elsa_instance_id,
            bm,
            InternalCellDecision::NotDelivered(None),
        );
    }
    if inst.workflow_id == "subflow-parent" && inner.wait_answer_spawns.load(Ordering::Relaxed) {
        let (cid, _) = new_instance(&inner, "desktop-coding", "red");
        let bm = advance_bookmark(&inner, &req.elsa_instance_id, "fan");
        adopt(&inner, &req.elsa_instance_id, vec![cid]);
        return subflow_answer(&inner, req.elsa_instance_id, bm);
    }
    respond(
        req.elsa_instance_id,
        bm,
        InternalCellDecision::Execute(step(&inst.stage, "approved")),
    )
}

/// The decision a test set with [`MockCell::respond_with`], if any. A
/// wait becomes the instance's pending wait, as at `next-step`, and an
/// ending finishes it: one an answer made, not the cell's own.
fn take_respond_reply(inner: &Inner, id: &str) -> Option<InternalCellDecision> {
    let d = inner.respond_reply.lock().expect("lock").take()?;
    if let InternalCellDecision::AwaitHuman(ref w) = d {
        if let Some(i) = inner.instances.lock().expect("lock").get_mut(id) {
            i.pending_wait = Some(w.wait_id.clone());
            i.last_wait = Some(w.clone());
        }
    }
    if matches!(
        d,
        InternalCellDecision::Escalate(_)
            | InternalCellDecision::Halt(_)
            | InternalCellDecision::Complete(_)
            | InternalCellDecision::NotDelivered(_)
    ) {
        if let Some(i) = inner.instances.lock().expect("lock").get_mut(id) {
            i.finished = true;
            i.outcome = Some(d.clone());
        }
    }
    Some(d)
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
        history_incomplete: false,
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
    let inner = database_of(&inner);
    let step_waits = inner.step_waits.lock().expect("lock").clone();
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
                step_waits_since_ms: step_waits.get(id).copied(),
                decision: i
                    .last_wait
                    .clone()
                    .filter(|_| human)
                    .map(InternalCellDecision::AwaitHuman),
                decision_unreadable: None,
                decision_unreadable_reason: None,
                child_instance_ids: Some(vec![]),
                child_states: inner.active_child_states.lock().expect("lock").clone(),
                children: inner.active_children.lock().expect("lock").clone(),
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
        more: Some(false),
    })
    .into_response()
}

/// The cell whose runs `inner` has: its own, or another's on one database.
fn database_of(inner: &Arc<Inner>) -> Arc<Inner> {
    let shared = inner.shared.lock().expect("lock").clone();
    shared.unwrap_or_else(|| inner.clone())
}

/// The open runs, the longest waiting (here: the fewest events) first.
async fn open_runs(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellOpenRunsRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_OPEN, &tenant, &req) {
        return fail;
    }
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let inner = database_of(&inner);
    let mut runs: Vec<InternalOpenRun> = inner
        .instances
        .lock()
        .expect("lock")
        .values()
        .filter(|i| !i.finished)
        .filter_map(|i| {
            let (run_id, t, seat, ctx) = i.root.clone()?;
            let human = i.pending_wait.is_some();
            (t == req.caller.tenant_id && seat == req.caller.seat_id).then(|| InternalOpenRun {
                run_id,
                workflow_id: i.workflow_id.clone(),
                workflow_version: "2.3.0".into(),
                flow_id: Some(i.workflow_id.clone()),
                stage_id: i.stage.clone(),
                stage_label: "Ask \u{7}questions".into(),
                waiting_for: if human { "human" } else { "step" }.into(),
                waits_for_person: human,
                wait_kind: human.then(|| "question".into()),
                reason_code: human.then(|| "requirements_questions".into()),
                action_key: None,
                wait_id: None,
                waiting_since_ms: BASE_MS + i.events.len() as u64,
                started_at_ms: BASE_MS,
                run_context: ctx,
            })
        })
        .collect();
    if let Some(extra) = inner.open_extra.lock().expect("lock").clone() {
        runs.extend(extra);
    }
    let at = |r: &InternalOpenRun| (r.waiting_since_ms, r.run_id.clone());
    if let Some(a) = &req.after {
        runs.retain(|r| at(r) > (a.waiting_since_ms, a.run_id.clone()));
    }
    runs.sort_by_key(at);
    let more = runs.len() > tamma_brain_protocol::limits::MAX_OPEN_RUNS;
    runs.truncate(tamma_brain_protocol::limits::MAX_OPEN_RUNS);
    Json(InternalOpenRunsResponse {
        protocol_version: "v1".into(),
        runs,
        more,
    })
    .into_response()
}

/// Where a run stands, as the bridge's `ContinueAsync`: nothing moves.
async fn continue_run(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellContinueRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_CONTINUE, &tenant, &req) {
        return fail;
    }
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    let inner = database_of(&inner);
    // Hold ledger and instances locks together (same order as start_impl) so
    // ownership change and instance decision happen atomically.
    let (
        id,
        inst,
        run_ctx,
        owner_since,
        ret_caps,
        ret_proto,
        delivers_changes,
        approval_changes,
        ret_dev,
        first_spawn,
    ) = {
        let mut ledger = inner.start_ledger.lock().expect("lock");
        let m = inner.instances.lock().expect("lock");
        let id = match req.elsa_instance_id {
            Some(id) => id,
            None => m
                .iter()
                .find(|(_, i)| {
                    i.root.as_ref().is_some_and(|(rid, t, seat, _)| {
                        *rid == req.run_id
                            && *t == tenant
                            && *t == req.caller.tenant_id
                            && *seat == req.caller.seat_id
                    })
                })
                .map(|(id, _)| id.clone())
                .unwrap_or_default(),
        };
        let inst = m.get(&id).cloned();
        let root = inst.as_ref().and_then(|i| match &i.parent {
            Some(p) => m.get(p).and_then(|p| p.root.clone()),
            None => i.root.clone(),
        });
        drop(m);
        let Some((root_run_id, t, seat, run_ctx)) = root else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "unknown_instance"})),
            )
                .into_response();
        };
        let theirs = t == tenant && t == req.caller.tenant_id && seat == req.caller.seat_id;
        let (Some(inst), true) = (inst, theirs) else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "unknown_instance"})),
            )
                .into_response();
        };
        if inst.finished {
            return match inst.outcome {
                Some(ended) => ending(id, inst.bookmark, ended, false, None),
                None => bridge_conflict("instance_finished"),
            };
        }
        let (owner_since, ret_caps, ret_proto, delivers_changes, approval_changes, ret_dev) =
            if let Some(entry) = ledger.get_mut(&(tenant.clone(), root_run_id.clone())) {
                let next_since = now
                    .max(entry.owner_since.saturating_add(1))
                    .max(req.owner_since.unwrap_or(0).saturating_add(1));
                entry.owner_since = next_since;
                if let Some(dev_tag) = req.start_device {
                    entry.start_device = Some(dev_tag);
                }
                (
                    Some(next_since),
                    entry.capabilities.clone().or_else(|| Some(Vec::new())),
                    entry.protocol_version.clone().or_else(|| Some("v2".into())),
                    entry.delivers_changes,
                    entry.approval_changes,
                    entry.start_device.clone(),
                )
            } else {
                let next_since = now.max(req.owner_since.unwrap_or(0).saturating_add(1));
                (
                    Some(next_since),
                    Some(Vec::new()),
                    Some("v2".into()),
                    None,
                    None,
                    req.start_device,
                )
            };
        let first_spawn = ledger
            .get(&(tenant.clone(), root_run_id))
            .and_then(|e| e.first_spawn.clone());
        (
            id,
            inst,
            run_ctx,
            owner_since,
            ret_caps,
            ret_proto,
            delivers_changes,
            approval_changes,
            ret_dev,
            first_spawn,
        )
    };
    let decision = if inst.pending_wait.is_some() {
        let wait = inst.last_wait.expect("the open question");
        InternalCellDecision::AwaitHuman(wait)
    } else if inst.stage == "fan" {
        if let Some(spawn_dec) = first_spawn {
            spawn_dec
        } else {
            let resp = if inst.each.is_some() {
                each_answer(&inner, id.clone(), inst.bookmark.clone())
            } else {
                subflow_answer(&inner, id.clone(), inst.bookmark.clone())
            };
            // Attach ownership metadata for stable-starts continue.
            if let Ok(bytes) = to_bytes(resp.into_body(), MAX_BODY_BYTES).await {
                if let Ok(mut d) = serde_json::from_slice::<InternalCellDirectiveResponse>(&bytes) {
                    d.owner_since = owner_since;
                    d.capabilities = ret_caps;
                    d.protocol_version = ret_proto;
                    d.delivers_changes = delivers_changes;
                    d.approval_changes = approval_changes;
                    d.start_device = ret_dev;
                    return Json(d).into_response();
                }
            }
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    } else {
        let again = step(&inst.stage, "where it stands");
        InternalCellDecision::Execute(again)
    };
    with_start_meta(
        InternalCellDirectiveResponse {
            delivers_changes,
            approval_changes,
            ..directive(id, inst.bookmark, decision, run_ctx)
        },
        None,
        ret_dev,
        ret_caps,
        ret_proto,
        owner_since,
    )
}

async fn cancel(
    State(inner): State<Arc<Inner>>,
    Extension(VerifiedTenant(tenant)): Extension<VerifiedTenant>,
    Json(req): Json<InternalCellCancelRequest>,
) -> Response {
    if let Some(fail) = record(&inner, PATH_CANCEL, &tenant, &req) {
        return fail;
    }
    let inner = database_of(&inner);
    let mut ledger = inner.start_ledger.lock().expect("lock");
    let mut m = inner.instances.lock().expect("lock");
    // Without an instance: the seat's root run of that id.
    let instance_id = req.elsa_instance_id.clone().unwrap_or_else(|| {
        m.iter()
            .find(|(_, i)| i.root.as_ref().is_some_and(|r| r.0 == req.run_id))
            .map(|(id, _)| id.clone())
            .unwrap_or_default()
    });
    let Some(i) = m.get(&instance_id) else {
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
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown_instance"})),
        )
            .into_response();
    }
    if let Some(sent) = req.owner_since {
        if ledger
            .get(&(tenant.clone(), run_id.clone()))
            .is_some_and(|e| e.owner_since > sent)
        {
            return bridge_conflict("run_replaced");
        }
    }
    let ctx = if is_child { None } else { ctx };
    let bookmark = i.bookmark.clone();
    let children = i.children.clone();
    if let Some(d) = inner.cancel_reply.lock().expect("lock").take() {
        if matches!(d, InternalCellDecision::NotDelivered(_)) {
            if let Some(body) = inner.not_delivered_body.lock().expect("lock").take() {
                let mut v = serde_json::to_value(InternalCellDirectiveResponse {
                    run_context: ctx,
                    elsa_instance_id: instance_id.clone(),
                    bookmark_token: bookmark,
                    workflow_version: "2.3.0".into(),
                    pack_version: "tamma-elsa@46".into(),
                    decision: d,
                    delivers_changes: None,
                    approval_changes: None,
                    ended_by_cell: None,
                    accepted_open_findings: None,
                    done_actions: Vec::new(),
                    repeated: None,
                    start_device: None,
                    capabilities: None,
                    protocol_version: None,
                    owner_since: None,
                })
                .expect("json");
                v["decision"]["body"] = body;
                if let Some(other) = inner.duplicate_instance_id.lock().expect("lock").take() {
                    let raw = v.to_string();
                    let raw = format!(
                        "{{\"elsa_instance_id\":{},{}",
                        Value::String(other),
                        &raw[1..]
                    );
                    return (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        raw,
                    )
                        .into_response();
                }
                return Json(v).into_response();
            }
        }
        return respond_ctx(instance_id.clone(), bookmark, d, ctx);
    }
    let engine_21 = inner.engine_21_endings.load(Ordering::Relaxed);
    if i.finished {
        if engine_21 {
            let by_cell = inner
                .ended_by_cell
                .lock()
                .expect("lock")
                .contains(&instance_id);
            if let Some(d) = i.outcome.clone() {
                return ending(instance_id.clone(), bookmark, d, by_cell, ctx);
            }
        }
        return match i.outcome.clone() {
            Some(d) => respond_ctx(instance_id.clone(), bookmark, d, ctx),
            None => StatusCode::CONFLICT.into_response(),
        };
    }
    let halted = InternalCellDecision::Halt(HaltReason {
        code: HaltCode::Cancelled,
        message: "cancelled by the user".into(),
        reason_code: None,
        open_actions: Vec::new(),
    });
    // Cancelling a parent halts its unfinished children too.
    for id in children.iter().chain([&instance_id]) {
        if let Some(i) = m.get_mut(id).filter(|i| !i.finished) {
            i.finished = true;
            i.outcome = Some(halted.clone());
            inner.ended_by_cell.lock().expect("lock").insert(id.clone());
        }
    }
    if !is_child {
        if let Some(e) = ledger.get_mut(&(tenant, run_id)) {
            e.state = MockStartState::Ended;
        }
    }
    if engine_21 {
        return ending(instance_id.clone(), bookmark, halted, true, ctx);
    }
    respond_ctx(instance_id.clone(), bookmark, halted, ctx)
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
