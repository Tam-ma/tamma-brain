//! A seat's open runs, without a run token: `/v1/workflows/open` lists them
//! and `/v1/workflows/open/cancel` ends one. The cells of a pool are on one
//! database, so each of them reports every run.

use tamma_brain_protocol::internal::{InternalOpenRun, PATH_OPEN};

use super::*;

const OPEN: &str = "/v1/workflows/open";
const CANCEL: &str = "/v1/workflows/open/cancel";

/// The two Desktop cells on one database, as in production: the one the
/// seat's runs are on (its first `start` placed it there) and the other.
fn one_database(t: &Topology) -> (&MockCell, &MockCell) {
    let (a, b) = (&t.desktop[0], &t.desktop[1]);
    let (home, other) = if a.hits_on(PATH_START).is_empty() {
        (b, a)
    } else {
        (a, b)
    };
    assert!(other.hits_on(PATH_START).is_empty(), "one seat, one cell");
    other.share_database_of(home);
    (home, other)
}

/// A new run, at its question or (not `ask`) at its step.
async fn run(c: &Client<'_>, ask: bool) -> (String, Cursor) {
    let started = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-requirements", "issue": issue(),
                   "protocol_version": "v2", "run_context":
                   {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}}),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    if ask {
        let mut clarify = receipt(&["plan"]);
        clarify["requirements"] = json!({"verdict": "clarify", "new_questions": true,
            "questions": [{"id": "q1", "text": "Which platforms?", "options": ["macOS"]}]});
        assert_eq!(cur.step(c, clarify).await.0, "await_human");
    }
    let id = started.body["run_id"].as_str().expect("run id").to_string();
    (id, cur)
}

async fn open(c: &Client<'_>) -> Value {
    let r = c.post(OPEN, json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v2");
    let text = String::from_utf8_lossy(&r.raw);
    for private in ["elsa", "bookmark", "token", "Which platforms"] {
        assert!(!text.contains(private), "{private}: {text}");
    }
    r.body
}

fn ids(list: &Value) -> Vec<&str> {
    let runs = list["runs"].as_array().expect("runs");
    runs.iter()
        .map(|r| r["run_id"].as_str().expect("id"))
        .collect()
}

#[tokio::test]
async fn a_run_two_cells_report_is_listed_once_in_both_lists() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-or", "seat-or").await;
    let (asked, _) = run(&c, true).await;
    let (_, other) = one_database(&t);
    let (at_step, _) = run(&c, false).await;

    let list = open(&c).await;
    assert_eq!(list["more"], false);
    let mut both = ids(&list);
    both.sort_unstable();
    let mut want = vec![asked.as_str(), at_step.as_str()];
    want.sort_unstable();
    assert_eq!(both, want, "{list}");
    let entry = list["runs"].as_array().expect("runs").iter();
    let entry = entry
        .clone()
        .find(|r| r["run_id"] == asked.as_str())
        .expect("entry");
    assert_eq!(entry["waiting_for"], "human");
    assert_eq!(entry["waits_for_person"], true);
    assert_eq!(entry["wait_kind"], "question");
    assert_eq!(entry["stage_label"], "Ask questions");
    assert_eq!(entry["run_context"]["device_id"], "dev-1");
    assert_eq!(other.hits_on(PATH_OPEN).len(), 1, "both were asked");

    let active = c.post("/v1/workflows/active", json!({})).await;
    let mut listed = ids(&active.body);
    listed.sort_unstable();
    assert_eq!(listed, want, "{}", active.body);
}

