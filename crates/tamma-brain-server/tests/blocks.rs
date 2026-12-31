//! The runs of `blocks.v1` through the gateway, against a stand-in cell that
//! answers like the form's reference server: the shared cases of piece 1
//! (`tests/blocks-v1`), strict reading, answers that aren't clear, the
//! switch, and what an older app sees.

mod common;

use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{Method, Request, StatusCode},
};
use common::{
    blocks::{big_flow, escaped, shared, ENDS, PAUSE_MS},
    cell::MockCell,
    *,
};
use futures_util::stream;
use serde_json::{json, Value};
use tamma_brain_core::limits::{AnomalyConfig, RateConfig, Signal};
use tamma_brain_protocol::{
    internal::PATH_ACTIVE, limits::MAX_BODY_BYTES, CellPool, SeatTier, CLIENT_CAPABILITIES_HEADER,
    DPOP_HEADER, GATEWAY_CAPABILITIES_HEADER, MAX_CATALOG_RESPONSE_BYTES,
};
use tamma_brain_server::{
    backend::MAX_CELL_ANSWER_BYTES, client_version::PlainVersion, state::ClosedPoolWaitConfig,
};

const RUN: &str = "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c11";
const COMPUTER: &str = "7d1e4c90-52ab-4f6e-8a37-0c9b1f2d3e44";
const NEW_APP: [(&str, &str); 1] = [(CLIENT_CAPABILITIES_HEADER, "optional_max_turns, blocks_v1")];

fn cell(h: &Harness) -> &MockCell {
    &h.pools.as_ref().expect("stand-in cells").desktop
}

fn on() -> Options {
    Options {
        blocks_v1: true,
        ..Options::default()
    }
}

/// The way is switched on, and the cell has every piece the cases name.
fn harness() -> Harness {
    let h = Harness::with(on());
    cell(&h).knows_blocks(3);
    h
}

fn path(message: &str) -> String {
    match message {
        "active" => "/v1/workflows/active".into(),
        m => format!("/v1/runs/{m}"),
    }
}

/// The end of a message's path at a cell, for [`MockCell::aim`].
fn cell_path(message: &str) -> &'static str {
    match message {
        "start" => "/runs/start",
        "report" => "/runs/report",
        "where" => "/runs/where",
        "end" => "/runs/end",
        "active" => PATH_ACTIVE,
        m => panic!("no message of a run: {m}"),
    }
}

fn start() -> Value {
    shared("messages")["start"]["send"].clone()
}

fn look() -> Value {
    let mut m = shared("messages")["report"]["send"].clone();
    m["block"] = json!("look");
    m["number"] = json!(1);
    m["result"] = json!("ready");
    m["state"] = json!({"tracker": "there"});
    m
}

/// As an app that knows the form.
async fn send(c: &Client<'_>, message: &str, body: &Value) -> Resp {
    c.post_with_headers(&path(message), body.clone(), &NEW_APP)
        .await
}

/// Something stored names two people, or nobody can tell whose it is.
fn also_names(h: &Harness, id: &str, seat: &str) {
    cell(h).blocks(|s| s.two_people.insert(id.into(), format!("tenant-1/{seat}")));
}

/// Number 1 is reported, number 2 (`file_issue`) is open.
async fn open(c: &Client<'_>) {
    for (m, body) in [("start", start()), ("report", look())] {
        let r = send(c, m, &body).await;
        assert_eq!(r.status, StatusCode::OK, "{m}: {}", r.body);
    }
}

/// Every refusal is the status and one word.
fn right(name: &str, r: &Resp, want: &Value) {
    assert_eq!(
        u64::from(r.status.as_u16()),
        want["status"],
        "{name}: {}",
        r.body
    );
    if r.status == StatusCode::OK {
        for k in ["number", "block", "ended", "version"] {
            if let Some(v) = want.get(k) {
                assert_eq!(&r.body[k], v, "{name}: {k}");
            }
        }
    } else {
        assert_eq!(r.body, json!({"code": want["code"]}), "{name}");
    }
}

fn unclear(name: &str, r: &Resp) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{name}: {}",
        r.body
    );
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{name}");
    assert!(r.headers.contains_key("retry-after"), "{name}");
}

/// Plays one case and looks whether the run moved as it says.
async fn play(c: &Client<'_>, message: &str, name: &str, case: &Value) {
    let kept = |c: &Client<'_>| cell(c.h).blocks(|s| s.runs.clone());
    let before = kept(c);
    let r = send(c, message, &case["send"]).await;
    let after = kept(c);
    right(name, &r, &case["expect"]);
    let at = |runs: &std::collections::BTreeMap<String, common::blocks::Run>| {
        case["send"]["run_id"]
            .as_str()
            .and_then(|id| runs.get(id))
            .map(|r| (r.number, r.ended.clone()))
    };
    if let Some(moved) = case["expect"].get("moved") {
        assert_eq!(*moved, at(&before) != at(&after), "{name}: moved");
    }
    if let Some(new) = case["expect"].get("new_run") {
        assert_eq!(*new, after.len() > before.len(), "{name}: a new run");
    }
    if r.status != StatusCode::OK {
        assert_eq!(before, after, "{name}: a refusal changes nothing");
    }
}

fn cases(file: &str) -> Vec<Value> {
    shared(file)["cases"].as_array().expect("cases").clone()
}

fn text<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key].as_str().unwrap_or_default()
}

#[tokio::test]
async fn the_answers_are_exactly_those_of_the_messages() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let all = shared("messages");
    let exactly = |name: &str, r: Resp| {
        let mut want = all[name]["answer"].clone();
        want.as_object_mut()
            .expect("object")
            .remove("about_the_rest");
        assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.body);
        assert_eq!(r.body, want, "{name}");
        assert_eq!(r.headers["content-type"], "application/json", "{name}");
    };
    exactly("start", send(&c, "start", &all["start"]["send"]).await);
    assert_eq!(send(&c, "report", &look()).await.status, StatusCode::OK);
    exactly("report", send(&c, "report", &all["report"]["send"]).await);
    exactly("where", send(&c, "where", &all["where"]["send"]).await);
    exactly(
        "report_last",
        send(&c, "report", &all["report_last"]["send"]).await,
    );

    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    send(&c, "report", &all["report"]["send"]).await;
    exactly("end", send(&c, "end", &all["end"]["send"]).await);
}

#[tokio::test]
async fn every_wrong_message_gets_its_code() {
    let mut played = 0;
    for case in cases("wrong-messages") {
        // `copy` needs piece 3.
        if case["piece"] == 3 && case["message"] == "copy" {
            continue;
        }
        let (given, name) = (text(&case, "given"), text(&case, "name"));
        let h = harness();
        let p = h.client("tenant-1", "seat-p").await;
        open(&p).await;
        cell(&h).blocks(|s| {
            if given.contains("withdrawn") {
                s.withdrawn.insert(("sample-flow".into(), "2.0.0".into()));
            }
            if given.contains("3.9.2") {
                s.publish("sample-flow", "2.1.0", "flow-state", 2);
                s.older_form("sample-flow", "2.1.0");
            }
            if given.contains("piece 1") {
                s.piece = 1;
            }
        });
        let mut who = p;
        if given.contains("another person") {
            who = h.client("tenant-1", "seat-q").await;
        }
        if given.contains("subscription") {
            who = lapsed(&who);
        }
        play(&who, text(&case, "message"), name, &case).await;
        played += 1;
    }
    assert_eq!(played, 50, "cases of piece 1, and `start` of a step alone");
}

#[tokio::test]
async fn repeated_and_late_messages_move_a_run_once() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    for case in cases("repeated-report") {
        play(&c, "report", text(&case, "name"), &case).await;
    }

    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    for case in cases("repeated-start") {
        let given = text(&case, "given");
        if given.contains("reported") {
            assert_eq!(send(&c, "report", &look()).await.status, StatusCode::OK);
        }
        if given.contains("newest") {
            cell(&h).blocks(|s| s.publish("sample-flow", "2.1.0", "flow-state", 2));
        }
        if given.contains("ended") {
            send(&c, "end", &json!({"run_id": RUN})).await;
        }
        play(&c, "start", text(&case, "name"), &case).await;
    }

    let all = shared("messages");
    for case in cases("late-report") {
        let (given, name) = (text(&case, "given"), text(&case, "name"));
        let h = harness();
        let p = h.client("tenant-1", "seat-p").await;
        open(&p).await;
        if given.contains("another device") || name.contains("twice") {
            send(&p, "end", &json!({"run_id": RUN})).await;
        }
        if given.contains("completed") {
            send(&p, "report", &all["report"]["send"]).await;
            send(&p, "report", &all["report_last"]["send"]).await;
        }
        let other;
        let who = if given.contains("another person") {
            other = h.client("tenant-1", "seat-q").await;
            &other
        } else if given.contains("subscription") {
            other = lapsed(&p);
            &other
        } else if given.contains("computer key are new") {
            other = second_device(&p, "dev-new").await;
            &other
        } else {
            &p
        };
        let message = case["message"].as_str().unwrap_or("report");
        play(who, message, name, &case).await;
        if let Some(then) = case.get("then") {
            play(&p, "report", &format!("{name}, then"), then).await;
        }
    }
}

/// A block of a made-up flow for the reading of values and the counters. It
/// has only what the stand-in needs: the form's checker would refuse such a
/// flow, and nothing here says that it could be published.
fn made_up_block(id: &str, routes: Value, state: &Value) -> Value {
    let options: Vec<_> = routes.as_object().expect("routes").keys().collect();
    json!({"stage_id": id, "options": options, "state": state, "routes": routes,
           "inside": {"stages": [{"stage_id": "made_up"}]}})
}

