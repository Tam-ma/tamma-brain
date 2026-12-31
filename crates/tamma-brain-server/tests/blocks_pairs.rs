//! What the gateway notices in an answer of `blocks.v1`, gone through by a
//! machine. `tests/blocks-v1/pairs.json` has genuine pairs of the form's
//! reference server: what `where` said and what the same start gets after
//! it, or a report and what it gets. All of them pass. Then ONE thing in the
//! second answer is changed at a time, everywhere the gateway reads.
//!
//! `judge` says of each CHANGED answer whether the server could have said it.
//! If not, the gateway has to refuse it. If so, the gateway has to let it
//! through, or it would stop a healthy run; and why it can't know better
//! stands in [`CANT_KNOW`], where no line is there for nothing. The same for
//! two changes at once and for any two answers about one flow.

mod common;
#[path = "blocks_pairs/judge.rs"]
mod judge;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
};

use axum::http::StatusCode;
use common::{blocks::shared, *};
use serde_json::{json, Map, Value};
use tamma_brain_core::limits::RateConfig;
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

const NEW_APP: [(&str, &str); 1] = [(CLIENT_CAPABILITIES_HEADER, "optional_max_turns, blocks_v1")];
const ANOTHER_ID: &str = "0a1b2c3d-1111-4222-8333-444455556666";
/// So many threads, each with a gateway of its own.
const LANES: usize = 4;

/// Reason, and in which answers (as they are after the change), at which
/// place, by which change the gateway can't know better.
type Entry = (
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, &'static [&'static str])],
);

const VALUE: &str = "another value";
const KIND: &str = "another kind";
const LESS: &str = "left out";
const MORE: &str = "added";
const FROM: &str = "from another";

