//! In-process test harness. All key material is generated at runtime.
#![allow(dead_code)]

pub mod blocks;
pub mod cell;
pub mod github;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use axum::{
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
    Router,
};
use ed25519_dalek::SigningKey;
use http_body_util::BodyExt;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{
        client, BootstrapPolicy, DeviceRegistry, InMemoryDeviceRegistry, ReplayCache, ReplayStore,
        SeatClaims, SeatVerifier,
    },
    cells::CellDirectory,
    limits::{AnomalyConfig, RateConfig},
    store::{IdempotencyStore, InMemoryAuditBackend, InMemoryIdempotencyStore},
    token::TokenCodec,
    util::{b64e, sha256},
    watermark::Watermarker,
};
use tamma_brain_protocol::{
    CellPool, SeatTier, CAPABILITY_OPTIONAL_MAX_TURNS, CLIENT_CAPABILITIES_HEADER, DPOP_HEADER,
    GATEWAY_CAPABILITIES_HEADER,
};
use tamma_brain_server::{
    backend::ElsaCellSettings,
    build_router,
    client_version::PlainVersion,
    state::{ClosedPoolWaitConfig, ReadinessCheck},
    AppState, BrainSettings,
};
use tower::ServiceExt;

pub const BASE_MS: u64 = 1_800_000_000_000;

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct Options {
    pub initial_ms: u64,
    pub rate: RateConfig,
    /// The extra bucket of owner-made test seats.
    pub test_seat_rate: RateConfig,
    pub anomaly: AnomalyConfig,
    /// `None`: the stand-in cells of `pools`, which are added to `cells`.
    pub cell_settings: Option<ElsaCellSettings>,
    /// Replicas share them. `None`: a new pair.
    pub pools: Option<cell::Pools>,
    pub cells: Arc<CellDirectory>,
    /// Shared identity for simulating several replicas of one deployment.
    pub replica: Option<ReplicaIdentity>,
    /// Shared Redis stores (replay, idempotency, devices) + `/readyz` probe.
    pub redis: Option<tamma_brain_redis::RedisStores>,
    /// The idempotency store, when neither Redis nor the in-memory default.
    pub idempotency: Option<Arc<dyn IdempotencyStore>>,
    /// GitHub App settings (unconfigured by default: its endpoints answer 503).
    pub github: tamma_brain_server::github::GitHubSettings,
    /// Read the wall clock instead of the controllable one. For tests against
    /// real cells, which refuse signatures older than their freshness window.
    pub live_clock: bool,
    /// Lowest supported Tamma Desktop version (`None` = off).
    pub min_desktop_version: Option<PlainVersion>,
    /// Lowest Tamma Desktop version allowed to start new runs (`None` = off).
    pub min_desktop_version_start: Option<PlainVersion>,
    /// First Tamma Desktop version that can pause a run for an update (`None` = off).
    pub desktop_pause_version: Option<PlainVersion>,
    /// The runs of `blocks.v1` are switched on (off by default, as in
    /// production).
    pub blocks_v1: bool,
    /// Closed-pool wait policy (off by default in the test harness so existing
    /// offline-cell tests return `503` immediately).
    pub closed_pool_wait: ClosedPoolWaitConfig,
}

/// Key material every replica of one deployment shares. Generated at runtime.
#[derive(Clone)]
pub struct ReplicaIdentity {
    pub issuer: SigningKey,
    pub run_token_material: Vec<u8>,
    /// A rotation: this key (kid 1) still opens earlier tokens and
    /// `run_token_material` (kid 2) seals.
    pub previous_run_token_material: Option<Vec<u8>>,
    pub watermark_material: Vec<u8>,
}

