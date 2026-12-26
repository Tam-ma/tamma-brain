//! `POST /v1/workflows/continue`: a seat goes on with its run after its
//! computer lost the last answer. The run does not move, and from then on
//! only the new token counts.

use tamma_brain_protocol::internal::PATH_CONTINUE;

use super::*;

const CONTINUE: &str = "/v1/workflows/continue";

async fn go_on(c: &Client<'_>, run_id: &str) -> Resp {
    c.post(CONTINUE, json!({"run_id": run_id})).await
}

/// The cursor of a run that goes on, and its answer.
async fn goes_on(c: &Client<'_>, run_id: &str) -> (Cursor, Value) {
    let r = go_on(c, run_id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["outcome"], "continued", "{}", r.body);
    assert_eq!(r.body["run_id"], run_id);
    let next = r.body["next"].clone();
    let body = &next["decision"]["body"];
    let cur = Cursor {
        run_token: next["run_token"].clone(),
        step_seq: body["step_seq"].as_u64().unwrap_or_default(),
        stage: body["stage_id"].as_str().unwrap_or_default().to_string(),
    };
    (cur, next)
}

fn run_id(start: &Resp) -> String {
    start.body["run_id"].as_str().expect("run id").to_string()
}

fn replaced(r: &Resp) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["code"], "conflict", "{}", r.body);
    assert_eq!(r.body["reason"], "token_replaced", "{}", r.body);
}

fn clarify() -> Value {
    let mut r = receipt(&["plan"]);
    r["requirements"] = json!({"verdict": "clarify", "new_questions": true,
        "questions": [{"id": "q1", "text": "Which platforms?", "options": ["macOS"]}]});
    r
}

async fn at_question(c: &Client<'_>) -> (String, Cursor, Value) {
    let start = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
                   "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let (kind, r) = cur.step(c, clarify()).await;
    assert_eq!(kind, "await_human");
    (run_id(&start), cur, r.body["decision"]["body"].clone())
}

/// The answer to a step is lost: the same step again, and its receipt counts
/// once, under the new token.
#[tokio::test]
async fn the_run_goes_on_at_the_step_it_is_at_in_both_pools() {
    for pool in [CellPool::Saas, CellPool::Desktop] {
        let t = topology(&["d-1"], &["s-1"]).await;
        let c = t.h.client_on("tenant-cs", "seat-cs", pool).await;
        let start = c.start_v2("single-issue-cycle").await;
        let first = Cursor::from_start(&start);
        let id = run_id(&start);
        let mut lost = Cursor::from_start(&start);
        let (kind, _) = lost.step(&c, receipt(&["plan"])).await;
        assert_eq!(kind, "execute");

        let (mut cur, _) = goes_on(&c, &id).await;
        assert_eq!((cur.step_seq, &cur.stage), (lost.step_seq, &lost.stage));
        assert_ne!(cur.run_token, lost.run_token);

        // Every token from before, also for an answer that is kept.
        for old in [&first, &lost] {
            replaced(
                &c.next(&old.run_token, old.step_seq, &old.stage, receipt(&["plan"]))
                    .await,
            );
        }
        for (path, body) in [
            (
                "/v1/workflows/respond",
                json!({"run_token": lost.run_token, "resume_state": "suspended"}),
            ),
            ("/v1/workflows/events", json!({"run_token": lost.run_token})),
            ("/v1/workflows/cancel", json!({"run_token": lost.run_token})),
        ] {
            replaced(&c.post(path, body).await);
        }

        let (kind, _) = cur.step(&c, receipt(&["test_report"])).await;
        assert_ne!(kind, "halt");
        assert!(cur.step_seq > lost.step_seq || kind == "complete");
    }
}

