//! Tamma engine 22 (#875, #877 at 09d32ed1): a disputed refusal of
//! `desktop-coding`. Its start capability `refusal_dispute` is passed
//! through from the client, never added, and never kept in the token: a
//! next-step and a respond carry the client's own capabilities (its header,
//! never the run's sealed set) to the cell, which ends disputes for a run
//! whose client stops declaring it. Every engine 22 field is held back from
//! a client that did not declare it, both ways: a step's `refusal`, the
//! `verify_refusal` call, a `refusal_disputed` wait and a `measured_failure`
//! (on a wait, `422`), and a receipt's `refusal`, `dispute`,
//! `verification` and `coding.measured_seq` or a start's
//! `measured_failure` (`400 refusal_dispute_not_declared`, before the cell
//! is asked). At a `refusal_disputed` wait `abort` and `refusal_wrong` are
//! the person's: `auto` is refused with `400 approval_requires_user` before
//! the cell is asked, whatever the mark, on a child run too, where only the
//! run's owner may answer. The cell's new `400`s pass on unchanged.
//!
//! The values are copies of Tamma 09d32ed1's contract examples (all made
//! up), not yet pinned in the shared fixture.

use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalStep};
use tamma_brain_protocol::{CLIENT_CAPABILITIES_HEADER, ENGINE_22_CELL_ERRORS};

use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// A client that declares `refusal_dispute`, and one that does not.
const WITH: &str = "optional_max_turns, refusal_dispute";
const WITHOUT: &str = "optional_max_turns";

const NEXT: &str = "/v1/workflows/next-step";
const RESPOND: &str = "/v1/workflows/respond";

fn step_refusal() -> Value {
    json!({"refusal_id": "rf-0123456789abcdef", "code": "red_tests_edited", "stage": "green",
           "step_seq": 4, "subject_sha256": B, "measured_seq": 10, "dispute_allowed": true})
}

fn verify_call() -> Value {
    json!({"type": "verify_refusal", "refusal_id": "rf-0123456789abcdef",
           "dispute_id": "dp-0123456789abcdef", "evidence_sha256": E})
}

fn measured_failure() -> Value {
    json!({"measured_seq": 11, "stage": "green", "tests_total": 9, "tests_failed": 2,
           "failed_checks": [], "red_tests_sha256": A, "change_sha256": C})
}

/// The cell's step at `stage`, with `edit` applied to its JSON.
fn cell_step(stage: &str, edit: impl FnOnce(&mut Value)) -> InternalCellDecision {
    let InternalCellDecision::Execute(s) = execute(stage) else {
        unreachable!()
    };
    let mut v = serde_json::to_value(s).expect("step");
    edit(&mut v);
    InternalCellDecision::Execute(serde_json::from_value::<InternalStep>(v).expect("step"))
}

fn with_refusal() -> InternalCellDecision {
    cell_step("green", |s| s["refusal"] = step_refusal())
}

fn with_verify_call() -> InternalCellDecision {
    cell_step("verify_refusal", |s| {
        s["role"] = json!("orchestrator");
        s["exact_calls"] = json!([verify_call()]);
    })
}

fn disputed_wait() -> Value {
    json!({"wait_id": "wait-green-1", "stage_id": "green", "kind": "escalation",
           "reason_code": "refusal_disputed", "question": "Sample question?",
           "options": [{"id": "refusal_agreed", "label": "The refusal is right: fix it", "orchestrator": true},
                       {"id": "real_bug", "label": "It is a bug: debug it", "orchestrator": true},
                       {"id": "refusal_wrong", "label": "The refusal is wrong", "orchestrator": true},
                       {"id": "unsettled", "label": "None of these: go on with my answer"},
                       {"id": "abort", "label": "Stop this work", "orchestrator": true}],
           "expires_at_ms": 0})
}