/// Another computer of the seat ends the run, and then the one that has the
/// token hears it, once, with the run's proof.
#[tokio::test]
async fn a_run_is_cancelled_by_its_id_from_another_computer() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let owner = t.h.client("tenant-oc", "seat-oc").await;
    let (id, cur) = run(&owner, true).await;
    one_database(&t);
    let laptop = second_device(&owner, "dev-laptop").await;
    assert_eq!(ids(&open(&laptop).await), [id.as_str()]);

    for _ in 0..2 {
        let r = laptop.post(CANCEL, json!({"run_id": id})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body,
            json!({"protocol_version": "v2", "run_id": id, "outcome": "cancelled"})
        );
    }
    assert!(ids(&open(&laptop).await).is_empty());

    let first = cancel(&owner, &json!(cur.run_token)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["body"]["code"], "cancelled");
    let again = cancel(&owner, &json!(cur.run_token)).await;
    assert!(again.raw == first.raw, "one proof");
}

#[tokio::test]
async fn another_seat_or_tenant_neither_sees_nor_ends_it() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let owner = t.h.client("tenant-oo", "seat-oo").await;
    let (id, _) = run(&owner, true).await;
    one_database(&t);
    for (tenant, seat) in [("tenant-oo", "seat-other"), ("tenant-other", "seat-oo")] {
        let other = t.h.client(tenant, seat).await;
        assert!(ids(&open(&other).await).is_empty());
        let r = other.post(CANCEL, json!({"run_id": id})).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    }
    // The same person's SaaS surface asks its own pool.
    let saas = owner.on_surface(CellPool::Saas);
    assert!(ids(&open(&saas).await).is_empty());
    assert_eq!(ids(&open(&owner).await), [id.as_str()]);

    for body in [
        json!({}),
        json!({"run_id": "not-a-run"}),
        json!({"run_id": id, "run_token": "v1.x"}),
    ] {
        let r = owner.post(CANCEL, body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
    }
    let r = owner.post(OPEN, json!({"seat_id": "x"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let nobody = json!({"run_id": "6f9619ff-8b86-4d01-b42d-00c04fc964ff"});
    let r = owner.post(CANCEL, nobody).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
}

/// The list is all or nothing, and "not found" needs every cell: a run the
/// gateway could not see is never shown as over.
#[tokio::test]
async fn a_cell_that_cannot_answer_never_makes_a_run_look_gone() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-of", "seat-of").await;
    let (id, _) = run(&c, true).await;
    let (home, other) = one_database(&t);
    // A cell from before the route: a bare 404, and 400 to a cancel by id.
    for code in [404, 503] {
        other.fail_next_with(code);
        let r = c.post(OPEN, json!({})).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{code}: {}",
            r.body
        );
        assert!(r.body["retry_after_ms"].is_u64(), "{}", r.body);
    }
    let gone = json!({"run_id": "6f9619ff-8b86-4d01-b42d-00c04fc964ff"});
    for code in [400, 404, 503] {
        home.fail_next_with(code);
        let r = c.post(CANCEL, gone.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{code}: {}",
            r.body
        );
    }
    // The other cell has the run too, so one that cannot answer is no loss.
    home.fail_next_with(503);
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.body["outcome"], "cancelled", "{}", r.body);
}

/// During an upgrade one cell can be too old for a run that the other can end.
#[tokio::test]
async fn a_cell_too_old_for_the_run_leaves_the_cancel_to_the_next_one() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-on", "seat-on").await;
    let (id, _) = run(&c, true).await;
    one_database(&t);
    // `t.desktop[0]` is asked first.
    for cell in &t.desktop {
        cell.fail_next_with_error(409, "needs_newer_cell");
    }
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["message"], "conflict: needs_newer_cell");
    // The first refusal is the one to tell, but not while the other cell is
    // only down: then it is worth another try.
    t.desktop[0].fail_next_with_error(409, "needs_newer_cell");
    t.desktop[1].fail_next_with_error(409, "bookmark_claimed");
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.body["message"], "conflict: needs_newer_cell");
    t.desktop[0].fail_next_with_error(409, "needs_newer_cell");
    t.desktop[1].fail_next_with(503);
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(ids(&open(&c).await), [id.as_str()]);

    t.desktop[0].fail_next_with_error(409, "needs_newer_cell");
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["outcome"], "cancelled");
}

