//! Worker entry: read just enough to route, then forward the request as is.
//!
//! Fail open: any error in the routing logic, and a broken Lite for a request
//! Hetzner can also answer, sends the request to Hetzner (see the crate docs).
//! A seat erase is the exception: any router error, or a failed write to the
//! erasure log, answers `503`.

use worker::{
    console_error, event, js_sys, Context, Date, Env, Fetch, Headers, Method, Request, RequestInit,
    Response, Result,
};

use crate::{
    after_lite, is_flow_relay, logged_erase_body, need, on_router_error, pick_revoke,
    route_by_tier, route_by_token, settle_disconnect, settle_erase, AfterLite, EraseOutcome,
    LiteReason, Need, OnRouterError, RevokeAnswer, Target, DISCONNECT_INCOMPLETE_BODY, DPOP_HEADER,
    ERASE_INCOMPLETE_BODY, ERASE_PATH, ERASURE_LOG_BINDING, LITE_UNAVAILABLE_BODY, MAX_ROUTED_BODY,
    PAYLOAD_TOO_LARGE_BODY, REVOKE_INCOMPLETE_BODY,
};

const LITE: &str = "LITE";

/// Rebuild a request with the same method, path, query, headers and body.
fn rebuild(url: &str, method: Method, headers: &Headers, body: Option<&[u8]>) -> Result<Request> {
    let mut init = RequestInit::new();
    init.with_method(method).with_headers(headers.clone());
    if let Some(b) = body {
        init.with_body(Some(js_sys::Uint8Array::from(b).into()));
    }
    Request::new_with_init(url, &init)
}

/// Hetzner URL for a request: the original URL in production (a Worker's
/// subrequest to its own hostname goes to the origin), or `UPSTREAM_ORIGIN`
/// when the router runs on a test hostname.
fn hetzner_url(req: &Request, env: &Env) -> Result<String> {
    let url = req.url()?;
    Ok(match env.var("UPSTREAM_ORIGIN") {
        Ok(origin) => {
            let origin = origin.to_string();
            let mut u = format!("{}{}", origin.trim_end_matches('/'), url.path());
            if let Some(q) = url.query() {
                u.push('?');
                u.push_str(q);
            }
            u
        }
        Err(_) => url.to_string(),
    })
}

async fn to_lite(
    env: &Env,
    url: &str,
    method: Method,
    headers: &Headers,
    body: &[u8],
) -> Result<Response> {
    // A GET or HEAD cannot carry a body, not even an empty one.
    let body = (method != Method::Get && method != Method::Head).then_some(body);
    env.service(LITE)?
        .fetch_request(rebuild(url, method, headers, body)?)
        .await
}

/// Status and body of a backend answer, or `None` if it could not be reached.
/// `what` names the call in the log ("revoke" or "erase").
async fn settle(what: &str, r: Result<Response>) -> Option<(u16, Vec<u8>)> {
    match r {
        Ok(mut r) => match r.bytes().await {
            Ok(b) => Some((r.status_code(), b)),
            Err(e) => {
                console_error!("{what} answer unreadable: {e}");
                None
            }
        },
        Err(e) => {
            console_error!("{what} backend unreachable: {e}");
            None
        }
    }
}

async fn to_hetzner(
    url: &str,
    method: Method,
    headers: &Headers,
    body: Option<&[u8]>,
) -> Result<Response> {
    Fetch::Request(rebuild(url, method, headers, body)?)
        .send()
        .await
}

/// An answer the router makes itself: an error or a retry, never cached.
fn json(status: u16, body: &str, retry_after_s: Option<&str>) -> Result<Response> {
    let h = Headers::new();
    h.set("content-type", "application/json")?;
    h.set("cache-control", "no-store")?;
    if let Some(s) = retry_after_s {
        h.set("retry-after", s)?;
    }
    Ok(Response::ok(body)?.with_status(status).with_headers(h))
}

/// A buffered backend JSON answer. The body was already decoded; send only
/// what describes it.
fn answer(status: u16, body: Vec<u8>) -> Result<Response> {
    let out = Headers::new();
    out.set("content-type", "application/json")?;
    out.set("cache-control", "no-store")?;
    Ok(Response::from_bytes(body)?
        .with_status(status)
        .with_headers(out))
}

fn too_large() -> Result<Response> {
    json(413, PAYLOAD_TOO_LARGE_BODY, None)
}

/// Write one erasure-log entry (see [`settle_erase`]). The log lines name
/// no ids, and not the KV error either, which could echo the key.
async fn put_erasure(env: &Env, key: String, ttl_s: u64) -> std::result::Result<(), ()> {
    let Ok(kv) = env.kv(ERASURE_LOG_BINDING) else {
        console_error!("erasure log binding {ERASURE_LOG_BINDING} missing; 503");
        return Err(());
    };
    let written = match kv.put(&key, "1") {
        Ok(put) => put.expiration_ttl(ttl_s).execute().await.is_ok(),
        Err(_) => false,
    };
    if written {
        Ok(())
    } else {
        console_error!("erasure log write failed; 503");
        Err(())
    }
}