fn debug_wait() -> Value {
    json!({"wait_id": "wait-green-2", "stage_id": "green", "kind": "escalation",
           "reason_code": "needs_debug", "question": "Sample question?",
           "options": [{"id": "retry", "label": "Retry with the root cause"},
                       {"id": "abort", "label": "Stop the run"}],
           "measured_failure": measured_failure(), "expires_at_ms": 0})
}

fn wait(v: Value) -> InternalCellDecision {
    InternalCellDecision::AwaitHuman(serde_json::from_value::<InternalAwaitHuman>(v).expect("wait"))
}

async fn next_as(c: &Client<'_>, cur: &Cursor, r: Value, caps: Option<&str>) -> Resp {
    let body = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                      "stage_id": cur.stage, "receipt": r});
    match caps {
        Some(h) => {
            c.post_with_headers(NEXT, body, &[(CLIENT_CAPABILITIES_HEADER, h)])
                .await
        }
        None => c.post(NEXT, body).await,
    }
}

async fn respond_as(c: &Client<'_>, body: Value, caps: &str) -> Resp {
    c.post_with_headers(RESPOND, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

async fn started<'a>(t: &'a Topology, tenant: &str) -> (Client<'a>, Cursor) {
    let owner = t.h.client(tenant, &format!("{tenant}-seat")).await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    (owner, cur)
}

fn hold_back(r: &Resp) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
    assert!(
        r.body["message"]
            .as_str()
            .is_some_and(|m| m.contains("refusal_dispute")),
        "{}",
        r.body
    );
}

fn bad_request(r: &Resp, code: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(
        r.body["message"],
        format!("bad request: {code}"),
        "{}",
        r.body
    );
}

/// Next-step and respond pass the client's capabilities from its header,
/// as known: with `refusal_dispute` when it declares it, without it when
/// it stops (the cell then ends disputes), and none at all when it sends
/// no header (the cell keeps the start's).
#[tokio::test]
async fn next_step_and_respond_carry_the_clients_own_capabilities() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let last = |path: &str| t.desktop[0].hits_on(path).pop().expect("hit").body;
    for (i, (caps, want)) in [
        (
            Some(WITH),
            Some(json!(["optional_max_turns", "refusal_dispute"])),
        ),
        // Known ones only, in the gateway's order.
        (
            Some("refusal_dispute, sample_future_capability, optional_max_turns"),
            Some(json!(["optional_max_turns", "refusal_dispute"])),
        ),
        // It stops declaring it: the cell ends disputes.
        (Some(WITHOUT), Some(json!(["optional_max_turns"]))),
        // No header: the cell keeps the start's.
        (None, None),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started(&t, &format!("tenant-e22c{i}")).await;
        let r = next_as(&owner, &cur, receipt(&["plan"]), caps).await;
        assert_eq!(r.status, StatusCode::OK, "{i}: {}", r.body);
        assert_eq!(
            last(PATH_NEXT_STEP).get("capabilities"),
            want.as_ref(),
            "{i}"
        );
    }

    let (owner, cur) = started(&t, "tenant-e22cw").await;
    t.desktop[0].next_step_with(wait(disputed_wait()));
    // No header: the wait is held back, and kept.
    hold_back(&next_as(&owner, &cur, receipt(&["plan"]), None).await);
    let r = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "await_human", "{}", r.body);
    let answer = json!({"run_token": r.body["run_token"], "wait_id": "wait-green-1",
                        "choice": "refusal_agreed", "answered_by": "auto"});
    let a = respond_as(&owner, answer, WITH).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(
        last(PATH_RESPOND)["capabilities"],
        json!(["optional_max_turns", "refusal_dispute"])
    );
}

