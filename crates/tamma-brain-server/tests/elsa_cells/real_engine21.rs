//! Tamma engine 21 (a24fdbf5) on the real cells, for real_cell_contract:
//! the calls that got their own type (#871), each held back from a client
//! without its own capability; the endings the cell says it made itself
//! (#872: `ended_by_cell`), on a cancel and on a wait its timer ends; and the
//! question about a change to the red tests (#874, #876: `red_tests_edited`),
//! the person's alone, for a client that declares it, and the older questions
//! for one that does not. Made-up flows and made-up runs only: the store's
//! `tidy-branches`, `answer-reviews` and `short-hold` (generate.py), and
//! made-up `desktop-coding` runs.

use super::*;
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

/// Tamma engine 21 (#871): the capability of a client that deletes a local
/// branch (`git_action git.branch.delete.local`).
pub(super) const GIT_BRANCH_DELETE_LOCAL: &str = "git_branch_delete_local";
/// Tamma engine 21 (#871): the capability of a client that comments on a
/// pull request (`forge_action forge.pr.comment`).
pub(super) const FORGE_PR_COMMENT: &str = "forge_pr_comment";
/// Tamma engine 21 (#871): the capability of a client that reviews a pull
/// request (`forge_action forge.pr.review.comment`).
pub(super) const FORGE_PR_REVIEW_COMMENT: &str = "forge_pr_review_comment";
/// Tamma engine 21 (#876): the capability of a client that can answer the
/// question about a change to the red tests that came without a reason.
pub(super) const RED_TESTS_EDITED: &str = "red_tests_edited";
/// Each engine 21 call: its type, its key, and the capability it needs. The
/// run token keeps none of them, so a client declares it on each call.
pub(super) const ENGINE_21_CALLS: [(&str, &str, &str); 3] = [
    (
        "git_action",
        "git.branch.delete.local",
        GIT_BRANCH_DELETE_LOCAL,
    ),
    ("forge_action", "forge.pr.comment", FORGE_PR_COMMENT),
    (
        "forge_action",
        "forge.pr.review.comment",
        FORGE_PR_REVIEW_COMMENT,
    ),
];
/// The made-up flows with the engine 21 calls.
const CALL_FLOWS: [&str; 2] = ["tidy-branches", "answer-reviews"];
/// The made-up SaaS flow whose blocked step waits 60 seconds.
const HOLD_FLOW: &str = "short-hold";
const NEXT_STEP: &str = "/v1/workflows/next-step";

/// Cells with the engine 21 calls (Tamma #871): run.sh reads it from their
/// source.
pub(super) fn engine_21_calls_found() -> bool {
    required_or_found("ENGINE_21_CALLS")
}

/// Cells that say when they ended a run themselves (Tamma #872): run.sh
/// reads it from their source.
pub(super) fn ended_by_cell_found() -> bool {
    required_or_found("ENDED_BY_CELL")
}

/// Cells with the `red_tests_edited` question (Tamma #874, #876): run.sh
/// reads it from their source.
pub(super) fn red_tests_edited_found() -> bool {
    required_or_found("RED_TESTS_EDITED")
}

/// CELL_CONTRACT_<feature>=1; a matrix entry that requires it
/// (REQUIRE_<feature>=1) fails here without it (run.sh fails first).
fn required_or_found(feature: &str) -> bool {
    let on = |name: String| std::env::var(name).is_ok_and(|v| v == "1");
    let found = on(format!("CELL_CONTRACT_{feature}"));
    assert!(
        found || !on(format!("REQUIRE_{feature}")),
        "this cell version requires the {feature} cases"
    );
    found
}

/// A next-step of `cur` with `receipt`, declaring `capabilities` in the
/// header on this request.
async fn next_declaring(c: &Client<'_>, cur: &Cursor, receipt: Value, capabilities: &str) -> Resp {
    c.post_with_headers(
        NEXT_STEP,
        json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
               "stage_id": cur.stage, "receipt": receipt}),
        &[(CLIENT_CAPABILITIES_HEADER, capabilities)],
    )
    .await
}