/// The raw text of `state` and `inputs`: a doubled name or `1.0` is lost once
/// it is parsed. The two flows are made up for the reader: see
/// [`made_up_block`].
#[tokio::test]
async fn every_value_that_does_not_fit_is_refused() {
    let file = shared("state-values");
    let mut fields = file["fields"].clone();
    for (_, d) in fields.as_object_mut().expect("fields") {
        d["default"] = match d["type"].as_str().expect("type") {
            "bool" => json!(false),
            "word" => json!("none"),
            "number" => json!(0),
            _ => Value::Null,
        };
    }
    let block = |id: &str, next: Value, state: &Value| {
        let routes = json!({"ready": next, "stopped": {"end": "stopped"}});
        made_up_block(id, routes, state)
    };
    let h = harness();
    cell(&h).blocks(|s| {
        let last = block("second", json!({"end": "completed"}), &json!({}));
        let first = block("first", json!("next"), &fields);
        let plain = block("first", json!("next"), &json!({}));
        let flow = |first, inputs| {
            json!({"form_version": "4.0", "inputs": inputs, "stages": [first, last]})
        };
        s.publish_file("by-state", "1.0.0", flow(first, json!({})), 1);
        s.publish_file("by-inputs", "1.0.0", flow(plain, fields.clone()), 1);
    });
    let c = h.client("tenant-1", "seat-p").await;
    // An id has to be a run of this person that can be read.
    assert_eq!(send(&c, "start", &start()).await.status, StatusCode::OK);
    let q = h.client("tenant-1", "seat-q").await;
    let [theirs, damaged, nobodys] = [1, 2, 3].map(|n| format!("30000000-0000-4000-8000-{n:012}"));
    for (who, id) in [(&q, &theirs), (&c, &damaged)] {
        let mut m = start();
        m["run_id"] = json!(id);
        assert_eq!(send(who, "start", &m).await.status, StatusCode::OK);
    }
    cell(&h).blocks(|s| s.damaged.insert(damaged.clone()));
    let mut all = file["cases"].as_array().expect("cases").clone();
    for (name, id) in [
        ("somebody else's run", &theirs),
        ("a damaged run", &damaged),
        ("no run", &nobodys),
    ] {
        let state = format!(r#"{{"filed":true,"tracker":"there","tries":1,"child":"{id}"}}"#);
        all.push(json!({"name": name, "state": state, "refused": "invalid_state"}));
    }
    // `-0` is the whole number 0 in another writing; with a point or an
    // exponent it is no whole number.
    for (tries, refused) in [
        ("-0", None),
        ("-0.0", Some("invalid_state")),
        ("-0e0", Some("invalid_state")),
        ("0e-0", Some("invalid_state")),
    ] {
        let state = format!(r#"{{"filed":true,"tracker":"there","child":null,"tries": {tries}}}"#);
        all.push(json!({"name": tries, "state": state, "refused": refused}));
    }
    for (n, case) in all.iter().enumerate() {
        let (name, raw) = (text(case, "name"), text(case, "state"));
        let run = format!("00000000-0000-4000-8000-{n:012}");
        let begun = json!({"run_id": run, "computer": COMPUTER, "flow": "by-state", "inputs": {}});
        assert_eq!(send(&c, "start", &begun).await.status, StatusCode::OK);
        let head = format!(r#""computer":"{COMPUTER}","flow":"#);
        let report = format!(
            r#"{{"run_id":"{run}",{head}"by-state","version":"1.0.0","block":"first","number":1,"result":"ready","state":{raw}}}"#
        );
        let start = format!(
            r#"{{"run_id":"10000000-0000-4000-8000-{n:012}",{head}"by-inputs","inputs":{raw}}}"#
        );
        for (message, body) in [("report", report), ("start", start)] {
            let r = c.post_text(&path(message), &body).await;
            let want = match case["refused"].as_str() {
                None => json!({"status": 200}),
                Some(code) => json!({"status": 400, "code": code}),
            };
            right(&format!("{name}, {message}"), &r, &want);
            if name == "-0" {
                let hits = cell(&h).hits();
                let sent = &hits.last().expect("asked").body;
                let of = if message == "report" {
                    "state"
                } else {
                    "inputs"
                };
                assert_eq!(sent[of]["tries"].to_string(), "0", "{message}");
            }
        }
    }
    // The number of a report; and a text keeps its `-0`.
    for (from, to, code) in [
        (r#""number":1"#, r#""number":-0"#, "not_this_step"),
        (r#""number":1"#, r#""number":-0.0"#, "invalid_state"),
        ("sample-flow", "flow-0", "not_this_step"),
    ] {
        let body = look().to_string().replace(from, to);
        let r = c.post_text("/v1/runs/report", &body).await;
        assert_eq!(r.body, json!({ "code": code }), "{to}");
    }
    let hits = cell(&h).hits();
    assert_eq!(hits.last().expect("asked").body["flow"], "flow-0");
}

/// The stand-in counts as the form does: a way can set a counter back to 0.
/// The flow is made up: see [`made_up_block`].
#[tokio::test]
async fn a_way_can_set_a_counter_back() {
    let h = harness();
    let first = json!({
        "again": {"goto": "first", "loop": "rounds", "else": {"end": "completed"}},
        "anew": {"goto": "first", "reset": ["rounds"]},
        "stopped": {"end": "stopped"},
    });
    let last = json!({"done": {"end": "completed"}, "stopped": {"end": "stopped"}});
    let flow = json!({
        "form_version": "4.0", "inputs": {}, "settings": {"rounds": {"default": 1}},
        "loops": {"rounds": {"max": {"setting": "rounds"}}},
        "stages": [made_up_block("first", first, &json!({})),
                   made_up_block("last", last, &json!({}))],
    });
    cell(&h).blocks(|s| s.publish_file("by-rounds", "1.0.0", flow, 1));
    let c = h.client("tenant-1", "seat-p").await;
    let begun = json!({"run_id": RUN, "computer": COMPUTER, "flow": "by-rounds", "inputs": {}});
    assert_eq!(send(&c, "start", &begun).await.body["at_limit"], json!([]));
    let steps = [
        ("again", json!(["rounds"])),
        ("anew", json!([])),
        ("again", json!(["rounds"])),
        ("again", Value::Null),
    ];
    for (n, (result, at_limit)) in steps.into_iter().enumerate() {
        let m = json!({"run_id": RUN, "computer": COMPUTER, "flow": "by-rounds", "version": "1.0.0",
                       "block": "first", "number": n + 1, "result": result, "state": {}});
        let r = send(&c, "report", &m).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let got = r.body.get("at_limit").cloned().unwrap_or_default();
        assert_eq!(got, at_limit, "{n}: {result}");
    }
}

/// `first` is done in the cell and its answer still on the way, or both
/// arrive at the same time.
#[tokio::test]
async fn two_messages_at_once_end_as_one_after_the_other() {
    for case in cases("two-at-once") {
        for held in [true, false] {
            let name = format!("{}, held: {held}", text(&case, "name"));
            let h = harness();
            let c = h.client("tenant-1", "seat-p").await;
            for m in case["before"].as_array().expect("before") {
                send(&c, text(m, "message"), &m["send"]).await;
            }
            // The message itself, not the look-up before a start.
            cell(&h).aim(cell_path(text(&case["first"], "message")));
            let gate = held.then(|| cell(&h).hold_next_request());
            let first = async {
                let m = &case["first"];
                send(&c, text(m, "message"), &m["send"]).await
            };
            let others = async {
                if let Some(g) = &gate {
                    g.held().await;
                }
                let mut got = Vec::new();
                for m in case["meanwhile"].as_array().expect("meanwhile") {
                    got.push(send(&c, text(m, "message"), &m["send"]).await);
                }
                if let Some(g) = &gate {
                    g.open();
                }
                got
            };
            let (a, mut answers) = tokio::join!(first, others);
            answers.push(a);
            let now = send(&c, "where", &json!({"run_id": RUN})).await.body;
            let ends = case["at_the_end"].as_array().expect("ends");
            assert!(
                ends.iter().any(|w| {
                    let mut w = w.as_object().expect("end").iter();
                    w.all(|(k, v)| now.get(k).unwrap_or(&Value::Null) == v)
                }),
                "{name}: {} {}",
                now["block"],
                now["ended"]
            );
            let refused: Vec<_> = answers
                .iter()
                .filter(|r| r.status != StatusCode::OK)
                .map(|r| r.body["code"].clone())
                .collect();
            let want: Vec<_> = case.get("one_is_refused").cloned().into_iter().collect();
            assert_eq!(refused, want, "{name}");
            for r in answers.iter().filter(|r| r.status == StatusCode::OK) {
                assert!(
                    r.body["number"].as_i64() <= now["number"].as_i64(),
                    "{name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn two_people_at_once_get_the_answers_they_would_get_alone() {
    let file = shared("two-at-once");
    for case in file["two_people"].as_array().expect("cases") {
        for held in [true, false] {
            let name = format!("{}, held: {held}", text(case, "name"));
            let h = harness();
            let people = [
                ("p", h.client("tenant-1", "seat-p").await),
                ("q", h.client("tenant-1", "seat-q").await),
            ];
            let one = |m: Value| {
                let c = &people
                    .iter()
                    .find(|p| p.0 == m["person"])
                    .expect("person")
                    .1;
                async move {
                    if text(&m, "given").contains("subscription") {
                        send(&lapsed(c), text(&m, "message"), &m["send"]).await
                    } else {
                        send(c, text(&m, "message"), &m["send"]).await
                    }
                }
            };
            let check = |m: &Value, r: &Resp| {
                right(&name, r, &m["expect"]);
                if let Some(ids) = m["expect"].get("runs") {
                    assert_eq!(in_any_order(&ids_of(r)), in_any_order(ids), "{name}");
                }
            };
            for m in case["before"].as_array().expect("before") {
                one(m.clone()).await;
            }
            cell(&h).aim(cell_path(text(&case["first"], "message")));
            let gate = held.then(|| cell(&h).hold_next_request());
            let meanwhile = case["meanwhile"].as_array().expect("meanwhile");
            let others = async {
                if let Some(g) = &gate {
                    g.held().await;
                }
                for m in meanwhile {
                    check(m, &one(m.clone()).await);
                }
                if let Some(g) = &gate {
                    g.open();
                }
            };
            let (first, ()) = tokio::join!(one(case["first"].clone()), others);
            check(&case["first"], &first);
            for (person, ids) in case["open_at_the_end"].as_object().expect("ends") {
                let list = json!({"person": person, "message": "active",
                                  "send": {"blocks_v1": true, "computer": COMPUTER}});
                let got = ids_of(&one(list).await);
                assert_eq!(in_any_order(&got), in_any_order(ids), "{name}: {person}");
            }
        }
    }
}

/// The stand-in lists runs by their id, the shared cases by their start.
fn in_any_order(ids: &Value) -> std::collections::BTreeSet<&str> {
    let ids = ids.as_array().expect("ids");
    ids.iter().map(|x| x.as_str().expect("id")).collect()
}

fn ids_of(r: &Resp) -> Value {
    let runs = r.body["blocks_v1_runs"].as_array().expect("runs");
    runs.iter().map(|x| x["run_id"].clone()).collect()
}

/// The four messages and `copy`, each right.
fn messages() -> [(&'static str, Value); 5] {
    [
        ("start", start()),
        ("report", look()),
        ("where", json!({"run_id": RUN})),
        ("end", json!({"run_id": RUN})),
        ("copy", json!({"flow": "read-project"})),
    ]
}

#[tokio::test]
async fn a_message_is_read_strictly_and_never_reaches_the_cell_otherwise() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let before = cell(&h).hit_count();
    let refused = |name: String, r: Resp, code: &str| {
        right(&name, &r, &json!({"status": 400, "code": code}));
    };
    for (message, good) in messages() {
        let p = path(message);
        let fields = good.as_object().expect("object");
        for (field, value) in fields {
            let name = |what: &str| format!("{message}, {field}: {what}");
            let mut m = good.clone();
            m.as_object_mut().expect("object").remove(field);
            refused(name("missing"), c.post(&p, m).await, "invalid_state");
            let mut wrong = vec![json!(null), json!([]), json!(true), json!(1.5)];
            if !value.is_object() {
                wrong.push(json!({}));
            }
            if !value.is_string() {
                wrong.push(json!("1"));
            }
            if !value.is_number() {
                wrong.push(json!(1));
            }
            for w in wrong {
                let mut m = good.clone();
                m[field] = w.clone();
                refused(name(&w.to_string()), c.post(&p, m).await, "invalid_state");
            }
            // The same field twice, also with the same value.
            let body = good.to_string();
            let twice = format!(r#"{{"{field}":{value},{}"#, &body[1..]);
            refused(
                name("twice"),
                c.post_text(&p, &twice).await,
                "invalid_state",
            );
        }
        for id in ["run_id", "computer"] {
            if good.get(id).is_some() {
                for w in [RUN.to_uppercase(), format!("{RUN} "), RUN.replace('-', "")] {
                    let mut m = good.clone();
                    m[id] = json!(w);
                    refused(
                        format!("{message}, {id}"),
                        c.post(&p, m).await,
                        "invalid_state",
                    );
                }
            }
        }
        // Also what a step gets and shows: it stays on the computer.
        for field in ["title", "more", "sections", "areas"] {
            let mut more = good.clone();
            more[field] = json!(["x"]);
            let r = c.post(&p, more).await;
            refused(format!("{message}, {field}"), r, "unknown_field");
        }
        for (what, body) in [
            ("no json", "{".to_string()),
            ("nothing", String::new()),
            ("a list", format!("[{good}]")),
            ("null", "null".into()),
            ("something behind it", format!("{good} 1")),
            (
                "too big",
                format!(
                    "{good}{}",
                    " ".repeat(MAX_BODY_BYTES + 1 - good.to_string().len())
                ),
            ),
        ] {
            let r = c.post_text(&p, &body).await;
            refused(format!("{message}, {what}"), r, "invalid_state");
        }
        let r = h
            .send(
                Request::builder()
                    .method(Method::POST)
                    .uri(&p)
                    .header("authorization", format!("Bearer {}", c.bearer))
                    .header("content-type", "text/plain")
                    .header(DPOP_HEADER, c.proof("POST", &p))
                    .body(Body::from(good.to_string()))
                    .expect("req"),
            )
            .await;
        refused(format!("{message}, not sent as json"), r, "invalid_state");
    }
    for number in [
        "2147483648",
        "-2147483649",
        "1e2",
        "1000000000000000000000000",
    ] {
        let body = look()
            .to_string()
            .replace(r#""number":1"#, &format!(r#""number":{number}"#));
        let r = c.post_text("/v1/runs/report", &body).await;
        refused(format!("number {number}"), r, "invalid_state");
    }
    assert_eq!(cell(&h).hit_count(), before, "nothing reached the cell");
}

/// What can't be a name or a value by its form is blanked before it leaves
/// the gateway. The code and its place in the order stay the same.
#[tokio::test]
async fn free_text_never_reaches_the_cell() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let mut tried = 0;
    for (field, code) in [
        ("flow", "not_this_step"),
        ("version", "not_this_step"),
        ("block", "not_this_step"),
        ("result", "invalid_result"),
    ] {
        let mut m = shared("messages")["report"]["send"].clone();
        m[field] = json!("My private words");
        let r = send(&c, "report", &m).await;
        assert_eq!(r.body, json!({"code": code}), "{field}");
        tried += 1;
    }
    for (state, code) in [
        (
            json!({"My private words": 1, "Other private words": 2}),
            "unknown_field",
        ),
        (
            json!({"filed": "My private words", "file_tries": 1}),
            "invalid_state",
        ),
        (
            json!({"filed": {"My private words": 1}, "file_tries": 1}),
            "invalid_state",
        ),
        (
            json!({"filed": ["My private words"], "file_tries": 1}),
            "invalid_state",
        ),
    ] {
        let mut m = shared("messages")["report"]["send"].clone();
        m["state"] = state.clone();
        let r = send(&c, "report", &m).await;
        assert_eq!(r.body, json!({"code": code}), "{state}");
        // A wrong number still comes first.
        m["number"] = json!(9);
        let r = send(&c, "report", &m).await;
        assert_eq!(r.body, json!({"code": "not_this_step"}), "{state}");
        tried += 2;
    }
    let mut m = start();
    m["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    m["inputs"]["mode"] = json!("My private words");
    let r = send(&c, "start", &m).await;
    assert_eq!(r.body, json!({"code": "invalid_state"}));
    m["flow"] = json!("My private words");
    let r = send(&c, "start", &m).await;
    assert_eq!(r.body, json!({"code": "no_block_version"}));
    let hits = cell(&h).hits();
    // Each of the three starts looks first whether the run is there.
    assert_eq!(hits.len(), 2 + tried + 2 + 3, "they were asked");
    assert!(!format!("{hits:?}").contains("private words"));
}

/// The caller is who signed in, whatever the message says; the cell hears
/// whether they pay only where it matters.
#[tokio::test]
async fn the_cell_is_told_who_asks_and_whether_they_pay() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    send(&lapsed(&c), "where", &json!({"run_id": RUN})).await;
    let mut hits = cell(&h).hits();
    // Before a start the tenant's own cell is asked whether it has the run.
    let looked = hits.remove(0);
    let caller = |tier| json!({"tenant_id": "tenant-1", "seat_id": "seat-p", "seat_tier": tier, "pool": "desktop"});
    assert!(looked.path.ends_with("/runs/where"), "{}", looked.path);
    assert_eq!(looked.body, json!({"caller": caller("pro"), "run_id": RUN}));
    let mut want = start();
    want["caller"] = caller("pro");
    want["paid"] = json!(true);
    want["may_begin"] = json!(true);
    assert_eq!(hits[0].body, want);
    let mut want = look();
    want["caller"] = caller("pro");
    want["paid"] = json!(true);
    assert_eq!(hits[1].body, want);
    assert_eq!(
        hits[2].body,
        json!({"caller": caller("free"), "run_id": RUN})
    );
    // A start of a run that is there may begin nothing.
    send(&c, "start", &start()).await;
    let again = cell(&h).hits().last().expect("asked").body.clone();
    assert_eq!(
        (&again["paid"], &again["may_begin"]),
        (&json!(true), &json!(false))
    );
    // No name of the hop is a name of the message.
    for field in ["caller", "paid", "may_begin"] {
        let mut m = start();
        m[field] = json!(true);
        let r = send(&c, "start", &m).await;
        assert_eq!(r.body, json!({"code": "unknown_field"}), "{field}");
    }
}

#[tokio::test]
async fn an_answer_that_is_not_clear_lets_the_app_ask_again() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let messages: Vec<_> = messages().into_iter().take(4).collect();
    for (status, body) in [
        (400, json!({"error": "invalid_body"})),
        (400, json!({"error": "not_this_step"})),
        (400, json!({"error": "canary words"})),
        (403, json!({"error": "ENTITLEMENT.TAMMA_AI_REQUIRED"})),
        (403, json!({"error": "caller_tenant_mismatch"})),
        (404, json!({})),
        (404, json!({"error": "not_found"})),
        (404, json!({"code": "unknown_run"})),
        (
            409,
            json!({"error": "needs_newer_cell", "required_engine": 31}),
        ),
        (409, json!({"error": "unknown_run"})),
        (410, json!({"error": "unknown_run"})),
        (418, json!({"error": "unknown_run"})),
        (502, json!({"error": "unknown_run"})),
        (503, json!({"error": "instance_unavailable"})),
        (200, json!({})),
        (200, json!([])),
        (200, json!({"error": "unknown_run"})),
        // A refusal is one object with one field, a text.
        (404, json!({"error": "unknown_run", "run_id": RUN})),
        (404, json!({"error": "unknown_run", "code": "unknown_run"})),
        (404, json!({"error": ["unknown_run"]})),
        (404, json!({"error": {"unknown_run": null}})),
        (404, json!({"error": null})),
        (404, json!(["unknown_run"])),
        (404, json!([{"error": "unknown_run"}])),
        (404, json!("unknown_run")),
        // Only the plain 500 says that something can't be read.
        (500, json!({"error": "instance_unavailable"})),
        (500, json!({"error": "unknown_run"})),
        (500, json!({"error": null})),
        (500, json!({"code": "canary words"})),
        (500, json!([])),
        (500, json!(null)),
        (500, json!("canary words")),
    ] {
        for (message, m) in &messages {
            cell(&h).aim(cell_path(message));
            cell(&h).fail_next_with_body(status, body.clone());
            let r = send(&c, message, m).await;
            unclear(&format!("{message}, {status} {body}"), &r);
            assert!(!r.body.to_string().contains("canary"));
        }
    }
    for (message, m) in &messages {
        cell(&h).aim(cell_path(message));
        for (status, body) in [
            (404, r#"{"error":"unknown_run","error":"unknown_run"}"#),
            (404, r#"{"error":"not_found","error":"unknown_run"}"#),
            (404, r#"{"error":"unknown_run"} {}"#),
            (404, r#"{"error":"unknown_run""#),
            (404, " "),
            (500, "canary words"),
            (500, "{} {}"),
            (500, " "),
        ] {
            cell(&h).fail_next_with_text(status, body.into());
            let r = send(&c, message, m).await;
            unclear(&format!("{message}, {status} {body}"), &r);
        }
        // No body at all, or an empty object, however it is written.
        for body in ["", "{}", " {\n} "] {
            cell(&h).fail_next_with_text(500, body.into());
            cannot_read(message, &send(&c, message, m).await);
        }
        cell(&h).fail_next_with_text(404, r#" { "error" : "unknown_run" } "#.into());
        let r = send(&c, message, m).await;
        if *message == "start" {
            // Its cell has just said where the run is.
            unclear(message, &r);
        } else {
            right(message, &r, &json!({"status": 404, "code": "unknown_run"}));
        }
    }
    // A code of another message.
    for (message, status, code) in [
        ("start", 409, "not_this_step"),
        ("report", 404, "no_block_version"),
        ("where", 409, "other_computer"),
        ("end", 409, "not_built_yet"),
    ] {
        cell(&h).aim(cell_path(message));
        cell(&h).fail_next_with_error(status, code);
        let m = &messages.iter().find(|m| m.0 == message).expect("message").1;
        unclear(&format!("{message}, {code}"), &send(&c, message, m).await);
    }

    cell(&h).aim("");

    // Answers that look right and aren't.
    let good = send(&c, "where", &json!({"run_id": RUN})).await.body;
    let with = |k: &str, v: Value| {
        let mut a = good.clone();
        a[k] = v;
        a
    };
    let without = |k: &str| {
        let mut a = good.clone();
        a.as_object_mut().expect("object").remove(k);
        a
    };
    let mut wrong = vec![
        with("ended", json!("completed")),
        with("run_id", json!("00000000-0000-4000-8000-000000000002")),
        with("number", json!("2")),
        with("number", json!(0)),
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": "canary words"}),
        ),
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": [1]}),
        ),
        with("note", json!("canary words")),
        with("block", json!("another")),
        with("piece", json!(null)),
        with("version", json!("2.0")),
        with("number", json!(2_147_483_648_i64)),
        // No flow declares such a number.
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": -1}),
        ),
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": 2_147_483_648_i64}),
        ),
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": 1.0}),
        ),
        // `stopped` never ends a run as done, and what does is a result of
        // the block, named once.
        with("ends_as_done", json!(["filed", "stopped"])),
        with("ends_as_done", json!(["another"])),
        with("ends_as_done", json!(["filed", "filed"])),
        with("at_limit", json!(["rounds", "rounds"])),
        json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": 2,
               "state": good["state"]}),
        json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": 2, "state": {},
               "ended": "completed", "piece": 1}),
    ];
    for k in good.as_object().expect("object").keys() {
        wrong.push(without(k));
    }
    // The block has the fields every block has, each of its kind.
    let block = |k: &str, v: Option<Value>| {
        let mut d = good["definition"].clone();
        let d = d.as_object_mut().expect("object");
        match v {
            Some(v) => d.insert(k.into(), v),
            None => d.remove(k),
        };
        with("definition", json!(d))
    };
    wrong.push(with("definition", json!({"stage_id": good["block"]})));
    for k in ["stage_id", "options", "routes", "state", "inside"] {
        for v in [
            None,
            Some(json!(null)),
            Some(json!(7)),
            Some(json!("canary")),
        ] {
            wrong.push(block(k, v));
        }
    }
    let routes = &good["definition"]["routes"];
    for (k, v) in [
        ("options", json!({})),
        ("options", json!([])),
        ("options", json!(["filed", "stopped", "stopped"])),
        ("options", json!(["filed", "stopped", 7])),
        ("options", json!(["filed", "Canary words"])),
        ("routes", json!([])),
        ("routes", json!({"filed": routes["filed"]})),
        ("state", json!([])),
        ("state", json!({"filed": 7})),
        ("inside", json!([])),
        ("inside", json!({})),
        ("inside", json!({"stages": {}})),
        ("inside", json!({"stages": []})),
        ("inside", json!({"stages": ["x"]})),
    ] {
        wrong.push(block(k, Some(v)));
    }
    // What it can be.
    for right in [
        with("state", json!({"filed": true, "file_tries": 9})),
        // Whose the other one is, `where` doesn't say.
        with(
            "state",
            json!({"filed": false, "file_tries": 0, "made_up": i32::MAX}),
        ),
        with("ends_as_done", json!([])),
        block("title", Some(json!("Made up"))),
    ] {
        cell(&h).fail_next_with_body(200, right.clone());
        let r = send(&c, "where", &json!({"run_id": RUN})).await;
        assert_eq!((r.status, &r.body), (StatusCode::OK, &right));
    }
    for body in wrong {
        cell(&h).fail_next_with_body(200, body.clone());
        let r = send(&c, "where", &json!({"run_id": RUN})).await;
        unclear(&body.to_string(), &r);
    }
    let twice = good.to_string().replacen('{', r#"{"number":2,"#, 1);
    cell(&h).fail_next_with_text(200, twice);
    unclear(
        "a field twice",
        &send(&c, "where", &json!({"run_id": RUN})).await,
    );
    // Whatever was asked, another run is no answer to it.
    for (message, m) in &messages {
        cell(&h).aim(cell_path(message));
        let mut other = match *message {
            "end" => json!({"ended": "cancelled"}),
            _ => good.clone(),
        };
        other["run_id"] = json!("00000000-0000-4000-8000-000000000002");
        cell(&h).fail_next_with_body(200, other);
        unclear(message, &send(&c, message, m).await);
    }
    cell(&h).aim("");
    // An end that says more or less than the two fields.
    for body in [
        json!({"run_id": RUN}),
        json!({"run_id": RUN, "ended": null}),
        json!({"run_id": RUN, "ended": "Canary words"}),
        json!({"run_id": "00000000-0000-4000-8000-000000000002", "ended": "cancelled"}),
        json!({"run_id": RUN, "ended": "cancelled", "number": 2}),
        json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": 2, "state": {},
               "ended": "cancelled"}),
    ] {
        cell(&h).fail_next_with_body(200, body.clone());
        unclear(
            &body.to_string(),
            &send(&c, "end", &json!({"run_id": RUN})).await,
        );
    }
    // An end that didn't end, a report that didn't go on, another flow.
    cell(&h).fail_next_with_body(200, good.clone());
    unclear("end", &send(&c, "end", &json!({"run_id": RUN})).await);
    cell(&h).fail_next_with_body(200, good.clone());
    let report = shared("messages")["report"]["send"].clone();
    unclear("report", &send(&c, "report", &report).await);
    cell(&h).aim(cell_path("start"));
    cell(&h).fail_next_with_body(200, with("flow", json!("other-flow")));
    unclear("start", &send(&c, "start", &start()).await);
    // Nobody who doesn't pay gets a block.
    for (message, m) in &messages[..2] {
        cell(&h).aim(cell_path(message));
        cell(&h).fail_next_with_body(200, good.clone());
        unclear(message, &send(&lapsed(&c), message, m).await);
    }

    // The run is where it was, and the same message goes through.
    let r = send(&c, "report", &report).await;
    right(
        "after all of it",
        &r,
        &json!({"status": 200, "number": 3, "block": "link"}),
    );
}

/// The cell did it, and its answer got lost on the way.
#[tokio::test]
async fn a_lost_answer_is_given_again_and_the_run_moves_once() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    for (message, m, number) in [("start", start(), 1), ("report", look(), 2)] {
        cell(&h).aim(cell_path(message));
        cell(&h).lose_next_reply();
        unclear(message, &send(&c, message, &m).await);
        for _ in 0..2 {
            let r = send(&c, message, &m).await;
            right(message, &r, &json!({"status": 200, "number": number}));
        }
    }
    cell(&h).aim(cell_path("end"));
    cell(&h).lose_next_reply();
    unclear("end", &send(&c, "end", &json!({"run_id": RUN})).await);
    let r = send(&c, "end", &json!({"run_id": RUN})).await;
    right("end", &r, &json!({"status": 200, "ended": "cancelled"}));
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 1);
}

#[tokio::test]
async fn sixty_days_later_the_run_goes_on() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    h.advance(60 * 24 * 60 * 60 * 1000);
    let c = c.refreshed();
    let r = send(&c, "report", &shared("messages")["report"]["send"]).await;
    right(
        "report",
        &r,
        &json!({"status": 200, "number": 3, "block": "link"}),
    );
}

/// 500 and no code: the server guesses nothing, and says nothing that could
/// be taken for a refusal or for an end.
fn cannot_read(name: &str, r: &Resp) {
    assert_eq!(
        r.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{name}: {}",
        r.body
    );
    assert_eq!(r.body, json!({}), "{name}");
}

#[tokio::test]
async fn a_damaged_run_can_only_be_ended() {
    for on in [true, false] {
        let h = Harness::with(Options {
            blocks_v1: on,
            ..Options::default()
        });
        cell(&h).knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        let q = h.client("tenant-1", "seat-q").await;
        let mut begun = start();
        begun["paid"] = json!(true);
        begun["may_begin"] = json!(true);
        cell(&h).blocks(|s| {
            s.message("start", "tenant-1/seat-p", &begun);
            s.damaged.insert(RUN.into());
        });
        let kept = || cell(&h).blocks(|s| s.runs.clone());
        let before = kept();
        for (message, m) in messages().into_iter().take(3) {
            let asked = cell(&h).hit_count();
            cannot_read(message, &send(&c, message, &m).await);
            assert_eq!(cell(&h).hit_count(), asked + 1, "{message}: asked once");
        }
        for message in ["where", "end"] {
            let r = send(&q, message, &json!({"run_id": RUN})).await;
            right(
                "another person",
                &r,
                &json!({"status": 404, "code": "unknown_run"}),
            );
        }
        // Two people are named: it is nobody's.
        let unknown = json!({"status": 404, "code": "unknown_run"});
        also_names(&h, RUN, "seat-q");
        for who in [&c, &q] {
            for (message, m) in messages().into_iter().take(4).skip(usize::from(!on)) {
                right(message, &send(who, message, &m).await, &unknown);
            }
        }
        cell(&h).blocks(|s| s.two_people.clear());
        // Ended also without the subscription. It stays damaged, and a late
        // report is refused as before.
        for who in [&lapsed(&c), &c] {
            let r = send(who, "end", &json!({"run_id": RUN})).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            assert_eq!(r.body, json!({"run_id": RUN, "ended": "cancelled"}));
            for (message, m) in messages().into_iter().take(3) {
                cannot_read(message, &send(&c, message, &m).await);
            }
        }
        assert_eq!(kept(), before, "the end stands apart");
    }
}

/// A run id is free only if nothing stored names it. `where` says of such an
/// id that it is unknown; a start gets what the cell says to a start, never a
/// new run and never "you have to pay" for what is somebody else's.
#[tokio::test]
async fn an_id_that_something_names_is_not_free() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let q = h.client("tenant-1", "seat-q").await;
    open(&q).await;
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.knows_blocks(3);
    let first = cell(&h);
    let nobodys = "00000000-0000-4000-8000-000000000004";
    let start_with = |id: &str| {
        let mut m = start();
        m["run_id"] = json!(id);
        m
    };
    let unknown = json!({"status": 404, "code": "unknown_run"});
    let runs = || first.blocks(|s| s.runs.len()) + second.blocks(|s| s.runs.len());
    first.blocks(|s| s.nobodys.insert(nobodys.into()));
    // With one cell, and then with a second one that has a database of its
    // own.
    for cells in 1..=2 {
        if cells == 2 {
            let cell = second.registration();
            h.state.cells.seed_cell(&cell).expect("cell");
            // Whichever of the two the tenant would start on.
            let there = "00000000-0000-4000-8000-000000000005";
            second.blocks(|s| s.nobodys.insert(there.into()));
            let m = start_with(there);
            cannot_read("at the other", &send(&c, "start", &m).await);
        }
        for who in [&c, &lapsed(&c)] {
            right("start", &send(who, "start", &start()).await, &unknown);
            let m = start_with(nobodys);
            cannot_read("start", &send(who, "start", &m).await);
            let m = json!({"run_id": nobodys});
            for message in ["where", "end"] {
                right(message, &send(who, message, &m).await, &unknown);
            }
        }
        let mut m = look();
        m["run_id"] = json!(nobodys);
        cannot_read("report", &send(&c, "report", &m).await);
        assert_eq!(runs(), cells, "nothing begun");
        // An id that is free: only who pays begins a run.
        let free = start_with(&format!("00000000-0000-4000-8000-00000000001{cells}"));
        let not_paid = json!({"status": 403, "code": "ENTITLEMENT.TAMMA_AI_REQUIRED"});
        let r = send(&lapsed(&c), "start", &free).await;
        right("not paid", &r, &not_paid);
        assert_eq!(runs(), cells);
        let starts = || {
            let hits = first.hits().into_iter().chain(second.hits());
            let starts = hits.filter(|x| x.path.ends_with("/runs/start"));
            let (paid, asked): (Vec<_>, Vec<_>) = starts.partition(|x| x.body["paid"] == true);
            (asked.len(), paid.len())
        };
        let before = starts();
        let r = send(&c, "start", &free).await;
        right("paid", &r, &json!({"status": 200, "number": 1}));
        // The other cell is only asked; one cell gets the start itself.
        let after = starts();
        let more = (after.0 - before.0, after.1 - before.1);
        assert_eq!(more, (cells - 1, 1));
        assert_eq!(runs(), cells + 1);
        // What only asks may begin nothing.
        let hits = first.hits().into_iter().chain(second.hits());
        for x in hits.filter(|x| x.path.ends_with("/runs/start")) {
            assert_eq!(x.body["may_begin"], x.body["paid"]);
        }
    }
}

