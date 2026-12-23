//! Tamma engine 20 (#862): `assumptions`, what Tamma chose where nobody
//! stated a preference. From the client (a start's or an evaluate's
//! `issue`, a step's or an evaluate's receipt) it reaches the cell as sent,
//! whatever its shape: the cell normalises it and never refuses over it, so
//! neither does the gateway. Only a list over the size cap is trimmed from
//! the end. From the cell (a wait, `/active`, a `complete` body) it is read
//! typed and within the cell's caps, else the cell's fault (`502`). It sits
//! on the issue, the receipt, the wait and the body, never inside a question
//! object. Without the field the wire is as before. "Unchanged" is by
//! value: key order is not kept. And the client capability `marked_answers`
//! (#861) reaches the cell on a start, body or header, without being kept in
//! the token.
//!
//! Made-up text only.

use tamma_brain_protocol::internal::{
    InternalAwaitHuman, InternalCompleteBody, PATH_WORKFLOW_CATALOG,
};
use tamma_brain_protocol::{
    limits::MAX_CLIENT_ASSUMPTIONS_BYTES, CAPABILITY_MARKED_ANSWERS, CAPABILITY_OPTIONAL_MAX_TURNS,
    CLIENT_CAPABILITIES_HEADER, SEALED_STEP_CAPABILITIES,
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

/// What Tamma's reader (#862) takes without refusing, as its own tests
/// send it: wrong types, items that are not objects, a non-list, texts and
/// counts over the cell's caps.
fn odd_shapes() -> Vec<Value> {
    let mut over = item(0);
    over["about"] = json!("a".repeat(121));
    over["why"] = json!("w".repeat(301));
    let mut many_extra = item(0);
    for k in 0..9 {
        many_extra[format!("x_{k}")] = json!(k);
    }
    vec![
        json!([{"description": "A made-up choice.", "ask_id": 7, "keeps_existing": "yes"}]),
        json!([{}, null, 3, "", {"description": "Another made-up choice."}]),
        json!("none"),
        json!(["A made-up choice, as a string."]),
        json!({"description": "Not a list."}),
        json!([over]),
        json!([many_extra]),
        list(17),
    ]
}

/// Each odd shape reaches the cell as sent, on a start and on a step.
#[tokio::test]
async fn a_clients_odd_shapes_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ao", "seat-ao").await;
    for shape in odd_shapes() {
        let mut i = issue();
        i["assumptions"] = shape.clone();
        let r = start_with_issue(&owner, i).await;
        assert_eq!(r.status, StatusCode::OK, "{shape}: {}", r.body);
        let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
        assert_eq!(hit.body["issue"]["assumptions"], shape);

        let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
        let mut r = receipt(&["plan"]);
        r["assumptions"] = shape.clone();
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::OK, "{shape}: {}", resp.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
        assert_eq!(hit.body["receipt"]["assumptions"], shape);
    }
}

/// A made-up item of about `bytes` bytes.
fn big(n: usize, bytes: usize) -> Value {
    json!({"description": format!("Made-up choice {n}."), "why": "w".repeat(bytes)})
}

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).expect("json").len()
}

/// The list as it reached the cell is the longest prefix of `sent` within
/// the cap.
fn assert_trimmed(got: &Value, sent: &[Value]) {
    let got = got.as_array().expect("still a list");
    assert!(!got.is_empty() && got.len() < sent.len(), "{}", got.len());
    assert_eq!(got[..], sent[..got.len()]);
    assert!(size(&Value::Array(got.clone())) <= MAX_CLIENT_ASSUMPTIONS_BYTES);
    let one_more = Value::Array(sent[..=got.len()].to_vec());
    assert!(size(&one_more) > MAX_CLIENT_ASSUMPTIONS_BYTES);
}

