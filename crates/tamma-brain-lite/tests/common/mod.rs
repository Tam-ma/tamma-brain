//! Shared harness: a Lite "transport" (in-process or HTTP), a seat client
//! and the contract scenarios every transport must pass.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use tamma_brain_core::sample;

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use serde_json::{json, Value};
use tamma_brain_core::{
    auth::{client, key_thumbprint, Confirmation, SeatClaims},
    flow_store::{build_store, sign_index, FlowIndex, INDEX_FILE},
    semver::Version,
    util::{b64e, sha256},
    CoreError,
};
use tamma_brain_lite::{
    packs::{now_or_never, Need},
    retention::{self, AlarmAction},
    Front, LitePacks, LiteRequest, LiteResponse, LiteSettings, MemSeatStorage, PackCache,
    SeatService,
};
use tamma_brain_protocol::{
    CellPool, SeatTier, CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READS_STAGES,
    CAPABILITY_STAGE_PROMPTS, CLIENT_CAPABILITIES_HEADER, DPOP_HEADER, IDEMPOTENT_REPLAY_HEADER,
    LITE_CONTINUE_PATH, LITE_START_PATH, LITE_WORKFLOW_CATALOG_PATH, PROTOCOL_VERSION_HEADER,
};

pub const ISSUER: &str = "tamma-desktop-id";
pub const AUDIENCE: &str = "tamma-brain";
pub const CHANNEL: &str = "test";
pub const KEY_ID: &str = "flows-test";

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
    /// A flow that ends by pushing the change, and any other one.
    pub main_flow: String,
    pub other_flow: String,
}

/// Everything an in-process deployment needs, generated fresh.
pub struct Fixture {
    pub settings: LiteSettings,
    pub keys: ClientKeys,
    pub r2: Mutex<BTreeMap<String, Vec<u8>>>,
    pub flow_signer: SigningKey,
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
        let flow_signer = SigningKey::generate(&mut OsRng);
        let admin_token = "admin-test-token".to_string();
        let mut vars = HashMap::new();
        vars.insert(
            "SEAT_PUBKEYS".into(),
            format!("seat-test:{}", b64e(seat_signer.verifying_key().as_bytes())),
        );
        let tk: [u8; 32] = rand::random();
        vars.insert("TOKEN_KEYS".into(), format!("200:{}", b64e(&tk)));
        vars.insert("TOKEN_ACTIVE_KID".into(), "200".into());
        vars.insert("FLOW_CHANNEL".into(), CHANNEL.into());
        let wm: [u8; 32] = rand::random();
        vars.insert("WATERMARK_KEY".into(), b64e(&wm));
        vars.insert(
            "ADMIN_TOKEN_SHA256".into(),
            hex::encode(sha256(&[admin_token.as_bytes()])),
        );
        vars.insert(
            "FLOW_PUBKEYS".into(),
            format!("{KEY_ID}:{}", b64e(flow_signer.verifying_key().as_bytes())),
        );
        tweak(&mut vars);
        let settings = LiteSettings::from_env(&|k| vars.get(k).cloned()).expect("settings");

