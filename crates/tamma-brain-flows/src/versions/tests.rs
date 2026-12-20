use serde_json::{json, Value};
use tamma_brain_core::pack::{
    REFERENCE_PACK_1_0_JSON, REFERENCE_PACK_1_1_1_JSON, REFERENCE_PACK_1_1_JSON,
};

use super::*;

fn file(json: &str) -> PackFile {
    PackFile {
        origin: "test".into(),
        doc: serde_json::from_str(json).expect("json"),
    }
}

fn published() -> Vec<PackFile> {
    vec![file(REFERENCE_PACK_1_0_JSON), file(REFERENCE_PACK_1_1_JSON)]
}

/// 1.1.1 republished as `version`, with `f` applied to the first workflow
/// (version set to `wf_version`, a fresh changelog).
fn next(version: &str, wf_version: &str, f: impl FnOnce(&mut Value)) -> PackFile {
    let mut p = file(REFERENCE_PACK_1_1_1_JSON);
    p.doc["version"] = json!(version);
    let w = &mut p.doc["workflows"][0];
    w["version"] = json!(wf_version);
    w["changelog"] = json!(format!("change for {wf_version}"));
    f(w);
    p
}

fn none() -> BTreeMap<String, Value> {
    BTreeMap::new()
}

fn codes(f: &[Finding]) -> Vec<&'static str> {
    f.iter().map(|x| x.code).collect()
}

fn head_with(extra: Vec<PackFile>) -> Vec<PackFile> {
    let mut h = published();
    h.push(file(REFERENCE_PACK_1_1_1_JSON));
    h.extend(extra);
    h
}

fn base_with_1_1_1() -> Vec<PackFile> {
    head_with(vec![])
}

#[test]
fn the_shipped_1_1_1_is_a_valid_patch_on_1_1_0() {
    let f = check(&published(), &head_with(vec![]), &none());
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn nothing_new_is_clean() {
    assert!(check(&base_with_1_1_1(), &base_with_1_1_1(), &none()).is_empty());
}

#[test]
fn a_published_version_cannot_change_or_go() {
    let mut head = base_with_1_1_1();
    head[1].doc["workflows"][0]["title"] = json!("edited in place");
    assert_eq!(
        codes(&check(&base_with_1_1_1(), &head, &none())),
        ["mutated"]
    );
    let head: Vec<PackFile> = base_with_1_1_1().into_iter().skip(1).collect();
    assert_eq!(
        codes(&check(&base_with_1_1_1(), &head, &none())),
        ["removed"]
    );
}

#[test]
fn a_wording_fix_needs_a_patch() {
    let edit = |w: &mut Value| w["stages"][0]["template"] = json!("Restate the request.");
    let ok = next("1.1.2", "1.1.2", edit);
    assert!(check(&base_with_1_1_1(), &head_with(vec![ok]), &none()).is_empty());
    let unbumped = next("1.1.2", "1.1.1", edit);
    let f = check(&base_with_1_1_1(), &head_with(vec![unbumped]), &none());
    assert!(codes(&f).contains(&"bump-too-small"), "{f:?}");
}

#[test]
fn removing_a_stage_needs_a_major_and_says_why() {
    // Drop `clarify`: the entry moves to `plan`.
    let edit = |w: &mut Value| {
        w["stages"].as_array_mut().expect("stages").remove(0);
        w["entry"] = json!("plan");
    };
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![next("1.2.0", "1.2.0", edit)]),
        &none(),
    );
    let small: Vec<_> = f.iter().filter(|x| x.code == "bump-too-small").collect();
    assert_eq!(small.len(), 2, "workflow and pack: {f:?}");
    assert!(
        small[0].message.contains("stage 'clarify' removed"),
        "{f:?}"
    );
    assert!(small[0].message.contains("needs a major"), "{f:?}");
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![next("2.0.0", "2.0.0", edit)]),
        &none(),
    );
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn adding_a_stage_needs_a_minor() {
    let edit = |w: &mut Value| {
        let mut extra = w["stages"][0].clone();
        extra["stage_id"] = json!("double_check");
        extra["on_pass"] = json!({"goto": "plan"});
        w["stages"].as_array_mut().expect("stages").push(extra);
        w["stages"][0]["on_pass"] = json!({"goto": "double_check"});
    };
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![next("1.1.2", "1.1.2", edit)]),
        &none(),
    );
    assert!(f.iter().any(|x| x.code == "bump-too-small"
        && x.message.contains("stage 'double_check' added")), "{f:?}");
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![next("1.2.0", "1.2.0", edit)]),
        &none(),
    );
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn a_change_needs_a_new_changelog_note() {
    let mut p = next("1.1.2", "1.1.2", |w| {
        w["stages"][0]["title"] = json!("Clarify");
    });
    p.doc["workflows"][0]
        .as_object_mut()
        .expect("wf")
        .remove("changelog");
    let f = check(&base_with_1_1_1(), &head_with(vec![p]), &none());
    assert_eq!(codes(&f), ["changelog-missing"]);
}

