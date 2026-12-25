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