const CANT_KNOW: &[Entry] = &[
    (
        "The run can have gone on further, and a way can lead back to the same block.",
        &["report, further on, another block", "report, further on, cancelled", "report, further on, ended", "report, further on, same block", "report, further on, stopped", "report, next number, another block", "report, next number, cancelled", "report, next number, ended", "report, next number, same block", "report, next number, stopped", "report, same number, cancelled", "report, same number, ended", "report, same number, stopped", "report, two on, another block", "report, two on, cancelled", "report, two on, ended", "report, two on, same block", "report, two on, stopped", "start, further on, another block", "start, further on, cancelled", "start, further on, ended", "start, further on, same block", "start, further on, stopped", "start, next number, another block", "start, next number, cancelled", "start, next number, ended", "start, next number, same block", "start, next number, stopped", "start, same number, same block", "start, same number, stopped", "start, two on, another block", "start, two on, cancelled", "start, two on, ended", "start, two on, same block", "start, two on, stopped"],
        &[("number", &[VALUE])],
    ),
    (
        "How it ended follows from the ways and the report before it. The gateway works out no way.",
        &["report, further on, cancelled", "report, further on, ended", "report, further on, stopped", "report, next number, cancelled", "report, next number, ended", "report, next number, stopped", "report, same number, cancelled", "report, same number, cancelled, stopped reported", "report, same number, ended", "report, same number, stopped", "report, same number, stopped, stopped reported", "report, two on, cancelled", "report, two on, ended", "report, two on, stopped", "start, further on, cancelled", "start, further on, ended", "start, further on, stopped", "start, next number, cancelled", "start, next number, ended", "start, next number, stopped", "start, same number, cancelled", "start, same number, ended", "start, same number, stopped", "start, two on, cancelled", "start, two on, ended", "start, two on, stopped"],
        &[("ended", &[VALUE])],
    ),
    (
        "A report of its own block since then can have changed it, within what it is declared to hold.",
        &["report, further on, another block", "report, further on, cancelled", "report, further on, ended", "report, further on, same block", "report, further on, stopped", "report, next number, another block", "report, next number, cancelled", "report, next number, ended", "report, next number, stopped", "report, same number, cancelled", "report, same number, cancelled, stopped reported", "report, same number, ended", "report, same number, stopped, stopped reported", "report, two on, another block", "report, two on, cancelled", "report, two on, ended", "report, two on, same block", "report, two on, stopped", "start, further on, another block", "start, further on, cancelled", "start, further on, ended", "start, further on, same block", "start, further on, stopped", "start, next number, another block", "start, next number, cancelled", "start, next number, ended", "start, next number, stopped", "start, same number, ended", "start, same number, stopped", "start, two on, another block", "start, two on, cancelled", "start, two on, ended", "start, two on, same block", "start, two on, stopped"],
        &[("state", &[FROM])],
    ),
    (
        "A report of its own block since then can have changed it, within what it is declared to hold.",
        &["report, further on, another block", "report, further on, cancelled", "report, further on, ended", "report, further on, same block", "report, further on, stopped", "report, next number, ended", "report, next number, stopped", "report, two on, another block", "report, two on, cancelled", "report, two on, ended", "report, two on, same block", "report, two on, stopped"],
        &[("state, a reported one", &[VALUE])],
    ),
    (
        "A report of its own block since then can have changed it, within what it is declared to hold.",
        &["report, further on, another block", "report, next number, another block", "report, two on, another block", "start, further on, another block", "start, two on, another block"],
        &[("state, of the block after", &[VALUE])],
    ),
    (
        "A report of its own block since then can have changed it, within what it is declared to hold.",
        &["start, further on, another block", "start, further on, cancelled", "start, further on, ended", "start, further on, same block", "start, further on, stopped", "start, next number, another block", "start, next number, cancelled", "start, next number, ended", "start, next number, stopped", "start, same number, ended", "start, same number, stopped", "start, two on, another block", "start, two on, cancelled", "start, two on, ended", "start, two on, same block", "start, two on, stopped"],
        &[("state, of the block before", &[VALUE])],
    ),
    (
        "A report of its own block since then can have changed it, within what it is declared to hold.",
        &["start, further on, another block", "start, further on, cancelled", "start, further on, ended", "start, further on, same block", "start, further on, stopped", "start, next number, ended", "start, next number, stopped", "start, two on, another block", "start, two on, cancelled", "start, two on, ended", "start, two on, same block", "start, two on, stopped"],
        &[("state, of no block at hand", &[VALUE])],
    ),
    (
        "A report doesn't know what other fields the flow has, nor of what kind.",
        &["report, further on, another block", "report, further on, cancelled", "report, further on, ended", "report, further on, same block", "report, further on, stopped", "report, next number, another block", "report, next number, cancelled", "report, next number, ended", "report, next number, stopped", "report, same number, cancelled", "report, same number, cancelled, stopped reported", "report, same number, ended", "report, same number, stopped", "report, same number, stopped, stopped reported", "report, two on, another block", "report, two on, cancelled", "report, two on, ended", "report, two on, same block", "report, two on, stopped"],
        &[("state, of no block at hand", &[MORE, KIND, VALUE, LESS])],
    ),
    (
        "A report doesn't know what other fields the flow has, nor of what kind.",
        &["report, further on, another block", "report, further on, cancelled", "report, further on, ended", "report, further on, same block", "report, further on, stopped", "report, next number, another block", "report, next number, cancelled", "report, next number, stopped", "report, same number, cancelled", "report, same number, cancelled, stopped reported", "report, same number, ended", "report, same number, stopped, stopped reported", "report, two on, another block", "report, two on, cancelled", "report, two on, ended", "report, two on, same block", "report, two on, stopped"],
        &[("state", &[VALUE])],
    ),
    (
        "A person ended the run before the report came, so nobody looked at what it says.",
        &["report, same number, cancelled"],
        &[("state, a reported one", &[KIND, VALUE, LESS])],
    ),
    (
        "It follows from the ways and the counters. The gateway works out no way.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block", "start, further on, another block", "start, further on, same block", "start, next number, another block", "start, two on, another block", "start, two on, same block"],
        &[("at_limit", &[FROM]), ("at_limit.*", &[MORE])],
    ),
    (
        "It follows from the ways and the counters. The gateway works out no way.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block", "start, further on, another block", "start, next number, another block", "start, two on, another block"],
        &[("ends_as_done", &[VALUE])],
    ),
    (
        "It follows from the ways and the counters. The gateway works out no way.",
        &["report, further on, another block", "report, further on, same block", "start, further on, same block"],
        &[("at_limit", &[VALUE]), ("at_limit.*", &[VALUE])],
    ),
    (
        "It follows from the ways and the counters. The gateway works out no way.",
        &["report, further on, same block", "report, two on, same block", "start, further on, another block"],
        &[("ends_as_done", &[FROM])],
    ),
    (
        "A report doesn't know what belongs to the version. An answer before it would, and there it is compared.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block"],
        &[("app_parts", &[VALUE]), ("definition.state.*.max", &[VALUE]), ("definition.state.*.min", &[VALUE]), ("form_version", &[VALUE]), ("parts.*", &[MORE, VALUE]), ("piece", &[VALUE]), ("settings.*", &[MORE, VALUE]), ("texts.*", &[MORE, VALUE])],
    ),
    (
        "A report doesn't know what belongs to the version. An answer before it would, and there it is compared.",
        &["report, further on, another block", "report, next number, another block"],
        &[("definition.state.*", &[LESS]), ("definition.state.*.values.*", &[MORE, VALUE, LESS])],
    ),
    (
        "A report doesn't know what belongs to the version. An answer before it would, and there it is compared.",
        &["report, further on, another block", "report, next number, another block", "report, two on, another block"],
        &[("definition.state", &[VALUE]), ("definition.state.*", &[MORE])],
    ),
    (
        "A report doesn't know what belongs to the version. An answer before it would, and there it is compared.",
        &["report, next number, another block", "report, two on, another block"],
        &[("settings", &[FROM]), ("texts", &[FROM])],
    ),
    (
        "Another block than before has its own.",
        &["start, further on, another block", "start, next number, another block"],
        &[("definition.state.*", &[MORE])],
    ),
    (
        "Another block than before has its own.",
        &["start, further on, another block", "start, next number, another block", "start, two on, another block"],
        &[("definition.state", &[VALUE]), ("definition.state.*.max", &[VALUE]), ("definition.state.*.min", &[VALUE]), ("parts.*", &[MORE]), ("settings.*", &[MORE, VALUE]), ("texts.*", &[MORE, VALUE])],
    ),
    (
        "Another block than before has its own.",
        &["start, next number, another block"],
        &[("definition.state.*", &[LESS])],
    ),
    (
        "Another block than before has its own.",
        &["start, next number, another block", "start, two on, another block"],
        &[("settings", &[FROM]), ("texts", &[FROM])],
    ),
    (
        "A later form can have a type this gateway doesn't know. No run may stop because of it.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block", "start, further on, another block", "start, next number, another block", "start, two on, another block"],
        &[("definition.state.*.type", &[VALUE])],
    ),
    (
        "Only handed on to the app. Its form was checked when the flow was published.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block"],
        &[("parts.*", &[KIND]), ("parts.*, inside", &[MORE, VALUE])],
    ),
    (
        "Only handed on to the app. Its form was checked when the flow was published.",
        &["report, further on, another block", "report, further on, same block", "report, next number, another block", "report, two on, another block", "report, two on, same block", "start, further on, another block", "start, next number, another block", "start, two on, another block"],
        &[("definition.inside.loops", &[KIND, VALUE, LESS]), ("definition.inside.loops, inside", &[MORE, VALUE]), ("definition.inside.made_up", &[MORE]), ("definition.inside.on_message", &[KIND, VALUE, LESS]), ("definition.inside.on_message, inside", &[MORE, VALUE]), ("definition.inside.stages", &[VALUE]), ("definition.inside.stages.*", &[MORE, VALUE, LESS]), ("definition.inside.stages.*, inside", &[MORE, VALUE]), ("definition.made_up", &[MORE]), ("definition.options", &[VALUE]), ("definition.routes.*", &[KIND, VALUE]), ("definition.routes.*, inside", &[MORE, VALUE]), ("definition.state.*.default", &[KIND, VALUE, LESS]), ("definition.state.*.made_up", &[MORE]), ("definition.state.*.used_by", &[KIND, VALUE, LESS]), ("definition.state.*.used_by.*", &[MORE, KIND, VALUE]), ("definition.state.*.why", &[KIND, VALUE, LESS]), ("definition.title", &[KIND, VALUE, LESS]), ("settings.*", &[KIND]), ("settings.*, inside", &[MORE, VALUE]), ("texts.*", &[KIND]), ("texts.*, inside", &[MORE, VALUE])],
    ),
    (
        "Only handed on to the app. Its form was checked when the flow was published.",
        &["report, further on, another block", "report, next number, another block"],
        &[("definition.state.*.values", &[VALUE])],
    ),
    (
        "Only handed on to the app. Its form was checked when the flow was published.",
        &["report, next number, another block", "start, next number, another block"],
        &[("definition.state.*.of", &[KIND, VALUE, LESS])],
    ),
];

