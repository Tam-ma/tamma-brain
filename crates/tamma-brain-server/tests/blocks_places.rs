//! One gateway works on a limited number of `blocks.v1` messages at once: who
//! gets a place, who waits, and that each place is given back.

mod common;

use std::time::{Duration, Instant};

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{header, Method, StatusCode},
    response::Response,
};
use common::*;
use futures_util::{future::join_all, stream};
use serde_json::{json, Value};
use tamma_brain_protocol::{CLIENT_CAPABILITIES_HEADER, DPOP_HEADER};
use tamma_brain_server::{
    backend::MAX_CELL_ANSWER_BYTES,
    outgoing::ANSWER_TIME,
    state::{
        RUN_PLACES, RUN_PLACES_PAID, RUN_PLACES_PER_SEAT, RUN_PLACES_PER_UNPAID_SEAT,
        RUN_PLACES_UNPAID, RUN_PLACE_WAIT,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
    task::JoinHandle,
};
use tower::ServiceExt;

const RUN: &str = "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c11";
const MESSAGES: [&str; 5] = ["start", "report", "where", "end", "copy"];

fn harness() -> Harness {
    let h = Harness::with(Options {
        blocks_v1: true,
        ..Options::default()
    });
    h.pools.as_ref().expect("cells").desktop.knows_blocks(3);
    h
}

fn run() -> Value {
    json!({ "run_id": RUN })
}

fn request(c: &Client<'_>, message: &str, body: Body) -> Request {
    let path = format!("/v1/runs/{message}");
    Request::builder()
        .method(Method::POST)
        .uri(&path)
        .header(header::AUTHORIZATION, format!("Bearer {}", c.bearer))
        .header(header::CONTENT_TYPE, "application/json")
        .header(DPOP_HEADER, c.proof("POST", &path))
        .body(body)
        .expect("request")
}

async fn look(c: &Client<'_>) -> Resp {
    c.post("/v1/runs/where", run()).await
}

/// A message at work: the gateway waits for its body.
struct Held {
    body: oneshot::Sender<Bytes>,
    answer: JoinHandle<Response>,
}

impl Held {
    async fn finish(self) {
        self.body
            .send(Bytes::from(run().to_string()))
            .expect("sent");
        let answer = self.answer.await.expect("an answer");
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "nobody's run");
    }

    /// The app goes away.
    async fn leave(self) {
        self.answer.abort();
        assert!(self.answer.await.expect_err("aborted").is_cancelled());
    }
}

fn hold(c: &Client<'_>) -> Held {
    let (body, comes) = oneshot::channel::<Bytes>();
    let comes = stream::once(async { comes.await.map_err(std::io::Error::other) });
    let req = request(c, "where", Body::from_stream(comes));
    let router = c.h.router.clone();
    let answer = tokio::spawn(async move { router.oneshot(req).await.expect("an answer") });
    Held { body, answer }
}

/// Waits until so many places are taken, and looks that it stays so.
async fn taken(h: &Harness, n: usize) {
    let begun = Instant::now();
    while h.state.run_places.taken() != n {
        let now = h.state.run_places.taken();
        assert!(begun.elapsed() < Duration::from_secs(5), "{now}, not {n}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.state.run_places.taken(), n);
}

/// So many messages more at work, of as few seats as can have them.
async fn fill(h: &Harness, n: usize) -> Vec<Held> {
    fill_with(h, n, true).await
}

async fn fill_with(h: &Harness, n: usize, paid: bool) -> Vec<Held> {
    let (mut all, before) = (Vec::new(), h.state.run_places.taken());
    while all.len() < n {
        let name = format!("seat-{paid}-{}", all.len());
        let c = h.client("tenant-3", &name).await;
        let (c, most) = match paid {
            true => (c, RUN_PLACES_PER_SEAT),
            false => (lapsed(&c), RUN_PLACES_PER_UNPAID_SEAT),
        };
        for _ in 0..most.min(n - all.len()) {
            all.push(hold(&c));
        }
    }
    taken(h, before + n).await;
    all
}

fn no_place(name: &str, r: &Resp) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{name}: {}",
        r.body
    );
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{name}");
    assert_eq!(r.body["retry_after_ms"], 5_000, "{name}");
    assert_eq!(r.headers["retry-after"], "5", "{name}");
}