/// The client's receipt of `step`: a call's when the step is one call and
/// no model turn, else a plain one for its role.
fn receipt_for(step: &Value) -> Value {
    let calls = step["exact_calls"].as_array().cloned().unwrap_or_default();
    match calls.as_slice() {
        [call] if call["type"] != "provider_turn" => {
            let key = call["action_key"]
                .as_str()
                .or_else(|| call["action"].as_str())
                .expect("a call's key");
            call_receipt(key, "done")
        }
        _ => as_role(receipt(&[]), step),
    }
}

/// The engine 21 call of `stage` of the store flow `id`, if it has one.
fn engine_21_call_of(stage: &Value) -> Option<(&'static str, &'static str)> {
    ENGINE_21_CALLS
        .iter()
        .find(|(ty, key, _)| stage["call"]["type"] == *ty && stage["call"]["key"] == *key)
        .map(|(_, key, cap)| (*key, *cap))
}

/// Engine 21 (Tamma #871): the made-up `tidy-branches` deletes the local
/// branches an earlier stage lists (`git_action git.branch.delete.local`
/// with `params.items`), and `answer-reviews` comments on and reviews a pull
/// request (`forge_action forge.pr.comment`, `forge.pr.review.comment`).
/// Without one of their capabilities each is left out and does not start
/// (left_out_without). With them, the catalog lists each (listed_with), and
/// a run started with every capability walks to its end. The run token
/// keeps none of the three: the step at a call is held back (`422
/// PROTOCOL.UPDATE_REQUIRED`, naming the capability) from a request that
/// declares every capability but its own, again on the same request, and
/// reaches a request that declares it exactly as the file has the call,
/// `params` included.
pub(super) async fn engine_21_call_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Engine 21 call check";
    for (_, _, cap) in ENGINE_21_CALLS {
        assert!(
            !gateway || gateway_negotiates(cap),
            "this gateway does not take {cap} from the header"
        );
    }
    for flow in CALL_FLOWS {
        let spec = store_spec(flow);
        let stages = spec["stages"].as_array().expect("stages").clone();
        let caps: Vec<&str> = stages
            .iter()
            .filter_map(|s| engine_21_call_of(s).map(|(_, cap)| cap))
            .collect();
        assert!(!caps.is_empty(), "{flow}: no engine 21 call");
        assert!(reaches_outside(flow), "{flow}: its calls change something");
        for cap in &caps {
            left_out_without(c, CHECK, flow, cap).await;
        }
        if !gateway {
            for cap in &caps {
                step_cases_not_checked(CHECK, flow, cap);
            }
            continue;
        }
        listed_with(c, CHECK, flow).await;

        let (mut cur, mut step) = started_in_body(c, CHECK, flow).await;
        for stage in &stages[1..] {
            let reply = receipt_for(&step);
            if let Some((key, cap)) = engine_21_call_of(stage) {
                for again in [false, true] {
                    let held =
                        next_declaring(c, &cur, reply.clone(), &every_capability_but(cap)).await;
                    eprintln!(
                        ">>> {CHECK}: {flow} to {}, without {cap}{}: HTTP {} {}",
                        stage["stage_id"],
                        if again { ", again" } else { "" },
                        held.status.as_u16(),
                        held.body["code"]
                    );
                    assert_eq!(
                        held.status,
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "{flow}: {}",
                        shown(&held.body)
                    );
                    assert_step_held(&held.body, Some(cap));
                }
                let r = next_declaring(c, &cur, reply, EVERY_CAPABILITY).await;
                let kind = cur.apply(&r);
                assert_eq!(kind, "execute", "{flow}: {}", shown(&r.body));
                step = r.body["decision"]["body"].clone();
                let (call_stage, wire) = call_stage_of(flow, key);
                check_call_step(CHECK, flow, &step, &call_stage, &wire);
            } else {
                let r = next_declaring(c, &cur, reply, EVERY_CAPABILITY).await;
                let kind = cur.apply(&r);
                assert_eq!(kind, "execute", "{flow}: {}", shown(&r.body));
                step = r.body["decision"]["body"].clone();
                assert_eq!(step["stage_id"], stage["stage_id"], "{}", shown(&step));
            }
        }
        let done = next_declaring(c, &cur, receipt_for(&step), EVERY_CAPABILITY).await;
        let kind = cur.apply(&done);
        eprintln!(
            ">>> {CHECK}: {flow}: the last call reported done: {kind} {}",
            shown(&done.body["decision"]["body"])
        );
        assert_eq!(kind, "complete", "{flow}: {}", shown(&done.body));
    }
}

