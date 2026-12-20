//! Shared harness: a Lite "transport" (in-process or HTTP), a seat client
//! and the contract scenarios every transport must pass.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{client, key_thumbprint, Confirmation, SeatClaims},
    pack::{build_manifest, sign_bundle, sign_manifest, REFERENCE_PACK_1_1_JSON},
    util::{b64e, sha256},
};
use tamma_brain_lite::{
    channel::{bundle_digest, bundle_key, channel_key, sign_channel, Channel},
    retention::{self, AlarmAction},
    Front, LitePacks, LiteRequest, LiteResponse, LiteSettings, MemSeatStorage, SeatService,
};
use tamma_brain_protocol::{
    admin::PackBundle, CellPool, SeatTier, DPOP_HEADER, IDEMPOTENT_REPLAY_HEADER,
};

pub const ISSUER: &str = "tamma-desktop-id";
pub const AUDIENCE: &str = "tamma-brain";

// ---------------------------------------------------------------------------
// Transports
// ---------------------------------------------------------------------------

pub trait Transport {
    fn send(&self, req: LiteRequest) -> LiteResponse;
    /// Milliseconds since the epoch, as the server sees it.
    fn now(&self) -> u64;
    /// Let `ms` pass (sleep, or advance a test clock).
    fn wait(&self, ms: u64);
}

/// Keys a client needs to talk to a Lite deployment.
pub struct ClientKeys {
    pub seat_signer: SigningKey,
    pub seat_kid: String,
    pub issuer: String,
    pub audience: String,
    pub admin_token: Option<String>,
    /// `pack_id@version` new runs are expected to pin.
    pub expected_pack: String,
}

/// Everything an in-process deployment needs, generated fresh.
pub struct Fixture {
    pub settings: LiteSettings,
    pub keys: ClientKeys,
    pub r2: Mutex<HashMap<String, Vec<u8>>>,
    pub pack_signer: SigningKey,
    /// Instances made from now on act as this older engine (a rollback).
    pub engine_cap: Mutex<Option<u32>>,
}

impl Fixture {
    pub fn new() -> Self {
        Self::with(|_| {})
    }

    /// `tweak` may override settings vars before they are parsed.
    pub fn with(tweak: impl FnOnce(&mut HashMap<String, String>)) -> Self {
        let seat_signer = SigningKey::generate(&mut OsRng);
        let pack_signer = SigningKey::generate(&mut OsRng);
        let admin_token = "admin-test-token".to_string();
        let mut vars = HashMap::new();
        vars.insert(
            "SEAT_PUBKEYS".into(),
            format!("seat-test:{}", b64e(seat_signer.verifying_key().as_bytes())),
        );
        let tk: [u8; 32] = rand::random();
        vars.insert("TOKEN_KEYS".into(), format!("200:{}", b64e(&tk)));
        vars.insert("TOKEN_ACTIVE_KID".into(), "200".into());
        vars.insert("MIN_CHANNEL_SEQ".into(), "1".into());
        let wm: [u8; 32] = rand::random();
        vars.insert("WATERMARK_KEY".into(), b64e(&wm));
        vars.insert(
            "ADMIN_TOKEN_SHA256".into(),
            hex::encode(sha256(&[admin_token.as_bytes()])),
        );
        vars.insert(
            "PACK_PUBKEYS".into(),
            b64e(pack_signer.verifying_key().as_bytes()),
        );
        tweak(&mut vars);
        let settings = LiteSettings::from_env(&|k| vars.get(k).cloned()).expect("settings");

        let bundle = sign_bundle(
            &pack_signer,
            "pack.json",
            &[(
                "pack.json".into(),
                REFERENCE_PACK_1_1_JSON.as_bytes().to_vec(),
            )],
        )
        .expect("bundle");
        let bundle_bytes = serde_json::to_vec(&bundle).expect("json");
        let channel = sign_channel(
            &pack_signer,
            &Channel {
                format: 1,
                channel: "lite".into(),
                seq: 1,
                active: "reference@1.1.0".into(),
                draining: vec![],
                retired: vec![],
                bundles: [("reference@1.1.0".to_string(), bundle_digest(&bundle_bytes))].into(),
            },
        )
        .expect("channel");
        let mut r2 = HashMap::new();
        r2.insert(bundle_key("reference@1.1.0").expect("key"), bundle_bytes);
        r2.insert(
            channel_key("lite").expect("key"),
            serde_json::to_vec(&channel).expect("json"),
        );
        Self {
            settings,
            keys: ClientKeys {
                seat_signer,
                seat_kid: "seat-test".into(),
                issuer: ISSUER.into(),
                audience: AUDIENCE.into(),
                admin_token: Some(admin_token),
                expected_pack: "reference@1.1.0".into(),
            },
            r2: Mutex::new(r2),
            pack_signer,
            engine_cap: Mutex::default(),
        }
    }

