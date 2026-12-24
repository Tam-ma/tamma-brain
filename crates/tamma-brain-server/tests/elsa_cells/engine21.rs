//! Tamma engine 21 (#871, #872, #874, #876), on the stand-in cell:
//! `git_action` with `params` and the call type `forge_action`, each held
//! back from a client without its capability; `ended_by_cell` on a cell's
//! ending, which the gateway records once and never overwrites; a resume
//! of a finished run, also with a wait's token, and a late answer after a
//! cancel; `subflow_unavailable` read as `flow_unavailable`, its reason told
//! to the client; and `red_tests_edited`, a start capability the gateway
//! forwards as sent, on a wait where it takes only the person's answer.
//! Made-up runs only.

use super::*;
use tamma_brain_protocol::{internal::InternalAwaitHuman, EscalationDirective};

/// The capability header of a client that declares `extra` as well.
fn header(extra: &str) -> String {
    format!("optional_max_turns, {extra}")
}

/// A made-up step with `call` as its one exact call (the shape of the
/// contract's `local_flow.run` step).
fn step_with(f: &Value, call: &Value) -> Value {
    let mut step = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][0]["action"] == "local_flow.run")
        .expect("a step with one call")
        .clone();
    step["exact_calls"] = json!([call]);
    step
}

/// The engine 21 calls of the contract, each with the capability it needs.
fn engine_21_calls(f: &Value) -> Vec<(Value, &'static str)> {
    let calls = f["exact_calls"].as_array().expect("calls");
    let find = |ty: &str, key: &str, value: &str| {
        calls
            .iter()
            .find(|c| c["type"] == ty && c[key] == value)
            .unwrap_or_else(|| panic!("a {ty} {value}"))
            .clone()
    };
    vec![
        (
            find("git_action", "action_key", "git.branch.delete.local"),
            "git_branch_delete_local",
        ),
        (
            find("forge_action", "action", "forge.pr.comment"),
            "forge_pr_comment",
        ),
        (
            find("forge_action", "action", "forge.pr.review.comment"),
            "forge_pr_review_comment",
        ),
    ]
}

/// The cell answers the next next-step with `step`; the request, as a
/// client with `caps` sends it, and its answer.
async fn next_with_step(
    t: &Topology,
    owner: &Client<'_>,
    step: &Value,
    caps: &str,
) -> (Resp, Value) {
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    let req = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                     "stage_id": cur.stage, "receipt": receipt(&["plan"])});
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&start.body, json!({"kind": "execute", "body": step})),
    );
    let r = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            req.clone(),
            &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, caps)],
        )
        .await;
    (r, req)
}

/// Each engine 21 call reaches a client that declares its capability
/// exactly as the cell sent it, `params` included, and is held back with
/// `422` from one that does not; the same request with it then gets the
/// step. A client with the other two is held back all the same.
#[tokio::test]
async fn an_engine_21_call_needs_its_own_capability() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e21", "seat-e21", CellPool::Desktop)
            .await;
    let calls = engine_21_calls(&f);
    for (call, cap) in &calls {
        let others: Vec<&str> = calls.iter().map(|(_, c)| *c).filter(|c| c != cap).collect();
        let step = step_with(&f, call);
        let (held, req) = next_with_step(&t, &owner, &step, &header(&others.join(", "))).await;
        assert_eq!(
            held.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{cap}: {}",
            held.body
        );
        assert_step_held(&held.body, Some(cap));
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                req,
                &[(
                    tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                    &header(cap),
                )],
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{cap}: {}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["exact_calls"],
            json!([call]),
            "{cap}"
        );
    }
}

/// The same keys as a `tracker_action` (a flow from before engine 21) need
/// none of the engine 21 capabilities. A `forge_action` with an action the
/// gateway does not know is held back from every client.
#[tokio::test]
async fn old_forms_pass_and_an_unknown_forge_action_is_held_back() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e21o", "seat-e21o", CellPool::Desktop)
            .await;
    for (call, _) in engine_21_calls(&f) {
        let key = call
            .get("action_key")
            .or_else(|| call.get("action"))
            .cloned()
            .expect("key");
        let old = json!({"type": "tracker_action", "action": key, "params": call["params"]});
        let (r, _) = next_with_step(&t, &owner, &step_with(&f, &old), "optional_max_turns").await;
        assert_eq!(r.status, StatusCode::OK, "{key}: {}", r.body);
        assert_eq!(r.body["decision"]["body"]["exact_calls"], json!([old]));
    }
    let every = header(
        "git_branch_delete_local, forge_pr_comment, forge_pr_review_comment, red_tests_edited",
    );
    let later = json!({"type": "forge_action", "action": "forge.sample.later",
                       "params": {"items": {"from": "sample.items"}}});
    let (r, _) = next_with_step(&t, &owner, &step_with(&f, &later), &every).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_step_held(&r.body, None);
}