#[test]
fn an_unchanged_workflow_keeps_its_version() {
    // Change only bugfix-fast; bump issue-to-pr anyway.
    let mut p = next("1.1.2", "1.1.2", |_| {});
    p.doc["workflows"][1]["stages"][0]["title"] = json!("Reproduce it");
    p.doc["workflows"][1]["version"] = json!("1.1.2");
    p.doc["workflows"][1]["changelog"] = json!("retitle");
    let f = check(&base_with_1_1_1(), &head_with(vec![p]), &none());
    assert_eq!(codes(&f), ["needless-bump"], "{f:?}");
}

#[test]
fn a_new_version_is_newer_than_every_published_one() {
    let p = next("1.0.5", "1.1.2", |w| w["title"] = json!("x"));
    let f = check(&base_with_1_1_1(), &head_with(vec![p]), &none());
    assert!(codes(&f).contains(&"older-than-published"), "{f:?}");
}

#[test]
fn a_workflow_version_names_one_content() {
    // A new pack reuses issue-to-pr@1.1.1 with different content.
    let mut p = next("1.1.2", "1.1.1", |w| w["title"] = json!("x"));
    p.doc["workflows"][0]["changelog"] = json!("x");
    let f = check(&base_with_1_1_1(), &head_with(vec![p]), &none());
    assert!(codes(&f).contains(&"workflow-version-reused"), "{f:?}");
}

#[test]
fn versions_must_be_semver() {
    let p = next("1.2", "1.1.2", |w| w["title"] = json!("x"));
    assert!(
        codes(&check(&base_with_1_1_1(), &head_with(vec![p]), &none())).contains(&"not-semver")
    );
}

#[test]
fn a_spawn_in_a_new_version_pins_a_range() {
    let pack = |range: Option<&str>| -> PackFile {
        let mut child = json!({"workflow_id": "child", "version": "1.0.0", "title": "c",
            "changelog": "new", "child_only": true, "entry": "w", "min_protocol": 2,
            "limits": {"max_total_steps": 0, "max_loops": 0, "run_ttl_ms": 0, "step_ttl_ms": 60000},
            "gates": REF_GATES.clone(),
            "stages": [{"stage_id": "w", "title": "w", "role": "implementer", "tier": "fast",
                        "kind": "work", "template": "x", "max_retries": 0,
                        "on_pass": "complete", "on_fail": "halt"}]});
        let mut sp = json!({"workflow_id": "child", "role": "implementer", "label": "c"});
        if let Some(r) = range {
            sp["version"] = json!(r);
        }
        let mut parent = child.clone();
        parent["workflow_id"] = json!("parent");
        parent["child_only"] = json!(false);
        parent["stages"]
            .as_array_mut()
            .expect("stages")
            .push(json!({
            "stage_id": "f", "title": "f", "role": "orchestrator", "tier": "fast",
            "kind": "fanout", "max_retries": 0, "spawn": [sp],
            "on_pass": "complete", "on_fail": "halt"}));
        parent["stages"][0]["on_pass"] = json!({"goto": "f"});
        child["version"] = json!("1.0.0");
        PackFile {
            origin: "t".into(),
            doc: json!({"pack_id": "fan", "version": "1.0.0", "workflows": [child, parent]}),
        }
    };
    let f = check(&[], &[pack(None)], &none());
    assert_eq!(codes(&f), ["range-missing"], "{f:?}");
    assert!(check(&[], &[pack(Some("^1.0"))], &none()).is_empty());
    // A range the child does not satisfy does not compile at all.
    let f = check(&[], &[pack(Some("^2.0"))], &none());
    assert_eq!(codes(&f), ["compile"], "{f:?}");
}