#[tokio::test]
async fn an_open_question_is_given_again_and_can_then_be_answered() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-cq", "seat-cq").await;
    let (id, lost, wait) = at_question(&c).await;
    // Days later: a question has no end.
    t.h.advance(200 * 3_600_000);
    let c = c.refreshed();
    let (cur, next) = goes_on(&c, &id).await;
    assert_eq!(next["decision"]["kind"], "await_human", "{next}");
    let again = next["decision"]["body"].clone();
    assert_eq!(again["questions"], wait["questions"]);
    assert_eq!(again["options"], wait["options"]);

    // The answer counts under the new token only.
    replaced(&answer_wait(&c, &lost, &wait, "answer", None, "req-old").await);
    let sent = t.desktop[0].hits_on(PATH_RESPOND).len();
    let answered = answer_wait(&c, &cur, &again, "answer", None, "req-new").await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), sent + 1);
}

/// Two computers of one seat: the last to ask has the run, the other hears so
/// on its next call.
#[tokio::test]
async fn another_computer_takes_the_run_over_and_the_first_hears_it() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ct", "seat-ct").await;
    let start = owner.start_v2("single-issue-cycle").await;
    let id = run_id(&start);
    let laptop = second_device(&owner, "dev-laptop").await;

    let (here, _) = goes_on(&owner, &id).await;
    let (mut there, _) = goes_on(&laptop, &id).await;
    replaced(
        &owner
            .next(
                &here.run_token,
                here.step_seq,
                &here.stage,
                receipt(&["plan"]),
            )
            .await,
    );
    assert_eq!(there.step(&laptop, receipt(&["plan"])).await.0, "execute");
}

/// Asked at the same moment, exactly the last token given out works.
#[tokio::test]
async fn two_at_once_leave_one_token() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-c2", "seat-c2").await;
    let start = owner.start_v2("single-issue-cycle").await;
    let id = run_id(&start);
    let laptop = second_device(&owner, "dev-laptop").await;
    let (a, b) = tokio::join!(go_on(&owner, &id), go_on(&laptop, &id));
    let mut works = 0;
    for (c, r) in [(&owner, a), (&laptop, b)] {
        if r.status != StatusCode::OK {
            replaced(&r);
            continue;
        }
        let token = &r.body["next"]["run_token"];
        let body = json!({"run_token": token});
        let events = c.post("/v1/workflows/events", body).await;
        if events.status == StatusCode::OK {
            works += 1;
        } else {
            replaced(&events);
        }
    }
    assert_eq!(works, 1);
}

/// Not another seat's, tenant's or pool's, and nothing tells it from a run
/// that never was.
#[tokio::test]
async fn anyone_else_gets_the_answer_for_a_run_that_does_not_exist() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-cn", "seat-cn").await;
    let (id, cur, _) = at_question(&owner).await;
    let never = uuid::Uuid::new_v4().to_string();
    for (tenant, seat) in [("tenant-cn", "seat-other"), ("tenant-other", "seat-cn")] {
        let other = t.h.client(tenant, seat).await;
        let theirs = go_on(&other, &id).await;
        let none = go_on(&other, &never).await;
        assert_eq!(theirs.status, StatusCode::NOT_FOUND, "{}", theirs.body);
        assert_eq!((theirs.status, &theirs.body), (none.status, &none.body));
    }
    let saas = owner.on_surface(CellPool::Saas);
    let r = go_on(&saas, &id).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(t.desktop[0].hits_on(PATH_CONTINUE).is_empty());

    let bad = go_on(&owner, "run-1").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.body);
    // The owner's token still counts.
    let body = json!({"run_token": cur.run_token});
    let r = owner.post("/v1/workflows/events", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn a_run_that_is_over_says_how_and_gives_no_token() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-ce", "seat-ce").await;
    // Ended with the client's own call.
    let (id, cur, _) = at_question(&c).await;
    let over = cancel(&c, &json!(cur.run_token)).await;
    assert_eq!(over.status, StatusCode::OK, "{}", over.body);
    // Ended by the cell, unknown to the gateway.
    let (silent, _, _) = at_question(&c).await;
    t.desktop[0].end_roots_with(InternalCellDecision::Halt(HaltReason {
        code: HaltCode::RunExpired,
        message: "over".into(),
        reason_code: None,
        open_actions: Vec::new(),
    }));
    for (id, code) in [(id, "cancelled"), (silent, "run_expired")] {
        let r = go_on(&c, &id).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body,
            json!({"protocol_version": "v2", "run_id": id, "outcome": "already_ended",
                   "ended": "halt", "ended_code": code})
        );
    }
}

