//! Stage prompts (engine 6) in Lite: the texts come from the flow store's
//! index, a run pins their hashes when it starts and keeps them whatever the
//! index lists later, and a flow whose prompt cannot be read, or a client
//! that does not declare `stage_prompts`, starts nothing. Every prompt and
//! pack here is made up.

mod common;

use std::{cell::RefCell, collections::BTreeMap};

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    flow_store::{prompt_path, FlowIndex, IndexedPrompt},
    sample,
    util::sha256,
};
use tamma_brain_lite::{
    packs::{now_or_never, Need},
    MemSeatStorage, PackCache,
};
use tamma_brain_protocol::LITE_START_PATH;

const MINUTE: u64 = 60_000;
const NOT_AVAILABLE: &str = "This workflow is not available right now.";
const ROLE: &str = "builder/_system";
const ACTION: &str = "builder/patch";

/// `sample@1.1.0` whose `build` and `send` stages name `builder/patch`.
fn prompt_pack() -> (String, String) {
    let mut v: Value = serde_json::from_str(sample::V1_1_0).expect("json");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if w["workflow_id"] != "sample-main" {
            continue;
        }
        for st in w["stages"].as_array_mut().expect("stages") {
            if st["stage_id"] == "build" || st["stage_id"] == "send" {
                st["prompt"] = json!({"role": "builder", "action": "patch"});
            }
        }
    }
    ("sample@1.1.0".into(), v.to_string())
}

/// A prompt file as the flows repository writes it.
fn file(text: &str, version: u64) -> Vec<u8> {
    format!(
        "---\nversion: {version}\nvariables: [role]\nenableTools: false\nmaxTokens: 800\n---\n{text}\n\n## Standalone input and reply\nAsk for the issue, then reply.\n"
    )
    .into_bytes()
}

fn entry(key: &str, bytes: &[u8], version: u64) -> IndexedPrompt {
    let sha = hex::encode(sha256(&[bytes]));
    IndexedPrompt {
        path: prompt_path(key, &sha),
        sha256: sha,
        size: bytes.len() as u64,
        version,
        variables: Some(vec!["role".into()]),
    }
}

/// Publish the prompt pack with `prompts` (key, file) in the index, and put
/// `objects` (key, file) in the store. Objects stay once put.
fn publish(
    f: &Fixture,
    seq: u64,
    prompts: &[(&str, Vec<u8>)],
    objects: &[(&str, Vec<u8>)],
    edit: impl FnOnce(&mut FlowIndex),
) {
    publish_pack(f, seq, prompt_pack(), prompts, objects, edit);
}

/// `sample@1.0.0`, whose fan-out child `sample-part` names `builder/patch`
/// in its one stage, `piece`; v2 only, as Lite takes packs.
fn fanout_pack() -> (String, String) {
    let mut v: Value = serde_json::from_str(sample::V1_0_0).expect("json");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        w["min_protocol"] = json!(2);
        if w["workflow_id"] == "sample-part" {
            w["stages"][0]["prompt"] = json!({"role": "builder", "action": "patch"});
        }
    }
    ("sample@1.0.0".into(), v.to_string())
}

fn publish_pack(
    f: &Fixture,
    seq: u64,
    (tag, json): (String, String),
    prompts: &[(&str, Vec<u8>)],
    objects: &[(&str, Vec<u8>)],
    edit: impl FnOnce(&mut FlowIndex),
) {
    f.publish_with(seq, &[(&tag, json)], |index| {
        for (key, bytes) in prompts {
            index
                .prompts
                .insert(key.to_string(), entry(key, bytes, seq));
        }
        edit(index);
    });
    let mut r2 = f.r2.lock().expect("lock");
    for (key, bytes) in objects {
        let path = entry(key, bytes, seq).path;
        r2.insert(format!("{CHANNEL}/{path}"), bytes.clone());
    }
}

fn both(seq: u64, role: &str, action: &str) -> Vec<(&'static str, Vec<u8>)> {
    vec![(ROLE, file(role, seq)), (ACTION, file(action, seq))]
}

fn publish_both(f: &Fixture, seq: u64, role: &str, action: &str) {
    let p = both(seq, role, action);
    publish(f, seq, &p, &p, |_| {});
}

fn seat_on(f: Fixture) -> InProcess {
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    t
}