/// Another person's run, at every cell and with every message: it is
/// unknown, it isn't in their list, and nothing of it changes. Also for the
/// seat of the same name in another tenant.
#[tokio::test]
async fn another_persons_run_is_unknown_to_every_message_at_every_cell() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.knows_blocks(3);
    let more = second.registration();
    h.state.cells.seed_cell(&more).expect("cell");
    let theirs = [RUN, "00000000-0000-4000-8000-000000000002"];
    for (at, id) in [cell(&h), &second].into_iter().zip(theirs) {
        let mut begun = start();
        begun["run_id"] = json!(id);
        begun["paid"] = json!(true);
        begun["may_begin"] = json!(true);
        at.blocks(|s| s.message("start", "tenant-1/seat-p", &begun));
    }
    let kept = || [cell(&h), &second].map(|x| x.blocks(|s| s.runs.clone()));
    let before = kept();
    let unknown = json!({"status": 404, "code": "unknown_run"});
    for (tenant, seat) in [("tenant-1", "seat-q"), ("tenant-2", "seat-p")] {
        let other = h.client(tenant, seat).await;
        for who in [&other, &lapsed(&other)] {
            for id in theirs {
                for (message, mut m) in messages().into_iter().take(4) {
                    m["run_id"] = json!(id);
                    let r = send(who, message, &m).await;
                    right(&format!("{tenant}/{seat}, {message}, {id}"), &r, &unknown);
                    // The code and nothing else, whoever pays.
                    let raw = String::from_utf8_lossy(&r.raw);
                    assert_eq!(raw, r#"{"code":"unknown_run"}"#, "{message}");
                }
            }
            let list = json!({"blocks_v1": true, "computer": COMPUTER});
            assert_eq!(ids_of(&send(who, "active", &list).await), json!([]));
        }
    }
    assert_eq!(kept(), before);
    for id in theirs {
        let r = send(&c, "end", &json!({"run_id": id})).await;
        assert_eq!(r.body, json!({"run_id": id, "ended": "cancelled"}));
    }
}

/// The other cells are asked with a start that is never paid for. Whether
/// the flow is there, and what the message says, is looked at only after
/// the subscription: a cell that speaks of that has not answered this.
#[tokio::test]
async fn the_question_before_a_start_takes_only_what_can_be_its_answer() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.knows_blocks(3);
    let more = second.registration();
    h.state.cells.seed_cell(&more).expect("cell");
    // Which of the two the tenant starts on.
    assert_eq!(send(&c, "start", &start()).await.status, StatusCode::OK);
    let first = cell(&h);
    let (own, other) = match first.blocks(|s| s.runs.len()) {
        1 => (first, &second),
        _ => (&second, first),
    };
    other.aim(cell_path("start"));
    let paid = || {
        let hits = own.hits_on("/internal/brain/v1/runs/start");
        hits.iter().filter(|x| x.body["paid"] == true).count()
    };
    let not_paid = "ENTITLEMENT.TAMMA_AI_REQUIRED";
    let mut n = 0;
    let mut free = || {
        n += 1;
        let mut m = start();
        m["run_id"] = json!(format!("40000000-0000-4000-8000-{n:012}"));
        m
    };
    let begun = paid();
    for (status, code) in [
        (404, "no_block_version"),
        (409, "withdrawn"),
        (409, "other_way"),
        (409, "other_form_version"),
        (409, "not_built_yet"),
        (409, "run_id_taken"),
        (400, "unknown_field"),
        (400, "invalid_state"),
    ] {
        for who in [&c, &lapsed(&c)] {
            other.fail_next_with_error(status, code);
            unclear(code, &send(who, "start", &free()).await);
            // Nor is it an answer to a person who doesn't pay, about a run
            // that is there.
            own.aim(cell_path("start"));
            own.fail_next_with_error(status, code);
            unclear(code, &send(&lapsed(&c), "start", &start()).await);
            own.aim("");
        }
    }
    // Two codes, of which the last one would let the start go on.
    let twice = format!(r#"{{"error":"unknown_run","error":"{not_paid}"}}"#);
    other.fail_next_with_text(403, twice);
    unclear("two codes", &send(&c, "start", &free()).await);
    // What can come before the subscription is passed on.
    for (status, code) in [(404, "unknown_run"), (409, "other_computer")] {
        other.fail_next_with_error(status, code);
        let r = send(&c, "start", &free()).await;
        right(code, &r, &json!({"status": status, "code": code}));
    }
    other.fail_next_with(500);
    cannot_read("damaged", &send(&c, "start", &free()).await);
    assert_eq!(paid(), begun, "no start went out");
    assert_eq!(own.blocks(|s| s.runs.len()), 1);
    // Only this one lets it go on.
    other.fail_next_with_error(403, not_paid);
    let r = send(&c, "start", &free()).await;
    right(not_paid, &r, &json!({"status": 200, "number": 1}));
    assert_eq!(own.blocks(|s| s.runs.len()), 2);

    // The same for a report of a person who doesn't pay.
    own.aim(cell_path("report"));
    other.aim("");
    for (status, code) in [
        (409, "not_this_step"),
        (409, "already_answered"),
        (400, "invalid_result"),
        (400, "unknown_field"),
        (400, "invalid_state"),
        (409, "other_way"),
        (409, "other_form_version"),
        (409, "not_built_yet"),
    ] {
        own.fail_next_with_error(status, code);
        unclear(code, &send(&lapsed(&c), "report", &look()).await);
    }
}

/// An app repeats a start until it hears, for hours if need be. A run counts
/// once against the limit on them, whatever the cell says and however often.
#[tokio::test]
async fn a_repeated_start_counts_once() {
    let h = Harness::with(Options {
        anomaly: AnomalyConfig {
            max_run_starts: 4,
            ..AnomalyConfig::default()
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    let q = h.client("tenant-1", "seat-q").await;
    let theirs = "00000000-0000-4000-8000-000000000009";
    let with_id = |id: &str| {
        let mut m = start();
        m["run_id"] = json!(id);
        m
    };
    send(&q, "start", &with_id(theirs)).await;
    let c = h.client("tenant-1", "seat-p").await;
    // The run began, and every answer gets lost.
    cell(&h).aim(cell_path("start"));
    for _ in 0..10 {
        cell(&h).lose_next_reply();
        unclear("lost", &send(&c, "start", &start()).await);
    }
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 2);
    for _ in 0..10 {
        let r = send(&c, "start", &start()).await;
        right("repeated", &r, &json!({"status": 200, "number": 1}));
    }
    // Refused by the cell. The first is known there, the others could begin.
    let mut elsewhere = start();
    elsewhere["computer"] = json!(theirs);
    let mut unknown = with_id("00000000-0000-4000-8000-000000000002");
    unknown["flow"] = json!("no-such-flow");
    for (m, status, code) in [
        (elsewhere, 409, "other_computer"),
        (unknown, 404, "no_block_version"),
        (with_id(theirs), 404, "unknown_run"),
    ] {
        for _ in 0..5 {
            let r = send(&c, "start", &m).await;
            right(code, &r, &json!({"status": status, "code": code}));
        }
    }
    assert!(h.state.anomaly.check("tenant-1/seat-p", h.now()).is_ok());
    // That makes three: the run that began, and two that the cell refused.
    // The one too many is there, so its answer is too; what comes after it
    // has to wait.
    for n in 3..5 {
        let id = format!("00000000-0000-4000-8000-00000000000{n}");
        let r = send(&c, "start", &with_id(&id)).await;
        right("begun", &r, &json!({"status": 200, "number": 1}));
        let blocked = h.state.anomaly.check("tenant-1/seat-p", h.now());
        assert_eq!(blocked.is_err(), n == 4, "{n}");
    }
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 4);
    let r = send(&c, "where", &json!({"run_id": RUN})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert!(r.headers.contains_key("retry-after"));
}

/// A run counts when its start goes to the cell, so also if the app doesn't
/// wait for the answer. The same run counts once then too.
#[tokio::test]
async fn a_start_nobody_waits_for_counts() {
    let h = Harness::with(Options {
        anomaly: AnomalyConfig {
            max_run_starts: 2,
            ..AnomalyConfig::default()
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    cell(&h).aim(cell_path("start"));
    let c = h.client("tenant-1", "seat-p").await;
    let blocked = || h.state.anomaly.check("tenant-1/seat-p", h.now()).is_err();
    for (n, times) in [(1, 5), (2, 5), (3, 1)] {
        assert!(!blocked(), "{n}");
        let mut m = start();
        m["run_id"] = json!(format!("00000000-0000-4000-8000-00000000000{n}"));
        for _ in 0..times {
            // As if the run weren't there yet: the same start once more.
            cell(&h).blocks(|s| s.runs.clear());
            let gate = cell(&h).hold_next_request();
            tokio::select! {
                r = send(&c, "start", &m) => panic!("answered: {}", r.body),
                () = gate.held() => {}
            }
            gate.open();
        }
    }
    assert!(blocked());
    let r = send(&c, "where", &json!({"run_id": RUN})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
}

/// What the gateway refuses before a start goes to a cell doesn't count.
#[tokio::test]
async fn a_start_that_goes_to_no_cell_does_not_count() {
    let agent = ("user-agent", "tamma-desktop/0.1.86");
    for (name, switched_on, pays, headers, status) in [
        ("no subscription", true, false, vec![NEW_APP[0]], 403),
        ("too old", true, true, vec![NEW_APP[0], agent], 426),
        ("switched off", false, true, vec![NEW_APP[0]], 503),
    ] {
        let h = Harness::with(Options {
            anomaly: AnomalyConfig {
                max_run_starts: 1,
                ..AnomalyConfig::default()
            },
            min_desktop_version_start: Some(PlainVersion::new(0, 1, 87)),
            blocks_v1: switched_on,
            ..Options::default()
        });
        cell(&h).knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        let c = if pays { c } else { lapsed(&c) };
        for n in 1..6 {
            let mut m = start();
            m["run_id"] = json!(format!("00000000-0000-4000-8000-00000000000{n}"));
            let r = c.post_with_headers(&path("start"), m, &headers).await;
            assert_eq!(r.status, status, "{name}: {}", r.body);
        }
        // One is allowed, and it is still there.
        let count = |id| h.state.anomaly.record_run("tenant-1/seat-p", id, h.now());
        assert!(count("a").is_ok(), "{name}");
        assert!(count("b").is_err(), "{name}");
    }
}

/// Two equal starts at once both see that the run isn't there yet. One run
/// begins, and it counts once.
#[tokio::test]
async fn two_equal_starts_at_once_count_once() {
    let h = Harness::with(Options {
        anomaly: AnomalyConfig {
            max_run_starts: 1,
            ..AnomalyConfig::default()
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    // Both have looked before either of them begins.
    cell(&h).rendezvous(2);
    let m = start();
    let (a, b) = tokio::join!(send(&c, "start", &m), send(&c, "start", &m));
    for r in [a, b] {
        right("at once", &r, &json!({"status": 200, "number": 1}));
    }
    let starts = cell(&h).hits_on("/internal/brain/v1/runs/start").len();
    assert_eq!((starts, cell(&h).blocks(|s| s.runs.len())), (2, 1));
    let look = json!({"run_id": RUN});
    let r = send(&c, "where", &look).await;
    right("not blocked", &r, &json!({"status": 200, "number": 1}));
    // Another one is too many.
    let mut m = start();
    m["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    assert_eq!(send(&c, "start", &m).await.status, StatusCode::OK);
    let r = send(&c, "where", &look).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
}

/// Before a start the cell says where the run is. What it then says to the
/// start has to go with it: a run goes on, it never goes back.
#[tokio::test]
async fn a_start_that_contradicts_the_look_before_it_is_not_clear() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let at_1 = send(&c, "start", &start()).await.body;
    let at_2 = send(&c, "report", &look()).await.body;
    let at_3 = send(&c, "report", &shared("messages")["report"]["send"])
        .await
        .body;
    assert_eq!((&at_2["number"], &at_3["number"]), (&json!(2), &json!(3)));
    let with = |a: &Value, k: &str, v: Value| {
        let mut a = a.clone();
        a[k] = v;
        a
    };
    let over = |number: i64, ended: &str| {
        json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": number,
               "state": at_2["state"], "ended": ended})
    };
    let may_end = with(&at_2, "ends_as_done", json!(["filed"]));
    let goes_on = with(&at_2, "ends_as_done", json!([]));
    let mut brief = at_2.clone();
    brief["definition"]["inside"]["stages"][0]["brief"] = json!("Another one");
    let mut route = at_2.clone();
    route["definition"]["routes"]["filed"] = json!({"end": "completed"});
    let moved = |ended: &str| with(&over(2, ended), "state", at_3["state"].clone());
    assert_ne!(at_2["state"], at_3["state"]);
    let mut elsewhere = with(&at_2, "block", json!("elsewhere"));
    elsewhere["definition"]["stage_id"] = json!("elsewhere");
    let state = json!({"tracker": "none", "filed": false, "file_tries": 0});
    // Another block of the same version, with something of the same name.
    let has = |a: &Value, k: &str, v: &str| {
        let mut a = a.clone();
        a[k]["same"] = json!({ "made_up": v });
        a
    };
    let named = |a: &Value, less: bool| {
        let mut a = a.clone();
        let state = a["state"].as_object_mut().expect("state");
        match less {
            true => state.remove("tracker"),
            false => state.insert("another".into(), json!(1)),
        };
        a
    };
    for k in ["parts", "settings", "texts"] {
        for (v, clear) in [("one", true), ("another", false)] {
            cell(&h).fail_next_with_text(200, has(&at_2, k, "one").to_string());
            cell(&h).answer_after(200, has(&at_3, k, v));
            let r = send(&c, "start", &start()).await;
            match clear {
                true => assert_eq!(r.status, StatusCode::OK, "{k}: {}", r.body),
                false => unclear(k, &r),
            }
        }
    }
    // What `where` said, what the start says, and whether both can be true.
    for (name, before, after, right) in [
        ("the same", &at_2, at_2.clone(), true),
        (
            "other parts of the app, later",
            &at_2,
            with(&at_3, "app_parts", json!({})),
            false,
        ),
        ("a value less, later", &at_2, named(&at_3, true), false),
        ("a value more, later", &at_2, named(&at_3, false), false),
        (
            "a value less, over",
            &may_end,
            named(&over(2, "completed"), true),
            false,
        ),
        (
            "a value less, over later",
            &at_2,
            named(&over(3, "completed"), true),
            false,
        ),
        ("gone on", &at_2, at_3.clone(), true),
        ("ended", &may_end, over(2, "completed"), true),
        ("ended with values", &may_end, moved("completed"), true),
        ("no end of the block", &goes_on, over(2, "completed"), false),
        ("stopped", &goes_on, over(2, "stopped"), true),
        ("cancelled", &goes_on, over(2, "cancelled"), true),
        // A way of any result can end it as `stopped`, with its values.
        ("stopped with values", &goes_on, moved("stopped"), true),
        (
            "stopped with another block's value",
            &may_end,
            {
                let mut a = moved("stopped");
                a["state"]["tracker"] = json!("none");
                a
            },
            false,
        ),
        ("cancelled with values", &may_end, moved("cancelled"), false),
        ("another brief", &at_2, brief, false),
        ("another route", &at_2, route, false),
        ("other ends", &may_end, goes_on.clone(), false),
        (
            "at the limit",
            &with(&at_2, "at_limit", json!([])),
            with(&at_2, "at_limit", json!(["rounds"])),
            false,
        ),
        (
            "another piece",
            &at_2,
            with(&at_2, "piece", json!(9)),
            false,
        ),
        (
            "another piece, later",
            &at_2,
            with(&at_3, "piece", json!(9)),
            false,
        ),
        (
            "another form",
            &at_2,
            with(&at_2, "form_version", json!("4.1")),
            false,
        ),
        (
            "another form, later",
            &at_2,
            with(&at_3, "form_version", json!("4.1")),
            false,
        ),
        (
            "over with other values",
            &over(2, "completed"),
            moved("completed"),
            false,
        ),
        ("gone on and ended", &at_2, over(3, "completed"), true),
        (
            "still over",
            &over(3, "completed"),
            over(3, "completed"),
            true,
        ),
        ("gone back", &at_2, at_1.clone(), false),
        ("gone back and ended", &at_2, over(1, "completed"), false),
        (
            "another version",
            &at_2,
            with(&at_3, "version", json!("2.1.0")),
            false,
        ),
        ("another state", &at_2, with(&at_2, "state", state), false),
        ("another block", &at_2, elsewhere, false),
        ("open again", &over(2, "completed"), at_2.clone(), false),
        (
            "open again, later",
            &over(2, "completed"),
            at_3.clone(),
            false,
        ),
        (
            "another end",
            &over(3, "completed"),
            over(3, "cancelled"),
            false,
        ),
        (
            "another number",
            &over(2, "completed"),
            over(3, "completed"),
            false,
        ),
        (
            "another flow before",
            &with(&at_2, "flow", json!("other-flow")),
            at_2.clone(),
            false,
        ),
        (
            "another flow before, later",
            &with(&at_2, "flow", json!("other-flow")),
            at_3.clone(),
            false,
        ),
    ] {
        cell(&h).aim("");
        cell(&h).fail_next_with_text(200, before.to_string());
        cell(&h).answer_after(200, after.clone());
        let r = send(&c, "start", &start()).await;
        if right {
            assert_eq!((r.status, &r.body), (StatusCode::OK, &after), "{name}");
        } else {
            unclear(name, &r);
        }
    }
    // The order of the names says nothing.
    let names: Vec<_> = at_2.as_object().expect("object").iter().collect();
    let turned: Vec<_> = names
        .iter()
        .rev()
        .map(|(k, v)| format!("{k:?}:{v}"))
        .collect();
    let turned = format!("{{{}}}", turned.join(","));
    assert_ne!(turned, at_2.to_string());
    cell(&h).fail_next_with_text(200, turned);
    cell(&h).answer_after(200, at_2.clone());
    let r = send(&c, "start", &start()).await;
    assert_eq!((r.status, &r.body), (StatusCode::OK, &at_2));
    // Only a new run hears these, and this one is there.
    cell(&h).aim(cell_path("start"));
    for (status, code) in [
        (404, "no_block_version"),
        (404, "unknown_run"),
        (409, "withdrawn"),
        (409, "not_built_yet"),
        (409, "other_form_version"),
        (409, "other_way"),
        (400, "unknown_field"),
        (400, "invalid_state"),
    ] {
        cell(&h).fail_next_with_error(status, code);
        unclear(code, &send(&c, "start", &start()).await);
    }
    for (status, code) in [(409, "other_computer"), (409, "run_id_taken")] {
        cell(&h).fail_next_with_error(status, code);
        let r = send(&c, "start", &start()).await;
        right(code, &r, &json!({"status": status, "code": code}));
    }
    cell(&h).fail_next_with(500);
    cannot_read("damaged since", &send(&c, "start", &start()).await);
    // It is there, and its block can't be handed out.
    cell(&h).aim("");
    for code in ["other_form_version", "not_built_yet", "other_way"] {
        let refused = json!({ "error": code }).to_string();
        for (status, after, clear) in [
            (409, json!({ "error": code }), true),
            (409, json!({"error": "other_computer"}), true),
            // A run of the other way never becomes one of this.
            (200, over(2, "cancelled"), code != "other_way"),
            (409, json!({"error": "run_id_taken"}), true),
            (404, json!({"error": "no_block_version"}), false),
            (409, json!({"error": "withdrawn"}), false),
            (200, at_2.clone(), false),
        ] {
            cell(&h).fail_next_with_text(409, refused.clone());
            cell(&h).answer_after(status, after.clone());
            let r = send(&c, "start", &start()).await;
            if clear {
                assert_eq!(r.status.as_u16(), status, "{code} {after}: {}", r.body);
            } else {
                unclear(&format!("{code} {after}"), &r);
            }
        }
    }
}

/// No block was ever handed out with such a number, and `stopped` only ends
/// a run: an answer that says otherwise is none.
#[tokio::test]
async fn a_report_that_cannot_have_been_taken_is_not_answered_with_a_block() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let good = send(&c, "where", &json!({"run_id": RUN})).await.body;
    let over = json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": 2,
                      "state": good["state"], "ended": "completed"});
    for number in [0, -1, i64::from(i32::MIN)] {
        let mut m = look();
        m["number"] = json!(number);
        for body in [&good, &over] {
            cell(&h).fail_next_with_body(200, body.clone());
            unclear(&number.to_string(), &send(&c, "report", &m).await);
        }
        // The cell's own refusal is passed on as before.
        let r = send(&c, "report", &m).await;
        right(
            "refused",
            &r,
            &json!({"status": 409, "code": "not_this_step"}),
        );
    }
    let mut m = look();
    m["result"] = json!("stopped");
    m["state"] = json!({});
    cell(&h).fail_next_with_body(200, good.clone());
    unclear("stopped", &send(&c, "report", &m).await);
    // It ends the run where it is, if a person hasn't done that before.
    for (number, ended, clear) in [
        (1, "stopped", true),
        (1, "cancelled", true),
        (1, "completed", false),
        (2, "stopped", false),
        (2, "cancelled", false),
        (2, "completed", false),
    ] {
        let mut body = over.clone();
        body["number"] = json!(number);
        body["ended"] = json!(ended);
        cell(&h).fail_next_with_body(200, body);
        let r = send(&c, "report", &m).await;
        let name = format!("stopped, {number} {ended}");
        match clear {
            true => right(&name, &r, &json!({"status": 200, "ended": ended})),
            false => unclear(&name, &r),
        }
    }
    // And it has no values.
    let mut told = m.clone();
    told["state"] = json!({"tracker": good["state"]["tracker"]});
    let mut body = over.clone();
    body["number"] = json!(1);
    body["ended"] = json!("stopped");
    cell(&h).fail_next_with_body(200, body);
    unclear("stopped with values", &send(&c, "report", &told).await);
    // The next block comes with the values that were reported; what comes
    // later can have changed them.
    let with = |number: i64, tracker: Option<Value>| {
        let mut a = good.clone();
        a["number"] = json!(number);
        let state = a["state"].as_object_mut().expect("state");
        state.remove("tracker");
        state.extend(tracker.map(|v| ("tracker".to_string(), v)));
        a
    };
    for (number, tracker, clear) in [
        (2, Some(json!("there")), true),
        (2, Some(json!("none")), false),
        (2, Some(json!(true)), false),
        (2, None, false),
        (3, Some(json!("none")), true),
        (3, None, false),
    ] {
        let body = with(number, tracker.clone());
        cell(&h).fail_next_with_body(200, body.clone());
        let r = send(&c, "report", &look()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &body)),
            false => unclear(&format!("{number} {tracker:?}"), &r),
        }
    }
    // A person who ends the run changes none of them.
    for (number, tracker, clear) in [
        (1, "none", true),
        (2, "there", true),
        (2, "none", false),
        (3, "none", true),
    ] {
        let mut body = over.clone();
        body["number"] = json!(number);
        body["ended"] = json!("cancelled");
        body["state"]["tracker"] = json!(tracker);
        cell(&h).fail_next_with_body(200, body);
        let r = send(&c, "report", &look()).await;
        match clear {
            true => right(
                "cancelled",
                &r,
                &json!({"status": 200, "ended": "cancelled"}),
            ),
            false => unclear("cancelled", &r),
        }
    }
    // Nor was it over before the block that was reported.
    let m = shared("messages")["report"]["send"].clone();
    let told = |k: &str, v: Value| {
        let mut state = good["state"].clone();
        state["filed"] = json!(true);
        state["file_tries"] = json!(1);
        state[k] = v;
        state
    };
    let all = told("filed", json!(true));
    let mut less = all.clone();
    less.as_object_mut().expect("state").remove("filed");
    // Over with this report, it has the reported values; later they can have
    // changed, but each is there. A person's end can have come before it.
    for (number, ended, state, clear) in [
        (1, "completed", all.clone(), false),
        (2, "completed", all.clone(), true),
        (2, "completed", good["state"].clone(), false),
        (2, "completed", told("filed", json!(false)), false),
        (2, "completed", told("file_tries", json!(true)), false),
        (2, "completed", less.clone(), false),
        // A way of another result can end it as `stopped`, with the values.
        (2, "stopped", all, true),
        (2, "stopped", good["state"].clone(), false),
        (2, "cancelled", good["state"].clone(), true),
        (3, "completed", good["state"].clone(), true),
        (3, "completed", less.clone(), false),
        (3, "stopped", good["state"].clone(), true),
        (3, "stopped", less, false),
    ] {
        let mut body = over.clone();
        body["number"] = json!(number);
        body["ended"] = json!(ended);
        body["state"] = state.clone();
        cell(&h).fail_next_with_body(200, body);
        let r = send(&c, "report", &m).await;
        match clear {
            true => right(ended, &r, &json!({"status": 200, "ended": ended})),
            false => unclear(&format!("{number} {ended} {state}"), &r),
        }
    }
    // The real ones, with a last block that has a value.
    for (first, code) in [("good", None), ("not_good", Some("already_answered"))] {
        let mut flow = shared("flow-outer-limit");
        flow["stages"][1]["state"] = json!({"checked": {"type": "bool", "default": false}});
        let h = harness();
        cell(&h).blocks(|s| s.publish_file("sample-last", "1.0.0", flow, 1));
        let c = h.client("tenant-1", "seat-p").await;
        play_outer(&c, "sample-last", &["written"]).await;
        let last = |checked: bool, result: &str| {
            let mut m = outer("sample-last", 2, "check", result);
            m["state"] = json!({ "checked": checked });
            m
        };
        let r = send(&c, "report", &last(true, first)).await;
        assert_eq!(
            (r.status, &r.body["state"]["checked"]),
            (StatusCode::OK, &json!(true))
        );
        let again = send(&c, "report", &last(true, "good")).await;
        match code {
            None => assert_eq!(
                (r.body["ended"].as_str(), &again.body),
                (Some("completed"), &r.body)
            ),
            Some(code) => right(code, &again, &json!({"status": 409, "code": code})),
        }
        let other = send(&c, "report", &last(false, first)).await;
        right(
            "not alike",
            &other,
            &json!({"status": 409, "code": "already_answered"}),
        );
    }
    assert_eq!(m["state"]["file_tries"], json!(1));
    for (value, clear) in [(json!(1), true), (json!(true), false), (json!(2), false)] {
        let mut body = good.clone();
        body["number"] = json!(3);
        body["state"]["filed"] = m["state"]["filed"].clone();
        body["state"]["file_tries"] = value.clone();
        cell(&h).fail_next_with_body(200, body);
        let r = send(&c, "report", &m).await;
        match clear {
            true => assert_eq!(r.status, StatusCode::OK, "{}", r.body),
            false => unclear(&value.to_string(), &r),
        }
    }
}

/// A report in `flow-outer-limit`.
fn outer(flow: &str, number: i64, block: &str, result: &str) -> Value {
    json!({"run_id": RUN, "computer": COMPUTER, "flow": flow, "version": "1.0.0",
           "block": block, "number": number, "result": result, "state": {}})
}

fn start_of(flow: &str) -> Value {
    json!({"run_id": RUN, "computer": COMPUTER, "flow": flow, "inputs": {}})
}

/// Starts it and reports `results`, one after the other. The last answer.
async fn play_outer(c: &Client<'_>, flow: &str, results: &[&str]) -> Value {
    let r = send(c, "start", &start_of(flow)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mut at = r.body;
    for result in results {
        let (number, block) = (at["number"].as_i64(), at["block"].as_str());
        let m = outer(flow, number.expect("number"), block.expect("block"), result);
        let r = send(c, "report", &m).await;
        assert_eq!(r.status, StatusCode::OK, "{result}: {}", r.body);
        at = r.body;
    }
    at
}

/// A block that comes up again is the same block. Its number, the state and
/// the counters at their limit can be others.
#[tokio::test]
async fn a_block_that_comes_up_again_is_the_same_one() {
    let round = ["written", "not_good"];
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let first = play_outer(&c, "outer-limit", &[]).await;
    // It really comes up again between the look and the start.
    cell(&h).aim(cell_path("where"));
    let gate = cell(&h).hold_next_request();
    let again = start_of("outer-limit");
    let (r, third) = tokio::join!(send(&c, "start", &again), async {
        gate.held().await;
        send(&c, "report", &outer("outer-limit", 1, "write", "written")).await;
        let r = send(&c, "report", &outer("outer-limit", 2, "check", "not_good")).await;
        gate.open();
        r.body
    });
    assert_eq!((r.status, &r.body), (StatusCode::OK, &third));
    assert_eq!(
        (&third["number"], &third["block"]),
        (&json!(3), &json!("write"))
    );
    assert_eq!(third["definition"], first["definition"]);
    cell(&h).aim("");
    let changed = |k: &str, v: Value| {
        let mut a = third.clone();
        a[k] = v;
        a
    };
    // All that it needs, and one more.
    let more = |k: &str| {
        let mut a = third.clone();
        a[k]["made_up"] = json!({});
        a
    };
    let mut brief = third.clone();
    brief["definition"]["inside"]["stages"][0]["brief"] = json!("Another one");
    for (name, after) in [
        ("brief", brief),
        ("parts", more("parts")),
        ("settings", more("settings")),
        ("texts", more("texts")),
        (
            "app parts",
            changed("app_parts", json!({"made_up": "none"})),
        ),
        ("ends", changed("ends_as_done", json!(["written"]))),
    ] {
        assert_ne!(after, third, "{name}");
        cell(&h).fail_next_with_text(200, first.to_string());
        cell(&h).answer_after(200, after);
        unclear(name, &send(&c, "start", &again).await);
    }

    // The counter is used up when the block comes up for the last time.
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let second = play_outer(&c, "outer-limit", &["written"]).await;
    let mut last = second.clone();
    for _ in 0..3 {
        for (k, result) in round.iter().rev().enumerate() {
            let (number, block) = (last["number"].as_i64(), ["check", "write"][k]);
            let m = outer("outer-limit", number.expect("number"), block, result);
            last = send(&c, "report", &m).await.body;
        }
    }
    assert_eq!(
        (&second["at_limit"], &last["at_limit"]),
        (&json!([]), &json!(["rounds"]))
    );
    assert_eq!(
        (&last["number"], &last["block"]),
        (&json!(8), &json!("check"))
    );
    cell(&h).fail_next_with_text(200, second.to_string());
    let r = send(&c, "start", &again).await;
    assert_eq!((r.status, &r.body), (StatusCode::OK, &last));
}

/// Two reports came between the look and the start: one of the first block,
/// one more. So all that is not the first one's was changed by one block; if
/// that is the block handed out, it is all its own.
#[tokio::test]
async fn two_numbers_on_one_other_block_has_reported() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let mut before = send(&c, "start", &start()).await.body;
    let mut open = send(&c, "report", &look()).await.body;
    // `tracker` is the first block's, `filed` and `file_tries` are those of
    // the one handed out, and whose this one is nobody says.
    before["state"]["other"] = json!(0);
    open["state"]["other"] = json!(0);
    let mut over = json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0"});
    over["ended"] = json!("completed");
    let mut cancelled = over.clone();
    cancelled["ended"] = json!("cancelled");
    let own = json!({"filed": true, "file_tries": 1});
    let other = json!({"other": 1});
    let both = json!({"filed": true, "other": 1});
    let none = json!({});
    for (name, after, number, values, clear) in [
        ("the first alone", &open, 3, &none, true),
        ("the one handed out", &open, 3, &own, true),
        ("one nobody knows", &open, 3, &other, true),
        ("two of them", &open, 3, &both, false),
        ("two of them, later", &open, 4, &both, true),
        // Which block the second one was, nobody says.
        ("cancelled", &cancelled, 3, &both, true),
        // One report more.
        ("over", &over, 3, &both, true),
        ("over, one number on", &over, 2, &both, true),
        ("cancelled, one number on", &cancelled, 2, &both, false),
    ] {
        let mut after = after.clone();
        after["number"] = json!(number);
        after["state"] = open["state"].clone();
        for (k, v) in values.as_object().expect("object") {
            after["state"][k] = v.clone();
        }
        cell(&h).fail_next_with_text(200, before.to_string());
        cell(&h).answer_after(200, after.clone());
        let r = send(&c, "start", &start()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after), "{name}"),
            false => unclear(name, &r),
        }
    }
}