/// A step with a refusal or the `verify_refusal` call, a `refusal_disputed`
/// wait and a wait with a measured failure reach only a client that
/// declares `refusal_dispute`; to any other they are held back (`422`),
/// and the same request with the capability gets them unchanged.
#[tokio::test]
async fn engine_22_answers_are_held_back_from_a_client_without_the_capability() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, (decision, path, want)) in [
        (with_refusal(), "/decision/body/refusal", step_refusal()),
        (
            with_verify_call(),
            "/decision/body/exact_calls/0",
            verify_call(),
        ),
        (
            wait(disputed_wait()),
            "/decision/body/reason_code",
            json!("refusal_disputed"),
        ),
        (
            wait(debug_wait()),
            "/decision/body/measured_failure",
            measured_failure(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started(&t, &format!("tenant-e22h{i}")).await;
        t.desktop[0].next_step_with(decision);
        hold_back(&next_as(&owner, &cur, receipt(&["plan"]), Some(WITHOUT)).await);
        let got = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
        assert_eq!(got.status, StatusCode::OK, "{i}: {}", got.body);
        assert_eq!(got.body.pointer(path), Some(&want), "{i}: {}", got.body);
    }
}

/// A plain answer reads as before: none of the engine 22 keys.
#[tokio::test]
async fn without_engine_22_fields_the_wire_is_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22p").await;
    let r = next_as(&owner, &cur, receipt(&["plan"]), Some(WITHOUT)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    for k in ["refusal", "dispute", "verification", "measured"] {
        assert!(!raw.contains(k), "{k}: {raw}");
    }
}

fn engine_22_receipts() -> Vec<Value> {
    let mut out = Vec::new();
    let mut r = receipt(&["plan"]);
    r["refusal"] =
        json!({"code": "existing_tests_edited", "subject_sha256": B, "measured_seq": 10});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["dispute"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                          "claim_code": "tests_wrong", "evidence_sha256": E, "evidence_count": 2,
                          "reason_sha256": C});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["verification"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
        "verdict": "upheld", "facts": [{"code": "check_denied", "tool_state": "denied"}],
        "measured_seq": 11, "evidence_sha256": E,
        "allowed_outcomes": ["refusal_agreed", "real_bug", "unsettled"],
        "measured": {"tests_total": 9, "tests_failed": 2, "failed_checks": []}});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["coding"] = json!({"tests_total": 9, "measured_seq": 10});
    out.push(r);
    out
}

/// A receipt's engine 22 fields only from a client that declares
/// `refusal_dispute` on that request; refused before the cell is asked.
/// From one that does, they reach the cell unchanged. Out of the cell's
/// bounds they are `invalid_receipt`, also before the cell is asked.
#[tokio::test]
async fn engine_22_receipt_fields_need_the_capability() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, r) in engine_22_receipts().into_iter().enumerate() {
        let (owner, cur) = started(&t, &format!("tenant-e22r{i}")).await;
        let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
        for caps in [Some(WITHOUT), None] {
            bad_request(
                &next_as(&owner, &cur, r.clone(), caps).await,
                "refusal_dispute_not_declared",
            );
        }
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
        let ok = next_as(&owner, &cur, r.clone(), Some(WITH)).await;
        // `coding` belongs to desktop-coding: the rest of the receipt is
        // checked as before.
        if r.get("coding").is_some() {
            bad_request(&ok, "coding is only valid for desktop-coding");
            continue;
        }
        assert_eq!(ok.status, StatusCode::OK, "{i}: {}", ok.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
        for k in ["refusal", "dispute", "verification"] {
            assert_eq!(hit.body["receipt"].get(k), r.get(k), "{k}");
        }
    }

    let (owner, cur) = started(&t, "tenant-e22rb").await;
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for (key, value) in [
        (
            "refusal",
            json!({"code": "Not A Code", "subject_sha256": B}),
        ),
        (
            "dispute",
            json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                   "claim_code": "tests_wrong", "evidence_sha256": E, "evidence_count": 17}),
        ),
    ] {
        let mut r = receipt(&["plan"]);
        r[key] = value;
        bad_request(
            &next_as(&owner, &cur, r, Some(WITH)).await,
            "invalid_receipt",
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
}

fn debug_start(measured: Option<Value>) -> Value {
    let mut b = json!({"workflow_id": "desktop-debug", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "thread-e22", "origin": "chat"}});
    if let Some(m) = measured {
        b["measured_failure"] = m;
    }
    b
}

