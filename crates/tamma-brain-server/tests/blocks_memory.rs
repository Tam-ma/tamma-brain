//! How much memory the biggest messages of `blocks.v1` take when many people
//! send them at once, beside the biggest lists of flows. Its own test binary:
//! it looks at the memory of the whole process, and counts what is allocated.
//! So the cell here only hands out bytes that are ready, and the app drops an
//! answer while it reads it. The cell has a thread of its own: the gateway's
//! are only the gateway's and the app's.

mod common;

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{header, request::Builder, Method, StatusCode},
    response::IntoResponse,
};
use common::{
    blocks::{big_flow, escaped},
    *,
};
use futures_util::{future::join_all, stream};
use http_body_util::BodyExt;
use peak_alloc::PeakAlloc;
use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::PATH_WORKFLOW_CATALOG, limits::MAX_BODY_BYTES, CLIENT_CAPABILITIES_HEADER,
    DPOP_HEADER, MAX_CATALOG_RESPONSE_BYTES, WORKFLOW_CATALOG_PATH,
};
use tamma_brain_server::{
    backend::build_cell_http_client, blocks::MAX_LISTED_VERSIONS, state::RUN_PLACES,
};
use tokio::sync::watch;
use tower::ServiceExt;

#[global_allocator]
static COUNTED: PeakAlloc = PeakAlloc;

/// The gateway has as many as its machine has processors: three on the one in
/// `deploy/hetzner/tofu` (cpx21).
const WORKERS: usize = 3;
/// So many people send so many each at once, with the subscription and without:
/// three times as many as there are places. Who gets none sends the same again.
const SEATS: usize = 12;
const EACH: usize = 8;
const UNPAID_SEATS: usize = 8;
const EACH_UNPAID: usize = 4;
/// So many lists of flows at once beside them.
const LISTS: usize = 16;
/// What all of them together may take; one gateway has 512 MiB. If it is ever
/// more, there are too many places ([`RUN_PLACES`]). One that waits for a
/// place has nothing of its body yet. Each one at work holds its request
/// (256 KiB, and under 1 MiB as values) and what the cell said to `where` and
/// to `start` (786,432 bytes each). An answer is values only while nothing
/// waits: at most two in each of the gateway's threads, up to 8 MiB each. The
/// rest is what the process keeps of memory it had before.
const BUDGET_MIB: u64 = 320;
/// The runs the cell knows. To a start it says of one: the same as to
/// `where`, as one long text or in small pieces; the same with its names in
/// another order; that three more blocks have reported since.
const RUNS: [&str; 4] = [
    "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c11",
    "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c12",
    "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c13",
    "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c14",
];
const UNKNOWN: &str = "00000000-0000-4000-8000-000000000002";

/// MiB of this process that are in memory now.
fn in_memory() -> u64 {
    let pid = std::process::id().to_string();
    let ps = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output();
    let said = String::from_utf8(ps.expect("ps").stdout).expect("a number");
    said.trim().parse::<u64>().expect("a number") / 1024
}

