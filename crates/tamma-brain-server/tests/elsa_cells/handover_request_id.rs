//! Handover of an open question from the Orchestrator to the person keeps the
//! same `wait_id` (Tamma #907 / #913). Released Desktops (v0.1.70..v0.1.78)
//! derive `client_request_id` from `(wait_id, choice)`, so if the person picks
//! the same choice the Orchestrator sent, the gateway must not reject it with
//! 409 `"client_request_id reused with a different request"`.

use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};

use super::*;

const RESPOND: &str = "/v1/workflows/respond";

fn wait_for(wait_id: &str, orchestrator_can_escalate: bool) -> InternalCellDecision {
    InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: wait_id.into(),
        stage_id: "plan".into(),
        kind: HumanWaitKind::Escalation,
        reason_code: Some("retries_exhausted".into()),
        question: "What should Tamma do next?".into(),
        options: vec![
            WaitOption {
                id: "retry".into(),
                label: "Continue".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
            WaitOption {
                id: "escalate".into(),
                label: "Stop this work".into(),
                orchestrator: orchestrator_can_escalate,
                approves: false,
                action_key: None,
            },
        ],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    })
}

#[tokio::test]
async fn handover_allows_the_person_to_pick_the_same_choice_while_keeping_per_step_replay() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-ho-1", "seat-ho-1", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];

    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);

    cell.next_step_with(wait_for("wait-settle-1", true));
    let (kind, asked) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", asked.body);
    let token_orc = cur.run_token.clone();

    // 1. Orchestrator hands the question over to the person (same wait_id, no orchestrator options).
    cell.respond_with(wait_for("wait-settle-1", false));
    let req_orc = json!({
        "run_token": token_orc,
        "wait_id": "wait-settle-1",
        "choice": "escalate",
        "answered_by": "auto",
        "client_request_id": "wait-settle-1:escalate",
    });
    let handover = owner.post(RESPOND, req_orc.clone()).await;
    assert_eq!(handover.status, StatusCode::OK, "{}", handover.body);
    assert_eq!(handover.body["decision"]["kind"], "await_human");
    assert_eq!(
        handover.body["decision"]["body"]["wait_id"],
        "wait-settle-1"
    );
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);
    assert_eq!(cur.apply(&handover), "await_human");
    let token_person = cur.run_token.clone();
    assert_ne!(token_person, token_orc);

    // 2. Orchestrator's repeated request gets the stored handover reply and never calls the cell again.
    let orc_replay = owner.post(RESPOND, req_orc.clone()).await;
    assert_eq!(orc_replay.status, StatusCode::OK, "{}", orc_replay.body);
    assert_eq!(orc_replay.raw, handover.raw);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);

    // 3. A different body at the Orchestrator's step still conflicts.
    let orc_diff = owner
        .post(
            RESPOND,
            json!({
                "run_token": token_orc,
                "wait_id": "wait-settle-1",
                "choice": "retry",
                "answered_by": "auto",
                "client_request_id": "wait-settle-1:escalate",
            }),
        )
        .await;
    assert_eq!(orc_diff.status, StatusCode::CONFLICT, "{}", orc_diff.body);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);

    // 4. Person picks the same choice under the same client_request_id -> accepted.
    let req_person = json!({
        "run_token": token_person,
        "wait_id": "wait-settle-1",
        "choice": "escalate",
        "answered_by": "user",
        "client_request_id": "wait-settle-1:escalate",
    });
    let person_resp = owner.post(RESPOND, req_person.clone()).await;
    assert_eq!(person_resp.status, StatusCode::OK, "{}", person_resp.body);
    assert_eq!(person_resp.body["decision"]["kind"], "execute");
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);
    assert_eq!(
        cell.hits_on(PATH_RESPOND).pop().expect("hit").body["answered_by"],
        "user"
    );
    assert_eq!(cur.apply(&person_resp), "execute");

    // 5. Person's repeated answer gets the stored reply and never calls the cell again.
    let person_replay = owner.post(RESPOND, req_person).await;
    assert_eq!(
        person_replay.status,
        StatusCode::OK,
        "{}",
        person_replay.body
    );
    assert_eq!(person_replay.raw, person_resp.raw);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);

    // 6. Orchestrator's late retry AFTER the person answered still gets the Orchestrator's
    //    stored handover reply and never counts as a new answer.
    let orc_late = owner.post(RESPOND, req_orc).await;
    assert_eq!(orc_late.status, StatusCode::OK, "{}", orc_late.body);
    assert_eq!(orc_late.raw, handover.raw);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);

    // 7. After the person's non-handover answer stored cid_key, reusing the same
    //    client_request_id with a different body at a later wait still gets 409.
    cell.next_step_with(wait_for("wait-settle-2", false));
    let (kind2, asked2) = cur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind2, "await_human", "{}", asked2.body);
    let reused = owner
        .post(
            RESPOND,
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-settle-2",
                "choice": "retry",
                "answered_by": "user",
                "client_request_id": "wait-settle-1:escalate",
            }),
        )
        .await;
    assert_eq!(reused.status, StatusCode::CONFLICT, "{}", reused.body);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);
}

