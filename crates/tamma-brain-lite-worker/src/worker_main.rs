//! Worker and Durable Object entry points.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use tamma_brain_core::CoreError;
use tamma_brain_lite::{
    seat::ERASE_PATH, Front, LiteRequest, LiteResponse, LiteSettings, SeatService,
};
use tamma_brain_protocol::limits::MAX_BODY_BYTES;
use worker::{
    console_error, durable_object, event, js_sys, Context, Date, DurableObject, Env, Headers,
    Method, Request, RequestInit, Response, Result, State,
};

use crate::{packs::PackCache, sql::SqlSeatStorage};

const SEATS: &str = "SEATS";
/// After an admin seat erase, the Durable Object deletes all its storage
/// (tombstones, erased-seat marker and seat binding included) this long
/// afterwards: longer than any seat bearer's lifetime plus clock skew (see
/// `tamma_brain_core::auth::SEAT_ERASE_GRACE_MS`).
const ERASE_ALARM_MS: i64 = tamma_brain_core::auth::SEAT_ERASE_GRACE_MS as i64;

fn now() -> u64 {
    Date::now().as_millis()
}

fn settings(env: &Env) -> std::result::Result<LiteSettings, String> {
    LiteSettings::from_env(&|name| {
        env.secret(name)
            .map(|s| s.to_string())
            .or_else(|_| env.var(name).map(|v| v.to_string()))
            .ok()
    })
}

fn channel(env: &Env) -> String {
    env.var("CHANNEL")
        .map(|v| v.to_string())
        .unwrap_or_else(|_| "lite".into())
}

fn to_response(r: LiteResponse) -> Result<Response> {
    let headers = Headers::new();
    for (k, v) in &r.headers {
        headers.set(k, v)?;
    }
    Ok(Response::from_bytes(r.body)?
        .with_status(r.status)
        .with_headers(headers))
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

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    if req.method() == Method::Get && req.path() == "/healthz" {
        return Response::ok("ok");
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
    let mut init = RequestInit::new();
    init.with_method(Method::from(lreq.method.clone()))
        .with_headers(headers)
        .with_body(Some(js_sys::Uint8Array::from(lreq.body.as_slice()).into()));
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
}

impl DurableObject for SeatObject {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            service: RefCell::new(None),
            settings: RefCell::new(None),
            packs: PackCache::default(),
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
            // Before the pack fetch: an erase must not depend on R2, nor write
            // the channel high-water mark into the seat's storage.
            let resp = svc.handle_erase(&lreq, now());
            if resp.status == 200 {
                // The erase is committed; schedule the final wipe. If
                // scheduling fails, answer 503 so the caller retries (erase is
                // idempotent).
                if let Err(e) = self.state.storage().set_alarm(ERASE_ALARM_MS).await {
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
                &self.env,
                &channel(&self.env),
                &cfg,
                svc.storage().as_ref(),
                now(),
            )
            .await
        {
            Ok(p) => p,
            Err(e) => return to_response(LiteResponse::from(e)),
        };
        // No await from here on: the request runs to completion atomically.
        to_response(svc.handle(&packs, &lreq, now()))
    }

    /// The erase grace period is over: delete everything this seat's object
    /// stores, including the tombstones and the seat binding.
    async fn alarm(&self) -> Result<Response> {
        self.state.storage().delete_all().await?;
        // The cached service points at tables that no longer exist; the next
        // request rebuilds the schema on an empty, unbound storage.
        *self.service.borrow_mut() = None;
        Response::ok("erased")
    }
}