/// A parent goes on with its parts, and each part also by its own id.
#[tokio::test]
async fn a_parent_and_its_parts_go_on() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-cp", "seat-cp", CellPool::Desktop)
            .await;
    let (parent, child_id, held) = child_one_step_on(&t, &c).await;
    let child_id = child_id.as_str().expect("id").to_string();
    let tokens = t.h.state.engine.tokens();
    let claims = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("claims");

    let (own, _) = goes_on(&c, &child_id).await;
    assert_eq!((own.step_seq, &own.stage), (held.step_seq, &held.stage));
    replaced(
        &c.next(
            &held.run_token,
            held.step_seq,
            &held.stage,
            receipt(&["test_report"]),
        )
        .await,
    );

    let (again, next) = goes_on(&c, &claims.run_id.to_string()).await;
    assert_eq!(next["decision"]["kind"], "spawn_sub_workflows", "{next}");
    let child = &next["decision"]["body"]["children"][0];
    assert_eq!(child["child_run_id"], child_id.as_str());
    replaced(
        &c.next(
            &own.run_token,
            own.step_seq,
            &own.stage,
            receipt(&["test_report"]),
        )
        .await,
    );
    let mut child = Cursor {
        run_token: child["child_run_token"].clone(),
        step_seq: child["directive"]["step_seq"].as_u64().expect("seq"),
        stage: child["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .into(),
    };
    assert_eq!(child.step_seq, held.step_seq);
    let (kind, done) = child.step(&c, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(&c, &again, &json!(child_id), &done.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(joined.body["decision"]["kind"], "complete");
}

/// The computer lost the answer in which the last part ended. The parent
/// goes on with that part's proof and takes its result in.
#[tokio::test]
async fn a_part_that_ended_gives_its_proof_with_the_parent() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-pp", "seat-pp", CellPool::Desktop)
            .await;
    let (parent, child_id, mut child) = child_one_step_on(&t, &c).await;
    let claims = t.h.state.engine.tokens();
    let claims = claims
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("claims");
    let (kind, done) = child.step(&c, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);

    let (again, next) = goes_on(&c, &claims.run_id.to_string()).await;
    let body = &next["decision"]["body"];
    assert_eq!(body["children"], json!([]), "{next}");
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": child_id, "state": "ended", "outcome": "completed",
                "completion_proof": done.body["run_token"]}])
    );
    // No other answer names a proof: the part itself is over.
    let own = go_on(&c, child_id.as_str().expect("id")).await;
    assert_eq!(own.body["outcome"], "already_ended");
    assert!(!own.body.to_string().contains("completion_proof"));

    let proof = &body["child_states"][0]["completion_proof"];
    let joined = fan_in(&c, &again, &child_id, proof).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(joined.body["decision"]["kind"], "complete");
}

