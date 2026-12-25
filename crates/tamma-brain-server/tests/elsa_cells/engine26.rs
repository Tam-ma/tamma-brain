//! Tamma engine 26, against the stand-in cell: "Change something first" at an
//! approval (`approval_changes`). The option, the step's `rework` and the
//! receipt's `changed` pass on unchanged; what such a run answers is held
//! back from a client that does not declare the capability; and every request
//! for a run tells the cell whether the client declares it.

use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalStep, PATH_CONTINUE};
use tamma_brain_protocol::{CAPABILITY_APPROVAL_CHANGES, CLIENT_CAPABILITIES_HEADER};

use super::*;

const NEXT: &str = "/v1/workflows/next-step";
const RESPOND: &str = "/v1/workflows/respond";
const CONTINUE: &str = "/v1/workflows/continue";
const ACTIVE: &str = "/v1/workflows/active";
const WITH: &str = "optional_max_turns, approval_changes";
const WITHOUT: &str = "optional_max_turns, marked_answers";

/// The contract's step with `rework`.
fn reworked() -> Value {
    let f = contract_fixture();
    let steps = f["steps"].as_array().expect("steps");
    steps
        .iter()
        .find(|s| s["rework"]["wait_id"] == "wait-push-7")
        .expect("a step with rework")
        .clone()
}

/// The contract's approval that offers the change.
fn approval() -> Value {
    let f = contract_fixture();
    let kinds = f["waits"]["kinds"].as_array().expect("kinds");
    kinds
        .iter()
        .find(|w| w["wait_id"] == "wait-push-7")
        .expect("the approval")
        .clone()
}

fn wait() -> InternalCellDecision {
    let w: InternalAwaitHuman = serde_json::from_value(approval()).expect("wait");
    InternalCellDecision::AwaitHuman(w)
}

fn step(v: Value) -> InternalCellDecision {
    let s: InternalStep = serde_json::from_value(v).expect("step");
    InternalCellDecision::Execute(s)
}

async fn post(c: &Client<'_>, path: &str, body: Value, caps: &str) -> Resp {
    c.post_with_headers(path, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

async fn next(c: &Client<'_>, cur: &Cursor, receipt: Value, caps: &str) -> Resp {
    let body = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
        "stage_id": cur.stage, "receipt": receipt});
    post(c, NEXT, body, caps).await
}

fn update_required(r: &Resp) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
    let said = String::from_utf8_lossy(&r.raw);
    assert!(!said.contains("request_changes") && !said.contains("changes_requested"));
}

/// What the cell was last told on `path`.
fn told(t: &Topology, path: &str) -> Value {
    let hit = t.desktop[0].hits_on(path).pop().expect("hit");
    hit.body["approval_changes"].clone()
}

#[tokio::test]
async fn the_change_goes_round_for_a_client_that_declares_it() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26a", "seat-26a", CellPool::Desktop)
            .await;
    let start = json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r = post(&c, "/v1/workflows/start", start, WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let declared = &t.desktop[0].hits_on(PATH_START).pop().expect("start").body["capabilities"];
    assert!(declared.to_string().contains(CAPABILITY_APPROVAL_CHANGES));
    let mut cur = Cursor::from_start(&r);

    // The approval, held back from an older client that asks for it again.
    t.desktop[0].next_step_with(wait());
    let asked = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(told(&t, PATH_NEXT_STEP), true);
    let old = cur.run_token.clone();
    update_required(&next(&c, &cur, receipt(&["plan"]), WITHOUT).await);
    assert_eq!(cur.apply(&asked), "await_human");
    assert_ne!(old, cur.run_token);
    let shown = &asked.body["decision"]["body"];
    assert_eq!(shown["options"], approval()["options"], "{shown}");

    // The person's answer, and the step that does the work again.
    t.desktop[0].respond_with(step(reworked()));
    let answer = json!({"run_token": cur.run_token, "wait_id": "wait-push-7",
        "choice": "request_changes", "answered_by": "user"});
    let again = post(&c, RESPOND, answer.clone(), WITH).await;
    assert_eq!(told(&t, PATH_RESPOND), true);
    update_required(&post(&c, RESPOND, answer, WITHOUT).await);
    assert_eq!(cur.apply(&again), "execute");
    let body = &again.body["decision"]["body"];
    assert_eq!(body["rework"], reworked()["rework"], "{body}");
}