/// A `git_action`'s or `forge_action`'s `params` out of the gateway's
/// bounds, or a `git_action` param named as one of its own fields, is the
/// cell's fault: `502`, never passed on.
#[tokio::test]
async fn engine_21_params_out_of_bounds_are_refused() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e21b", "seat-e21b", CellPool::Desktop)
            .await;
    let every = header("git_branch_delete_local, forge_pr_comment, forge_pr_review_comment");
    let bad = [
        json!({"type": "git_action", "action_key": "git.branch.delete.local",
               "params": {"items": {"from": "no-dot"}}}),
        json!({"type": "git_action", "action_key": "git.branch.delete.local",
               "params": {"base_ref": "main"}}),
        json!({"type": "git_action", "action_key": "git.branch.delete.local",
               "params": {"allow_detached": true}}),
        json!({"type": "forge_action", "action": "forge.pr.comment",
               "params": {"items": [{"from": "sample.items"}]}}),
        json!({"type": "forge_action", "action": "forge.pr.comment",
               "params": {"items": {"from": "sample.items", "extra": 1}}}),
        json!({"type": "forge_action", "action": "forge.pr.comment",
               "params": {"Bad Name": "x"}}),
        json!({"type": "forge_action", "action": "forge.pr.comment", "extra": 1}),
    ];
    for call in bad {
        let (r, _) = next_with_step(&t, &owner, &step_with(&f, &call), &every).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{call}: {}", r.body);
        assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR", "{call}: {}", r.body);
    }
}

/// The contract's `red_change_repeat` receipt reaches the cell as sent.
#[tokio::test]
async fn a_red_change_repeat_receipt_reaches_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e21r", "seat-e21r", CellPool::Desktop)
            .await;
    let rc = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .find(|r| r["coding"]["red_change_repeat"].is_string())
        .expect("a red_change_repeat receipt")
        .clone();
    let ctx = json!({"device_id": "dev-1", "thread_id": "thread-1", "origin": "chat"});
    let start = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-coding", "issue": issue(),
                   "protocol_version": "v2", "run_context": ctx}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, rc.clone())
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fwd = t.desktop[0]
        .hits_on(PATH_NEXT_STEP)
        .pop()
        .expect("forwarded");
    assert_eq!(fwd.body["receipt"]["coding"], rc["coding"]);
    assert_eq!(fwd.body["receipt"]["review_approved"], false);
}

// ── ended_by_cell ───────────────────────────────────────────────────────

/// A stand-in cell that answers as an engine 21 bridge.
async fn engine_21_topology(store: &Arc<ScriptedStore>) -> Topology {
    let t = scripted_topology(store, None).await;
    t.desktop[0].bridge_conflicts(true);
    t.desktop[0].engine_21_endings(true);
    t
}

/// A routed flow's ending that the cell made itself (`not_delivered` from
/// the sweep) and says so: before engine 21 it stayed `409
/// instance_finished`; now the first request to see it records it, and
/// every later resume and receipt gets the same bytes.
#[tokio::test]
async fn an_ending_the_cell_says_it_made_is_recorded_once() {
    let store = ScriptedStore::new();
    let t = engine_21_topology(&store).await;
    let owner =
        t.h.client_on("tenant-eb", "seat-eb", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].end_roots_with(InternalCellDecision::NotDelivered(None));

    let ended = owner.respond(resume_of(&cur)).await;
    is_ending(&ended, "complete");
    assert_eq!(ended.body["decision"]["body"]["outcome"], "not_delivered");
    shows_no_internals(&t, &ended.raw);
    assert!(
        !String::from_utf8_lossy(&ended.raw).contains("ended_by_cell"),
        "the flag stays between the cell and the gateway: {}",
        shown(&ended.body)
    );
    let again = owner.respond(resume_of(&cur)).await;
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    let step = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert!(step.raw == ended.raw, "{}", shown(&step.body));
}

