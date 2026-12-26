//! What Lite takes from the flow store, and what it does when the store is
//! wrong, changed or away.

mod common;

use std::{cell::RefCell, collections::BTreeMap};
use tamma_brain_core::sample;

use common::*;
use serde_json::{json, Value};
use tamma_brain_lite::{
    packs::{now_or_never, Need, StoreReader},
    LiteSettings, MemSeatStorage, PackCache, SeatStorage,
};

const MINUTE: u64 = 60_000;

/// 1.1.0's content as another pack or version.
fn pack(id: &str, version: &str, edit: impl Fn(&mut Value)) -> (String, String) {
    let mut v: Value = serde_json::from_str(sample::V1_1_0).expect("json");
    v["pack_id"] = json!(id);
    v["version"] = json!(version);
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if id != "sample" {
            let name = format!("{id}-{}", w["workflow_id"].as_str().expect("id"));
            w["workflow_id"] = json!(name);
        }
        edit(w);
    }
    (format!("{id}@{version}"), v.to_string())
}

fn publish(f: &Fixture, seq: u64, packs: &[(String, String)]) {
    let packs: Vec<_> = packs.iter().map(|(t, j)| (t.as_str(), j.clone())).collect();
    f.publish(seq, &packs);
}

/// One seat's reader over `f`'s store, with what it logged.
struct Reader<'a> {
    f: &'a Fixture,
    settings: LiteSettings,
    cache: PackCache,
    seen: MemSeatStorage,
    now: u64,
    log: RefCell<Vec<String>>,
}

impl<'a> Reader<'a> {
    fn new(f: &'a Fixture) -> Self {
        Self {
            f,
            settings: f.settings(),
            cache: PackCache::default(),
            seen: MemSeatStorage::default(),
            now: 1,
            log: RefCell::default(),
        }
    }

    /// Everything in memory is gone, as after an eviction.
    fn evicted(self) -> Self {
        Self {
            cache: PackCache::default(),
            ..self
        }
    }

    fn get(&self, need: &Need) -> bool {
        let r2 = self.f.r2.lock().expect("lock");
        let log = |l: &str| self.log.borrow_mut().push(l.into());
        let got = self
            .cache
            .get(&*r2, &self.settings, &self.seen, need, self.now, &log);
        now_or_never(got).expect("in memory").is_ok()
    }

    /// What new runs start on, a minute later; `None` when they cannot.
    fn runs(&mut self) -> Option<Vec<String>> {
        self.now += MINUTE;
        self.get(&Need::NewRun).then(|| {
            let s = self.cache.status().expect("status");
            let tag = |(id, v): (&String, &String)| format!("{id}@{v}");
            s.packs.iter().map(tag).collect()
        })
    }

    fn logged(&self, what: &str) -> bool {
        self.log.borrow().iter().any(|l| l.contains(what))
    }
}

fn some(tags: &[&str]) -> Option<Vec<String>> {
    Some(tags.iter().map(|t| t.to_string()).collect())
}

fn damage(f: &Fixture, path: &str, with: Option<&[u8]>) {
    let mut r2 = f.r2.lock().expect("lock");
    let key = format!("{CHANNEL}/{path}");
    match with {
        Some(b) => r2.insert(key, b.to_vec()),
        None => r2.remove(&key),
    };
}

/// The switch: a seat that last saw `seq` 2 of the signed channel files reads
/// a store whose own `seq` is no higher.
#[test]
fn the_old_channels_seq_does_not_count() {
    let f = Fixture::new();
    let mut r = Reader::new(&f);
    assert!(r.seen.meta_put("channel_seq", "9"));
    let old = r#"{"listed":{"sample@1.1.0":false}}"#;
    assert!(r.seen.meta_put("channel_history", old));
    assert_eq!(r.runs(), some(&["sample@1.1.0"]));
    assert_eq!(
        r.seen.meta_get("channel_seq").expect("read").as_deref(),
        Some("9")
    );
}