    /// Replace the channel: `packs` are `(tag, pack JSON)`, active first.
    pub fn publish(&self, seq: u64, packs: &[(&str, String)]) {
        let mut r2 = self.r2.lock().expect("lock");
        let mut bundles = std::collections::BTreeMap::new();
        for (tag, json) in packs {
            // Not `sign_bundle`: it only signs packs this build can read.
            let (id, version) = tag.split_once('@').expect("tag");
            let files = [("pack.json".to_string(), json.as_bytes().to_vec())];
            let manifest = serde_json::to_vec(&build_manifest(id, version, "pack.json", &files))
                .expect("manifest");
            let b = PackBundle {
                signature: sign_manifest(&self.pack_signer, &manifest),
                manifest: b64e(&manifest),
                files: [("pack.json".to_string(), b64e(json.as_bytes()))].into(),
            };
            let bytes = serde_json::to_vec(&b).expect("json");
            bundles.insert(tag.to_string(), bundle_digest(&bytes));
            r2.insert(bundle_key(tag).expect("key"), bytes);
        }
        let channel = Channel {
            format: 1,
            channel: "lite".into(),
            seq,
            active: packs[0].0.into(),
            draining: packs[1..].iter().map(|(t, _)| t.to_string()).collect(),
            retired: vec![],
            bundles,
        };
        let file = sign_channel(&self.pack_signer, &channel).expect("channel");
        r2.insert(
            channel_key("lite").expect("key"),
            serde_json::to_vec(&file).expect("json"),
        );
    }

    pub fn packs(&self, now: u64) -> LitePacks {
        let mut settings = self.settings.clone();
        settings.engine_cap = *self.engine_cap.lock().expect("lock");
        let r2 = self.r2.lock().expect("lock");
        LitePacks::from_bytes(
            &r2[&channel_key("lite").expect("key")],
            "lite",
            &|k| r2.get(k).cloned(),
            &settings,
            now,
        )
        .expect("packs")
    }
}

/// One "instance" of the seat side: a service and its own engine.
struct Instance {
    packs: LitePacks,
    services: Mutex<HashMap<String, Arc<SeatService<MemSeatStorage>>>>,
}

/// Lite served in-process. Seat storage is shared by every instance (as a
/// Durable Object's storage is), while services, engines, verifiers, caches
/// and limiters are per instance (as they are per isolate). Requests rotate
/// across instances, and [`InProcess::restart`] throws every instance away.
///
/// Each seat also has the Durable Object's one alarm, kept and fired exactly
/// as the worker does (see [`InProcess::fire_alarms`]).
pub struct InProcess {
    pub fixture: Fixture,
    front: Front,
    storages: Mutex<HashMap<String, Arc<MemSeatStorage>>>,
    alarms: Mutex<HashMap<String, u64>>,
    instances: Mutex<Vec<Arc<Instance>>>,
    n_instances: usize,
    next: AtomicUsize,
    clock: AtomicU64,
    /// Advance the clock by this much on every request (rate-limit refill).
    pub tick_ms: u64,
}

impl InProcess {
    pub fn new(fixture: Fixture, n_instances: usize) -> Self {
        let now = 1_900_000_000_000;
        let s = Self {
            front: Front::new(&fixture.settings),
            fixture,
            storages: Mutex::default(),
            alarms: Mutex::default(),
            instances: Mutex::default(),
            n_instances: n_instances.max(1),
            next: AtomicUsize::new(0),
            clock: AtomicU64::new(now),
            tick_ms: 250,
        };
        s.restart();
        s
    }