/// A part that ended with its answer lost, and its parent gone on with: the
/// parent's id, its cursor, the part's id and the proof the parent was given.
async fn proof_after_a_lost_end(t: &Topology, c: &Client<'_>) -> (String, Cursor, Value, Value) {
    let (parent, child_id, mut child) = child_one_step_on(t, c).await;
    let tokens = t.h.state.engine.tokens();
    let id = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("claims")
        .run_id
        .to_string();
    let (kind, done) = child.step(c, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let (again, next) = goes_on(c, &id).await;
    let proof = next["decision"]["body"]["child_states"][0]["completion_proof"].clone();
    assert!(proof.is_string(), "{next}");
    (id, again, child_id, proof)
}

/// The part's last answer is lost, and then the parent's too. The same receipt
/// gets the same answer, and the parent's own id says that it is over.
#[tokio::test]
async fn the_parents_lost_answer_is_given_again_for_the_same_proof() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-pl", "seat-pl", CellPool::Desktop)
            .await;
    let (id, parent, child_id, proof) = proof_after_a_lost_end(&t, &c).await;
    let lost = fan_in(&c, &parent, &child_id, &proof).await;
    assert_eq!(lost.status, StatusCode::OK, "{}", lost.body);
    assert_eq!(lost.body["decision"]["kind"], "complete");

    let again = fan_in(&c, &parent, &child_id, &proof).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(again.raw == lost.raw, "{} {}", again.body, lost.body);

    let over = go_on(&c, &id).await;
    assert_eq!(over.body["outcome"], "already_ended", "{}", over.body);
    assert_eq!(over.body["ended"], "complete", "{}", over.body);
    assert!(!over.body.to_string().contains("completion_proof"));
}

/// The proof counts for that part of that parent of that account, as the end
/// it was, and a parent that was cancelled takes nothing in.
#[tokio::test]
async fn a_proof_from_elsewhere_or_for_a_cancelled_parent_is_refused() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-pf", "seat-pf", CellPool::Desktop)
            .await;
    let other =
        t.h.client_on("tenant-pg", "seat-pg", CellPool::Desktop)
            .await;
    let (_, parent, child_id, proof) = proof_after_a_lost_end(&t, &c).await;
    let (_, second, second_id, second_proof) = proof_after_a_lost_end(&t, &c).await;
    let (_, _, their_id, their_proof) = proof_after_a_lost_end(&t, &other).await;
    for (id, bad) in [
        (&second_id, &second_proof),
        (&child_id, &second_proof),
        (&their_id, &their_proof),
        (&child_id, &their_proof),
        (&child_id, &parent.run_token),
    ] {
        let r = fan_in(&c, &parent, id, bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    let lie = fan_in_as(&c, &parent, &child_id, "escalated", &proof).await;
    assert_eq!(lie.status, StatusCode::BAD_REQUEST, "{}", lie.body);

    // None of it moved the parent.
    let joined = fan_in(&c, &parent, &child_id, &proof).await;
    assert_eq!(
        joined.body["decision"]["kind"], "complete",
        "{}",
        joined.body
    );

    let stopped = cancel(&c, &second.run_token).await;
    assert_eq!(stopped.status, StatusCode::OK, "{}", stopped.body);
    let late = fan_in(&c, &second, &second_id, &second_proof).await;
    assert_ne!(late.body["decision"]["kind"], "complete", "{}", late.body);
    assert!(
        late.status != StatusCode::OK || late.body["decision"]["body"]["code"] == "cancelled",
        "{}",
        late.body
    );
}

/// A record that is not that part's end gives no proof, and keeps nobody
/// from going on with the parent.
#[tokio::test]
async fn a_parts_bad_record_gives_no_proof_and_keeps_nobody() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let c =
        t.h.client_on("tenant-pb", "seat-pb", CellPool::Desktop)
            .await;
    // Another run of the seat that ended, with a good record of its own.
    let other = c.start_v2("single-issue-cycle").await;
    let over = cancel(&c, &other.body["run_token"]).await;
    assert_eq!(over.status, StatusCode::OK, "{}", over.body);

    let (parent, child_id, _) = child_one_step_on(&t, &c).await;
    let tokens = t.h.state.engine.tokens();
    let id = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("claims")
        .run_id
        .to_string();
    let child = child_id.as_str().expect("id").parse::<uuid::Uuid>();
    let child = *child.expect("uuid").as_bytes();
    for record in [&b"{}"[..], &over.raw[..]] {
        *store.terminal_as.lock().expect("lock") = Some((child, record.into()));
        let (_, next) = goes_on(&c, &id).await;
        assert!(!next.to_string().contains("completion_proof"), "{next}");
    }
}