/// One pair, whole.
struct Pair {
    message: String,
    send: Value,
    before: Option<Value>,
    after: Value,
    change: bool,
}

/// The pairs, and all open and ended answers of each flow.
fn pairs() -> (Vec<Pair>, BTreeMap<String, Vec<Value>>) {
    let all = match std::env::var("BLOCKS_PAIRS") {
        Ok(path) => serde_json::from_str(&std::fs::read_to_string(path).expect("file")),
        Err(_) => Ok(shared("pairs")),
    };
    let all: Value = all.expect("json");
    let answers: Vec<Value> = all["answers"]
        .as_array()
        .expect("answers")
        .iter()
        .map(|a| {
            let mut a = a.clone();
            if let Some(block) = a["block"].as_str() {
                let key = format!("{}/{block}", a["flow"].as_str().expect("flow"));
                let with = all["blocks"][key].as_object().expect("block").clone();
                a.as_object_mut().expect("answer").extend(with);
            }
            a
        })
        .collect();
    let at = |v: &Value| usize::try_from(v.as_u64().expect("index")).expect("index");
    let pairs = all["pairs"]
        .as_array()
        .expect("pairs")
        .iter()
        .map(|p| Pair {
            message: p["message"].as_str().expect("message").into(),
            send: all["sends"][at(&p["send"])].clone(),
            before: p.get("before").map(|b| answers[at(b)].clone()),
            after: answers[at(&p["after"])].clone(),
            change: p["change"] == true,
        });
    let pairs = pairs.collect();
    let mut flows: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for a in answers {
        let flow = a["flow"].as_str().expect("flow").to_string();
        flows.entry(flow).or_default().push(a);
    }
    (pairs, flows)
}