    /// Drop every instance (all in-memory state), as an eviction would.
    pub fn restart(&self) {
        let now = self.now();
        let fresh = (0..self.n_instances)
            .map(|_| {
                Arc::new(Instance {
                    packs: self.fixture.packs(now),
                    services: Mutex::default(),
                })
            })
            .collect();
        *self.instances.lock().expect("lock") = fresh;
    }

    pub fn storage(&self, seat: &str) -> Arc<MemSeatStorage> {
        self.storages
            .lock()
            .expect("lock")
            .entry(seat.to_string())
            .or_default()
            .clone()
    }

    /// What every seat has stored about its runs.
    pub fn run_states(&self) -> Vec<Vec<String>> {
        let all = self.storages.lock().expect("lock");
        let mut out: Vec<_> = all.values().map(|s| s.run_state()).collect();
        out.sort();
        out
    }

    pub fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    /// The seat's alarm, if set.
    pub fn alarm(&self, seat: &str) -> Option<u64> {
        self.alarms.lock().expect("lock").get(seat).copied()
    }

    fn set_alarm(&self, seat: &str, at: Option<u64>) {
        let mut a = self.alarms.lock().expect("lock");
        match at {
            Some(t) => a.insert(seat.to_string(), t),
            None => a.remove(seat),
        };
    }

    /// Fire every alarm that is due (repeatedly, as the runtime would),
    /// doing what the worker's `alarm()` does. Returns how many fired.
    pub fn fire_alarms(&self) -> usize {
        let mut fired = 0;
        loop {
            let now = self.now();
            let due: Vec<String> = self
                .alarms
                .lock()
                .expect("lock")
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(s, _)| s.clone())
                .collect();
            if due.is_empty() {
                return fired;
            }
            for seat in due {
                fired += 1;
                match retention::on_alarm(self.storage(&seat).as_ref(), now) {
                    AlarmAction::DeleteAll => {
                        // `delete_all`: a fresh, unbound storage, and no
                        // service holding the old one.
                        self.storages.lock().expect("lock").remove(&seat);
                        for inst in self.instances.lock().expect("lock").iter() {
                            inst.services.lock().expect("lock").remove(&seat);
                        }
                        self.set_alarm(&seat, None);
                    }
                    AlarmAction::SetAt(t) => self.set_alarm(&seat, Some(t)),
                    AlarmAction::Clear => self.set_alarm(&seat, None),
                }
            }
        }
    }
}

impl Transport for InProcess {
    fn send(&self, req: LiteRequest) -> LiteResponse {
        let now = self.clock.fetch_add(self.tick_ms, Ordering::SeqCst);
        let seat = match self.front.seat_for(&req, now) {
            Ok(s) => s,
            Err(resp) => return resp,
        };
        let i = self.next.fetch_add(1, Ordering::SeqCst) % self.n_instances;
        let inst = self.instances.lock().expect("lock")[i].clone();
        let svc = inst
            .services
            .lock()
            .expect("lock")
            .entry(seat.clone())
            .or_insert_with(|| {
                Arc::new(SeatService::new(
                    self.storage(&seat),
                    &self.fixture.settings,
                ))
            })
            .clone();
        // As the worker does: an erase is served before the packs load, and
        // then sets the alarm for the final wipe.
        if req.path == tamma_brain_lite::seat::ERASE_PATH {
            let resp = svc.handle_erase(&req, now);
            if resp.status == 200 {
                let at = retention::erase_due_at(svc.storage().as_ref(), now)
                    .expect("read")
                    .expect("erase time recorded");
                self.set_alarm(&seat, Some(at));
            }
            return resp;
        }
        let resp = svc.handle(&inst.packs, &req, now);
        if let Some(t) = retention::after_request(svc.storage().as_ref(), self.alarm(&seat), now) {
            self.set_alarm(&seat, Some(t));
        }
        resp
    }

    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn wait(&self, ms: u64) {
        self.advance(ms);
    }
}

/// A deployed Lite Worker.
pub struct Http {
    pub base: String,
    http: reqwest::blocking::Client,
}

impl Http {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            http: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .expect("client"),
        }
    }
}