/// The first recorded ending stands: a later cell answer with another
/// ending, also `ended_by_cell`, changes nothing.
#[tokio::test]
async fn a_recorded_ending_is_never_overwritten() {
    let store = ScriptedStore::new();
    let t = engine_21_topology(&store).await;
    let owner =
        t.h.client_on("tenant-ew", "seat-ew", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].end_roots_with(halt(HaltCode::RunExpired));
    let first = owner.respond(resume_of(&cur)).await;
    is_ending(&first, "halt");
    assert_eq!(first.body["decision"]["body"]["code"], "run_expired");

    let mut other = cell_answer(
        &start.body,
        json!({"kind": "halt", "body": {"code": "cancelled", "message": "cancelled"}}),
    );
    other["ended_by_cell"] = json!(true);
    t.desktop[0].fail_next_with_body(200, other);
    let later = owner.respond(resume_of(&cur)).await;
    assert!(later.raw == first.raw, "{}", shown(&later.body));
    let cancelled = cancel(&owner, &cur.run_token).await;
    assert!(cancelled.raw == first.raw, "{}", shown(&cancelled.body));
}

/// A late answer to a wait of a run that was cancelled: the cell answers
/// with the cancel (`ended_by_cell`), so the client gets `200` and the
/// cancel's record, the same bytes, with nothing recorded twice.
#[tokio::test]
async fn a_late_answer_after_a_cancel_gets_the_cancel() {
    let store = ScriptedStore::new();
    let t = engine_21_topology(&store).await;
    let owner =
        t.h.client_on("tenant-ec", "seat-ec", CellPool::Desktop)
            .await;
    let wait = at_a_wait(&t, &owner).await;
    let cancelled = cancel(&owner, &wait.run_token).await;
    is_ending(&cancelled, "halt");
    assert_eq!(cancelled.body["decision"]["body"]["code"], "cancelled");

    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let late = owner
        .respond(json!({"run_token": wait.run_token, "wait_id": "wait-1",
                        "choice": "go", "answered_by": "user"}))
        .await;
    is_ending(&late, "halt");
    assert!(late.raw == cancelled.raw, "{}", shown(&late.body));
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked + 1);
    shows_no_internals(&t, &late.raw);
    // Again, and a resume: still the one record.
    let again = owner
        .respond(json!({"run_token": wait.run_token, "wait_id": "wait-1",
                        "choice": "go", "answered_by": "user"}))
        .await;
    assert!(again.raw == cancelled.raw, "{}", shown(&again.body));
    let resumed = owner.respond(resume_of(&wait)).await;
    assert!(resumed.raw == cancelled.raw, "{}", shown(&resumed.body));
}

/// A resume of a run a receipt completed gets the run's record, the same
/// bytes, from the gateway's own record: the cell is not asked. (A cell
/// ending the gateway has no record of and that the cell does not say it
/// made stays `409 instance_finished`: nothing here can prove it.)
#[tokio::test]
async fn a_resume_of_a_finished_run_gets_its_ending() {
    let store = ScriptedStore::new();
    let t = engine_21_topology(&store).await;
    let owner =
        t.h.client_on("tenant-ef", "seat-ef", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    let last = cur.clone();
    let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", shown(&done.body));
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let resumed = owner.respond(resume_of(&last)).await;
    is_ending(&resumed, "complete");
    assert!(resumed.raw == done.raw, "{}", shown(&resumed.body));
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked);
}

// ── A resume with a wait's token ────────────────────────────────────────

/// A person's (or `by`'s) answer to the wait `wait-1` of [`at_a_wait`].
fn answer_go(wait: &Cursor, by: &str) -> Value {
    json!({"run_token": wait.run_token, "wait_id": "wait-1",
           "choice": "go", "answered_by": by})
}

/// `r` is the refusal a resume with an open wait's token has always got.
fn is_the_wait_refusal(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{what}: {}", shown(&r.body));
    assert_eq!(
        r.body,
        json!({"code": "conflict",
               "message": "conflict: run is awaiting human response; supply wait_id and choice"}),
        "{what}"
    );
}

