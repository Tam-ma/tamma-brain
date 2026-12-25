//! A seat's runs by their run id on the real cells (Tamma #902, #903, #904):
//! the list of open runs, a cancel, a step that waits for a person, and going
//! on after a lost answer. Part of `real_cell_disputes` (real_engine22.rs).
//!
//! Made-up runs only. Each case has a seat of its own, so its lists hold only
//! its own runs.

use super::real_engine22::*;
use super::*;
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

const OPEN: &str = "/v1/workflows/open";
const CANCEL_OPEN: &str = "/v1/workflows/open/cancel";
const CONTINUE: &str = "/v1/workflows/continue";
const RESPOND: &str = "/v1/workflows/respond";
const ACTIVE: &str = "/v1/workflows/active";
/// A made-up flow of both pools, whose blocked step waits for a person.
const NOTES: &str = "hold-notes";

/// Cells with the three routes: run.sh reads it from their source.
pub(super) fn by_run_id_found() -> bool {
    required_or_found("BY_RUN_ID")
}

/// Cells that answer a continue for an issue cycle that waits for its
/// subtasks: run.sh reads it from their source.
pub(super) fn waiting_parent_found() -> bool {
    required_or_found("BY_RUN_ID_PARENT")
}

/// `body` to `path`, which must be taken.
async fn taken(c: &Client<'_>, path: &str, body: Value) -> Value {
    let r = c.post(path, body).await;
    assert_eq!(r.status, StatusCode::OK, "{path}: {}", shown(&r.body));
    r.body
}

async fn start_as(c: &Client<'_>, body: Value) -> (String, Cursor, Value) {
    let start = c
        .post_with_headers(
            "/v1/workflows/start",
            body,
            &[(CLIENT_CAPABILITIES_HEADER, "optional_max_turns, for_each")],
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let id = start.body["run_id"].as_str().expect("run id").to_string();
    let cur = Cursor::from_start(&start);
    (id, cur, start.body["directive"].clone())
}

async fn notes(c: &Client<'_>) -> (String, Cursor, Value) {
    let body = json!({"workflow_id": NOTES, "issue": issue(), "protocol_version": "v2"});
    start_as(c, body).await
}

/// The run goes on: the cursor of its new token, and the decision.
async fn goes_on(c: &Client<'_>, id: &str) -> (Cursor, Value) {
    let r = taken(c, CONTINUE, json!({"run_id": id})).await;
    assert_eq!(r["outcome"], "continued", "{}", shown(&r));
    assert_eq!(r["run_id"], id);
    let decision = r["next"]["decision"].clone();
    let body = &decision["body"];
    let cur = Cursor {
        run_token: r["next"]["run_token"].clone(),
        step_seq: body["step_seq"].as_u64().unwrap_or_default(),
        stage: body["stage_id"].as_str().unwrap_or_default().to_string(),
    };
    (cur, decision)
}

fn replaced(r: &Resp) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", shown(&r.body));
    assert_eq!(r.body["reason"], "token_replaced", "{}", shown(&r.body));
}

fn blocked(step: &Value) -> Value {
    as_role(json!({"status": "blocked", "documents": []}), step)
}

/// At a question: listed, given again under a new token, nobody else's, and
/// ended by its id. Then every answer says that it is over.
pub(super) async fn a_question_by_its_run_id(c: &Client<'_>, other: &Client<'_>) {
    let (id, mut old, step) = notes(c).await;
    let (kind, wait) = old.step(c, blocked(&step)).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait = wait.body["decision"]["body"].clone();

    let list = taken(c, OPEN, json!({})).await;
    assert_eq!(list["runs"].as_array().map(Vec::len), Some(1), "{list}");
    let run = &list["runs"][0];
    assert_eq!(run["run_id"], id.as_str());
    assert_eq!(run["waiting_for"], "human");
    assert_eq!(run["waits_for_person"], true);
    assert_eq!(run["wait_kind"], wait["kind"]);
    let text = list.to_string();
    for private in ["elsa", "bookmark", "token"] {
        assert!(!text.contains(private), "{private}: {text}");
    }

    let (cur, decision) = goes_on(c, &id).await;
    assert_eq!(decision["kind"], "await_human", "{}", shown(&decision));
    assert_eq!(decision["body"]["wait_id"], wait["wait_id"]);
    assert_eq!(decision["body"]["options"], wait["options"]);
    let token = |cur: &Cursor| json!({"run_token": cur.run_token});
    replaced(&c.post("/v1/workflows/events", token(&old)).await);
    let events = taken(c, "/v1/workflows/events", token(&cur)).await;
    eprintln!(">>> {CHECK}: by run id: the events: {}", shown(&events));

    let none = other.post(OPEN, json!({})).await;
    assert_eq!(none.body["runs"], json!([]), "{}", none.body);
    for path in [CONTINUE, CANCEL_OPEN] {
        let r = other.post(path, json!({"run_id": id})).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {}", r.body);
    }

    for _ in 0..2 {
        let r = taken(c, CANCEL_OPEN, json!({"run_id": id})).await;
        assert_eq!(r["outcome"], "cancelled", "{r}");
    }
    assert_eq!(taken(c, OPEN, json!({})).await["runs"], json!([]));
    let over = taken(c, CONTINUE, json!({"run_id": id})).await;
    assert_eq!(over["outcome"], "already_ended", "{over}");
    assert_eq!(over["ended_code"], "cancelled", "{over}");
    assert!(over.get("next").is_none(), "{over}");
}