#[tokio::test]
async fn different_body_under_same_client_request_id_without_handover_still_gets_409() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-ho-2", "seat-ho-2", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];

    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);

    cell.next_step_with(wait_for("wait-only-1", false));
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human");
    let wait1_token = cur.run_token.clone();

    let first = owner
        .post(
            RESPOND,
            json!({
                "run_token": wait1_token,
                "wait_id": "wait-only-1",
                "choice": "retry",
                "answered_by": "user",
                "client_request_id": "wait-only-1:retry",
            }),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(cur.apply(&first), "execute");
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);

    // Same step, different choice, same client_request_id -> 409.
    let same_step_conflict = owner
        .post(
            RESPOND,
            json!({
                "run_token": wait1_token,
                "wait_id": "wait-only-1",
                "choice": "escalate",
                "answered_by": "user",
                "client_request_id": "wait-only-1:retry",
            }),
        )
        .await;
    assert_eq!(
        same_step_conflict.status,
        StatusCode::CONFLICT,
        "{}",
        same_step_conflict.body
    );

    // Later wait, different body, same client_request_id -> 409.
    cell.next_step_with(wait_for("wait-only-2", false));
    let (kind2, _) = cur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind2, "await_human");
    let later_conflict = owner
        .post(
            RESPOND,
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-only-2",
                "choice": "retry",
                "answered_by": "user",
                "client_request_id": "wait-only-1:retry",
            }),
        )
        .await;
    assert_eq!(
        later_conflict.status,
        StatusCode::CONFLICT,
        "{}",
        later_conflict.body
    );
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);
}

#[tokio::test]
async fn handover_and_replays_hold_across_two_gateway_replicas() {
    let id = ReplicaIdentity::generate();
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, Some(id.clone())).await;
    let b = t.replica_with(id, Some(store.clone()));
    let owner_a =
        t.h.client_on("tenant-ho-3", "seat-ho-3", CellPool::Desktop)
            .await;
    let owner_b = Client {
        h: &b,
        bearer: owner_a.bearer.clone(),
        device: owner_a.device.clone(),
        device_id: owner_a.device_id.clone(),
    };
    assert_eq!(owner_b.register().await.status, StatusCode::CREATED);
    let cell = &t.desktop[0];

    let started = owner_a.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);

    cell.next_step_with(wait_for("wait-rep-1", true));
    let (kind, _) = cur.step(&owner_a, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human");

    // Orchestrator hands over on Replica A.
    cell.respond_with(wait_for("wait-rep-1", false));
    let req_orc = json!({
        "run_token": cur.run_token,
        "wait_id": "wait-rep-1",
        "choice": "escalate",
        "answered_by": "auto",
        "client_request_id": "wait-rep-1:escalate",
    });
    let handover = owner_a.post(RESPOND, req_orc.clone()).await;
    assert_eq!(handover.status, StatusCode::OK, "{}", handover.body);
    assert_eq!(cur.apply(&handover), "await_human");

    // Orchestrator retry lands on Replica B -> exact stored handover reply.
    let orc_on_b = owner_b.post(RESPOND, req_orc.clone()).await;
    assert_eq!(orc_on_b.status, StatusCode::OK, "{}", orc_on_b.body);
    assert_eq!(orc_on_b.raw, handover.raw);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 1);

    // Person answers with the same choice on Replica B -> accepted.
    let req_person = json!({
        "run_token": cur.run_token,
        "wait_id": "wait-rep-1",
        "choice": "escalate",
        "answered_by": "user",
        "client_request_id": "wait-rep-1:escalate",
    });
    let person_on_b = owner_b.post(RESPOND, req_person.clone()).await;
    assert_eq!(person_on_b.status, StatusCode::OK, "{}", person_on_b.body);
    assert_eq!(person_on_b.body["decision"]["kind"], "execute");
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);

    // Person retry on Replica A -> stored person reply; late Orchestrator retry on Replica A -> stored handover reply.
    let person_on_a = owner_a.post(RESPOND, req_person).await;
    assert_eq!(person_on_a.status, StatusCode::OK, "{}", person_on_a.body);
    assert_eq!(person_on_a.raw, person_on_b.raw);

    let late_orc_on_a = owner_a.post(RESPOND, req_orc).await;
    assert_eq!(
        late_orc_on_a.status,
        StatusCode::OK,
        "{}",
        late_orc_on_a.body
    );
    assert_eq!(late_orc_on_a.raw, handover.raw);
    assert_eq!(cell.hits_on(PATH_RESPOND).len(), 2);
}