/// The cell's timer ended the wait, and the run with it, in an ending only
/// the cell's flag tells from an answer's (`unanswered`, an outcome of the
/// flow), or the run was cancelled and the reply never got here. A resume
/// with the wait's token asks the cell, and the ending it says it made is
/// recorded once: later resumes (the cell is not asked again), a late
/// answer and a cancel get the same bytes.
#[tokio::test]
async fn a_resume_at_a_wait_the_cell_ended_gets_the_ending() {
    let endings = [
        (
            InternalCellDecision::Escalate(EscalationDirective {
                stage_id: "plan".into(),
                reason_code: "unanswered".into(),
                message: "The run ended as 'unanswered'.".into(),
            }),
            "escalate",
        ),
        (halt(HaltCode::WaitExpired), "halt"),
        (halt(HaltCode::Cancelled), "halt"),
    ];
    for (i, (ending, kind)) in endings.into_iter().enumerate() {
        let store = ScriptedStore::new();
        let t = engine_21_topology(&store).await;
        let owner =
            t.h.client_on("tenant-ez", &format!("seat-ez{i}"), CellPool::Desktop)
                .await;
        let wait = at_a_wait(&t, &owner).await;
        t.desktop[0].end_roots_with(ending);

        let asked = || t.desktop[0].hits_on(PATH_RESPOND).len();
        let before = asked();
        let ended = owner.respond(resume_of(&wait)).await;
        is_ending(&ended, kind);
        assert_eq!(asked(), before + 1);
        shows_no_internals(&t, &ended.raw);
        assert!(!String::from_utf8_lossy(&ended.raw).contains("ended_by_cell"));
        let again = owner.respond(resume_of(&wait)).await;
        assert!(again.raw == ended.raw, "{}", shown(&again.body));
        assert_eq!(asked(), before + 1, "the record answers");
        let late = owner.respond(answer_go(&wait, "user")).await;
        assert!(late.raw == ended.raw, "{}", shown(&late.body));
        let cancelled = cancel(&owner, &wait.run_token).await;
        assert!(cancelled.raw == ended.raw, "{}", shown(&cancelled.body));
    }
}

/// A wait that is still open: the cell answers `409 not_resumable`, the
/// client gets the refusal it has always got, and the wait takes the
/// person's answer. A cell that cannot be asked is a retryable `503`.
#[tokio::test]
async fn a_resume_at_an_open_wait_is_refused_and_changes_nothing() {
    let store = ScriptedStore::new();
    let t = engine_21_topology(&store).await;
    let owner =
        t.h.client_on("tenant-eq", "seat-eq", CellPool::Desktop)
            .await;
    let mut wait = at_a_wait(&t, &owner).await;
    is_the_wait_refusal(&owner.respond(resume_of(&wait)).await, "open");
    let asked = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("asked");
    assert_eq!(asked.body["resume_state"], "suspended");
    assert_ne!(asked.body["expired"], true, "a resume never expires a wait");

    t.desktop[0].fail_next_with(503);
    let down = owner.respond(resume_of(&wait)).await;
    assert_eq!(down.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(down.body["code"], "CELL.UNAVAILABLE", "{}", down.body);

    let answered = owner.respond(answer_go(&wait, "user")).await;
    assert_eq!(wait.apply(&answered), "execute", "{}", answered.body);
}

/// A cell from before engine 21 (bb8d481) never says `ended_by_cell`:
/// whatever it answers a resume with a wait's token, the client gets
/// exactly the refusal it got before, and nothing is recorded. A late
/// answer then gets what it got before too.
#[tokio::test]
async fn an_older_cell_keeps_the_old_refusal_of_a_resume_at_a_wait() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-eold", "seat-eold", CellPool::Desktop)
            .await;
    // Each answer bb8d481 can give: its own codes, a run it says it does
    // not know (also when it could not load it), and a replayed ending.
    let wait = at_a_wait(&t, &owner).await;
    is_the_wait_refusal(&owner.respond(resume_of(&wait)).await, "open");
    for (status, error) in [
        (409, "not_resumable"),
        (409, "instance_finished"),
        (409, "needs_newer_cell"),
        (404, "unknown_instance"),
    ] {
        t.desktop[0].fail_next_with_error(status, error);
        is_the_wait_refusal(&owner.respond(resume_of(&wait)).await, error);
    }
    t.desktop[0].end_roots_with(halt(HaltCode::WaitExpired));
    for what in ["timer", "timer, again"] {
        is_the_wait_refusal(&owner.respond(resume_of(&wait)).await, what);
    }
    let late = owner.respond(answer_go(&wait, "user")).await;
    is_ending(&late, "halt");
    assert_eq!(late.body["decision"]["body"]["code"], "wait_expired");
    let resumed = owner.respond(resume_of(&wait)).await;
    assert!(resumed.raw == late.raw, "{}", shown(&resumed.body));

    // A routed flow's own ending, which the bridge replays unflagged.
    t.desktop[0].replay_endings(true);
    let wait = at_a_wait(&t, &owner).await;
    t.desktop[0].end_roots_with(InternalCellDecision::NotDelivered(None));
    is_the_wait_refusal(&owner.respond(resume_of(&wait)).await, "routed");
}