impl ReplicaIdentity {
    pub fn generate() -> Self {
        Self {
            issuer: SigningKey::generate(&mut OsRng),
            run_token_material: rand::random::<[u8; 32]>().to_vec(),
            previous_run_token_material: None,
            watermark_material: rand::random::<[u8; 32]>().to_vec(),
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            initial_ms: BASE_MS,
            rate: RateConfig {
                burst: 10_000,
                per_second: 10_000.0,
            },
            test_seat_rate: RateConfig::TEST_SEAT,
            anomaly: AnomalyConfig {
                max_run_starts: 100_000,
                ..AnomalyConfig::default()
            },
            cell_settings: None,
            pools: None,
            cells: Arc::new(CellDirectory::default()),
            replica: None,
            redis: None,
            idempotency: None,
            github: tamma_brain_server::github::GitHubSettings::unconfigured(),
            live_clock: false,
            min_desktop_version: None,
            min_desktop_version_start: None,
            desktop_pause_version: None,
            blocks_v1: false,
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: std::time::Duration::ZERO,
                ..ClosedPoolWaitConfig::default()
            },
        }
    }
}

pub struct Harness {
    pub router: Router,
    pub state: AppState,
    pub issuer: SigningKey,
    /// The stand-in cells, unless the test brought its own.
    pub pools: Option<cell::Pools>,
    pub admin_bearer: String,
    pub audit: Arc<InMemoryAuditBackend>,
    now_ms: Arc<AtomicU64>,
    live_clock: bool,
}

/// The controllable clock, or the wall clock when `live`.
fn read_clock(now_ms: &AtomicU64, live: bool) -> u64 {
    if live {
        tamma_brain_core::now_ms()
    } else {
        now_ms.load(Ordering::Relaxed)
    }
}

pub struct Client<'a> {
    pub h: &'a Harness,
    pub bearer: String,
    pub device: SigningKey,
    pub device_id: String,
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub raw: Vec<u8>,
}

impl Harness {
    pub fn new() -> Self {
        Self::with(Options::default())
    }

    pub fn with(opts: Options) -> Self {
        let issuer = opts
            .replica
            .as_ref()
            .map(|r| r.issuer.clone())
            .unwrap_or_else(|| SigningKey::generate(&mut OsRng));
        let (tokens, watermark) = match &opts.replica {
            Some(r) => (
                match &r.previous_run_token_material {
                    None => TokenCodec::new(vec![(1, r.run_token_material.clone())], 1),
                    Some(previous) => TokenCodec::new(
                        vec![(1, previous.clone()), (2, r.run_token_material.clone())],
                        2,
                    ),
                }
                .expect("tokens"),
                Watermarker::new(&r.watermark_material).expect("watermark"),
            ),
            None => (TokenCodec::generate(1), Watermarker::generate()),
        };
        let readiness: Vec<ReadinessCheck> = match &opts.redis {
            Some(r) => {
                let shared = r.shared.clone();
                vec![ReadinessCheck::new("redis", move || shared.ping())]
            }
            None => Vec::new(),
        };
        let devices: Arc<dyn DeviceRegistry> = match &opts.redis {
            Some(r) => r.devices.clone(),
            None => Arc::new(InMemoryDeviceRegistry::new(4)),
        };
        let replay_store: Arc<dyn ReplayStore> = match &opts.redis {
            Some(r) => r.replay.clone(),
            None => Arc::new(ReplayCache::new(100_000)),
        };
        let idempotency: Arc<dyn IdempotencyStore> = match (&opts.idempotency, &opts.redis) {
            (Some(i), _) => i.clone(),
            (None, Some(r)) => r.idempotency.clone(),
            (None, None) => Arc::new(InMemoryIdempotencyStore::new(15 * 60_000)),
        };
        let (cell_settings, pools) = match opts.cell_settings {
            Some(s) => (s, None),
            None => {
                let pools = opts.pools.unwrap_or_else(cell::Pools::start);
                pools.join(&opts.cells);
                (pools.settings(), Some(pools))
            }
        };
        let admin_bearer = b64e(&rand::random::<[u8; 32]>());
        let mut keys = HashMap::new();
        keys.insert("test-kid".to_string(), issuer.verifying_key());
        let now_ms = Arc::new(AtomicU64::new(opts.initial_ms));
        let clock_ms = now_ms.clone();
        let live_clock = opts.live_clock;
        let audit = Arc::new(InMemoryAuditBackend::default());
        let (state, _audit_task) = AppState::new(BrainSettings {
            tokens,
            watermark,
            seats: SeatVerifier::new("tamma-id", "tamma-brain", keys),
            devices,
            device_bootstrap: BootstrapPolicy::AllowFirstDevice,
            rate: opts.rate,
            test_seat_rate: opts.test_seat_rate,
            anomaly: opts.anomaly,
            dpop_max_skew_ms: 60_000,
            replay_store,
            idempotency,
            audit_backend: audit.clone(),
            admin_token_sha256: Some(sha256(&[admin_bearer.as_bytes()])),
            clock: Arc::new(move || read_clock(&clock_ms, live_clock)),
            cell_settings,
            cells: opts.cells,
            readiness,
            github: opts.github,
            min_desktop_version: opts.min_desktop_version,
            min_desktop_version_start: opts.min_desktop_version_start,
            desktop_pause_version: opts.desktop_pause_version,
            blocks_v1: opts.blocks_v1,
            closed_pool_wait: opts.closed_pool_wait,
        });
        let h = Self {
            router: build_router(state.clone()),
            state,
            issuer,
            pools,
            admin_bearer,
            audit,
            now_ms,
            live_clock,
        };
        for c in h.pools.iter().flat_map(|p| [&p.desktop, &p.saas]) {
            c.set_clock(h.clock());
        }
        h
    }