/// A start's measured failure only with `refusal_dispute`, and only in the
/// cell's shape; then it reaches the cell unchanged.
#[tokio::test]
async fn a_debug_start_carries_a_measured_failure_only_with_the_capability() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-e22s", "seat-e22s").await;
    let start = |caps: &'static str, m: Option<Value>| {
        let owner = &owner;
        async move {
            owner
                .post_with_headers(
                    "/v1/workflows/start",
                    debug_start(m),
                    &[(CLIENT_CAPABILITIES_HEADER, caps)],
                )
                .await
        }
    };
    let before = t.desktop[0].hits_on(PATH_START).len();
    bad_request(
        &start(WITHOUT, Some(measured_failure())).await,
        "refusal_dispute_not_declared",
    );
    let mut bad = measured_failure();
    bad["failed_checks"] = json!(["lint"]);
    bad_request(&start(WITH, Some(bad)).await, "no_measured_failure");
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), before);

    let ok = start(WITH, Some(measured_failure())).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(hit.body["measured_failure"], measured_failure());
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "refusal_dispute"])
    );

    // Without it, no key; and the gateway never adds the capability.
    let ok = start(WITHOUT, None).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(hit.body.get("measured_failure").is_none());
    assert_eq!(hit.body["capabilities"], json!(["optional_max_turns"]));
}

/// At a `refusal_disputed` wait, `abort` and `refusal_wrong` are the
/// person's: `auto` (or no `answered_by`) is refused before the cell is
/// asked, though both are marked. Other marked options stay automatic, the
/// cell judging the marks; the person may pick any. An `abort` elsewhere
/// is the existing floor's, unchanged.
#[tokio::test]
async fn a_disputed_refusals_person_only_options_refuse_auto() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22w").await;
    t.desktop[0].next_step_with(wait(disputed_wait()));
    let w = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.body);
    let token = w.body["run_token"].clone();
    let answer = |choice: &str, by: Option<&str>| {
        let mut a = json!({"run_token": token, "wait_id": "wait-green-1", "choice": choice});
        if let Some(b) = by {
            a["answered_by"] = json!(b);
        }
        a
    };
    let before = t.desktop[0].hits_on(PATH_RESPOND).len();
    for choice in ["abort", "refusal_wrong"] {
        for by in [Some("auto"), None] {
            bad_request(
                &respond_as(&owner, answer(choice, by), WITH).await,
                "approval_requires_user",
            );
        }
    }
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).len(),
        before,
        "not asked"
    );

    // The person may say the refusal was wrong.
    let ok = respond_as(&owner, answer("refusal_wrong", Some("user")), WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hit = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("respond");
    assert_eq!(hit.body["choice"], "refusal_wrong");
    assert_eq!(hit.body["answered_by"], "user");

    // Another marked option is the cell's to judge.
    let (owner, cur) = started(&t, "tenant-e22w2").await;
    t.desktop[0].next_step_with(wait(disputed_wait()));
    let w = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
    let a = json!({"run_token": w.body["run_token"], "wait_id": "wait-green-1",
                   "choice": "real_bug", "answered_by": "auto"});
    let ok = respond_as(&owner, a, WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).pop().expect("hit").body["answered_by"],
        "auto"
    );

    // Not a disputed refusal: `refusal_wrong` is just an option id.
    let (owner, cur) = started(&t, "tenant-e22w3").await;
    let mut other = disputed_wait();
    other["reason_code"] = json!("blocked");
    t.desktop[0].next_step_with(wait(other));
    let w = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
    let a = json!({"run_token": w.body["run_token"], "wait_id": "wait-green-1",
                   "choice": "refusal_wrong", "answered_by": "auto"});
    let ok = respond_as(&owner, a, WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

/// The mark is the token's: after the wait is answered the run moves on,
/// and a later wait that is not a disputed refusal does not keep it.
#[tokio::test]
async fn the_disputed_mark_lasts_only_while_the_wait_is_open() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22m").await;
    t.desktop[0].next_step_with(wait(disputed_wait()));
    let w = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
    let open = |tok: &Value| {
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(tok.as_str().expect("token"))
            .expect("claims")
    };
    assert!(open(&w.body["run_token"]).awaits_refusal_dispute);
    let mut later = disputed_wait();
    later["wait_id"] = json!("wait-green-3");
    later["reason_code"] = json!("blocked");
    t.desktop[0].respond_with(wait(later));
    let a = json!({"run_token": w.body["run_token"], "wait_id": "wait-green-1",
                   "choice": "unsettled", "answered_by": "user"});
    let next = respond_as(&owner, a, WITH).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    assert_eq!(next.body["decision"]["kind"], "await_human");
    assert!(!open(&next.body["run_token"]).awaits_refusal_dispute);
    let a = json!({"run_token": next.body["run_token"], "wait_id": "wait-green-3",
                   "choice": "abort", "answered_by": "user"});
    assert_eq!(respond_as(&owner, a, WITH).await.status, StatusCode::OK);
}