fn harness() -> Harness {
    let h = Harness::with(Options {
        blocks_v1: true,
        rate: RateConfig {
            burst: 1_000_000,
            per_second: 1_000_000.0,
        },
        ..Options::default()
    });
    h.pools.as_ref().expect("cells").desktop.knows_blocks(3);
    h
}

/// The app sends the message of the pair, and the cell says `before` to the
/// look and `after` to the message. Whether the app gets `after`.
async fn passes(c: &Client<'_>, p: &Pair, before: Option<&Value>, after: &Value) -> bool {
    let cell = &c.h.pools.as_ref().expect("cells").desktop;
    match before {
        Some(b) => {
            cell.fail_next_with_text(200, b.to_string());
            cell.answer_after(200, after.clone());
        }
        None => cell.fail_next_with_text(200, after.to_string()),
    }
    let path = format!("/v1/runs/{}", p.message);
    let r = c.post_with_headers(&path, p.send.clone(), &NEW_APP).await;
    match r.status {
        StatusCode::OK => assert_eq!(&r.body, after),
        s => assert_eq!(
            (s, &r.body["code"]),
            (StatusCode::SERVICE_UNAVAILABLE, &json!("CELL.UNAVAILABLE"))
        ),
    }
    r.status == StatusCode::OK
}

/// `work` for each lane, in a thread of its own.
fn in_lanes<T: Send, F: Future<Output = T>>(work: impl Fn(usize) -> F + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let start = |lane| {
            let work = &work;
            s.spawn(move || {
                let mut one = tokio::runtime::Builder::new_current_thread();
                let one = one.enable_all().build().expect("runtime");
                one.block_on(work(lane))
            })
        };
        let lanes: Vec<_> = (0..LANES).map(start).collect();
        let done = lanes.into_iter().map(|l| l.join().expect("a lane"));
        done.collect()
    })
}

/// What kind of answer it is to what is known, in words.
fn situation(p: &Pair, after: &Value) -> String {
    let was = p.before.as_ref().unwrap_or(&p.send);
    let ahead = after["number"].as_i64().expect("number") - was["number"].as_i64().expect("n");
    let ahead = ["same number", "next number", "two on", "further on"]
        [usize::try_from(ahead.min(3)).expect("not back")];
    let end = match after["ended"].as_str() {
        Some(end @ ("stopped" | "cancelled")) => end,
        Some(_) => "ended",
        None if was["block"] == after["block"] => "same block",
        None => "another block",
    };
    let mut s = format!("{}, {ahead}, {end}", p.message);
    if was.get("ended").is_some() {
        s += ", ended before";
    }
    if p.send["result"] == "stopped" {
        s += ", stopped reported";
    }
    s
}

/// What kind of value it is. A run id can be empty.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "id",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(s) if s.len() == 36 && s.contains('-') => "id",
        Value::String(_) => "text",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
    }
}

/// Other values of the same kind.
fn others(v: &Value) -> Vec<Value> {
    match v {
        Value::Null => vec![json!(ANOTHER_ID)],
        Value::Bool(b) => vec![json!(!b)],
        Value::Number(n) => {
            let n = n.as_i64().expect("whole");
            vec![json!(n - 1), json!(n + 1)]
        }
        Value::String(_) if kind(v) == "id" => vec![json!(ANOTHER_ID), Value::Null],
        Value::String(s) => match s.bytes().last() {
            // A version or a form version.
            Some(d @ b'0'..=b'8') => vec![json!(format!("{}{}", &s[..s.len() - 1], d - b'0' + 1))],
            _ => vec![json!(format!("{s}x"))],
        },
        Value::Array(l) => {
            let turned: Vec<_> = l.iter().rev().cloned().collect();
            vec![turned.into(), json!([])]
        }
        Value::Object(_) => vec![json!({})],
    }
}