/// After a rollback: the run ended on engine 21 cells and the gateway has
/// its record. An older cell refuses a late answer (`instance_finished`
/// for a cancel, `needs_newer_cell` for a flow it cannot run), and the
/// answer gets the record all the same. Without a record the cell's code
/// reaches the client as before.
#[tokio::test]
async fn a_late_answer_an_older_cell_refuses_gets_the_record() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-erb", "seat-erb", CellPool::Desktop)
            .await;
    let wait = at_a_wait(&t, &owner).await;
    for (error, code) in [
        ("instance_finished", "instance_finished"),
        ("needs_newer_cell", "conflict"),
    ] {
        t.desktop[0].fail_next_with_error(409, error);
        let refused = owner.respond(answer_go(&wait, "user")).await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
        assert_eq!(refused.body["code"], code, "{}", refused.body);
    }
    let cancelled = cancel(&owner, &wait.run_token).await;
    is_ending(&cancelled, "halt");
    let late = owner.respond(answer_go(&wait, "user")).await;
    assert!(late.raw == cancelled.raw, "{}", shown(&late.body));
    t.desktop[0].fail_next_with_error(409, "needs_newer_cell");
    let late = owner.respond(answer_go(&wait, "user")).await;
    assert!(late.raw == cancelled.raw, "{}", shown(&late.body));
}

/// `ended_by_cell` is only ever `true`, and only with an ending: `false`,
/// a value that is no boolean, or `true` beside a step is the cell's
/// fault (`502`), on next-step and on a resume.
#[tokio::test]
async fn ended_by_cell_out_of_bounds_is_refused() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-eo", "seat-eo", CellPool::Desktop)
            .await;
    let f = contract_fixture();
    let step = step_with(&f, &json!({"type": "git_action", "action_key": "commit"}));
    let cases = [
        (json!({"kind": "execute", "body": step}), json!(true)),
        (json!({"kind": "not_delivered"}), json!(false)),
        (json!({"kind": "not_delivered"}), json!("true")),
    ];
    for (decision, flag) in cases {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut answer = cell_answer(&start.body, decision.clone());
        answer["ended_by_cell"] = flag.clone();
        t.desktop[0].fail_next_with_body(200, answer.clone());
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            r.status,
            StatusCode::BAD_GATEWAY,
            "{flag} {decision}: {}",
            r.body
        );
        assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR", "{}", r.body);
        t.desktop[0].fail_next_with_body(200, answer);
        let r = owner.respond(resume_of(&cur)).await;
        assert_eq!(
            r.status,
            StatusCode::BAD_GATEWAY,
            "{flag} {decision}: {}",
            r.body
        );
    }
}

// ── subflow_unavailable ────────────────────────────────────────────────

/// Engine 21: `503 subflow_unavailable` carries the reason
/// `flow_unavailable` carries. On a start, a flow the flow runs that the
/// cell has no valid version of is `409 WORKFLOW.NOT_AVAILABLE`, as for the
/// flow itself, and names no reason.
#[tokio::test]
async fn a_start_whose_subflow_has_no_version_is_not_available() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c =
        t.h.client_on("tenant-su", "seat-1", CellPool::Desktop)
            .await;
    for reason in ["not_in_store", "no_valid_version"] {
        t.desktop[0].fail_next_with_body(
            503,
            json!({"error": "subflow_unavailable", "reason": reason}),
        );
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{reason}: {}", r.body);
        assert_eq!(
            r.body,
            json!({"code": "WORKFLOW.NOT_AVAILABLE",
                   "message": "This workflow is not available right now."}),
            "{reason}"
        );
    }
}