impl Transport for Http {
    fn send(&self, req: LiteRequest) -> LiteResponse {
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).expect("method");
        let mut b = self
            .http
            .request(method, format!("{}{}", self.base, req.path))
            .body(req.body);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        let r = b.send().expect("request");
        let status = r.status().as_u16();
        let headers = r
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        let body = r.bytes().expect("body").to_vec();
        LiteResponse {
            status,
            headers,
            body,
        }
    }

    fn now(&self) -> u64 {
        tamma_brain_core::now_ms()
    }

    fn wait(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

// ---------------------------------------------------------------------------
// Seat client
// ---------------------------------------------------------------------------

pub struct Resp {
    pub status: u16,
    pub body: Value,
    pub replay: bool,
}

pub struct Seat<'a> {
    pub t: &'a dyn Transport,
    pub tenant: String,
    pub seat: String,
    pub bearer: String,
    pub device: SigningKey,
    pub device_id: String,
}

pub fn mint_bearer(
    k: &ClientKeys,
    now: u64,
    tenant: &str,
    seat: &str,
    tier: SeatTier,
    tamma_ai: bool,
    device: &SigningKey,
) -> String {
    let claims = SeatClaims {
        iss: k.issuer.clone(),
        aud: k.audience.clone(),
        sub: seat.into(),
        tid: tenant.into(),
        exp: now / 1000 + 900,
        iat: now / 1000,
        nbf: None,
        seat_tier: tier,
        tamma_ai_enabled: tamma_ai,
        cnf: Some(Confirmation {
            jkt: key_thumbprint(&device.verifying_key()),
        }),
        surface: CellPool::Desktop,
        test_seat: false,
    };
    client::mint_seat_jwt(&k.seat_signer, &k.seat_kid, &claims)
}

impl<'a> Seat<'a> {
    pub fn new(t: &'a dyn Transport, k: &ClientKeys, tenant: &str, seat: &str) -> Self {
        Self::with_tier(t, k, tenant, seat, SeatTier::Free, true)
    }

    pub fn with_tier(
        t: &'a dyn Transport,
        k: &ClientKeys,
        tenant: &str,
        seat: &str,
        tier: SeatTier,
        tamma_ai: bool,
    ) -> Self {
        let device = SigningKey::generate(&mut OsRng);
        Self {
            t,
            tenant: tenant.into(),
            seat: seat.into(),
            bearer: mint_bearer(k, t.now(), tenant, seat, tier, tamma_ai, &device),
            device,
            device_id: format!("dev-{seat}"),
        }
    }

    /// A fresh bearer for the same seat and device (as a sign-in refresh).
    pub fn refresh(&mut self, k: &ClientKeys) {
        self.bearer = mint_bearer(
            k,
            self.t.now(),
            &self.tenant,
            &self.seat,
            SeatTier::Free,
            true,
            &self.device,
        );
    }

    /// Same seat, another device (with its own key-bound bearer).
    pub fn other_device(&self, k: &ClientKeys, device_id: &str) -> Seat<'a> {
        let device = SigningKey::generate(&mut OsRng);
        Seat {
            t: self.t,
            tenant: self.tenant.clone(),
            seat: self.seat.clone(),
            bearer: mint_bearer(
                k,
                self.t.now(),
                &self.tenant,
                &self.seat,
                SeatTier::Free,
                true,
                &device,
            ),
            device,
            device_id: device_id.into(),
        }
    }

    pub fn request(&self, path: &str, body: &Value) -> LiteRequest {
        let proof = client::dpop_proof(
            &self.device,
            &self.device_id,
            "POST",
            path,
            &self.bearer,
            self.t.now(),
        );
        LiteRequest {
            method: "POST".into(),
            path: path.into(),
            headers: vec![
                ("authorization".into(), format!("Bearer {}", self.bearer)),
                ("content-type".into(), "application/json".into()),
                (DPOP_HEADER.into(), proof),
            ],
            body: serde_json::to_vec(body).expect("json"),
        }
    }

    /// POST with a fresh proof; waits out short rate limits.
    pub fn post(&self, path: &str, body: Value) -> Resp {
        for _ in 0..8 {
            let r = to_resp(self.t.send(self.request(path, &body)));
            let retry = r.body["retry_after_ms"].as_u64().unwrap_or(0);
            if r.status == 429 && r.body["code"] == "RATE_LIMITED" && retry <= 5_000 {
                self.t.wait(retry + 50);
                continue;
            }
            return r;
        }
        panic!("still rate limited after retries: {path}");
    }

    pub fn register(&self) -> Resp {
        self.post(
            "/v1/devices/register",
            json!({"device_id": self.device_id, "public_key": b64e(self.device.verifying_key().as_bytes())}),
        )
    }

    pub fn start_v2(&self, workflow: &str) -> Resp {
        self.post(
            "/v1/workflows/start",
            json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2"}),
        )
    }

    pub fn next(&self, c: &Cursor, receipt: Value) -> Resp {
        self.post(
            "/v1/workflows/next-step",
            json!({"run_token": c.run_token, "step_seq": c.step_seq, "stage_id": c.stage, "receipt": receipt}),
        )
    }

    pub fn respond(&self, body: Value) -> Resp {
        self.post("/v1/workflows/respond", body)
    }

    pub fn events(&self, run_token: &Value, after_seq: u64) -> Resp {
        self.post(
            "/v1/workflows/events",
            json!({"run_token": run_token, "after_seq": after_seq}),
        )
    }
}