type Path = Vec<String>;

/// The place as the list names it.
fn place(p: &Pair, path: &[String]) -> String {
    let is =
        |a: Option<&Value>, f: &str| a.is_some_and(|a| a["definition"]["state"].get(f).is_some());
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let (first, deep) = match path[..] {
        ["state"] => return "state".into(),
        ["state", f] => {
            // Whose field it is, as far as the request can say it.
            let whose = if p.send["state"].get(f).is_some() {
                "a reported one"
            } else if is(p.before.as_ref(), f) {
                "of the block before"
            } else if is(Some(&p.after), f) {
                "of the block after"
            } else {
                "of no block at hand"
            };
            return format!("state, {whose}");
        }
        ["definition", "state", _] => return "definition.state.*".into(),
        ["definition", "state", _, k] => return format!("definition.state.*.{k}"),
        ["definition", "state", _, k, _] => return format!("definition.state.*.{k}.*"),
        ["definition", "options", _] => return "definition.options.*".into(),
        ["definition", "routes", _, ..] => ("definition.routes.*", path.len() > 3),
        ["definition", "inside", "stages", _, ..] => ("definition.inside.stages.*", path.len() > 4),
        ["definition", "inside", x, ..] if x != "stages" => {
            let deep = if path.len() > 3 { ", inside" } else { "" };
            return format!("definition.inside.{x}{deep}");
        }
        [first @ ("ends_as_done" | "at_limit"), _] => return format!("{first}.*"),
        [first @ ("parts" | "settings" | "texts" | "app_parts"), _, ..] => {
            let deep = if path.len() > 2 { ", inside" } else { "" };
            return format!("{first}.*{deep}");
        }
        _ => return path.join("."),
    };
    format!("{first}{}", if deep { ", inside" } else { "" })
}

/// Every way to change one thing at or below `path`: the path, the change,
/// and the new value (`None`: left out).
fn changes(p: &Pair, path: &Path, v: &Value, out: &mut Vec<(Path, &'static str, Option<Value>)>) {
    let below = |k: &str| {
        let mut path = path.clone();
        path.push(k.into());
        path
    };
    // Of what is only handed on, each value once.
    let deep = !path.is_empty() && place(p, path).ends_with(", inside");
    if !path.is_empty() {
        if deep {
            if !v.is_object() && !v.is_array() {
                out.push((path.clone(), VALUE, others(v).pop()));
            }
        } else {
            out.push((path.clone(), LESS, None));
            out.extend(
                others(v)
                    .into_iter()
                    .map(|o| (path.clone(), VALUE, Some(o))),
            );
            for o in [
                json!(null),
                json!(true),
                json!(1),
                json!("made_up"),
                json!([]),
                json!({}),
            ] {
                if kind(&o) != kind(v) {
                    out.push((path.clone(), KIND, Some(o)));
                }
            }
        }
    }
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                changes(p, &below(k), v, out);
            }
            if !deep {
                out.push((below("made_up"), MORE, Some(json!({}))));
                out.push((below("made_up"), MORE, Some(json!(1))));
            }
        }
        Value::Array(l) => {
            for (i, v) in l.iter().enumerate() {
                changes(p, &below(&i.to_string()), v, out);
            }
            if !deep {
                let more = below(&l.len().to_string());
                out.push((more.clone(), MORE, Some(json!("made_up"))));
                out.extend(l.first().map(|v| (more, MORE, Some(v.clone()))));
            }
        }
        _ => {}
    }
}

/// `whole` with that one thing changed.
fn changed(whole: &Value, path: &[String], to: Option<&Value>) -> Value {
    let mut whole = whole.clone();
    let (last, way) = path.split_last().expect("a place");
    let mut at = &mut whole;
    for k in way {
        at = match at {
            Value::Array(l) => &mut l[k.parse::<usize>().expect("index")],
            v => &mut v[k.as_str()],
        };
    }
    match (at, to) {
        (Value::Object(o), Some(v)) => {
            o.insert(last.clone(), v.clone());
        }
        (Value::Object(o), None) => {
            o.remove(last);
        }
        (Value::Array(l), to) => {
            let i = last.parse::<usize>().expect("index");
            match to {
                Some(v) if i == l.len() => l.push(v.clone()),
                Some(v) => l[i] = v.clone(),
                None => {
                    l.remove(i);
                }
            }
        }
        (v, _) => panic!("nothing below {v}"),
    }
    whole
}

