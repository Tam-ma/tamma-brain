//! Tamma engine 22 (#875, #877, #878, #880 at b1bd00b5) on the real cells.
//!
//! `refusal_dispute_cases` (real_cell_contract, on the store's first index):
//! a `desktop-debug` start from a measured failure; the cell's own refusals
//! of engine 22 fields where they do not belong, passed on unchanged; and a
//! `desktop-coding` version without `refusalRoutes`, which has no disputes.
//!
//! `real_cell_disputes` (run.sh runs it last): publishes the store's second
//! index, whose `desktop-coding` from 1.1.0 on has `refusalRoutes`
//! (tests/cell-contract/flows-next), and walks disputed refusals through the
//! gateway: with both capabilities, with one, with none and with one given
//! up on the way; then what the older rollback cells do with the runs it
//! left. The engine 23 to 25 cases beside them are in real_engine23.rs,
//! real_engine24.rs and real_engine25.rs.
//!
//! Made-up runs only. The walks are those of Tamma's own
//! DesktopCodingDisputeBridgeTests.

use super::real_by_run_id::*;
use super::real_engine23::*;
use super::real_engine24::*;
use super::real_engine25::*;
use super::real_engine26::*;
use super::real_engine27::*;
use super::real_engine28::*;
use super::real_way_back::a_version_is_taken_back;
use super::*;
use std::{
    future::Future,
    panic::{catch_unwind, AssertUnwindSafe},
    task::Poll,
};
use tamma_brain_protocol::{
    CAPABILITY_REFUSAL_DISPUTE, CAPABILITY_REFUSAL_FLOWS, CLIENT_CAPABILITIES_HEADER,
    ENGINE_22_CELL_ERRORS, STAGE_REFUSAL_FLOW, STAGE_VERIFY_REFUSAL,
};

/// What each client declares, in the header of every request.
pub(super) const NONE: &str = "optional_max_turns, red_tests_edited";
const DISPUTE: &str = "optional_max_turns, red_tests_edited, refusal_dispute";
pub(super) const BOTH: &str =
    "optional_max_turns, red_tests_edited, refusal_dispute, refusal_flows";
pub(super) const START: &str = "/v1/workflows/start";
const RESPOND: &str = "/v1/workflows/respond";
const ACTIVE: &str = "/v1/workflows/active";
pub(super) const CHECK: &str = "Refusal dispute check";
/// The engine of the cells these cases are for.
const ENGINE_22: u32 = 22;

/// Cells with disputed refusals (Tamma #875, #877): run.sh reads it from
/// their source (`RefusalDispute = "refusal_dispute"`).
pub(super) fn refusal_dispute_found() -> bool {
    required_or_found("REFUSAL_DISPUTE")
}

/// Cells whose settled disputes start a flow (Tamma #878): run.sh reads it
/// from their source (`RefusalFlows = "refusal_flows"`).
fn refusal_flows_found() -> bool {
    required_or_found("REFUSAL_FLOWS")
}

fn measured_failure(tests_failed: u32) -> Value {
    json!({"measured_seq": 3, "stage": "green", "tests_total": 4, "tests_failed": tests_failed,
           "failed_checks": [], "red_tests_sha256": "a".repeat(64), "change_sha256": "c".repeat(64)})
}

/// A start of `workflow` in a run context, declaring `caps`.
pub(super) async fn start_in_context(
    c: &Client<'_>,
    workflow: &str,
    measured: Option<Value>,
    caps: &str,
) -> Resp {
    let mut body = json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-refusal", "thread_id": format!("thread-{workflow}"),
                        "origin": "chat"}});
    // A code task, for the issue cycle; the other flows do not read it.
    body["issue"]["labels"] = json!([]);
    if let Some(m) = measured {
        body["measured_failure"] = m;
    }
    c.post_with_headers(START, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

pub(super) async fn started(c: &Client<'_>, workflow: &str, caps: &str) -> Cursor {
    let r = start_in_context(c, workflow, None, caps).await;
    assert_eq!(r.status, StatusCode::OK, "{workflow}: {}", shown(&r.body));
    Cursor::from_start(&r)
}

/// The cell's `400 code`, as it sent it.
pub(super) fn refused_with(what: &str, r: &Resp, code: &str) {
    eprintln!(
        ">>> {CHECK}: {what}: HTTP {} {}",
        r.status.as_u16(),
        r.body["message"]
    );
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "{what}: {}",
        shown(&r.body)
    );
    assert_eq!(
        r.body["message"],
        format!("bad request: {code}"),
        "{what}: {}",
        shown(&r.body)
    );
}

/// One step of `cur` declaring `caps`: the decision's kind and body.
pub(super) async fn step_as(
    c: &Client<'_>,
    cur: &mut Cursor,
    receipt: Value,
    caps: &str,
) -> (String, Value) {
    let r = next_declaring(c, cur, receipt, caps).await;
    let kind = cur.apply(&r);
    (kind, r.body["decision"]["body"].clone())
}

/// The request id of `choice` by `by` on `wait`: the same answer to the same
/// wait has the same id, and a run's next wait another one (the gateway
/// refuses an id that comes back with a different request).
fn request_id(wait: &Value, choice: &str, by: Option<&str>) -> String {
    let wait = wait["wait_id"].as_str().expect("wait_id");
    format!("{choice}-{}-{wait}", by.unwrap_or("unsaid"))
}

#[test]
fn an_answers_request_id_names_its_wait() {
    let (first, next) = (
        json!({"wait_id": "wait-green-4"}),
        json!({"wait_id": "wait-refactor-8"}),
    );
    let id = |wait, by| request_id(wait, "tool_missing", by);
    assert_eq!(id(&first, Some("auto")), id(&first, Some("auto")));
    assert_ne!(id(&first, Some("auto")), id(&next, Some("auto")));
    assert_ne!(id(&first, Some("auto")), id(&first, None));
}