#[test]
fn runs_stay_on_their_version_when_a_new_one_is_published() {
    let f = Fixture::new();
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    let s = Seat::new(&t, &t.fixture.keys, "tenant-p", "seat-1");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));

    let old = pack("sample", "1.1.0", |_| {});
    publish(
        &t.fixture,
        2,
        &[
            ("sample@1.1.0".into(), sample::V1_1_0.into()),
            pack("sample", "1.2.0", |_| {}),
        ],
    );
    // Within the minute nothing is read again.
    let r = s.start_v2("sample-main");
    assert_eq!(r.body["pack_version"], old.0, "{}", r.body);
    t.advance(2 * MINUTE);
    let r = s.start_v2("sample-main");
    assert_eq!(r.body["pack_version"], "sample@1.2.0", "{}", r.body);
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["pack_version"], "sample@1.1.0");
    // Also in a new instance, which has to find the version by the run.
    t.restart();
    let (kind, r) = run.step(&s, receipt(&["patch"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["pack_version"], "sample@1.1.0");
}

#[test]
fn a_version_that_does_not_load_is_skipped() {
    let f = Fixture::new();
    let broken = |tag: &str| (tag.to_string(), "{\"workflows\": 3}".to_string());
    let v1 = ("sample@1.0.0".to_string(), sample::V1_0_0.into());
    let good = ("sample@1.1.0".to_string(), sample::V1_1_0.into());
    // Says it is another version.
    let named = ("sample@1.3.0".to_string(), sample::V1_1_0.into());
    let mut r = Reader::new(&f);
    publish(&f, 2, &[v1.clone(), good, broken("sample@1.2.0"), named]);
    assert_eq!(r.runs(), some(&["sample@1.1.0"]));
    assert!(r.logged("sample@1.2.0 skipped") && r.logged("sample@1.3.0 skipped"));
    // 1.0.0 serves protocol v1, which Lite never does.
    let mut r = Reader::new(&f);
    publish(&f, 3, &[v1]);
    assert_eq!(r.runs(), None);
    assert!(r.logged("v2 only"));
    // A run pinned to one is not asked to try again for ever.
    assert!(r.get(&Need::Run("sample@1.0.0".into(), String::new())));
    assert!(!r.logged("not loaded"));
}

#[test]
fn a_gateway_too_old_for_the_active_version_uses_an_older_one() {
    let f = Fixture::new();
    let needs = |engine: &str| {
        let engine = engine.to_string();
        move |w: &mut Value| w["requires"] = json!({"engine": engine, "gateway": ">=0.2.0"})
    };
    publish(
        &f,
        2,
        &[
            pack("sample", "1.1.0", |_| {}),
            pack("sample", "1.2.0", needs(">=3")),
            pack("sample", "2.0.0", needs(">=9999")),
        ],
    );
    assert_eq!(Reader::new(&f).runs(), some(&["sample@1.2.0"]));
    *f.engine_cap.lock().expect("lock") = Some(2);
    assert_eq!(Reader::new(&f).runs(), some(&["sample@1.1.0"]));
}

#[test]
fn every_pack_in_the_store_is_served() {
    let f = Fixture::new();
    publish(
        &f,
        2,
        &[
            pack("acme", "1.0.0", |_| {}),
            pack("sample", "1.1.0", |_| {}),
            // Nothing of this one can run here; the others still do.
            ("zeta@1.0.0".into(), "{}".into()),
        ],
    );
    let t = InProcess::new(f, 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-m", "seat-1");
    assert_eq!(s.register().status, 201);
    for (flow, tag) in [
        ("sample-main", "sample@1.1.0"),
        ("acme-sample-main", "acme@1.0.0"),
    ] {
        let r = s.start_v2(flow);
        assert_eq!(r.body["pack_version"], tag, "{}", r.body);
    }
    assert_eq!(s.start_v2("zeta-flow").status, 404);
}

/// A file that is not the one the index lists starts nothing, and is tried
/// again; an older version is not used in its place.
#[test]
fn a_bad_download_is_not_a_version_to_skip() {
    let f = Fixture::new();
    let new = pack("sample", "1.2.0", |_| {});
    let path = "flows/sample/1.2.0.json";
    publish(&f, 2, &[pack("sample", "1.1.0", |_| {}), new.clone()]);
    for bad in [
        None,
        Some(&b"{}"[..]),
        Some(new.1.replace("plan", "PLAN").as_bytes()),
    ] {
        damage(&f, path, bad);
        let mut r = Reader::new(&f);
        assert_eq!(r.runs(), None);
        // A run on another version does not need it.
        assert!(r.get(&Need::Run("sample@1.1.0".into(), String::new())));
        assert!(!r.get(&Need::Run("sample@1.2.0".into(), String::new())));
        damage(&f, path, Some(new.1.as_bytes()));
        assert_eq!(r.runs(), some(&["sample@1.2.0"]));
    }
    // A seat that was serving goes on with what it had.
    let mut r = Reader::new(&f);
    r.runs().expect("1.2.0");
    publish(&f, 3, &[new, pack("sample", "1.3.0", |_| {})]);
    damage(&f, "flows/sample/1.3.0.json", None);
    assert_eq!(r.runs(), some(&["sample@1.2.0"]));
    assert!(r.logged("sample@1.3.0 not loaded"));
    publish(
        &f,
        3,
        &[
            pack("sample", "1.2.0", |_| {}),
            pack("sample", "1.3.0", |_| {}),
        ],
    );
    assert_eq!(r.runs(), some(&["sample@1.3.0"]));
}

/// One pack that cannot be read does not stop the others, and its workflows
/// are not called unknown.
#[test]
fn a_bad_download_stops_only_its_own_pack() {
    let f = Fixture::new();
    publish(
        &f,
        2,
        &[
            pack("acme", "1.0.0", |_| {}),
            pack("sample", "1.1.0", |_| {}),
        ],
    );
    let good = f.r2.lock().expect("lock").clone();
    damage(&f, "flows/acme/1.0.0.json", None);
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    let s = Seat::new(&t, &t.fixture.keys, "tenant-d", "seat-1");
    assert_eq!(s.register().status, 201);
    let r = s.start_v2("sample-main");
    assert_eq!(r.body["pack_version"], "sample@1.1.0", "{}", r.body);
    assert_eq!(s.start_v2("acme-sample-main").status, 503);
    *t.fixture.r2.lock().expect("lock") = good;
    t.advance(MINUTE);
    let r = s.start_v2("acme-sample-main");
    assert_eq!(r.body["pack_version"], "acme@1.0.0", "{}", r.body);
    assert_eq!(s.start_v2("no-such-flow").status, 404);
}

/// A store whose reads wait until they are let through.
struct Slow<'a> {
    f: &'a Fixture,
    /// Paths that wait, by how they end.
    hold: RefCell<Vec<&'static str>>,
    reads: RefCell<Vec<String>>,
}

impl StoreReader for Slow<'_> {
    async fn get(&self, key: &str, _: usize) -> Result<Option<Vec<u8>>, String> {
        self.reads.borrow_mut().push(key.to_string());
        // What the store holds when the read starts.
        let got = self.f.r2.lock().expect("lock").get(key).cloned();
        std::future::poll_fn(|_| {
            if self.hold.borrow().iter().any(|h| key.ends_with(h)) {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
        Ok(got)
    }
}

fn poll<F: std::future::Future>(f: std::pin::Pin<&mut F>) -> Option<F::Output> {
    struct Idle;
    impl std::task::Wake for Idle {
        fn wake(self: std::sync::Arc<Self>) {}
    }
    let waker = std::sync::Arc::new(Idle).into();
    let mut cx = std::task::Context::from_waker(&waker);
    match f.poll(&mut cx) {
        std::task::Poll::Ready(v) => Some(v),
        std::task::Poll::Pending => None,
    }
}

/// A `holds.json` beside the index, as the flows repository still writes
/// it, is never read, kept or reported: new runs start on what the index
/// says, and `GET /v1/lite/flows` has no `held`.
#[test]
fn a_stray_holds_document_is_never_read() {
    let f = Fixture::new();
    let v = |version: &str| pack("sample", version, |_| {});
    publish(&f, 10, &[v("1.1.0")]);
    f.put_stray_holds(&["sample-main", "sample-quick"]);
    let slow = Slow {
        f: &f,
        hold: RefCell::default(),
        reads: RefCell::default(),
    };
    let (settings, seen) = (f.settings(), MemSeatStorage::default());
    let cache = PackCache::default();
    let log = |l: &str| assert!(!l.contains("holds"), "{l}");
    for now in [1, 1 + 2 * MINUTE] {
        let got = cache.get(&slow, &settings, &seen, &Need::NewRun, now, &log);
        assert!(now_or_never(got).expect("in memory").is_ok());
    }
    let reads = slow.reads.borrow();
    assert!(!reads.is_empty());
    assert!(!reads.iter().any(|k| k.contains("holds")), "{reads:?}");
    let status = serde_json::to_value(cache.status().expect("status")).expect("json");
    assert_eq!(status["packs"]["sample"], "1.1.0");
    assert!(status.get("held").is_none(), "{status}");
    for key in [
        format!("flow_holds:{CHANNEL}"),
        format!("flow_holds_copy:{CHANNEL}"),
    ] {
        assert_eq!(seen.meta_get(&key).expect("readable"), None, "{key}");
    }
}

/// Two requests at once: the one that began with the older index ends last,
/// and must not bring its versions back.
#[test]
fn a_slow_request_does_not_undo_a_newer_choice() {
    let f = Fixture::new();
    let v = |version: &str| pack("sample", version, |_| {});
    publish(&f, 10, &[v("1.1.0"), v("1.2.0")]);
    let slow = Slow {
        f: &f,
        hold: RefCell::new(vec!["1.2.0.json"]),
        reads: RefCell::default(),
    };
    let (settings, seen) = (f.settings(), MemSeatStorage::default());
    let cache = PackCache::default();
    let log = |_: &str| {};
    let ask = |now| cache.get(&slow, &settings, &seen, &Need::NewRun, now, &log);
    let runs = || cache.status().map(|s| (s.seq, s.packs["sample"].clone()));

    let mut a = std::pin::pin!(ask(1));
    assert!(poll(a.as_mut()).is_none(), "waits for 1.2.0");
    publish(&f, 11, &[v("1.1.0"), v("1.2.0"), v("1.3.0")]);
    let mut b = std::pin::pin!(ask(1 + MINUTE));
    assert!(poll(b.as_mut()).expect("done").is_ok());
    assert_eq!(runs(), Some((11, "1.3.0".into())));
    slow.hold.borrow_mut().clear();
    assert!(poll(a.as_mut()).expect("done").is_ok());
    assert_eq!(runs(), Some((11, "1.3.0".into())));

    // The same for the index: a slow read of the old one ends after the new
    // one is trusted, and its request goes on with the new one.
    publish(&f, 12, &[v("1.1.0"), v("1.3.0")]);
    slow.hold.borrow_mut().push("index.json");
    let mut a = std::pin::pin!(ask(1 + 2 * MINUTE));
    assert!(poll(a.as_mut()).is_none(), "waits for the index");
    // Meanwhile others go on with what is there, and read no flows.
    let flows_read = || slow.reads.borrow().len();
    let before = flows_read();
    let mut b = std::pin::pin!(ask(2 + 2 * MINUTE));
    assert!(poll(b.as_mut()).expect("done").is_ok());
    assert_eq!(flows_read(), before);
    publish(&f, 13, &[v("1.1.0"), v("1.3.0"), v("1.4.0")]);
    let mut c = std::pin::pin!(ask(1 + 3 * MINUTE));
    assert!(poll(c.as_mut()).is_none());
    slow.hold.borrow_mut().clear();
    assert!(poll(c.as_mut()).expect("done").is_ok());
    assert!(poll(a.as_mut()).expect("done").is_ok());
    assert_eq!(runs(), Some((13, "1.4.0".into())));
}

/// Anyone can ask what is live, so a store that is down is not read again at
/// every request.
#[test]
fn what_failed_is_not_read_again_at_once() {
    let f = Fixture::new();
    let slow = Slow {
        f: &f,
        hold: RefCell::default(),
        reads: RefCell::default(),
    };
    let (settings, seen) = (f.settings(), MemSeatStorage::default());
    let logged = RefCell::new(0);
    let log = |_: &str| *logged.borrow_mut() += 1;
    for path in ["index.json", "flows/sample/1.1.0.json"] {
        let good = f.r2.lock().expect("lock").clone();
        damage(&f, path, None);
        let cache = PackCache::default();
        let ask = |now| {
            let got = cache.get(&slow, &settings, &seen, &Need::NewRun, now, &log);
            now_or_never(got).expect("ready").is_ok()
        };
        assert!(!ask(1));
        let (reads, lines) = (slow.reads.borrow().len(), *logged.borrow());
        for now in 2..50 {
            assert!(!ask(now));
        }
        assert_eq!(slow.reads.borrow().len(), reads, "{path}");
        assert_eq!(*logged.borrow(), lines, "{path}");
        *f.r2.lock().expect("lock") = good;
        assert!(ask(20_000), "{path}");
    }
}

/// Not even a signed index changes a version that a seat has used.
#[test]
fn a_version_never_changes_for_a_seat() {
    let f = Fixture::new();
    let mut r = Reader::new(&f);
    assert_eq!(r.runs(), some(&["sample@1.1.0"]));
    let mut other = pack("sample", "1.1.0", |_| {});
    other.1.push('\n');
    publish(&f, 2, &[other]);
    let run = Need::Run("sample@1.1.0".into(), String::new());
    let mut r = r.evicted();
    assert_eq!(r.runs(), None);
    assert!(!r.get(&run));
    assert!(r.logged("lists another file than before"));
    // A seat that never had it takes what is there.
    assert_eq!(Reader::new(&f).runs(), some(&["sample@1.1.0"]));
}

/// The compiler's messages can quote a pack, so they stay out of the log.
#[test]
fn the_log_has_no_content() {
    let f = Fixture::new();
    let bad = pack("sample", "1.2.0", |w| {
        w["stages"] = json!("private-text");
    });
    publish(&f, 2, &[pack("sample", "1.1.0", |_| {}), bad]);
    let mut r = Reader::new(&f);
    assert_eq!(r.runs(), some(&["sample@1.1.0"]));
    assert!(r.logged("sample@1.2.0 skipped: it does not compile"));
    assert!(!r.logged("private-text"));
}

#[test]
fn a_store_that_is_away_or_forged_changes_nothing() {
    let f = Fixture::new();
    let good = f.r2.lock().expect("lock").clone();
    let index = format!("{CHANNEL}/index.json");
    let forged = {
        // Signed with another key, under the trusted one's name.
        let mut other = Fixture::new();
        other.publish(7, &[("sample@1.1.0", sample::V1_1_0.into())]);
        let r2 = other.r2.get_mut().expect("lock");
        r2.remove(&index).expect("index")
    };
    let other_channel: Vec<u8> = {
        let files = tamma_brain_core::flow_store::build_store(
            "lite",
            "staging",
            8,
            &[],
            KEY_ID,
            &f.flow_signer,
        );
        files["index.json"].clone()
    };
    let mut r = Reader::new(&f);
    r.runs().expect("served");
    for bad in [
        None,
        Some(&b"not json"[..]),
        Some(&forged),
        Some(&other_channel),
    ] {
        damage(&f, "index.json", bad);
        assert_eq!(r.runs(), some(&["sample@1.1.0"]), "keeps the last good");
        assert!(r.logged("flow index not refreshed"));
        // One that never read a good index starts nothing, and says nothing
        // it cannot vouch for. Its devices do not need the store.
        let mut fresh = Reader::new(&f);
        assert_eq!(fresh.runs(), None);
        assert_eq!(fresh.cache.status(), None);
        assert!(!fresh.get(&Need::Run("sample@1.1.0".into(), String::new())));
        assert!(fresh.get(&Need::Nothing));
        assert_eq!(
            fresh.seen.meta_get("flow_index:lite:test").expect("read"),
            None
        );
    }
    *f.r2.lock().expect("lock") = good;
    assert_eq!(Reader::new(&f).runs(), some(&["sample@1.1.0"]));
}

#[test]
fn an_older_or_second_index_is_refused_even_after_an_eviction() {
    let f = Fixture::new();
    let old = f.r2.lock().expect("lock").clone();
    let mut r = Reader::new(&f);
    publish(&f, 5, &[pack("sample", "1.2.0", |_| {})]);
    assert_eq!(r.runs(), some(&["sample@1.2.0"]));
    let put = |files: &BTreeMap<String, Vec<u8>>| {
        f.r2.lock().expect("lock").extend(files.clone());
    };
    put(&old);
    assert_eq!(r.runs(), some(&["sample@1.2.0"]));
    let mut r = r.evicted();
    assert_eq!(r.runs(), None, "correctly signed, but older");
    assert!(r.logged("is older than 5"));
    // The same `seq` with other content.
    publish(&f, 5, &[pack("sample", "1.3.0", |_| {})]);
    assert_eq!(r.runs(), None);
    assert!(r.logged("another index with seq 5"));
    publish(&f, 9, &[pack("sample", "1.3.0", |_| {})]);
    assert_eq!(r.runs(), some(&["sample@1.3.0"]));
}

#[test]
fn only_a_run_request_names_a_version_to_load() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-n", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-main");
    let cur = Cursor::from_start(&start);
    let started = start.body;
    let token = started["run_token"].clone();
    let run_id = started["run_id"].as_str().expect("run_id").to_string();
    let need = |path: &str, body: Value| {
        Need::of(
            &s.request(path, &body),
            &t.fixture.settings,
            &MemSeatStorage::default(),
        )
    };
    // The run's id too, for the stage prompts it pinned.
    let run = Need::Run("sample@1.1.0".into(), run_id);
    // Whole bodies, as the seat service takes them: one it would refuse
    // picks no version.
    let bodies = [
        (
            "next-step",
            json!({"step_seq": cur.step_seq, "stage_id": cur.stage,
                             "receipt": receipt(&["plan"])}),
        ),
        ("respond", json!({})),
        ("cancel", json!({})),
        (
            "evaluate",
            json!({"kind": "ambiguity", "autonomy": "guided"}),
        ),
    ];
    for (path, rest) in bodies {
        let path = format!("/v1/workflows/{path}");
        let with = |t: Value| {
            let mut b = rest.clone();
            b["run_token"] = t;
            b
        };
        assert_eq!(need(&path, with(token.to_value())), run, "{path}");
        assert_eq!(need(&path, with(json!("v1.AAAA"))), Need::Nothing, "{path}");
        if path.ends_with("next-step") || path.ends_with("evaluate") {
            let partial = json!({"run_token": token});
            assert_eq!(need(&path, partial), Need::Nothing, "{path}");
        }
    }
    assert_eq!(need("/v1/orc/decide", json!({"run_token": token})), run);
    for path in ["/v1/workflows/start", "/v1/lite/workflows/start"] {
        assert_eq!(need(path, json!({})), Need::NewRun);
    }
    for path in [
        "/v1/workflows/events",
        "/v1/devices/register",
        "/v1/devices/revoke",
        "/nope",
    ] {
        assert_eq!(need(path, json!({"run_token": token})), Need::Nothing);
    }
}

#[test]
#[should_panic(expected = "ADMIN_TOKEN_SHA256")]
fn the_admin_hash_is_required() {
    Fixture::with(|v| {
        v.remove("ADMIN_TOKEN_SHA256");
    });
}