        let f = Self {
            settings,
            keys: ClientKeys {
                seat_signer,
                seat_kid: "seat-test".into(),
                issuer: ISSUER.into(),
                audience: AUDIENCE.into(),
                admin_token: Some(admin_token),
                expected_pack: "sample@1.1.0".into(),
                main_flow: "sample-main".into(),
                other_flow: "sample-quick".into(),
            },
            r2: Mutex::default(),
            flow_signer,
            engine_cap: Mutex::default(),
        };
        f.publish(1, &[("sample@1.1.0", sample::V1_1_0.to_string())]);
        f
    }

    /// Replace the store's index with one that lists `packs`, `(tag, pack
    /// JSON)`. The newest version is the active one.
    pub fn publish(&self, seq: u64, packs: &[(&str, String)]) {
        self.publish_with(seq, packs, |_| {});
    }

    /// [`Self::publish`], with `edit` applied to the index before it is
    /// signed.
    pub fn publish_with(
        &self,
        seq: u64,
        packs: &[(&str, String)],
        edit: impl FnOnce(&mut FlowIndex),
    ) {
        let flows: Vec<_> = packs
            .iter()
            .map(|(tag, json)| {
                let (id, version) = tag.split_once('@').expect("tag");
                (id, version, json.as_bytes(), requires(json))
            })
            .collect();
        let mut files = build_store("lite", CHANNEL, seq, &flows, KEY_ID, &self.flow_signer);
        let envelope: Value = serde_json::from_slice(&files[INDEX_FILE]).expect("envelope");
        let payload = envelope["payload"].as_str().expect("payload");
        let payload = tamma_brain_core::util::b64d(payload).expect("base64");
        let mut index: FlowIndex = serde_json::from_slice(&payload).expect("index");
        edit(&mut index);
        files.insert(
            INDEX_FILE.into(),
            sign_index(&index, KEY_ID, &self.flow_signer),
        );
        let files = files
            .into_iter()
            .map(|(path, bytes)| (format!("{CHANNEL}/{path}"), bytes));
        self.r2.lock().expect("lock").extend(files);
    }

    /// A `holds.json` beside the index, as the flows repository still writes
    /// it: signed with the flow store's key, holding `ids` for both tiers.
    /// Lite no longer reads it; only the index's `enabled` turns a flow off.
    pub fn put_stray_holds(&self, ids: &[&str]) {
        use ed25519_dalek::Signer;
        let held: serde_json::Map<String, Value> =
            ids.iter().map(|id| (id.to_string(), json!({}))).collect();
        let payload = json!({
            "schema": "tamma.flow-holds.v1",
            "channel": CHANNEL,
            "seq": 9,
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "reason": "being rewritten",
            "held": {"brain": held, "lite": held},
        })
        .to_string();
        let sig = self
            .flow_signer
            .sign(&[b"tamma-flow-holds.v1\n", payload.as_bytes()].concat());
        let file = json!({
            "schema": "tamma.signed-flow-holds.v1",
            "payload": b64e(payload.as_bytes()),
            "signatures": [{"key_id": KEY_ID, "sig": b64e(&sig.to_bytes())}],
        });
        self.r2.lock().expect("lock").insert(
            format!("{CHANNEL}/holds.json"),
            file.to_string().into_bytes(),
        );
    }

    /// The settings of an instance made now.
    pub fn settings(&self) -> LiteSettings {
        let mut s = self.settings.clone();
        s.engine_cap = *self.engine_cap.lock().expect("lock");
        s
    }

    /// The packs a new instance has for `req`, as the worker loads them.
    pub fn packs(&self, req: &LiteRequest, now: u64) -> Rc<LitePacks> {
        load(
            &PackCache::default(),
            &self.r2.lock().expect("lock"),
            &self.settings(),
            &MemSeatStorage::default(),
            req,
            now,
        )
        .expect("packs")
    }
}

/// What the index says a pack needs: the highest its playbooks declare.
pub fn requires(json: &str) -> BTreeMap<String, String> {
    let v: Value = serde_json::from_str(json).expect("json");
    let mut out = BTreeMap::<String, String>::new();
    for w in v["workflows"].as_array().into_iter().flatten() {
        let r: BTreeMap<String, String> =
            serde_json::from_value(w["requires"].clone()).unwrap_or_default();
        for (name, range) in r {
            let numbers = |s: &str| -> Vec<u64> {
                let n = s.trim_start_matches(">=").split('.');
                n.map(|n| n.parse().expect("number")).collect()
            };
            let e = out.entry(name).or_insert_with(|| range.clone());
            if numbers(&range) > numbers(e) {
                *e = range;
            }
        }
    }
    out
}

pub fn load(
    cache: &PackCache,
    r2: &BTreeMap<String, Vec<u8>>,
    settings: &LiteSettings,
    seen: &MemSeatStorage,
    req: &LiteRequest,
    now: u64,
) -> Result<Rc<LitePacks>, CoreError> {
    let need = Need::of(req, settings, seen);
    let log = |l: &str| eprintln!("{l}");
    now_or_never(cache.get(r2, settings, seen, &need, now, &log)).expect("in memory")
}