/// All changes of the second answer of `p`, each result once: the ones made
/// up here, and what stands at the same place in another answer about the
/// same flow.
fn all_changes(p: &Pair, flow: &[Value]) -> Vec<(String, &'static str, Value)> {
    let mut made = Vec::new();
    changes(p, &Path::new(), &p.after, &mut made);
    let mut taken = BTreeSet::new();
    let whole = p.after.as_object().expect("answer");
    let state = Map::new();
    for a in flow {
        for (k, v) in a.as_object().expect("answer") {
            let path = vec![k.clone()];
            match whole.get(k) {
                None => made.push((path, MORE, Some(v.clone()))),
                Some(was) if was != v && taken.insert((k.clone(), v.to_string())) => {
                    let how = if v.is_object() || v.is_array() {
                        FROM
                    } else {
                        VALUE
                    };
                    made.push((path, how, Some(v.clone())));
                }
                Some(_) => {}
            }
        }
        // A field of another block, given to this one.
        let fields = a["definition"]["state"].as_object();
        for (f, d) in fields.unwrap_or(&state) {
            let own = p.after["definition"]["state"].as_object();
            if own.is_some_and(|own| !own.contains_key(f))
                && taken.insert((f.clone(), String::new()))
            {
                let path = ["definition", "state", f].map(String::from);
                made.push((path.into(), MORE, Some(d.clone())));
            }
        }
        for (f, v) in a["state"].as_object().unwrap_or(&state) {
            if whole["state"][f] != *v && taken.insert((format!("state.{f}"), v.to_string())) {
                made.push((vec!["state".into(), f.clone()], VALUE, Some(v.clone())));
            }
        }
    }
    let mut seen = BTreeSet::from([p.after.to_string()]);
    made.into_iter()
        .map(|(path, how, to)| {
            let after = changed(&p.after, &path, to.as_ref());
            (place(p, &path), how, after)
        })
        .filter(|(_, _, a)| seen.insert(a.to_string()))
        .collect()
}

fn listed(when: &str, place: &str, how: &str) -> Vec<(usize, String, String, String)> {
    let mut out = Vec::new();
    for (i, (_, whens, places)) in CANT_KNOW.iter().enumerate() {
        let here = places
            .iter()
            .any(|(pl, hows)| *pl == place && hows.contains(&how));
        if whens.contains(&when) && here {
            out.push((i, when.into(), place.into(), how.into()));
        }
    }
    out
}

/// Whether the gateway let `after` through, when it had to do what the judge
/// says.
async fn as_judged(c: &Client<'_>, p: &Pair, before: Option<&Value>, after: &Value) -> bool {
    let verdict = judge::possible(&p.message, &p.send, before, after);
    let passed = passes(c, p, before, after).await;
    assert_eq!(
        passed,
        verdict.is_ok(),
        "{verdict:?}: {} {}, {before:?} -> {after}",
        p.message,
        p.send
    );
    passed
}

#[test]
fn every_genuine_pair_passes() {
    let (pairs, _) = pairs();
    let lanes = in_lanes(|lane| {
        let mine = pairs.iter().skip(lane).step_by(LANES);
        async move {
            let h = harness();
            let c = h.client("tenant-1", "seat-p").await;
            for p in mine {
                let passed = as_judged(&c, p, p.before.as_ref(), &p.after).await;
                assert!(passed, "{} -> {}", p.send, p.after);
            }
        }
    });
    assert_eq!(lanes.len(), LANES);
    println!("{} genuine pairs", pairs.len());
    assert!(pairs.len() > 700);
}