#[tokio::test]
async fn one_more_than_there_are_places_waits_for_one() {
    assert_eq!((RUN_PLACES_PAID, RUN_PLACES_PER_SEAT), (30, 8));
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let cell = &h.pools.as_ref().expect("cells").desktop;
    let list = json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [],
                      "withdrawn_versions": [], "blocks_v1_workflows": []});
    cell.catalog_reply(Some((200, list)));
    let mut all = fill(&h, RUN_PLACES_PAID).await;

    // One ends, and who waits goes on.
    let one = all.pop().expect("a message");
    let (r, ()) = tokio::join!(look(&c), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(cell.hit_count(), 0, "it waits");
        one.finish().await;
    });
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);

    // None ends: each message is told to come again. Every other call is
    // answered meanwhile, also the one about open runs.
    all.push(hold(&c));
    taken(&h, RUN_PLACES_PAID).await;
    let asked = cell.hit_count();
    let begun = Instant::now();
    let sent = join_all(MESSAGES.map(|m| {
        let (c, path) = (&c, format!("/v1/runs/{m}"));
        async move { (m, c.post(&path, run()).await) }
    }));
    let others = async {
        let new = [(CLIENT_CAPABILITIES_HEADER, "blocks_v1")];
        let open = json!({"blocks_v1": true, "computer": RUN});
        let r = c
            .post_with_headers("/v1/workflows/active", open, &new)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(c.catalog_with(&new).await.status, StatusCode::OK);
        assert_eq!(c.catalog().await.status, StatusCode::OK);
        begun.elapsed()
    };
    let (sent, others) = tokio::join!(sent, others);
    let took = begun.elapsed();
    assert!(others < RUN_PLACE_WAIT, "{others:?}");
    assert!(took >= RUN_PLACE_WAIT, "{took:?}");
    assert!(took < RUN_PLACE_WAIT * 2, "{took:?}");
    for (message, r) in &sent {
        no_place(message, r);
    }
    let of_runs = cell.hits().into_iter().skip(asked);
    assert_eq!(of_runs.filter(|x| x.path.contains("/runs/")).count(), 0);

    // The same message once more, when there is room.
    all.pop().expect("a message").finish().await;
    assert_eq!(look(&c).await.status, StatusCode::NOT_FOUND);
    for one in all {
        one.finish().await;
    }
    taken(&h, 0).await;
}

/// The places are of two kinds, with the subscription and without. When all
/// of one kind are taken, the other notices nothing.
#[tokio::test]
async fn neither_kind_takes_a_place_of_the_other() {
    assert_eq!(
        (RUN_PLACES, RUN_PLACES_PAID, RUN_PLACES_UNPAID),
        (40, 30, 10)
    );
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let q = h.client("tenant-1", "seat-q").await;
    let gone = lapsed(&q);
    for paid in [true, false] {
        let (n, full, free) = match paid {
            true => (RUN_PLACES_PAID, &c, &gone),
            false => (RUN_PLACES_UNPAID, &gone, &c),
        };
        let mut all = fill_with(&h, n, paid).await;
        let begun = Instant::now();
        for _ in 0..RUN_PLACES {
            assert_eq!(look(free).await.status, StatusCode::NOT_FOUND, "{paid}");
        }
        assert!(begun.elapsed() < RUN_PLACE_WAIT, "{paid}: at once");
        for (m, r) in join_all(
            MESSAGES.map(|m| async move { (m, full.post(&format!("/v1/runs/{m}"), run()).await) }),
        )
        .await
        {
            no_place(m, &r);
        }
        all.pop().expect("a message").finish().await;
        assert_eq!(look(full).await.status, StatusCode::NOT_FOUND, "{paid}");
        for one in all {
            one.finish().await;
        }
        taken(&h, 0).await;
    }
    // All of them at once.
    let h = harness();
    let mut all = fill_with(&h, RUN_PLACES_UNPAID, false).await;
    all.extend(fill(&h, RUN_PLACES_PAID).await);
    taken(&h, RUN_PLACES).await;
}