/// `choice` on `wait`, by `by`, declaring `caps`.
pub(super) async fn answer_as(
    c: &Client<'_>,
    cur: &Cursor,
    wait: &Value,
    (choice, by): (&str, Option<&str>),
    caps: &str,
) -> Resp {
    let mut body = json!({"run_token": cur.run_token, "wait_id": wait["wait_id"], "choice": choice,
        "client_request_id": request_id(wait, choice, by)});
    if let Some(by) = by {
        body["answered_by"] = json!(by);
    }
    c.post_with_headers(RESPOND, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

/// answer_as, taken: the decision's kind and body.
pub(super) async fn answered(
    c: &Client<'_>,
    cur: &mut Cursor,
    wait: &Value,
    choice: (&str, Option<&str>),
    caps: &str,
) -> (String, Value) {
    let r = answer_as(c, cur, wait, choice, caps).await;
    eprintln!(
        ">>> {CHECK}: '{}' by {:?}: HTTP {} {}",
        choice.0,
        choice.1,
        r.status.as_u16(),
        r.body["decision"]["kind"]
    );
    let kind = cur.apply(&r);
    (kind, r.body["decision"]["body"].clone())
}

pub(super) async fn list_as(c: &Client<'_>, caps: &str) -> Resp {
    c.post_with_headers(ACTIVE, json!({}), &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

/// The seat's one active run, as a client declaring `caps` sees it.
pub(super) async fn only_run(c: &Client<'_>, caps: &str) -> Value {
    let r = list_as(c, caps).await;
    assert_eq!(listed(&r), 1, "{}", shown(&r.body));
    r.body["runs"][0].clone()
}

/// The red tests' hash that coding_receipt reports at red.
fn accepted_red_tests() -> Value {
    coding_receipt("red")["coding"]["red_tests_sha256"].clone()
}

/// A good receipt of `stage`, from a run of the tests numbered `seq`.
pub(super) fn passing(stage: &str, seq: u32) -> Value {
    let mut r = coding_receipt(stage);
    r["coding"]["red_tests_sha256"] = accepted_red_tests();
    r["coding"]["measured_seq"] = json!(seq);
    r
}

/// Green passes with the red tests changed and no reason: refused.
fn edited(seq: u32) -> Value {
    let mut r = passing("green", seq);
    r["coding"]["red_tests_sha256"] = json!(CHANGED_RED_TESTS);
    r["coding"]["change_sha256"] = json!("c".repeat(64));
    r
}

pub(super) const DISPUTE_ID: &str = "dp-00000000000000e2";

/// A dispute of `refusal`, with the client's own check when it has one.
pub(super) fn dispute(refusal: &Value, claim: &str, check: Option<Value>) -> Value {
    let mut r = json!({"status": "needs_revision", "documents": [],
        "dispute": {"refusal_id": refusal["refusal_id"], "dispute_id": DISPUTE_ID,
                    "claim_code": claim, "evidence_sha256": "e".repeat(64), "evidence_count": 1},
        "coding": {"change_sha256": "c".repeat(64)}});
    if let Some(check) = check {
        r["verification"] = check;
    }
    r
}

/// What the client measured about `refusal`; `unsettled` is always allowed.
fn verification(refusal: &Value, verdict: &str, facts: Value, allowed: &[&str]) -> Value {
    let mut allowed = allowed.to_vec();
    allowed.push("unsettled");
    json!({"refusal_id": refusal["refusal_id"], "dispute_id": DISPUTE_ID, "verdict": verdict,
           "facts": facts, "measured_seq": 20, "evidence_sha256": "e".repeat(64),
           "allowed_outcomes": allowed})
}

/// The check that finds the red tests as they were accepted.
fn lifted(refusal: &Value) -> Value {
    let same = accepted_red_tests();
    verification(
        refusal,
        "lifted",
        json!([{"code": "blob_equal", "expected_sha256": same, "observed_sha256": same}]),
        &["refusal_wrong"],
    )
}

/// The check that finds the red tests changed.
pub(super) fn upheld(refusal: &Value) -> Value {
    verification(
        refusal,
        "upheld",
        json!([{"code": "blob_differs"}]),
        &["refusal_agreed"],
    )
}

/// The check that could not run: a tool is missing.
pub(super) fn no_tool(refusal: &Value) -> Value {
    verification(
        refusal,
        "upheld",
        json!([{"code": "command_not_found"}]),
        &["refusal_agreed", "tool_missing"],
    )
}

/// The check that finds a requirement which says otherwise.
fn unclear(refusal: &Value) -> Value {
    let doc = "d".repeat(64);
    verification(
        refusal,
        "upheld",
        json!([{"code": "doc_hash_match", "kind": "requirement", "expected_sha256": doc, "observed_sha256": doc},
               {"code": "test_failed", "count": 1}]),
        &["refusal_agreed", "requirement_unclear"],
    )
}

/// The check that measures a failure with the accepted red tests.
fn real_bug(refusal: &Value) -> Value {
    let mut v = verification(
        refusal,
        "upheld",
        json!([{"code": "blob_differs"}]),
        &["refusal_agreed", "real_bug"],
    );
    v["measured"] = json!({"tests_total": 9, "tests_failed": 2, "failed_checks": [],
                           "red_tests_sha256": accepted_red_tests()});
    v
}

/// `cur`, a coding run at its first step, walked to green.
async fn to_green(c: &Client<'_>, cur: &mut Cursor, caps: &str) {
    for (stage, next) in [("design", "red"), ("red", "green")] {
        assert_eq!(cur.stage, stage);
        let (kind, body) = step_as(c, cur, coding_receipt(stage), caps).await;
        assert_eq!(kind, "execute", "after {stage}: {}", shown(&body));
        assert_eq!(cur.stage, next, "{}", shown(&body));
    }
}

/// From green, a result the cell refuses: its refusal, on the next green.
async fn refused(c: &Client<'_>, cur: &mut Cursor, caps: &str) -> Value {
    let (kind, step) = step_as(c, cur, edited(10), caps).await;
    let refusal = step["refusal"].clone();
    eprintln!(
        ">>> {CHECK}: green refused: {kind} {}, refusal {}",
        cur.stage,
        shown(&refusal)
    );
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, "green", "{}", shown(&step));
    assert_eq!(refusal["code"], "red_tests_edited", "{}", shown(&step));
    assert_eq!(refusal["stage"], "green", "{}", shown(&step));
    assert_eq!(refusal["dispute_allowed"], true, "{}", shown(&step));
    refusal
}

/// The step after a dispute that is over: green, not to be disputed again.
pub(super) fn back_at_green(what: &str, cur: &Cursor, kind: &str, step: &Value) {
    assert_eq!(kind, "execute", "{what}: {}", shown(step));
    assert_eq!(cur.stage, "green", "{what}: {}", shown(step));
    assert_eq!(
        step["refusal"]["dispute_allowed"],
        false,
        "{what}: {}",
        shown(step)
    );
}

/// The `refusal_disputed` wait: its options, and which are marked for the
/// Orchestrator.
pub(super) fn check_disputed_wait(kind: &str, wait: &Value, options: &[(&str, bool)]) {
    check_options(kind, wait, options);
    assert_eq!(wait["reason_code"], "refusal_disputed", "{}", shown(wait));
}

/// A wait's options, and which are marked for the Orchestrator.
pub(super) fn check_options(kind: &str, wait: &Value, options: &[(&str, bool)]) {
    eprintln!(
        ">>> {CHECK}: {kind} {}: options {}",
        wait["reason_code"],
        shown(&wait["options"])
    );
    assert_eq!(kind, "await_human", "{}", shown(wait));
    let got: Vec<(&str, bool)> = wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| (o["id"].as_str().expect("id"), o["orchestrator"] == true))
        .collect();
    assert_eq!(got, options, "{}", shown(wait));
}

/// A root of its own at green after a refusal, and the refusal.
pub(super) async fn root_refused(c: &Client<'_>, caps: &str) -> (Cursor, Value) {
    let mut cur = started(c, "desktop-coding", caps).await;
    to_green(c, &mut cur, caps).await;
    let refusal = refused(c, &mut cur, caps).await;
    (cur, refusal)
}

/// A root of its own at the `refusal_disputed` wait `check` leads to.
pub(super) async fn root_asked(
    c: &Client<'_>,
    caps: &str,
    claim: &str,
    check: fn(&Value) -> Value,
) -> (Cursor, Value) {
    let (mut cur, refusal) = root_refused(c, caps).await;
    let receipt = dispute(&refusal, claim, Some(check(&refusal)));
    let (kind, wait) = step_as(c, &mut cur, receipt, caps).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["reason_code"], "refusal_disputed", "{}", shown(&wait));
    (cur, wait)
}

/// The run is still at `wait`.
pub(super) async fn still_asks(c: &Client<'_>, wait: &Value) {
    let run = only_run(c, BOTH).await;
    assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(&run));
}

