//! `step_waits_for_person` on a resume: the step waits for a person in a card
//! on the computer, so the cell must not close the run for being quiet.

use tamma_brain_protocol::HaltReasonCode;

use super::*;

const RESPOND: &str = "/v1/workflows/respond";
const ACTIVE: &str = "/v1/workflows/active";

fn report(token: &Value, waits: bool) -> Value {
    json!({"run_token": token, "resume_state": "interrupted", "step_waits_for_person": waits})
}

async fn started(c: &Client<'_>) -> Cursor {
    let r = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
                   "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    Cursor::from_start(&r)
}

/// The report changes nothing of the step: either token still answers it, and
/// a report can be sent twice, or after days.
#[tokio::test]
async fn the_step_stays_as_it_is_and_the_list_says_since_when_it_waits() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-sw", "seat-sw").await;
    let mut cur = started(&c).await;
    let kept = json!(cur.run_token);
    let first = c.post(RESPOND, report(&kept, true)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["kind"], "execute");
    let since = c.post(ACTIVE, json!({})).await.body["runs"][0]["step_waits_since_ms"].clone();
    assert!(since.is_u64(), "{since}");

    t.h.advance(100 * 3_600_000);
    let c = c.refreshed();
    let again = c.post(RESPOND, report(&kept, true)).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let list = c.post(ACTIVE, json!({})).await.body;
    assert_eq!(list["runs"][0]["waiting_for"], "step");
    assert_eq!(list["runs"][0]["step_waits_since_ms"], since);

    let over = c
        .post(RESPOND, report(&again.body["run_token"], false))
        .await;
    assert_eq!(over.status, StatusCode::OK, "{}", over.body);
    let list = c.post(ACTIVE, json!({})).await.body;
    assert_eq!(list["runs"][0].get("step_waits_since_ms"), None);

    // The step's receipt goes on from the token of a report.
    cur.run_token = over.body["run_token"].as_str().expect("token").into();
    let mut clarify = receipt(&["plan"]);
    clarify["requirements"] = json!({"verdict": "clarify", "new_questions": true,
        "questions": [{"id": "q1", "text": "Which?", "options": ["macOS"]}]});
    assert_eq!(cur.step(&c, clarify).await.0, "await_human");

    let sent: Vec<_> = t.desktop[0]
        .hits_on(PATH_RESPOND)
        .iter()
        .map(|h| h.body["step_waits_for_person"].clone())
        .collect();
    assert_eq!(sent, [json!(true), json!(true), json!(false)]);

    // At the question it means nothing.
    let r = c.post(RESPOND, report(&json!(cur.run_token), true)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

#[tokio::test]
async fn it_goes_with_a_resume_only_and_an_ordinary_resume_leaves_it_out() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c = t.h.client("tenant-sr", "seat-sr").await;
    let cur = started(&c).await;
    for bad in [
        json!({"run_token": cur.run_token, "step_waits_for_person": true}),
        json!({"run_token": cur.run_token, "resume_state": "interrupted", "step_waits_for_person": "yes"}),
    ] {
        let r = c.post(RESPOND, bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert!(t.desktop[0].hits_on(PATH_RESPOND).is_empty());
    let plain = json!({"run_token": cur.run_token, "resume_state": "suspended"});
    assert_eq!(c.post(RESPOND, plain).await.status, StatusCode::OK);
    let hit = &t.desktop[0].hits_on(PATH_RESPOND)[0].body;
    assert_eq!(hit.get("step_waits_for_person"), None, "{hit}");
}

/// The run was closed because the computer was silent, and Desktop can say so.
#[tokio::test]
async fn a_run_closed_without_news_says_why() {
    let t = topology(&["d-1"], &["s-1"]).await;
    t.desktop[0].bridge_conflicts(true);
    let c = t.h.client("tenant-sn", "seat-sn").await;
    let start = c.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.step(&c, receipt(&["plan"])).await.0, "execute");
    t.desktop[0].end_roots_with(InternalCellDecision::Halt(HaltReason {
        code: HaltCode::RunExpired,
        message: "There was no news".into(),
        reason_code: Some(HaltReasonCode::NoNews),
        open_actions: Vec::new(),
    }));
    let plain = json!({"run_token": cur.run_token, "resume_state": "interrupted"});
    for _ in 0..2 {
        let r = c.post(RESPOND, plain.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["body"]["code"], "run_expired");
        assert_eq!(r.body["decision"]["body"]["reason_code"], "no_news");
    }
}

/// One that this gateway does not know yet costs only itself.
#[test]
fn an_unknown_reason_is_left_out() {
    let r: HaltReason = serde_json::from_value(
        json!({"code": "run_expired", "message": "m", "reason_code": "new_one"}),
    )
    .expect("reads");
    assert_eq!(r.reason_code, None);
    assert_eq!(
        serde_json::to_value(&r).expect("json").get("reason_code"),
        None
    );
}