/// The cell answers a cancel of a finished run with how the run ended.
#[tokio::test]
async fn a_run_that_ended_another_way_says_so() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-oe", "seat-oe").await;
    let (id, _) = run(&c, true).await;
    // `home` has the runs, whichever cell is asked first.
    let (home, _) = one_database(&t);
    let first = &t.desktop[0];
    let ended = |code| {
        InternalCellDecision::Halt(HaltReason {
            code,
            message: "over".into(),
            reason_code: None,
            open_actions: Vec::new(),
        })
    };
    home.cancel_next_with(ended(HaltCode::RunExpired));
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["outcome"], "already_ended", "{}", r.body);
    assert_eq!(
        (&r.body["ended"], &r.body["ended_code"]),
        (&json!("halt"), &json!("run_expired"))
    );
    let (id, _) = run(&c, true).await;
    home.cancel_next_with(InternalCellDecision::Complete(None));
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.body["ended"], "complete", "{}", r.body);
    assert_eq!(r.body.get("ended_code"), None);
    assert_eq!(r.body.get("done_actions"), None);
    // What the run had done, however it ended.
    let done = |decision: Value| {
        json!({"elsa_instance_id": "i", "bookmark_token": "done:i", "workflow_version": "1",
               "pack_version": "1", "decision": decision,
               "done_actions": ["push", "merge_pull_request", "not an\nid"]})
    };
    for (decision, outcome, ended, code) in [
        (
            json!({"kind": "complete"}),
            "already_ended",
            json!("complete"),
            Value::Null,
        ),
        (
            json!({"kind": "not_delivered"}),
            "already_ended",
            json!("not_delivered"),
            Value::Null,
        ),
        (
            json!({"kind": "escalate", "body": {"stage_id": "s", "reason_code": "stage_failed", "message": "m"}}),
            "already_ended",
            json!("escalate"),
            json!("stage_failed"),
        ),
        (
            json!({"kind": "halt", "body": {"code": "cancelled", "message": "m"}}),
            "cancelled",
            Value::Null,
            Value::Null,
        ),
    ] {
        let (id, _) = run(&c, true).await;
        first.fail_next_with_body(200, done(decision));
        let r = c.post(CANCEL, json!({"run_id": id})).await;
        assert_eq!(r.body["outcome"], outcome, "{}", r.body);
        assert_eq!(
            (&r.body["ended"], &r.body["ended_code"]),
            (&ended, &code),
            "{}",
            r.body
        );
        assert_eq!(
            r.body["done_actions"],
            json!(["push", "merge_pull_request"])
        );
    }
    let (id, _) = run(&c, true).await;
    first.fail_next_with_error(409, "instance_finished");
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.body["outcome"], "already_ended", "{}", r.body);
    assert_eq!(r.body.get("open_actions"), None);
    // A merge that was on its way may have been done.
    let (id, _) = run(&c, true).await;
    home.cancel_next_with(InternalCellDecision::Halt(HaltReason {
        code: HaltCode::Cancelled,
        message: "over".into(),
        reason_code: None,
        open_actions: vec!["merge_pull_request".into(), "not an\nid".into()],
    }));
    let r = c.post(CANCEL, json!({"run_id": id})).await;
    assert_eq!(r.body["outcome"], "cancelled", "{}", r.body);
    assert_eq!(r.body["open_actions"], json!(["merge_pull_request"]));
    // Never taken for the end of the run.
    let (id, _) = run(&c, true).await;
    home.cancel_next_with(execute("plan"));
    assert_eq!(
        c.post(CANCEL, json!({"run_id": id})).await.status,
        StatusCode::BAD_GATEWAY
    );
}