    pub fn now(&self) -> u64 {
        read_clock(&self.now_ms, self.live_clock)
    }

    pub fn advance(&self, ms: u64) {
        self.now_ms.fetch_add(ms, Ordering::Relaxed);
    }

    /// Set the clock back `ms` (a clock that jumped ahead, corrected).
    pub fn set_back(&self, ms: u64) {
        self.now_ms.fetch_sub(ms, Ordering::Relaxed);
    }

    /// The harness clock, for loopback mock services.
    pub fn clock(&self) -> Clock {
        let clock_ms = self.now_ms.clone();
        let live = self.live_clock;
        Arc::new(move || read_clock(&clock_ms, live))
    }

    pub fn bearer_for(&self, tenant: &str, seat: &str, tier: SeatTier, tamma_ai: bool) -> String {
        self.bearer_on(tenant, seat, tier, tamma_ai, CellPool::Desktop)
    }

    pub fn bearer_on(
        &self,
        tenant: &str,
        seat: &str,
        tier: SeatTier,
        tamma_ai: bool,
        surface: CellPool,
    ) -> String {
        self.mint_bearer(tenant, seat, tier, tamma_ai, surface, false)
    }

    /// A bearer for an owner-made test seat (`test_seat: true`).
    pub fn test_seat_bearer(
        &self,
        tenant: &str,
        seat: &str,
        tier: SeatTier,
        tamma_ai: bool,
    ) -> String {
        self.mint_bearer(tenant, seat, tier, tamma_ai, CellPool::Desktop, true)
    }

    fn mint_bearer(
        &self,
        tenant: &str,
        seat: &str,
        tier: SeatTier,
        tamma_ai: bool,
        surface: CellPool,
        test_seat: bool,
    ) -> String {
        client::mint_seat_jwt(
            &self.issuer,
            "test-kid",
            &SeatClaims {
                iss: "tamma-id".into(),
                aud: "tamma-brain".into(),
                sub: seat.into(),
                tid: tenant.into(),
                exp: self.now() / 1000 + tamma_brain_core::auth::MAX_SEAT_BEARER_TTL_S,
                iat: self.now() / 1000,
                nbf: None,
                seat_tier: tier,
                tamma_ai_enabled: tamma_ai,
                cnf: None,
                surface,
                test_seat,
            },
        )
    }