/// The texts of a step's prompt parts, by source.
fn parts(r: &Resp) -> Vec<(String, String)> {
    let body = &r.body["decision"]["body"];
    body["prompt"]["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("no prompt: {}", r.body))
        .iter()
        .map(|p| {
            let source = p["source"].as_str().expect("source").to_string();
            (source, p["text"].as_str().expect("text").to_string())
        })
        .collect()
}

fn texts_of(r: &Resp) -> (String, String) {
    let p = parts(r);
    assert_eq!(
        p.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
        ["role", "action", "step"],
        "{}",
        r.body
    );
    let brief = r.body["decision"]["body"]["compiled_brief"]
        .as_str()
        .expect("brief");
    assert_eq!(p[2].1, brief, "the step's text is its compiled brief");
    (p[0].1.clone(), p[1].1.clone())
}

fn texts(role: &str, action: &str) -> (String, String) {
    (role.to_string(), action.to_string())
}

fn ids(body: &Body) -> Vec<&str> {
    body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .map(|w| w["id"].as_str().expect("id"))
        .collect()
}

fn listed<'a>(body: &'a Body, id: &str) -> &'a Body {
    body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["id"] == id)
        .unwrap_or_else(|| panic!("{id} not listed: {body}"))
}

/// What the seat's storage pinned for `run_id`.
fn pins_of(t: &InProcess, run_id: &str) -> Option<BTreeMap<String, String>> {
    let prefix = format!("prompts {run_id} ");
    let states = t.run_states();
    let line = states.iter().flatten().find(|l| l.starts_with(&prefix))?;
    let rest = &line[prefix.len()..];
    let json = &rest[..rest.rfind(' ').expect("at")];
    Some(serde_json::from_str(json).expect("json"))
}

fn run_id(r: &Resp) -> String {
    r.body["run_id"].as_str().expect("run_id").to_string()
}

/// A step's prompt is its role's text, its action's text (both cut and
/// with their placeholders) and its brief; a stage without a prompt sends
/// none. A run keeps the texts it started with when the index lists new
/// ones, on a later step, after a restart and when it resumes after a wait;
/// a new run gets the new ones.
#[test]
fn a_run_keeps_the_prompts_it_started_with() {
    let f = Fixture::new();
    publish_both(
        &f,
        2,
        "You are {{role}}, v1.",
        "Patch it, v1. {{conventions}}",
    );
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-p", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-main");
    assert_eq!(start.status, 200, "{}", start.body);
    assert!(
        start.body["directive"].get("prompt").is_none(),
        "{}",
        start.body
    );
    let mut run = Cursor::from_start(&start);
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!((kind.as_str(), run.stage.as_str()), ("execute", "build"));
    let v1 = texts("You are {{role}}, v1.", "Patch it, v1. {{conventions}}");
    assert_eq!(texts_of(&r), v1);
    // The run pinned both hashes, by key, in the seat's storage.
    let pins = pins_of(&t, &run_id(&start)).expect("pinned");
    assert_eq!(pins.keys().collect::<Vec<_>>(), [ROLE, ACTION]);
    assert_eq!(
        pins[ROLE],
        entry(ROLE, &file("You are {{role}}, v1.", 2), 2).sha256
    );

    // The index moves on; the run does not.
    publish_both(&t.fixture, 3, "You are {{role}}, v2.", "Patch it, v2.");
    t.advance(2 * MINUTE);
    let mut fresh = Cursor::from_start(&s.start_v2("sample-main"));
    let (_, r) = fresh.step(&s, receipt(&["plan"]));
    assert_eq!(
        texts_of(&r),
        texts("You are {{role}}, v2.", "Patch it, v2.")
    );
    // A failed build (here: the client could not fill the prompt) runs it
    // again, with the run's own texts.
    let failed =
        json!({"status": "failed", "documents": [], "reason_code": "prompt.template_invalid"});
    let (kind, r) = run.step(&s, failed);
    assert_eq!(
        (kind.as_str(), run.stage.as_str()),
        ("execute", "build"),
        "{}",
        r.body
    );
    assert_eq!(texts_of(&r), v1);
    // In a new instance, which reads them again by their hashes.
    t.restart();
    let (kind, r) = run.step(&s, json!({"status": "failed", "documents": []}));
    assert_eq!(kind, "execute");
    assert_eq!(texts_of(&r), v1);
    // To the push, through a wait, and on after it.
    for _ in 0..6 {
        if run.action.as_deref() == Some("push") {
            break;
        }
        let all = receipt(&["plan", "patch", "test_report", "review"]);
        assert_eq!(run.step(&s, all).0, "execute");
    }
    assert_eq!(run.stage, "send");
    let (kind, r) = run.step(&s, action_receipt("push", "needs_approval"));
    assert_eq!(kind, "await_human", "{}", r.body);
    let wait = r.body["decision"]["body"]["wait_id"].clone();
    publish_both(&t.fixture, 4, "You are {{role}}, v3.", "Patch it, v3.");
    t.advance(2 * MINUTE);
    t.restart();
    let r = s.respond(json!({"run_token": run.run_token, "wait_id": wait, "choice": "approve", "answered_by": "user"}));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, "send");
    assert_eq!(texts_of(&r), v1);
}