/// Answers the changes above don't come to, and one like each that can be.
#[tokio::test]
async fn the_judge_says_no_to_these_too() {
    let (pairs, _) = pairs();
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let of = |flow: &str, message: &str, now: &str| {
        let p = pairs.iter().find(|p| {
            let before = p
                .before
                .as_ref()
                .map_or(1, |b| b["number"].as_i64().expect("n"));
            p.after["flow"] == flow
                && p.message == message
                && p.after["block"] == now
                && p.after["number"] == 2
                && before == 1
        });
        p.expect("a pair")
    };
    let report = of("ends-with-a-field", "report", "work");
    let sent = |k: &str, v: Value| {
        let mut m = report.send.clone();
        m[k] = v;
        m
    };
    let got = |path: &[&str], v: Value| {
        let path: Vec<_> = path.iter().map(ToString::to_string).collect();
        changed(&report.after, &path, Some(&v))
    };
    let words = |values: Value| {
        let declared = json!({"type": "word", "values": values});
        let after = got(&["definition", "state", "told"], declared);
        changed(
            &after,
            &["state".into(), "told".into()],
            Some(&json!("yes")),
        )
    };
    let mut no_word = words(json!([false]));
    no_word["state"]["told"] = json!(false);
    const RUN: &str = "3f0c8a52-1b7e-4a53-9f0e-2f6f5d0a7c11";
    let mut an_id = words(json!([RUN]));
    an_id["state"]["told"] = json!(RUN);
    let over = |ended: &str, number: i64| {
        json!({"run_id": report.after["run_id"], "flow": report.after["flow"],
               "version": report.after["version"], "state": report.after["state"],
               "number": number, "ended": ended})
    };
    let good = report.after.clone();
    let long = |n: usize| json!(format!("4.{}", "1".repeat(n - 2)));
    for (send, after, can_be) in [
        (sent("number", json!(1)), good.clone(), true),
        (sent("number", json!(0)), good.clone(), false),
        (sent("number", json!(-1)), good.clone(), false),
        (report.send.clone(), words(json!(["yes"])), true),
        (report.send.clone(), no_word, false),
        (report.send.clone(), an_id, false),
        (report.send.clone(), words(json!(["yes", "no"])), true),
        (report.send.clone(), words(json!(["yes", RUN])), false),
        (report.send.clone(), words(json!(["yes", "No"])), false),
        (report.send.clone(), got(&["form_version"], long(20)), true),
        (report.send.clone(), got(&["form_version"], long(21)), false),
        (report.send.clone(), got(&["piece"], json!(u32::MAX)), true),
        (
            report.send.clone(),
            got(&["piece"], json!(1_u64 << 32)),
            false,
        ),
        // Nobody has the server's own word as a result.
        (sent("result", json!("cancelled")), good.clone(), false),
        (
            sent("result", json!("cancelled")),
            over("completed", 1),
            false,
        ),
        (
            sent("result", json!("cancelled")),
            over("stopped", 1),
            false,
        ),
        (
            sent("result", json!("cancelled")),
            over("cancelled", 2),
            false,
        ),
        (
            sent("result", json!("cancelled")),
            over("cancelled", 1),
            true,
        ),
    ] {
        let p = Pair {
            message: "report".into(),
            send,
            before: None,
            after: after.clone(),
            change: false,
        };
        assert_eq!(
            as_judged(&c, &p, None, &after).await,
            can_be,
            "{} {after}",
            p.send
        );
    }
}

/// `names.json` comes from the shapes the form allows. Whatever a block names
/// has to come with it, and a word of the flow is never taken for a name.
#[tokio::test]
async fn what_the_shapes_name_comes_with_a_block() {
    let (pairs, _) = pairs();
    let report = pairs.iter().find(|p| {
        p.message == "report" && p.after["number"] == 2 && p.after.get("block").is_some()
    });
    let report = report.expect("a report");
    let h = harness();
    let c = h.client("tenant-1", "seat-p").await;
    let cases = shared("names");
    let mut left_out = 0;
    for case in cases.as_array().expect("cases") {
        let mut after = report.after.clone();
        for (k, v) in case["answer"].as_object().expect("answer") {
            after[k] = v.clone();
        }
        after["block"] = json!("look");
        after["at_limit"] = json!([]);
        let name = &case["name"];
        assert!(as_judged(&c, report, None, &after).await, "{name}");
        for k in ["parts", "settings", "texts"] {
            for needed in case["answer"][k].as_object().expect("names").keys() {
                let less = changed(&after, &[k.into(), needed.clone()], None);
                let passed = as_judged(&c, report, None, &less).await;
                assert!(!passed, "{name}, without {needed}");
                left_out += 1;
            }
        }
    }
    assert!(left_out > 100, "{left_out}");
}