/// The run at the wait a blocked first step of `flow` opens (a flow with
/// routes, as `hold-notes`), on `c`'s pool: its cursor and the wait.
async fn blocked_at_a_wait(c: &Client<'_>, check: &str, flow: &str) -> (Cursor, Value) {
    let start = c
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": flow, "issue": issue(), "protocol_version": "v2"}),
            &[(CLIENT_CAPABILITIES_HEADER, "optional_max_turns, for_each")],
        )
        .await;
    assert_eq!(
        start.status,
        StatusCode::OK,
        "{check}: {}",
        shown(&start.body)
    );
    let mut cur = Cursor::from_start(&start);
    let blocked = as_role(
        json!({"status": "blocked", "documents": []}),
        &start.body["directive"],
    );
    let (kind, waits) = cur.step(c, blocked).await;
    assert_eq!(kind, "await_human", "{check}: {}", shown(&waits.body));
    (cur, waits.body["decision"]["body"].clone())
}

/// A person's answer to `wait` with its first option.
fn first_answer(cur: &Cursor, wait: &Value, request_id: &str) -> Value {
    json!({"run_token": cur.run_token, "wait_id": wait["wait_id"],
           "choice": wait["options"][0]["id"], "answered_by": "user",
           "client_request_id": request_id})
}

/// Engine 21 (Tamma #872): the cell says when it ended a run itself
/// (`ended_by_cell`, which stays between the cell and the gateway). A run
/// of the made-up `hold-notes` cancelled at its wait: the cancel's `halt
/// cancelled` is its one record, and a cancel again, a late answer to the
/// wait (`200` now, the cell answers it with the cancel) and a resume each
/// get the same bytes. A run of the made-up SaaS `short-hold` whose blocked
/// step waits 60 seconds: once the cell's timer has ended it, a resume gets
/// the ending, and a resume again and a late answer get the same bytes.
pub(super) async fn ended_by_cell_cases(c: &Client<'_>) {
    const CHECK: &str = "Ended by cell check";
    // A cancel, then a late answer.
    let (cur, wait) = blocked_at_a_wait(c, CHECK, "hold-notes").await;
    let cancelled = cancel(c, &cur.run_token).await;
    eprintln!(
        ">>> {CHECK}: cancel at the wait: HTTP {} {} {}",
        cancelled.status.as_u16(),
        cancelled.body["decision"]["kind"],
        cancelled.body["decision"]["body"]["code"]
    );
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
    assert_eq!(
        cancelled.body["decision"]["kind"],
        "halt",
        "{}",
        shown(&cancelled.body)
    );
    assert_eq!(
        cancelled.body["decision"]["body"]["code"],
        "cancelled",
        "{}",
        shown(&cancelled.body)
    );
    let again = cancel(c, &cur.run_token).await;
    let late = c
        .post_run(
            "/v1/workflows/respond",
            first_answer(&cur, &wait, "late-after-cancel"),
        )
        .await;
    let resumed = c.post_run("/v1/workflows/respond", resume_of(&cur)).await;
    for (what, r) in [
        ("a cancel again", &again),
        ("a late answer", &late),
        ("a resume", &resumed),
    ] {
        eprintln!(
            ">>> {CHECK}: {what} after the cancel: HTTP {} {} {}",
            r.status.as_u16(),
            r.body["decision"]["kind"],
            r.body["decision"]["body"]["code"]
        );
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
        assert!(r.raw == cancelled.raw, "{what}: {}", shown(&r.body));
    }

    // A wait the cell's timer ends.
    let saas = on_pool(c, "saas");
    let (cur, wait) = blocked_at_a_wait(&saas, CHECK, HOLD_FLOW).await;
    let expires = wait["expires_at_ms"].as_u64().unwrap_or_default();
    eprintln!(
        ">>> {CHECK}: {HOLD_FLOW} waits ({} {}), expires in {} s",
        wait["kind"],
        wait["reason_code"],
        expires.saturating_sub(now_ms()) / 1000
    );
    assert!(expires > now_ms(), "{}", shown(&wait));
    // The cell's timer, and its sweep, may come some time after the deadline.
    let give_up = expires + 240_000;
    let ended = loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let r = saas
            .post_run("/v1/workflows/respond", resume_of(&cur))
            .await;
        let kind = r.body["decision"]["kind"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if r.status == StatusCode::OK && kind != "await_human" {
            break r;
        }
        assert!(
            now_ms() < give_up,
            "{HOLD_FLOW}: the wait did not end 4 minutes after its deadline: HTTP {} {}",
            r.status.as_u16(),
            shown(&r.body)
        );
    };
    let body = &ended.body["decision"]["body"];
    eprintln!(
        ">>> {CHECK}: {HOLD_FLOW} after its deadline: {} {} {}",
        ended.body["decision"]["kind"], body["code"], body["reason_code"]
    );
    assert!(
        matches!(
            ended.body["decision"]["kind"].as_str(),
            Some("halt" | "escalate")
        ),
        "{}",
        shown(&ended.body)
    );
    assert!(
        body["code"] == "wait_expired" || body["reason_code"] == "wait_expired",
        "{}",
        shown(&ended.body)
    );
    assert!(
        !String::from_utf8_lossy(&ended.raw).contains("ended_by_cell"),
        "{}",
        shown(&ended.body)
    );
    let again = saas
        .post_run("/v1/workflows/respond", resume_of(&cur))
        .await;
    let late = saas
        .post_run(
            "/v1/workflows/respond",
            first_answer(&cur, &wait, "late-after-expiry"),
        )
        .await;
    for (what, r) in [("a resume again", &again), ("a late answer", &late)] {
        eprintln!(
            ">>> {CHECK}: {what} after the expiry: HTTP {} {}",
            r.status.as_u16(),
            r.body["decision"]["kind"]
        );
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
        assert!(r.raw == ended.raw, "{what}: {}", shown(&r.body));
    }
}

