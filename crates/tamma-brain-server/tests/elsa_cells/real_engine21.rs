//! Tamma engine 21 (a24fdbf5) on the real cells, for real_cell_contract:
//! the calls that got their own type (#871), each held back from a client
//! without its own capability; the endings the cell says it made itself
//! (#874: `ended_by_cell`), on a cancel and on a wait its timer ends; and the
//! question about a change to the red tests (#872, #876: `red_tests_edited`),
//! the person's alone, for a client that declares it, and the older questions
//! for one that does not. Made-up flows and made-up runs only: the store's
//! `tidy-branches`, `answer-reviews` and `short-hold` (generate.py), and
//! made-up `desktop-coding` runs. Also the runs real_cell_rollback leaves on
//! engine 21 cells for older ones (Engine21Left).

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
/// The engine of the cells these cases are for.
const ENGINE_21: u32 = 21;
/// The made-up flows with the engine 21 calls. The review stage of
/// `answer-reviews` is `post_review`, not `review`: engine 21 at a24fdbf5
/// wrongly applies the coded flows' `review` rule to catalog flows (a
/// succeeded receipt without `review_approved` fails). Tamma #887 fixed it
/// in engine 22: REVIEW_FLOW.
const CALL_FLOWS: [&str; 2] = ["tidy-branches", "answer-reviews"];
/// The made-up engine 22 flow whose call stage is named `review` (Tamma
/// #887): in the store of cells of engine 22 and later only.
const REVIEW_FLOW: &str = "review-changes";
/// The made-up SaaS flow whose gate waits 60 seconds, then ends the run as
/// HOLD_ENDING.
const HOLD_FLOW: &str = "short-hold";
/// How `short-hold` escalates when nobody answers: an ending of the flow's
/// own, which the gateway takes as the cell's only from `ended_by_cell`.
const HOLD_ENDING: &str = "unanswered";
const NEXT_STEP: &str = "/v1/workflows/next-step";

/// Cells with the engine 21 calls (Tamma #871): run.sh reads it from their
/// source.
pub(super) fn engine_21_calls_found() -> bool {
    required_or_found("ENGINE_21_CALLS")
}

/// Cells that say when they ended a run themselves (Tamma #874): run.sh
/// reads it from their source.
pub(super) fn ended_by_cell_found() -> bool {
    required_or_found("ENDED_BY_CELL")
}

/// Cells with the `red_tests_edited` question (Tamma #872, #876): run.sh
/// reads it from their source.
pub(super) fn red_tests_edited_found() -> bool {
    required_or_found("RED_TESTS_EDITED")
}

