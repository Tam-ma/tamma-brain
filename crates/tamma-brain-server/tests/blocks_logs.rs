//! Nothing a client puts into a message of `blocks.v1` beside its ids, block,
//! number and result reaches the log, the stored events or a refusal. Its own
//! test binary: it installs a global trace subscriber.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use common::{blocks::shared, *};
use serde_json::{json, Value};
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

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

/// Free text, and a word that has the form of a name.
const MARKS: [&str; 2] = ["Canary Words Cxq", "canary_words_cxq"];

/// Every place of `m` a client can fill, each with `mark`: as the value and
/// as a new name.
fn marked(m: &Value, mark: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for (k, v) in m.as_object().expect("object") {
        let mut one = m.clone();
        one[k] = json!(mark);
        out.push(one);
        for inner in v.as_object().into_iter().flat_map(|o| o.keys()) {
            let mut one = m.clone();
            one[k][inner] = json!(mark);
            out.push(one);
        }
        if v.is_object() {
            let mut one = m.clone();
            one[k][mark] = json!(mark);
            out.push(one);
        }
    }
    let mut one = m.clone();
    one[mark] = json!(mark);
    out.push(one);
    out
}

#[test]
fn no_word_of_a_client_reaches_a_log_an_event_or_a_refusal() {
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("only test in this binary");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let h = Harness::with(Options {
            blocks_v1: true,
            ..Options::default()
        });
        let cell = &h.pools.as_ref().expect("cells").desktop;
        cell.knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        let all = shared("messages");
        let run = json!({"run_id": all["where"]["send"]["run_id"]});
        let open = json!({"blocks_v1": true, "computer": all["start"]["send"]["computer"]});
        let mut look = all["report"]["send"].clone();
        look["block"] = json!("look");
        look["number"] = json!(1);
        look["result"] = json!("ready");
        look["state"] = json!({"tracker": "there"});
        let knows = [(CLIENT_CAPABILITIES_HEADER, "blocks_v1")];
        for (path, m) in [
            ("/v1/runs/start", &all["start"]["send"]),
            ("/v1/runs/report", &look),
            ("/v1/runs/where", &run),
            ("/v1/runs/copy", &json!({"flow": "read-project"})),
            ("/v1/workflows/active", &open),
            ("/v1/runs/end", &run),
        ] {
            for mark in MARKS {
                for wrong in marked(m, mark) {
                    let r = c.post_with_headers(path, wrong.clone(), &knows).await;
                    assert!(!r.status.is_success(), "{path} {wrong}");
                    let said = String::from_utf8_lossy(&r.raw).to_lowercase();
                    assert!(!said.contains("canary"), "{path}: {said}");
                }
            }
            let r = c.post_with_headers(path, m.clone(), &knows).await;
            assert!(
                r.status.is_success() || path.ends_with("copy"),
                "{path}: {}",
                r.body
            );
        }
        // The run has ended; a first report for its open number is answered,
        // whatever its result says.
        let mut late = all["report"]["send"].clone();
        late["result"] = json!(MARKS[1]);
        late["state"] = json!({"filed": true, "file_tries": 7_654_321});
        let r = c.post("/v1/runs/report", late).await;
        assert_eq!(r.body["ended"], "cancelled", "{}", r.body);
        // What a cell says is no better.
        for body in [json!({"error": MARKS[1]}), json!({"run_id": MARKS[0]})] {
            for status in [200, 400, 404, 409, 500] {
                cell.fail_next_with_body(status, body.clone());
                let r = c.post("/v1/runs/where", run.clone()).await;
                assert!(!r.status.is_success());
            }
        }
        // A title that isn't shown as it is: the log names only its flow.
        let long = MARKS[0].repeat(300);
        let flow = |name: &str, title: &str| {
            json!({"flow": name, "version": "1.0.0", "form_version": "4.0", "piece": 1,
                   "title": title, "delivers_changes": false, "roles": [], "available": true})
        };
        let listed = json!([
            flow("flow-good", "Sample"),
            flow("flow-long", &long),
            flow("flow-odd", "Canary\nCxq")
        ]);
        let list = json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [],
                          "withdrawn_versions": [], "blocks_v1_workflows": listed});
        cell.catalog_reply_text(Some((200, list.to_string())));
        let r = c.catalog_with(&knows).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.body["workflows"][2]["title"], "Canary Cxq");
        // The auditor writes behind.
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let events = format!("{:?}", h.audit.events()).to_lowercase();
        assert!(!events.contains("canary"), "{events}");
    });
    let log = String::from_utf8(sink.0.lock().expect("lock").clone()).expect("utf-8");
    // Something was logged of it: the run, its block, number and result.
    assert!(log.contains(r#""block":"file_issue""#), "{log:.2000}");
    assert!(log.contains(r#""result":"ready""#));
    for flow in ["flow-long", "flow-odd"] {
        let named = format!(r#""flow":"{flow}","fault":"title""#);
        assert_eq!(log.matches(&named).count(), 1, "{named}");
    }
    assert!(!log.contains("flow-good"), "nothing is wrong with it");
    let low = log.to_lowercase();
    assert!(!low.contains("canary"));
    for never in ["tracker", "there", "file_and_link", "7654321"] {
        assert!(!low.contains(&format!("\"{never}\"")), "{never}");
    }
    let computer = shared("messages")["start"]["send"]["computer"].clone();
    assert!(
        !log.contains(computer.as_str().expect("id")),
        "the computer's id"
    );
}
