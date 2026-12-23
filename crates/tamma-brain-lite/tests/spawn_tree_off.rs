//! A workflow the index turns off (`enabled: false`) never runs as a child
//! of a new run either: a start whose spawn tree, at any depth, reaches a
//! workflow that is off in the pack it would pin is refused as that
//! workflow itself would be (`409 WORKFLOW.NOT_AVAILABLE`, neutral text),
//! and the catalog lists the parent as unavailable. Runs already going
//! carry on and still spawn it. Made-up packs only.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{
    flow_store::{FlowIndex, IndexedWorkflow},
    sample,
};

const MINUTE: u64 = 60_000;
const NOT_AVAILABLE: &str = "This workflow is not available right now.";
const TAG: &str = "made@1.0.0";

/// The made-up sample flows (v2), plus `sample-tree`, whose fan-out spawns
/// `sample-mid`, a child-only copy of `sample-fanout` that spawns
/// `sample-part`: tree → mid → part. `sample-fanout` spawns `sample-part`;
/// `sample-nested` spawns itself.
fn pack() -> (String, String) {
    let mut v: Value = serde_json::from_str(sample::V1_0_0).expect("json");
    v["pack_id"] = json!("made");
    let all = v["workflows"].as_array_mut().expect("workflows");
    for w in all.iter_mut() {
        w["min_protocol"] = json!(2);
    }
    let fanout = all
        .iter()
        .find(|w| w["workflow_id"] == "sample-fanout")
        .expect("sample-fanout")
        .clone();
    let mut mid = fanout.clone();
    mid["workflow_id"] = json!("sample-mid");
    mid["title"] = json!("Sample flow sample-mid");
    mid["child_only"] = json!(true);
    let mut tree = fanout;
    tree["workflow_id"] = json!("sample-tree");
    tree["title"] = json!("Sample flow sample-tree");
    for sp in tree["stages"][1]["spawn"].as_array_mut().expect("spawn") {
        sp["workflow_id"] = json!("sample-mid");
    }
    all.push(mid);
    all.push(tree);
    (TAG.into(), v.to_string())
}

fn off(index: &mut FlowIndex, workflow: &str) {
    index
        .flows
        .get_mut("made")
        .expect("pack")
        .workflows
        .insert(workflow.into(), IndexedWorkflow { enabled: false });
}

fn with_off(off_ids: &[&str]) -> InProcess {
    with_off_on(Fixture::new(), off_ids)
}

fn with_off_on(f: Fixture, off_ids: &[&str]) -> InProcess {
    let (tag, json) = pack();
    let ids: Vec<String> = off_ids.iter().map(|s| s.to_string()).collect();
    f.publish_with(2, &[(&tag, json)], |i| ids.iter().for_each(|w| off(i, w)));
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    t
}

fn refused(r: &Resp) {
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE", "{}", r.body);
    assert_eq!(r.body["message"], NOT_AVAILABLE, "{}", r.body);
}

fn available(body: &Value, id: &str) -> bool {
    body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["id"] == id)
        .unwrap_or_else(|| panic!("{id} not listed: {body}"))["available"]
        .as_bool()
        .expect("available")
}

#[test]
fn an_off_child_refuses_its_parent_and_the_catalog_says_so() {
    let t = with_off(&["sample-part"]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-child");
    assert_eq!(s.register().status, 201);
    refused(&s.start_v2("sample-fanout"));
    // A flow that spawns nothing still starts.
    assert_eq!(s.start_v2("sample-quick").status, 200);
    let c = s.catalog();
    assert_eq!(c.status, 200, "{}", c.body);
    assert!(!available(&c.body, "sample-fanout"));
    assert!(!available(&c.body, "sample-tree"));
    assert!(available(&c.body, "sample-quick"));
    assert!(available(&c.body, "sample-nested"));
}

#[test]
fn an_off_grandchild_refuses_the_root() {
    let t = with_off(&["sample-part"]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-grand");
    assert_eq!(s.register().status, 201);
    refused(&s.start_v2("sample-tree"));

    // Off in the middle only: the tree is refused, a parent that does not
    // reach it starts.
    let t = with_off(&["sample-mid"]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-mid");
    assert_eq!(s.register().status, 201);
    refused(&s.start_v2("sample-tree"));
    assert_eq!(s.start_v2("sample-fanout").status, 200);
}

/// Lite has no workflow offered only at the end of a run (its `complete`
/// names no next workflow), so an off workflow a parent never spawns, in
/// the same pack, does not count.
#[test]
fn an_off_workflow_the_tree_never_spawns_does_not_count() {
    let t = with_off(&["sample-main", "sample-quick"]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-other");
    assert_eq!(s.register().status, 201);
    assert_eq!(s.start_v2("sample-fanout").status, 200);
    assert_eq!(s.start_v2("sample-tree").status, 200);
}

/// Nothing off: every tree starts, a recursive one (`sample-nested`) too.
#[test]
fn an_on_tree_starts() {
    let t = with_off(&[]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-on");
    assert_eq!(s.register().status, 201);
    for id in ["sample-fanout", "sample-tree", "sample-nested"] {
        let r = s.start_v2(id);
        assert_eq!(r.status, 200, "{id}: {}", r.body);
    }
}

#[test]
fn a_run_started_before_its_child_was_turned_off_still_spawns_it() {
    let t = with_off(&[]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-before");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-fanout"));

    let (tag, json) = pack();
    t.fixture
        .publish_with(3, &[(&tag, json)], |i| off(i, "sample-part"));
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-fanout"));

    let (kind, r) = run.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "spawn_sub_workflows", "{}", r.body);
    let children = r.body["decision"]["body"]["children"]
        .as_array()
        .expect("children");
    assert_eq!(children.len(), 2, "{}", r.body);
    for c in children {
        assert_eq!(c["workflow_id"], "sample-part", "{c}");
    }
}

/// A start refused for its tree uses none of the seat's daily starts: the
/// refusal comes before the count.
#[test]
fn a_start_refused_for_its_tree_does_not_count() {
    let f = Fixture::with(|v| {
        v.insert("DAILY_RUN_STARTS".into(), "1".into());
    });
    let t = with_off_on(f, &["sample-part"]);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-t", "seat-count");
    assert_eq!(s.register().status, 201);
    for _ in 0..3 {
        refused(&s.start_v2("sample-fanout"));
    }
    // The one start of the day is still there.
    let r = s.start_v2("sample-quick");
    assert_eq!(r.status, 200, "{}", r.body);
    let over = to_resp(t.send(s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-quick", "issue": issue(), "protocol_version": "v2"}),
    )));
    assert_eq!(over.status, 429, "{}", over.body);
}