/// `stopped` only ends a run. So a block that has no other result never lets
/// it go on: after it, or, if it is open now, before.
#[tokio::test]
async fn a_block_with_only_stopped_never_goes_on() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let first = send(&c, "start", &start()).await.body;
    let second = send(&c, "report", &look()).await.body;
    let only = |a: &Value| {
        let mut a = a.clone();
        a["definition"]["options"] = json!([ENDS]);
        a["definition"]["routes"] = json!({ENDS: {"end": ENDS}});
        a["ends_as_done"] = json!([]);
        a
    };
    // As if it stood at number 2, with the state of the first block's report.
    let finish = only(&second);
    let mut plan = first.clone();
    plan["state"] = second["state"].clone();
    let at = |a: &Value, number: i64, more: Value| {
        let mut a = a.clone();
        a["number"] = json!(number);
        for (k, v) in more.as_object().expect("object") {
            a["state"][k] = v.clone();
        }
        a
    };
    let over = |ended: &str, number: i64, more: Value| {
        let a = json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0",
                       "state": second["state"], "ended": ended});
        at(&a, number, more)
    };
    let none = json!({});
    let own = json!({"filed": true});
    let theirs = json!({"tracker": "none"});
    let also = |a: &Value| {
        let mut a = a.clone();
        a["state"]["other"] = json!(0);
        a
    };
    let mut cases = vec![
        ("as it was", &finish, finish.clone(), true),
        ("stopped", &finish, over(ENDS, 2, none.clone()), true),
        (
            "cancelled",
            &finish,
            over("cancelled", 2, none.clone()),
            true,
        ),
        (
            "stopped, with a value",
            &finish,
            over(ENDS, 2, own.clone()),
            false,
        ),
        (
            "completed",
            &finish,
            over("completed", 2, none.clone()),
            false,
        ),
        // And the same if it is the first block that has only `stopped`.
        ("open now", &plan, at(&finish, 3, none.clone()), true),
        (
            "open now, after a report",
            &plan,
            at(&finish, 3, theirs.clone()),
            true,
        ),
        (
            "open now, with a value",
            &plan,
            at(&finish, 3, own.clone()),
            false,
        ),
        ("two on", &plan, at(&finish, 3, none.clone()), true),
        (
            "two on, with a value",
            &plan,
            at(&finish, 3, own.clone()),
            false,
        ),
        ("further on", &plan, at(&finish, 5, theirs.clone()), true),
        (
            "further on, with a value",
            &plan,
            at(&finish, 5, own.clone()),
            false,
        ),
        // With another result it can have reported.
        (
            "two on, another result",
            &plan,
            at(&second, 3, own.clone()),
            true,
        ),
        (
            "further on, another result",
            &plan,
            at(&second, 5, own.clone()),
            true,
        ),
    ];
    for number in [3, 4, 5] {
        cases.push(("gone on", &finish, at(&plan, number, none.clone()), false));
        cases.push((
            "come back",
            &finish,
            at(&finish, number, none.clone()),
            false,
        ));
        for ended in [ENDS, "cancelled", "completed"] {
            cases.push((
                "over later",
                &finish,
                over(ended, number, none.clone()),
                false,
            ));
        }
    }
    for (name, before, after, clear) in cases {
        cell(&h).fail_next_with_text(200, before.to_string());
        cell(&h).answer_after(200, after.clone());
        let r = send(&c, "start", &start()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after), "{name}"),
            false => unclear(name, &r),
        }
    }
    // A field nobody here knows is another block's.
    let mut after = also(&at(&finish, 4, none));
    after["state"]["other"] = json!(1);
    cell(&h).fail_next_with_text(200, also(&plan).to_string());
    cell(&h).answer_after(200, after.clone());
    let r = send(&c, "start", &start()).await;
    assert_eq!((r.status, &r.body), (StatusCode::OK, &after));
}

/// Every block has `stopped`, and none has the word for a person's end.
#[tokio::test]
async fn a_block_has_stopped_and_not_the_servers_own_word() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let ask = json!({"run_id": RUN});
    let good = send(&c, "where", &ask).await.body;
    for (options, form, clear) in [
        (json!(["filed", ENDS]), "4.0", true),
        (json!(["filed"]), "4.0", false),
        (json!(["filed", ENDS, "cancelled"]), "4.0", false),
        // A later form can have other words.
        (json!(["filed"]), "4.1", true),
    ] {
        let mut a = good.clone();
        let names = options.as_array().expect("options").iter();
        let routes: serde_json::Map<_, _> = names
            .map(|o| (o.as_str().expect("word").into(), json!("next")))
            .collect();
        a["definition"]["options"] = options.clone();
        a["definition"]["routes"] = routes.into();
        a["form_version"] = json!(form);
        cell(&h).fail_next_with_text(200, a.to_string());
        let r = send(&c, "where", &ask).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &a), "{options}"),
            false => unclear(&options.to_string(), &r),
        }
    }
    // Nor was a report with it taken. The run can only have been ended before.
    let mut m = look();
    m["result"] = json!("cancelled");
    let over = |ended: &str, number: i64| {
        json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "number": number,
               "state": good["state"], "ended": ended})
    };
    for (after, clear) in [
        (good.clone(), false),
        (over("completed", 1), false),
        (over(ENDS, 1), false),
        (over("cancelled", 2), false),
        (over("cancelled", 1), true),
    ] {
        cell(&h).fail_next_with_text(200, after.to_string());
        let r = send(&c, "report", &m).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after)),
            false => unclear(&after.to_string(), &r),
        }
    }
}

/// The parts, settings and texts that the app needs for its block come with
/// it. An answer that names one and doesn't bring it is none.
#[tokio::test]
async fn what_a_block_names_comes_with_it() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let ask = json!({"run_id": RUN});
    let good = send(&c, "where", &ask).await.body;
    let inside = |step: Value| {
        let mut a = good.clone();
        let stages = a["definition"]["inside"]["stages"].as_array_mut();
        stages.expect("stages").push(step);
        a
    };
    let of_app = |part: &str| {
        let mut a = good.clone();
        a["app_parts"]["on_failed"] = json!(part);
        a
    };
    let in_part = |step: Value| {
        let mut a = good.clone();
        a["parts"]["outer"] = json!({ "stages": [step] });
        a
    };
    let mut cases = vec![(of_app("made_up"), Some("parts"))];
    for (key, comes) in [
        ("part", "parts"),
        ("on_failed", "parts"),
        ("setting", "settings"),
        ("question", "texts"),
    ] {
        let step = json!({ "deeper": [{ key: "made_up" }] });
        cases.push((inside(step.clone()), Some(comes)));
        cases.push((in_part(step), Some(comes)));
        // Here the names are words of the flow.
        for k in ["routes", "means", "words", "lines"] {
            cases.push((inside(json!({ k: { key: "made_up" } })), None));
        }
        // What a later form means by it, nobody here knows.
        let mut newer = inside(json!({ key: "made_up" }));
        newer["form_version"] = json!("4.1");
        cases.push((newer, None));
    }
    // The form's own words.
    for word in ["beside", "none"] {
        cases.push((of_app(word), None));
        cases.push((inside(json!({ "on_failed": word })), None));
    }
    let mut newer = of_app("made_up");
    newer["form_version"] = json!("4.1");
    cases.push((newer, Some("parts")));
    for (body, needs) in cases {
        cell(&h).fail_next_with_body(200, body.clone());
        let r = send(&c, "where", &ask).await;
        let Some(comes) = needs else {
            assert_eq!((r.status, &r.body), (StatusCode::OK, &body));
            continue;
        };
        unclear(&body.to_string(), &r);
        let mut whole = body;
        whole[comes]["made_up"] = json!({});
        cell(&h).fail_next_with_body(200, whole.clone());
        let r = send(&c, "where", &ask).await;
        assert_eq!((r.status, &r.body), (StatusCode::OK, &whole));
    }
}

/// Only the block that declares a field reports it, one report changes no
/// other field, and a field keeps its kind of value. The machine-made test in
/// `blocks_pairs.rs` goes through all of it; these are the plain cases.
#[tokio::test]
async fn a_value_belongs_to_one_block_and_keeps_its_kind() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let at_1 = send(&c, "start", &start()).await.body;
    let at_2 = send(&c, "report", &look()).await.body;
    let filed = shared("messages")["report"]["send"].clone();
    let at_3 = send(&c, "report", &filed).await.body;
    let with = |a: &Value, k: &str, v: Value| {
        let mut a = a.clone();
        a["state"][k] = v;
        a
    };
    let later = |a: &Value, number: i64| {
        let mut a = a.clone();
        a["number"] = json!(number);
        a
    };
    for (name, before, after, clear) in [
        ("its own", &at_1, at_2.clone(), true),
        (
            "another block's",
            &at_2,
            with(&at_3, "tracker", json!("none")),
            false,
        ),
        (
            "later",
            &at_2,
            later(&with(&at_3, "tracker", json!("none")), 5),
            true,
        ),
        (
            "another kind",
            &at_2,
            later(&with(&at_3, "tracker", json!(true)), 5),
            false,
        ),
        (
            "no such word",
            &at_2,
            later(&with(&at_1, "tracker", json!("made_up")), 5),
            false,
        ),
        (
            "true is no number",
            &at_2,
            later(&with(&at_3, "file_tries", json!(true)), 5),
            false,
        ),
        (
            "over the limit",
            &at_1,
            later(&with(&at_2, "file_tries", json!(99)), 5),
            false,
        ),
    ] {
        cell(&h).fail_next_with_text(200, before.to_string());
        cell(&h).answer_after(200, after.clone());
        let r = send(&c, "start", &start()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after), "{name}"),
            false => unclear(name, &r),
        }
    }

    // The block that comes after a report has to go with it.
    let mut same = later(&at_1, 3);
    same["state"] = at_2["state"].clone();
    let mut other_results = same.clone();
    other_results["definition"]["options"] = json!(["different", "stopped"]);
    other_results["definition"]["routes"] =
        json!({"different": "next", "stopped": {"end": "stopped"}});
    let mut other_fields = same.clone();
    other_fields["definition"]["state"] = json!({});
    let mut claims = at_2.clone();
    claims["definition"]["state"]["tracker"] = at_1["definition"]["state"]["tracker"].clone();
    let mut lacks = at_2.clone();
    lacks["state"]
        .as_object_mut()
        .expect("state")
        .remove("filed");
    for (name, after, clear) in [
        ("the same block", same, true),
        ("without the reported result", other_results, false),
        ("without the reported field", other_fields, false),
        ("another block with the reported field", claims, false),
        ("a field without a value", lacks, false),
    ] {
        cell(&h).fail_next_with_body(200, after.clone());
        let r = send(&c, "report", &look()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after), "{name}"),
            false => unclear(name, &r),
        }
    }

    // A type of a later form says nothing to this gateway.
    let mut newer = at_2.clone();
    newer["definition"]["state"]["filed"] = json!({"type": "made_up"});
    cell(&h).fail_next_with_body(200, newer.clone());
    let r = send(&c, "report", &look()).await;
    assert_eq!((r.status, &r.body), (StatusCode::OK, &newer));

    // An input is no field of the state, also in the answer to a new start.
    for (after, clear) in [
        (at_1.clone(), true),
        (with(&at_1, "mode", json!("none")), false),
    ] {
        assert!(start()["inputs"].get("mode").is_some());
        cell(&h).fail_next_with_text(404, json!({"error": "unknown_run"}).to_string());
        cell(&h).answer_after(200, after.clone());
        let r = send(&c, "start", &start()).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &after)),
            false => unclear("an input in the state", &r),
        }
    }
}

/// A flow gets its first version of this form while a start is on its way.
/// Another gateway has already said that there is none, so the app may begin
/// the old way: the one on its way begins nothing.
#[tokio::test]
async fn a_first_version_begins_no_run_of_a_start_from_before_it() {
    let first = harness();
    let second = Harness::with(Options {
        pools: first.pools.clone(),
        ..on()
    });
    let a = first.client("tenant-1", "seat-p").await;
    let b = second.client("tenant-1", "seat-p").await;
    let m = start_of("sample-main");
    cell(&first).aim(cell_path("where"));
    let gate = cell(&first).hold_next_request();
    let (r, ()) = tokio::join!(send(&a, "start", &m), async {
        gate.held().await;
        let none = json!({"status": 404, "code": "no_block_version"});
        right("the other one", &send(&b, "start", &m).await, &none);
        let mut flow = shared("flow-outer-limit");
        flow["workflow_id"] = json!("sample-main");
        let now = first.now();
        cell(&first).blocks(|s| s.publish_first("sample-main", flow, 1, now));
        gate.open();
    });
    unclear("on its way", &r);
    let runs = || cell(&first).blocks(|s| s.runs.len());
    // The same start again is told to wait, until the pause is over.
    first.advance(PAUSE_MS - 1);
    let a = a.refreshed();
    unclear("in the pause", &send(&a, "start", &m).await);
    assert_eq!(runs(), 0);
    first.advance(1);
    let r = send(&a, "start", &m).await;
    right("after it", &r, &json!({"status": 200, "number": 1}));
    assert_eq!(runs(), 1);
}