#[test]
fn every_change_is_refused_or_can_not_be_known() {
    let (pairs, flows) = pairs();
    let chosen: Vec<_> = pairs.iter().filter(|p| p.change).collect();
    let lanes = in_lanes(|lane| {
        let mine = chosen.iter().skip(lane).step_by(LANES);
        let flows = &flows;
        async move {
            let h = harness();
            let c = h.client("tenant-1", "seat-p").await;
            let (mut refused, mut known) = (0, Vec::new());
            for p in mine {
                let flow = p.after["flow"].as_str().expect("flow");
                for (place, how, after) in all_changes(p, &flows[flow]) {
                    if as_judged(&c, p, p.before.as_ref(), &after).await {
                        known.push((situation(p, &after), place, how));
                    } else {
                        refused += 1;
                    }
                }
            }
            (refused, known)
        }
    });
    let (mut refused, mut passed) = (0, 0);
    let (mut new, mut used) = (BTreeMap::new(), BTreeSet::new());
    for (r, known) in lanes {
        refused += r;
        passed += known.len();
        for (when, place, how) in known {
            let entries = listed(&when, &place, how);
            if entries.is_empty() {
                *new.entry(format!("{when} | {place} | {how}")).or_insert(0) += 1;
            }
            used.extend(entries);
        }
    }
    println!(
        "{} pairs, {} changes, {refused} refused, {passed} can't be known",
        chosen.len(),
        refused + passed
    );
    let new: Vec<_> = new.iter().map(|(k, n)| format!("{k} | {n}")).collect();
    assert!(
        new.is_empty(),
        "passed, and not in the list:\n{}",
        new.join("\n")
    );
    // Each line of the list is needed by a change.
    let mut idle = Vec::new();
    for (i, (_, whens, places)) in CANT_KNOW.iter().enumerate() {
        for when in *whens {
            for (place, hows) in *places {
                for how in *hows {
                    let entry = (i, (*when).into(), (*place).into(), (*how).into());
                    if !used.contains(&entry) {
                        idle.push(format!("{when} | {place} | {how}"));
                    }
                }
            }
        }
    }
    assert!(
        idle.is_empty(),
        "in the list for nothing:\n{}",
        idle.join("\n")
    );
}

/// How many pass and how many are refused; all as the judge says.
fn all_as_judged(cases: &[(&Pair, Option<&Value>, Value)]) -> (usize, usize) {
    let lanes = in_lanes(|lane| {
        let mine = cases.iter().skip(lane).step_by(LANES);
        async move {
            let h = harness();
            let c = h.client("tenant-1", "seat-p").await;
            let mut passed = (0, 0);
            for (p, before, after) in mine {
                match as_judged(&c, p, *before, after).await {
                    true => passed.0 += 1,
                    false => passed.1 += 1,
                }
            }
            passed
        }
    });
    lanes.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
}

/// Not only what follows one another: any answer after any other one about
/// the same flow, and to any report.
#[test]
fn any_two_answers_are_taken_as_the_judge_says() {
    let (pairs, flows) = pairs();
    let mut firsts = BTreeMap::new();
    for p in &pairs {
        let first = p.before.as_ref().unwrap_or(&p.send).to_string();
        firsts.entry((p.message.clone(), first)).or_insert(p);
    }
    let mut cases = Vec::new();
    for p in firsts.values() {
        for after in &flows[p.after["flow"].as_str().expect("flow")] {
            cases.push((*p, p.before.as_ref(), after.clone()));
        }
    }
    let all = cases.len();
    let step = all.div_ceil(8_000);
    let some: Vec<_> = cases.into_iter().step_by(step).collect();
    let (passed, refused) = all_as_judged(&some);
    println!(
        "{all} of any two answers, {} played: {passed} passed, {refused} refused",
        some.len()
    );
    assert!(passed > 100 && refused > 100);
}

/// Two things at once, in what a run moves: its number, its state, its end.
#[test]
fn two_changes_at_once_are_taken_as_the_judge_says() {
    let (pairs, flows) = pairs();
    let mut cases = Vec::new();
    for p in pairs.iter().filter(|p| p.change) {
        let mut made = Vec::new();
        changes(p, &Path::new(), &p.after, &mut made);
        // Values of other answers at the same place.
        for a in &flows[p.after["flow"].as_str().expect("flow")] {
            for (f, v) in a["state"].as_object().expect("state") {
                made.push((vec!["state".into(), f.clone()], VALUE, Some(v.clone())));
            }
            made.push((vec!["number".into()], VALUE, Some(a["number"].clone())));
        }
        made.retain(|(path, how, _)| {
            let moves = path[0] == "number" || path[0] == "ended" || path[0] == "state";
            moves && *how == VALUE && path[..] != ["state"]
        });
        let mut seen = BTreeSet::new();
        made.retain(|(path, _, v)| seen.insert(format!("{path:?} {v:?}")));
        let mut seen = BTreeSet::new();
        for (i, (one, _, v)) in made.iter().enumerate() {
            for (two, _, w) in &made[i + 1..] {
                if one != two {
                    let first = changed(&p.after, one, v.as_ref());
                    let after = changed(&first, two, w.as_ref());
                    if seen.insert(after.to_string()) {
                        cases.push((p, p.before.as_ref(), after));
                    }
                }
            }
        }
    }
    let all = cases.len();
    let step = all.div_ceil(8_000);
    let some: Vec<_> = cases.into_iter().step_by(step).collect();
    let (passed, refused) = all_as_judged(&some);
    println!(
        "{all} double changes, {} played: {passed} passed, {refused} refused",
        some.len()
    );
    assert!(passed > 100 && refused > 100);
}