    /// Every answer under `/v1/workflows/` must list what the gateway takes
    /// (tests/gateway_capabilities.rs); checked here, so also on real cells.
    pub async fn send(&self, req: Request<Body>) -> Resp {
        let path = req.uri().path().to_string();
        let resp = self.router.clone().oneshot(req).await.expect("infallible");
        let status = resp.status();
        let headers = resp.headers().clone();
        let lists: Vec<_> = headers
            .get_all(GATEWAY_CAPABILITIES_HEADER)
            .iter()
            .collect();
        if path.starts_with("/v1/workflows/") {
            let on = if self.state.blocks_v1 {
                ",blocks_v1"
            } else {
                ""
            };
            assert_eq!(
                lists,
                [&format!("refusal_tool_hash,requirements_settled_by,open_runs,step_waits_for_person,continue_run,approval_changes{on}")],
                "{path}: HTTP {status}"
            );
        } else {
            assert!(lists.is_empty(), "{path}: HTTP {status}: {lists:?}");
        }
        // As a connection does it: a part is let go of before the next one.
        // An answer about a run waits for that.
        let (mut answer, mut raw) = (resp.into_body(), Vec::new());
        while let Some(part) = answer.frame().await {
            if let Some(part) = part.expect("body").data_ref() {
                raw.extend_from_slice(part);
            }
        }
        let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        Resp {
            status,
            headers,
            body,
            raw,
        }
    }

    pub async fn get(&self, path: &str) -> Resp {
        self.send(
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("req"),
        )
        .await
    }

    pub async fn admin(&self, method: Method, path: &str, body: Option<Value>) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.admin_bearer));
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        self.send(b.body(body).expect("req")).await
    }

    /// A paid, Tamma-AI-enabled seat with a registered device.
    pub async fn client(&self, tenant: &str, seat: &str) -> Client<'_> {
        let c = self.unregistered(tenant, seat, SeatTier::Pro, true);
        let r = c.register().await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "register: {}",
            shown(&r.body)
        );
        c
    }

    pub fn unregistered(
        &self,
        tenant: &str,
        seat: &str,
        tier: SeatTier,
        tamma_ai: bool,
    ) -> Client<'_> {
        Client {
            h: self,
            bearer: self.bearer_for(tenant, seat, tier, tamma_ai),
            device: SigningKey::generate(&mut OsRng),
            device_id: format!("dev-{seat}"),
        }
    }

    /// A paid owner-made test seat (`test_seat: true`) with a registered device.
    pub async fn test_seat_client(&self, tenant: &str, seat: &str) -> Client<'_> {
        let c = Client {
            h: self,
            bearer: self.test_seat_bearer(tenant, seat, SeatTier::Pro, true),
            device: SigningKey::generate(&mut OsRng),
            device_id: format!("dev-{seat}"),
        };
        let r = c.register().await;
        assert_eq!(r.status, StatusCode::CREATED, "register: {}", r.body);
        c
    }

    /// A paid seat on `surface` with a registered device.
    pub async fn client_on(&self, tenant: &str, seat: &str, surface: CellPool) -> Client<'_> {
        let c = Client {
            h: self,
            bearer: self.bearer_on(tenant, seat, SeatTier::Pro, true, surface),
            device: SigningKey::generate(&mut OsRng),
            device_id: format!("dev-{seat}"),
        };
        let r = c.register().await;
        assert_eq!(r.status, StatusCode::CREATED, "register: {}", r.body);
        c
    }
}

