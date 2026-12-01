//! Worker entry: read just enough to route, then forward the request as is.

use worker::{
    event, js_sys, Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, Result,
};

use crate::{
    need, pick_revoke, route_by_tier, route_by_token, Need, RevokeAnswer, Target, DPOP_HEADER,
    MAX_ROUTED_BODY, REVOKE_INCOMPLETE_BODY,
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
    env.service(LITE)?
        .fetch_request(rebuild(url, method, headers, Some(body))?)
        .await
}

/// Status and body of a backend answer, or `None` if it could not be reached.
async fn settle(r: Result<Response>) -> Option<(u16, Vec<u8>)> {
    match r {
        Ok(mut r) => match r.bytes().await {
            Ok(b) => Some((r.status_code(), b)),
            Err(e) => {
                worker::console_error!("revoke answer unreadable: {e}");
                None
            }
        },
        Err(e) => {
            worker::console_error!("revoke backend unreachable: {e}");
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

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let method = req.method();
    let path = req.path();
    let upstream = hetzner_url(&req, &env)?;
    let n = need(method.as_ref(), &path);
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
    let too_big = req
        .headers()
        .get("content-length")?
        .and_then(|l| l.parse::<usize>().ok())
        .is_some_and(|l| l > MAX_ROUTED_BODY);
    if too_big {
        // Not buffered: pass the original request on and let the gateway
        // answer 413 for it.
        return match env.var("UPSTREAM_ORIGIN") {
            Ok(_) => {
                let headers = req.headers().clone();
                let body = req.bytes().await?;
                to_hetzner(&upstream, method, &headers, Some(&body)).await
            }
            Err(_) => Fetch::Request(req).send().await,
        };
    }
    let headers = req.headers().clone();
    let body = req.bytes().await?;
    if body.len() > MAX_ROUTED_BODY {
        // No (or a wrong) content-length: the gateway answers 413.
        return to_hetzner(&upstream, method, &headers, Some(&body)).await;
    }
    let lite_url = format!("https://lite.internal{path}");
    let target = match n {
        Need::RunToken => route_by_token(&body),
        Need::SeatTier => route_by_tier(headers.get("authorization")?.as_deref()),
        Need::Both => Target::Both,
        Need::Nothing => Target::Hetzner,
    };
    match target {
        Target::Lite => to_lite(&env, &lite_url, method, &headers, &body).await,
        Target::Hetzner => to_hetzner(&upstream, method, &headers, Some(&body)).await,
        Target::Both => {
            // Both at once; the same DPoP proof is valid once per backend
            // (separate replay stores). No proof means the admin bearer.
            let admin = headers.get(DPOP_HEADER)?.is_none();
            let lite_method = method.clone();
            let (l, h) = futures_util::join!(
                async {
                    settle(to_lite(&env, &lite_url, lite_method, &headers, &body).await).await
                },
                async { settle(to_hetzner(&upstream, method, &headers, Some(&body)).await).await },
            );
            let pick = pick_revoke(
                admin,
                l.as_ref().map(|(s, b)| (*s, b.as_slice())),
                h.as_ref().map(|(s, b)| (*s, b.as_slice())),
            );
            let (status, b) = match (pick, l, h) {
                (RevokeAnswer::Lite, Some(l), _) => l,
                (RevokeAnswer::Hetzner, _, Some(h)) => h,
                _ => (503, REVOKE_INCOMPLETE_BODY.as_bytes().to_vec()),
            };
            // The body was already decoded; send only what describes it.
            let out = Headers::new();
            out.set("content-type", "application/json")?;
            if status == 503 {
                out.set("retry-after", "5")?;
            }
            Ok(Response::from_bytes(b)?
                .with_status(status)
                .with_headers(out))
        }
    }
}