/// A red-test hash other than the one coding_receipt reports at red.
const CHANGED_RED_TESTS: &str = "7e57000000000000000000000000000000000000000000000000000000000002";

/// A made-up `desktop-coding` root (protocol v2, in a run context) of a
/// client whose start declares `capabilities`, stepped through design and
/// red to green.
async fn coding_at_green(c: &Client<'_>, check: &str, capabilities: &str) -> Cursor {
    let start = c
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2",
                   "run_context": {"device_id": "dev-1", "thread_id": "engine-21-thread", "origin": "chat"}}),
            &[(CLIENT_CAPABILITIES_HEADER, capabilities)],
        )
        .await;
    assert_eq!(
        start.status,
        StatusCode::OK,
        "{check}: {}",
        shown(&start.body)
    );
    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.stage, "design", "{check}: {}", shown(&start.body));
    for (stage, next) in [("design", "red"), ("red", "green")] {
        let (kind, r) = cur.step(c, coding_receipt(stage)).await;
        assert_eq!(
            kind,
            "execute",
            "{check}: after {stage}: {}",
            shown(&r.body)
        );
        assert_eq!(cur.stage, next, "{check}: {}", shown(&r.body));
    }
    cur
}

/// A green receipt whose tests pass with the red tests changed: with no
/// reason, `status` as given.
fn changed_green(status: &str, reason: Option<&str>) -> Value {
    let mut r = coding_receipt("green");
    r["status"] = json!(status);
    r["coding"]["red_tests_sha256"] = json!(CHANGED_RED_TESTS);
    if let Some(reason) = reason {
        r["coding"]["red_change_reason"] = json!(reason);
    }
    r
}