/// The engine 22 cases of real_cell_contract, on the store's first index.
/// `gateway`: this gateway takes `refusal_dispute` from the header.
pub(super) async fn refusal_dispute_cases(c: &Client<'_>, gateway: bool) {
    if !gateway {
        step_cases_not_checked(CHECK, "desktop-debug", CAPABILITY_REFUSAL_DISPUTE);
        return;
    }
    // A debug start from a measured failure: the cell takes it, whatever the
    // client declares.
    for caps in [DISPUTE, NONE] {
        let r = start_in_context(c, "desktop-debug", Some(measured_failure(2)), caps).await;
        assert_eq!(r.status, StatusCode::OK, "{caps}: {}", shown(&r.body));
        cancelled(c, CHECK, &Cursor::from_start(&r)).await;
    }
    // Nothing failed; another workflow.
    for (workflow, failed, code) in [
        ("desktop-debug", 0, "no_measured_failure"),
        ("desktop-requirements", 2, "unexpected_measured_failure"),
        ("desktop-coding", 2, "unexpected_measured_failure"),
    ] {
        assert!(ENGINE_22_CELL_ERRORS.contains(&code));
        let r = start_in_context(c, workflow, Some(measured_failure(failed)), DISPUTE).await;
        refused_with(workflow, &r, code);
    }
    // A dispute on a workflow other than desktop-coding, on the assess
    // stage's own receipt (requirements_to_approval).
    let cur = started(c, "desktop-requirements", DISPUTE).await;
    let mut r = json!({"status": "succeeded", "documents": [],
                       "requirements": {"verdict": "proceed", "cause_unknown": false}});
    let refusal = json!({"refusal_id": "rf-0123456789abcdef"});
    r["dispute"] = dispute(&refusal, "tests_wrong", None)["dispute"].clone();
    for caps in [DISPUTE, NONE] {
        let answer = next_declaring(c, &cur, r.clone(), caps).await;
        refused_with(
            "a dispute on desktop-requirements",
            &answer,
            "unexpected_dispute",
        );
    }
    cancelled(c, CHECK, &cur).await;

    // Declared, on a version of the flow without `refusalRoutes`: as before
    // engine 22.
    no_disputes(c, BOTH).await;
    eprintln!(">>> {CHECK}: the cases on the first index passed");
}

/// A run of a client declaring `caps` for which the cell has no disputes:
/// its refused greens say nothing of a refusal, and the third asks
/// `red_tests_edited`.
async fn no_disputes(c: &Client<'_>, caps: &str) {
    let mut cur = started(c, "desktop-coding", caps).await;
    to_green(c, &mut cur, caps).await;
    for seq in [10, 11] {
        let (kind, step) = step_as(c, &mut cur, edited(seq), caps).await;
        assert_eq!(kind, "execute", "{}", shown(&step));
        assert_eq!(cur.stage, "green", "{}", shown(&step));
        assert!(step.get("refusal").is_none(), "{caps}: {}", shown(&step));
    }
    let (kind, wait) = step_as(c, &mut cur, edited(12), caps).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["reason_code"], "red_tests_edited", "{}", shown(&wait));
    cancelled(c, CHECK, &cur).await;
}

/// The client makes the check when the cell asks (`verify_refusal`); it
/// finds the refusal wrong; the run goes on to its end, with no question.
async fn lifted_on_request(c: &Client<'_>) {
    let (mut cur, refusal) = root_refused(c, BOTH).await;
    let (kind, step) = step_as(c, &mut cur, dispute(&refusal, "not_edited", None), BOTH).await;
    eprintln!(
        ">>> {CHECK}: a dispute with no check of its own: {kind} {} {}",
        cur.stage,
        shown(&step["exact_calls"])
    );
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, STAGE_VERIFY_REFUSAL, "{}", shown(&step));
    assert_eq!(
        step["exact_calls"],
        json!([{"type": "verify_refusal", "refusal_id": refusal["refusal_id"],
                "dispute_id": DISPUTE_ID, "evidence_sha256": "e".repeat(64)}]),
        "{}",
        shown(&step)
    );
    // After a restart the client finds the same step.
    let run = only_run(c, BOTH).await;
    assert_eq!(run["stage_id"], STAGE_VERIFY_REFUSAL, "{}", shown(&run));

    let (kind, step) = step_as(c, &mut cur, check_done(&refusal), BOTH).await;
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));
    assert!(step.get("refusal").is_none(), "{}", shown(&step));
    for (stage, seq, want) in [
        ("refactor", 30, "execute"),
        ("verify", 31, "execute"),
        ("self_review", 32, "complete"),
    ] {
        assert_eq!(cur.stage, stage);
        let (kind, body) = step_as(c, &mut cur, passing(stage, seq), BOTH).await;
        assert_eq!(kind, want, "after {stage}: {}", shown(&body));
    }
    eprintln!(">>> {CHECK}: a lifted refusal: the run went on to its end");
}

/// The answer to `verify_refusal` that lifts `refusal`.
fn check_done(refusal: &Value) -> Value {
    json!({"status": "succeeded", "documents": [], "verification": lifted(refusal)})
}