/// No start goes to a cell later than two minutes after the gateway took it,
/// whatever it waited for: a cell's pause counts on that.
#[tokio::test]
async fn a_start_goes_to_no_cell_after_two_minutes() {
    const LIMIT_MS: u64 = 2 * 60 * 1000;
    const { assert!(2 * LIMIT_MS < PAUSE_MS) };
    for (late, there) in [(0, false), (1, false), (0, true), (1, true)] {
        // It waits for a cell that takes new runs, and is signed anew then.
        let h = Harness::with(Options {
            closed_pool_wait: ClosedPoolWaitConfig {
                max_wait: Duration::from_secs(20),
                ..ClosedPoolWaitConfig::default()
            },
            anomaly: AnomalyConfig {
                max_run_starts: 1,
                ..AnomalyConfig::default()
            },
            ..on()
        });
        cell(&h).knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        h.state.cells.drain_cell(&cell(&h).cell_id).expect("drain");
        let m = start();
        let (r, ()) = tokio::join!(send(&c, "start", &m), async {
            let waits = async {
                while h.state.closed_pool_wait.active_waiters() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), waits)
                .await
                .expect("a new start waits for a cell that takes new runs");
            if there {
                let mut begun = m.clone();
                begun["paid"] = json!(true);
                begun["may_begin"] = json!(true);
                cell(&h).blocks(|s| s.message("start", "tenant-1/seat-p", &begun));
            }
            h.advance(LIMIT_MS + late);
            let open = cell(&h).registration();
            h.state.cells.register_cell(&open).expect("open again");
        });
        let starts = cell(&h).hits_on("/internal/brain/v1/runs/start").len();
        assert_eq!(cell(&h).rejected(), 0);
        if late == 0 {
            right("in time", &r, &json!({"status": 200, "number": 1}));
            assert_eq!(starts, 1);
        } else {
            unclear("too late", &r);
            assert_eq!(starts, 0);
            // Nor does it count.
            let count = |id| h.state.anomaly.record_run("tenant-1/seat-p", id, h.now());
            assert!(count("a").is_ok());
            assert!(count("b").is_err());
            assert_eq!(cell(&h).blocks(|s| s.runs.len()), usize::from(there));
        }
        // Sent again, it goes through.
        h.state.anomaly.forget("tenant-1/seat-p");
        let c = c.refreshed();
        let r = send(&c, "start", &m).await;
        right("again", &r, &json!({"status": 200, "number": 1}));
        // Every other message has no such limit of its own.
        let r = send(&c, "where", &json!({"run_id": RUN})).await;
        right("where", &r, &json!({"status": 200, "number": 1}));
    }
}

/// The cell for a new run is chosen before the others are asked. It is
/// looked at once more before the start goes there.
#[tokio::test]
async fn a_new_run_never_begins_at_a_cell_that_was_closed_meanwhile() {
    for both in [true, false] {
        let h = harness();
        let c = h.client("tenant-1", "seat-p").await;
        let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
        second.set_clock(h.clock());
        second.share_database_of(cell(&h));
        let more = second.registration();
        h.state.cells.seed_cell(&more).expect("cell");
        let own = h.state.cells.assign_tenant(CellPool::Desktop, "tenant-1");
        let own = own.expect("a cell").cell_id;
        let other = match own == second.cell_id {
            true => cell(&h),
            false => &second,
        };
        other.aim(cell_path("start"));
        let gate = other.hold_next_request();
        let m = start();
        let (r, ()) = tokio::join!(send(&c, "start", &m), async {
            gate.held().await;
            h.state.cells.drain_cell(&own).expect("drain");
            if both {
                h.state.cells.drain_cell(&other.cell_id).expect("drain");
            }
            gate.open();
        });
        unclear("closed meanwhile", &r);
        let begun = || cell(&h).blocks(|s| s.runs.len());
        assert_eq!(begun(), 0);
        // The same start again chooses anew.
        let r = send(&c, "start", &m).await;
        match both {
            true => unclear("no cell", &r),
            false => right("another cell", &r, &json!({"status": 200, "number": 1})),
        }
        assert_eq!(begun(), usize::from(!both));
    }
}

/// `where` finds the run, and then it is gone. Nothing begins in its place,
/// switched on or off, and also for an app that may begin new runs.
#[tokio::test]
async fn a_run_that_is_gone_after_the_look_is_not_begun_again() {
    let there = harness();
    let c = there.client("tenant-1", "seat-p").await;
    let at_1 = send(&c, "start", &start()).await.body;
    for h in [harness(), Harness::new()] {
        cell(&h).knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        cell(&h).fail_next_with_body(200, at_1.clone());
        unclear("gone", &send(&c, "start", &start()).await);
        let hits = cell(&h).hits();
        let last = hits.last().expect("asked");
        assert!(last.path.ends_with("/runs/start"), "{}", last.path);
        assert_eq!(last.body["may_begin"], false);
        assert_eq!(cell(&h).blocks(|s| s.runs.len()), 0);
    }
}

/// Two gateways on one store, one switched on and one off. While a start is
/// on its way through the first, the second never lets the app begin the old
/// way.
#[tokio::test]
async fn a_start_on_its_way_through_another_gateway_is_not_a_no() {
    let first = harness();
    let second = Harness::with(Options {
        pools: first.pools.clone(),
        ..Options::default()
    });
    assert!(first.state.blocks_v1 && !second.state.blocks_v1);
    let a = first.client("tenant-1", "seat-p").await;
    let b = second.client("tenant-1", "seat-p").await;
    cell(&first).aim(cell_path("where"));
    let gate = cell(&first).hold_next_request();
    let m = start();
    let (r, ()) = tokio::join!(send(&a, "start", &m), async {
        gate.held().await;
        // Its cell has said that there is no such run.
        assert_eq!(cell(&first).blocks(|s| s.runs.len()), 0);
        unclear("the other one", &send(&b, "start", &m).await);
        let not_paid = json!({"status": 403, "code": "ENTITLEMENT.TAMMA_AI_REQUIRED"});
        right("not paid", &send(&lapsed(&b), "start", &m).await, &not_paid);
        gate.open();
    });
    right("the first one", &r, &json!({"status": 200, "number": 1}));
    let r = send(&b, "start", &m).await;
    right("again", &r, &json!({"status": 200, "number": 1}));
    assert_eq!(cell(&first).blocks(|s| s.runs.len()), 1);
}

/// A pool that takes no new runs still answers a start whose run is there.
/// Only a run that has to begin waits for a cell that takes it, and it is
/// looked for once more after that.
#[tokio::test]
async fn a_repeated_start_needs_no_cell_that_takes_new_runs() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    send(&c, "start", &start()).await;
    let id = cell(&h).cell_id.clone();
    h.state.cells.drain_cell(&id).expect("drain");
    let r = send(&c, "start", &start()).await;
    right("again", &r, &json!({"status": 200, "number": 1}));
    let mut new = start();
    new["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    unclear("a new one", &send(&c, "start", &new).await);
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 1);

    let h = Harness::with(Options {
        closed_pool_wait: ClosedPoolWaitConfig {
            max_wait: Duration::from_secs(20),
            ..ClosedPoolWaitConfig::default()
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    for begun in [false, true] {
        let mut m = start();
        m["run_id"] = json!(format!(
            "00000000-0000-4000-8000-00000000001{}",
            u8::from(begun)
        ));
        h.state.cells.drain_cell(&id).expect("drain");
        let (r, ()) = tokio::join!(send(&c, "start", &m), async {
            let waits = async {
                while h.state.closed_pool_wait.active_waiters() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), waits)
                .await
                .expect("a new start waits for a cell that takes new runs");
            if begun {
                let mut other = m.clone();
                other["paid"] = json!(true);
                other["may_begin"] = json!(true);
                cell(&h).blocks(|s| s.message("start", "tenant-1/seat-p", &other));
            }
            let open = cell(&h).registration();
            h.state.cells.register_cell(&open).expect("open again");
        });
        right("waited", &r, &json!({"status": 200, "number": 1}));
        let last = cell(&h).hits().last().expect("asked").body.clone();
        assert_eq!(last["may_begin"], !begun);
    }
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 2);
}

/// Each cell's own list has to be right before the lists become one.
#[tokio::test]
async fn a_cell_that_lists_too_much_or_twice_is_not_clear() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let ask = json!({"blocks_v1": true, "computer": COMPUTER});
    let ids = |n: usize| -> Vec<Value> {
        let id = |i| json!({"run_id": format!("00000000-0000-4000-8000-{i:012}")});
        (0..n).map(id).collect()
    };
    let twice = [ids(2), ids(1)].concat();
    let mut differs = ids(2);
    differs.push(
        json!({"run_id": ids(1)[0]["run_id"], "flow": "sample-flow", "version": "2.0.0",
               "block": "look", "on_this_computer": true}),
    );
    for (name, runs, more, clear) in [
        ("none", ids(0), false, true),
        ("all that fit", ids(50), false, true),
        ("and more", ids(50), true, true),
        ("too many", ids(51), false, false),
        ("too many, and more", ids(51), true, false),
        ("twice", twice, false, false),
        ("twice, not alike", differs, false, false),
        ("more after nothing", ids(0), true, false),
    ] {
        for who in [&c, &lapsed(&c)] {
            let body = json!({"protocol_version": "v2", "runs": [], "more": false,
                              "blocks_v1_runs": runs, "blocks_v1_more": more});
            cell(&h).fail_next_with_body(200, body);
            let r = send(who, "active", &ask).await;
            match clear {
                true => assert_eq!(
                    (r.status, ids_of(&r).as_array().map(Vec::len)),
                    (StatusCode::OK, Some(runs.len())),
                    "{name}"
                ),
                false => unclear(name, &r),
            }
        }
    }
    // Two cells on one database both name the run, and it is there once.
    open(&c).await;
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.share_database_of(cell(&h));
    let cell = second.registration();
    h.state.cells.seed_cell(&cell).expect("cell");
    assert_eq!(ids_of(&send(&c, "active", &ask).await), json!([RUN]));
    assert_eq!(second.hits_on(PATH_ACTIVE).len(), 1);
}

