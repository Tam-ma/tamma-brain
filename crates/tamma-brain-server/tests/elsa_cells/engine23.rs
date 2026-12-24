//! Tamma engine 23 (#889), against the stand-in cell: `tool_sha256` on a
//! fact of a verification reaches the cell as the client sent it, and
//! `accepted_open_findings` (the stages where a person went on, or
//! finished, with something found still open) reaches the client with the
//! run's ending, on the first answer and on every later one. A malformed
//! list costs only itself, never the ending.

use super::unreadable::kept;
use super::*;

const CAPS: &str = "optional_max_turns, refusal_dispute";

/// The cell's answer with an ending, its own or one the request made, and
/// `list`.
fn ending_with(start: &Value, by_cell: bool, list: &Value) -> Value {
    let mut a = cell_answer(
        start,
        if by_cell {
            json!({"kind": "halt", "body": {"code": "cancelled", "message": "cancelled"}})
        } else {
            json!({"kind": "not_delivered"})
        },
    );
    if by_cell {
        a["ended_by_cell"] = json!(true);
    }
    a["accepted_open_findings"] = list.clone();
    a
}

/// The four ways a run's ending reaches the gateway first.
const WAYS: [&str; 4] = ["receipt", "answer", "resume", "cancel"];

/// A run whose cell answers `way` with an ending that has `list`: that
/// answer, then every other request about the run, all the same bytes.
async fn ended_with(tenant: &str, way: &str, list: &Value) -> Value {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner = t.h.client_on(tenant, tenant, CellPool::Desktop).await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let answer = json!({"wait_id": "wait-1", "choice": "go", "answered_by": "user"});
    let answer = |cur: &Cursor| {
        let mut a = answer.clone();
        a["run_token"] = cur.run_token.clone();
        a
    };
    if way == "answer" {
        wait_next(&t);
        let (kind, r) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "await_human", "{}", shown(&r.body));
    }
    let by_cell = matches!(way, "resume" | "cancel");
    t.desktop[0].fail_next_with_body(200, ending_with(&start.body, by_cell, list));
    let send = || async {
        match way {
            "receipt" => {
                owner
                    .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
                    .await
            }
            "answer" => owner.respond(answer(&cur)).await,
            "resume" => owner.respond(resume_of(&cur)).await,
            _ => cancel(&owner, &cur.run_token).await,
        }
    };
    let first = send().await;
    is_ending(&first, if by_cell { "halt" } else { "complete" });
    shows_no_internals(&t, &first.raw);
    // The cell's later answers have the ending without the list: the
    // gateway's record is what every later request gets.
    t.desktop[0].engine_21_endings(true);
    t.desktop[0].end_roots_with(halt(HaltCode::Cancelled));
    let same = send().await;
    assert!(same.raw == first.raw, "{way} again: {}", shown(&same.body));
    let resumed = owner.respond(resume_of(&cur)).await;
    assert!(resumed.raw == first.raw, "{way}: {}", shown(&resumed.body));
    // The cell, too old for the run after a rollback, says nothing of it.
    t.desktop[0].fail_next_with_error(409, "needs_newer_cell");
    let cancelled = cancel(&owner, &cur.run_token).await;
    assert!(
        cancelled.raw == first.raw,
        "{way}: {}",
        shown(&cancelled.body)
    );
    first.body
}

#[tokio::test]
async fn the_accepted_findings_are_on_the_ending_and_every_replay() {
    let list = contract_fixture()["full"]["cell_ended_response"]["accepted_open_findings"].clone();
    assert_eq!(list, json!(["review", "confirm"]));
    for way in WAYS {
        let body = ended_with(&format!("tenant-e23-{way}"), way, &list).await;
        assert_eq!(body["accepted_open_findings"], list, "{way}: {body}");
    }
}

/// Null, empty, of another shape, a stage twice, no id, or more than a flow
/// has stages: the ending is delivered and recorded without the list.
#[tokio::test]
async fn a_malformed_list_never_loses_the_ending() {
    let many: Vec<String> = (0..65).map(|i| format!("s{i}")).collect();
    let bad = [
        json!(null),
        json!([]),
        json!("review"),
        json!({"review": true}),
        json!(["review", 1]),
        json!(["review", "review"]),
        json!(["review", ""]),
        json!(["review", "A made up sentence."]),
        json!(many),
    ];
    for (i, list) in bad.iter().enumerate() {
        let way = WAYS[i % WAYS.len()];
        let body = ended_with(&format!("tenant-e23m{i}"), way, list).await;
        assert!(
            body.get("accepted_open_findings").is_none(),
            "{list}: {body}"
        );
    }
}