/// A step whose computer waits for a person: said, listed, taken back; and
/// the step itself is the same after going on.
pub(super) async fn a_step_that_waits_for_a_person(c: &Client<'_>) {
    let (id, mut cur, step) = notes(c).await;
    let report = |cur: &Cursor, waits: bool| json!({"run_token": cur.run_token, "resume_state": "interrupted", "step_waits_for_person": waits});
    let at = (cur.step_seq, cur.stage.clone());
    let mut since = Value::Null;
    for _ in 0..2 {
        let r = taken(c, RESPOND, report(&cur, true)).await;
        assert_eq!(r["decision"]["kind"], "execute", "{}", shown(&r));
        cur.run_token = r["run_token"].clone();
        let list = taken(c, ACTIVE, json!({})).await;
        let now = list["runs"][0]["step_waits_since_ms"].clone();
        assert!(now.is_u64(), "{}", shown(&list));
        assert!(since.is_null() || since == now, "the first time counts");
        since = now;
    }
    let list = taken(c, OPEN, json!({})).await;
    assert_eq!(list["runs"][0]["waiting_for"], "step", "{list}");
    assert_eq!(list["runs"][0]["waits_for_person"], true, "{list}");

    let (mut cur, decision) = goes_on(c, &id).await;
    assert_eq!(decision["kind"], "execute", "{}", shown(&decision));
    assert_eq!((cur.step_seq, cur.stage.clone()), at);
    let r = taken(c, RESPOND, report(&cur, false)).await;
    cur.run_token = r["run_token"].clone();
    let list = taken(c, ACTIVE, json!({})).await;
    assert!(list["runs"][0].get("step_waits_since_ms").is_none());
    let list = taken(c, OPEN, json!({})).await;
    assert_eq!(list["runs"][0]["waits_for_person"], false, "{list}");

    let (kind, r) = cur.step(c, blocked(&step)).await;
    assert_eq!(kind, "await_human", "{}", shown(&r.body));
    taken(c, CANCEL_OPEN, json!({"run_id": id})).await;
}

/// A parent and its parts: each goes on, a part that ended comes with its
/// proof, and with all of them ended the parent takes the results in.
pub(super) async fn a_parent_with_its_parts(c: &Client<'_>) {
    let (id, mut root, _) = start_as(c, made_up_cycle("By run id", &["fanout:2"])).await;
    let (kind, spawn) = root.step(c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let (_, old) = child_of(&spawn);

    let mut proofs = Vec::new();
    for left in [2, 1] {
        let (_, decision) = goes_on(c, &id).await;
        let children = decision["body"]["children"].as_array().expect("children");
        assert_eq!(children.len(), left, "{}", shown(&decision));
        let first = &children[0];
        let mut child = Cursor {
            run_token: first["child_run_token"].clone(),
            step_seq: first["directive"]["step_seq"].as_u64().expect("seq"),
            stage: first["directive"]["stage_id"]
                .as_str()
                .expect("stage")
                .into(),
        };
        if left == 2 {
            let r = receipt(&["patch"]);
            replaced(&c.next(&old.run_token, old.step_seq, &old.stage, r).await);
        }
        assert_eq!(child.step(c, receipt(&["patch"])).await.0, "execute");
        let (kind, done) = child.step(c, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", shown(&done.body));
        proofs.push((
            first["child_run_id"].clone(),
            done.body["run_token"].clone(),
        ));
    }

    let (mut root, decision) = goes_on(c, &id).await;
    assert_eq!(decision["body"]["children"], json!([]));
    let states = decision["body"]["child_states"].as_array().expect("states");
    assert_eq!(states.len(), 2, "{}", shown(&decision));
    let mut summaries = Vec::new();
    for (child, proof) in &proofs {
        let state = states.iter().find(|s| s["child_run_id"] == *child);
        let state = state.expect("each part");
        assert_eq!(state["state"], "ended", "{state}");
        assert_eq!(state["outcome"], "completed", "{state}");
        assert!(state["completion_proof"] == *proof, "one proof");
        summaries.push(json!({"child_run_id": child, "outcome": "completed",
                              "completion_proof": proof}));
    }
    let mut join = receipt(&[]);
    join["child_summaries"] = json!(summaries);
    let (kind, r) = root.step(c, join).await;
    assert_eq!(kind, "execute", "{}", shown(&r.body));
    assert_eq!(root.stage, "verify");
    taken(c, CANCEL_OPEN, json!({"run_id": id})).await;
}
