//! Tamma engine 20 (#862): `assumptions`, what Tamma chose where nobody
//! stated a preference, passes through the gateway unchanged in both
//! directions: a start's `issue` and a step's receipt to the cell, and a
//! wait and a `complete` body to the client. It sits on the issue, the
//! receipt, the wait and the body, never inside a question object. Unknown
//! keys of an item pass on; a list or a field over the cell's caps is
//! refused as an oversized field of its kind is. Without the field the wire
//! is as before. And the client capability `marked_answers` (#861) reaches
//! the cell on a start, body or header, without being kept in the token.
//!
//! Made-up text only.

use tamma_brain_protocol::internal::{
    InternalAwaitHuman, InternalCompleteBody, PATH_WORKFLOW_CATALOG,
};
use tamma_brain_protocol::{
    CAPABILITY_MARKED_ANSWERS, CAPABILITY_OPTIONAL_MAX_TURNS, CLIENT_CAPABILITIES_HEADER,
    SEALED_STEP_CAPABILITIES,
};

use super::*;

/// One made-up assumption, with a key the gateway does not know.
fn item(n: usize) -> Value {
    json!({
        "description": format!("Widget {n} gets a round corner."),
        "about": format!("widget {n} corner"),
        "chose": "round",
        "keeps_existing": n % 2 == 0,
        "why": "the other widgets are round",
        "ask_id": format!("q{n}"),
        "changes": "widgets were square",
        "x_future_key": {"nested": [1, true, "kept"]},
    })
}

fn list(n: usize) -> Value {
    Value::Array((0..n).map(item).collect())
}

async fn start_with_issue<'a>(owner: &Client<'a>, issue: Value) -> Resp {
    owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue, "protocol_version": "v2"}),
        )
        .await
}

fn the_wait(assumptions: Option<Value>) -> InternalAwaitHuman {
    let mut w = json!({
        "wait_id": "wait-made-up",
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve the made-up widget plan?",
        "options": [{"id": "approve", "label": "Approve"}, {"id": "change", "label": "Change"}],
        "questions": [{"id": "q1", "text": "Which corner?", "options": ["round", "square"]}],
        "expires_at_ms": 0,
    });
    if let Some(a) = assumptions {
        w["assumptions"] = a;
    }
    serde_json::from_value(w).expect("wait")
}

#[tokio::test]
async fn a_starts_issue_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-as", "seat-as").await;
    let mut with = issue();
    with["assumptions"] = list(2);
    let r = start_with_issue(&owner, with).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(hit.body["issue"]["assumptions"], list(2), "{}", hit.body);

    // Without it, no key at all.
    let r = start_with_issue(&owner, issue()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        hit.body["issue"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

#[tokio::test]
async fn a_receipts_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ar", "seat-ar").await;
    let mut cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let mut r = receipt(&["plan"]);
    r["assumptions"] = list(3);
    let (kind, resp) = cur.step(&owner, r).await;
    assert_eq!(kind, "execute", "{}", resp.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
    assert_eq!(hit.body["receipt"]["assumptions"], list(3), "{}", hit.body);

    // Without it, no key at all.
    let (_, resp) = cur.step(&owner, receipt(&["patch"])).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
    assert!(
        hit.body["receipt"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

/// Over the cell's caps a client's list is refused with `400` before the
/// cell is asked, as an oversized issue or receipt field is.
#[tokio::test]
async fn a_clients_list_over_the_caps_is_refused() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ao", "seat-ao").await;
    let mut long_about = item(0);
    long_about["about"] = json!("a".repeat(121));
    let mut long_text = item(0);
    long_text["why"] = json!("w".repeat(301));
    let mut big_extra = item(0);
    big_extra["x_future_key"] = json!("e".repeat(3000));
    let mut many_extra = item(0);
    for k in 0..9 {
        many_extra[format!("x_{k}")] = json!(k);
    }
    let over = [
        list(17),
        json!([long_about]),
        json!([long_text]),
        json!([big_extra]),
        json!([many_extra]),
    ];
    let mut edge = item(0);
    edge["about"] = json!("a".repeat(120));
    edge["why"] = json!("w".repeat(300));

    let starts = t.desktop[0].hits_on(PATH_START).len();
    for bad in &over {
        let mut i = issue();
        i["assumptions"] = bad.clone();
        let r = start_with_issue(&owner, i).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), starts, "never sent");
    let mut i = issue();
    i["assumptions"] = Value::Array(vec![edge.clone(); 16]);
    let r = start_with_issue(&owner, i).await;
    assert_eq!(r.status, StatusCode::OK, "at the caps: {}", r.body);

    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let nexts = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for bad in &over {
        let mut r = receipt(&["plan"]);
        r["assumptions"] = bad.clone();
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    }
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        nexts,
        "never sent"
    );
}

/// On a wait the list reaches the client as the cell sent it, at the level
/// of the wait, beside `question` and `questions`; each question object
/// keeps only `id`, `text` and `options`. Its replay and
/// `/v1/workflows/active` carry it too.
#[tokio::test]
async fn a_waits_assumptions_reach_the_client_beside_the_questions() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-aw", "seat-aw").await;
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
                "run_context": {"device_id": "dev-1", "thread_id": "thread-aw", "origin": "chat"}
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(2)))));
    let first = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let body = &first.body["decision"]["body"];
    assert_eq!(body["assumptions"], list(2), "{}", first.body);
    for q in body["questions"].as_array().expect("questions") {
        let keys: Vec<&str> = q
            .as_object()
            .expect("q")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["id", "options", "text"], "{q}");
    }

    let again = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert!(replayed(&again), "a replay");
    assert!(again.raw == first.raw, "the cached answer");

    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-aw"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    assert_eq!(
        active.body["runs"][0]["wait"]["assumptions"],
        list(2),
        "{}",
        active.body
    );
}