/// A pinned object that cannot be read stops the step until it can, as an
/// unreadable pack version does: the run never goes on with other texts.
#[test]
fn a_pinned_prompt_that_cannot_be_read_holds_the_step() {
    let f = Fixture::new();
    publish_both(&f, 2, "Role one.", "Action one.");
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-q", "seat-1");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    // The object goes away; the index lists other texts.
    let path = format!(
        "{CHANNEL}/{}",
        entry(ACTION, &file("Action one.", 2), 2).path
    );
    let kept = t
        .fixture
        .r2
        .lock()
        .expect("lock")
        .remove(&path)
        .expect("object");
    publish_both(&t.fixture, 3, "Role two.", "Action two.");
    t.advance(2 * MINUTE);
    t.restart();
    let r = s.next(&run, receipt(&["plan"]));
    assert_eq!(r.status, 503, "{}", r.body);
    // Other bytes under its name are not it either.
    t.fixture
        .r2
        .lock()
        .expect("lock")
        .insert(path.clone(), file("Action two.", 2));
    t.advance(MINUTE);
    t.restart();
    assert_eq!(s.next(&run, receipt(&["plan"])).status, 503);
    // Back: the step goes, with what the run pinned.
    t.fixture.r2.lock().expect("lock").insert(path, kept);
    t.advance(MINUTE);
    t.restart();
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(texts_of(&r), texts("Role one.", "Action one."));
}