/// The outcome of routing a buffered request.
enum Routed {
    Done(Response),
    /// Send it to Hetzner, as without the router.
    Hetzner,
    /// A revoke both backends already saw: answer "retry", never resend.
    RetryRevoke,
    /// An erase not confirmed by both backends: answer "retry", never resend.
    RetryErase,
}

/// Route a buffered request. Any `Err` here also ends at Hetzner, except
/// for a seat erase (see [`on_router_error`]).
async fn route(
    env: &Env,
    n: Need,
    path: &str,
    method: Method,
    headers: &Headers,
    body: &[u8],
    upstream: &str,
) -> Result<Routed> {
    let lite_url = format!("https://lite.internal{path}");
    let (target, reason) = match n {
        Need::RunToken => (route_by_token(body), LiteReason::LiteToken),
        Need::SeatTier => (
            route_by_tier(headers.get("authorization")?.as_deref()),
            LiteReason::FreeTier,
        ),
        Need::Lite if is_flow_relay(path) => (Target::Lite, LiteReason::Relay),
        Need::Lite => (Target::Lite, LiteReason::Chosen),
        Need::Both => (Target::Both, LiteReason::FreeTier),
        Need::Nothing | Need::Disconnect => (Target::Hetzner, LiteReason::FreeTier),
    };
    match target {
        Target::Hetzner => Ok(Routed::Hetzner),
        Target::Lite => {
            let lite = to_lite(env, &lite_url, method, headers, body).await;
            let status = match &lite {
                Ok(r) => Some(r.status_code()),
                Err(e) => {
                    console_error!("lite unreachable for {path}: {e}");
                    None
                }
            };
            match (after_lite(reason, status), lite) {
                (AfterLite::Serve, Ok(r)) => Ok(Routed::Done(r)),
                (AfterLite::Hetzner, _) => {
                    console_error!("lite broken for {path} ({status:?}); sending to Hetzner");
                    Ok(Routed::Hetzner)
                }
                _ => {
                    console_error!("lite down for a lite-only {path} ({status:?}); 503");
                    Ok(Routed::Done(json(503, LITE_UNAVAILABLE_BODY, Some("5"))?))
                }
            }
        }
        Target::Both => {
            // Both at once; the same DPoP proof is valid once per backend
            // (separate replay stores). No proof means the admin bearer. A
            // seat erase is admin only and is settled by `settle_erase`.
            let admin = headers.get(DPOP_HEADER)?.is_none();
            let what = if path == ERASE_PATH {
                "erase"
            } else {
                "revoke"
            };
            let lite_method = method.clone();
            let (l, h) = futures_util::join!(
                async {
                    settle(
                        what,
                        to_lite(env, &lite_url, lite_method, headers, body).await,
                    )
                    .await
                },
                async {
                    settle(
                        what,
                        to_hetzner(upstream, method, headers, Some(body)).await,
                    )
                    .await
                },
            );
            if path == ERASE_PATH {
                let outcome = settle_erase(
                    l.as_ref().map(|(s, b)| (*s, b.as_slice())),
                    h.as_ref().map(|(s, b)| (*s, b.as_slice())),
                    body,
                    Date::now().as_millis(),
                    |key, ttl| put_erasure(env, key, ttl),
                )
                .await;
                let h_status = h.as_ref().map(|(s, _)| *s);
                return Ok(match (outcome, h) {
                    (EraseOutcome::Logged, Some(_)) => {
                        match answer(200, logged_erase_body().into_bytes()) {
                            Ok(r) => Routed::Done(r),
                            Err(e) => {
                                console_error!("erase answer could not be built: {e}");
                                Routed::RetryErase
                            }
                        }
                    }
                    (EraseOutcome::Refused, Some((status, b))) => match answer(status, b) {
                        Ok(r) => Routed::Done(r),
                        Err(e) => {
                            console_error!("erase answer could not be built: {e}");
                            Routed::RetryErase
                        }
                    },
                    _ => {
                        console_error!(
                            "erase not settled (lite {:?}, hetzner {h_status:?})",
                            l.as_ref().map(|(s, _)| *s)
                        );
                        Routed::RetryErase
                    }
                });
            }
            match &l {
                Some((s, _)) if *s < 300 => {}
                Some((s, _)) if !admin && *s < 500 => {} // device not on Lite
                other => console_error!(
                    "revoke not accepted by lite ({:?}, admin={admin})",
                    other.as_ref().map(|(s, _)| *s)
                ),
            }
            let pick = pick_revoke(
                admin,
                l.as_ref().map(|(s, b)| (*s, b.as_slice())),
                h.as_ref().map(|(s, b)| (*s, b.as_slice())),
            );
            let (status, b) = match (pick, l, h) {
                (RevokeAnswer::Lite, Some(l), _) => l,
                (RevokeAnswer::Hetzner, _, Some(h)) => h,
                _ => return Ok(Routed::RetryRevoke),
            };
            // Both backends have seen it: from here an error must not send it
            // to Hetzner again.
            Ok(match answer(status, b) {
                Ok(r) => Routed::Done(r),
                Err(e) => {
                    console_error!("revoke answer could not be built: {e}");
                    Routed::RetryRevoke
                }
            })
        }
    }
}

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let method = req.method();
    let path = req.path();
    let upstream = match hetzner_url(&req, &env) {
        Ok(u) => u,
        Err(e) => {
            match on_router_error(&path) {
                OnRouterError::RetryErase => {
                    console_error!("router error for {path}; 503: {e}");
                    return json(503, ERASE_INCOMPLETE_BODY, Some("5"));
                }
                OnRouterError::RetryLite => {
                    console_error!("router error for {path}; 503: {e}");
                    return json(503, LITE_UNAVAILABLE_BODY, Some("5"));
                }
                OnRouterError::Hetzner => {}
            }
            console_error!("router error for {path}; passing through: {e}");
            return Fetch::Request(req).send().await;
        }
    };
    let n = need(method.as_ref(), &path);
    if is_flow_relay(&path) && req.url()?.query().is_some() {
        // Lite sees the path alone; a relay read never carries a query.
        return json(400, r#"{"code":"BAD_REQUEST"}"#, None);
    }
    if n == Need::Nothing {
        // Untouched pass-through (body streamed, not buffered).
        return match env.var("UPSTREAM_ORIGIN") {
            Ok(_) => {
                let headers = req.headers().clone();
                let body = if method == Method::Get || method == Method::Head {
                    None
                } else {
                    Some(req.bytes().await?)
                };
                to_hetzner(&upstream, method, &headers, body.as_deref()).await
            }
            Err(_) => Fetch::Request(req).send().await,
        };
    }
    if n == Need::Disconnect {
        let headers = req.headers().clone();
        let mut r = to_hetzner(&upstream, method, &headers, None).await?;
        if !(200..300).contains(&r.status_code()) {
            return Ok(r);
        }
        let body = r.bytes().await?;
        let now = Date::now().as_millis();
        return match settle_disconnect(&body, now, |k, ttl| put_erasure(&env, k, ttl)).await {
            Some(b) => answer(200, b.into_bytes()),
            None => {
                console_error!("github disconnect not recorded; 503");
                json(503, DISCONNECT_INCOMPLETE_BODY, Some("5"))
            }
        };
    }
    let too_big = req
        .headers()
        .get("content-length")
        .ok()
        .flatten()
        .and_then(|l| l.parse::<usize>().ok())
        .is_some_and(|l| l > MAX_ROUTED_BODY);
    if too_big {
        // Refused unread, as either backend would.
        return too_large();
    }
    let headers = req.headers().clone();
    let body = match req.bytes().await {
        Ok(b) => b,
        Err(e) if on_router_error(&path) == OnRouterError::RetryErase => {
            console_error!("erase body unreadable; 503: {e}");
            return json(503, ERASE_INCOMPLETE_BODY, Some("5"));
        }
        Err(e) if on_router_error(&path) == OnRouterError::RetryLite => {
            console_error!("body unreadable for {path}; 503: {e}");
            return json(503, LITE_UNAVAILABLE_BODY, Some("5"));
        }
        Err(e) => return Err(e),
    };
    if body.len() > MAX_ROUTED_BODY {
        // No (or a wrong) content-length.
        return too_large();
    }
    match route(&env, n, &path, method.clone(), &headers, &body, &upstream).await {
        Ok(Routed::Done(r)) => Ok(r),
        Ok(Routed::Hetzner) => to_hetzner(&upstream, method, &headers, Some(&body)).await,
        Ok(Routed::RetryRevoke) => json(503, REVOKE_INCOMPLETE_BODY, Some("5")),
        Ok(Routed::RetryErase) => json(503, ERASE_INCOMPLETE_BODY, Some("5")),
        Err(e) => match on_router_error(&path) {
            OnRouterError::RetryErase => {
                console_error!("router error for {path}; 503: {e}");
                json(503, ERASE_INCOMPLETE_BODY, Some("5"))
            }
            OnRouterError::RetryLite => {
                console_error!("router error for {path}; 503: {e}");
                json(503, LITE_UNAVAILABLE_BODY, Some("5"))
            }
            OnRouterError::Hetzner => {
                console_error!("router error for {path}; sending to Hetzner: {e}");
                to_hetzner(&upstream, method, &headers, Some(&body)).await
            }
        },
    }
}