/// A wait without the field is on the wire as before: no key at all.
#[tokio::test]
async fn a_wait_without_assumptions_is_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-an", "seat-an").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(None)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("assumptions"), "{raw}");
}

/// A cell's list over the caps on a wait is the cell's fault (`502`), as an
/// oversized question is.
#[tokio::test]
async fn a_cells_wait_list_over_the_caps_is_the_cells_fault() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ac", "seat-ac").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(17)))));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(
        !raw.contains("round corner"),
        "the text is not echoed: {raw}"
    );
}

/// On a `complete` body the run's list reaches the client unchanged, so it
/// can hand it to the next flow.
#[tokio::test]
async fn a_complete_bodys_assumptions_reach_the_client() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ad", "seat-ad").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(2)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "complete", "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["assumptions"],
        list(2),
        "{}",
        r.body
    );

    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(17)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

/// `marked_answers` reaches the cell on a start, from the body or the
/// header, and on the catalog. The cell reads it at start only, so it is
/// not kept in the run token: later calls need no header for it.
#[tokio::test]
async fn marked_answers_reaches_the_cell_and_is_not_sealed() {
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_MARKED_ANSWERS));
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-am", "seat-am").await;
    let declared = |hit: &Hit| {
        hit.body["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_MARKED_ANSWERS))
    };

    let r = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": [CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_MARKED_ANSWERS]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(declared(
        &t.desktop[0].hits_on(PATH_START).pop().expect("start")
    ));
    let mut cur = Cursor::from_start(&r);
    let claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
            .expect("claims");
    assert_eq!(claims.sealed_capabilities, 0, "nothing kept");
    let next = owner
        .post(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
        )
        .await;
    assert_eq!(
        next.status,
        StatusCode::OK,
        "no header needed: {}",
        next.body
    );
    cur.apply(&next);

    let header = format!("{CAPABILITY_OPTIONAL_MAX_TURNS}, {CAPABILITY_MARKED_ANSWERS}");
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(CLIENT_CAPABILITIES_HEADER, &header)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(declared(
        &t.desktop[0].hits_on(PATH_START).pop().expect("start")
    ));

    let c = owner
        .catalog_with(&[(CLIENT_CAPABILITIES_HEADER, &header)])
        .await;
    assert_eq!(c.status, StatusCode::OK, "{}", c.body);
    let hit = t.desktop[0]
        .hits_on(PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    assert!(declared(&hit), "{}", hit.body);
}