/// A flow whose stage names a prompt the index does not list, or whose file
/// cannot be read, is not its file, or has nothing to send once cut, is
/// unavailable: listed so in neutral words, and its start refused. Other
/// flows go on.
#[test]
fn a_flow_whose_prompt_is_missing_is_unavailable() {
    let good = both(2, "Role.", "Action.");
    let other = file("Another action.", 2);
    let empty = b"---\nversion: 1\n---\n\n## Standalone input and reply\nOnly this.\n".to_vec();
    type Case = (
        &'static str,
        Vec<(&'static str, Vec<u8>)>,
        Vec<(&'static str, Vec<u8>)>,
        fn(&mut FlowIndex),
    );
    let cases: Vec<Case> = vec![
        ("not listed", vec![good[0].clone()], good.clone(), |_| {}),
        ("no object", good.clone(), vec![good[0].clone()], |_| {}),
        ("other bytes", good.clone(), vec![good[0].clone()], |_| {}),
        (
            "nothing left",
            vec![good[0].clone(), (ACTION, empty.clone())],
            vec![good[0].clone(), (ACTION, empty)],
            |_| {},
        ),
        ("wrong size", good.clone(), good.clone(), |i| {
            i.prompts.get_mut(ACTION).expect("action").size -= 1;
        }),
    ];
    for (what, listed_prompts, objects, edit) in cases {
        let f = Fixture::new();
        publish(&f, 2, &listed_prompts, &objects, edit);
        if what == "other bytes" {
            let path = format!("{CHANNEL}/{}", entry(ACTION, &good[1].1, 2).path);
            f.r2.lock().expect("lock").insert(path, other.clone());
        }
        let t = seat_on(f);
        let s = Seat::new(&t, &t.fixture.keys, "tenant-m", "seat-1");
        assert_eq!(s.register().status, 201);
        let c = s.catalog();
        assert_eq!(c.status, 200, "{what}: {}", c.body);
        let main = listed(&c.body, "sample-main");
        assert_eq!(main["available"], false, "{what}: {}", c.body);
        assert_eq!(main["unavailable_reason"], NOT_AVAILABLE, "{what}");
        assert_eq!(listed(&c.body, "sample-quick")["available"], true, "{what}");
        let r = s.start_v2("sample-main");
        assert_eq!(r.status, 409, "{what}: {}", r.body);
        assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE", "{what}");
        assert_eq!(r.body["message"], NOT_AVAILABLE, "{what}");
        assert_eq!(s.start_v2("sample-quick").status, 200, "{what}");
        // Nothing was pinned for the refused start.
        let states = t.run_states();
        assert!(
            !states.iter().flatten().any(|l| l.starts_with("prompts ")),
            "{what}: {states:?}"
        );
    }
}

/// A client that does not declare `stage_prompts` does not see a flow with
/// prompts, and its start of one is refused; flows without prompts are as
/// before.
#[test]
fn a_flow_with_prompts_needs_a_client_that_declares_them() {
    let f = Fixture::new();
    publish_both(&f, 2, "Role.", "Action.");
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-c", "seat-1");
    assert_eq!(s.register().status, 201);
    let older = "optional_max_turns,reads_stages";
    let with = |mut req: tamma_brain_lite::LiteRequest| {
        req.headers
            .retain(|(k, _)| k != tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER);
        req.headers.push((
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
            older.into(),
        ));
        req
    };
    let c = to_resp(t.send(with(s.catalog_request(Some("v2"), None))));
    assert_eq!(c.status, 200, "{}", c.body);
    assert_eq!(ids(&c.body), ["sample-quick"]);
    let body = json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2"});
    let r = to_resp(t.send(with(s.request(LITE_START_PATH, &body))));
    assert_eq!(r.status, 426, "{}", r.body);
    let body = json!({"workflow_id": "sample-quick", "issue": issue(), "protocol_version": "v2"});
    let r = to_resp(t.send(with(s.request(LITE_START_PATH, &body))));
    assert_eq!(r.status, 200, "{}", r.body);
    // One that declares it sees and starts it.
    let c = s.catalog();
    assert_eq!(ids(&c.body), ["sample-main", "sample-quick"]);
    assert_eq!(listed(&c.body, "sample-main")["available"], true);
    assert_eq!(s.start_v2("sample-main").status, 200);
}

/// What the store reader logs about prompts names none of them, and none
/// of their text.
#[test]
fn prompt_trouble_is_logged_without_names_or_text() {
    let f = Fixture::new();
    let good = both(2, "Secret role text.", "Secret action text.");
    publish(&f, 2, &good, &[good[0].clone()], |_| {});
    let path = format!("{CHANNEL}/{}", entry(ROLE, &good[0].1, 2).path);
    f.r2.lock().expect("lock").insert(
        path,
        b"---\nv: 1\n---\n## Standalone input and reply\nSecret.\n".to_vec(),
    );
    let cache = PackCache::default();
    let store = MemSeatStorage::default();
    let log = RefCell::new(Vec::<String>::new());
    let push = |l: &str| log.borrow_mut().push(l.to_string());
    let r2 = f.r2.lock().expect("lock").clone();
    let settings = f.settings();
    let got = cache.get(&r2, &settings, &store, &Need::NewRun, 1, &push);
    now_or_never(got).expect("in memory").expect("packs");
    let lines = log.borrow().clone();
    assert!(
        lines.iter().any(|l| l.contains("stage prompt")),
        "{lines:?}"
    );
    for l in &lines {
        for word in ["builder", "patch", "_system", "Secret", "prompts/"] {
            assert!(!l.contains(word), "{l:?} names {word}");
        }
    }
}

/// Review: a body the seat takes must name the same run to the store
/// reader. A next step sent as a JSON array (the typed parse takes one; a
/// reader that only looked for `run_token` did not) after the index moved
/// on still gets the run's own texts, never the new ones.
#[test]
fn a_step_in_any_body_form_gets_the_runs_own_prompts() {
    let f = Fixture::new();
    publish_both(&f, 2, "Role A.", "Action A.");
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-a", "seat-1");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-main"));
    publish_both(&t.fixture, 3, "Role B.", "Action B.");
    t.advance(2 * MINUTE);
    // Warm with the new index's texts.
    let mut fresh = Cursor::from_start(&s.start_v2("sample-main"));
    let (_, r) = fresh.step(&s, receipt(&["plan"]));
    assert_eq!(texts_of(&r), texts("Role B.", "Action B."));
    let array = json!([run.run_token, run.step_seq, run.stage, receipt(&["plan"])]);
    let r = to_resp(t.send(s.request("/v1/workflows/next-step", &array)));
    assert_eq!(run.apply(&r), "execute", "{}", r.body);
    assert_eq!(run.stage, "build");
    assert_eq!(texts_of(&r), texts("Role A.", "Action A."));
}