/// What `work` gives, and how many MiB more than `before` the process had at
/// most meanwhile, as it is seen from outside and as it is counted.
async fn at_most<T>(before: [u64; 2], work: impl std::future::Future<Output = T>) -> (T, [u64; 2]) {
    let over = Arc::new(AtomicBool::new(false));
    let most = Arc::new(AtomicU64::new(0));
    let (o, m) = (over.clone(), most.clone());
    COUNTED.reset_peak_usage();
    let look = std::thread::spawn(move || {
        while !o.load(Ordering::Relaxed) {
            m.fetch_max(in_memory(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let done = work.await;
    let counted = (COUNTED.peak_usage() >> 20) as u64;
    over.store(true, Ordering::Relaxed);
    look.join().expect("look");
    let seen = most.load(Ordering::Relaxed);
    let more = [seen, counted].into_iter().zip(before);
    let more: Vec<_> = more.map(|(m, b)| m.saturating_sub(b)).collect();
    (done, [more[0], more[1]])
}

struct SmallCell {
    /// What it says to `where` and to `start`.
    runs: HashMap<&'static str, [Bytes; 2]>,
    /// The list of flows for an app that asks for the form.
    list: watch::Receiver<Bytes>,
    /// Nothing is said of a run before this is `true`.
    open: watch::Receiver<bool>,
}

async fn say(State(cell): State<Arc<SmallCell>>, req: Request) -> impl IntoResponse {
    let path = req.uri().path().to_string();
    let body = to_bytes(req.into_body(), 1 << 20).await.expect("body");
    let names = |id: &str| body.windows(id.len()).any(|w| w == id.as_bytes());
    if path == PATH_WORKFLOW_CATALOG {
        let today = Bytes::from(r#"{"pack_version":"tamma-elsa@1.0.0","workflows":[]}"#);
        let new = names("\"blocks_v1\":true").then(|| cell.list.borrow().clone());
        return (StatusCode::OK, new.unwrap_or(today));
    }
    let run = cell.runs.iter().find(|(id, _)| names(id));
    let first = path.ends_with("/where");
    let answer = run.map(|(_, said)| said[usize::from(!first)].clone());
    let unpaid = names("\"paid\":false");
    drop(body);
    let mut open = cell.open.clone();
    open.wait_for(|open| *open).await.expect("open");
    // All of them wait at the same time.
    tokio::time::sleep(Duration::from_millis(400)).await;
    match answer {
        _ if unpaid => (
            StatusCode::FORBIDDEN,
            r#"{"error":"ENTITLEMENT.TAMMA_AI_REQUIRED"}"#.into(),
        ),
        Some(answer) => (StatusCode::OK, answer),
        None if first => (StatusCode::NOT_FOUND, r#"{"error":"unknown_run"}"#.into()),
        None => (
            StatusCode::BAD_REQUEST,
            r#"{"error":"unknown_field"}"#.into(),
        ),
    }
}

/// Where the cell is.
fn small_cell(cell: SmallCell) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    listener.set_nonblocking(true).expect("listener");
    let at = listener.local_addr().expect("address");
    let app = axum::Router::new().fallback(say).with_state(Arc::new(cell));
    std::thread::spawn(move || {
        let mut rt = tokio::runtime::Builder::new_current_thread();
        rt.enable_all()
            .build()
            .expect("runtime")
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
                axum::serve(listener, app).await
            })
    });
    format!("http://{at}")
}

/// How an app reads an answer.
#[derive(Clone, Copy, PartialEq)]
enum Reads {
    AtOnce,
    /// Compressed, and slowly: the first part, and the rest a second later.
    Slowly,
}

fn request(c: &Client<'_>, method: &Method, path: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", c.bearer))
        .header(DPOP_HEADER, c.proof(method.as_str(), path))
}

/// The status and the bytes of an answer.
async fn answer(h: &Harness, req: Request, reads: Reads) -> (StatusCode, usize) {
    let answer = h.router.clone().oneshot(req).await.expect("an answer");
    let packed = answer.headers().contains_key(header::CONTENT_ENCODING);
    let (status, mut body, mut size) = (answer.status(), answer.into_body(), 0);
    if status.is_success() {
        assert_eq!(packed, reads == Reads::Slowly);
    }
    while let Some(part) = body.frame().await {
        if size == 0 && reads == Reads::Slowly {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        size += part.expect("part").data_ref().map_or(0, Bytes::len);
    }
    (status, size)
}

/// Sends a message until it is answered, as an app does after a 503 or a 408
/// (a test build is slow): the status, the bytes of the answer
/// and how often it was sent.
async fn sent(
    c: &Client<'_>,
    message: &str,
    body: Bytes,
    reads: Reads,
) -> (StatusCode, usize, usize) {
    let mut times = 1;
    loop {
        // Each has bytes of its own, as from a network, once somebody reads them.
        let body = body.clone();
        let own = stream::once(async move { Ok::<_, Infallible>(Bytes::copy_from_slice(&body)) });
        let mut req =
            request(c, &Method::POST, message).header(header::CONTENT_TYPE, "application/json");
        if reads == Reads::Slowly {
            req = req.header(header::ACCEPT_ENCODING, "gzip, br, zstd");
        }
        let req = req.body(Body::from_stream(own)).expect("request");
        let (status, size) = answer(c.h, req, reads).await;
        let again = [StatusCode::SERVICE_UNAVAILABLE, StatusCode::REQUEST_TIMEOUT];
        if !again.contains(&status) || times == 60 {
            return (status, size, times);
        }
        times += 1;
    }
}

/// The list of flows, for an app that knows the form.
async fn list(c: &Client<'_>) -> (StatusCode, usize) {
    let req = request(c, &Method::GET, WORKFLOW_CATALOG_PATH)
        .header("x-tamma-protocol-version", "v2")
        .header(CLIENT_CAPABILITIES_HEADER, "optional_max_turns, blocks_v1")
        .body(Body::empty());
    answer(c.h, req.expect("request"), Reads::AtOnce).await
}

/// A list of so many withdrawn versions; with the longest names a flow and a
/// version can have, or the shortest.
fn withdrawn(n: usize, long: bool) -> Bytes {
    let one = |k: usize| match long {
        true => format!(
            r#"{{"flow":"{:x<100}","version":"{:09}.999999999.999999999"}}"#,
            format!("f{k}-"),
            100_000_000 + k
        ),
        false => format!(r#"{{"flow":"a","version":"1.0.{k}"}}"#),
    };
    let all: Vec<_> = (0..n).map(one).collect();
    let all = all.join(",");
    format!(
        r#"{{"pack_version":"tamma-elsa@1.0.0","workflows":[],"blocks_v1_workflows":[],"withdrawn_versions":[{all}]}}"#
    )
    .into()
}

/// The same answer with its names in the opposite order.
fn other_order(answer: &str) -> String {
    let all: serde_json::Map<String, Value> = serde_json::from_str(answer).expect("an object");
    let all: Vec<_> = all
        .iter()
        .rev()
        .map(|(k, v)| format!("{}:{v}", json!(k)))
        .collect();
    format!("{{{}}}", all.join(","))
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
        let start = json!({"run_id": RUNS[0], "computer": "7d1e4c90-52ab-4f6e-8a37-0c9b1f2d3e44",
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_biggest_messages_leave_room_for_the_others() {
    assert_eq!(
        tokio::runtime::Handle::current().metrics().num_workers(),
        WORKERS
    );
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
    junk["run_id"] = json!(UNKNOWN);
    junk["inputs"] = json!("HERE");
    let junk = junk
        .to_string()
        .replace("\"HERE\"", &format!("{{{}}}", many.join(",")));
    let junk = format!("{junk}{}", " ".repeat(MAX_BODY_BYTES - junk.len()));

    let empty = COUNTED.current_usage();
    let values: Value = serde_json::from_str(&pieces).expect("an answer");
    println!(
        "one answer as values: {} KiB",
        (COUNTED.current_usage() - empty) >> 10
    );
    drop(values);
    let of = |k: usize| pieces.replace(RUNS[0], RUNS[k]);
    let twice = |s: String| [Bytes::from(s.clone()), Bytes::from(s)];
    let later = of(3).replace(r#""number":1,"#, r#""number":4,"#);
    assert_ne!(later, of(3));
    let runs = HashMap::from([
        (RUNS[0], twice(text)),
        (RUNS[1], twice(of(1))),
        (RUNS[2], [of(2).into(), other_order(&of(2)).into()]),
        (RUNS[3], [of(3).into(), later.into()]),
    ]);
    let (list_is, list_of) = watch::channel(withdrawn(MAX_LISTED_VERSIONS, true));
    let (open, opened) = watch::channel(false);

    // All of this is slow in a test build, so the gateway waits longer for a
    // cell than it does elsewhere.
    let pools = cell::Pools::start();
    let mut settings = pools.settings();
    let (connect, wait) = (Duration::from_secs(5), Duration::from_secs(60));
    settings.http = build_cell_http_client(connect, wait, true).expect("http");
    let cells = Options::default().cells;
    let mut own = pools.desktop.registration();
    own.base_url = small_cell(SmallCell {
        runs,
        list: list_of,
        open: opened,
    });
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
    let mut unpaid = Vec::new();
    for k in 0..UNPAID_SEATS {
        unpaid.push(lapsed(&h.client("tenant-3", &format!("seat-{k}")).await));
    }
    let unpaid: &'static [Client<'static>] = Box::leak(unpaid.into());
    let old = h.client("tenant-2", "seat-old").await;

    let before = [in_memory(), (COUNTED.current_usage() >> 20) as u64];
    let mut top = 0;
    let of_run = |k: usize| {
        let mut m = start.clone();
        m["run_id"] = json!(RUNS[k]);
        escaped(&m)
    };
    let good = StatusCode::OK;
    for (k, (name, body, status, reads)) in [
        ("inputs", junk, StatusCode::BAD_REQUEST, Reads::AtOnce),
        ("a long text", of_run(0), good, Reads::AtOnce),
        ("small pieces", of_run(1), good, Reads::AtOnce),
        ("read slowly", of_run(1), good, Reads::Slowly),
        ("another order", of_run(2), good, Reads::AtOnce),
        ("gone on", of_run(3), good, Reads::AtOnce),
    ]
    .into_iter()
    .enumerate()
    {
        // So that all of them are let in again.
        h.advance(10_000);
        // Slow to read here too. Once as many as there are places.
        let lists_at_once = if name == "a long text" {
            RUN_PLACES
        } else {
            LISTS
        };
        open.send_replace(false);
        let body = Bytes::from(body);
        // Without the subscription a start of a run that is there gets no
        // answer to send on, and `where` gets one as big as any.
        let (other, other_body, other_status) = match k % 2 {
            0 => ("/v1/runs/start", body.clone(), StatusCode::FORBIDDEN),
            _ => {
                let mut look = json!({ "run_id": RUNS[1] }).to_string();
                look += &" ".repeat(MAX_BODY_BYTES - look.len());
                ("/v1/runs/where", look.into(), good)
            }
        };
        let paid = (0..SEATS * EACH).map(|k| {
            let body = body.clone();
            tokio::spawn(async move {
                let c = &people[k % SEATS];
                (status, sent(c, "/v1/runs/start", body, reads).await)
            })
        });
        let others = (0..UNPAID_SEATS * EACH_UNPAID).map(|k| {
            let body = other_body.clone();
            tokio::spawn(async move {
                let c = &unpaid[k % UNPAID_SEATS];
                (other_status, sent(c, other, body, reads).await)
            })
        });
        let big = join_all(paid.chain(others).collect::<Vec<_>>());
        // Every place is taken when the others ask, and still when they have
        // their answer: the cell says nothing before.
        let others = async {
            let begun = std::time::Instant::now();
            while h.state.run_places.taken() < RUN_PLACES {
                assert!(begun.elapsed().as_secs() < 20, "{name}: every place");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let lists =
                || join_all((0..lists_at_once).map(|k| tokio::spawn(list(&people[k % SEATS]))));
            let (today, new) = tokio::join!(old.catalog(), lists());
            assert_eq!(h.state.run_places.taken(), RUN_PLACES, "{name}");
            open.send_replace(true);
            // And while the messages are answered.
            (
                today,
                new.into_iter().chain(lists().await).collect::<Vec<_>>(),
            )
        };
        let ((big, (today, new)), more) =
            at_most(before, async { tokio::join!(big, others) }).await;
        assert_eq!(today.status, StatusCode::OK, "{name}: {}", today.body);
        for r in new {
            let (status, size) = r.expect("a list");
            assert_eq!(status, StatusCode::OK, "{name}");
            assert!(size > MAX_LISTED_VERSIONS * 150, "{name}: {size}");
        }
        let (mut said, mut again) = (0, 0);
        for r in big {
            let (want, (got, size, times)) = r.expect("an answer");
            assert_eq!(got, want, "{name}");
            said += size;
            again += times - 1;
        }
        println!(
            "{name}: {more:?} MiB more than {before:?}; {said} bytes of answers, {again} sent again"
        );
        top = top.max(more[0]).max(more[1]);
    }

    // As many versions as fit in 4 MiB: refused, and none of them kept.
    let dense = withdrawn(119_000, false);
    assert!(dense.len() < MAX_CATALOG_RESPONSE_BYTES);
    list_is.send_replace(dense);
    let before = COUNTED.current_usage();
    COUNTED.reset_peak_usage();
    let (status, _) = list(&people[0]).await;
    let more = COUNTED.peak_usage().saturating_sub(before) >> 20;
    println!("too many versions: {more} MiB more");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // Its bytes, in a buffer that has just grown.
    assert!(more <= 16, "{more} MiB more");

    assert!(top < BUDGET_MIB, "{top} MiB more");
}