static REF_GATES: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    let v: Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
    v["workflows"][0]["gates"].clone()
});

#[test]
fn a_rollback_is_published_as_a_new_version_that_passes_the_rules() {
    // Head has 2.0.0 (clarify removed); roll back to 1.1.1's content.
    let v2 = next("2.0.0", "2.0.0", |w| {
        w["stages"].as_array_mut().expect("stages").remove(0);
        w["entry"] = json!("plan");
    });
    let head = head_with(vec![v2]);
    let doc = rollback(&head, "reference", "1.1.1", "clarify is back", &[]).expect("rollback");
    // Bringing `clarify` back moves the entry stage, a contract change, so
    // issue-to-pr and the pack move a major; bugfix-fast is unchanged and
    // keeps its version.
    assert_eq!(doc["version"], "3.0.0");
    assert_eq!(doc["workflows"][0]["version"], "3.0.0");
    assert_eq!(doc["workflows"][1]["version"], "1.1.0");
    assert!(doc["workflows"][0]["changelog"]
        .as_str()
        .expect("note")
        .starts_with("Rollback to reference@1.1.1"));
    let mut after = head.clone();
    after.push(PackFile {
        origin: "rollback".into(),
        doc,
    });
    let f = check(&head, &after, &none());
    assert!(f.is_empty(), "{f:?}");
    assert!(
        rollback(&after, "reference", "3.0.0", "x", &[]).is_err(),
        "already newest"
    );
}

#[test]
fn the_signed_bundle_is_the_record_of_a_published_version() {
    // The base drifted from what was signed (edited in place); the head
    // restores the signed content. That is allowed, and the drift is not.
    let signed = file(REFERENCE_PACK_1_1_JSON);
    let mut drifted = signed.clone();
    drifted.doc["workflows"][0]["title"] = json!("edited after signing");
    let base = vec![file(REFERENCE_PACK_1_0_JSON), drifted.clone()];
    let shipped: BTreeMap<String, Value> = [(signed.tag(), signed.doc.clone())].into();
    let head = vec![file(REFERENCE_PACK_1_0_JSON), signed];
    assert!(check(&base, &head, &shipped).is_empty());
    let head = vec![file(REFERENCE_PACK_1_0_JSON), drifted];
    assert_eq!(codes(&check(&base, &head, &shipped)), ["mutated"]);
    // A shipped version missing from the head is removed, even if the base
    // never had it.
    let head = vec![file(REFERENCE_PACK_1_0_JSON)];
    assert_eq!(codes(&check(&head, &head, &shipped)), ["removed"]);
}

fn reqs(w: &mut Value) -> &mut Value {
    &mut w["stages"][0]["requires"]
}

#[test]
fn a_tighter_receipt_rule_is_a_contract_change() {
    // clarify now also needs passing tests: receipts that passed now fail.
    let edit = |w: &mut Value| reqs(w)["tests_pass"] = json!(true);
    let minor = next("1.2.0", "1.2.0", edit);
    let f = check(&base_with_1_1_1(), &head_with(vec![minor]), &none());
    assert_eq!(codes(&f), ["bump-too-small", "bump-too-small"], "{f:?}");
    assert!(f[0].message.contains("now requires tests_pass"), "{f:?}");
    let major = next("2.0.0", "2.0.0", edit);
    assert!(check(&base_with_1_1_1(), &head_with(vec![major]), &none()).is_empty());
}

#[test]
fn dropping_an_accepted_document_is_a_contract_change() {
    // clarify accepted a summary in place of a plan; no longer.
    let edit = |w: &mut Value| {
        reqs(w)
            .as_object_mut()
            .expect("requires")
            .remove("document_aliases");
    };
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![next("1.1.2", "1.1.2", edit)]),
        &none(),
    );
    assert!(
        f.iter().any(|x| x
            .message
            .contains("no longer accepts summary in place of plan")),
        "{f:?}"
    );
}