/// CELL_CONTRACT_<feature>=1; a matrix entry that requires it
/// (REQUIRE_<feature>=1) fails here without it (run.sh fails first).
pub(super) fn required_or_found(feature: &str) -> bool {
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
pub(super) async fn next_declaring(
    c: &Client<'_>,
    cur: &Cursor,
    receipt: Value,
    capabilities: &str,
) -> Resp {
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
    let mut flows = CALL_FLOWS.to_vec();
    if required_or_found("REVIEW_CALL_STAGE") {
        assert!(
            store_flows().iter().any(|f| f.id == REVIEW_FLOW),
            "{REVIEW_FLOW} is not in the store"
        );
        // Its receipt is a call's like any other: `succeeded`, and nothing
        // said of a review.
        let stages = &store_spec(REVIEW_FLOW)["stages"];
        assert_eq!(stages[1]["stage_id"], "review", "{}", shown(stages));
        let done = call_receipt("forge.pr.review.comment", "done");
        assert!(done.get("review_approved").is_none());
        flows.push(REVIEW_FLOW);
    }
    for flow in flows {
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

/// A run of `short-hold` at its gate, whose wait the cell's timer ends: its
/// cursor and the wait. A resume there is refused while the wait is open.
async fn at_the_hold(saas: &Client<'_>, check: &str) -> (Cursor, Value) {
    let start = start_declaring(saas, HOLD_FLOW, "optional_max_turns, for_each").await;
    assert_eq!(
        start.status,
        StatusCode::OK,
        "{check}: {}",
        shown(&start.body)
    );
    let mut cur = Cursor::from_start(&start);
    let (kind, r) = cur
        .step(saas, as_role(receipt(&[]), &start.body["directive"]))
        .await;
    assert_eq!(kind, "await_human", "{check}: {}", shown(&r.body));
    let wait = r.body["decision"]["body"].clone();
    let expires = wait["expires_at_ms"].as_u64().unwrap_or_default();
    eprintln!(
        ">>> {check}: {HOLD_FLOW} waits ({} {}), expires in {} s",
        wait["kind"],
        wait["reason_code"],
        expires.saturating_sub(now_ms()) / 1000
    );
    assert!(expires > now_ms(), "{check}: {}", shown(&wait));
    let open = saas
        .post_run("/v1/workflows/respond", resume_of(&cur))
        .await;
    eprintln!(
        ">>> {check}: a resume while {HOLD_FLOW} waits: HTTP {} {}",
        open.status.as_u16(),
        open.body["message"]
    );
    assert_eq!(
        open.status,
        StatusCode::CONFLICT,
        "{check}: {}",
        shown(&open.body)
    );
    (cur, wait)
}

/// The ending of the `short-hold` run at `wait` once the cell's timer has
/// ended it, as a resume gets it: HOLD_ENDING, without the cell's flag. None
/// from a gateway that does not take `ended_by_cell`, which never answers
/// with it; one that must (REQUIRE_GATEWAY_ENDED_BY_CELL=1, its matrix entry)
/// fails the run.
async fn hold_ended(saas: &Client<'_>, check: &str, cur: &Cursor, wait: &Value) -> Option<Resp> {
    let required = std::env::var("REQUIRE_GATEWAY_ENDED_BY_CELL").is_ok_and(|v| v == "1");
    // The cell's timer, and its sweep, may come some time after the deadline.
    let give_up = wait["expires_at_ms"].as_u64().expect("a deadline") + 240_000;
    let ended = loop {
        let r = saas.post_run("/v1/workflows/respond", resume_of(cur)).await;
        if r.status == StatusCode::OK {
            break r;
        }
        if now_ms() >= give_up {
            assert!(
                !required,
                "{HOLD_FLOW}: no ending 4 minutes after the wait's deadline: HTTP {} {}",
                r.status.as_u16(),
                shown(&r.body)
            );
            eprintln!(
                ">>> {check}: the ending of {HOLD_FLOW} NOT CHECKED: this gateway never answered with it (HTTP {})",
                r.status.as_u16()
            );
            return None;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let body = &ended.body["decision"]["body"];
    eprintln!(
        ">>> {check}: {HOLD_FLOW} after its deadline: {} {} (gateway required: {})",
        ended.body["decision"]["kind"],
        body["reason_code"],
        u8::from(required)
    );
    assert_eq!(
        ended.body["decision"]["kind"],
        "escalate",
        "{}",
        shown(&ended.body)
    );
    assert_eq!(body["reason_code"], HOLD_ENDING, "{}", shown(&ended.body));
    assert!(
        !String::from_utf8_lossy(&ended.raw).contains("ended_by_cell"),
        "{}",
        shown(&ended.body)
    );
    Some(ended)
}

/// The cancel of a run at a person's wait: `halt cancelled`.
async fn cancelled_at_a_wait(c: &Client<'_>, check: &str) -> (Cursor, Value, Resp) {
    let (cur, wait) = blocked_at_a_wait(c, check, "hold-notes").await;
    let ended = cancel(c, &cur.run_token).await;
    let decision = &ended.body["decision"];
    eprintln!(
        ">>> {check}: cancel at the wait: HTTP {} {} {}",
        ended.status.as_u16(),
        decision["kind"],
        decision["body"]["code"]
    );
    assert_eq!(ended.status, StatusCode::OK, "{}", shown(&ended.body));
    assert_eq!(decision["kind"], "halt", "{}", shown(&ended.body));
    assert_eq!(
        decision["body"]["code"],
        "cancelled",
        "{}",
        shown(&ended.body)
    );
    (cur, wait, ended)
}

/// A late answer to `wait` and a resume, of a run that `ended` is the one
/// record of, each get its bytes.
async fn the_record_again(
    c: &Client<'_>,
    check: &str,
    what: &str,
    (cur, wait, ended): (&Cursor, &Value, &Resp),
    request_id: &str,
) {
    let late = after_swap(check, "a late answer", || {
        c.post_run("/v1/workflows/respond", first_answer(cur, wait, request_id))
    })
    .await;
    let resumed = after_swap(check, "a resume", || {
        c.post_run("/v1/workflows/respond", resume_of(cur))
    })
    .await;
    for (how, r) in [("a late answer", &late), ("a resume", &resumed)] {
        eprintln!(
            ">>> {check}: {what}: {how}: HTTP {} {} {}",
            r.status.as_u16(),
            r.body["code"],
            r.body["decision"]["kind"]
        );
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{what}: {how}: {}",
            shown(&r.body)
        );
        assert!(r.raw == ended.raw, "{what}: {how}: {}", shown(&r.body));
    }
}

/// Engine 21 (Tamma #874): the cell says when it ended a run itself
/// (`ended_by_cell`, which stays between the cell and the gateway). A run
/// of the made-up `hold-notes` cancelled at its wait: the cancel's `halt
/// cancelled` is its one record, and a cancel again, a late answer to the
/// wait and a resume each get the same bytes. A run of the made-up SaaS
/// `short-hold` whose gate waits 60 seconds: a resume is `409` while it
/// waits, and gets the ending (`escalate unanswered`, which only the flag
/// marks as the cell's) once the cell's timer has ended it; a cancel, a late
/// answer and a resume again get the same bytes.
pub(super) async fn ended_by_cell_cases(c: &Client<'_>) {
    const CHECK: &str = "Ended by cell check";
    let saas = on_pool(c, "saas");
    let (hold, hold_wait) = at_the_hold(&saas, CHECK).await;

    // A cancel, then a late answer.
    let (cur, wait, ended) = cancelled_at_a_wait(c, CHECK).await;
    let again = cancel(c, &cur.run_token).await;
    assert_eq!(again.status, StatusCode::OK, "{}", shown(&again.body));
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    let run = (&cur, &wait, &ended);
    the_record_again(c, CHECK, "after the cancel", run, "late-after-cancel").await;

    // A wait the cell's timer ends.
    let Some(ended) = hold_ended(&saas, CHECK, &hold, &hold_wait).await else {
        return;
    };
    let cancelled = cancel(&saas, &hold.run_token).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
    assert!(cancelled.raw == ended.raw, "{}", shown(&cancelled.body));
    let run = (&hold, &hold_wait, &ended);
    the_record_again(&saas, CHECK, "after the expiry", run, "late-after-expiry").await;
}

/// A red-test hash other than the one coding_receipt reports at red.
pub(super) const CHANGED_RED_TESTS: &str =
    "7e57000000000000000000000000000000000000000000000000000000000002";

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
pub(super) async fn cancelled(c: &Client<'_>, check: &str, cur: &Cursor) {
    let r = cancel(c, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{check}: {}", shown(&r.body));
}

/// Engine 21 (Tamma #872, #876) on made-up `desktop-coding` roots: green
/// reports passing tests with the red tests changed.
///
/// A client that declares `red_tests_edited` (the gateway forwards it as
/// sent): a blocked green, three green attempts with no reason, and a
/// reason the review rejects that the client says names a criterion
/// (`coding.red_change_repeat: criterion_backed`) each lead to the
/// `red_tests_edited` wait. It is the person's alone: an automatic answer,
/// and one that does not say who answered, are `400 approval_requires_user`
/// (from the gateway, before the cell), and the run stays at the wait; the person's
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

/// A run left at an engine 21 call, by a seat of its own: cells before
/// engine 21 cannot list the runs of a seat that has one.
struct CallLeft<'a> {
    seat: Client<'a>,
    flow: &'static str,
    cur: Cursor,
    step: Value,
    /// On the new cells again: cancelled, or else carried to its end.
    cancel: bool,
}

/// `flow` as `c` runs it, up to its engine 21 call.
async fn at_its_call(c: &Client<'_>, flow: &str) -> (Cursor, Value) {
    let (mut cur, first) = started_in_body(c, RB, flow).await;
    let r = next_declaring(c, &cur, receipt_for(&first), EVERY_CAPABILITY).await;
    assert_eq!(cur.apply(&r), "execute", "{flow}: {}", shown(&r.body));
    let step = r.body["decision"]["body"].clone();
    let spec = store_spec(flow);
    let (key, _) = engine_21_call_of(&spec["stages"][1]).expect("a call");
    let (stage, wire) = call_stage_of(flow, key);
    check_call_step(RB, flow, &step, &stage, &wire);
    (cur, step)
}

/// The seat's whole list of active runs, asked once.
async fn active_list(c: &Client<'_>) -> Resp {
    c.post("/v1/workflows/active", json!({})).await
}

/// How many runs the list holds.
pub(super) fn listed(r: &Resp) -> usize {
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    r.body["runs"].as_array().expect("runs").len()
}

impl CallLeft<'_> {
    fn who(&self) -> String {
        let then = if self.cancel { "cancel" } else { "finish" };
        format!("{} (to {then})", self.flow)
    }

    /// The rollback cells do not know the call: `409 needs_newer_cell`.
    fn refused(&self, what: &str, r: &Resp) {
        let who = self.who();
        eprintln!(
            ">>> {RB}: {who} at '{}' on the rollback cells: {what}: HTTP {}, code {}, message {}",
            self.cur.stage,
            r.status.as_u16(),
            r.body["code"],
            r.body["message"]
        );
        assert_eq!(r.status, StatusCode::CONFLICT, "{who}: {}", shown(&r.body));
        assert_eq!(r.body["code"], "conflict", "{who}: {}", shown(&r.body));
        assert_eq!(
            r.body["message"],
            "conflict: needs_newer_cell",
            "{who}: {}",
            shown(&r.body)
        );
    }

    /// The seat's list fails as a whole while `other`'s works.
    ///
    /// This is bb8d481's known behaviour, not the one we want: it cannot
    /// read the call its store holds for this run, and answers `500` for all
    /// the seat's runs instead of leaving this one out. Tamma fixes that in
    /// a later image; bb8d481 stays as it is, so docs/HETZNER-DEPLOYMENT.md
    /// has such runs finished or cancelled before a rollback. `other`'s
    /// list is asked first, through after_swap: the `502` after it is the
    /// cell's answer, not a connection to a container that is gone, so it
    /// is not tried again.
    async fn list_fails(&self, other: &Client<'_>, when: &str) {
        let who = self.who();
        let others = after_swap(RB, "another seat's active runs", || active_list(other)).await;
        listed(&others);
        let own = active_list(&self.seat).await;
        eprintln!(
            ">>> {RB}: {who} on the rollback cells, {when}: its seat's active runs: HTTP {} {}; another seat's: HTTP {}",
            own.status.as_u16(),
            own.body["code"],
            others.status.as_u16()
        );
        assert_eq!(
            own.status,
            StatusCode::BAD_GATEWAY,
            "{who}: {}",
            shown(&own.body)
        );
        assert_eq!(
            own.body["code"],
            "CELL.UPSTREAM_ERROR",
            "{who}: {}",
            shown(&own.body)
        );
    }

    /// On the rollback cells: neither its step nor its cancel is taken, and
    /// nothing changes.
    async fn on_rollback_cells(&self, other: &Client<'_>) {
        self.list_fails(other, "before any call").await;
        let step = next_declaring(
            &self.seat,
            &self.cur,
            receipt_for(&self.step),
            EVERY_CAPABILITY,
        )
        .await;
        self.refused("its step", &step);
        let cancel = cancel(&self.seat, &self.cur.run_token).await;
        self.refused("its cancel", &cancel);
        self.list_fails(other, "after both calls").await;
    }

    /// On the new cells again: the list works, and the run ends as planned.
    async fn on_new_cells_again(mut self) {
        let who = self.who();
        let list = after_swap(RB, "the seat's active runs on the new cells", || {
            active_list(&self.seat)
        })
        .await;
        assert_eq!(listed(&list), 1, "{who}: {}", shown(&list.body));
        let run = active_run_of(&self.seat, self.flow).await;
        eprintln!(
            ">>> {RB}: {who} on the new cells again: listed at '{}'",
            run["stage_id"]
        );
        if self.cancel {
            cancelled(&self.seat, RB, &self.cur).await;
        } else {
            self.finish().await;
        }
        let list = active_list(&self.seat).await;
        assert_eq!(listed(&list), 0, "{who}: {}", shown(&list.body));
        eprintln!(">>> {RB}: {who} on the new cells again: ended, its seat has no active run");
    }

    /// From the call it was left at, one step for each stage left.
    async fn finish(&mut self) {
        let flow = self.flow;
        let stages = store_spec(flow)["stages"].as_array().expect("stages").len();
        for left in (0..stages - 1).rev() {
            let r = after_swap(RB, "an engine 21 call on the new cells", || {
                next_declaring(
                    &self.seat,
                    &self.cur,
                    receipt_for(&self.step),
                    EVERY_CAPABILITY,
                )
            })
            .await;
            let from = self.cur.stage.clone();
            let kind = self.cur.apply(&r);
            eprintln!(">>> {RB}: {flow} on the new cells again, from '{from}': {kind}");
            let want = if left == 0 { "complete" } else { "execute" };
            assert_eq!(kind, want, "{flow}: {}", shown(&r.body));
            self.step = r.body["decision"]["body"].clone();
        }
    }
}

/// What real_cell_rollback leaves on engine 21 cells for cells before them:
/// two runs of each made-up flow with an engine 21 call, at its first one, each
/// of a seat of its own; a
/// `desktop-coding` run at the `red_tests_edited` wait; and a run a cancel
/// ended and one the cell's timer ended, with the gateway's record of each.
#[derive(Default)]
pub(super) struct Engine21Left<'a> {
    calls: Vec<CallLeft<'a>>,
    red_edit: Option<(Cursor, Value)>,
    cancelled: Option<(Cursor, Value, Resp)>,
    /// The run at its gate, until ends_recorded waits for its timer.
    hold: Option<(Cursor, Value)>,
    expired: Option<(Cursor, Value, Resp)>,
}

impl<'a> Engine21Left<'a> {
    /// On the new cells: leaves each run; none for rollback cells of engine
    /// 21 or later, which know them all.
    pub(super) async fn leave(c: &Client<'a>, rollback_engine: u32) -> Self {
        let mut left = Self::default();
        if rollback_engine >= ENGINE_21 {
            return left;
        }
        if ended_by_cell_found() {
            left.hold = Some(at_the_hold(&on_pool(c, "saas"), RB).await);
            left.cancelled = Some(cancelled_at_a_wait(c, RB).await);
        }
        if engine_21_calls_found() {
            if gateway_check(RB, "ENGINE_21_CALLS", GIT_BRANCH_DELETE_LOCAL) {
                for flow in CALL_FLOWS {
                    for cancel in [false, true] {
                        let then = if cancel { "cancel" } else { "finish" };
                        let seat = format!("e21-{flow}-{then}");
                        let seat = c.h.client_on("rollback", &seat, CellPool::Desktop).await;
                        let (cur, step) = at_its_call(&seat, flow).await;
                        left.calls.push(CallLeft {
                            seat,
                            flow,
                            cur,
                            step,
                            cancel,
                        });
                    }
                }
            } else {
                for flow in CALL_FLOWS {
                    step_cases_not_checked(RB, flow, GIT_BRANCH_DELETE_LOCAL);
                }
            }
        }
        if red_tests_edited_found() {
            if gateway_check(RB, "RED_TESTS_EDITED", RED_TESTS_EDITED) {
                let mut cur = coding_at_green(c, RB, "optional_max_turns, red_tests_edited").await;
                let (kind, r) = cur.step(c, changed_green("blocked", None)).await;
                assert_eq!(kind, "await_human", "{}", shown(&r.body));
                let wait = r.body["decision"]["body"].clone();
                check_red_edit_wait(RB, &wait);
                left.red_edit = Some((cur, wait));
            } else {
                step_cases_not_checked(RB, "desktop-coding", RED_TESTS_EDITED);
            }
        }
        left
    }

    /// Still on the new cells, last: the timer's ending is on record.
    pub(super) async fn ends_recorded(&mut self, c: &Client<'_>) {
        if let Some((cur, wait)) = self.hold.take() {
            let ended = hold_ended(&on_pool(c, "saas"), RB, &cur, &wait).await;
            self.expired = ended.map(|ended| (cur, wait, ended));
        }
    }

    /// A late answer and a resume of each ended run get its record.
    async fn records(&self, c: &Client<'_>, cells: &str) {
        let saas = on_pool(c, "saas");
        for (seat, how, run) in [
            (c, "cancelled", &self.cancelled),
            (&saas, "ended by the timer", &self.expired),
        ] {
            if let Some((cur, wait, ended)) = run {
                let what = format!("the run {how}, on {cells}");
                // A request id per cells: a late answer of its own each time.
                let id = format!("late, {how}, on {cells}").replace([' ', ','], "-");
                the_record_again(seat, RB, &what, (cur, wait, ended), &id).await;
            }
        }
    }

    /// On the rollback cells: the runs at the calls are refused and left
    /// (CallLeft; `c` is the other seat, whose list works); the gateway
    /// refuses anyone but the person at the `red_tests_edited` wait, which
    /// those cells would let through, and the person's answer is taken; the
    /// ended runs answer their records.
    ///
    /// The person's answer here is `abort`. `restore_red_tests` and
    /// `approve_red_edit` are not checked: bb8d481 does not know them, and
    /// by its source ends the run on both, as on `abort`. That is not the
    /// behaviour we want, so nothing here says it is. What to do about such
    /// runs is in docs/HETZNER-DEPLOYMENT.md, **Rollback**: "Before rolling
    /// back below engine 21, look for runs waiting at these questions".
    pub(super) async fn on_rollback_cells(&mut self, c: &Client<'_>) {
        for left in &self.calls {
            left.on_rollback_cells(c).await;
        }
        if let Some((cur, wait)) = self.red_edit.take() {
            let wait_id = wait["wait_id"].as_str().expect("wait id");
            for (by, id) in [(Some("auto"), "rb-red-auto"), (None, "rb-red-unsaid")] {
                let r = after_swap(RB, "nobody's answer to red_tests_edited", || {
                    answer_wait(c, &cur, &wait, "approve_red_edit", by, id)
                })
                .await;
                eprintln!(
                    ">>> {RB}: red_tests_edited answered by {by:?} on the rollback cells: HTTP {} {}",
                    r.status.as_u16(),
                    r.body["message"]
                );
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", shown(&r.body));
                assert_eq!(
                    r.body["message"],
                    "bad request: approval_requires_user",
                    "{}",
                    shown(&r.body)
                );
                let run = active_run_of(c, "desktop-coding").await;
                assert_eq!(run["wait"]["wait_id"], wait_id, "{}", shown(&run));
            }
            let taken = answer_wait(c, &cur, &wait, "abort", Some("user"), "rb-red-abort").await;
            eprintln!(
                ">>> {RB}: the person's abort at red_tests_edited on the rollback cells: HTTP {} {} {}",
                taken.status.as_u16(),
                taken.body["code"],
                taken.body["decision"]["kind"]
            );
            assert_eq!(taken.status, StatusCode::OK, "{}", shown(&taken.body));
            let decision = &taken.body["decision"];
            assert_eq!(decision["kind"], "escalate", "{}", shown(&taken.body));
            assert_eq!(
                decision["body"]["reason_code"],
                "red_tests_edited",
                "{}",
                shown(&taken.body)
            );
        }
        self.records(c, "the rollback cells").await;
    }

    /// On the new cells again: of the runs left at a call one of each
    /// flow goes on to its end and one is cancelled, and the ended runs answer the same bytes still.
    pub(super) async fn on_new_cells_again(self, c: &Client<'_>) {
        self.records(c, "the new cells again").await;
        for left in self.calls {
            left.on_new_cells_again().await;
        }
    }
}