fn waiting(n: u64, run_id: &str) -> InternalOpenRun {
    InternalOpenRun {
        run_id: run_id.into(),
        workflow_id: "desktop-issue-cycle".into(),
        workflow_version: "1.0.0".into(),
        flow_id: None,
        stage_id: "push".into(),
        stage_label: "Pushing".into(),
        waiting_for: "human".into(),
        waits_for_person: true,
        wait_kind: Some("action_approval".into()),
        reason_code: Some("action_approval_required".into()),
        action_key: Some("git.push".into()),
        wait_id: Some("wait-ok-1".into()),
        waiting_since_ms: 1_000 + n,
        started_at_ms: 1_000,
        run_context: None,
    }
}

#[tokio::test]
async fn every_run_is_on_one_page_the_longest_waiting_first() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-op", "seat-op").await;
    run(&c, true).await;
    let (home, _) = one_database(&t);
    // Two runs at each moment, so a page can end between them.
    let all: Vec<_> = (0..204u64)
        .map(|n| waiting(n / 2, &uuid::Uuid::from_u128(u128::from(n)).to_string()))
        .collect();
    home.also_open(all.iter().rev().cloned().collect());

    let (mut seen, mut pages, mut after) = (Vec::new(), Vec::new(), json!({}));
    loop {
        let r = c.post(OPEN, after).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body.get("incomplete"), None);
        let page: Vec<String> = ids(&r.body).into_iter().map(Into::into).collect();
        pages.push(page.len());
        seen.extend(page);
        if r.body["more"] == false {
            break;
        }
        let last = r.body["runs"]
            .as_array()
            .and_then(|l| l.last())
            .expect("last");
        after = json!({"after": {"waiting_since_ms": last["waiting_since_ms"], "run_id": last["run_id"]}});
    }
    assert_eq!(pages, [100, 100, 5]);
    let want: Vec<_> = all.iter().map(|r| r.run_id.clone()).collect();
    assert_eq!(seen[..204], want[..]);

    let first = &c.post(OPEN, json!({})).await.body["runs"][0];
    assert_eq!(first["wait_kind"], "action_approval");
    assert_eq!(first["reason_code"], "action_approval_required");
    assert_eq!(first["action_key"], "git.push");
    assert_eq!(first["wait_id"], "wait-ok-1");
    for bad in [
        json!({"after": {"waiting_since_ms": 1, "run_id": "x"}}),
        json!({"after": {"waiting_since_ms": 1}}),
        json!({"after": {"waiting_since_ms": u64::MAX, "run_id": all[0].run_id}}),
    ] {
        let r = c.post(OPEN, bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
}

/// A value from a newer cell costs only itself. A run that cannot be shown
/// at all is never left out in silence.
#[tokio::test]
async fn a_run_that_cannot_be_shown_makes_the_list_incomplete() {
    let t = topology(&["d-1", "d-2"], &["s-1"]).await;
    let c = t.h.client("tenant-ob", "seat-ob").await;
    run(&c, true).await;
    let (home, _) = one_database(&t);
    let known = "00000000-0000-4000-8000-000000000001";
    let mut newer = waiting(0, known);
    newer.wait_kind = Some("riddle".into());
    newer.action_key = Some("not an\nid".into());
    home.also_open(vec![newer.clone()]);
    let list = open(&c).await;
    assert_eq!(list.get("incomplete"), None);
    assert_eq!(list["runs"][0]["run_id"], known);
    assert_eq!(list["runs"][0].get("wait_kind"), None);
    assert_eq!(list["runs"][0].get("action_key"), None);
    assert_eq!(list["runs"][0]["waits_for_person"], true);

    home.also_open(vec![newer, waiting(1, "not-a-run")]);
    let list = open(&c).await;
    assert_eq!(list["incomplete"], true, "{list}");
    assert_eq!(ids(&list).len(), 2, "{list}");

    // A page of nothing else has no last run to go on from.
    home.also_open(
        (0..101)
            .map(|n| waiting(n, &format!("odd-{n:03}")))
            .collect(),
    );
    let list = open(&c).await;
    assert!(ids(&list).is_empty(), "{list}");
    assert_eq!(list["incomplete"], true, "{list}");
    assert_eq!(list["more"], false, "{list}");
}