/// Without the subscription a seat has fewer, and both kinds together are no
/// more than with it: a subscription can begin or end meanwhile.
#[tokio::test]
async fn a_seat_without_the_subscription_has_fewer_places() {
    assert_eq!(RUN_PLACES_PER_UNPAID_SEAT, 4);
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let gone = lapsed(&c);
    let own: Vec<_> = (0..RUN_PLACES_PER_UNPAID_SEAT)
        .map(|_| hold(&gone))
        .collect();
    taken(&h, RUN_PLACES_PER_UNPAID_SEAT).await;
    no_place("the fifth", &look(&gone).await);
    let other = lapsed(&h.client("tenant-2", "seat-p").await);
    assert_eq!(look(&other).await.status, StatusCode::NOT_FOUND);
    for one in own {
        one.finish().await;
    }
    let mut own: Vec<_> = (0..RUN_PLACES_PER_SEAT - 1).map(|_| hold(&c)).collect();
    taken(&h, RUN_PLACES_PER_SEAT - 1).await;
    no_place("both kinds", &look(&gone).await);
    own.pop().expect("a message").finish().await;
    assert_eq!(look(&gone).await.status, StatusCode::NOT_FOUND);
}

/// It counts per person, on whichever computer, and what waits for a place of
/// its own seat takes none from the others.
#[tokio::test]
async fn one_seat_never_has_every_place() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let laptop = second_device(&c, "laptop-2").await;
    let mut own: Vec<_> = (0..RUN_PLACES_PER_SEAT).map(|_| hold(&c)).collect();
    taken(&h, RUN_PLACES_PER_SEAT).await;
    let waiting: Vec<_> = (0..RUN_PLACES).map(|_| hold(&c)).collect();
    taken(&h, RUN_PLACES_PER_SEAT).await;
    // The same name at another tenant is another person.
    let other = h.client("tenant-2", "seat-p").await;
    let begun = Instant::now();
    assert_eq!(look(&other).await.status, StatusCode::NOT_FOUND);
    assert!(begun.elapsed() < RUN_PLACE_WAIT);
    let rest = fill(&h, RUN_PLACES_PAID - RUN_PLACES_PER_SEAT).await;
    for one in rest.into_iter().chain(waiting) {
        one.leave().await;
    }
    taken(&h, RUN_PLACES_PER_SEAT).await;

    no_place("the ninth", &look(&laptop).await);
    let one = own.pop().expect("a message");
    let (r, ()) = tokio::join!(look(&laptop), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        one.finish().await;
    });
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
}

