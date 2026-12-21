//! Concurrency gate: 200 `start` + `next-step` flows at once must not wait for
//! each other. The stand-in cell takes a fixed time per call, long enough that a
//! lock held across it, for everyone or for one seat, shows on any machine.

mod common;

use std::time::{Duration, Instant};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use common::*;
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};
use tamma_brain_core::auth::client;
use tamma_brain_protocol::DPOP_HEADER;
use tower::ServiceExt;

const FLOWS: usize = 200;
const SEATS: usize = 20;
const CELL_TIME: Duration = Duration::from_millis(200);
/// One flow is two cell calls (0.4 s). One after another, the 10 flows of one
/// seat would take 4 s and all of them 80 s.
const BUDGET: Duration = Duration::from_secs(2);

struct Seat {
    bearer: String,
    device: SigningKey,
    device_id: String,
}

fn request(seat: &Seat, path: &str, body: &Value, now_ms: u64) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {}", seat.bearer))
        .header(
            DPOP_HEADER,
            client::dpop_proof(
                &seat.device,
                &seat.device_id,
                "POST",
                path,
                &seat.bearer,
                now_ms,
            ),
        )
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request")
}

async fn timed(router: &Router, req: Request<Body>) -> (Duration, StatusCode, Value) {
    let t = Instant::now();
    let resp = router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let elapsed = t.elapsed();
    (
        elapsed,
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// One start + next-step flow; returns both latencies.
async fn flow(router: Router, seat: std::sync::Arc<Seat>, now_ms: u64) -> [Duration; 2] {
    let start_body = json!({"workflow_id": "sample-main", "issue": issue(),
        "capabilities": ["optional_max_turns"]});
    let (t1, s1, b1) = timed(
        &router,
        request(&seat, "/v1/workflows/start", &start_body, now_ms),
    )
    .await;
    assert_eq!(s1, StatusCode::OK, "start failed: {b1}");
    let next_body = json!({
        "run_token": b1["run_token"],
        "step_seq": b1["directive"]["step_seq"],
        "stage_id": b1["directive"]["stage_id"],
        "receipt": receipt(&["summary"]),
    });
    let (t2, s2, b2) = timed(
        &router,
        request(&seat, "/v1/workflows/next-step", &next_body, now_ms),
    )
    .await;
    assert_eq!(s2, StatusCode::OK, "next-step failed: {b2}");
    assert_eq!(b2["decision"]["kind"], "execute");
    [t1, t2]
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_flows_do_not_wait_for_each_other() {
    let h = Harness::new();
    let mut seats = Vec::with_capacity(SEATS);
    for i in 0..SEATS {
        let c = h.client("tenant-load", &format!("seat-{i}")).await;
        seats.push(std::sync::Arc::new(Seat {
            bearer: c.bearer.clone(),
            device: c.device.clone(),
            device_id: c.device_id.clone(),
        }));
    }
    let now = h.now();

    // Warm-up (bearer cache, allocator, lazy statics).
    for seat in &seats {
        flow(h.router.clone(), seat.clone(), now).await;
    }

    let pools = h.pools.as_ref().expect("stand-in cells");
    pools.desktop.slow_down(CELL_TIME);
    pools.saas.slow_down(CELL_TIME);
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(FLOWS));
    let mut tasks = Vec::with_capacity(FLOWS);
    for i in 0..FLOWS {
        let router = h.router.clone();
        let seat = seats[i % SEATS].clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            flow(router, seat, now).await
        }));
    }
    let started = Instant::now();
    let mut samples = Vec::with_capacity(FLOWS * 2);
    for t in tasks {
        samples.extend(t.await.expect("task"));
    }
    let all = started.elapsed();
    samples.sort();
    let p50 = percentile(&samples, 0.50);
    let p99 = percentile(&samples, 0.99);
    let max = samples[samples.len() - 1];
    println!(
        "latency over {} requests ({FLOWS} concurrent flows) in {all:?}: p50={:?} p99={:?} max={:?}",
        samples.len(),
        p50,
        p99,
        max
    );
    assert!(all >= 2 * CELL_TIME, "the cell was not slowed down");
    assert!(all < BUDGET, "{all:?} exceeds {BUDGET:?}");
}