#[test]
fn an_exhaustion_route_the_engine_never_takes_is_not_a_way_to_end() {
    let compile =
        |doc: &Value| CompiledPack::compile(&doc.to_string(), &|_| None).expect("compile");
    let mut halting = file(REFERENCE_PACK_1_1_1_JSON).doc;
    halting["workflows"][0]["stages"][0]["on_fail"] = json!("halt");
    // Move the halt to on_exhausted: the engine never follows a terminal
    // exhaustion route, so runs can no longer end halted.
    let mut moved = halting.clone();
    moved["workflows"][0]["stages"][0]["on_fail"] = json!("retry");
    moved["workflows"][0]["stages"][0]["on_exhausted"] = json!("halt");
    let (a, b) = (compile(&halting), compile(&moved));
    let (wa, wb) = (&a.workflows["issue-to-pr"], &b.workflows["issue-to-pr"]);
    let (ja, jb) = (&halting["workflows"][0], &moved["workflows"][0]);
    let (bump, why) = required_bump(wa, ja, wb, jb);
    assert_eq!(bump, Bump::Major, "{why:?}");
    assert!(
        why.iter().any(|r| r == "a run can no longer end halted"),
        "{why:?}"
    );
    let (bump, why) = required_bump(wb, jb, wa, ja);
    assert_eq!(bump, Bump::Minor, "{why:?}");
}

#[test]
fn an_unchanged_pack_gets_no_new_version() {
    let mut same = file(REFERENCE_PACK_1_1_1_JSON);
    same.doc["version"] = json!("1.1.2");
    let f = check(&base_with_1_1_1(), &head_with(vec![same]), &none());
    assert_eq!(codes(&f), ["needless-bump"], "{f:?}");
    assert!(f[0].workflow.is_none());
}

/// 1.1.1 plus `parallel-feature` (and its child `subtask`) brought back from
/// 1.0.0, with `parallel-feature` at `wf_version` and a new title.
fn brought_back(wf_version: &str) -> PackFile {
    let old = file(REFERENCE_PACK_1_0_JSON).doc;
    let mut p = file(REFERENCE_PACK_1_1_1_JSON);
    p.doc["version"] = json!("1.2.0");
    for id in ["parallel-feature", "subtask"] {
        let mut w = workflow_json(&old, id).expect(id).clone();
        if id == "parallel-feature" {
            w["version"] = json!(wf_version);
            w["title"] = json!("Parallel feature, again");
            w["changelog"] = json!("Brought back");
            for sp in w["stages"][1]["spawn"].as_array_mut().expect("spawn") {
                sp["version"] = json!("^1.0");
            }
        }
        p.doc["workflows"]
            .as_array_mut()
            .expect("workflows")
            .push(w);
    }
    p
}

#[test]
fn a_workflow_brought_back_continues_its_version_line() {
    // parallel-feature was 1.0.0 in reference@1.0.0 and left in 1.1.0.
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![brought_back("0.9.0")]),
        &none(),
    );
    assert_eq!(codes(&f), ["bump-too-small"], "{f:?}");
    assert_eq!(f[0].workflow.as_deref(), Some("parallel-feature"));
    let f = check(
        &base_with_1_1_1(),
        &head_with(vec![brought_back("1.0.1")]),
        &none(),
    );
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn a_rollback_to_a_version_without_ranges_pins_them() {
    let head = head_with(vec![]);
    let doc = rollback(&head, "reference", "1.0.0", "back to 1.0", &[]).expect("rollback");
    for w in doc["workflows"].as_array().expect("workflows") {
        for st in w["stages"].as_array().expect("stages") {
            for sp in st["spawn"].as_array().into_iter().flatten() {
                let r = sp["version"].as_str().expect("range");
                assert!(r.starts_with('^'), "{r}");
            }
        }
    }
    let mut after = head.clone();
    after.push(PackFile {
        origin: "rollback".into(),
        doc,
    });
    let f = check(&head, &after, &none());
    assert!(f.is_empty(), "{f:?}");
}