/// Review: a cached text is still checked against the size the index lists
/// for it now. The same file listed with another size is not offered.
#[test]
fn a_cached_prompt_listed_with_another_size_is_refused() {
    let f = Fixture::new();
    publish_both(&f, 2, "Role.", "Action.");
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-z", "seat-1");
    assert_eq!(s.register().status, 201);
    assert_eq!(s.start_v2("sample-main").status, 200, "warm");
    let p = both(3, "Role.", "Action.");
    publish(&t.fixture, 3, &p, &p, |i| {
        i.prompts.get_mut(ACTION).expect("action").size += 1;
    });
    t.advance(2 * MINUTE);
    let r = s.start_v2("sample-main");
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE");
}

/// Review: when a pack that could not be read comes back under the same
/// index, its flows' prompts are read for it: no restart needed.
#[test]
fn a_pack_read_again_brings_its_prompts() {
    let f = Fixture::new();
    let mut other: Value = serde_json::from_str(sample::V1_1_0).expect("json");
    other["pack_id"] = json!("other");
    for w in other["workflows"].as_array_mut().expect("workflows") {
        let id = format!("other-{}", w["workflow_id"].as_str().expect("id"));
        w["workflow_id"] = json!(id);
    }
    let p = both(2, "Role.", "Action.");
    let (tag, json) = prompt_pack();
    f.publish_with(
        2,
        &[(&tag, json), ("other@1.1.0", other.to_string())],
        |index| {
            for (key, bytes) in &p {
                index.prompts.insert(key.to_string(), entry(key, bytes, 2));
            }
        },
    );
    {
        let mut r2 = f.r2.lock().expect("lock");
        for (key, bytes) in &p {
            r2.insert(
                format!("{CHANNEL}/{}", entry(key, bytes, 2).path),
                bytes.clone(),
            );
        }
    }
    let pack_path = format!("{CHANNEL}/flows/sample/1.1.0.json");
    let kept = f.r2.lock().expect("lock").remove(&pack_path).expect("pack");
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-b", "seat-1");
    assert_eq!(s.register().status, 201);
    assert_eq!(s.start_v2("other-sample-main").status, 200);
    assert_ne!(s.start_v2("sample-main").status, 200, "its pack is away");
    t.fixture.r2.lock().expect("lock").insert(pack_path, kept);
    t.advance(30_000);
    let r = s.start_v2("sample-main");
    assert_eq!(r.status, 200, "{}", r.body);
}

/// A child that a run spawns pins what its parent pinned: its first step
/// goes out with the parent's texts, and so does a step it takes after the
/// index lists new ones.
#[test]
fn a_spawned_child_keeps_its_parents_prompts() {
    let f = Fixture::new();
    let p = both(2, "You are {{role}}, v1.", "Patch it, v1.");
    publish_pack(&f, 2, fanout_pack(), &p, &p, |_| {});
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-c", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-fanout");
    let mut run = Cursor::from_start(&start);
    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "spawn_sub_workflows", "{}", r.body);
    let children = r.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .to_vec();
    assert_eq!(children.len(), 2);
    let v1 = texts("You are {{role}}, v1.", "Patch it, v1.");
    let parent_pins = pins_of(&t, &run_id(&start)).expect("parent pinned");
    for c in &children {
        let id = c["child_run_id"].as_str().expect("child id");
        assert_eq!(pins_of(&t, id).as_ref(), Some(&parent_pins), "{id}");
        let first = Resp {
            status: 200,
            body: Body::from(json!({"run_token": c["child_run_token"],
                              "decision": {"kind": "execute", "body": c["directive"]}})),
            replay: false,
        };
        assert_eq!(texts_of(&first), v1);
    }

    publish_pack(
        &t.fixture,
        3,
        fanout_pack(),
        &both(3, "You are {{role}}, v2.", "Patch it, v2."),
        &both(3, "You are {{role}}, v2.", "Patch it, v2."),
        |_| {},
    );
    t.advance(2 * MINUTE);
    t.restart();
    let c = &children[0];
    let mut child = Cursor {
        run_token: c["child_run_token"].to_value(),
        step_seq: c["directive"]["step_seq"].as_u64().expect("seq"),
        stage: c["directive"]["stage_id"].as_str().expect("stage").into(),
        action: None,
    };
    let (kind, r) = child.step(&s, json!({"status": "failed", "documents": []}));
    assert_eq!(
        (kind.as_str(), child.stage.as_str()),
        ("execute", "piece"),
        "{}",
        r.body
    );
    assert_eq!(texts_of(&r), v1);
}