/// However a message ends, many times over: one place kept each time would
/// soon leave none.
#[tokio::test]
async fn every_place_is_given_back() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let cell = &h.pools.as_ref().expect("cells").desktop;
    let all = common::blocks::shared("messages");
    let begins = &all["start"]["send"];
    let mine = json!({"run_id": begins["run_id"]});
    assert_eq!(
        c.post("/v1/runs/start", begins.clone()).await.status,
        StatusCode::OK
    );
    for round in 0..RUN_PLACES {
        // Answers, refusals of the gateway and of the cell, and an unclear one.
        for (m, body, status) in [
            ("start", begins, 200),
            ("where", &mine, 200),
            ("where", &json!({"run_id": 7}), 400),
            ("report", &run(), 400),
            ("copy", &json!({"flow": "read-project"}), 409),
            ("copy", &run(), 400),
        ] {
            let r = c.post(&format!("/v1/runs/{m}"), body.clone()).await;
            assert_eq!(r.status, status, "{round}, {m}: {}", r.body);
            assert_eq!(h.state.run_places.taken(), 0, "{round}, {m}");
        }
        for status in [500, 418] {
            cell.fail_next_with(status);
            let r = c.post("/v1/runs/where", mine.clone()).await;
            assert!(r.status.is_server_error(), "{round}: {}", r.status);
            assert_eq!(h.state.run_places.taken(), 0, "{round}, {status}");
        }
    }
    // The same without the subscription.
    let gone = lapsed(&c);
    for round in 0..RUN_PLACES {
        for (m, status) in [("where", 200), ("start", 400), ("copy", 400)] {
            let r = gone.post(&format!("/v1/runs/{m}"), mine.clone()).await;
            assert_eq!(r.status, status, "{round}, {m}: {}", r.body);
            assert_eq!(h.state.run_places.taken(), 0, "{round}, {m}");
        }
    }
    let r = c.post("/v1/runs/end", mine.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.state.run_places.taken(), 0);

    // The app goes away while its body comes, while it waits for a place, and
    // while the cell works.
    for _ in 0..RUN_PLACES {
        let sent: Vec<_> = (0..RUN_PLACES_PER_SEAT + 2).map(|_| hold(&c)).collect();
        let begun = Instant::now();
        while h.state.run_places.taken() < RUN_PLACES_PER_SEAT {
            assert!(begun.elapsed() < Duration::from_secs(5), "all its places");
            tokio::task::yield_now().await;
        }
        for one in sent.into_iter().rev() {
            one.leave().await;
        }
        assert_eq!(h.state.run_places.taken(), 0);
    }
    for _ in 0..RUN_PLACES {
        let gate = cell.hold_next_request();
        let one = hold(&c);
        one.body.send(Bytes::from(mine.to_string())).expect("sent");
        gate.held().await;
        assert_eq!(h.state.run_places.taken(), 1);
        one.answer.abort();
        assert!(one.answer.await.expect_err("aborted").is_cancelled());
        assert_eq!(h.state.run_places.taken(), 0);
        gate.open();
    }

    // The gateway's own time limit.
    let slow: Vec<_> = (0..RUN_PLACES_PER_SEAT).map(|_| hold(&c)).collect();
    taken(&h, RUN_PLACES_PER_SEAT).await;
    tokio::time::pause();
    for one in slow {
        let answer = one.answer.await.expect("an answer");
        assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
    }
    tokio::time::resume();
    assert_eq!(h.state.run_places.taken(), 0);
    let r = c.post("/v1/runs/where", mine).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// The gateway on a real connection, which keeps little by itself.
fn serve(h: &Harness) -> (std::net::SocketAddr, JoinHandle<std::io::Result<()>>) {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_send_buffer_size(32 * 1024).expect("small");
    socket.bind(([127, 0, 0, 1], 0).into()).expect("port");
    let listener = socket.listen(16).expect("listener");
    let at = listener.local_addr().expect("address");
    let router = h.router.clone();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    (at, server)
}

/// Asks where the run is, and reads the beginning of the answer.
async fn begun(c: &Client<'_>, at: std::net::SocketAddr, mine: &str, takes: &str) -> TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_recv_buffer_size(32 * 1024).expect("small");
    let mut app = socket.connect(at).await.expect("connected");
    let head = format!(
        "POST /v1/runs/where HTTP/1.1\r\nhost: gateway\r\nauthorization: Bearer {}\r\n\
         content-type: application/json\r\n{DPOP_HEADER}: {}\r\nconnection: close\r\n\
         accept-encoding: {takes}\r\ncontent-length: {}\r\n\r\n{mine}",
        c.bearer,
        c.proof("POST", "/v1/runs/where"),
        mine.len()
    );
    app.write_all(head.as_bytes()).await.expect("sent");
    let mut first = [0; 12];
    app.read_exact(&mut first).await.expect("an answer");
    assert_eq!(&first, b"HTTP/1.1 200");
    app
}

