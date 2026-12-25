//! Worker and Durable Object entry points.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use tamma_brain_core::flow_relay::{self, RelayKeys};
use tamma_brain_core::CoreError;
use tamma_brain_lite::flow_relay::{relay_flow_store, RelayRequest};
use tamma_brain_lite::{
    packs::{Need, PackCache},
    retention::{self, AlarmAction},
    seat::ERASE_PATH,
    Front, LiteRequest, LiteResponse, LiteSettings, MemSeatStorage, SeatService,
};
use tamma_brain_protocol::{
    limits::MAX_BODY_BYTES, FLOW_RELAY_KID_HEADER, FLOW_RELAY_PREFIX, FLOW_RELAY_SIG_HEADER,
    FLOW_RELAY_TS_HEADER, LITE_FLOWS_PATH,
};
use worker::{
    console_error, durable_object, event, js_sys, Context, Date, DurableObject, Env, Headers,
    Method, Request, RequestInit, Response, Result, ScheduledTime, State,
};

use crate::{
    packs::{R2Store, BRAIN_FLOWS, LITE_FLOWS},
    sql::SqlSeatStorage,
};

const SEATS: &str = "SEATS";

fn now() -> u64 {
    Date::now().as_millis()
}

fn at(ms: u64) -> ScheduledTime {
    ScheduledTime::new(js_sys::Date::new(&(ms as f64).into()))
}

fn settings(env: &Env) -> std::result::Result<LiteSettings, String> {
    LiteSettings::from_env(&|name| {
        env.secret(name)
            .map(|s| s.to_string())
            .or_else(|_| env.var(name).map(|v| v.to_string()))
            .ok()
    })
}

fn to_response(r: LiteResponse) -> Result<Response> {
    let headers = Headers::new();
    for (k, v) in &r.headers {
        headers.set(k, v)?;
    }
    // A 304 (the workflow catalog's ETag) may carry no body, not even an
    // empty one: the runtime refuses to build it.
    let response = if matches!(r.status, 101 | 204 | 205 | 304) {
        Response::empty()?
    } else {
        Response::from_bytes(r.body)?
    };
    Ok(response.with_status(r.status).with_headers(headers))
}

fn unavailable(detail: &str) -> Result<Response> {
    console_error!("lite misconfigured: {detail}");
    to_response(LiteResponse::from(CoreError::CellUnavailable {
        retry_after_ms: 30_000,
    }))
}

async fn read(mut req: Request) -> Result<std::result::Result<LiteRequest, LiteResponse>> {
    if req
        .headers()
        .get("content-length")?
        .and_then(|l| l.parse::<usize>().ok())
        .is_some_and(|l| l > MAX_BODY_BYTES)
    {
        return Ok(Err(LiteResponse::payload_too_large()));
    }
    let body = req.bytes().await?;
    if body.len() > MAX_BODY_BYTES {
        return Ok(Err(LiteResponse::payload_too_large()));
    }
    let headers = req
        .headers()
        .entries()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    Ok(Ok(LiteRequest {
        method: req.method().to_string(),
        path: req.path(),
        headers,
        body,
    }))
}

thread_local! {
    static FRONT: RefCell<Option<Rc<Front>>> = const { RefCell::new(None) };
}

fn front(env: &Env) -> std::result::Result<Rc<Front>, String> {
    if let Some(f) = FRONT.with(|f| f.borrow().clone()) {
        return Ok(f);
    }
    let f = Rc::new(Front::new(&settings(env)?));
    FRONT.with(|c| *c.borrow_mut() = Some(f.clone()));
    Ok(f)
}

/// This isolate's view of the flow store, for [`flows`].
struct FlowsView {
    settings: LiteSettings,
    packs: PackCache,
    seen: MemSeatStorage,
}

thread_local! {
    static FLOWS: RefCell<Option<Rc<FlowsView>>> = const { RefCell::new(None) };
}

/// `GET /v1/lite/flows`: what new runs start on, read and chosen as a seat
/// does. It reads the store at most once a minute, whoever asks.
async fn flows(env: &Env) -> Result<Response> {
    let known = FLOWS.with(|f| f.borrow().clone());
    let view = match known {
        Some(v) => v,
        None => {
            let v = Rc::new(FlowsView {
                settings: match settings(env) {
                    Ok(s) => s,
                    Err(e) => return unavailable(&e),
                },
                packs: PackCache::default(),
                seen: MemSeatStorage::default(),
            });
            FLOWS.with(|f| *f.borrow_mut() = Some(v.clone()));
            v
        }
    };
    let got = view
        .packs
        .get(
            &R2Store(env, LITE_FLOWS),
            &view.settings,
            &view.seen,
            &Need::NewRun,
            now(),
            &log,
        )
        .await;
    match (got, view.packs.status()) {
        (Ok(_), Some(s)) => {
            let body = serde_json::to_vec(&s)?;
            to_response(LiteResponse::json_bytes(200, body))
        }
        (Err(e), _) => to_response(LiteResponse::from(e)),
        (Ok(_), None) => unavailable("no flow store status"),
    }
}