/// Over the size cap a list loses items from the end until it fits; a
/// first item or a non-list over it drops the field. Never a refusal.
#[tokio::test]
async fn a_clients_list_over_the_size_cap_is_trimmed_not_refused() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-at", "seat-at").await;
    let items: Vec<Value> = (0..16).map(|n| big(n, 3000)).collect();
    assert!(size(&Value::Array(items.clone())) > MAX_CLIENT_ASSUMPTIONS_BYTES);

    let mut i = issue();
    i["assumptions"] = Value::Array(items.clone());
    let r = start_with_issue(&owner, i).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_trimmed(&hit.body["issue"]["assumptions"], &items);

    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let mut r = receipt(&["plan"]);
    r["assumptions"] = Value::Array(items.clone());
    let resp = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, r)
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
    assert_trimmed(&hit.body["receipt"]["assumptions"], &items);

    for dropped in [
        json!([big(0, MAX_CLIENT_ASSUMPTIONS_BYTES), big(1, 10)]),
        json!("n".repeat(MAX_CLIENT_ASSUMPTIONS_BYTES + 1)),
    ] {
        let mut i = issue();
        i["assumptions"] = dropped;
        let r = start_with_issue(&owner, i).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
        assert!(
            hit.body["issue"].get("assumptions").is_none(),
            "{}",
            hit.body["issue"]
        );
    }
}

/// An evaluate's `issue` and `receipt` carry the field to the cell as sent;
/// without it, no key at all.
#[tokio::test]
async fn an_evaluates_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ae", "seat-ae").await;
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let token = &started.body["run_token"];
    let shape = json!([{}, "A made-up choice, as a string.", {"ask_id": 7}]);
    let mut i = issue();
    i["assumptions"] = shape.clone();
    let mut r = receipt(&["plan"]);
    r["assumptions"] = list(2);
    let ev = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided",
                   "issue": i, "receipt": r}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    let hit = t.desktop[0].hits_on(PATH_EVALUATE).pop().expect("evaluate");
    assert_eq!(hit.body["issue"]["assumptions"], shape, "{}", hit.body);
    assert_eq!(hit.body["receipt"]["assumptions"], list(2), "{}", hit.body);

    let ev = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided",
                   "issue": issue(), "receipt": receipt(&["plan"])}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    let hit = t.desktop[0].hits_on(PATH_EVALUATE).pop().expect("evaluate");
    assert!(
        hit.body["issue"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
    assert!(
        hit.body["receipt"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

/// A wait the cell gives in answer to a `respond`, an answer or a resume,
/// reaches the client with its list.
#[tokio::test]
async fn a_respond_or_resume_wait_carries_assumptions() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ar2", "seat-ar2").await;

    // A resume of a suspended run that the cell answers with a wait.
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].respond_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(2)))));
    let resumed = owner
        .respond(json!({"run_token": cur.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
    assert_eq!(
        resumed.body["decision"]["kind"], "await_human",
        "{}",
        resumed.body
    );
    assert_eq!(resumed.body["decision"]["body"]["assumptions"], list(2));

    // An answer to a wait that the cell answers with another wait.
    let mut next = the_wait(Some(list(3)));
    next.wait_id = "wait-made-up-2".into();
    t.desktop[0].respond_with(InternalCellDecision::AwaitHuman(next));
    let answered = owner
        .respond(
            json!({"run_token": resumed.body["run_token"], "wait_id": "wait-made-up",
                        "choice": "approve", "answered_by": "user"}),
        )
        .await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    assert_eq!(
        answered.body["decision"]["kind"], "await_human",
        "{}",
        answered.body
    );
    assert_eq!(answered.body["decision"]["body"]["assumptions"], list(3));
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

/// A v1 client gets no `complete` body, so no `assumptions` either.
#[tokio::test]
async fn a_v1_client_gets_no_assumptions_on_complete() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-a1", "seat-a1").await;
    let cur = Cursor::from_start(&owner.start("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(2)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1", "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "complete", "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("assumptions"), "{raw}");
}

/// `marked_answers` reaches the cell on a start, from the body or the
/// header, and on the catalog: forwarded ahead of the cell, which is to
/// read it at start only (Tam-ma/tamma#861). So it is not kept in the run
/// token: later calls need no header for it.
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