pub fn to_resp(r: LiteResponse) -> Resp {
    let replay = r
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(IDEMPOTENT_REPLAY_HEADER) && v == "true");
    Resp {
        status: r.status,
        body: serde_json::from_slice(&r.body).unwrap_or(Value::Null),
        replay,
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

pub fn receipt(kinds: &[&str]) -> Value {
    json!({
        "status": "succeeded",
        "documents": kinds.iter().map(|k| json!({"kind": k, "sha256": hex::encode(sha256(&[k.as_bytes()])), "byte_len": 10, "summary": format!("{k} done")})).collect::<Vec<_>>(),
        "tests_passed": true,
        "lint_passed": true,
        "review_approved": true
    })
}

pub fn action_receipt(action_key: &str, outcome: &str) -> Value {
    json!({"status": "succeeded", "documents": [], "action_key": action_key, "action_outcome": outcome})
}

#[derive(Clone)]
pub struct Cursor {
    pub run_token: Value,
    pub step_seq: u64,
    pub stage: String,
}

impl Cursor {
    pub fn from_start(r: &Resp) -> Self {
        assert_eq!(r.status, 200, "start: {}", r.body);
        Self {
            run_token: r.body["run_token"].clone(),
            step_seq: r.body["directive"]["step_seq"].as_u64().expect("seq"),
            stage: r.body["directive"]["stage_id"]
                .as_str()
                .expect("stage")
                .into(),
        }
    }

    pub fn apply(&mut self, r: &Resp) -> String {
        assert_eq!(r.status, 200, "step failed: {}", r.body);
        self.run_token = r.body["run_token"].clone();
        let kind = r.body["decision"]["kind"]
            .as_str()
            .expect("kind")
            .to_string();
        let body = &r.body["decision"]["body"];
        if kind == "execute" {
            self.step_seq = body["step_seq"].as_u64().expect("seq");
            self.stage = body["stage_id"].as_str().expect("stage").into();
        }
        kind
    }

    pub fn step(&mut self, s: &Seat<'_>, receipt: Value) -> (String, Resp) {
        let r = s.next(self, receipt);
        (self.apply(&r), r)
    }
}

pub fn event_kinds(body: &Value) -> Vec<String> {
    body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind").to_string())
        .collect()
}

/// Drive a v2 issue-to-pr run to its first delivery stage (`push`).
pub fn at_push(s: &Seat<'_>, expected_pack: &str) -> Cursor {
    let r = s.start_v2("issue-to-pr");
    assert_eq!(r.status, 200, "start: {}", r.body);
    assert_eq!(r.body["protocol_version"], "v2");
    assert_eq!(r.body["pack_version"], expected_pack);
    let mut c = Cursor::from_start(&r);
    for kinds in [["plan"], ["plan"], ["patch"], ["test_report"], ["review"]] {
        assert_eq!(c.step(s, receipt(&kinds)).0, "execute");
    }
    assert_eq!(c.stage, "push");
    c
}

// ---------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------

pub fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

/// Every Lite deployment must pass this. Returns the names of the checks run.
pub fn run_contract(t: &dyn Transport, k: &ClientKeys) -> Vec<&'static str> {
    let mut done = Vec::new();
    let tenant = unique("ct");

    // -- devices -----------------------------------------------------------
    let a = Seat::new(t, k, &tenant, "seat-a");
    let r = a.register();
    assert_eq!(r.status, 201, "register: {}", r.body);
    let r = a.register();
    assert_eq!(r.status, 201, "re-register is idempotent: {}", r.body);
    done.push("device registration (free seat, key-bound bearer)");

    // -- v1 clients get "update required" ------------------------------------
    let r = a.post(
        "/v1/workflows/start",
        json!({"workflow_id": "issue-to-pr", "issue": issue()}),
    );
    assert_eq!(r.status, 426, "v1 start: {}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    done.push("v1 start → 426 PROTOCOL.UPDATE_REQUIRED");

    // -- a full v2 run with a human wait ------------------------------------
    let mut run = at_push(&a, &k.expected_pack);
    let (kind, r) = run.step(&a, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert_eq!(wait["action_key"], "push");
    let blocked = a.next(&run, action_receipt("push", "done"));
    assert_eq!(
        blocked.status, 409,
        "next-step while waiting: {}",
        blocked.body
    );
    let r = a.respond(json!({
        "run_token": run.run_token, "wait_id": wait["wait_id"],
        "choice": "approve", "answered_by": "user",
    }));
    assert_eq!(run.apply(&r), "execute");
    assert_eq!(run.stage, "push");
    done.push("start → steps → await_human → respond");

    // Idempotent replay of the same receipt.
    let before = run.clone();
    let first = a.next(&before, action_receipt("push", "done"));
    assert_eq!(first.status, 200, "{}", first.body);
    let again = a.next(&before, action_receipt("push", "done"));
    assert_eq!(again.status, 200, "{}", again.body);
    assert!(again.replay, "replay header missing");
    assert_eq!(again.body, first.body);
    // A different receipt for an answered step is refused.
    let other = a.next(&before, action_receipt("push", "denied"));
    assert_eq!(other.status, 409, "{}", other.body);
    run.apply(&first);
    done.push("idempotent replay + conflicting receipt refused");

    let (kind, r) = run.step(&a, action_receipt("open_pull_request", "done"));
    assert_eq!(kind, "complete", "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["outcome"], "succeeded");

    // -- events ---------------------------------------------------------------
    let ev = a.events(&run.run_token, 0);
    assert_eq!(ev.status, 200, "{}", ev.body);
    assert_eq!(ev.body["protocol_version"], "v2");
    let kinds = event_kinds(&ev.body);
    assert_eq!(kinds.first().map(String::as_str), Some("run.started"));
    assert_eq!(kinds.last().map(String::as_str), Some("run.finished"));
    for needed in [
        "stage.changed",
        "action.outcome",
        "run.awaiting_human",
        "run.resumed",
    ] {
        assert!(
            kinds.iter().any(|x| x == needed),
            "missing {needed}: {kinds:?}"
        );
    }
    let seqs: Vec<u64> = ev.body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "seq gaps"
    );
    let last = *seqs.last().expect("last");
    let tail = a.events(&run.run_token, last);
    assert_eq!(tail.body["events"], json!([]));
    done.push("run events: ordered, gap-free, paged by after_seq");

    // -- seat isolation ------------------------------------------------------
    let b = Seat::new(t, k, &tenant, "seat-b");
    let r = b.register();
    assert_eq!(r.status, 201, "register seat-b: {}", r.body);
    let r = b.events(&run.run_token, 0);
    assert_ne!(r.status, 200, "another seat read events: {}", r.body);
    let r = b.next(&run, action_receipt("push", "done"));
    assert_ne!(r.status, 200, "another seat drove a run: {}", r.body);
    done.push("seat isolation");

    // -- denied delivery ends not_delivered ----------------------------------
    let mut run = at_push(&b, &k.expected_pack);
    run.step(&b, action_receipt("push", "denied"));
    assert_eq!(run.stage, "merge_local");
    let (kind, r) = run.step(&b, action_receipt("merge", "denied"));
    assert_eq!(kind, "complete");
    assert_eq!(r.body["decision"]["body"]["outcome"], "not_delivered");
    done.push("denied actions → not_delivered");

    // -- start idempotency -----------------------------------------------------
    let body = json!({"workflow_id": "bugfix-fast", "issue": issue(), "protocol_version": "v2", "client_request_id": "cid-1"});
    let s1 = b.post("/v1/workflows/start", body.clone());
    assert_eq!(s1.status, 200, "{}", s1.body);
    let s2 = b.post("/v1/workflows/start", body);
    assert_eq!(s2.status, 200, "{}", s2.body);
    assert!(s2.replay);
    assert_eq!(s1.body["run_id"], s2.body["run_id"]);
    done.push("start idempotency by client_request_id");

    // -- DPoP proof replay -----------------------------------------------------
    let req = b.request(
        "/v1/workflows/events",
        &json!({"run_token": s1.body["run_token"]}),
    );
    let first = t.send(req.clone());
    assert_eq!(first.status, 200);
    let replayed = to_resp(t.send(req));
    assert_eq!(
        replayed.body["code"], "replay_detected",
        "replayed proof: {}",
        replayed.body
    );
    done.push("DPoP proof replay refused");

    // -- entitlement -----------------------------------------------------------
    let off = Seat::with_tier(t, k, &tenant, "seat-off", SeatTier::Free, false);
    let r = off.register();
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(r.body["code"], "ENTITLEMENT.TAMMA_AI_REQUIRED");
    done.push("Tamma AI flag required");

    // -- revocation --------------------------------------------------------------
    let r = b.post("/v1/devices/revoke", json!({"device_id": b.device_id}));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["revoked"], true);
    let r = b.events(&s1.body["run_token"], 0);
    assert_eq!(r.status, 401, "revoked device still works: {}", r.body);
    let r = b.register();
    assert_eq!(r.status, 403, "revoked device re-registered: {}", r.body);
    done.push("seat revokes its device; tombstone holds");

    if let Some(admin) = &k.admin_token {
        let c = Seat::new(t, k, &tenant, "seat-c");
        assert_eq!(c.register().status, 201);
        let r = to_resp(
            t.send(LiteRequest {
                method: "POST".into(),
                path: "/v1/devices/revoke".into(),
                headers: vec![
                    ("authorization".into(), format!("Bearer {admin}")),
                    ("content-type".into(), "application/json".into()),
                ],
                body: serde_json::to_vec(
                    &json!({"device_id": c.device_id, "tenant_id": tenant, "seat_id": "seat-c"}),
                )
                .expect("json"),
            }),
        );
        assert_eq!(r.status, 200, "admin revoke: {}", r.body);
        assert_eq!(r.body["revoked"], true);
        assert_eq!(c.start_v2("issue-to-pr").status, 401);
        done.push("admin revokes a seat's device");

        // Account deletion: the admin erases a seat; nothing can be enrolled.
        let e = Seat::new(t, k, &tenant, "seat-e");
        assert_eq!(e.register().status, 201);
        let erase = |bearer: &str| {
            to_resp(
                t.send(LiteRequest {
                    method: "POST".into(),
                    path: "/v1/seats/erase".into(),
                    headers: vec![
                        ("authorization".into(), format!("Bearer {bearer}")),
                        ("content-type".into(), "application/json".into()),
                    ],
                    body: serde_json::to_vec(&json!({"tenant_id": tenant, "seat_id": "seat-e"}))
                        .expect("json"),
                }),
            )
        };
        let r = erase(&e.bearer);
        assert_eq!(r.status, 401, "seat bearer erased its seat: {}", r.body);
        let r = erase(admin);
        assert_eq!(r.status, 200, "admin erase: {}", r.body);
        assert_eq!(r.body["erased"], true);
        assert_eq!(e.start_v2("issue-to-pr").status, 401);
        assert_eq!(e.other_device(k, "dev-e2").register().status, 403);
        done.push("admin erases a seat; no device can be enrolled");
    }
    done
}