/// Deeper than any message is refused before a cell is asked. How many values
/// there are has no limit but the size of the message.
#[tokio::test]
async fn a_message_has_a_limit_on_its_depth_and_none_on_its_values() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let mut new = start();
    new["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    let report = shared("messages")["report"]["send"].clone();
    for (message, m, of) in [("start", new, "inputs"), ("report", report, "state")] {
        let ask = |values: String| {
            let mut m = m.clone();
            m[of] = json!("HERE");
            let body = m.to_string().replace("\"HERE\"", &values);
            let c = &c;
            async move {
                let before = cell(c.h).hit_count();
                let r = c.post_text(&path(message), &body).await;
                (r, cell(c.h).hit_count() > before)
            }
        };
        // Two levels are the message and its values.
        let nested = |n: usize| format!(r#"{{"x":{}{}}}"#, "[".repeat(n), "]".repeat(n));
        let many = |n: usize| {
            let all: Vec<_> = (0..n).map(|i| format!(r#""x{i}":1"#)).collect();
            format!("{{{}}}", all.join(","))
        };
        for (values, reaches) in [
            (nested(62), true),
            (nested(63), false),
            (nested(20_000), false),
            // Only in a text.
            (format!(r#"{{"x":"{}"}}"#, "[{".repeat(100)), true),
            (many(256), true),
            (many(257), true),
            (many(20_000), true),
        ] {
            let name = format!("{message}, {:.40}", values);
            let (r, asked) = ask(values).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}: {}", r.body);
            assert_eq!(asked, reaches, "{name}");
            let code = if reaches {
                "unknown_field"
            } else {
                "invalid_state"
            };
            assert_eq!(r.body, json!({ "code": code }), "{name}");
        }
    }
}

/// The most a flow can need to be published, worked out from the flow: its
/// biggest `start` or `report`, written plainly, and its biggest answer with
/// a block.
const PUBLISHED_MESSAGE: usize = 32_768;
const PUBLISHED_ANSWER: usize = 786_432;

/// From the start to the end: whatever can be published, its messages and
/// answers go through, however they are written.
#[tokio::test]
async fn a_flow_of_any_size_goes_through() {
    let of = |declared: &Value| -> Value {
        let names = declared.as_object().expect("object").keys();
        let all: serde_json::Map<_, _> = names.map(|k| (k.clone(), json!(false))).collect();
        all.into()
    };
    let begin = |flow: &Value| {
        let mut m = start_of("big-flow");
        m["inputs"] = of(&flow["inputs"]);
        m
    };
    let report = |flow: &Value| {
        let mut m = outer("big-flow", 1, "begin", "done");
        m["state"] = of(&flow["stages"][0]["state"]);
        m
    };
    let size = |v: &Value| v.to_string().len();
    // Names so long that both messages are as big as they can be.
    let bare = big_flow((600, 600), (0, 0), "");
    let names = (
        PUBLISHED_MESSAGE - size(&report(&bare)),
        PUBLISHED_MESSAGE - size(&begin(&bare)),
    );
    let first_of = |text: usize| {
        let flow = big_flow((600, 600), names, &"a".repeat(text));
        async move {
            let h = harness();
            cell(&h).blocks(|s| s.publish_file("big-flow", "1.0.0", flow.clone(), 1));
            let c = h.client("tenant-1", "seat-p").await;
            let r = send(&c, "start", &begin(&flow)).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            size(&r.body)
        }
    };
    let text = 1 + PUBLISHED_ANSWER - first_of(1).await;
    for (counts, names, text, full) in [
        ((256, 0), (0, 0), 0, false),
        ((257, 0), (0, 0), 0, false),
        ((257, 257), (0, 0), 0, false),
        ((2_200, 2_200), (0, 0), 0, false),
        ((600, 600), names, text, true),
    ] {
        for plainly in [true, false] {
            let name = format!("{counts:?}, full {full}, plainly {plainly}");
            let flow = big_flow(counts, names, &"a".repeat(text));
            let h = harness();
            cell(&h).blocks(|s| s.publish_file("big-flow", "1.0.0", flow.clone(), 1));
            let c = h.client("tenant-1", "seat-p").await;
            let write = |v: &Value| match plainly {
                true => v.to_string(),
                false => escaped(v),
            };
            let (begin, report) = (begin(&flow), report(&flow));
            assert!(size(&begin) <= PUBLISHED_MESSAGE && size(&report) <= PUBLISHED_MESSAGE);
            assert!(write(&begin).len().max(write(&report).len()) <= MAX_BODY_BYTES);
            let first = c.post_text("/v1/runs/start", &write(&begin)).await;
            assert_eq!(first.status, StatusCode::OK, "{name}: {}", first.body);
            assert_eq!(first.body["number"], 1, "{name}");
            if full {
                let sizes = (size(&begin), size(&report), size(&first.body));
                assert_eq!(
                    sizes,
                    (PUBLISHED_MESSAGE, PUBLISHED_MESSAGE, PUBLISHED_ANSWER)
                );
            }
            let again = c.post_text("/v1/runs/start", &write(&begin)).await;
            assert_eq!(again.body, first.body, "{name}, again");
            // The cell may write its answer in the longest way too.
            cell(&h).fail_next_with_text(200, write(&first.body));
            let r = send(&c, "where", &json!({"run_id": RUN})).await;
            assert_eq!((r.status, &r.body), (StatusCode::OK, &first.body), "{name}");
            let begun = std::time::Instant::now();
            let second = c.post_text("/v1/runs/report", &write(&report)).await;
            println!("{name}: its report took {:?}", begun.elapsed());
            assert_eq!(second.status, StatusCode::OK, "{name}: {}", second.body);
            assert_eq!(second.body["number"], 2, "{name}");
            assert_eq!(second.body["state"], report["state"], "{name}");
            // The start again, after a look that said the same.
            let again = c.post_text("/v1/runs/start", &write(&begin)).await;
            assert_eq!(again.body, second.body, "{name}, after the report");
            let r = send(&c, "report", &outer("big-flow", 2, "use", "done")).await;
            right(&name, &r, &json!({"status": 200, "ended": "completed"}));
        }
    }
}

/// The gateway has its old limits for this form too: one byte more is
/// refused, before a cell is asked or as an answer that isn't clear.
#[tokio::test]
async fn messages_and_answers_have_the_limits_of_every_other() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let mut new = start();
    new["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    for (message, m) in [("start", new), ("report", look())] {
        let m = m.to_string();
        for (size, reaches) in [(MAX_BODY_BYTES + 1, false), (MAX_BODY_BYTES, true)] {
            let body = format!("{m}{}", " ".repeat(size - m.len()));
            let before = cell(&h).hit_count();
            let r = c.post_text(&path(message), &body).await;
            assert_eq!(cell(&h).hit_count() > before, reaches, "{message}, {size}");
            match reaches {
                true => assert_eq!(r.status, StatusCode::OK, "{message}: {}", r.body),
                false => {
                    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{message}");
                    assert_eq!(r.body, json!({"code": "invalid_state"}), "{message}");
                }
            }
        }
    }
    let now = send(&c, "where", &json!({"run_id": RUN})).await.body;
    let said = now.to_string();
    for (size, clear) in [
        (MAX_CELL_ANSWER_BYTES, true),
        (MAX_CELL_ANSWER_BYTES + 1, false),
    ] {
        cell(&h).fail_next_with_text(200, format!("{said}{}", " ".repeat(size - said.len())));
        let r = send(&c, "where", &json!({"run_id": RUN})).await;
        match clear {
            true => assert_eq!((r.status, &r.body), (StatusCode::OK, &now)),
            false => unclear("too big", &r),
        }
    }
}

/// As many entries as fit into a message are looked through once, and not
/// once for each other.
#[tokio::test]
async fn many_entries_are_read_in_one_go() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let mut m = look();
    m["state"] = json!("HERE");
    let list = |one: &dyn Fn(usize) -> String| {
        let (mut all, mut k) = (String::new(), 0);
        while all.len() < MAX_BODY_BYTES - 1_000 {
            if k > 0 {
                all.push(',');
            }
            all += &one(k);
            k += 1;
        }
        (m.to_string().replace("\"HERE\"", &format!("{{{all}}}")), k)
    };
    for (name, (body, entries)) in [
        ("short names", list(&|k| format!(r#""{k:x}":0"#))),
        ("names of a field", list(&|k| format!(r#""a{k:x}":0"#))),
        ("objects", list(&|k| format!(r#""a{k:x}":{{"b":{{}}}}"#))),
        ("one name", list(&|_| r#""a":0"#.into())),
    ] {
        assert!(body.len() <= MAX_BODY_BYTES, "{name}: {}", body.len());
        let begun = std::time::Instant::now();
        let r = c.post_text("/v1/runs/report", &body).await;
        let took = begun.elapsed();
        println!("{name}, {entries} entries took {took:?}");
        // Read, and then refused by the cell or here.
        assert!(r.status.is_client_error(), "{name}: {}", r.body);
        assert!(took.as_secs() < 3, "{name}: {took:?}");
    }
}

/// The deepest block: 40 ways inside one another, the most the form allows.
#[tokio::test]
async fn the_deepest_block_is_read() {
    let mut flow = big_flow((1, 0), (0, 0), "");
    let last = json!({"end": "done", "set": {"f0": true}});
    flow["settings"] = json!({"tries": {"default": 1}});
    let mut loops = json!({});
    let mut way = last;
    for k in 0..40 {
        let l = format!("l{k}");
        loops[&l] = json!({"max": {"setting": "tries"}});
        way = json!({"goto": "read", "loop": l, "else": way});
    }
    flow["stages"][0]["inside"]["loops"] = loops;
    flow["stages"][0]["inside"]["stages"][0]["routes"]["done"] = way;
    if let Ok(dir) = std::env::var("BLOCKS_BIG") {
        std::fs::write(format!("{dir}/deepest.json"), flow.to_string()).expect("write");
    }
    let h = harness();
    cell(&h).blocks(|s| s.publish_file("big-flow", "1.0.0", flow.clone(), 1));
    let c = h.client("tenant-1", "seat-p").await;
    let r = send(&c, "start", &start_of("big-flow")).await;
    assert_eq!(
        (r.status, &r.body["definition"]),
        (StatusCode::OK, &flow["stages"][0])
    );
}

/// Many results, each of which can end the run as done, are looked through
/// once and not once for each other.
#[tokio::test]
async fn many_results_are_read_in_one_go() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let mut a = send(&c, "where", &json!({"run_id": RUN})).await.body;
    let mut words: Vec<_> = (0..60_000).map(|k| format!("r{k}")).collect();
    let routes: serde_json::Map<_, _> = words
        .iter()
        .map(|w| (w.clone(), json!({"end": "completed"})))
        .collect();
    a["ends_as_done"] = json!(words);
    a["definition"]["routes"] = routes.into();
    a["definition"]["routes"][ENDS] = json!({"end": ENDS});
    words.push(ENDS.into());
    a["definition"]["options"] = json!(words);
    cell(&h).fail_next_with_text(200, a.to_string());
    let begun = std::time::Instant::now();
    let r = send(&c, "where", &json!({"run_id": RUN})).await;
    println!("60,000 results took {:?}", begun.elapsed());
    assert_eq!((r.status, &r.body), (StatusCode::OK, &a));
}

/// Only 200 is a list. An app that didn't ask for the form hears what it
/// always did.
#[tokio::test]
async fn a_list_is_only_what_comes_with_200() {
    let active = "/v1/workflows/active";
    let good = json!({"blocks_v1": true, "computer": COMPUTER});
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let floor = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
        ..on()
    });
    let o = floor.client("tenant-1", "seat-p").await;
    let agent = [("user-agent", "tamma-desktop/0.1.86"), NEW_APP[0]];
    let runs = json!({"protocol_version": "v2", "runs": [], "more": false,
                      "blocks_v1_runs": [], "blocks_v1_more": false});
    let mut flows = cell_catalog();
    flows["blocks_v1_workflows"] = json!([]);
    flows["withdrawn_versions"] = json!([]);
    let code = |c: &str| json!({ "error": c });
    let mut table = vec![
        (400, code("needs_newer_cell")),
        (400, code("invalid_body")),
        (401, json!({})),
        (403, code("ENTITLEMENT.TAMMA_AI_REQUIRED")),
        (404, json!({})),
        (404, code("unknown_instance")),
        (409, code("needs_newer_cell")),
        (410, json!({})),
        (418, json!({})),
        (422, json!({})),
        (422, code("client_update_required")),
        (429, json!({})),
        (500, code("instance_unavailable")),
        (500, json!([])),
        (501, json!({})),
        (502, json!({})),
        (503, json!({})),
        (503, code("flow_unavailable")),
        (504, json!({})),
    ];
    // A list that would be right, under every other good status.
    for status in [201, 202, 203, 206, 226, 299] {
        table.push((status, Value::Null));
    }
    for (status, body) in table {
        let of = |list: &Value| {
            if body.is_null() {
                list.clone()
            } else {
                body.clone()
            }
        };
        for (h, who, headers) in [
            (&h, &c, &NEW_APP[..]),
            (&h, &lapsed(&c), &NEW_APP[..]),
            (&floor, &o, &agent[..]),
        ] {
            cell(h).fail_next_with_body(status, of(&runs));
            let r = who.post_with_headers(active, good.clone(), headers).await;
            unclear(&format!("open runs, {status} {body}"), &r);
        }
        cell(&h).fail_next_with_body(status, of(&flows));
        let r = c.catalog_with(&NEW_APP).await;
        unclear(&format!("flows, {status} {body}"), &r);
    }
    // The plain 500, and an answer that breaks off or never comes.
    for body in ["", "{}"] {
        cell(&h).fail_next_with_text(500, body.into());
        let r = send(&c, "active", &good).await;
        cannot_read("open runs", &r);
        cell(&h).fail_next_with_text(500, body.into());
        cannot_read("flows", &c.catalog_with(&NEW_APP).await);
    }
}

/// The two lists without the form: the same status and body for each answer
/// of a cell, whether the form is switched on or not, and as they were.
#[tokio::test]
async fn an_old_list_is_answered_as_before_whatever_the_cell_says() {
    let (on, off) = (harness(), Harness::new());
    let (c, b) = (
        on.client("tenant-1", "seat-p").await,
        off.client("tenant-1", "seat-p").await,
    );
    let runs = json!({"protocol_version": "v2", "runs": [], "more": false});
    let code = |c: &str| json!({ "error": c });
    for (status, body, open, flows) in [
        (200, Value::Null, 200, 200),
        (202, Value::Null, 200, 200),
        (206, Value::Null, 200, 200),
        (400, code("needs_newer_cell"), 400, 400),
        (404, json!({}), 503, 200),
        (409, code("needs_newer_cell"), 409, 409),
        (410, json!({}), 410, 410),
        (418, json!({}), 502, 502),
        (422, json!({}), 422, 422),
        (500, json!({}), 502, 502),
        (500, code("instance_unavailable"), 502, 502),
        (503, json!({}), 503, 503),
        (504, json!({}), 503, 503),
    ] {
        let mut said = Vec::new();
        for (h, who) in [(&on, &c), (&off, &b)] {
            let of = |list: Value| if body.is_null() { list } else { body.clone() };
            cell(h).fail_next_with_body(status, of(runs.clone()));
            let r = who.post("/v1/workflows/active", json!({})).await;
            assert_eq!(r.status.as_u16(), open, "open runs, {status}: {}", r.body);
            said.push(r.raw);
            cell(h).fail_next_with_body(status, of(cell_catalog()));
            let r = who.catalog().await;
            assert_eq!(r.status.as_u16(), flows, "flows, {status}: {}", r.body);
            said.push(r.raw);
        }
        assert_eq!(said[..2], said[2..], "{status} {body}");
    }
}

/// A wrong request for the list with the form gets one fixed word, whatever
/// it says. Without the form the refusal is the one of before.
#[tokio::test]
async fn a_wrong_request_for_the_new_list_is_not_repeated_to_the_app() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let wrong = json!({"status": 400, "code": "invalid_state"});
    let mut asked = 0;
    for more in [
        json!({"canary_words": 1}),
        json!({"thread_id": ["canary words"]}),
        json!({"thread_id": 7}),
    ] {
        let mut m = more.clone();
        m["blocks_v1"] = json!(true);
        m["computer"] = json!(COMPUTER);
        for who in [&c, &lapsed(&c)] {
            let r = send(who, "active", &m).await;
            right(&more.to_string(), &r, &wrong);
            asked += 1;
        }
        let old = Harness::new();
        let o = old.client("tenant-1", "seat-p").await;
        let today = o.post("/v1/workflows/active", more.clone()).await;
        let r = send(&c, "active", &more).await;
        assert_eq!((r.status, &r.raw), (today.status, &today.raw), "{more}");
    }
    assert_eq!((asked, cell(&h).hit_count()), (6, 0));
}

/// The end of a damaged run stands apart. It holds also after the record is
/// put right.
#[tokio::test]
async fn an_end_that_stands_apart_holds_when_the_record_is_put_right() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    cell(&h).blocks(|s| s.damaged.insert(RUN.into()));
    let end = json!({"run_id": RUN});
    let over = json!({"run_id": RUN, "ended": "cancelled"});
    assert_eq!(send(&c, "end", &end).await.body, over);
    cell(&h).blocks(|s| s.damaged.clear());
    let kept = cell(&h).blocks(|s| s.runs.clone());
    let report = shared("messages")["report"]["send"].clone();
    for (message, m) in [("where", &end), ("start", &start()), ("report", &report)] {
        cannot_read(message, &send(&c, message, m).await);
    }
    let list = json!({"blocks_v1": true, "computer": COMPUTER});
    assert_eq!(ids_of(&send(&c, "active", &list).await), json!([]));
    assert_eq!(send(&c, "end", &end).await.body, over);
    assert_eq!(cell(&h).blocks(|s| s.runs.clone()), kept);
}

/// A cancelled run is over, whatever is damaged later, and stays what it is:
/// nothing is worked out from something damaged.
#[tokio::test]
async fn a_cancelled_run_is_over_and_a_damaged_one_stays_damaged() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let list = json!({"blocks_v1": true, "computer": COMPUTER});
    let end = json!({"run_id": RUN});
    let version = ("sample-flow".to_string(), "2.0.0".to_string());
    send(&c, "end", &end).await;
    // Its flow: the end can still be shown.
    cell(&h).blocks(|s| s.spoiled.insert(version));
    assert_eq!(ids_of(&send(&c, "active", &list).await), json!([]));
    // The run itself: nobody can tell, until it is ended once more.
    let listed = |r: Resp| r.body["blocks_v1_runs"].clone();
    for (damage, open) in [(false, json!([])), (true, json!([{"run_id": RUN}]))] {
        if damage {
            cell(&h).blocks(|s| s.damaged.insert(RUN.into()));
        }
        assert_eq!(listed(send(&c, "active", &list).await), open);
        for (message, m) in messages().into_iter().take(3) {
            cannot_read(message, &send(&c, message, &m).await);
        }
        let r = send(&c, "end", &end).await;
        assert_eq!(r.body, json!({"run_id": RUN, "ended": "cancelled"}));
        assert_eq!(listed(send(&c, "active", &list).await), json!([]));
    }
}

/// Any version of the flow is damaged: a new start is refused plainly and
/// begins nothing, also not with another version that is whole. Open runs on
/// the others and other flows aren't touched by it, and to withdraw the
/// version explains nothing away.
#[tokio::test]
async fn a_damaged_newest_version_refuses_a_new_start_plainly() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let newest = ("sample-flow".to_string(), "2.1.0".to_string());
    cell(&h).blocks(|s| {
        s.publish("sample-flow", "2.1.0", "flow-state", 2);
        s.spoiled.insert(newest.clone());
    });
    let mut m = start();
    m["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    for _ in 0..2 {
        let asked = cell(&h).hit_count();
        cannot_read("start", &send(&c, "start", &m).await);
        assert_eq!(cell(&h).hit_count(), asked + 2, "`where`, then `start`");
    }
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 1);
    let r = send(&c, "where", &json!({"run_id": RUN})).await;
    right(
        "an open run",
        &r,
        &json!({"status": 200, "number": 2, "version": "2.0.0"}),
    );
    let mut other = start();
    other["run_id"] = json!("00000000-0000-4000-8000-000000000003");
    other["flow"] = json!("outer-limit");
    other["inputs"] = json!({});
    let r = send(&c, "start", &other).await;
    right("another flow", &r, &json!({"status": 200, "number": 1}));
    cell(&h).catalog_reply(Some((200, cell_catalog())));
    // The damaged version isn't in the list, and the older one can't start.
    let versions = |listed: Value| -> Vec<Value> {
        let flows = listed["workflows"].as_array().expect("flows");
        let new = flows.iter().filter(|w| w["flow"] == "sample-flow");
        new.map(|w| json!([w["version"], w["available"]])).collect()
    };
    let listed = versions(c.catalog_with(&NEW_APP).await.body);
    assert_eq!(listed, [json!(["2.0.0", false])]);
    cell(&h).blocks(|s| s.withdrawn.insert(newest));
    let listed = versions(c.catalog_with(&NEW_APP).await.body);
    assert_eq!(listed, [json!(["2.0.0", false])]);
    cannot_read("withdrawn", &send(&c, "start", &m).await);
    // Put right.
    cell(&h).blocks(|s| s.spoiled.clear());
    let listed = versions(c.catalog_with(&NEW_APP).await.body);
    assert_eq!(listed, [json!(["2.0.0", true])]);
    let r = send(&c, "start", &m).await;
    right(
        "withdrawn",
        &r,
        &json!({"status": 200, "number": 1, "version": "2.0.0"}),
    );
}

/// The app may never send a report again that was refused for the ended
/// subscription. The run just stays open at that block.
#[tokio::test]
async fn a_report_refused_after_the_subscription_leaves_the_run_open() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let before = cell(&h).blocks(|s| s.runs.clone());
    let report = shared("messages")["report"]["send"].clone();
    let r = send(&lapsed(&c), "report", &report).await;
    let code = "ENTITLEMENT.TAMMA_AI_REQUIRED";
    right("report", &r, &json!({"status": 403, "code": code}));
    h.advance(60 * 24 * 60 * 60 * 1000);
    let c = c.refreshed();
    let r = send(&lapsed(&c), "where", &json!({"run_id": RUN})).await;
    right(
        "where",
        &r,
        &json!({"status": 200, "number": 2, "block": "file_issue"}),
    );
    let list = json!({"blocks_v1": true, "computer": COMPUTER});
    assert_eq!(ids_of(&send(&c, "active", &list).await), json!([RUN]));
    assert_eq!(cell(&h).blocks(|s| s.runs.clone()), before);
}

/// Two cells with a database of their own: the run is where it is, and it is
/// unknown only if every cell says so.
#[tokio::test]
async fn a_run_is_looked_up_at_every_cell() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.knows_blocks(3);
    h.state
        .cells
        .seed_cell(&second.registration())
        .expect("cell");
    let first = cell(&h);
    // Whichever cell the tenant would start on, the run is found.
    for (here, other) in [(first, &second), (&second, first)] {
        let run = |n: u8| format!("20000000-0000-4000-8000-00000000000{n}");
        let id = run(u8::from(here.cell_id == first.cell_id));
        let mut m = start();
        m["run_id"] = json!(id);
        // Begun at one of them, before the tenant had this choice.
        let mut begun = m.clone();
        begun["paid"] = json!(true);
        begun["may_begin"] = json!(true);
        here.blocks(|s| s.message("start", "tenant-1/seat-p", &begun));
        for (message, body) in [("start", m), ("where", json!({"run_id": id}))] {
            let r = send(&c, message, &body).await;
            right(message, &r, &json!({"status": 200, "number": 1}));
        }
        assert!(
            !other.blocks(|s| s.runs.contains_key(&id)),
            "not begun twice"
        );
        let r = send(&c, "end", &json!({"run_id": id})).await;
        right("end", &r, &json!({"status": 200, "ended": "cancelled"}));
    }
    let nobody = json!({"run_id": "00000000-0000-4000-8000-000000000002"});
    let r = send(&c, "where", &nobody).await;
    right("nobody", &r, &json!({"status": 404, "code": "unknown_run"}));
    // One of them doesn't say.
    for broken in [first, &second] {
        broken.fail_next_with(503);
        unclear("one is silent", &send(&c, "where", &nobody).await);
        let mut m = start();
        m["run_id"] = nobody["run_id"].clone();
        broken.fail_next_with(503);
        unclear("start", &send(&c, "start", &m).await);
        // One of them has something it can't read: that may be the run.
        broken.fail_next_with(500);
        cannot_read("where", &send(&c, "where", &nobody).await);
        broken.fail_next_with(500);
        cannot_read("start", &send(&c, "start", &m).await);
        assert!(first.blocks(|s| s.runs.len()) + second.blocks(|s| s.runs.len()) == 3);
    }
}

#[tokio::test]
async fn only_a_sign_in_of_the_desktop_app_and_the_limits_of_today() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let asked = cell(&h).hit_count();
    let web = h.client_on("tenant-1", "seat-w", CellPool::Saas).await;
    for (message, m) in messages() {
        let p = path(message);
        let r = web.post(&p, m.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{message}: {}", r.body);
        let r = c.raw_post(&p, m, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{message}: {}", r.body);
        assert_eq!(r.body["code"], "unauthorized", "{message}");
    }
    assert_eq!(cell(&h).hit_count(), asked);
    let saas = &h.pools.as_ref().expect("pools").saas;
    assert_eq!(saas.hit_count(), 0);

    // One bucket for all messages, also after the subscription has ended.
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 3,
            per_second: 0.001,
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let r = send(&lapsed(&c), "where", &json!({"run_id": RUN})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert!(r.headers.contains_key("retry-after"));
}

#[tokio::test]
async fn an_app_that_is_too_old_is_told_so_after_the_sign_in() {
    let agent = |v: &'static str| [("user-agent", v)];
    let h = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    let web = h.client_on("tenant-1", "seat-w", CellPool::Saas).await;
    open(&c).await;
    // A run that is there can always be looked at and ended.
    for (message, m) in messages() {
        let old = agent("tamma-desktop/0.1.86");
        let asked = cell(&h).hit_count();
        let r = c.post_with_headers(&path(message), m, &old).await;
        if ["where", "end"].contains(&message) {
            assert_eq!(r.status, StatusCode::OK, "{message}: {}", r.body);
            assert_eq!(r.body["run_id"], RUN, "{message}");
            let r = c.post_with_headers(&path(message), json!({}), &old).await;
            let wrong = json!({"status": 400, "code": "invalid_state"});
            right(message, &r, &wrong);
            continue;
        }
        if message == "copy" {
            let later = json!({"status": 409, "code": "not_built_yet"});
            right(message, &r, &later);
            continue;
        }
        let told = |r: &Resp, name: &str, code: &str| {
            assert_eq!(r.status, StatusCode::UPGRADE_REQUIRED, "{message}, {name}");
            assert_eq!(r.body["code"], code, "{message}, {name}");
        };
        told(&r, "right", "PROTOCOL.UPDATE_REQUIRED");
        // Before the message is read, and before the subscription.
        let p = path(message);
        let r = c.post_with_headers(&p, json!({"x": "y"}), &old).await;
        told(&r, "wrong", "PROTOCOL.UPDATE_REQUIRED");
        let r = lapsed(&c).post_with_headers(&p, json!({}), &old).await;
        told(&r, "not paid", "PROTOCOL.UPDATE_REQUIRED");
        // From before that code.
        let older = agent("tamma-desktop/0.1.69");
        let r = c.post_with_headers(&p, json!({}), &older).await;
        told(&r, "older", "WORKFLOW.VERSION_RETIRED");
        // After the sign-in.
        let nobody = Client {
            bearer: "none".into(),
            ..lapsed(&c)
        };
        let r = nobody.post_with_headers(&p, json!({}), &old).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{message}: {}", r.body);
        let unknown = Client {
            device_id: "dev-unknown".into(),
            ..lapsed(&c)
        };
        let r = unknown.post_with_headers(&p, json!({}), &old).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{message}: {}", r.body);
        let r = web.post_with_headers(&p, json!({}), &old).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{message}: {}", r.body);
        assert_eq!(cell(&h).hit_count(), asked, "{message}");
    }
    let ended = cell(&h).blocks(|s| s.runs[RUN].ended.clone());
    assert_eq!(ended.as_deref(), Some("cancelled"));

    // Too old to start: what is open goes on, and the same start again is
    // answered.
    let h = Harness::with(Options {
        min_desktop_version_start: Some(PlainVersion::new(0, 1, 88)),
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    let (old, new) = (agent("tamma-desktop/0.1.87"), agent("tamma-desktop/0.1.88"));
    let r = c.post_with_headers("/v1/runs/start", start(), &old).await;
    assert_eq!(r.status, StatusCode::UPGRADE_REQUIRED, "{}", r.body);
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 0);
    let r = c.post_with_headers("/v1/runs/start", start(), &new).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    for (message, m) in messages().into_iter().take(4) {
        let r = c.post_with_headers(&path(message), m, &old).await;
        assert_eq!(r.status, StatusCode::OK, "{message}: {}", r.body);
    }
}

/// What a person may end they can also find, whatever the app's version.
#[tokio::test]
async fn an_app_that_is_too_old_gets_only_the_new_list_of_open_runs() {
    let active = "/v1/workflows/active";
    let floor = |blocks_v1| {
        Harness::with(Options {
            min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
            blocks_v1,
            ..Options::default()
        })
    };
    let file = shared("open-runs");
    let good = file["send"].clone();
    let h = floor(true);
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    // From before its code for this, and from after it.
    for agent in ["tamma-desktop/0.1.69", "tamma-desktop/0.1.86"] {
        let old = [("user-agent", agent)];
        let knows = [("user-agent", agent), NEW_APP[0]];
        // Without `runs`, which would say something about today's runs.
        let want = json!({"protocol_version": "v2", "more": false,
                          "blocks_v1_runs": [file["answer"]["blocks_v1_runs"][0]]});
        for who in [&c, &lapsed(&c)] {
            let r = who.post_with_headers(active, good.clone(), &knows).await;
            assert_eq!((r.status, &r.body), (StatusCode::OK, &want), "{agent}");
        }
        let one = json!({"blocks_v1": true});
        let r = c.post_with_headers(active, one, &knows).await;
        let wrong = json!({"status": 400, "code": "invalid_state"});
        right("one field alone", &r, &wrong);

        // An app that doesn't name the form is told to update as today,
        // before anything is looked at. So is one that names it and asks for
        // today's runs, another product, and everybody while it is switched
        // off.
        let asked = cell(&h).hit_count();
        let before = floor(false);
        let b = before.client("tenant-1", "seat-p").await;
        let today = b.post_with_headers(active, json!({}), &old).await;
        assert_eq!(today.status, StatusCode::UPGRADE_REQUIRED, "{agent}");
        let as_today = |what: &str, r: &Resp| {
            let (got, want) = ((r.status, &r.raw), (today.status, &today.raw));
            assert_eq!(got, want, "{agent}, {what}: {}", r.body);
        };
        let nobody = Client {
            bearer: "none".into(),
            ..lapsed(&c)
        };
        for body in [json!({}), json!([]), json!({"thread_id": 7})] {
            for who in [&c, &lapsed(&c)] {
                for headers in [&old[..], &knows[..]] {
                    let r = who.post_with_headers(active, body.clone(), headers).await;
                    as_today("an old request", &r);
                }
            }
        }
        for who in [&c, &lapsed(&c), &nobody] {
            let r = who.post_with_headers(active, good.clone(), &old).await;
            as_today("the form isn't named", &r);
        }
        let r = nobody.post_with_headers(active, good.clone(), &knows).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
        let web = Client {
            bearer: h.bearer_on("tenant-1", "seat-p", SeatTier::Pro, true, CellPool::Saas),
            ..lapsed(&c)
        };
        let r = web.post_with_headers(active, good.clone(), &knows).await;
        as_today("another product", &r);
        let r = b.post_with_headers(active, good.clone(), &knows).await;
        as_today("switched off", &r);
        assert_eq!(cell(&h).hit_count(), asked, "{agent}");
    }
    // The computer's key is checked for the list too.
    let unknown = Client {
        device: second_device(&c, "dev-other").await.device,
        ..lapsed(&c)
    };
    let old = [("user-agent", "tamma-desktop/0.1.86"), NEW_APP[0]];
    let r = unknown.post_with_headers(active, good.clone(), &old).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    // Who isn't too old has both lists.
    let new = [("user-agent", "tamma-desktop/0.1.87"), NEW_APP[0]];
    let r = c.post_with_headers(active, good, &new).await;
    assert_eq!((r.status, &r.body["runs"]), (StatusCode::OK, &json!([])));
}

/// A message whose body never comes is cut off by the gateway itself, and no
/// cell hears of it.
#[tokio::test]
async fn a_message_that_is_too_slow_is_408() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    for (message, _) in messages() {
        let p = path(message);
        let never = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        let req = Request::builder()
            .method(Method::POST)
            .uri(&p)
            .header("authorization", format!("Bearer {}", c.bearer))
            .header("content-type", "application/json")
            .header(DPOP_HEADER, c.proof("POST", &p))
            .body(never)
            .expect("request");
        tokio::time::pause();
        let r = tokio::time::timeout(Duration::from_secs(60), h.send(req))
            .await
            .expect("the gateway's own limit");
        tokio::time::resume();
        assert_eq!(r.status, StatusCode::REQUEST_TIMEOUT, "{message}");
        assert!(r.raw.is_empty(), "{message}: {}", r.body);
    }
    assert_eq!(cell(&h).hit_count(), 0);
}

/// As in production: nothing can start, whatever the cell could do.
#[tokio::test]
async fn switched_off_nothing_can_start_and_what_is_open_can_be_ended() {
    let h = Harness::new();
    assert!(!h.state.blocks_v1);
    // A cell from before the form can't say whether the run is there.
    let c = h.client("tenant-1", "seat-p").await;
    for who in [&c, &lapsed(&c)] {
        unclear("an older cell", &send(who, "start", &start()).await);
    }
    cell(&h).knows_blocks(3);
    for flow in [
        "sample-flow",
        "other-flow",
        "outer-limit",
        "read-project",
        "no-such-flow",
    ] {
        let mut m = start();
        m["flow"] = json!(flow);
        // It may still be on its way through another gateway.
        unclear(flow, &send(&c, "start", &m).await);
    }
    let r = send(&lapsed(&c), "start", &start()).await;
    right(
        "not paid",
        &r,
        &json!({"status": 403, "code": "ENTITLEMENT.TAMMA_AI_REQUIRED"}),
    );
    // If it can't be asked whether the run exists, that isn't a no.
    cell(&h).fail_next_with(503);
    unclear("a cell that fails", &send(&c, "start", &start()).await);
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 0);
    let asked: Vec<_> = cell(&h).hits().into_iter().map(|x| x.path).collect();
    assert!(
        !asked.iter().any(|p| p.ends_with("/runs/start")),
        "{asked:?}"
    );

    // A run from before it was switched off.
    let mut begun = start();
    begun["paid"] = json!(true);
    begun["may_begin"] = json!(true);
    cell(&h).blocks(|s| s.message("start", "tenant-1/seat-p", &begun));
    // One time its path isn't there: that says nothing of the run.
    for who in [&c, &lapsed(&c)] {
        for (message, m) in messages().into_iter().take(4) {
            cell(&h).fail_next_with(404);
            unclear(message, &send(who, message, &m).await);
        }
    }
    // Nor does one of two cells speak for the other.
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.share_database_of(cell(&h));
    let more = second.registration();
    h.state.cells.seed_cell(&more).expect("cell");
    let mut free = start();
    free["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    unclear("both say no", &send(&c, "start", &free).await);
    for silent in [cell(&h), &second] {
        for status in [404, 503] {
            silent.fail_next_with(status);
            unclear("one is silent", &send(&c, "start", &free).await);
        }
        silent.fail_next_with(500);
        cannot_read("one can't read", &send(&c, "start", &free).await);
    }
    for (message, m) in messages().into_iter().take(4) {
        let r = send(&c, message, &m).await;
        assert_eq!(r.status, StatusCode::OK, "{message}: {}", r.body);
    }
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 1);
    // Nothing says that this server knows the form.
    let r = c.catalog_with(&NEW_APP).await;
    let listed = r.headers[GATEWAY_CAPABILITIES_HEADER]
        .to_str()
        .expect("text");
    assert!(!listed.contains("blocks"), "{listed}");
    let m = json!({"blocks_v1": true, "computer": COMPUTER});
    let r = send(&c, "active", &m).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "as today: {}", r.body);
    assert_eq!(r.body["code"], "bad_request");
}

/// A cell without the four paths, while the way is switched on: it can't say
/// whether the run exists.
#[tokio::test]
async fn switched_on_a_cell_without_the_paths_is_not_a_no() {
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    for (message, m) in messages().into_iter().take(4) {
        unclear(message, &send(&c, message, &m).await);
    }
}

fn cell_catalog() -> Value {
    json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [
        {"id": "sample-flow", "title": "Sample", "workflow_version": "1.4.0",
         "delivers_changes": true, "roles": ["developer"], "available": false},
        {"id": "sample-tidy", "title": "Tidy up", "workflow_version": "3.0.0",
         "delivers_changes": false, "roles": [], "available": true},
    ]})
}

#[tokio::test]
async fn the_list_of_flows_names_the_form_only_to_an_app_that_knows_it() {
    // Byte for byte what a server without the form says.
    let before = Harness::new();
    cell(&before).catalog_reply(Some((200, cell_catalog())));
    let c = before.client("tenant-1", "seat-p").await;
    let today = c.catalog().await;
    assert_eq!(today.status, StatusCode::OK, "{}", today.body);

    let h = harness();
    cell(&h).catalog_reply(Some((200, cell_catalog())));
    let c = h.client("tenant-1", "seat-p").await;
    let old = c.catalog().await;
    assert_eq!((&old.raw, old.status), (&today.raw, today.status));
    assert_eq!(old.headers["etag"], today.headers["etag"]);
    let asked = |h: &Harness| cell(h).hits().last().expect("asked").body.clone();
    assert_eq!(asked(&h), asked(&before));

    let r = c.catalog_with(&NEW_APP).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(asked(&h)["blocks_v1"], true);
    assert_eq!(asked(&h)["capabilities"], json!(["optional_max_turns"]));
    let flows = r.body["workflows"].as_array().expect("flows");
    let ids: Vec<_> = flows
        .iter()
        .map(|w| w["id"].as_str().expect("id"))
        .collect();
    let all = [
        "other-flow",
        "outer-limit",
        "read-project",
        "sample-flow",
        "sample-flow",
        "sample-tidy",
    ];
    assert_eq!(ids, all);
    // Today's entries stay as they are, and each version of the form has one
    // of its own beside them, without a version for the old way.
    assert_eq!(flows[3], today.body["workflows"][0]);
    assert_eq!(flows[5], today.body["workflows"][1]);
    let mut want = json!({"id": "sample-flow", "title": "Made up: sample-flow", "tier": "full",
                          "delivers_changes": false, "roles": [], "available": true});
    let new = &shared("messages")["list_of_flows"]["answer"]["workflows"][0];
    for (k, v) in new.as_object().expect("entry") {
        want[k] = v.clone();
    }
    assert_eq!(flows[4], want);
    assert_eq!(flows[1].get("workflow_version"), None);
    assert_eq!(flows[1]["piece"], 1);
    assert_eq!(r.body["withdrawn_versions"], json!([]));

    // The mark of the answer covers the new fields.
    let etag = r.headers["etag"].to_str().expect("etag").to_string();
    assert_ne!(etag, old.headers["etag"]);
    let again = [NEW_APP[0], ("if-none-match", etag.as_str())];
    assert_eq!(
        c.catalog_with(&again).await.status,
        StatusCode::NOT_MODIFIED
    );
    cell(&h).blocks(|s| {
        s.publish("sample-flow", "2.0.1", "flow-state", 2);
        s.withdrawn.insert(("sample-flow".into(), "2.0.1".into()));
    });
    let r = c.catalog_with(&again).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "only `withdrawn_versions` changed"
    );
    let withdrawn = json!([{"flow": "sample-flow", "version": "2.0.1"}]);
    assert_eq!(r.body["withdrawn_versions"], withdrawn);
    assert_eq!(c.catalog().await.raw, today.raw);
}

