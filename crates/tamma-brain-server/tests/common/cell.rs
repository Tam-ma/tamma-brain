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

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU16, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use tamma_brain_core::cells::{CellServiceKey, SignedRequest};
use tamma_brain_protocol::{
    internal::{
        InternalCellDecision, InternalCellDirectiveResponse, InternalCellEvaluateRequest,
        InternalCellNextStepRequest, InternalCellOrcRequest, InternalCellStartRequest,
        InternalChildSpawn, InternalStep, HEADER_CELL_ID, HEADER_POOL, HEADER_SIG,
        HEADER_TENANT_ID, HEADER_TS, PATH_EVALUATE, PATH_NEXT_STEP, PATH_ORC_DECIDE, PATH_START,
    },
    CellPool, ChildOutcome, EvaluateResponse, ExactCall, GateVerdict, ModelTier, OrcDecideResponse,
    Role,
};

use super::{Clock, BASE_MS};

pub const MOCK_BRIEF_MARKER: &str = "Elsa activity brief";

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
        });
        let app = Router::new()
            .route(PATH_START, post(handle))
            .route(PATH_NEXT_STEP, post(handle))
            .route(PATH_EVALUATE, post(handle))
            .route(PATH_ORC_DECIDE, post(handle))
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

    /// Every instance id and bookmark this cell has issued.
    pub fn internals(&self) -> Vec<String> {
        let m = self.inner.instances.lock().expect("lock");
        m.iter()
            .flat_map(|(id, i)| [id.clone(), i.bookmark.clone()])
            .collect()
    }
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
            max_turns: 8,
        }],
        max_retries: 2,
    }
}

fn reject(inner: &Inner, status: StatusCode) -> Response {
    inner.rejected.fetch_add(1, Ordering::Relaxed);
    (status, Json(json!({"error": "refused"}))).into_response()
}

async fn handle(
    State(inner): State<Arc<Inner>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    // Pool enforcement first: a cell only ever serves its own pool.
    if h(HEADER_POOL) != inner.pool.as_str() || h(HEADER_CELL_ID) != inner.cell_id {
        return reject(&inner, StatusCode::FORBIDDEN);
    }
    let Ok(ts) = h(HEADER_TS).parse::<u64>() else {
        return reject(&inner, StatusCode::UNAUTHORIZED);
    };
    let now = inner.clock.get().map(|c| c()).unwrap_or(BASE_MS);
    let path = uri.path().to_string();
    let tenant = h(HEADER_TENANT_ID).to_string();
    let signed = SignedRequest {
        method: "POST",
        path: &path,
        pool: inner.pool,
        cell_id: &inner.cell_id,
        tenant_id: &tenant,
        body: &body,
    };
    if !inner.key.verify(&signed, ts, h(HEADER_SIG), now, 30_000) {
        return reject(&inner, StatusCode::UNAUTHORIZED);
    }
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    inner.hits.lock().expect("lock").push(Hit {
        path: path.clone(),
        tenant_id: tenant.clone(),
        body: value,
    });
    let fail = inner.fail_with.swap(0, Ordering::Relaxed);
    if fail != 0 {
        return StatusCode::from_u16(fail)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response();
    }
    match path.as_str() {
        PATH_START => start(&inner, &body, &tenant),
        PATH_NEXT_STEP => next(&inner, &body, &tenant),
        PATH_EVALUATE => {
            let Ok(req) = serde_json::from_slice::<InternalCellEvaluateRequest>(&body) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if req.caller.tenant_id != tenant
                || !known(&inner, &req.elsa_instance_id, &req.bookmark_token)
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
        PATH_ORC_DECIDE => {
            let Ok(req) = serde_json::from_slice::<InternalCellOrcRequest>(&body) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if !known(&inner, &req.elsa_instance_id, &req.bookmark_token) {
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
        _ => StatusCode::NOT_FOUND.into_response(),
    }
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
    inner.instances.lock().expect("lock").insert(
        id.clone(),
        Instance {
            workflow_id: workflow_id.into(),
            bookmark: bookmark.clone(),
            stage: stage.into(),
            children: vec![],
        },
    );
    (id, bookmark)
}

fn respond(id: String, bookmark: String, decision: InternalCellDecision) -> Response {
    Json(InternalCellDirectiveResponse {
        elsa_instance_id: id,
        bookmark_token: bookmark,
        workflow_version: "2.3.0".into(),
        pack_version: "tamma-elsa@46".into(),
        decision,
    })
    .into_response()
}

fn start(inner: &Inner, body: &[u8], tenant: &str) -> Response {
    let Ok(req) = serde_json::from_slice::<InternalCellStartRequest>(body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if req.caller.tenant_id != tenant || req.caller.pool != inner.pool {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if req.workflow_id == "unknown-workflow" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (id, bookmark) = new_instance(inner, &req.workflow_id, "plan");
    respond(
        id,
        bookmark,
        InternalCellDecision::Execute(step("plan", &req.issue.title)),
    )
}

fn advance_bookmark(inner: &Inner, id: &str, stage: &str) -> String {
    let mut m = inner.instances.lock().expect("lock");
    let i = m.get_mut(id).expect("instance");
    i.stage = stage.into();
    i.bookmark = format!("bookmark-{id}-{stage}");
    i.bookmark.clone()
}

fn next(inner: &Inner, body: &[u8], tenant: &str) -> Response {
    let Ok(req) = serde_json::from_slice::<InternalCellNextStepRequest>(body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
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
        return StatusCode::NOT_FOUND.into_response();
    };
    if inst.bookmark != req.bookmark_token || inst.stage != req.stage_id {
        return StatusCode::CONFLICT.into_response();
    }
    // The gateway must never forward raw completion proofs.
    if !req.receipt.child_summaries.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let id = req.elsa_instance_id.clone();
    match inst.stage.as_str() {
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
            if let Some(i) = inner.instances.lock().expect("lock").get_mut(&id) {
                i.children = child_ids;
            }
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
            respond(id, bm, InternalCellDecision::Complete)
        }
        "fan" => {
            let mut got: Vec<String> = req
                .children
                .iter()
                .filter(|c| c.outcome == ChildOutcome::Completed)
                .map(|c| c.elsa_instance_id.clone())
                .collect();
            got.sort();
            let mut want = inst.children.clone();
            want.sort();
            if got != want {
                return StatusCode::CONFLICT.into_response();
            }
            let bm = advance_bookmark(inner, &id, "done");
            respond(id, bm, InternalCellDecision::Complete)
        }
        _ => StatusCode::CONFLICT.into_response(),
    }
}