/// What one seat's object keeps in memory.
struct SeatMemory {
    service: SeatService<MemSeatStorage>,
    packs: PackCache,
}

/// One "instance" of the seat side: a service and its own engine.
struct Instance {
    settings: LiteSettings,
    seats: Mutex<HashMap<String, Rc<SeatMemory>>>,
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
    instances: Mutex<Vec<Rc<Instance>>>,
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
        let fresh = (0..self.n_instances)
            .map(|_| {
                Rc::new(Instance {
                    settings: self.fixture.settings(),
                    seats: Mutex::default(),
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
                            inst.seats.lock().expect("lock").remove(&seat);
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
        let seat_memory = inst
            .seats
            .lock()
            .expect("lock")
            .entry(seat.clone())
            .or_insert_with(|| {
                Rc::new(SeatMemory {
                    service: SeatService::new(self.storage(&seat), &inst.settings),
                    packs: PackCache::default(),
                })
            })
            .clone();
        let svc = &seat_memory.service;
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
        let r2 = self.fixture.r2.lock().expect("lock").clone();
        let seen = svc.storage().as_ref();
        let packs = match load(&seat_memory.packs, &r2, &inst.settings, seen, &req, now) {
            Ok(p) => p,
            Err(e) => return LiteResponse::from(e),
        };
        let resp = svc.handle(&packs, &req, now);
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

#[derive(Clone, PartialEq)]
enum BodyInner {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Body>),
    Object(std::collections::BTreeMap<String, Body>),
}

/// An answer's body (or any indexed field of it). The contract's output is
/// public, and an answer can hold a run token, run id, or step text: printed,
/// a body names only its error code (or the names of its fields), never a
/// value. The one body printed in full is the refusal
/// `deploy/lite/contract-retry.sh` waits out.
#[derive(Clone, PartialEq)]
pub struct Body(BodyInner);

static NULL_BODY: Body = Body(BodyInner::Null);

pub const EDGE_LAG: &str = r#"{"code":"unauthorized","message":"unauthorized: invalid bearer"}"#;

impl Body {
    pub fn from_value(v: Value) -> Self {
        match v {
            Value::Null => Self(BodyInner::Null),
            Value::Bool(b) => Self(BodyInner::Bool(b)),
            Value::Number(n) => Self(BodyInner::Number(n)),
            Value::String(s) => Self(BodyInner::String(s)),
            Value::Array(a) => Self(BodyInner::Array(
                a.into_iter().map(Self::from_value).collect(),
            )),
            Value::Object(m) => Self(BodyInner::Object(
                m.into_iter()
                    .map(|(k, v)| (k, Self::from_value(v)))
                    .collect(),
            )),
        }
    }

    pub fn to_value(&self) -> Value {
        match &self.0 {
            BodyInner::Null => Value::Null,
            BodyInner::Bool(b) => Value::Bool(*b),
            BodyInner::Number(n) => Value::Number(n.clone()),
            BodyInner::String(s) => Value::String(s.clone()),
            BodyInner::Array(a) => Value::Array(a.iter().map(Self::to_value).collect()),
            BodyInner::Object(m) => {
                let mut out = serde_json::Map::with_capacity(m.len());
                for (k, v) in m {
                    out.insert(k.clone(), v.to_value());
                }
                Value::Object(out)
            }
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match &self.0 {
            BodyInner::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match &self.0 {
            BodyInner::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match &self.0 {
            BodyInner::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match &self.0 {
            BodyInner::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Body]> {
        match &self.0 {
            BodyInner::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&std::collections::BTreeMap<String, Body>> {
        match &self.0 {
            BodyInner::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Body> {
        self.as_object().and_then(|m| m.get(key))
    }

    pub fn is_null(&self) -> bool {
        matches!(self.0, BodyInner::Null)
    }

    pub fn is_string(&self) -> bool {
        matches!(self.0, BodyInner::String(_))
    }

    pub fn is_array(&self) -> bool {
        matches!(self.0, BodyInner::Array(_))
    }

    pub fn is_object(&self) -> bool {
        matches!(self.0, BodyInner::Object(_))
    }
}

impl From<Value> for Body {
    fn from(v: Value) -> Self {
        Self::from_value(v)
    }
}

impl serde::Serialize for Body {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl std::ops::Index<&str> for Body {
    type Output = Body;
    fn index(&self, key: &str) -> &Body {
        self.get(key).unwrap_or(&NULL_BODY)
    }
}

impl std::ops::Index<usize> for Body {
    type Output = Body;
    fn index(&self, idx: usize) -> &Body {
        self.as_array()
            .and_then(|a| a.get(idx))
            .unwrap_or(&NULL_BODY)
    }
}

impl std::fmt::Display for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let BodyInner::Object(o) = &self.0 {
            let text = self.to_value().to_string();
            if text == EDGE_LAG {
                return f.write_str(&text);
            }
            let plain = |s: &str| {
                s.len() <= 64
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            };
            if let Some(code) = o.get("code").and_then(Body::as_str) {
                if plain(code) {
                    return write!(f, "code {code}");
                }
            }
            let names: Vec<_> = o.keys().filter(|k| plain(k)).collect();
            return write!(f, "a body with {names:?}");
        }
        f.write_str("a body that is not an object")
    }
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl PartialEq<Value> for Body {
    fn eq(&self, other: &Value) -> bool {
        self.to_value() == *other
    }
}

impl PartialEq<Body> for Value {
    fn eq(&self, other: &Body) -> bool {
        *self == other.to_value()
    }
}

impl PartialEq<&str> for Body {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}

impl PartialEq<str> for Body {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<String> for Body {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == Some(other.as_str())
    }
}

impl PartialEq<bool> for Body {
    fn eq(&self, other: &bool) -> bool {
        self.as_bool() == Some(*other)
    }
}

impl PartialEq<u64> for Body {
    fn eq(&self, other: &u64) -> bool {
        self.as_u64() == Some(*other)
    }
}

impl PartialEq<i64> for Body {
    fn eq(&self, other: &i64) -> bool {
        self.as_i64() == Some(*other)
    }
}

impl PartialEq<usize> for Body {
    fn eq(&self, other: &usize) -> bool {
        self.as_u64() == Some(*other as u64)
    }
}

impl PartialEq<i32> for Body {
    fn eq(&self, other: &i32) -> bool {
        self.as_i64() == Some(i64::from(*other))
    }
}

pub struct Resp {
    pub status: u16,
    pub body: Body,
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

    /// A request as a current client sends it: starts declare
    /// `optional_max_turns` (Tamma Desktop 0.1.67 and later),
    /// `reads_stages` and `stage_prompts`.
    pub fn request(&self, path: &str, body: &Value) -> LiteRequest {
        let mut req = self.request_as_old_client(path, body);
        if path == "/v1/workflows/start" || path == LITE_START_PATH {
            req.headers.push((
                CLIENT_CAPABILITIES_HEADER.into(),
                format!("{CAPABILITY_OPTIONAL_MAX_TURNS},{CAPABILITY_READS_STAGES},{CAPABILITY_STAGE_PROMPTS}"),
            ));
        }
        req
    }

    /// A request from a client older than Tamma Desktop 0.1.67: no
    /// capabilities beyond what `body` declares.
    pub fn request_as_old_client(&self, path: &str, body: &Value) -> LiteRequest {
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

    /// `GET` [`LITE_WORKFLOW_CATALOG_PATH`] as a current client sends it, at
    /// `protocol` (no header for `None`), with an `If-None-Match` if given.
    pub fn catalog_request(
        &self,
        protocol: Option<&str>,
        if_none_match: Option<&str>,
    ) -> LiteRequest {
        let path = LITE_WORKFLOW_CATALOG_PATH;
        let proof = client::dpop_proof(
            &self.device,
            &self.device_id,
            "GET",
            path,
            &self.bearer,
            self.t.now(),
        );
        let mut headers = vec![
            (
                "authorization".to_string(),
                format!("Bearer {}", self.bearer),
            ),
            (DPOP_HEADER.to_string(), proof),
            (
                CLIENT_CAPABILITIES_HEADER.to_string(),
                format!("{CAPABILITY_OPTIONAL_MAX_TURNS},{CAPABILITY_READS_STAGES},{CAPABILITY_STAGE_PROMPTS}"),
            ),
        ];
        if let Some(p) = protocol {
            headers.push((PROTOCOL_VERSION_HEADER.to_string(), p.to_string()));
        }
        if let Some(e) = if_none_match {
            headers.push(("if-none-match".to_string(), e.to_string()));
        }
        LiteRequest {
            method: "GET".into(),
            path: path.into(),
            headers,
            body: Vec::new(),
        }
    }

    /// The catalog at protocol v2.
    pub fn catalog(&self) -> Resp {
        to_resp(self.t.send(self.catalog_request(Some("v2"), None)))
    }

    /// POST with a fresh proof; waits out short rate limits.
    pub fn post(&self, path: &str, body: Value) -> Resp {
        self.send_when_allowed(path, || self.request(path, &body))
    }

    /// Sends what `make` gives, and again after a short rate limit.
    fn send_when_allowed(&self, path: &str, make: impl Fn() -> LiteRequest) -> Resp {
        for _ in 0..8 {
            let r = to_resp(self.t.send(make()));
            let retry = r.body["retry_after_ms"].as_u64().unwrap_or(u64::MAX);
            if r.status == 429 && r.body["code"] == "rate_limited" && (1..=5_000).contains(&retry) {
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
        body: Body::from_value(serde_json::from_slice(&r.body).unwrap_or(Value::Null)),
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
    /// What the step asks to be done with the change, if anything.
    pub action: Option<String>,
}

fn action_of(directive: &Body) -> Option<String> {
    let calls = directive["exact_calls"].as_array()?;
    let [call] = calls else {
        return None;
    };
    call["action_key"].as_str().map(String::from)
}

impl Cursor {
    pub fn from_start(r: &Resp) -> Self {
        assert_eq!(r.status, 200, "start: {}", r.body);
        Self {
            run_token: r.body["run_token"].to_value(),
            step_seq: r.body["directive"]["step_seq"].as_u64().expect("seq"),
            stage: r.body["directive"]["stage_id"]
                .as_str()
                .expect("stage")
                .into(),
            action: action_of(&r.body["directive"]),
        }
    }

    pub fn apply(&mut self, r: &Resp) -> String {
        assert_eq!(r.status, 200, "step failed: {}", r.body);
        self.run_token = r.body["run_token"].to_value();
        let kind = r.body["decision"]["kind"]
            .as_str()
            .expect("kind")
            .to_string();
        let body = &r.body["decision"]["body"];
        if kind == "execute" {
            self.step_seq = body["step_seq"].as_u64().expect("seq");
            self.stage = body["stage_id"].as_str().expect("stage").into();
            self.action = action_of(body);
        }
        kind
    }

    pub fn step(&mut self, s: &Seat<'_>, receipt: Value) -> (String, Resp) {
        let r = s.next(self, receipt);
        (self.apply(&r), r)
    }
}

pub fn event_kinds(body: &Body) -> Vec<String> {
    body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind").to_string())
        .collect()
}

pub fn assert_empty_events(tail: &Resp) {
    assert!(
        tail.body["events"] == json!([]),
        "expected empty events list after last seq"
    );
}

pub fn assert_same_run_id(s1: &Resp, s2: &Resp) {
    assert!(
        s1.body["run_id"] == s2.body["run_id"],
        "replayed start returned a different run id"
    );
}

pub fn assert_healthz_ok(r: &LiteResponse) {
    assert!(
        r.body == b"ok",
        "unexpected /healthz body ({} bytes)",
        r.body.len()
    );
}

/// Drive a v2 run of the flow to the step that asks for the push. It follows
/// the gateway and knows no step of the flow, so it also works on the live ones.
pub fn at_push(s: &Seat<'_>, k: &ClientKeys) -> Cursor {
    let r = s.start_v2(&k.main_flow);
    assert_eq!(r.status, 200, "start: {}", r.body);
    assert_eq!(r.body["protocol_version"], "v2");
    let version = |tag: &str| {
        let (id, v) = tag.split_once('@').expect("tag");
        (id.to_string(), Version::parse(v).expect("version"))
    };
    let (got, want) = (r.body["pack_version"].as_str(), version(&k.expected_pack));
    let got = version(got.expect("pack_version"));
    assert!(got.0 == want.0 && got.1 >= want.1, "{got:?}, not {want:?}");
    let mut c = Cursor::from_start(&r);
    for _ in 0..20 {
        if c.action.as_deref() == Some("push") {
            return c;
        }
        let all = receipt(&["plan", "patch", "test_report", "review"]);
        assert_eq!(c.step(s, all).0, "execute");
    }
    panic!("no push after 20 steps");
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
        json!({"workflow_id": k.main_flow, "issue": issue()}),
    );
    assert_eq!(r.status, 426, "v1 start: {}", r.body);
    assert!(
        r.body["code"] == "PROTOCOL.UPDATE_REQUIRED",
        "v1 start code: {}",
        r.body
    );
    done.push("v1 start → 426 PROTOCOL.UPDATE_REQUIRED");

    // -- going on with a run after a lost answer -----------------------------
    let r = a.start_v2(&k.main_flow);
    let mut lost = Cursor::from_start(&r);
    let id = r.body["run_id"].to_value();
    let r = a.post(LITE_CONTINUE_PATH, json!({"run_id": id}));
    assert_eq!(r.status, 200, "continue: {}", r.body);
    assert!(r.body["outcome"] == "continued", "continue: {}", r.body);
    let next = r.body["next"].clone();
    assert!(
        next["decision"]["body"]["step_seq"] == lost.step_seq,
        "continue returned unexpected step_seq"
    );
    let old = a.next(&lost, receipt(&["plan"]));
    assert!(
        old.status == 409 && old.body["reason"] == "token_replaced",
        "old token after continue: status {} {}",
        old.status,
        old.body
    );
    lost.run_token = next["run_token"].to_value();
    let r = a.post("/v1/workflows/cancel", json!({"run_token": lost.run_token}));
    assert_eq!(r.status, 200, "cancel: {}", r.body);
    let r = a.post(LITE_CONTINUE_PATH, json!({"run_id": id}));
    assert_eq!(r.status, 200, "continue an ended run: {}", r.body);
    assert!(
        r.body["outcome"] == "already_ended",
        "continue ended run: {}",
        r.body
    );
    done.push("continue by run id → same step, old token refused, ended run says so");

    // -- a full v2 run with a human wait ------------------------------------
    let mut run = at_push(&a, k);
    let (kind, r) = run.step(&a, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"].clone();
    assert!(wait["action_key"] == "push", "await_human: {}", r.body);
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
    assert_eq!(run.action.as_deref(), Some("push"));
    done.push("start → steps → await_human → respond");

    // Idempotent replay of the same receipt.
    let before = run.clone();
    let first = a.next(&before, action_receipt("push", "done"));
    assert_eq!(first.status, 200, "{}", first.body);
    let again = a.next(&before, action_receipt("push", "done"));
    assert_eq!(again.status, 200, "{}", again.body);
    assert!(again.replay, "replay header missing");
    assert!(again.body == first.body, "replayed response differed");
    // A different receipt for an answered step is refused.
    let other = a.next(&before, action_receipt("push", "denied"));
    assert_eq!(other.status, 409, "{}", other.body);
    run.apply(&first);
    done.push("idempotent replay + conflicting receipt refused");

    let (kind, r) = run.step(&a, action_receipt("open_pull_request", "done"));
    assert_eq!(kind, "complete", "{}", r.body);
    assert!(
        r.body["decision"]["body"]["outcome"] == "succeeded",
        "complete outcome: {}",
        r.body
    );

    // -- events ---------------------------------------------------------------
    let ev = a.events(&run.run_token, 0);
    assert_eq!(ev.status, 200, "{}", ev.body);
    assert!(
        ev.body["protocol_version"] == "v2",
        "events protocol_version: {}",
        ev.body
    );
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
    assert_eq!(tail.status, 200, "events after the last: {}", tail.body);
    assert_empty_events(&tail);
    done.push("run events: ordered, gap-free, paged by after_seq");

    // -- seat isolation ------------------------------------------------------
    let b = Seat::new(t, k, &tenant, "seat-b");
    let r = b.register();
    assert_eq!(r.status, 201, "register seat-b: {}", r.body);
    let r = b.events(&run.run_token, 0);
    assert_eq!(r.status, 403, "another seat read events: {}", r.body);
    let r = b.next(&run, action_receipt("push", "done"));
    assert_eq!(r.status, 403, "another seat drove a run: {}", r.body);
    done.push("seat isolation");

    // -- denied delivery ends not_delivered ----------------------------------
    // A flow may offer one more delivery action after a denied push (a
    // merge) or none; either way, every action denied ends not_delivered.
    let mut run = at_push(&b, k);
    let (mut kind, mut r) = run.step(&b, action_receipt("push", "denied"));
    if kind == "execute" {
        assert_eq!(run.action.as_deref(), Some("merge"), "{}", r.body);
        (kind, r) = run.step(&b, action_receipt("merge", "denied"));
    }
    assert_eq!(kind, "complete", "{}", r.body);
    assert!(
        r.body["decision"]["body"]["outcome"] == "not_delivered",
        "denied delivery outcome: {}",
        r.body
    );
    done.push("denied actions → not_delivered");

    // -- start idempotency -----------------------------------------------------
    let body = json!({"workflow_id": k.other_flow, "issue": issue(), "protocol_version": "v2", "client_request_id": "cid-1"});
    let s1 = b.post("/v1/workflows/start", body.clone());
    assert_eq!(s1.status, 200, "{}", s1.body);
    let s2 = b.post("/v1/workflows/start", body);
    assert_eq!(s2.status, 200, "{}", s2.body);
    assert!(s2.replay);
    assert_same_run_id(&s1, &s2);
    done.push("start idempotency by client_request_id");

    // -- DPoP proof replay -----------------------------------------------------
    let req = b.request(
        "/v1/workflows/events",
        &json!({"run_token": s1.body["run_token"]}),
    );
    let send = || b.send_when_allowed("/v1/workflows/events", || req.clone());
    let first = send();
    assert_eq!(first.status, 200, "{}", first.body);
    let replayed = send();
    assert_eq!(replayed.status, 403, "replayed proof: {}", replayed.body);
    assert!(
        replayed.body["code"] == "replay_detected",
        "replayed proof: {}",
        replayed.body
    );
    done.push("DPoP proof replay refused");

    // -- entitlement -----------------------------------------------------------
    let off = Seat::with_tier(t, k, &tenant, "seat-off", SeatTier::Free, false);
    let r = off.register();
    assert_eq!(r.status, 403, "{}", r.body);
    assert!(
        r.body["code"] == "ENTITLEMENT.TAMMA_AI_REQUIRED",
        "entitlement: {}",
        r.body
    );
    done.push("Tamma AI flag required");

    // -- revocation --------------------------------------------------------------
    // Uses a dedicated seat for device revocation checks.
    let d = Seat::new(t, k, &tenant, "seat-d");
    assert_eq!(d.register().status, 201);
    let s = d.start_v2(&k.other_flow);
    assert_eq!(s.status, 200, "{}", s.body);
    let r = d.post("/v1/devices/revoke", json!({"device_id": d.device_id}));
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body["revoked"] == true, "revoke: {}", r.body);
    let r = d.events(&s.body["run_token"].to_value(), 0);
    assert_eq!(r.status, 401, "revoked device still works: {}", r.body);
    let r = d.register();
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
        assert!(r.body["revoked"] == true, "admin revoke: {}", r.body);
        assert_eq!(c.start_v2(&k.main_flow).status, 401);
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
        assert!(r.body["erased"] == true, "admin erase: {}", r.body);
        assert_eq!(e.start_v2(&k.main_flow).status, 401);
        assert_eq!(e.other_device(k, "dev-e2").register().status, 403);
        done.push("admin erases a seat; no device can be enrolled");
    }
    done
}
