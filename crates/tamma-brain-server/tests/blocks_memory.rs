//! How much memory the biggest messages of `blocks.v1` take when many people
//! send them at once. Its own test binary: it looks at the
//! memory of the whole process. So the cell here only hands out bytes that
//! are ready, and the app drops an answer while it reads it.

mod common;

use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{header, Method, StatusCode},
    response::IntoResponse,
};
use common::{
    blocks::{big_flow, escaped},
    *,
};
use futures_util::{future::join_all, stream};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tamma_brain_protocol::{internal::PATH_WORKFLOW_CATALOG, limits::MAX_BODY_BYTES, DPOP_HEADER};
use tamma_brain_server::{backend::build_cell_http_client, state::RUN_PLACES};
use tower::ServiceExt;

/// So many people send so many each at once: four times as many as there are
/// places. Who gets none sends the same again.
const SEATS: usize = 16;
const EACH: usize = 15;
/// What all of them together may take; one gateway has 512 MiB. One that
/// waits for a place has nothing of its body yet. Each of the 60 at work holds
/// its request (256 KiB, and under 1 MiB as values), what the cell said to
/// `where` and to `start` (786,432 bytes each, in a buffer of 1 MiB) and about
/// 1 MiB on its way in and out: 4 MiB, so 240 for all. An answer is read into
/// values only while nothing waits, so once in each of the 4 threads: with
/// small pieces up to 20 MiB, so 80.
const BUDGET_MIB: u64 = 320;
const RUN: &str = "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c11";
const OTHER: &str = "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c12";

/// MiB of this process that are in memory now.
fn in_memory() -> u64 {
    let pid = std::process::id().to_string();
    let ps = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output();
    let said = String::from_utf8(ps.expect("ps").stdout).expect("a number");
    said.trim().parse::<u64>().expect("a number") / 1024
}