/// A part that ended after `continue` prepared its new token (so the cell
/// still returned it in `children`) but before `give_proofs` ran is taken out
/// of `children`: it appears only in `child_states` as ended with its proof,
/// other children stay unchanged, and an empty `children` list still works for
/// fan-in with that proof.
#[tokio::test]
async fn a_part_with_a_proof_is_taken_out_of_children() {
    use tamma_brain_core::token;
    use tamma_brain_protocol::{
        ContinueRunResponse, Decision, NextStepResponse, RunOutcome, RunSummary,
        PROTOCOL_VERSION_V2,
    };

    let terminal_record =
        |tokens: &token::TokenCodec, child_token: &Value| -> (String, Arc<[u8]>) {
            let mut ended = tokens
                .open_unchecked_expiry(child_token.as_str().expect("child token"))
                .expect("child claims");
            ended.flags |= token::FLAG_TERMINAL | token::FLAG_COMPLETED;
            let proof = tokens.seal(&ended).expect("seal terminal");
            let resp = NextStepResponse {
                protocol_version: PROTOCOL_VERSION_V2.into(),
                run_token: proof.clone(),
                decision: Decision::Complete(RunSummary {
                    run_id: ended.run_id.to_string(),
                    parent_run_id: ended.parent_run_id.map(|p| p.to_string()),
                    steps_executed: ended.total_steps,
                    receipt_chain_hash: hex::encode(ended.prev_receipt_hash),
                    outcome: Some(RunOutcome::Succeeded),
                    reason_code: None,
                    document: None,
                    assumed: None,
                    next_workflow_id: None,
                    stage_id: None,
                    next_flow: None,
                    fix: None,
                    regression_test: None,
                    coding: None,
                    assumptions: None,
                }),
                run_context: None,
                accepted_open_findings: None,
            };
            (
                proof,
                Arc::from(
                    serde_json::to_vec(&resp)
                        .expect("serialize")
                        .into_boxed_slice(),
                ),
            )
        };

    // Case 1: one child, still in `children`, has a stored terminal record ->
    // `children` becomes empty, response is valid, and fan-in completes with the proof.
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let c =
        t.h.client_on("tenant-pr1", "seat-pr1", CellPool::Desktop)
            .await;
    let (parent, child_id, child) = child_one_step_on(&t, &c).await;
    let tokens = t.h.state.engine.tokens();
    let parent_id = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("claims")
        .run_id
        .to_string();
    let child_uuid = child_id
        .as_str()
        .expect("id")
        .parse::<uuid::Uuid>()
        .expect("uuid");
    let (proof, record) = terminal_record(tokens, &child.run_token);
    *store.terminal_as.lock().expect("lock") = Some((*child_uuid.as_bytes(), record));

    let raw = go_on(&c, &parent_id).await;
    assert_eq!(raw.status, StatusCode::OK, "{}", raw.body);
    let decoded: ContinueRunResponse =
        serde_json::from_value(raw.body.clone()).unwrap_or_else(|e| {
            panic!(
                "continue response with empty children must decode: {e}: {}",
                raw.body
            )
        });
    assert!(decoded.next.is_some());
    let next = &raw.body["next"];
    let body = &next["decision"]["body"];
    assert_eq!(
        body["children"],
        json!([]),
        "ended child must be removed from children: {next}"
    );
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": child_id, "state": "ended", "outcome": "completed",
                "completion_proof": proof}])
    );

    let again = Cursor {
        run_token: next["run_token"].clone(),
        step_seq: body["step_seq"].as_u64().expect("seq"),
        stage: body["stage_id"].as_str().expect("stage").into(),
    };
    let joined = fan_in(&c, &again, &child_id, &json!(proof)).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(joined.body["decision"]["kind"], "complete");

    // Case 2: two children in `children`, only the first has a stored terminal record ->
    // first is only in `child_states` as ended with its proof; second is unchanged in both.
    let store2 = ScriptedStore::new();
    let t2 = scripted_topology(&store2, None).await;
    let c2 =
        t2.h.client_on("tenant-pr2", "seat-pr2", CellPool::Desktop)
            .await;
    let start2 = c2.start_v2("each-parallel").await;
    assert_eq!(start2.status, StatusCode::OK, "{}", start2.body);
    let parent2 = Cursor::from_start(&start2);
    let mut plan = receipt(&["plan"]);
    plan["targets"] = json!(2);
    let spawn2 = c2
        .next(&parent2.run_token, parent2.step_seq, &parent2.stage, plan)
        .await;
    assert_eq!(spawn2.status, StatusCode::OK, "{}", spawn2.body);
    let spawned = spawn2.body["decision"]["body"]["children"]
        .as_array()
        .expect("children");
    assert_eq!(spawned.len(), 2, "{}", spawn2.body);
    let c0_id = spawned[0]["child_run_id"].as_str().expect("c0").to_string();
    let c1_id = spawned[1]["child_run_id"].as_str().expect("c1").to_string();
    let tokens2 = t2.h.state.engine.tokens();
    let (proof0, record0) = terminal_record(tokens2, &spawned[0]["child_run_token"]);
    let c0_uuid = c0_id.parse::<uuid::Uuid>().expect("uuid");
    *store2.terminal_as.lock().expect("lock") = Some((*c0_uuid.as_bytes(), record0));

    let (_, next2) = goes_on(&c2, &run_id(&start2)).await;
    let body2 = &next2["decision"]["body"];
    let remaining = body2["children"].as_array().expect("children");
    assert_eq!(remaining.len(), 1, "{next2}");
    assert_eq!(remaining[0]["child_run_id"], c1_id);
    assert_eq!(remaining[0]["target"], "target-1");
    assert_eq!(
        body2["child_states"],
        json!([
            {"child_run_id": c0_id, "state": "ended", "outcome": "completed",
             "target": "target-0", "completion_proof": proof0},
            {"child_run_id": c1_id, "state": "running", "target": "target-1"},
        ]),
        "{next2}"
    );
}