fn log(line: &str) {
    console_error!("{line}");
}

/// The brain flow-store relay (any method: the relay answers 405 itself).
/// `FLOW_RELAY_KEYS` (the cells' keys) is a secret set by the Hetzner deploy
/// alone; without it, or if it does not parse, nothing is served.
/// `FLOW_RELAY_API_KEYS` (the SaaS API's keys, set by Tam-ma/tamma's "Flow
/// relay API key" workflow alone) adds a reader when set. If it does not
/// parse, only the API reader is refused (logged); if it shares an id with
/// the cells' list, nothing is served.
async fn flow_store(req: &Request, env: &Env) -> Result<Response> {
    let api = env
        .secret(flow_relay::API_KEYS_SECRET)
        .ok()
        .map(|s| s.to_string());
    let keys = match env.secret(flow_relay::CELL_KEYS_SECRET) {
        Ok(s) => match RelayKeys::from_secrets(&s.to_string(), api.as_deref()) {
            Ok((k, refused)) => {
                if let Some(e) = refused {
                    // No API reader; the cells' keys are still served.
                    log(&format!("flow store relay: API reader refused: {e}"));
                }
                Some(k)
            }
            Err(e) => {
                // The parse error never carries key material.
                log(&format!("flow store relay: {e}"));
                None
            }
        },
        Err(_) => None,
    };
    let channels = flow_relay::channels(
        env.var("BRAIN_FLOW_CHANNELS")
            .ok()
            .map(|v| v.to_string())
            .as_deref(),
    );
    let url = req.url()?;
    let mut headers = Vec::new();
    for name in [
        FLOW_RELAY_KID_HEADER,
        FLOW_RELAY_TS_HEADER,
        FLOW_RELAY_SIG_HEADER,
    ] {
        if let Some(v) = req.headers().get(name)? {
            headers.push((name.to_string(), v));
        }
    }
    let method = req.method().to_string();
    let path = url.path();
    let rreq = RelayRequest {
        method: &method,
        path,
        has_query: url.query().is_some(),
        headers: &headers,
    };
    to_response(
        relay_flow_store(
            &R2Store(env, BRAIN_FLOWS),
            keys.as_ref(),
            &channels,
            &rreq,
            now(),
            &log,
        )
        .await,
    )
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    if req.method() == Method::Get && req.path() == "/healthz" {
        return Response::ok("ok");
    }
    if req.method() == Method::Get && req.path() == LITE_FLOWS_PATH {
        return flows(&env).await;
    }
    if req.path().starts_with(FLOW_RELAY_PREFIX) {
        return flow_store(&req, &env).await;
    }
    let front = match front(&env) {
        Ok(f) => f,
        Err(e) => return unavailable(&e),
    };
    let lreq = match read(req).await? {
        Ok(r) => r,
        Err(resp) => return to_response(resp),
    };
    let seat = match front.seat_for(&lreq, now()) {
        Ok(s) => s,
        Err(resp) => return to_response(resp),
    };
    // Forward to the seat's object. The path is what DPoP proofs bind.
    let headers = Headers::new();
    for (k, v) in &lreq.headers {
        headers.set(k, v)?;
    }
    let method = Method::from(lreq.method.clone());
    let mut init = RequestInit::new();
    init.with_method(method.clone()).with_headers(headers);
    // A GET (the workflow catalog) cannot carry a body, not even an empty one.
    if method != Method::Get && method != Method::Head {
        init.with_body(Some(js_sys::Uint8Array::from(lreq.body.as_slice()).into()));
    }
    let fwd = Request::new_with_init(&format!("https://seat.internal{}", lreq.path), &init)?;
    env.durable_object(SEATS)?
        .id_from_name(&seat)?
        .get_stub()?
        .fetch_with_request(fwd)
        .await
}

/// One seat: its SQLite state, its engine, its limits.
#[durable_object]
pub struct SeatObject {
    state: State,
    env: Env,
    service: RefCell<Option<Rc<SeatService<SqlSeatStorage>>>>,
    settings: RefCell<Option<Rc<LiteSettings>>>,
    packs: PackCache,
    /// The alarm as last read or set by this instance: `None` until known.
    /// Only this object sets its alarm, so the cache stays true until the
    /// object is evicted.
    alarm: Cell<Option<Option<u64>>>,
}

impl SeatObject {
    fn service(
        &self,
    ) -> std::result::Result<(Rc<SeatService<SqlSeatStorage>>, Rc<LiteSettings>), String> {
        if let (Some(s), Some(c)) = (
            self.service.borrow().clone(),
            self.settings.borrow().clone(),
        ) {
            return Ok((s, c));
        }
        let cfg = Rc::new(settings(&self.env)?);
        let store = SqlSeatStorage::new(self.state.storage().sql()).map_err(|e| e.to_string())?;
        let svc = Rc::new(SeatService::new(Arc::new(store), &cfg));
        *self.service.borrow_mut() = Some(svc.clone());
        *self.settings.borrow_mut() = Some(cfg.clone());
        Ok((svc, cfg))
    }