/// What `work` gives, and at most how many MiB the process had and how many
/// places were taken meanwhile.
async fn at_most<T>(
    h: &'static Harness,
    work: impl std::future::Future<Output = T>,
) -> (T, u64, usize) {
    let (over, most) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let places = Arc::new(AtomicUsize::new(0));
    let (o, m, p) = (over.clone(), most.clone(), places.clone());
    let look = std::thread::spawn(move || {
        while !o.load(Ordering::Relaxed) {
            m.fetch_max(in_memory(), Ordering::Relaxed);
            p.fetch_max(h.state.run_places.taken(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let done = work.await;
    most.fetch_max(in_memory(), Ordering::Relaxed);
    over.store(true, Ordering::Relaxed);
    look.join().expect("look");
    let places = places.load(Ordering::Relaxed);
    (done, most.load(Ordering::Relaxed), places)
}

/// A cell with the run [`RUN`] and the run [`OTHER`], which says the same of
/// each every time.
async fn small_cell(run: Bytes, other: Bytes) -> String {
    async fn say(State((run, other)): State<(Bytes, Bytes)>, req: Request) -> impl IntoResponse {
        let path = req.uri().path().to_string();
        if path == PATH_WORKFLOW_CATALOG {
            let nothing = r#"{"pack_version":"tamma-elsa@1.0.0","workflows":[]}"#;
            return (StatusCode::OK, Bytes::from(nothing));
        }
        let answer = {
            let body = to_bytes(req.into_body(), 1 << 20).await.expect("body");
            let names = |id: &str| body.windows(id.len()).any(|w| w == id.as_bytes());
            names(RUN)
                .then_some(run)
                .or_else(|| names(OTHER).then_some(other))
        };
        // All of them wait at the same time.
        tokio::time::sleep(Duration::from_millis(400)).await;
        if let Some(answer) = answer {
            (StatusCode::OK, answer)
        } else if path.ends_with("/where") {
            (
                StatusCode::NOT_FOUND,
                Bytes::from(r#"{"error":"unknown_run"}"#),
            )
        } else {
            (
                StatusCode::BAD_REQUEST,
                Bytes::from(r#"{"error":"unknown_field"}"#),
            )
        }
    }
    let app = axum::Router::new().fallback(say).with_state((run, other));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("port");
    let at = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{at}")
}

/// Sends a start until it gets a place, and counts the bytes of its answer
/// and how often it was sent.
async fn sent(c: &Client<'_>, body: Bytes) -> (StatusCode, usize, usize) {
    let mut times = 1;
    loop {
        let (status, size) = once(c, body.clone()).await;
        if status != StatusCode::SERVICE_UNAVAILABLE || times == 30 {
            return (status, size, times);
        }
        times += 1;
    }
}

async fn once(c: &Client<'_>, body: Bytes) -> (StatusCode, usize) {
    let path = "/v1/runs/start";
    // Each has bytes of its own, as from a network, once somebody reads them.
    let body = stream::once(async move { Ok::<_, Infallible>(Bytes::copy_from_slice(&body)) });
    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", c.bearer))
        .header(header::CONTENT_TYPE, "application/json")
        .header(DPOP_HEADER, c.proof("POST", path))
        .body(Body::from_stream(body));
    let answer =
        c.h.router
            .clone()
            .oneshot(req.expect("request"))
            .await
            .expect("an answer");
    let (status, mut body, mut size) = (answer.status(), answer.into_body(), 0);
    while let Some(part) = body.frame().await {
        size += part.expect("part").data_ref().map_or(0, Bytes::len);
    }
    (status, size)
}

/// The biggest start, and what a cell says to it, for a flow with so many
/// fields and inputs.
async fn asked(of: (usize, usize), of_fields: usize) -> (Value, String) {
    let (mut text, mut said) = (String::new(), None);
    // First without a text, to see how much room is left for it.
    while said.is_none() {
        let flow = big_flow(of, (of_fields, 24_950), &text);
        let names = flow["inputs"].as_object().expect("inputs").keys();
        let inputs: serde_json::Map<_, _> = names.map(|k| (k.clone(), json!(false))).collect();
        let start = json!({"run_id": RUN, "computer": "7d1e4c90-52ab-4f6e-8a37-0c9b1f2d3e44",
                           "flow": "big-flow", "inputs": inputs});
        let h = Harness::with(Options {
            blocks_v1: true,
            ..Options::default()
        });
        let cell = &h.pools.as_ref().expect("cells").desktop;
        cell.knows_blocks(3);
        cell.blocks(|s| s.publish_file("big-flow", "1.0.0", flow, 1));
        let c = h.client("tenant-1", "seat-p").await;
        let r = c.post("/v1/runs/start", start.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let answer = r.body.to_string();
        assert_eq!(start.to_string().len(), 32_768);
        if text.is_empty() {
            text = "a".repeat(786_432 - answer.len() - r#""brief":"","#.len());
        } else {
            assert_eq!(answer.len(), 786_432);
            said = Some((start, answer));
        }
    }
    said.expect("a start")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_biggest_messages_leave_room_for_the_others() {
    // As big as one can be published: 32,768 bytes of a message, written
    // plainly, and 786,432 of an answer, as one long text or in small pieces.
    // (Not all of these fields fit in one report. In a published flow they
    // belong to many blocks, or are other small pieces of the block.)
    let (start, text) = asked((600, 600), 24_000).await;
    let (same, pieces) = asked((7_000, 600), 0).await;
    assert_eq!(start, same);
    // Of no flow, for a run that isn't there: as many inputs as fit.
    let many: Vec<_> = (0..25_000).map(|k| format!(r#""a{k:x}":0"#)).collect();
    let mut junk = start.clone();
    junk["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    junk["inputs"] = json!("HERE");
    let junk = junk
        .to_string()
        .replace("\"HERE\"", &format!("{{{}}}", many.join(",")));
    let junk = format!("{junk}{}", " ".repeat(MAX_BODY_BYTES - junk.len()));

    let mut other = start.clone();
    other["run_id"] = json!(OTHER);

    // All of this is slow in a test build, so the gateway waits longer for a
    // cell than it does elsewhere.
    let pools = cell::Pools::start();
    let mut settings = pools.settings();
    let (connect, wait) = (Duration::from_secs(5), Duration::from_secs(60));
    settings.http = build_cell_http_client(connect, wait, true).expect("http");
    let cells = Options::default().cells;
    let mut own = pools.desktop.registration();
    own.base_url = small_cell(text.into(), pieces.replace(RUN, OTHER).into()).await;
    cells.seed_cell(&own).expect("cell");
    // Kept to the end, for the tasks below.
    let h: &'static Harness = Box::leak(Box::new(Harness::with(Options {
        blocks_v1: true,
        cells,
        cell_settings: Some(settings),
        ..Options::default()
    })));
    let mut people = Vec::new();
    for k in 0..SEATS {
        people.push(h.client("tenant-1", &format!("seat-{k}")).await);
    }
    let people: &'static [Client<'static>] = Box::leak(people.into());
    let old = h.client("tenant-2", "seat-old").await;

    let (before, mut top) = (in_memory(), 0);
    for (name, body, status) in [
        ("as many inputs as fit", junk, StatusCode::BAD_REQUEST),
        ("a long text", escaped(&start), StatusCode::OK),
        ("small pieces", escaped(&other), StatusCode::OK),
    ] {
        // So that all of them are let in again.
        h.advance(10_000);
        let body = Bytes::from(body);
        let big = join_all((0..SEATS * EACH).map(|k| {
            let body = body.clone();
            tokio::spawn(async move { sent(&people[k % SEATS], body).await })
        }));
        let small = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            old.catalog().await
        };
        let ((big, small), most, places) = at_most(h, async { tokio::join!(big, small) }).await;
        assert_eq!(places, RUN_PLACES, "{name}: all places are in use");
        assert_eq!(small.status, StatusCode::OK, "{name}: {}", small.body);
        let (mut said, mut again) = (0, 0);
        for r in big {
            let (got, size, times) = r.expect("an answer");
            assert_eq!(got, status, "{name}");
            said += size;
            again += times - 1;
        }
        println!("{name}: {before} MiB before, at most {most} MiB; {said} bytes of answers, {again} sent again");
        top = top.max(most - before);
    }
    assert!(top < BUDGET_MIB, "{top} MiB more");
}