/// Any other `503 subflow_unavailable`, on every call, is the retryable
/// `503 CELL.UNAVAILABLE`, and says why in `reason`: only one of the
/// reasons the gateway knows, never the cell's own text. Any other `503`
/// names none.
#[tokio::test]
async fn subflow_unavailable_tells_the_client_its_reason() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let c =
        t.h.client_on("tenant-sr", "seat-1", CellPool::Desktop)
            .await;
    let says = |r: &Resp, reason: Option<&str>, what: &str| {
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{what}");
        assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{what}: {}", r.body);
        assert!(r.body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0));
        assert!(r.headers.get("retry-after").is_some(), "{what}");
        assert_eq!(
            r.body.get("reason").and_then(Value::as_str),
            reason,
            "{what}: {}",
            r.body
        );
        assert!(!String::from_utf8_lossy(&r.raw).contains("made up"));
    };
    let subflow = |reason: Value| json!({"error": "subflow_unavailable", "reason": reason});
    for (body, reason) in [
        (
            subflow(json!("store_unreachable")),
            Some("store_unreachable"),
        ),
        (subflow(json!("cell_error")), Some("cell_error")),
        (subflow(json!("a made up reason")), None),
        (subflow(json!(7)), None),
        (json!({"error": "subflow_unavailable"}), None),
        (
            json!({"error": "flow_unavailable", "reason": "cell_error"}),
            None,
        ),
        (json!({"error": "overloaded", "reason": "cell_error"}), None),
    ] {
        t.desktop[0].fail_next_with_body(503, body.clone());
        let r = c.start("single-issue-cycle").await;
        says(&r, reason, &body.to_string());
    }

    // A run that exists: on every call the reason is told, never mapped.
    let missing = || subflow(json!("not_in_store"));
    let start = c.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(503, missing());
    let r = c
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    says(&r, Some("not_in_store"), "next-step");
    t.desktop[0].fail_next_with_body(503, missing());
    says(
        &c.respond(resume_of(&cur)).await,
        Some("not_in_store"),
        "resume",
    );
    t.desktop[0].fail_next_with_body(503, missing());
    says(
        &cancel(&c, &cur.run_token).await,
        Some("not_in_store"),
        "cancel",
    );
}

// ── red_tests_edited ───────────────────────────────────────────────────