/// Every version says for itself which form it is in and which piece it
/// needs.
#[tokio::test]
async fn the_list_of_flows_has_an_entry_for_every_version() {
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let one = |version: &str, form: &str, piece: u32, available: bool| {
        json!({"flow": "sample-flow", "version": version, "form_version": form, "piece": piece,
               "title": format!("Sample {version}"), "delivers_changes": false,
               "roles": ["developer"], "available": available})
    };
    let mut a = cell_catalog();
    a["blocks_v1_workflows"] = json!([
        one("2.0.0", "4.0", 1, false),
        one("10.0.0", "4.1", 3, true),
        one("9.0.0", "4.0", 2, false),
    ]);
    let gone = json!([{"flow": "sample-flow", "version": "2.0.1"},
                      {"flow": "flow-of-before", "version": "1.0.0"}]);
    a["withdrawn_versions"] = gone.clone();
    cell(&h).catalog_reply(Some((200, a)));
    let r = c.catalog_with(&NEW_APP).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let flows = r.body["workflows"].as_array().expect("flows");
    assert_eq!(flows.len(), 5);
    let today = c.catalog().await.body["workflows"].clone();
    assert_eq!((&flows[0], &flows[4]), (&today[0], &today[1]));
    let said: Vec<_> = flows[1..4]
        .iter()
        .map(|w| {
            assert_eq!((&w["id"], &w["flow"]), (&json!("sample-flow"), &w["id"]));
            assert_eq!(w.get("workflow_version"), None);
            let off = w["available"] == false;
            assert_eq!(w.get("unavailable_reason").is_some(), off, "{w}");
            let keys = ["version", "form_version", "piece", "title", "available"];
            json!(keys.map(|k| w[k].clone()))
        })
        .collect();
    let want = json!([
        ["2.0.0", "4.0", 1, "Sample 2.0.0", false],
        ["10.0.0", "4.1", 3, "Sample 10.0.0", true],
        ["9.0.0", "4.0", 2, "Sample 9.0.0", false],
    ]);
    assert_eq!(json!(said), want);
    assert_eq!(r.body["withdrawn_versions"], gone);
}

#[tokio::test]
async fn a_list_of_flows_with_a_fault_in_the_new_fields_fails_as_a_whole() {
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let entry = json!({"flow": "sample-flow", "version": "2.0.0", "form_version": "4.0", "piece": 1,
                       "title": "Sample", "delivers_changes": false, "roles": [], "available": true});
    let gone = json!([{"flow": "sample-flow", "version": "1.0.0"}]);
    let with = |k: &str, v: Value| {
        let mut e = entry.clone();
        e[k] = v;
        json!([e])
    };
    let answer = |flows: Value, gone: Value| {
        let mut a = cell_catalog();
        a["blocks_v1_workflows"] = flows;
        a["withdrawn_versions"] = gone;
        a
    };
    let versions = |all: &[(&str, bool)]| -> Value {
        let one = |(version, available): &(&str, bool)| {
            let mut e = entry.clone();
            (e["version"], e["available"]) = (json!(version), json!(available));
            e
        };
        all.iter().map(one).collect()
    };
    for right in [
        json!([]),
        json!([entry]),
        with("available", json!(false)),
        with("roles", json!(["developer"])),
        versions(&[("10.0.0", true), ("9.0.0", false)]),
        versions(&[("9.0.0", false), ("10.0.0", false)]),
    ] {
        cell(&h).catalog_reply(Some((200, answer(right.clone(), gone.clone()))));
        let r = c.catalog_with(&NEW_APP).await;
        assert_eq!(
            (r.status, &r.body["withdrawn_versions"]),
            (StatusCode::OK, &gone),
            "{right}"
        );
    }
    for (flows, gone) in [
        (with("flow", json!("Private words")), gone.clone()),
        (with("version", json!("2.0")), gone.clone()),
        (with("form_version", json!(4)), gone.clone()),
        (with("form_version", json!("private words")), gone.clone()),
        (with("piece", json!("1")), gone.clone()),
        (with("piece", json!(0)), gone.clone()),
        (with("title", json!(null)), gone.clone()),
        (with("title", json!(1)), gone.clone()),
        (with("more", json!(1)), gone.clone()),
        (json!([entry, entry]), gone.clone()),
        (json!({}), gone.clone()),
        (json!([entry]), json!([{"flow": "sample-flow"}])),
        (
            json!([entry]),
            json!([{"flow": "sample-flow", "version": "new"}]),
        ),
        (json!([entry]), json!(null)),
        (json!(null), gone.clone()),
        (json!(null), json!(null)),
        // Withdrawn twice.
        (json!([entry]), json!([gone[0], gone[0]])),
        // An entry is an object, never its values in their order.
        (
            json!([["sample-flow", "2.0.0", "4.0", 1, "Sample", false, [], true]]),
            gone.clone(),
        ),
        (json!([entry]), json!([["sample-flow", "1.0.0"]])),
        (with("roles", json!([{"developer": null}])), gone.clone()),
        (
            with("roles", json!(["developer", "developer"])),
            gone.clone(),
        ),
        // A start takes only the newest, and 10 is more than 9.
        (versions(&[("9.0.0", true), ("10.0.0", true)]), gone.clone()),
        (
            versions(&[("9.0.0", true), ("10.0.0", false)]),
            gone.clone(),
        ),
        (
            versions(&[("10.0.0", false), ("9.0.0", true)]),
            gone.clone(),
        ),
        (
            versions(&[("2.0.9", true), ("2.0.10", false)]),
            gone.clone(),
        ),
        // Offered and withdrawn.
        (
            json!([entry]),
            json!([{"flow": "sample-flow", "version": "2.0.0"}]),
        ),
    ] {
        cell(&h).catalog_reply(Some((200, answer(flows.clone(), gone.clone()))));
        let r = c.catalog_with(&NEW_APP).await;
        cannot_read(&format!("{flows} {gone}"), &r);
        // An older app isn't touched by it.
        assert_eq!(c.catalog().await.status, StatusCode::OK);
    }
    // The cell can't read it, or gives no answer. An older app is told as
    // today.
    cell(&h).catalog_reply(Some((500, json!({}))));
    cannot_read("the cell's own", &c.catalog_with(&NEW_APP).await);
    assert_eq!(c.catalog().await.status, StatusCode::BAD_GATEWAY);
    cell(&h).catalog_reply(Some((503, json!({}))));
    unclear("no answer", &c.catalog_with(&NEW_APP).await);
    // One of the two fields is missing.
    for k in ["blocks_v1_workflows", "withdrawn_versions"] {
        let mut a = answer(json!([entry]), gone.clone());
        a.as_object_mut().expect("object").remove(k);
        cell(&h).catalog_reply(Some((200, a)));
        cannot_read(k, &c.catalog_with(&NEW_APP).await);
        assert_eq!(c.catalog().await.status, StatusCode::OK);
    }
    // A cell that doesn't know the form, or has no list of flows, can't say
    // what an app has to know of it. It is never told a list of today, or
    // that there is nothing. An older app is, as before.
    for (reply, today) in [(Some((200, cell_catalog())), 2), (None, 0)] {
        cell(&h).catalog_reply(reply);
        unclear("a cell from before", &c.catalog_with(&NEW_APP).await);
        let old = c.catalog().await;
        let flows = old.body["workflows"].as_array().map(Vec::len);
        assert_eq!((old.status, flows), (StatusCode::OK, Some(today)));
    }
}

/// A flow with a title that can't be shown as it is, between two others:
/// all three are listed.
#[tokio::test]
async fn no_title_hides_the_list_of_flows() {
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let entry = |flow: &str, title: &str| {
        json!({"flow": flow, "version": "2.0.0", "form_version": "4.0", "piece": 1,
               "title": title, "delivers_changes": false, "roles": [], "available": true})
    };
    let list = |title: &str| {
        let mut a = cell_catalog();
        let full = "é".repeat(256);
        a["blocks_v1_workflows"] = json!([
            entry("flow-a", " Good\u{a0}one "),
            entry("flow-b", title),
            entry("flow-c", &full)
        ]);
        a["withdrawn_versions"] = json!([]);
        a
    };
    let cut = |c: &str| format!("{}…", c.repeat(255));
    let same = |s: &str| (s.to_string(), s.to_string());
    let cases = [
        same("Sample"),
        same(&"a".repeat(256)),
        ("a".repeat(257), cut("a")),
        ("a".repeat(5_000), cut("a")),
        // Two, three and four bytes each.
        same(&"é".repeat(256)),
        ("é".repeat(257), cut("é")),
        ("語".repeat(257), cut("語")),
        same(&"🚀".repeat(256)),
        ("🚀".repeat(5_000), cut("🚀")),
        (
            format!("{}é🚀語", "a".repeat(254)),
            format!("{}é…", "a".repeat(254)),
        ),
        // Exactly so many, one of which is no longer there as it was.
        (
            format!("{}\n", "a".repeat(255)),
            format!("{} ", "a".repeat(255)),
        ),
        (
            "One\ttwo\r\nthree\u{0}\u{7f}\u{85}".into(),
            "One two  three   ".into(),
        ),
        ("\u{1}\n".into(), "flow-b".into()),
        ("\n".repeat(5_000), "flow-b".into()),
        (String::new(), "flow-b".into()),
        (" \u{3000}".into(), "flow-b".into()),
        // Nothing to read in the part that is shown.
        (format!("{}Sample", " ".repeat(300)), "flow-b".into()),
    ];
    for (title, shown) in cases {
        let name = format!(
            "{:?}, {}",
            title.chars().take(20).collect::<String>(),
            title.len()
        );
        cell(&h).catalog_reply(Some((200, list(&title))));
        let r = c.catalog_with(&NEW_APP).await;
        assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.body);
        assert!(shown.chars().count() <= 256);
        let flows = r.body["workflows"].as_array().expect("flows");
        let titles: Vec<_> = flows
            .iter()
            .filter(|w| w.get("flow").is_some())
            .map(|w| {
                (
                    w["flow"].as_str().expect("flow"),
                    w["title"].as_str().expect("title"),
                )
            })
            .collect();
        let full = "é".repeat(256);
        let want = [
            ("flow-a", " Good\u{a0}one "),
            ("flow-b", &shown),
            ("flow-c", &full),
        ];
        assert_eq!(titles, want, "{name}");
    }
}

/// The list of flows has today's limit for every app. A long title counts as
/// the cell sends it, before it is cut.
#[tokio::test]
async fn the_list_of_flows_has_one_limit() {
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let mut a = cell_catalog();
    a["blocks_v1_workflows"] = json!([
        {"flow": "flow-a", "version": "2.0.0", "form_version": "4.0", "piece": 1,
         "title": "a".repeat(1_000_000), "delivers_changes": false, "roles": [],
         "available": true}
    ]);
    a["withdrawn_versions"] = json!([]);
    let list = a.to_string();
    for (size, clear) in [
        (MAX_CATALOG_RESPONSE_BYTES, true),
        (MAX_CATALOG_RESPONSE_BYTES + 1, false),
    ] {
        let body = format!("{list}{}", " ".repeat(size - list.len()));
        cell(&h).catalog_reply_text(Some((200, body)));
        let r = c.catalog_with(&NEW_APP).await;
        let old = c.catalog().await;
        match clear {
            true => {
                assert_eq!((r.status, old.status), (StatusCode::OK, StatusCode::OK));
                let title = r.body["workflows"][0]["title"].as_str().expect("title");
                assert_eq!(title, format!("{}…", "a".repeat(255)));
            }
            false => {
                unclear("too big", &r);
                assert_eq!(old.status, StatusCode::BAD_GATEWAY);
            }
        }
    }
}

/// An answer about a run is never sent as zstd, which takes far more memory
/// while it is read. Everything else is, as before.
#[tokio::test]
async fn an_answer_of_a_run_is_gzip_or_plain() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let run = json!({"run_id": RUN});
    let plain = send(&c, "where", &run).await;
    assert!(plain.raw.len() > 200);
    for (takes, gets) in [
        ("zstd", None),
        ("ZSTD;q=1, identity;q=0.5", None),
        ("gzip", Some("gzip")),
        ("zstd;q=1.0,gzip;q=0.5", Some("gzip")),
        ("gzip, deflate, br, zstd", Some("gzip")),
        ("identity", None),
    ] {
        let takes = [("accept-encoding", takes)];
        let r = c
            .post_with_headers(&path("where"), run.clone(), &takes)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{takes:?}");
        let is = r.headers.get("content-encoding").map(|v| v.as_bytes());
        assert_eq!(is, gets.map(str::as_bytes), "{takes:?}");
        match gets {
            Some(_) => assert_eq!(r.raw[..2], [0x1f, 0x8b], "{takes:?}"),
            None => assert_eq!(r.raw, plain.raw, "{takes:?}"),
        }
    }
    // Nor is an error, whoever says it: the route, the sign-in or a layer.
    let zstd = [("accept-encoding", "zstd")];
    let old = [zstd[0], ("user-agent", "tamma-desktop/0.1.86")];
    let mut other = start();
    other["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    let gone = lapsed(&c);
    let unpaid = gone
        .post_with_headers(&path("start"), other.clone(), &zstd)
        .await;
    let signed_out = Client {
        h: &h,
        bearer: "nobody".into(),
        device: c.device.clone(),
        device_id: c.device_id.clone(),
    };
    let unknown = signed_out
        .post_with_headers(&path("where"), run.clone(), &zstd)
        .await;
    let no_path = c
        .post_with_headers("/v1/runs/other", run.clone(), &zstd)
        .await;
    let mut answers = vec![
        (unpaid, StatusCode::FORBIDDEN),
        (unknown, StatusCode::UNAUTHORIZED),
        (no_path, StatusCode::NOT_FOUND),
    ];
    cell(&h).fail_next_with(503);
    let r = c
        .post_with_headers(&path("where"), run.clone(), &zstd)
        .await;
    answers.push((r, StatusCode::SERVICE_UNAVAILABLE));
    let strict = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
        rate: RateConfig {
            // One is for the sign-up of the computer.
            burst: 2,
            per_second: 0.001,
        },
        ..on()
    });
    let s = strict.client("tenant-1", "seat-s").await;
    let r = s.post_with_headers(&path("start"), start(), &old).await;
    answers.push((r, StatusCode::UPGRADE_REQUIRED));
    let r = s
        .post_with_headers(&path("where"), run.clone(), &zstd)
        .await;
    answers.push((r, StatusCode::TOO_MANY_REQUESTS));
    for (r, status) in answers {
        assert_eq!(r.status, status, "{}", r.body);
        assert!(r.raw.len() > 32, "long enough to be compressed: {}", r.body);
        assert_eq!(r.headers.get("content-encoding"), None, "{status}");
    }

    // Every other path has it as before, errors too.
    cell(&h).catalog_reply(Some((200, cell_catalog())));
    let r = c.catalog_with(&zstd).await;
    assert_eq!(r.headers["content-encoding"], "zstd");
    let today = "/v1/workflows/active";
    let r = signed_out.post_with_headers(today, json!({}), &zstd).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.headers["content-encoding"], "zstd");
}

/// So many versions a list can name, the withdrawn ones and the others each.
/// One more isn't clear, and an app of today notices nothing.
#[tokio::test]
async fn a_list_names_at_most_so_many_versions() {
    const MOST: usize = 4_096;
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let of = |n: usize, listed: bool| -> Vec<Value> {
        let one = |k: usize| match listed {
            true => json!({"flow": format!("flow-{}", k % 40), "version": format!("1.0.{k}"),
                           "form_version": "4.0", "piece": 1, "title": "Sample",
                           "delivers_changes": k % 2 == 0, "roles": [], "available": false}),
            false => json!({"flow": format!("flow-{}", k % 40), "version": format!("2.0.{k}")}),
        };
        (0..n).map(one).collect()
    };
    for (flows, gone, clear) in [
        (MOST, MOST, true),
        (MOST + 1, 0, false),
        (0, MOST + 1, false),
        (0, 3 * MOST, false),
    ] {
        let name = format!("{flows}, {gone}");
        let mut a = cell_catalog();
        a["blocks_v1_workflows"] = json!(of(flows, true));
        a["withdrawn_versions"] = json!(of(gone, false));
        cell(&h).catalog_reply(Some((200, a.clone())));
        let r = c.catalog_with(&NEW_APP).await;
        if clear {
            assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.body);
            assert_eq!(r.body["withdrawn_versions"], a["withdrawn_versions"]);
            let listed = r.body["workflows"].as_array().expect("flows");
            assert_eq!(listed.len(), flows + 2);
            // Each flow's versions stay as the cell has them.
            let first: Vec<_> = listed.iter().filter(|w| w["id"] == "flow-7").collect();
            let want: Vec<_> = (7..flows).step_by(40).map(|k| format!("1.0.{k}")).collect();
            let said: Vec<_> = first.iter().map(|w| w["version"].clone()).collect();
            assert_eq!(json!(said), json!(want));
        } else {
            unclear(&name, &r);
        }
        assert_eq!(c.catalog().await.status, StatusCode::OK, "{name}");
    }
    // Too many, and something wrong behind them.
    let mut a = cell_catalog();
    a["blocks_v1_workflows"] = json!([]);
    let mut gone = of(MOST + 1, false);
    gone.push(json!(7));
    a["withdrawn_versions"] = json!(gone);
    cell(&h).catalog_reply(Some((200, a)));
    unclear("wrong behind", &c.catalog_with(&NEW_APP).await);
}