/// The cell took a receipt and the gateway stopped before it kept the answer:
/// the run goes on where the cell is.
#[tokio::test]
async fn a_step_the_gateway_never_recorded_is_not_done_twice() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let c =
        t.h.client_on("tenant-cu", "seat-cu", CellPool::Desktop)
            .await;
    let start = c.start_v2("single-issue-cycle").await;
    let first = Cursor::from_start(&start);
    store
        .fail_writes
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let r = c
        .next(
            &first.run_token,
            first.step_seq,
            &first.stage,
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    store
        .fail_writes
        .store(false, std::sync::atomic::Ordering::Relaxed);

    let (mut cur, _) = goes_on(&c, &run_id(&start)).await;
    assert_ne!(cur.stage, first.stage);
    assert!(cur.step_seq > first.step_seq);
    // And again from there: nothing more is claimed.
    let (same, _) = goes_on(&c, &run_id(&start)).await;
    assert_eq!((same.step_seq, &same.stage), (cur.step_seq, &cur.stage));
    cur = same;
    assert_ne!(cur.step(&c, receipt(&["test_report"])).await.0, "halt");
}

/// The cell has the first computer's answer, and its reply is on the way,
/// when another computer goes on with the run: the run is where that answer
/// took it, and only the other computer has it.
#[tokio::test]
async fn a_call_that_was_on_its_way_does_not_keep_the_run() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-cw", "seat-cw").await;
    let (id, asked, wait) = at_question(&c).await;
    let laptop = second_device(&c, "dev-laptop").await;
    let gate = t.desktop[0].hold_next_answer_reply();
    let (late, mut cur) = tokio::join!(
        answer_wait(&c, &asked, &wait, "answer", None, "req-1"),
        async {
            gate.held().await;
            let (cur, _) = goes_on(&laptop, &id).await;
            gate.open();
            cur
        }
    );
    replaced(&late);
    assert!(cur.step_seq > asked.step_seq);
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(contract_fixture()["steps"][1].clone()).expect("step"),
    ));
    let (kind, r) = cur.step(&laptop, receipt(&["plan"])).await;
    assert_eq!(r.status, StatusCode::OK, "{kind}: {}", r.body);
}