/// The wait: what is offered and marked, who may answer what, an automatic
/// answer to a marked option, and the person's.
async fn asked_and_answered(c: &Client<'_>) {
    let (mut cur, wait) = root_asked(c, BOTH, "not_edited", upheld).await;
    check_disputed_wait(
        "await_human",
        &wait,
        &[
            ("refusal_agreed", true),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    for choice in ["refusal_wrong", "real_bug", "tests_change", "tool_missing"] {
        let r = answer_as(c, &cur, &wait, (choice, Some("user")), BOTH).await;
        refused_with(choice, &r, "outcome_not_allowed");
    }
    for choice in [
        ("unsettled", Some("auto")),
        ("abort", Some("auto")),
        ("abort", None),
        ("refusal_agreed", None),
    ] {
        let r = answer_as(c, &cur, &wait, choice, BOTH).await;
        refused_with(
            &format!("'{}' by {:?}", choice.0, choice.1),
            &r,
            "approval_requires_user",
        );
    }
    still_asks(c, &wait).await;
    let agreed = ("refusal_agreed", Some("auto"));
    let (kind, step) = answered(c, &mut cur, &wait, agreed, BOTH).await;
    back_at_green("the automatic answer", &cur, &kind, &step);
    cancelled(c, CHECK, &cur).await;

    // The person: goes on, or stops the run.
    let (mut cur, wait) = root_asked(c, BOTH, "not_edited", upheld).await;
    let (kind, step) = answered(c, &mut cur, &wait, ("unsettled", Some("user")), BOTH).await;
    back_at_green("the person's answer", &cur, &kind, &step);
    cancelled(c, CHECK, &cur).await;
    let (mut cur, wait) = root_asked(c, BOTH, "not_edited", upheld).await;
    let (kind, end) = answered(c, &mut cur, &wait, ("abort", Some("user")), BOTH).await;
    assert_eq!(kind, "escalate", "{}", shown(&end));
    assert_eq!(end["reason_code"], "refusal_disputed", "{}", shown(&end));
}

/// A client that stops declaring `refusal_dispute`: the request that says so
/// ends the open dispute and is answered with the next step, green, as a
/// normal retry; it stays off.
async fn given_up(c: &Client<'_>) {
    for how in ["next-step", "answer", "resume at the wait", "resume"] {
        let (mut cur, r) = if how == "answer" || how == "resume at the wait" {
            let (cur, wait) = root_asked(c, BOTH, "not_edited", upheld).await;
            let r = if how == "answer" {
                answer_as(c, &cur, &wait, ("refusal_agreed", Some("user")), NONE).await
            } else {
                resumed_as(c, &cur, NONE).await
            };
            (cur, r)
        } else {
            let (mut cur, refusal) = root_refused(c, BOTH).await;
            step_as(c, &mut cur, dispute(&refusal, "not_edited", None), BOTH).await;
            assert_eq!(cur.stage, STAGE_VERIFY_REFUSAL);
            let r = if how == "next-step" {
                let failed = json!({"status": "failed", "documents": []});
                next_declaring(c, &cur, failed, NONE).await
            } else {
                resumed_as(c, &cur, NONE).await
            };
            (cur, r)
        };
        let kind = cur.apply(&r);
        eprintln!(
            ">>> {CHECK}: given up by {how}: HTTP {} {kind} {}",
            r.status.as_u16(),
            cur.stage
        );
        assert_eq!(kind, "execute", "{how}: {}", shown(&r.body));
        assert_eq!(cur.stage, "green", "{how}: {}", shown(&r.body));
        let step = &r.body["decision"]["body"];
        assert!(step.get("refusal").is_none(), "{how}: {}", shown(step));
        // Declared again, it stays off, and the run goes on.
        let (kind, step) = step_as(c, &mut cur, edited(40), BOTH).await;
        assert_eq!(kind, "execute", "{how}: {}", shown(&step));
        assert!(step.get("refusal").is_none(), "{how}: {}", shown(&step));
        let (_, step) = step_as(c, &mut cur, passing("green", 41), BOTH).await;
        assert_eq!(cur.stage, "refactor", "{how}: {}", shown(&step));
        cancelled(c, CHECK, &cur).await;
    }
}

pub(super) async fn resumed_as(c: &Client<'_>, cur: &Cursor, caps: &str) -> Resp {
    c.post_with_headers(
        RESPOND,
        resume_of(cur),
        &[(CLIENT_CAPABILITIES_HEADER, caps)],
    )
    .await
}

/// `real_bug` asks `needs_debug`, with the failure the client measured, which
/// a `desktop-debug` start then takes as it is.
async fn a_real_bug(c: &Client<'_>) {
    let (mut cur, wait) = root_asked(c, BOTH, "not_edited", real_bug).await;
    check_disputed_wait(
        "await_human",
        &wait,
        &[
            ("refusal_agreed", true),
            ("real_bug", true),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    let (kind, wait) = answered(c, &mut cur, &wait, ("real_bug", Some("auto")), BOTH).await;
    let failure = &wait["measured_failure"];
    eprintln!(
        ">>> {CHECK}: {kind} {} with {}",
        wait["reason_code"],
        shown(failure)
    );
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["reason_code"], "needs_debug", "{}", shown(&wait));
    for (key, want) in [
        ("measured_seq", json!(20)),
        ("stage", json!("green")),
        ("tests_total", json!(9)),
        ("tests_failed", json!(2)),
        ("red_tests_sha256", accepted_red_tests()),
    ] {
        assert_eq!(failure[key], want, "{key}: {}", shown(&wait));
    }
    // Without the capability the failure is left out of the list.
    let run = only_run(c, NONE).await;
    assert!(
        !run.to_string().contains("measured_failure"),
        "{}",
        shown(&run)
    );
    let debug = start_in_context(c, "desktop-debug", Some(failure.clone()), BOTH).await;
    assert_eq!(debug.status, StatusCode::OK, "{}", shown(&debug.body));
    let brief = debug.body["directive"]["compiled_brief"]
        .as_str()
        .unwrap_or_default();
    assert!(
        brief.contains("2 failing tests"),
        "the debug run was not told: {}",
        shown(&debug.body)
    );
    cancelled(c, CHECK, &Cursor::from_start(&debug)).await;
    let (kind, end) = answered(c, &mut cur, &wait, ("abort", Some("user")), BOTH).await;
    assert_eq!(kind, "escalate", "{}", shown(&end));
}

/// Without `refusal_flows` a missing tool is the person's to decide, and no
/// flow starts.
async fn without_the_flows(c: &Client<'_>) {
    let (mut cur, wait) = root_asked(c, DISPUTE, "tool_missing", no_tool).await;
    check_disputed_wait(
        "await_human",
        &wait,
        &[
            ("refusal_agreed", true),
            ("tool_missing", false),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    let r = answer_as(c, &cur, &wait, ("tool_missing", Some("auto")), DISPUTE).await;
    refused_with(
        "'tool_missing' without refusal_flows",
        &r,
        "approval_requires_user",
    );
    let missing = ("tool_missing", Some("user"));
    let (kind, step) = answered(c, &mut cur, &wait, missing, DISPUTE).await;
    back_at_green("tool_missing by the person", &cur, &kind, &step);
    cancelled(c, CHECK, &cur).await;
}

/// The root's run id, from `cur`'s own token: a coding run here is the root
/// or a child of it.
fn root_run_id(c: &Client<'_>, cur: &Cursor) -> String {
    let tokens = c.h.state.engine.tokens();
    let claims = tokens
        .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
        .expect("claims");
    claims.parent_run_id.unwrap_or(claims.run_id).to_string()
}

/// `choice` on `wait` starts `flow`: the spawn, whose child has only the
/// codes `inputs` and the run id of the root, also when the coding run is a
/// child itself (the cell keeps the root's id on every run below it). Sent
/// again, the answer is the same bytes; asked again, the same child.
pub(super) async fn flow_started(
    c: &Client<'_>,
    cur: &mut Cursor,
    wait: &Value,
    choice: &str,
    (flow, inputs): (&str, &[(&str, &str)]),
) -> Resp {
    let was = Cursor {
        run_token: cur.run_token.clone(),
        step_seq: cur.step_seq,
        stage: cur.stage.clone(),
    };
    let answer = (choice, Some("auto"));
    let spawn = answer_as(c, cur, wait, answer, BOTH).await;
    let kind = cur.apply(&spawn);
    let body = &spawn.body["decision"]["body"];
    let children = body["children"].as_array().expect("children");
    eprintln!(
        ">>> {CHECK}: '{choice}': {kind} at {}, {} with inputs {}",
        body["stage_id"],
        children[0]["workflow_id"],
        shown(&children[0]["inputs"])
    );
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(body));
    assert_eq!(cur.stage, STAGE_REFUSAL_FLOW, "{}", shown(body));
    assert_eq!(children.len(), 1, "{}", shown(body));
    assert_eq!(children[0]["workflow_id"], flow, "{}", shown(body));
    let got = children[0]["inputs"].as_object().expect("inputs");
    assert_eq!(got.len(), inputs.len() + 1, "{}", shown(body));
    assert_eq!(got["from_run_id"], root_run_id(c, cur), "{}", shown(body));
    for (name, code) in inputs {
        assert_eq!(got[*name], *code, "{name}: {}", shown(body));
    }
    let again = answer_as(c, &was, wait, answer, BOTH).await;
    assert!(again.raw == spawn.raw, "{}", shown(&again.body));
    let asked = resumed_as(c, cur, BOTH).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", shown(&asked.body));
    assert_eq!(
        asked.body["decision"]["body"]["children"][0]["child_run_id"],
        children[0]["child_run_id"],
        "{}",
        shown(&asked.body)
    );
    let kind = cur.apply(&asked);
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&asked.body));
    spawn
}

/// The flow's one step ends it with `result`, and the coding run gets it.
pub(super) async fn flow_ended(
    c: &Client<'_>,
    cur: &mut Cursor,
    spawn: &Resp,
    result: &str,
) -> (String, Value) {
    let (_, mut child) = child_of(spawn);
    let look = &spawn.body["decision"]["body"]["children"][0]["directive"];
    let mut done = as_role(json!({"status": "succeeded", "documents": []}), look);
    done["result"] = json!(result);
    let (kind, end) = step_as(c, &mut child, done, BOTH).await;
    assert_eq!(kind, "complete", "{result}: {}", shown(&end));
    flow_joined(c, cur, spawn, &child, result).await
}

/// The coding run gets the flow of `spawn`, whose run `child` has ended.
pub(super) async fn flow_joined(
    c: &Client<'_>,
    cur: &mut Cursor,
    spawn: &Resp,
    child: &Cursor,
    result: &str,
) -> (String, Value) {
    let (child_id, _) = child_of(spawn);
    let mut join = json!({"status": "succeeded", "documents": []});
    join["child_summaries"] = json!([{"child_run_id": child_id, "outcome": "completed",
                                      "completion_proof": child.run_token}]);
    let (kind, body) = step_as(c, cur, join, BOTH).await;
    eprintln!(
        ">>> {CHECK}: the flow ended '{result}': {kind} {} {}",
        body["stage_id"], body["reason_code"]
    );
    (kind, body)
}

pub(super) const TOOL_FLOW: (&str, &[(&str, &str)]) = (
    "tool-availability",
    &[("needed_for", "green"), ("missing_code", "exit_127")],
);

/// An outcome that starts a flow, and how the run goes on after it.
async fn flows_of_a_refusal(c: &Client<'_>) {
    // The tool is there: back to green, with the code in the brief.
    let (mut cur, wait) = root_asked(c, BOTH, "tool_missing", no_tool).await;
    check_disputed_wait(
        "await_human",
        &wait,
        &[
            ("refusal_agreed", true),
            ("tool_missing", true),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let run = only_run(c, BOTH).await;
    assert_eq!(run["stage_id"], STAGE_REFUSAL_FLOW, "{}", shown(&run));
    let (kind, step) = flow_ended(c, &mut cur, &spawn, "available").await;
    back_at_green("available", &cur, &kind, &step);
    let brief = step["compiled_brief"].as_str().unwrap_or_default();
    assert!(
        brief.contains("The missing tool was looked into (available)"),
        "the coding run was not told: {}",
        shown(&step)
    );
    let (_, step) = step_as(c, &mut cur, passing("green", 41), BOTH).await;
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));
    cancelled(c, CHECK, &cur).await;

    // It is not: the person decides, and only the person.
    let (mut cur, wait) = root_asked(c, BOTH, "tool_missing", no_tool).await;
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let (kind, wait) = flow_ended(c, &mut cur, &spawn, "not_available").await;
    check_disputed_wait(
        &kind,
        &wait,
        &[
            ("refusal_agreed", false),
            ("tool_missing", false),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    let r = answer_as(c, &cur, &wait, ("refusal_agreed", Some("auto")), BOTH).await;
    refused_with(
        "an automatic answer after not_available",
        &r,
        "approval_requires_user",
    );
    let missing = ("tool_missing", Some("user"));
    let (kind, step) = answered(c, &mut cur, &wait, missing, BOTH).await;
    back_at_green("tool_missing again", &cur, &kind, &step);
    cancelled(c, CHECK, &cur).await;

    // The question about the requirement, declined: the refusal stands.
    let (mut cur, wait) = root_asked(c, BOTH, "tests_wrong", unclear).await;
    let flow: (&str, &[(&str, &str)]) = (
        "requirement-question",
        &[("question_code", "requirement_unclear")],
    );
    let spawn = flow_started(c, &mut cur, &wait, "requirement_unclear", flow).await;
    let (kind, step) = flow_ended(c, &mut cur, &spawn, "declined").await;
    back_at_green("declined", &cur, &kind, &step);

    // Cancelled while its flow runs: nothing of it stays.
    cancelled(c, CHECK, &cur).await;
    let (mut cur, wait) = root_asked(c, BOTH, "tool_missing", no_tool).await;
    flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    cancelled(c, CHECK, &cur).await;
    let list = list_as(c, BOTH).await;
    assert_eq!(listed(&list), 0, "{}", shown(&list.body));
}

/// A `desktop-coding` child of the issue cycle, at green after a refusal.
async fn child_refused(c: &Client<'_>) -> (Cursor, Cursor, Value) {
    let mut root = started(c, "desktop-issue-cycle", BOTH).await;
    let spawn = next_declaring(c, &root, receipt(&["plan"]), BOTH).await;
    assert_eq!(
        root.apply(&spawn),
        "spawn_sub_workflows",
        "{}",
        shown(&spawn.body)
    );
    assert_eq!(
        spawn.body["decision"]["body"]["children"][0]["workflow_id"],
        "desktop-coding",
        "{}",
        shown(&spawn.body)
    );
    let (_, mut child) = child_of(&spawn);
    to_green(c, &mut child, BOTH).await;
    let refusal = refused(c, &mut child, BOTH).await;
    (root, child, refusal)
}

/// The wait on a child run: its owner's to answer, nobody else's. And a
/// child can start a flow of its own, one level further down.
async fn on_a_child(c: &Client<'_>, other: &Client<'_>) {
    let (root, mut child, refusal) = child_refused(c).await;
    let check = Some(upheld(&refusal));
    let (kind, wait) = step_as(c, &mut child, dispute(&refusal, "not_edited", check), BOTH).await;
    check_disputed_wait(
        &kind,
        &wait,
        &[
            ("refusal_agreed", true),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    for (choice, by) in [("refusal_agreed", "auto"), ("abort", "user")] {
        let r = answer_as(other, &child, &wait, (choice, Some(by)), BOTH).await;
        eprintln!(
            ">>> {CHECK}: another seat's '{choice}' on the child: HTTP {} {}",
            r.status.as_u16(),
            r.body["code"]
        );
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", shown(&r.body));
    }
    let r = answer_as(c, &child, &wait, ("abort", Some("auto")), BOTH).await;
    refused_with(
        "an automatic abort on the child",
        &r,
        "approval_requires_user",
    );
    let agreed = ("refusal_agreed", Some("auto"));
    let (kind, step) = answered(c, &mut child, &wait, agreed, BOTH).await;
    back_at_green("the answer on the child", &child, &kind, &step);
    cancelled(c, CHECK, &root).await;

    let (root, mut child, refusal) = child_refused(c).await;
    let check = Some(no_tool(&refusal));
    let receipt = dispute(&refusal, "tool_missing", check);
    let (kind, wait) = step_as(c, &mut child, receipt, BOTH).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    let spawn = flow_started(c, &mut child, &wait, "tool_missing", TOOL_FLOW).await;
    let (kind, step) = flow_ended(c, &mut child, &spawn, "alternative").await;
    back_at_green("the child's flow", &child, &kind, &step);
    cancelled(c, CHECK, &root).await;
}

/// Where a run is left for the rollback cells.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LeftAt {
    /// At the call the cell sends for a dispute with no check of its own.
    Verify,
    /// At the `refusal_disputed` wait.
    Wait,
    /// Waiting for `tool-availability`.
    Flow,
}

/// The rollback cells do not run `who`: `409 needs_newer_cell`.
pub(super) fn too_new(who: &str, what: &str, r: &Resp) {
    eprintln!(
        ">>> {RB}: {who} on the rollback cells: {what}: HTTP {} {}",
        r.status.as_u16(),
        r.body["message"]
    );
    assert_eq!(r.status, StatusCode::CONFLICT, "{who}: {}", shown(&r.body));
    assert_eq!(
        r.body["message"],
        "conflict: needs_newer_cell",
        "{who}: {what}: {}",
        shown(&r.body)
    );
}

/// A run left by a seat of its own: a cell before engine 22 cannot list the
/// runs of a seat with one at `verify_refusal`.
struct RunLeft<'a> {
    seat: Client<'a>,
    at: LeftAt,
    /// On the new cells again: cancelled where it is, or carried on.
    cancel: bool,
    cur: Cursor,
    refusal: Value,
    /// The wait, or the spawn's answer.
    wait: Value,
    spawn: Option<Resp>,
}

impl<'a> RunLeft<'a> {
    async fn leave(h: &'a Harness, at: LeftAt, cancel: bool) -> Self {
        let name =
            format!("e22-{at:?}-{}", if cancel { "cancel" } else { "finish" }).to_lowercase();
        let seat = h.client_on("disputes", &name, CellPool::Desktop).await;
        let (mut cur, refusal) = root_refused(&seat, BOTH).await;
        let (check, claim) = match at {
            LeftAt::Verify => (None, "not_edited"),
            LeftAt::Wait => (Some(upheld(&refusal)), "not_edited"),
            LeftAt::Flow => (Some(no_tool(&refusal)), "tool_missing"),
        };
        let receipt = dispute(&refusal, claim, check);
        let (_, wait) = step_as(&seat, &mut cur, receipt, BOTH).await;
        let mut spawn = None;
        match at {
            LeftAt::Verify => assert_eq!(cur.stage, STAGE_VERIFY_REFUSAL),
            LeftAt::Wait => assert_eq!(wait["reason_code"], "refusal_disputed"),
            LeftAt::Flow => {
                spawn = Some(flow_started(&seat, &mut cur, &wait, "tool_missing", TOOL_FLOW).await);
            }
        }
        Self {
            seat,
            at,
            cancel,
            cur,
            refusal,
            wait,
            spawn,
        }
    }

    fn who(&self) -> String {
        let then = if self.cancel { "cancel" } else { "finish" };
        format!("the run at {:?} (to {then})", self.at)
    }

    fn too_new(&self, what: &str, r: &Resp) {
        too_new(&self.who(), what, r);
    }

    /// The seat's list on the rollback cells of `engine`: the run, but
    /// before engine 22 for one at `verify_refusal`. That call is unknown to
    /// bb8d481, which then answers
    /// `500` for all the seat's runs: its known fault with every new call
    /// (real_engine21.rs, list_fails), not the behaviour we want.
    /// docs/HETZNER-DEPLOYMENT.md has such runs ended before a rollback.
    async fn list_on_rollback_cells(&self, other: &Client<'_>, engine: u32) {
        let who = self.who();
        // Asked first and tried again: so the answer below is a cell's, not
        // a connection to a container that is gone.
        let others = after_swap(RB, "another seat's runs", || list_as(other, BOTH)).await;
        listed(&others);
        let own = list_as(&self.seat, BOTH).await;
        eprintln!(
            ">>> {RB}: {who} on the rollback cells: its seat's active runs: HTTP {} {} {}",
            own.status.as_u16(),
            own.body["code"],
            shown(&own.body["runs"][0]["stage_id"])
        );
        if self.at == LeftAt::Verify && engine < ENGINE_22 {
            assert_eq!(own.status, StatusCode::BAD_GATEWAY, "{}", shown(&own.body));
            assert_eq!(
                own.body["code"],
                "CELL.UPSTREAM_ERROR",
                "{}",
                shown(&own.body)
            );
        } else {
            assert_eq!(listed(&own), 1, "{who}: {}", shown(&own.body));
        }
    }

    /// On the rollback cells: nothing is taken, and nothing changes.
    async fn on_rollback_cells(&self, other: &Client<'_>, engine: u32) {
        self.list_on_rollback_cells(other, engine).await;
        match (self.at, &self.spawn) {
            (LeftAt::Verify, _) => {
                let r = next_declaring(&self.seat, &self.cur, check_done(&self.refusal), BOTH);
                self.too_new("its check", &r.await);
            }
            (LeftAt::Wait, _) => {
                for choice in [
                    ("refusal_agreed", Some("user")),
                    ("refusal_agreed", Some("auto")),
                    ("abort", Some("auto")),
                    ("abort", None),
                ] {
                    let r = answer_as(&self.seat, &self.cur, &self.wait, choice, BOTH).await;
                    self.too_new(&format!("'{}' by {:?}", choice.0, choice.1), &r);
                }
                let r = resumed_as(&self.seat, &self.cur, BOTH).await;
                self.too_new("asked where it is, at its wait", &r);
            }
            (LeftAt::Flow, spawn) => {
                let spawn = spawn.as_ref().expect("a spawn");
                let (_, child) = child_of(spawn);
                let look = &spawn.body["decision"]["body"]["children"][0]["directive"];
                let mut done = as_role(json!({"status": "succeeded", "documents": []}), look);
                done["result"] = json!("available");
                let r = next_declaring(&self.seat, &child, done, BOTH).await;
                self.too_new("its flow's step", &r);
                let r = resumed_as(&self.seat, &self.cur, BOTH).await;
                self.too_new("asked where it is", &r);
            }
        }
        // One that no longer declares anything ends nothing there either.
        if self.at == LeftAt::Verify {
            let failed = json!({"status": "failed", "documents": []});
            let r = next_declaring(&self.seat, &self.cur, failed, NONE).await;
            self.too_new("its step, given up", &r);
        }
        let r = cancel(&self.seat, &self.cur.run_token).await;
        self.too_new("its cancel", &r);
        self.list_on_rollback_cells(other, engine).await;
    }

    /// On cells that run it (`label`): where it was left, and it goes on.
    async fn goes_on(mut self, label: &str) {
        let who = self.who();
        let list = after_swap(RB, "the seat's runs", || list_as(&self.seat, BOTH)).await;
        assert_eq!(listed(&list), 1, "{who}: {}", shown(&list.body));
        let run = &list.body["runs"][0];
        let c = &self.seat;
        match self.at {
            LeftAt::Verify => assert_eq!(run["stage_id"], STAGE_VERIFY_REFUSAL, "{}", shown(run)),
            LeftAt::Wait => assert_eq!(
                run["wait"]["wait_id"],
                self.wait["wait_id"],
                "{}",
                shown(run)
            ),
            LeftAt::Flow => assert_eq!(run["stage_id"], STAGE_REFUSAL_FLOW, "{}", shown(run)),
        }
        if !self.cancel {
            match self.at {
                LeftAt::Verify => {
                    let done = check_done(&self.refusal);
                    let (kind, step) = step_as(c, &mut self.cur, done, BOTH).await;
                    assert_eq!(kind, "execute", "{who}: {}", shown(&step));
                    assert_eq!(self.cur.stage, "refactor", "{who}: {}", shown(&step));
                }
                LeftAt::Wait => {
                    let agreed = ("refusal_agreed", Some("user"));
                    let (kind, step) = answered(c, &mut self.cur, &self.wait, agreed, BOTH).await;
                    back_at_green(&who, &self.cur, &kind, &step);
                }
                LeftAt::Flow => {
                    let spawn = self.spawn.as_ref().expect("a spawn");
                    let (kind, step) = flow_ended(c, &mut self.cur, spawn, "available").await;
                    back_at_green(&who, &self.cur, &kind, &step);
                }
            }
        }
        cancelled(c, RB, &self.cur).await;
        let list = list_as(c, BOTH).await;
        assert_eq!(listed(&list), 0, "{who}: {}", shown(&list.body));
        eprintln!(">>> {RB}: {who} on {label}: ended, its seat has no active run");
    }
}

/// One of the store's next publishes (cell_contract_store `--next-flows` and
/// `--next-active`): its index in the place of the one the relays serve.
pub(super) fn publish_index(seq: u64) {
    use std::env::var;
    let store = std::path::PathBuf::from(var("CELL_CONTRACT_STORE_DIR").expect("the store"));
    let channel = var("FLOWS_CHANNEL").expect("the store's channel");
    let next = store
        .join("next")
        .join(seq.to_string())
        .join(&channel)
        .join("index.json");
    std::fs::rename(&next, store.join(&channel).join("index.json"))
        .unwrap_or_else(|e| panic!("publish {}: {e}", next.display()));
    eprintln!(">>> {CHECK}: the store's index {seq} is published");
}

/// Runs `case` to its end: its name when it failed. The panic is printed as
/// it happens, and the cases after it still run.
async fn failed(name: &'static str, case: impl Future<Output = ()>) -> Option<&'static str> {
    let mut case = std::pin::pin!(case);
    let ended = std::future::poll_fn(|cx| {
        match catch_unwind(AssertUnwindSafe(|| case.as_mut().poll(cx))) {
            Ok(poll) => poll.map(|()| true),
            Err(_) => Poll::Ready(false),
        }
    })
    .await;
    let result = if ended { "passed" } else { "FAILED" };
    eprintln!(">>> {CHECK}: case '{name}': {result}");
    (!ended).then_some(name)
}

/// `case` on cells that have `feature`, where run.sh found it.
async fn when(
    found: bool,
    feature: &str,
    case: impl Future<Output = Option<&'static str>>,
) -> Option<&'static str> {
    if found {
        return case.await;
    }
    eprintln!(">>> {CHECK}: NOT CHECKED: these cells have no {feature}");
    None
}

/// Whether cells of `engine` can be asked about the runs left on cells of
/// engine `cells`. With a rollback ref they must be: a check that cannot run
/// fails, and never passes as not checked.
fn can_be_checked(engine: u32, cells: u32, store: bool) -> Result<(), String> {
    if engine > cells {
        return Err(format!(
            "the rollback cells are engine {engine}, newer than these cells' {cells}: \
             the disputed refusals cannot be checked on them"
        ));
    }
    if !store {
        return Err("the rollback cells do not read the flow store: \
             the disputed refusals cannot be checked on them"
            .into());
    }
    Ok(())
}

#[test]
fn a_rollback_that_cannot_be_checked_fails() {
    assert_eq!(can_be_checked(22, 23, true), Ok(()));
    assert_eq!(can_be_checked(16, 22, true), Ok(()));
    assert_eq!(can_be_checked(23, 23, true), Ok(()));
    assert!(can_be_checked(24, 23, true).is_err());
    assert!(can_be_checked(22, 23, false).is_err());
}

#[tokio::test]
async fn a_failed_case_is_named_and_the_next_one_runs() {
    let bad = async {
        tokio::task::yield_now().await;
        panic!("made up");
    };
    assert_eq!(failed("bad", bad).await, Some("bad"));
    assert_eq!(failed("good", tokio::task::yield_now()).await, None);
}

/// Disputed refusals on the real cells (run.sh, after every other check: it
/// publishes the store's second index, and starts the cells again on it).
///
/// On engine 23 cells the cases of real_engine23.rs run too, on engine 24
/// cells those of real_engine24.rs, and on engine 25 cells those of
/// real_engine25.rs.
///
/// With a rollback image (CELL_CONTRACT_ROLLBACK_IMAGE) of an older engine
/// it then leaves two runs each at `verify_refusal`, at the
/// `refusal_disputed` wait and at a refusal's flow, each of a seat of its
/// own. The rollback cells must refuse every request for them, the cancel
/// included, with `409 needs_newer_cell` (their flow version says which
/// engine it needs) and leave them as they are, and must run the older
/// version of `desktop-coding` for new starts. On the new cells again one of each two
/// goes on where it was and the other is cancelled there.
#[tokio::test]
#[ignore = "requires the compose cells, after every other check (run.sh)"]
async fn real_cell_disputes() {
    use std::env::var;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();
    assert!(
        refusal_dispute_found() && refusal_flows_found(),
        "run.sh runs this on cells with disputed refusals only"
    );
    for (feature, capability) in [
        ("REFUSAL_DISPUTE", CAPABILITY_REFUSAL_DISPUTE),
        ("REFUSAL_FLOWS", CAPABILITY_REFUSAL_FLOWS),
    ] {
        assert!(
            gateway_check(CHECK, feature, capability),
            "this gateway does not take {capability} from the header"
        );
    }
    let image = var("CELL_CONTRACT_FORWARD_IMAGE").expect("the cells' image");
    let files = var("CELL_CONTRACT_COMPOSE_FILES").expect("compose files");
    publish_index(2);
    swap_cells(CHECK, "the second index", &image, &files, true);
    let (h, http) = contract_gateway();
    all_cells_ready(CHECK, &http, "the second index").await;
    index_in_use(CHECK, &files, Some(2)).await;
    none_skipped(CHECK, &files);

    // Each case on a seat of its own, so all of them run, and then every
    // failed one is named.
    let seat = |name: &'static str| h.client_on("disputes", name, CellPool::Desktop);
    let undeclared = seat("undeclared").await;
    after_swap(CHECK, "the first call", || list_as(&undeclared, NONE)).await;
    let cases = [
        failed("undeclared", no_disputes(&undeclared, NONE)).await,
        failed("lifted", async {
            lifted_on_request(&seat("lifted").await).await;
        })
        .await,
        failed("asked", async {
            asked_and_answered(&seat("asked").await).await;
        })
        .await,
        failed("given up", async {
            given_up(&seat("given-up").await).await;
        })
        .await,
        failed("real bug", async {
            a_real_bug(&seat("real-bug").await).await;
        })
        .await,
        failed("without the flows", async {
            without_the_flows(&seat("no-flows").await).await;
        })
        .await,
        failed("flows", async {
            flows_of_a_refusal(&seat("flows").await).await;
        })
        .await,
        failed("child", async {
            on_a_child(&seat("child").await, &seat("child-other").await).await;
        })
        .await,
        when(
            engine_23_found(),
            "engine 23",
            failed("accepted findings", async {
                accepted_findings(&seat("findings").await).await;
            }),
        )
        .await,
        when(
            engine_23_found(),
            "engine 23",
            failed("the same tool again", async {
                the_same_tool_again(&seat("same-tool").await).await;
            }),
        )
        .await,
        when(
            engine_23_found(),
            "engine 23",
            failed("an install", async {
                an_install(&seat("install").await).await;
            }),
        )
        .await,
        when(
            run_unreadable_found(),
            "run_unreadable",
            failed("unreadable", async {
                unreadable_runs(&seat("unreadable").await).await;
            }),
        )
        .await,
        when(
            engine_24_found(),
            "engine 24",
            failed("approvals", async {
                approvals_are_marked(&seat("approvals").await).await;
            }),
        )
        .await,
        when(
            engine_24_found(),
            "engine 24",
            failed("nothing to commit", async {
                nothing_to_commit(&seat("nothing").await).await;
            }),
        )
        .await,
        when(
            engine_25_found(),
            "engine 25",
            failed("older client", async {
                an_older_client_keeps_its_version(&seat("older-client").await).await;
            }),
        )
        .await,
        when(
            engine_25_found(),
            "engine 25",
            failed("until answered", async {
                asks_until_answered(&seat("until-answered").await).await;
            }),
        )
        .await,
        when(
            engine_25_found(),
            "engine 25",
            failed("left to Tamma", async {
                left_to_tamma(&seat("left-to-tamma").await).await;
            }),
        )
        .await,
        when(
            by_run_id_found(),
            "runs by their run id",
            failed("by run id", async {
                for (pool, own, other) in [
                    (CellPool::Saas, "by-id-saas", "by-id-saas-other"),
                    (CellPool::Desktop, "by-id", "by-id-other"),
                ] {
                    let own = h.client_on("disputes", own, pool).await;
                    let other = h.client_on("disputes", other, pool).await;
                    a_question_by_its_run_id(&own, &other).await;
                    a_step_that_waits_for_a_person(&own).await;
                }
            }),
        )
        .await,
        when(
            waiting_parent_found(),
            "a waiting parent by its run id",
            failed("a parent by its run id", async {
                a_parent_with_its_parts(&seat("by-id-parent").await).await;
            }),
        )
        .await,
        when(
            engine_26_found(),
            "engine 26 approval_changes",
            failed("engine 26 approval_changes", async {
                approval_changes_on_real_cells(&seat("e26-rework").await).await;
            }),
        )
        .await,
        when(
            engine_27_found(),
            "engine 27 old-client behaviour on today's gateway",
            failed("engine 27 old-client behaviour", async {
                old_clients_and_today_gateway_keep_behaviour_on_engine_27(
                    &seat("e27-old-client").await,
                )
                .await;
            }),
        )
        .await,
        when(
            engine_28_found(),
            "engine 28 checks_absent, sync outcome, settle_choices, delivers_changes",
            failed("engine 28", async {
                let s = seat("e28-checks").await;
                checks_absent_and_sync_outcome_on_real_cells(&s).await;
                settle_choices_on_real_cells(&seat("e28-settle").await).await;
                delivers_changes_on_real_cells(&seat("e28-delivery").await).await;
            }),
        )
        .await,
    ];
    let failures: Vec<&str> = cases.into_iter().flatten().collect();
    // The rollback part starts only when every case passed.
    assert!(
        failures.is_empty(),
        "{CHECK}: failed on the second index (each panic is above): {failures:?}"
    );
    eprintln!(">>> {CHECK}: every case on the second index passed");

    let Ok(rollback_image) = var("CELL_CONTRACT_ROLLBACK_IMAGE") else {
        assert!(
            var("ROLLBACK_REF").map_or(true, |r| r.is_empty()),
            "{RB}: this cell version has a rollback ref, but run.sh gave no rollback cells"
        );
        eprintln!(">>> {RB}: disputed refusals NOT CHECKED: no rollback cells");
        if engine_25_found() {
            a_version_is_taken_back(&h, &files).await;
        }
        return;
    };
    let engine: u32 = var("CELL_CONTRACT_ROLLBACK_ENGINE")
        .expect("rollback engine")
        .parse()
        .expect("a number");
    let store = var("CELL_CONTRACT_ROLLBACK_STORE").is_ok_and(|v| v == "1");
    let cells: u32 = var("CELL_CONTRACT_CELL_ENGINE")
        .expect("the cells' engine")
        .parse()
        .expect("a number");
    // The second index has desktop-coding / accept-findings / tool-availability
    // versions up to engine 25, so those runs need `flows_need = cells.min(25)`.
    let flows_need = cells.min(25);
    can_be_checked(engine, cells, store).unwrap_or_else(|why| panic!("{RB}: {why}"));
    let mut left = Vec::new();
    for at in [LeftAt::Verify, LeftAt::Wait, LeftAt::Flow] {
        for cancel in [false, true] {
            left.push(RunLeft::leave(&h, at, cancel).await);
        }
    }
    let left_23 = if engine_23_found() && engine < flows_need {
        Some(Engine23Left::leave(&h).await)
    } else {
        None
    };
    // Engine 24 rollback cells take everything that these runs have.
    let mut left_24 = if engine_24_found() && engine < 24 {
        Some(Engine24Left::leave(&h).await)
    } else {
        None
    };
    let mut left_25 = if engine_25_found() && engine < 25 {
        Some(Engine25Left::leave(&h).await)
    } else {
        None
    };
    let left_26 = if engine_26_found() && engine < 26 {
        Some(Engine26Left::leave(&h).await)
    } else {
        None
    };
    let rollback_files = var("CELL_CONTRACT_ROLLBACK_COMPOSE_FILES").expect("compose files");
    let label = "the rollback cells";
    swap_cells(RB, label, &rollback_image, &rollback_files, true);
    all_cells_ready(RB, &http, label).await;
    index_in_use(RB, &rollback_files, Some(2)).await;
    let other = seat("rollback-other").await;
    let left = if engine >= flows_need {
        // Cells that reach the store flows' engine take the runs as they are:
        // one of each kind goes on there, and the other when the new cells are back.
        let (there, later): (Vec<_>, Vec<_>) = left.into_iter().partition(|run| !run.cancel);
        for run in there {
            run.goes_on(label).await;
        }
        later
    } else {
        for run in &left {
            run.on_rollback_cells(&other, engine).await;
        }
        left
    };
    if let Some(left) = &left_23 {
        left.on_rollback_cells().await;
    }
    if let Some(left) = &mut left_24 {
        left.on_rollback_cells().await;
    }
    if let Some(left) = &mut left_25 {
        left.on_rollback_cells().await;
    }
    if let Some(left) = &left_26 {
        left.on_rollback_cells().await;
    }
    // A new run there is of the version those cells can run; the new cells
    // carry it on as it is, or leave the runs of those cells alone. Before engine 22 it has no disputes.
    let plain = if engine < ENGINE_22 {
        let mut plain = started(&other, "desktop-coding", BOTH).await;
        to_green(&other, &mut plain, BOTH).await;
        let (_, step) = step_as(&other, &mut plain, edited(10), BOTH).await;
        assert_eq!(plain.stage, "green", "{}", shown(&step));
        assert!(step.get("refusal").is_none(), "{}", shown(&step));
        plain
    } else {
        started_on_engine_22(&other).await
    };

    let label = "the new cells again";
    swap_cells(RB, label, &image, &files, true);
    all_cells_ready(RB, &http, label).await;
    index_in_use(RB, &files, Some(2)).await;
    for run in left {
        run.goes_on(label).await;
    }
    if let Some(left) = left_23 {
        left.on_new_cells_again().await;
    }
    if let Some(left) = left_24 {
        left.on_new_cells_again().await;
    }
    if let Some(left) = left_25 {
        left.on_new_cells_again().await;
    }
    if let Some(left) = left_26 {
        left.on_new_cells_again().await;
    }
    if leaves_the_runs_of("ROLLBACK") {
        let refused = resumed_as(&other, &plain, BOTH).await;
        left_as_it_is(&other, RB, "the rollback cells' own run", &plain, &refused).await;
    } else if engine < ENGINE_22 {
        let mut plain = plain;
        let (_, step) = step_as(&other, &mut plain, edited(11), BOTH).await;
        assert_eq!(plain.stage, "green", "{}", shown(&step));
        assert!(step.get("refusal").is_none(), "{}", shown(&step));
        cancelled(&other, RB, &plain).await;
    } else {
        from_engine_22(&other, plain).await;
    }
    eprintln!(">>> {RB}: disputed refusals passed");
    // Last: it publishes over the second index.
    if engine_25_found() {
        a_version_is_taken_back(&h, &files).await;
    }
}