/// On a child run the wait is answered only by the run's owner (the token
/// is bound to the seat), and its person-only options refuse `auto` there
/// too.
#[tokio::test]
async fn on_a_child_run_only_the_owner_answers_a_disputed_refusal() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e22k", "seat-e22k", CellPool::Desktop)
            .await;
    let other =
        t.h.client_on("tenant-e22k", "seat-e22k-other", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (_, child) = child_of(&spawn);
    t.desktop[0].next_step_with(wait(disputed_wait()));
    let w = next_as(&owner, &child, receipt(&["test_report"]), Some(WITH)).await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.body);
    assert_eq!(
        w.body["decision"]["body"]["reason_code"],
        "refusal_disputed"
    );
    let answer = |by: &str| {
        json!({"run_token": w.body["run_token"], "wait_id": "wait-green-1",
               "choice": "abort", "answered_by": by})
    };
    let before = t.desktop[0].hits_on(PATH_RESPOND).len();
    let r = respond_as(&other, answer("user"), WITH).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    bad_request(
        &respond_as(&owner, answer("auto"), WITH).await,
        "approval_requires_user",
    );
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).len(),
        before,
        "not asked"
    );
    let ok = respond_as(&owner, answer("user"), WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

/// The cell's engine 22 answers reach the client unchanged.
#[tokio::test]
async fn the_cells_engine_22_errors_pass_on_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, code) in ENGINE_22_CELL_ERRORS.into_iter().enumerate() {
        let (owner, cur) = started(&t, &format!("tenant-e22e{i}")).await;
        t.desktop[0].fail_next_with_error(400, code);
        bad_request(
            &next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await,
            code,
        );
    }
}

/// A refusal, a check or a measured failure out of the cell's own bounds
/// is the cell's fault (`502`), never passed on.
#[tokio::test]
async fn a_cells_engine_22_fields_out_of_bounds_are_its_fault() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let mut bad_debug = debug_wait();
    bad_debug["measured_failure"]["tests_total"] = json!(10_001);
    for (i, decision) in [
        cell_step("green", |s| {
            s["refusal"] = step_refusal();
            s["refusal"]["refusal_id"] = json!("rf-XYZ");
        }),
        cell_step("green", |s| {
            s["refusal"] = step_refusal();
            s["refusal"]["code"] = json!("Not A Code");
        }),
        cell_step("verify_refusal", |s| {
            let mut c = verify_call();
            c["evidence_sha256"] = json!("short");
            s["exact_calls"] = json!([c]);
        }),
        wait(bad_debug),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started(&t, &format!("tenant-e22b{i}")).await;
        t.desktop[0].next_step_with(decision);
        let r = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{i}: {}", r.body);
    }
}