impl<'a> Client<'a> {
    /// Same seat and device, but a bearer issued for another surface.
    pub fn on_surface(&self, surface: CellPool) -> Client<'a> {
        let claims_tenant_seat = self.h.state.auth.seats.verify(&self.bearer, self.h.now());
        let sc = claims_tenant_seat.expect("own bearer verifies");
        Client {
            h: self.h,
            bearer: self
                .h
                .bearer_on(&sc.tid, &sc.sub, sc.seat_tier, sc.tamma_ai_enabled, surface),
            device: self.device.clone(),
            device_id: self.device_id.clone(),
        }
    }

    /// Same seat, device and surface, with a bearer issued now (as a real
    /// client refreshes it; a bearer lives at most an hour).
    pub fn refreshed(&self) -> Client<'a> {
        let payload = self.bearer.split('.').nth(1).expect("jwt payload");
        let sc: tamma_brain_core::auth::SeatClaims =
            serde_json::from_slice(&tamma_brain_core::util::b64d(payload).expect("base64url"))
                .expect("claims");
        Client {
            h: self.h,
            bearer: self.h.bearer_on(
                &sc.tid,
                &sc.sub,
                sc.seat_tier,
                sc.tamma_ai_enabled,
                sc.surface,
            ),
            device: self.device.clone(),
            device_id: self.device_id.clone(),
        }
    }

    pub fn proof(&self, method: &str, path: &str) -> String {
        client::dpop_proof(
            &self.device,
            &self.device_id,
            method,
            path,
            &self.bearer,
            self.h.now(),
        )
    }

    pub async fn register(&self) -> Resp {
        let path = "/v1/devices/register";
        let body = json!({
            "device_id": self.device_id,
            "public_key": b64e(self.device.verifying_key().as_bytes()),
            "label": "test device",
        });
        self.raw_post(path, body, Some(self.proof("POST", path)))
            .await
    }

    pub async fn post(&self, path: &str, body: Value) -> Resp {
        let proof = self.proof("POST", path);
        self.raw_post(path, body, Some(proof)).await
    }

    pub async fn post_with_headers(
        &self,
        path: &str,
        body: Value,
        extra_headers: &[(&str, &str)],
    ) -> Resp {
        let proof = self.proof("POST", path);
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.bearer))
            .header("content-type", "application/json")
            .header(DPOP_HEADER, proof);
        let own = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(CLIENT_CAPABILITIES_HEADER));
        if !own {
            b = current_client(b, path);
        }
        for (k, v) in extra_headers {
            b = b.header(*k, *v);
        }
        self.h
            .send(b.body(Body::from(body.to_string())).expect("req"))
            .await
    }

    /// POST `body` exactly as written (a body `Value` cannot hold, such as
    /// a repeated key).
    pub async fn post_text(&self, path: &str, body: &str) -> Resp {
        let b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.bearer))
            .header("content-type", "application/json")
            .header(DPOP_HEADER, self.proof("POST", path));
        self.h
            .send(
                current_client(b, path)
                    .body(Body::from(body.to_string()))
                    .expect("req"),
            )
            .await
    }

    pub async fn raw_post(&self, path: &str, body: Value, proof: Option<String>) -> Resp {
        let b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.bearer))
            .header("content-type", "application/json");
        self.post_built(current_client(b, path), body, proof).await
    }

    /// POST as a client older than Tamma Desktop 0.1.67: no capabilities
    /// beyond what `body` declares.
    pub async fn post_as_old_client(&self, path: &str, body: Value) -> Resp {
        let b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.bearer))
            .header("content-type", "application/json");
        let proof = self.proof("POST", path);
        self.post_built(b, body, Some(proof)).await
    }

    async fn post_built(
        &self,
        mut b: axum::http::request::Builder,
        body: Value,
        proof: Option<String>,
    ) -> Resp {
        if let Some(p) = proof {
            b = b.header(DPOP_HEADER, p);
        }
        self.h
            .send(b.body(Body::from(body.to_string())).expect("req"))
            .await
    }

    /// `GET path` with the bearer, `proof` as the DPoP header (if any) and
    /// `headers`, exactly as given.
    pub async fn get_with(
        &self,
        path: &str,
        proof: Option<String>,
        headers: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.bearer));
        if let Some(p) = proof {
            b = b.header(DPOP_HEADER, p);
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.h.send(b.body(Body::empty()).expect("req")).await
    }

    /// `GET /v1/workflows/catalog` as a current protocol v2 client, with
    /// `headers` added.
    pub async fn catalog_with(&self, headers: &[(&str, &str)]) -> Resp {
        let path = tamma_brain_protocol::WORKFLOW_CATALOG_PATH;
        let mut all = vec![
            ("x-tamma-protocol-version", "v2"),
            (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
        ];
        all.extend_from_slice(headers);
        self.get_with(path, Some(self.proof("GET", path)), &all)
            .await
    }

    pub async fn catalog(&self) -> Resp {
        self.catalog_with(&[]).await
    }

    pub async fn start(&self, workflow: &str) -> Resp {
        self.post(
            "/v1/workflows/start",
            json!({"workflow_id": workflow, "issue": issue()}),
        )
        .await
    }

    /// Start a run as a protocol v2 client.
    pub async fn start_v2(&self, workflow: &str) -> Resp {
        self.post(
            "/v1/workflows/start",
            json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2"}),
        )
        .await
    }

    /// The capabilities a run keeps from its start (Tamma engine 17-19's
    /// `read_only_steps`, `pr_delivery`, `preview_teardown`, `local_flows`),
    /// with `optional_max_turns`, as a client that declared them sends them
    /// on every later call; `None` for a run that keeps none (or a token
    /// this gateway cannot open).
    fn run_capabilities(&self, token: &Value) -> Option<String> {
        let claims = self
            .h
            .state
            .engine
            .tokens()
            .open_unchecked_expiry(token.as_str()?)
            .ok()?;
        let kept: Vec<&str> = tamma_brain_protocol::SEALED_STEP_CAPABILITIES
            .iter()
            .enumerate()
            .filter(|(i, _)| claims.sealed_capabilities & (1u8 << i) != 0)
            .map(|(_, c)| *c)
            .collect();
        (!kept.is_empty()).then(|| format!("{CAPABILITY_OPTIONAL_MAX_TURNS}, {}", kept.join(", ")))
    }

    /// POST a later call (next-step, respond) of the run `body["run_token"]`
    /// names, declaring what its start declared, as [`Client::next`] and
    /// [`Client::respond`] do. `post` sends no header, for the cases that
    /// leave it out.
    pub async fn post_run(&self, path: &str, body: Value) -> Resp {
        let token = body["run_token"].clone();
        self.post_for_run(path, &token, body).await
    }

    async fn post_for_run(&self, path: &str, token: &Value, body: Value) -> Resp {
        match self.run_capabilities(token) {
            Some(caps) => {
                self.post_with_headers(path, body, &[(CLIENT_CAPABILITIES_HEADER, &caps)])
                    .await
            }
            None => self.post(path, body).await,
        }
    }

    pub async fn respond(&self, body: Value) -> Resp {
        let token = body["run_token"].clone();
        self.post_for_run("/v1/workflows/respond", &token, body)
            .await
    }

    pub async fn next(&self, cursor: &Value, step_seq: u64, stage: &str, receipt: Value) -> Resp {
        self.post_for_run(
            "/v1/workflows/next-step",
            cursor,
            json!({"run_token": cursor, "step_seq": step_seq, "stage_id": stage, "receipt": receipt}),
        )
        .await
    }
}