/// Green reports the changed red tests with no reason until a wait comes
/// (at most three times: the attempts green has); every report before it
/// sends green back, never to debugging. Returns the wait.
async fn refused_until_a_wait(c: &Client<'_>, check: &str, cur: &mut Cursor) -> Value {
    for attempt in 1..=3 {
        let (kind, r) = cur.step(c, changed_green("succeeded", None)).await;
        let body = &r.body["decision"]["body"];
        eprintln!(
            ">>> {check}: green attempt {attempt}, the red tests changed with no reason: {kind} {} {}",
            body["stage_id"], body["reason_code"]
        );
        if kind == "await_human" {
            assert_eq!(attempt, 3, "{check}: {}", shown(&r.body));
            return body.clone();
        }
        assert_eq!(kind, "execute", "{check}: {}", shown(&r.body));
        assert_eq!(cur.stage, "green", "{check}: {}", shown(&r.body));
    }
    panic!("{check}: no wait after three refused green attempts");
}

/// The `red_tests_edited` wait: an escalation with its three answers, none
/// the Orchestrator's.
fn check_red_edit_wait(check: &str, wait: &Value) {
    eprintln!(
        ">>> {check}: the wait {} ({} {}): options {}",
        wait["wait_id"],
        wait["kind"],
        wait["reason_code"],
        shown(&wait["options"])
    );
    assert_eq!(wait["reason_code"], "red_tests_edited", "{}", shown(wait));
    assert_eq!(wait["kind"], "escalation", "{}", shown(wait));
    let ids: Vec<&str> = wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        ["restore_red_tests", "approve_red_edit", "abort"],
        "{}",
        shown(wait)
    );
    for option in wait["options"].as_array().expect("options") {
        assert!(option.get("orchestrator").is_none(), "{}", shown(wait));
    }
}