/// The rest of an answer, as far as it comes: its head and what follows.
async fn rest_of(mut app: TcpStream) -> (String, Vec<u8>) {
    let mut rest = Vec::new();
    let mut part = vec![0; 64 * 1024];
    // A connection that breaks off can end with an error.
    while let Ok(n @ 1..) = app.read(&mut part).await {
        rest.extend_from_slice(&part[..n]);
    }
    let end = rest.windows(4).position(|w| w == b"\r\n\r\n");
    let body = rest.split_off(end.expect("a head") + 4);
    (String::from_utf8_lossy(&rest).to_lowercase(), body)
}

/// An answer keeps its place while it is on its way, but not for ever: read
/// to its end, cut off by the app, or not read in time. Then it breaks off
/// and is no whole answer, compressed or not.
#[tokio::test]
async fn an_answer_on_its_way_keeps_its_place_for_a_time() {
    assert_eq!(ANSWER_TIME, Duration::from_secs(30));
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let begins = common::blocks::shared("messages")["start"]["send"].clone();
    let r = c.post("/v1/runs/start", begins.clone()).await;
    let mine = json!({"run_id": begins["run_id"]}).to_string();
    // Far more than the two ends of a connection keep by themselves, also
    // compressed.
    let mut big = r.body.clone();
    let mut state = 1_u64;
    let text = |_| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        char::from(b'0' + (state >> 40) as u8 % 64)
    };
    let text: String = (0..900_000).map(text).collect();
    big["texts"]["long"] = json!(text.replace('\\', "z"));
    let mut big = big.to_string();
    big += &" ".repeat(MAX_CELL_ANSWER_BYTES - big.len());
    let cell = &h.pools.as_ref().expect("cells").desktop;
    let (at, server) = serve(&h);
    let almost = ANSWER_TIME - Duration::from_secs(5);
    let later = |by| async move {
        tokio::time::pause();
        tokio::time::advance(by).await;
        tokio::time::resume();
    };
    for takes in ["identity", "gzip"] {
        // Read, also late; gone; and never read.
        for (read, wait) in [(true, None), (true, Some(almost)), (false, None)] {
            cell.fail_next_with_text(200, big.clone());
            let app = begun(&c, at, &mine, takes).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            if let Some(wait) = wait {
                later(wait).await;
            }
            taken(&h, 1).await;
            if read {
                let (head, body) = rest_of(app).await;
                assert!(
                    head.contains("content-type: application/json\r\n"),
                    "{head}"
                );
                if takes == "gzip" {
                    assert!(head.contains("content-encoding: gzip\r\n"), "{head}");
                    assert!(body.ends_with(b"\r\n0\r\n\r\n"));
                    assert!(body.len() > 500_000, "{}", body.len());
                } else {
                    let size = format!("content-length: {}\r\n", big.len());
                    assert!(head.contains(&size), "{head}");
                    assert!(body == big.as_bytes());
                }
            } else {
                drop(app);
            }
            taken(&h, 0).await;
        }
        cell.fail_next_with_text(200, big.clone());
        let app = begun(&c, at, &mine, takes).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        later(almost).await;
        taken(&h, 1).await;
        later(ANSWER_TIME - almost).await;
        taken(&h, 0).await;
        // The app reads only now, and sees that it isn't all.
        let (head, body) = rest_of(app).await;
        if takes == "gzip" {
            assert!(head.contains("transfer-encoding: chunked\r\n"), "{head}");
            assert!(!body.ends_with(b"\r\n0\r\n\r\n"));
            assert!(body.len() < 500_000, "{}", body.len());
        } else {
            let size = format!("content-length: {}\r\n", big.len());
            assert!(head.contains(&size), "{head}");
            assert!(body.len() < big.len() / 2, "{}", body.len());
            assert!(big.as_bytes().starts_with(&body));
        }
        // Asked again, it is there.
        assert_eq!(look_at(&c, &mine).await, StatusCode::OK);
    }
    server.abort();
}

async fn look_at(c: &Client<'_>, mine: &str) -> StatusCode {
    let mine = serde_json::from_str(mine).expect("a message");
    c.post("/v1/runs/where", mine).await.status
}