/// The list belongs to an ending: beside a step it is left out, and the
/// step is delivered.
#[tokio::test]
async fn a_list_beside_a_step_is_left_out() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e23s", "seat-e23s", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let step = common::cell::execute("test");
    let mut answer = cell_answer(&start.body, serde_json::to_value(step).expect("step"));
    answer["accepted_open_findings"] = json!(["review"]);
    t.desktop[0].fail_next_with_body(200, answer);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "execute", "{}", shown(&r.body));
    assert!(r.body.get("accepted_open_findings").is_none(), "{}", r.body);
}

/// The hash of a missing tool reaches the cell as the client sent it,
/// also one the cell counts as absent (it takes the receipt all the same).
#[tokio::test]
async fn the_tools_hash_reaches_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let good = "e".repeat(64);
    let facts = [
        json!({"code": "command_not_found", "tool_state": "absent", "tool_sha256": good}),
        json!({"code": "check_unavailable", "tool_state": "absent", "tool_sha256": good}),
        json!({"code": "command_not_found", "tool_state": "absent", "tool_sha256": "E".repeat(64)}),
        json!({"code": "command_not_found", "tool_state": "absent", "tool_sha256": "abc"}),
        json!({"code": "command_not_found", "tool_state": "absent", "tool_sha256": ""}),
        json!({"code": "check_denied", "tool_state": "denied", "tool_sha256": good}),
    ];
    for (i, fact) in facts.into_iter().enumerate() {
        let tenant = format!("tenant-e23t{i}");
        let owner = t.h.client_on(&tenant, &tenant, CellPool::Desktop).await;
        let start = owner
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2",
                       "run_context": {"device_id": "dev-1", "thread_id": tenant,
                                       "origin": "chat"}}),
            )
            .await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r["verification"] = json!({"refusal_id": "rf-0123456789abcdef",
            "dispute_id": "dp-0123456789abcdef", "verdict": "upheld", "facts": [fact],
            "measured_seq": 11, "evidence_sha256": good,
            "allowed_outcomes": ["tool_missing", "unsettled"]});
        let ok = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": r}),
                &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, CAPS)],
            )
            .await;
        assert_eq!(ok.status, StatusCode::OK, "{fact}: {}", ok.body);
        let sent = t.desktop[0]
            .hits_on(PATH_NEXT_STEP)
            .pop()
            .expect("hit")
            .body;
        assert_eq!(sent["receipt"]["verification"], r["verification"]);
    }
}

/// A field on a fact that this gateway does not know, as `tool_sha256` is to
/// one from before #889: `400 bad_request`, whose message names the field,
/// and nothing is recorded. A client may then send the receipt without it
/// (docs/DESKTOP-CLIENT.md): the code and the words are contract.
#[tokio::test]
async fn an_unknown_field_on_a_fact_is_named_and_nothing_is_recorded() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-e23u", "seat-e23u", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let hash = "e".repeat(64);
    let send = |fact: Value| {
        let mut r = receipt(&["plan"]);
        r["verification"] = json!({"refusal_id": "rf-0123456789abcdef",
            "dispute_id": "dp-0123456789abcdef", "verdict": "upheld", "facts": [fact],
            "measured_seq": 11, "evidence_sha256": hash,
            "allowed_outcomes": ["tool_missing", "unsettled"]});
        owner.next(&cur.run_token, cur.step_seq, &cur.stage, r)
    };
    let known = json!({"code": "command_not_found", "tool_state": "absent", "tool_sha256": hash});
    let mut unknown = known.clone();
    unknown["made_up_field"] = json!(hash);
    let before = kept(&t, &store, &cur.run_token);
    for _ in 0..2 {
        let r = send(unknown.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        assert_eq!(r.body["code"], "bad_request", "{}", r.body);
        let message = r.body["message"].as_str().expect("message");
        assert!(
            message.contains("unknown field `made_up_field`"),
            "{message}"
        );
        assert!(!message.contains(&hash), "{message}");
    }
    assert!(t.desktop[0].hits_on(PATH_NEXT_STEP).is_empty());
    assert_eq!(kept(&t, &store, &cur.run_token), before);
    // Without the field it is a first receipt for this step.
    let r = send(known).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(!replayed(&r));
}