pub fn issue() -> Value {
    json!({
        "title": "Login fails with emoji passwords",
        "summary": "Users with emoji passwords get HTTP 500 from `POST /login`.\nExpected: login succeeds.",
        "labels": ["bug"],
        "language": "rust"
    })
}

pub fn digest(s: &str) -> String {
    hex::encode(sha256(&[s.as_bytes()]))
}

pub fn receipt(kinds: &[&str]) -> Value {
    json!({
        "status": "succeeded",
        "documents": kinds.iter().map(|k| json!({"kind": k, "sha256": digest(k), "byte_len": 10, "summary": format!("{k} done")})).collect::<Vec<_>>(),
        "tests_passed": true,
        "lint_passed": true,
        "review_approved": true
    })
}

/// Deliver-stage receipt: `outcome` (done / needs_approval / denied) for `action_key`.
pub fn action_receipt(action_key: &str, outcome: &str) -> Value {
    json!({
        "status": "succeeded",
        "documents": [],
        "action_key": action_key,
        "action_outcome": outcome,
    })
}

pub fn failing() -> Value {
    json!({
        "status": "failed",
        "documents": [{"kind": "test_report", "sha256": digest("tr"), "byte_len": 10, "summary": "auth::login test failing"}],
        "tests_passed": false,
        "lint_passed": true
    })
}