#[tokio::test]
async fn the_list_of_open_runs() {
    let file = shared("open-runs");
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let q = h.client("tenant-1", "seat-q").await;
    open(&c).await;
    let second = "9b2d7f10-6c3e-4f58-8a41-1e5a7c0d2b33";
    let elsewhere = "00000000-0000-4000-8000-000000000009";
    let mut m = start();
    m["run_id"] = json!(second);
    m["computer"] = json!(elsewhere);
    send(&c, "start", &m).await;
    let ask = |body: Value| {
        let c = &c;
        async move { send(c, "active", &body).await }
    };
    let good = file["send"].clone();
    let r = ask(good.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mut want = file["answer"].clone();
    want["protocol_version"] = json!("v2");
    want["runs"] = json!([]);
    assert_eq!(r.body, want);
    let hit = cell(&h).hits().last().expect("asked").body.clone();
    assert_eq!(
        (&hit["blocks_v1"], &hit["computer"]),
        (&json!(true), &json!(COMPUTER))
    );

    // An older app sends neither field: byte for byte as today.
    let r = ask(json!({})).await;
    let old = Harness::new();
    let o = old.client("tenant-1", "seat-p").await;
    let today = o.post("/v1/workflows/active", json!({})).await;
    assert_eq!((r.status, &r.raw), (today.status, &today.raw));
    let sent = |h: &Harness| cell(h).hits().last().expect("asked").body.clone();
    assert_eq!(sent(&h), sent(&old));
    for body in [
        json!({"device_id": ""}),
        json!({"x": 1}),
        json!({"thread_id": 7}),
    ] {
        let r = ask(body.clone()).await;
        let today = o.post("/v1/workflows/active", body).await;
        assert_eq!((r.status, &r.raw), (today.status, &today.raw));
    }

    // Without the form's name in the header the two fields aren't looked at,
    // right or wrong: the list of today, and the cell isn't asked for more.
    for mut body in [
        good.clone(),
        json!({"blocks_v1": true}),
        json!({"computer": null}),
        json!({"blocks_v1": "x", "computer": 7}),
    ] {
        for headers in [
            &[][..],
            &[(CLIENT_CAPABILITIES_HEADER, "optional_max_turns")],
        ] {
            let r = c
                .post_with_headers("/v1/workflows/active", body.clone(), headers)
                .await;
            assert_eq!((r.status, &r.raw), (today.status, &today.raw), "{body}");
            let hit = &sent(&h);
            assert_eq!((hit.get("blocks_v1"), hit.get("computer")), (None, None));
        }
        body["x"] = json!(1);
        let r = c.post("/v1/workflows/active", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }

    // One field alone, `null`, and what is no id.
    let asked = cell(&h).hits_on(PATH_ACTIVE).len();
    for body in [
        json!({"blocks_v1": true}),
        json!({"computer": COMPUTER}),
        json!({"blocks_v1": null}),
        json!({"computer": null}),
        json!({"blocks_v1": null, "computer": null}),
        json!({"blocks_v1": null, "computer": COMPUTER}),
        json!({"blocks_v1": true, "computer": null}),
        json!({"blocks_v1": false, "computer": COMPUTER}),
        json!({"blocks_v1": 1, "computer": COMPUTER}),
        json!({"blocks_v1": true, "computer": "my computer"}),
    ] {
        let r = ask(body.clone()).await;
        right(
            &body.to_string(),
            &r,
            &json!({"status": 400, "code": "invalid_state"}),
        );
    }
    assert_eq!(cell(&h).hits_on(PATH_ACTIVE).len(), asked);

    // Somebody else sees none of them.
    let r = send(&q, "active", &good).await;
    assert_eq!(ids_of(&r), json!([]));
    // A run that can't be read whole is there with its id.
    cell(&h).blocks(|s| s.damaged.insert(second.into()));
    let r = ask(good.clone()).await;
    assert_eq!(r.body["blocks_v1_runs"][1], json!({"run_id": second}));
    assert_eq!(ids_of(&r), json!([RUN, second]));
    // More than fit.
    cell(&h).blocks(|s| s.fits = 1);
    let r = ask(good.clone()).await;
    assert_eq!((ids_of(&r), &r.body["more"]), (json!([RUN]), &json!(true)));
    cell(&h).blocks(|s| s.fits = 50);
    // An ended one is gone.
    send(&c, "end", &json!({"run_id": second})).await;
    assert_eq!(ids_of(&ask(good.clone()).await), json!([RUN]));
    // One that was over before the damage: nobody can tell, so it is named,
    // and the rest comes as usual. Ended once more, it is surely over.
    let third = "00000000-0000-4000-8000-000000000003";
    let mut m = start();
    m["run_id"] = json!(third);
    send(&c, "start", &m).await;
    let mut m = look();
    m["run_id"] = json!(third);
    m["result"] = json!("stopped");
    m["state"] = json!({});
    let r = send(&c, "report", &m).await;
    right("over", &r, &json!({"status": 200, "ended": "stopped"}));
    let before = ask(good.clone()).await.body;
    assert_eq!(before["blocks_v1_runs"].as_array().map(Vec::len), Some(1));
    cell(&h).blocks(|s| s.damaged.insert(third.into()));
    let mut with_it = before.clone();
    let runs = with_it["blocks_v1_runs"].as_array_mut().expect("runs");
    runs.insert(0, json!({"run_id": third}));
    assert_eq!(ask(good.clone()).await.body, with_it);
    for message in ["report", "where"] {
        let m = if message == "report" {
            m.clone()
        } else {
            json!({"run_id": third})
        };
        cannot_read(message, &send(&c, message, &m).await);
    }
    let r = send(&c, "end", &json!({"run_id": third})).await;
    assert_eq!(r.body, json!({"run_id": third, "ended": "cancelled"}));
    assert_eq!(ask(good.clone()).await.body, before);
    // A run that names somebody else too: no list at all for these two, and
    // everybody else gets theirs. So does everybody if nobody is named.
    also_names(&h, RUN, "seat-q");
    cannot_read("named", &ask(good.clone()).await);
    cannot_read("named too", &send(&q, "active", &good).await);
    let r = h.client("tenant-1", "seat-r").await;
    let r = send(&r, "active", &good).await;
    assert_eq!((r.status, ids_of(&r)), (StatusCode::OK, json!([])));
    cell(&h).blocks(|s| s.two_people.clear());
    cell(&h).blocks(|s| {
        s.nobodys
            .insert("00000000-0000-4000-8000-000000000005".into())
    });
    assert_eq!(ask(good.clone()).await.body, before);
    // No answer at all is another matter, and an older app is told as today.
    cell(&h).fail_next_with(503);
    unclear("no answer", &ask(good.clone()).await);
    cell(&h).fail_next_with(500);
    assert_eq!(ask(json!({})).await.status, StatusCode::BAD_GATEWAY);
}

/// What the cell says of a run is looked at too. No run is left out
/// silently.
#[tokio::test]
async fn an_open_run_the_gateway_cannot_read_is_named_or_the_list_fails() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let active = "/v1/workflows/active";
    let send = json!({"blocks_v1": true, "computer": COMPUTER});
    let whole = json!({"run_id": RUN, "flow": "sample-flow", "version": "2.0.0", "block": "look",
                       "on_this_computer": true});
    let answer = |runs: Value, more: Value| {
        json!({"protocol_version": "v2", "runs": [], "more": false,
               "blocks_v1_runs": runs, "blocks_v1_more": more})
    };
    for (k, v) in [
        ("flow", json!("Private words")),
        ("version", json!(null)),
        ("block", json!(7)),
        ("block", json!("Private words")),
        ("on_this_computer", json!("yes")),
        ("title", json!("Private words")),
    ] {
        let mut run = whole.clone();
        run[k] = v;
        cell(&h).fail_next_with_body(200, answer(json!([run]), json!(false)));
        let r = c.post_with_headers(active, send.clone(), &NEW_APP).await;
        assert_eq!(r.body["blocks_v1_runs"], json!([{"run_id": RUN}]), "{k}");
    }
    for (runs, more) in [
        (json!([{"flow": "sample-flow"}]), json!(false)),
        (json!([{"run_id": "Private words"}]), json!(false)),
        (json!(["x"]), json!(false)),
        (json!(null), json!(false)),
        (json!([]), json!(null)),
    ] {
        cell(&h).fail_next_with_body(200, answer(runs.clone(), more.clone()));
        let r = c.post_with_headers(active, send.clone(), &NEW_APP).await;
        cannot_read(&format!("{runs} {more}"), &r);
    }
    // An answer is an object. A list of its values isn't one, also where the
    // new runs are all that is asked for: after the subscription has ended,
    // and by an app that is too old.
    let old = Harness::with(Options {
        min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
        ..on()
    });
    let o = old.client("tenant-1", "seat-p").await;
    let agent = [("user-agent", "tamma-desktop/0.1.86"), NEW_APP[0]];
    for body in [
        json!([[], false]),
        json!([[whole], false]),
        json!([]),
        json!(null),
        json!({"blocks_v1_runs": []}),
    ] {
        for (h, who, headers) in [
            (&h, &c, &NEW_APP[..]),
            (&h, &lapsed(&c), &NEW_APP[..]),
            (&old, &o, &agent[..]),
        ] {
            cell(h).fail_next_with_body(200, body.clone());
            let r = who.post_with_headers(active, send.clone(), headers).await;
            cannot_read(&body.to_string(), &r);
        }
    }
    // A cell from before the form, or without the list, can't say that there
    // are none, whoever asks. An older app is answered as before.
    let h = Harness::with(on());
    let c = h.client("tenant-1", "seat-p").await;
    let today = json!({"protocol_version": "v2", "runs": [{"x": 1}], "more": false});
    for (h, who, headers) in [
        (&h, &c, &NEW_APP[..]),
        (&h, &lapsed(&c), &NEW_APP[..]),
        (&old, &o, &agent[..]),
    ] {
        let ask = || who.post_with_headers(active, send.clone(), headers);
        unclear("a cell from before the form", &ask().await);
        cell(h).fail_next_with_body(200, today.clone());
        unclear("only today's fields", &ask().await);
        cell(h).fail_next_with(404);
        unclear("no such path", &ask().await);
        cell(h).fail_next_with_error(404, "unknown_instance");
        unclear("404 with a code", &ask().await);
        // What a cell can't read stays the plain 500.
        cell(h).fail_next_with(500);
        cannot_read("a fault", &ask().await);
    }
    let r = c.post(active, json!({})).await;
    assert_eq!((r.status, &r.body["runs"]), (StatusCode::OK, &json!([])));
    // One of two cells knows the form: the other one may have runs too.
    let second = h.pools.as_ref().expect("pools").another_desktop("a-second");
    second.set_clock(h.clock());
    second.knows_blocks(3);
    let more = second.registration();
    h.state.cells.seed_cell(&more).expect("cell");
    let r = c.post_with_headers(active, send, &NEW_APP).await;
    unclear("one of two", &r);
}

/// A person who doesn't pay any more still finds the runs that `where` and
/// `end` answer for. What the list has today stays refused.
#[tokio::test]
async fn the_list_of_open_runs_after_the_subscription_has_ended() {
    let file = shared("open-runs");
    let good = file["send"].clone();
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    let gone = lapsed(&c);
    let ask = |body: Value| {
        let gone = &gone;
        async move { send(gone, "active", &body).await }
    };
    let want = json!({"protocol_version": "v2", "more": false,
                      "blocks_v1_runs": [file["answer"]["blocks_v1_runs"][0]]});
    // No list of today's runs, so nobody takes it for an empty one.
    assert_eq!(ask(good.clone()).await.body, want);
    // Nor does a fault in those keep the new ones back.
    let mut a = json!({"protocol_version": "v2", "runs": [{"x": 1}], "more": true,
                       "blocks_v1_more": false});
    a["blocks_v1_runs"] = want["blocks_v1_runs"].clone();
    cell(&h).fail_next_with_body(200, a);
    assert_eq!(ask(good.clone()).await.body, want);
    let second = "9b2d7f10-6c3e-4f58-8a41-1e5a7c0d2b33";
    let mut m = start();
    m["run_id"] = json!(second);
    send(&c, "start", &m).await;
    cell(&h).blocks(|s| s.fits = 1);
    let r = ask(good.clone()).await;
    assert_eq!((ids_of(&r), &r.body["more"]), (json!([RUN]), &json!(true)));
    cell(&h).blocks(|s| {
        s.fits = 50;
        s.runs.remove(second);
    });
    also_names(&h, RUN, "seat-x");
    cannot_read("named with somebody else", &ask(good.clone()).await);
    cell(&h).blocks(|s| s.two_people.clear());

    let mut new = start();
    new["run_id"] = json!("00000000-0000-4000-8000-000000000002");
    let not_paid = json!({"status": 403, "code": "ENTITLEMENT.TAMMA_AI_REQUIRED"});
    right("start", &send(&gone, "start", &new).await, &not_paid);
    assert_eq!(cell(&h).blocks(|s| s.runs.len()), 1);

    // The request of an older app: as today, whatever is in it.
    let asked = cell(&h).hit_count();
    let before = Harness::new();
    let b = before.client("tenant-1", "seat-p").await;
    for body in [
        json!({}),
        json!({"x": 1}),
        json!([]),
        json!({"thread_id": 7}),
    ] {
        let r = ask(body.clone()).await;
        let today = lapsed(&b).post("/v1/workflows/active", body).await;
        assert_eq!((r.status, &r.raw), (today.status, &today.raw));
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let r = gone.post("/v1/workflows/active", good.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "not named: {}", r.body);
    // Switched off, the new fields change nothing.
    let r = send(&lapsed(&b), "active", &good).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    // Sign-in and computer's key are checked, and only the Desktop has it.
    let unknown = Client {
        device_id: "dev-unknown".into(),
        ..lapsed(&c)
    };
    let r = send(&unknown, "active", &good).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    let web = h.client_on("tenant-1", "seat-w", CellPool::Saas).await;
    let web = Client {
        bearer: h.bearer_on("tenant-1", "seat-w", SeatTier::Free, false, CellPool::Saas),
        ..web
    };
    let r = send(&web, "active", &good).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let wrong = json!({"status": 400, "code": "invalid_state"});
    right("one", &ask(json!({"blocks_v1": true})).await, &wrong);
    assert_eq!(cell(&h).hit_count(), asked);
    let q = h.client("tenant-1", "seat-q").await;
    let r = send(&lapsed(&q), "active", &good).await;
    assert_eq!((r.status, ids_of(&r)), (StatusCode::OK, json!([])));

    // The limits of today hold for it. The first call registers the computer.
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 2,
            per_second: 0.001,
        },
        ..on()
    });
    cell(&h).knows_blocks(3);
    let c = h.client("tenant-1", "seat-p").await;
    for status in [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
        let r = send(&lapsed(&c), "active", &good).await;
        assert_eq!(r.status, status, "{}", r.body);
    }
}

/// A request for the open runs whose body never ends: the answer comes
/// without it, or not at all.
async fn without_body(c: &Client<'_>, headers: &[(&str, &str)]) -> StatusCode {
    let active = path("active");
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(&active)
        .header("authorization", format!("Bearer {}", c.bearer))
        .header("content-type", "application/json")
        .header(DPOP_HEADER, c.proof("POST", &active));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let never = stream::pending::<Result<Bytes, std::io::Error>>();
    let req = req.body(Body::from_stream(never)).expect("request");
    let answer = tokio::time::timeout(Duration::from_secs(3), c.h.send(req));
    answer.await.expect("an answer without the body").status
}

/// So often each of these was counted.
fn counted(h: &Harness) -> [u64; 4] {
    let all = h.state.metrics.render(0, 0);
    [
        "entitlement_denied",
        "auth_failures",
        "rate_limited",
        "anomaly_blocked",
    ]
    .map(|k| {
        let name = format!("tamma_brain_{k}_total ");
        let mut lines = all.lines().filter_map(|l| l.strip_prefix(&name));
        lines.next().expect("counted").parse().expect("a number")
    })
}

const TOO_OLD: (&str, &str) = ("user-agent", "tamma-desktop/0.1.86");

/// Whether somebody without the subscription, or with an older app, asks for
/// the new list is in the body. It is read only after the sign-in, the block,
/// the limit on requests and the proof of the device.
#[tokio::test]
async fn the_body_for_the_open_runs_is_read_after_every_check_of_who_asks() {
    for (pays, headers) in [
        (false, vec![NEW_APP[0]]),
        (true, vec![NEW_APP[0], TOO_OLD]),
        (false, vec![NEW_APP[0], TOO_OLD]),
    ] {
        let h = Harness::with(Options {
            min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
            rate: RateConfig {
                // One is for the sign-up of the computer.
                burst: 4,
                per_second: 0.001,
            },
            ..on()
        });
        cell(&h).knows_blocks(3);
        let c = h.client("tenant-1", "seat-p").await;
        let c = if pays { c } else { lapsed(&c) };
        let with = |bearer: &str, device_id: &str| Client {
            h: &h,
            bearer: bearer.into(),
            device: c.device.clone(),
            device_id: device_id.into(),
        };
        let signed_out = with("nobody", &c.device_id);
        let status = without_body(&signed_out, &headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let unknown = with(&c.bearer, "dev-unknown");
        let status = without_body(&unknown, &headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(counted(&h), [0, 2, 0, 0]);
        // Each request takes one from the limit: two are left.
        let good = shared("open-runs")["send"].clone();
        for (body, status) in [
            (good, StatusCode::OK),
            // Of today's list alone: the version first, then the subscription.
            (
                json!({}),
                match headers.len() {
                    1 => StatusCode::FORBIDDEN,
                    _ => StatusCode::UPGRADE_REQUIRED,
                },
            ),
        ] {
            let r = c.post_with_headers(&path("active"), body, &headers).await;
            assert_eq!(r.status, status, "{}", r.body);
        }
        let unpaid = u64::from(headers.len() == 1);
        assert_eq!(counted(&h), [unpaid, 2, 0, 0]);
        let status = without_body(&c, &headers).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(counted(&h), [unpaid, 2, 1, 0]);
        // And a blocked seat.
        while h
            .state
            .anomaly
            .record("tenant-1/seat-p", Signal::AuthFailure, h.now())
            .is_ok()
        {}
        let status = without_body(&c, &headers).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(counted(&h), [unpaid, 2, 1, 1]);
    }
}

/// For an app that doesn't name the form the order is the old one, and so is
/// what counts: the version, the sign-in, the subscription, the block, the
/// limit on requests, the device, and then the body.
#[tokio::test]
async fn the_order_of_refusals_of_an_app_of_today_stays() {
    for blocks_v1 in [false, true] {
        let h = Harness::with(Options {
            min_desktop_version: Some(PlainVersion::new(0, 1, 87)),
            rate: RateConfig {
                burst: 3,
                per_second: 0.001,
            },
            blocks_v1,
            ..Options::default()
        });
        let c = h.client("tenant-1", "seat-p").await;
        let gone = lapsed(&c);
        let with = |bearer: &str, device_id: &str| Client {
            h: &h,
            bearer: bearer.into(),
            device: c.device.clone(),
            device_id: device_id.into(),
        };
        let nobody = with("nobody", &c.device_id);
        let gone_unknown = with(&gone.bearer, "dev-unknown");
        let unknown = with(&c.bearer, "dev-unknown");
        let other = (CLIENT_CAPABILITIES_HEADER, "optional_max_turns");
        for (who, headers, status, counts) in [
            (&nobody, vec![TOO_OLD], 426, [0, 0, 0, 0]),
            (&nobody, vec![other], 401, [0, 1, 0, 0]),
            // More often than the limit: it isn't asked.
            (&gone_unknown, vec![], 403, [1, 1, 0, 0]),
            (&gone_unknown, vec![other], 403, [2, 1, 0, 0]),
            (&gone, vec![], 403, [3, 1, 0, 0]),
            (&gone, vec![TOO_OLD], 426, [3, 1, 0, 0]),
            (&unknown, vec![], 401, [3, 2, 0, 0]),
        ] {
            let got = without_body(who, &headers).await;
            assert_eq!(got.as_u16(), status, "{headers:?}");
            assert_eq!(counted(&h), counts, "{headers:?}");
        }
        // One was left, and a wrong body takes it.
        let r = c.post(&path("active"), json!({"x": 1})).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        assert_eq!(without_body(&unknown, &[]).await.as_u16(), 429);
        assert_eq!(counted(&h), [3, 2, 1, 0]);
        while h
            .state
            .anomaly
            .record("tenant-1/seat-p", Signal::AuthFailure, h.now())
            .is_ok()
        {}
        assert_eq!(without_body(&c, &[]).await.as_u16(), 429);
        assert_eq!(counted(&h), [3, 2, 1, 1]);
        assert_eq!(without_body(&gone, &[]).await.as_u16(), 403);
        assert_eq!(counted(&h), [4, 2, 1, 1]);
        assert_eq!(cell(&h).hits_on(PATH_ACTIVE).len(), 0);
    }
}

/// An old message that names a run of the new way.
#[tokio::test]
async fn an_old_message_for_a_new_run_is_refused() {
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    open(&c).await;
    cell(&h).fail_next_with_error(409, "other_way");
    let r = c
        .post("/v1/workflows/open/cancel", json!({"run_id": RUN}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["message"], "conflict: other_way");
}

/// Production's own settings don't name the switch.
#[test]
fn no_deployment_switches_it_on() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    for file in [
        "deploy/docker-compose.cells.yml",
        ".github/workflows/deploy-hetzner.yml",
    ] {
        let text = std::fs::read_to_string(format!("{root}/{file}")).expect("file");
        assert!(
            text.contains("TAMMA_BRAIN_MIN_DESKTOP_VERSION_START"),
            "{file}"
        );
        assert!(!text.contains("TAMMA_BRAIN_BLOCKS_V1"), "{file}");
    }
}