/// The run ends with a cancel; the seat keeps none.
async fn cancelled(c: &Client<'_>, check: &str, cur: &Cursor) {
    let r = cancel(c, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{check}: {}", shown(&r.body));
}

/// Engines 21 (Tamma #874, #876) on made-up `desktop-coding` roots: green
/// reports passing tests with the red tests changed.
///
/// A client that declares `red_tests_edited` (the gateway forwards it as
/// sent): a blocked green, three green attempts with no reason, and a
/// reason the review rejects that the client says names a criterion
/// (`coding.red_change_repeat: criterion_backed`) each lead to the
/// `red_tests_edited` wait. It is the person's alone: an automatic answer,
/// and one that does not say who answered, are the cell's `400
/// approval_requires_user`, and the run stays at the wait; the person's
/// `abort` ends the run, and `restore_red_tests` sends it back to green.
///
/// A client that does not: a blocked green asks `blocked` (retry or abort),
/// and the person's retry sends it back to green; three attempts ask
/// `retries_exhausted`.
pub(super) async fn red_tests_edited_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Red test change check";
    const WITH: &str = "optional_max_turns, red_tests_edited";
    const WITHOUT: &str = "optional_max_turns";
    if gateway {
        // Blocked, with the capability.
        let mut cur = coding_at_green(c, CHECK, WITH).await;
        let (kind, r) = cur.step(c, changed_green("blocked", None)).await;
        assert_eq!(kind, "await_human", "{}", shown(&r.body));
        let wait = r.body["decision"]["body"].clone();
        check_red_edit_wait(CHECK, &wait);
        let wait_id = wait["wait_id"].as_str().expect("wait id");
        auto_refused(
            c,
            "desktop-coding",
            &cur,
            wait_id,
            "approve_red_edit",
            "red-edit-auto",
        )
        .await;
        let unsaid = answer_wait(c, &cur, &wait, "approve_red_edit", None, "red-edit-unsaid").await;
        eprintln!(
            ">>> {CHECK}: no answered_by on approve_red_edit: HTTP {} {}",
            unsaid.status.as_u16(),
            unsaid.body["message"]
        );
        assert_eq!(
            unsaid.status,
            StatusCode::BAD_REQUEST,
            "{}",
            shown(&unsaid.body)
        );
        assert_eq!(
            unsaid.body["message"],
            "bad request: approval_requires_user",
            "{}",
            shown(&unsaid.body)
        );
        let run = active_run_of(c, "desktop-coding").await;
        assert_eq!(run["wait"]["wait_id"], wait_id, "{}", shown(&run));
        let stopped = answer_wait(c, &cur, &wait, "abort", Some("user"), "red-edit-abort").await;
        eprintln!(
            ">>> {CHECK}: the person's abort: HTTP {} {} {}",
            stopped.status.as_u16(),
            stopped.body["decision"]["kind"],
            shown(&stopped.body["decision"]["body"])
        );
        assert_eq!(stopped.status, StatusCode::OK, "{}", shown(&stopped.body));
        assert!(
            matches!(
                stopped.body["decision"]["kind"].as_str(),
                Some("halt" | "escalate" | "complete")
            ),
            "{}",
            shown(&stopped.body)
        );

        // Out of attempts, with the capability: refusals are not debugged.
        let mut cur = coding_at_green(c, CHECK, WITH).await;
        let wait = refused_until_a_wait(c, CHECK, &mut cur).await;
        check_red_edit_wait(CHECK, &wait);
        let restored = answer_wait(
            c,
            &cur,
            &wait,
            "restore_red_tests",
            Some("user"),
            "red-edit-restore",
        )
        .await;
        let kind = cur.apply(&restored);
        eprintln!(
            ">>> {CHECK}: the person's restore_red_tests: {kind} {}",
            restored.body["decision"]["body"]["stage_id"]
        );
        assert_eq!(kind, "execute", "{}", shown(&restored.body));
        assert_eq!(cur.stage, "green", "{}", shown(&restored.body));
        cancelled(c, CHECK, &cur).await;

        // A reason the review rejects again, with the capability.
        let mut cur = coding_at_green(c, CHECK, WITH).await;
        let reason =
            "Made-up reason: the sample's first acceptance criterion needs the sample input.";
        let (kind, r) = cur.step(c, changed_green("succeeded", Some(reason))).await;
        assert_eq!(kind, "execute", "{}", shown(&r.body));
        assert_eq!(cur.stage, "red_review", "{}", shown(&r.body));
        let rejected = json!({"status": "succeeded", "documents": [], "review_approved": false,
                              "coding": {"red_change_repeat": "criterion_backed"}});
        let (kind, r) = cur.step(c, rejected).await;
        assert_eq!(kind, "await_human", "{}", shown(&r.body));
        check_red_edit_wait(CHECK, &r.body["decision"]["body"]);
        cancelled(c, CHECK, &cur).await;
    } else {
        step_cases_not_checked(CHECK, "desktop-coding", RED_TESTS_EDITED);
    }

    // Blocked, without the capability.
    let mut cur = coding_at_green(c, CHECK, WITHOUT).await;
    let (kind, r) = cur.step(c, changed_green("blocked", None)).await;
    let wait = r.body["decision"]["body"].clone();
    eprintln!(
        ">>> {CHECK}: blocked without {RED_TESTS_EDITED}: {kind} {} options {}",
        wait["reason_code"],
        shown(&wait["options"])
    );
    assert_eq!(kind, "await_human", "{}", shown(&r.body));
    assert_eq!(wait["reason_code"], "blocked", "{}", shown(&wait));
    for id in ["retry", "abort"] {
        option_of(&wait, id);
    }
    let retried = answer_wait(c, &cur, &wait, "retry", Some("user"), "blocked-retry").await;
    let kind = cur.apply(&retried);
    assert_eq!(kind, "execute", "{}", shown(&retried.body));
    assert_eq!(cur.stage, "green", "{}", shown(&retried.body));
    cancelled(c, CHECK, &cur).await;

    // Out of attempts, without the capability.
    let mut cur = coding_at_green(c, CHECK, WITHOUT).await;
    let wait = refused_until_a_wait(c, CHECK, &mut cur).await;
    eprintln!(
        ">>> {CHECK}: out of attempts without {RED_TESTS_EDITED}: {} options {}",
        wait["reason_code"],
        shown(&wait["options"])
    );
    assert_eq!(wait["reason_code"], "retries_exhausted", "{}", shown(&wait));
    cancelled(c, CHECK, &cur).await;
}