/// The same for a part whose last step was never recorded. The parent goes on
/// without a token for it, and the part's older token stops all the same: the
/// part goes on by its own id.
#[tokio::test]
async fn a_part_without_a_token_in_the_answer_goes_on_by_its_own_id() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let c =
        t.h.client_on("tenant-cv", "seat-cv", CellPool::Desktop)
            .await;
    let (parent, child_id, held) = child_one_step_on(&t, &c).await;
    let child_id = child_id.as_str().expect("id").to_string();
    let mut third = contract_fixture()["steps"][1].clone();
    third["stage_id"] = json!("green");
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(third.clone()).expect("step"),
    ));
    let send = |cur: &Cursor| {
        let (token, seq, stage) = (cur.run_token.clone(), cur.step_seq, cur.stage.clone());
        let c = &c;
        async move { c.next(&token, seq, &stage, receipt(&["test_report"])).await }
    };
    let unrecorded = &store.fail_writes;
    unrecorded.store(true, std::sync::atomic::Ordering::Relaxed);
    let r = send(&held).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    unrecorded.store(false, std::sync::atomic::Ordering::Relaxed);

    let tokens = t.h.state.engine.tokens();
    let run = tokens.open_unchecked_expiry(parent.run_token.as_str().expect("token"));
    let (_, next) = goes_on(&c, &run.expect("claims").run_id.to_string()).await;
    let body = &next["decision"]["body"];
    assert_eq!(body["children"], json!([]), "{body}");
    let states = &body["child_states"];
    assert_eq!(states[0]["child_run_id"], child_id.as_str(), "{body}");
    assert_eq!(states[0]["state"], "running", "{body}");
    replaced(&send(&held).await);

    let (own, _) = goes_on(&c, &child_id).await;
    assert_eq!(own.stage, "green");
    assert!(own.step_seq > held.step_seq);
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(third).expect("step"),
    ));
    let r = send(&own).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// A gateway whose clock was ahead when the run went on, and is set back
/// since: the newest token is still the one that counts.
#[tokio::test]
async fn a_clock_that_is_set_back_changes_nothing() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-cb", "seat-cb").await;
    let start = c.start_v2("single-issue-cycle").await;
    let (id, first) = (run_id(&start), Cursor::from_start(&start));
    let (mut ahead, _) = goes_on(&c, &id).await;

    t.h.set_back(24 * 3_600_000);
    let resume = |cur: &Cursor| json!({"run_token": cur.run_token, "resume_state": "suspended"});
    let r = c.respond(resume(&ahead)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    ahead.apply(&r);
    replaced(&c.respond(resume(&first)).await);

    let (mut last, _) = goes_on(&c, &id).await;
    replaced(&c.respond(resume(&ahead)).await);
    let (kind, _) = last.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
}

/// A cell from before the call: try again later, and nothing is replaced.
#[tokio::test]
async fn an_older_cell_leaves_the_token_as_it_is() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-co", "seat-co").await;
    let start = c.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with(404);
    let r = go_on(&c, &run_id(&start)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(cur.step(&c, receipt(&["plan"])).await.0, "execute");
}

#[tokio::test]
async fn it_can_be_asked_twenty_times_at_once() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-cl", "seat-cl").await;
    let id = run_id(&c.start_v2("single-issue-cycle").await);
    for _ in 0..20 {
        goes_on(&c, &id).await;
    }
    let r = go_on(&c, &id).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    t.h.advance(10_000);
    goes_on(&c, &id).await;
}