    async fn current_alarm(&self) -> Result<Option<u64>> {
        if let Some(a) = self.alarm.get() {
            return Ok(a);
        }
        let a = self
            .state
            .storage()
            .get_alarm()
            .await?
            .map(|ms| ms.max(0) as u64);
        self.alarm.set(Some(a));
        Ok(a)
    }

    async fn set_alarm(&self, ms: u64) -> Result<()> {
        // Unknown until the write is confirmed.
        self.alarm.set(None);
        self.state.storage().set_alarm(at(ms)).await?;
        self.alarm.set(Some(Some(ms)));
        Ok(())
    }

    /// After a request: make sure the alarm fires by the time the oldest
    /// stored row expires (see `tamma_brain_lite::retention`). A failure is
    /// logged, not answered: the request's own work is done, and the next
    /// request tries again.
    async fn keep_retention_alarm(&self, svc: &SeatService<SqlSeatStorage>) {
        let current = match self.current_alarm().await {
            Ok(a) => a,
            Err(e) => {
                console_error!("seat alarm could not be read: {e}");
                return;
            }
        };
        if let Some(t) = retention::after_request(svc.storage().as_ref(), current, now()) {
            if let Err(e) = self.set_alarm(t).await {
                console_error!("seat retention alarm could not be set: {e}");
            }
        }
    }
}

impl DurableObject for SeatObject {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            service: RefCell::new(None),
            settings: RefCell::new(None),
            packs: PackCache::default(),
            alarm: Cell::new(None),
        }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        let (svc, cfg) = match self.service() {
            Ok(v) => v,
            Err(e) => return unavailable(&e),
        };
        let lreq = match read(req).await? {
            Ok(r) => r,
            Err(resp) => return to_response(resp),
        };
        if lreq.path == ERASE_PATH {
            // Before the flow store is read: an erase must not depend on R2,
            // nor write the index's `seq` into the seat's storage.
            let resp = svc.handle_erase(&lreq, now());
            if resp.status == 200 {
                // The erase is committed and recorded when the final wipe is
                // due; schedule it. This replaces any retention alarm (the
                // erase deleted those rows). If scheduling fails, answer 503
                // so the caller retries (erase is idempotent).
                let set = match retention::erase_due_at(svc.storage().as_ref(), now()) {
                    Ok(Some(t)) => self.set_alarm(t).await,
                    _ => Err(worker::Error::RustError("erase time unreadable".into())),
                };
                if let Err(e) = set {
                    console_error!("seat erase alarm could not be set: {e}");
                    return to_response(LiteResponse::from(CoreError::CellUnavailable {
                        retry_after_ms: 5_000,
                    }));
                }
            }
            return to_response(resp);
        }
        let packs = match self
            .packs
            .get(
                &R2Store(&self.env, LITE_FLOWS),
                &cfg,
                svc.storage().as_ref(),
                &Need::of(&lreq, &cfg, svc.storage().as_ref()),
                now(),
                &log,
            )
            .await
        {
            Ok(p) => p,
            Err(e) => return to_response(LiteResponse::from(e)),
        };
        // No await until the request is served: it runs to completion
        // atomically.
        let resp = svc.handle(&packs, &lreq, now());
        self.keep_retention_alarm(&svc).await;
        to_response(resp)
    }

    /// Erase or retention (see `tamma_brain_lite::retention`). Once an erase
    /// is due, delete everything this seat's object stores, including the
    /// tombstones and the seat binding. Otherwise purge expired rows and set
    /// the alarm for the next expiry, or clear it when nothing is left.
    async fn alarm(&self) -> Result<Response> {
        // The alarm needs no settings: read the storage directly.
        let store = SqlSeatStorage::new(self.state.storage().sql())?;
        // The runtime clears a fired alarm; whatever happens next is known.
        self.alarm.set(Some(None));
        match retention::on_alarm(&store, now()) {
            AlarmAction::DeleteAll => {
                self.state.storage().delete_all().await?;
                // The cached service points at tables that no longer exist;
                // the next request rebuilds the schema on an empty, unbound
                // storage.
                *self.service.borrow_mut() = None;
                self.alarm.set(None);
                Response::ok("erased")
            }
            AlarmAction::SetAt(t) => {
                // An error fails the alarm, and the runtime retries it.
                self.set_alarm(t).await?;
                Response::ok("purged")
            }
            AlarmAction::Clear => {
                self.state.storage().delete_alarm().await?;
                self.alarm.set(Some(None));
                Response::ok("purged")
            }
        }
    }
}