/// Cursor of an in-progress run as seen by a client.
/// `body` without its tokens (any key ending in `token`, at any depth), for an
/// assertion message: a failing run prints the body, never a token in it. A
/// stage's compiled text (`compiled_brief`, `acceptance_checks`) is printed as
/// the sha256 of each string: a real cell's built-in text names real pack
/// prompts, which stay out of test logs.
pub fn shown(body: &Value) -> Value {
    match body {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !k.to_ascii_lowercase().ends_with("token"))
                .map(|(k, v)| {
                    let v = if k == "compiled_brief" || k == "acceptance_checks" {
                        strings_hashed(v)
                    } else {
                        shown(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(shown).collect()),
        other => other.clone(),
    }
}

/// `v` with each string in it replaced by `sha256:<hex>` of its bytes.
pub fn strings_hashed(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(format!("sha256:{}", digest(s))),
        Value::Array(a) => Value::Array(a.iter().map(strings_hashed).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), strings_hashed(x)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[derive(Clone)]
pub struct Cursor {
    pub run_token: Value,
    pub step_seq: u64,
    pub stage: String,
}

impl Cursor {
    pub fn from_start(r: &Resp) -> Self {
        Self {
            run_token: r.body["run_token"].clone(),
            step_seq: r.body["directive"]["step_seq"].as_u64().expect("seq"),
            stage: r.body["directive"]["stage_id"]
                .as_str()
                .expect("stage")
                .to_string(),
        }
    }

    /// Apply a next-step response; returns the decision kind.
    pub fn apply(&mut self, r: &Resp) -> String {
        assert_eq!(
            r.status,
            StatusCode::OK,
            "next-step failed: {}",
            shown(&r.body)
        );
        self.run_token = r.body["run_token"].clone();
        let kind = r.body["decision"]["kind"]
            .as_str()
            .expect("kind")
            .to_string();
        let body = &r.body["decision"]["body"];
        if kind == "execute" || kind == "spawn_sub_workflows" {
            self.step_seq = body["step_seq"].as_u64().expect("seq");
            self.stage = body["stage_id"].as_str().expect("stage").to_string();
        }
        kind
    }

    pub async fn step(&mut self, c: &Client<'_>, receipt: Value) -> (String, Resp) {
        let r = c
            .next(&self.run_token, self.step_seq, &self.stage, receipt)
            .await;
        let k = self.apply(&r);
        (k, r)
    }
}

/// Runs are started as a current client does: one that declares
/// `optional_max_turns` (Tamma Desktop 0.1.67 and later).
fn current_client(b: axum::http::request::Builder, path: &str) -> axum::http::request::Builder {
    if path == "/v1/workflows/start" {
        b.header(CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS)
    } else {
        b
    }
}

/// The same person after the subscription has ended.
pub fn lapsed<'a>(c: &Client<'a>) -> Client<'a> {
    let claims = c.h.state.auth.seats.verify(&c.bearer, c.h.now());
    let claims = claims.expect("own bearer");
    Client {
        h: c.h,
        bearer: c
            .h
            .bearer_for(&claims.tid, &claims.sub, SeatTier::Free, false),
        device: c.device.clone(),
        device_id: c.device_id.clone(),
    }
}

/// Enrol a second device for `c`'s seat, approved by `c`'s device.
pub async fn second_device<'a>(c: &Client<'a>, device_id: &str) -> Client<'a> {
    let path = "/v1/devices/register";
    let laptop = SigningKey::generate(&mut OsRng);
    let proof = client::dpop_proof(&laptop, device_id, "POST", path, &c.bearer, c.h.now());
    let approval = client::dpop_authorizer_proof(
        &c.device,
        &c.device_id,
        "POST",
        path,
        &c.bearer,
        c.h.now(),
        device_id,
        &laptop.verifying_key(),
    );
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header("content-type", "application/json")
        .header(tamma_brain_protocol::DPOP_HEADER, proof)
        .header(tamma_brain_protocol::DPOP_AUTHORIZER_HEADER, approval)
        .body(axum::body::Body::from(
            json!({
                "device_id": device_id,
                "public_key": b64e(laptop.verifying_key().as_bytes()),
            })
            .to_string(),
        ))
        .expect("req");
    let r = c.h.send(req).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    Client {
        h: c.h,
        bearer: c.bearer.clone(),
        device: laptop,
        device_id: device_id.to_string(),
    }
}