/// `red_tests_edited` reaches the cell on a start and on the catalog only
/// when the client declares it, in the header or the body. The gateway
/// never adds it.
#[tokio::test]
async fn red_tests_edited_is_forwarded_only_as_declared() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rt", "seat-rt", CellPool::Desktop)
            .await;
    let starts = || t.desktop[0].hits_on(PATH_START);
    let caps_of = |h: &Hit| -> Vec<String> {
        h.body["capabilities"]
            .as_array()
            .map(|c| {
                c.iter()
                    .filter_map(|c| c.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let r = start_with(&owner, "single-issue-cycle", &header("red_tests_edited")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(caps_of(&starts().pop().expect("start")).contains(&"red_tests_edited".into()));
    let r = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(),
                   "protocol_version": "v2", "capabilities": ["red_tests_edited"]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(caps_of(&starts().pop().expect("start")).contains(&"red_tests_edited".into()));
    let r = start_with(&owner, "single-issue-cycle", &header("marked_answers")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(!caps_of(&starts().pop().expect("start")).contains(&"red_tests_edited".into()));
}

/// A made-up `desktop-coding` run at the contract's `red_tests_edited`
/// wait: its cursor, and the wait as the contract has it.
async fn at_red_tests_edited(t: &Topology, owner: &Client<'_>) -> (Cursor, Value) {
    let raw = contract_fixture()["waits"]["kinds"]
        .as_array()
        .expect("waits")
        .iter()
        .find(|w| w["reason_code"] == "red_tests_edited")
        .expect("a red_tests_edited wait")
        .clone();
    let wait: InternalAwaitHuman = serde_json::from_value(raw.clone()).expect("wait");
    let ctx = json!({"device_id": "dev-1", "thread_id": "thread-1", "origin": "chat"});
    let start = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-coding", "issue": issue(),
                   "protocol_version": "v2", "run_context": ctx}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                &header("red_tests_edited"),
            )],
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let (kind, at) = cur.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", at.body);
    let body = &at.body["decision"]["body"];
    assert_eq!(body["reason_code"], "red_tests_edited", "{}", at.body);
    assert_eq!(body["options"], raw["options"], "{}", at.body);
    (cur, raw)
}

/// An answer to the wait `wait` by `by`, or by nobody named.
fn red_answer(token: &Value, wait: &Value, choice: &str, by: Option<&str>) -> Value {
    let mut answer = json!({"run_token": token, "wait_id": wait["wait_id"], "choice": choice});
    if let Some(by) = by {
        answer["answered_by"] = json!(by);
    }
    answer
}

/// The contract's `red_tests_edited` wait reaches the client unchanged,
/// with no option for the Orchestrator. Only the person may answer it: the
/// gateway refuses `auto`, or an answer that does not say who answered,
/// with `400 approval_requires_user` and does not ask the cell, since one
/// from before engine 21 (after a rollback) would take it. A resume cannot
/// answer it either (`409`). The person's answer then goes through.
#[tokio::test]
async fn the_red_tests_edited_wait_is_the_persons() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rw", "seat-rw", CellPool::Desktop)
            .await;
    let (cur, wait) = at_red_tests_edited(&t, &owner).await;
    let asked = || t.desktop[0].hits_on(PATH_RESPOND).len();

    let before = asked();
    for option in wait["options"].as_array().expect("options") {
        let choice = option["id"].as_str().expect("id");
        for by in [Some("auto"), None, Some("auto")] {
            let mut answer = red_answer(&cur.run_token, &wait, choice, by);
            answer["client_request_id"] = json!(format!("cid-{choice}-{by:?}"));
            let r = owner.respond(answer).await;
            assert_eq!(
                r.status,
                StatusCode::BAD_REQUEST,
                "{choice} {by:?}: {}",
                r.body
            );
            assert_eq!(
                r.body["message"], "bad request: approval_requires_user",
                "{choice} {by:?}: {}",
                r.body
            );
        }
    }
    assert_eq!(asked(), before, "the cell is not asked");
    let resumed = owner.respond(resume_of(&cur)).await;
    is_the_wait_refusal(&resumed, "a resume");

    let r = owner
        .respond(red_answer(&cur.run_token, &wait, "abort", Some("user")))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fwd = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("forwarded");
    assert_eq!(fwd.body["answered_by"], "user");
    assert_eq!(fwd.body["choice"], "abort");
}

/// The reason goes with its wait: a token sealed without it (by a gateway
/// from before) leaves the refusal to the cell, whose code reaches the
/// client; the run's next step and next wait carry nothing of it; and a
/// token on which an older gateway carried it along to another wait takes
/// an automatic answer to that wait.
#[tokio::test]
async fn the_kept_wait_reason_is_only_its_own_waits() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rk", "seat-rk", CellPool::Desktop)
            .await;
    let tokens = t.h.state.engine.tokens();
    let open = |token: &Value| {
        tokens
            .open_unchecked_expiry(token.as_str().expect("token"))
            .expect("open")
    };
    let (mut cur, wait) = at_red_tests_edited(&t, &owner).await;
    let kept = open(&cur.run_token).pending_wait.expect("kept");
    assert_eq!(kept.reason_code, "red_tests_edited");
    assert_eq!(wait["wait_id"], kept.wait_id.as_str());

    let mut before = open(&cur.run_token);
    before.pending_wait = None;
    let before = json!(tokens.seal(&before).expect("seal"));
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    t.desktop[0].fail_next_with_error(400, "approval_requires_user");
    let r = owner
        .respond(red_answer(&before, &wait, "abort", Some("auto")))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(r.body["message"], "bad request: approval_requires_user");
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked + 1);

    let r = owner
        .respond(red_answer(
            &cur.run_token,
            &wait,
            "restore_red_tests",
            Some("user"),
        ))
        .await;
    assert_eq!(cur.apply(&r), "execute", "{}", r.body);
    assert_eq!(open(&cur.run_token).pending_wait, None);
    wait_next(&t);
    let (kind, r) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", r.body);
    let mut carried = open(&cur.run_token);
    assert_eq!(carried.pending_wait, None, "a wait without a reason");
    carried.pending_wait = Some(kept);
    cur.run_token = json!(tokens.seal(&carried).expect("seal"));
    let r = owner.respond(answer_go(&cur, "auto")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}