/// The cell refuses an older client before it takes anything, so the same
/// receipt from the newer one goes on.
#[tokio::test]
async fn an_older_client_is_named_to_the_cell_and_its_receipt_is_not_used_up() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26b", "seat-26b", CellPool::Desktop)
            .await;
    let start = c.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let id = json!({"run_id": start.body["run_id"]});

    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&next(&c, &cur, receipt(&["plan"]), WITHOUT).await);
    assert_eq!(told(&t, PATH_NEXT_STEP), false);
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&post(&c, CONTINUE, id.clone(), WITHOUT).await);
    assert_eq!(told(&t, PATH_CONTINUE), false);

    let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    let resume = json!({"run_token": cur.run_token, "resume_state": "suspended"});
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&post(&c, RESPOND, resume.clone(), WITHOUT).await);
    assert_eq!(told(&t, PATH_RESPOND), false);
    let r = post(&c, RESPOND, resume, WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    let r = post(&c, CONTINUE, id, WITH).await;
    assert_eq!(r.body["outcome"], "continued", "{}", r.body);
    assert_eq!(told(&t, PATH_CONTINUE), true);
}

/// A run that waits for its children, and a child: the cell is told of them
/// too, though it gets no list of capabilities for them.
#[tokio::test]
async fn the_cell_is_told_for_a_child_and_for_a_waiting_parent() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26c", "seat-26c", CellPool::Desktop)
            .await;
    let (parent, _, child) = child_one_step_on(&t, &c).await;
    for (caps, says) in [(WITHOUT, false), (WITH, true)] {
        let resume = json!({"run_token": parent.run_token, "resume_state": "suspended"});
        post(&c, RESPOND, resume, caps).await;
        let hit = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("resume");
        assert_eq!(hit.body["approval_changes"], says);
        assert!(hit.body.get("capabilities").is_none(), "{}", hit.body);
    }
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&next(&c, &child, receipt(&["test_report"]), WITHOUT).await);
    assert_eq!(told(&t, PATH_NEXT_STEP), false);

    // A step that did the work again says that it changed nothing.
    let mut unchanged = receipt(&["test_report"]);
    unchanged["changed"] = json!(false);
    let r = next(&c, &child, unchanged, WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("step");
    assert_eq!(hit.body["receipt"]["changed"], false);
}

#[tokio::test]
async fn the_active_list_holds_the_approval_back() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26d", "seat-26d", CellPool::Desktop)
            .await;
    let cur = Cursor::from_start(&c.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(wait());
    let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    for (caps, shown) in [(WITH, true), (WITHOUT, false)] {
        let r = post(&c, ACTIVE, json!({}), caps).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["runs"].as_array().map(Vec::len), Some(1));
        assert_eq!(r.body["runs"][0]["wait"].is_object(), shown, "{}", r.body);
    }
}

/// Out of shape it is the cell's fault; a reason of a later engine passes.
#[tokio::test]
async fn rework_is_two_ids() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26e", "seat-26e", CellPool::Desktop)
            .await;
    for (reason, wait_id, ok) in [
        ("a_later_reason", "wait-push-7", true),
        ("some words of a person", "wait-push-7", false),
        ("changes_requested", "", false),
    ] {
        let mut s = reworked();
        s["rework"] = json!({"reason": reason, "wait_id": wait_id});
        let cur = Cursor::from_start(&c.start_v2("single-issue-cycle").await);
        t.desktop[0].next_step_with(step(s));
        let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
        assert_eq!(r.status == StatusCode::OK, ok, "{reason}: {}", r.body);
        assert_eq!(r.status == StatusCode::BAD_GATEWAY, !ok, "{}", r.body);
    }
}
