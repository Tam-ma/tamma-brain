//! No webhook payload byte reaches any log. Its own test binary: it installs
//! a global trace subscriber that captures every level.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use common::github::*;
use serde_json::json;

// ---------------------------------------------------------------------------
// No body bytes in logs
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Every log line of every level, from every layer (trace spans, the
/// handlers, errors), while webhooks carrying a canary go through each
/// path: accepted, replayed, bad signature, unreadable, unhandled event.
/// None of it may contain a byte of a payload.
#[test]
fn no_webhook_body_reaches_any_log() {
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_current_span(true)
        .with_span_list(true)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("only test in this binary");
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (h, _) = harness().await;
            let a = h.client("t1", "s1").await;
            connect(&a, "good", INSTALLATION).await;
            bind(&a, INSTALLATION, REPO).await;
            let body = issue_event(INSTALLATION, REPO, 1).to_string();
            let sig = sign(body.as_bytes(), WEBHOOK_SECRET);
            let id = delivery();
            let mut responses = Vec::new();
            responses.push(hook_raw(&h, "issues", &id, body.as_bytes(), Some(sig.clone())).await);
            responses.push(hook_raw(&h, "issues", &id, body.as_bytes(), Some(sig)).await);
            responses.push(
                hook_raw(
                    &h,
                    "issues",
                    &delivery(),
                    body.as_bytes(),
                    Some("sha256=00".into()),
                )
                .await,
            );
            let junk = format!("{{\"installation\": {{\"id\": \"{CANARY}\"}}, \"x\": [}}");
            responses.push(
                hook_raw(
                    &h,
                    "issues",
                    &delivery(),
                    junk.as_bytes(),
                    Some(sign(junk.as_bytes(), WEBHOOK_SECRET)),
                )
                .await,
            );
            let typed = format!(
                "{{\"installation\": {{\"id\": 1}}, \"issue\": {{\"number\": \"{CANARY}\"}}}}"
            );
            responses.push(
                hook_raw(
                    &h,
                    "issues",
                    &delivery(),
                    typed.as_bytes(),
                    Some(sign(typed.as_bytes(), WEBHOOK_SECRET)),
                )
                .await,
            );
            let push =
                json!({"installation": {"id": 1}, "head_commit": {"message": CANARY}}).to_string();
            responses.push(
                hook_raw(
                    &h,
                    "push",
                    &delivery(),
                    push.as_bytes(),
                    Some(sign(push.as_bytes(), WEBHOOK_SECRET)),
                )
                .await,
            );
            responses.push(
                hook_raw(
                    &h,
                    CANARY,
                    &delivery(),
                    body.as_bytes(),
                    Some(sign(body.as_bytes(), WEBHOOK_SECRET)),
                )
                .await,
            );
            // An oversized body is refused before it is read.
            let big = vec![b'a'; tamma_brain_server::github::routes::MAX_WEBHOOK_BYTES + 1];
            let mut big_body = format!("{{\"title\":\"{CANARY}\",\"pad\":\"").into_bytes();
            big_body.extend_from_slice(&big);
            responses.push(
                hook_raw(
                    &h,
                    "issues",
                    &delivery(),
                    &big_body,
                    // Well-formed (but wrong): the size limit is what refuses it.
                    Some(format!("sha256={}", "0".repeat(64))),
                )
                .await,
            );
            for (i, r) in responses.iter().enumerate() {
                assert!(
                    !text(r).contains(CANARY),
                    "response {i} echoed the payload: {}",
                    text(r)
                );
            }
            let statuses: Vec<u16> = responses.iter().map(|r| r.status.as_u16()).collect();
            assert_eq!(statuses, vec![202, 409, 401, 400, 400, 202, 202, 413]);
            let r = poll(&a, "").await;
            assert!(!text(&r).contains(CANARY));
            assert_eq!(r.body["events"].as_array().map(Vec::len), Some(1));
        });
    }
    let logs = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf8");
    assert!(
        logs.contains("github webhook queued"),
        "the sink captured the handler's logs"
    );
    assert!(
        logs.contains("/v2/github/webhook"),
        "the sink captured the trace spans"
    );
    // Failure messages name what leaked and where, never the log text
    // (which could then hold a secret).
    let leaked_lines = logs.lines().filter(|l| l.contains(CANARY)).count();
    assert_eq!(
        leaked_lines, 0,
        "payload text reached {leaked_lines} log line(s)"
    );
    // Secrets and tokens never reach a log either.
    for (label, secret) in [
        ("webhook secret", WEBHOOK_SECRET),
        ("user token", USER_TOKEN),
        ("client secret", CLIENT_SECRET),
        ("installation token", "ghs_test"),
    ] {
        assert!(!logs.contains(secret), "the {label} reached a log");
    }
}
