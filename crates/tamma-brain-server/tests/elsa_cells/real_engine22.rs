//! Tamma engine 22 (#875, #877) on the real cells, for real_cell_contract:
//! a `desktop-debug` start from a measured failure, and the cell's own
//! refusals of engine 22 fields where they do not belong
//! (`unexpected_measured_failure`, `unexpected_dispute`,
//! `no_measured_failure`), each passed on unchanged; the gateway's own
//! refusals of a client that does not declare `refusal_dispute`, before the
//! cell is asked; and a `desktop-coding` run whose client stops declaring
//! it, which goes on (the cell switches disputes off). Made-up runs only.
//!
//! Prepared before engine 22 is frozen: no matrix entry pins a cell with it
//! yet, so these cases run only on cells whose source has it (run.sh).

use super::*;
use tamma_brain_protocol::{CAPABILITY_REFUSAL_DISPUTE, CLIENT_CAPABILITIES_HEADER};

const WITH: &str = "optional_max_turns, refusal_dispute";
const WITHOUT: &str = "optional_max_turns";
const START: &str = "/v1/workflows/start";

/// Cells with disputed refusals (Tamma #875, #877): run.sh reads it from
/// their source (`RefusalDispute = "refusal_dispute"`).
pub(super) fn refusal_dispute_found() -> bool {
    std::env::var("CELL_CONTRACT_REFUSAL_DISPUTE").is_ok_and(|v| v == "1")
}

fn measured_failure(tests_failed: u32) -> Value {
    json!({"measured_seq": 3, "stage": "green", "tests_total": 4, "tests_failed": tests_failed,
           "failed_checks": [], "red_tests_sha256": "a".repeat(64), "change_sha256": "c".repeat(64)})
}

fn start_body(workflow: &str, measured: Option<Value>) -> Value {
    let mut b = json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-refusal", "thread_id": format!("thread-{workflow}"),
                        "origin": "chat"}});
    if let Some(m) = measured {
        b["measured_failure"] = m;
    }
    b
}

async fn start_declaring(c: &Client<'_>, body: Value, caps: &str) -> Resp {
    c.post_with_headers(START, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

async fn next_declaring(c: &Client<'_>, cur: &Cursor, receipt: Value, caps: &str) -> Resp {
    c.post_with_headers(
        "/v1/workflows/next-step",
        json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
               "stage_id": cur.stage, "receipt": receipt}),
        &[(CLIENT_CAPABILITIES_HEADER, caps)],
    )
    .await
}

fn refused_with(check: &str, r: &Resp, code: &str) {
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "{check}: {}",
        shown(&r.body)
    );
    assert_eq!(
        r.body["message"],
        format!("bad request: {code}"),
        "{check}: {}",
        shown(&r.body)
    );
}

/// The engine 22 cases. `gateway`: this gateway takes `refusal_dispute`
/// from the header (gateway_check).
pub(super) async fn refusal_dispute_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Refusal dispute check";
    if !gateway {
        step_cases_not_checked(CHECK, "desktop-debug", CAPABILITY_REFUSAL_DISPUTE);
        return;
    }

    // A debug start from a measured failure: the cell takes it.
    let r = start_declaring(
        c,
        start_body("desktop-debug", Some(measured_failure(2))),
        WITH,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{CHECK}: {}", shown(&r.body));
    assert!(r.body["directive"]["stage_id"].is_string(), "{CHECK}");

    // The gateway's: without the capability, before the cell is asked.
    let r = start_declaring(
        c,
        start_body("desktop-debug", Some(measured_failure(2))),
        WITHOUT,
    )
    .await;
    refused_with(CHECK, &r, "refusal_dispute_not_declared");

    // The cell's: nothing failed; another workflow.
    let r = start_declaring(
        c,
        start_body("desktop-debug", Some(measured_failure(0))),
        WITH,
    )
    .await;
    refused_with(CHECK, &r, "no_measured_failure");
    let r = start_declaring(
        c,
        start_body("desktop-requirements", Some(measured_failure(2))),
        WITH,
    )
    .await;
    refused_with(CHECK, &r, "unexpected_measured_failure");

    // A dispute on a workflow other than desktop-coding is the cell's
    // `unexpected_dispute`; from a client without the capability the
    // gateway's refusal, before the cell is asked.
    let started = start_declaring(c, start_body("desktop-requirements", None), WITH).await;
    assert_eq!(
        started.status,
        StatusCode::OK,
        "{CHECK}: {}",
        shown(&started.body)
    );
    let cur = Cursor::from_start(&started);
    // The assess stage's own receipt (requirements_to_approval), with a
    // dispute.
    let mut r = json!({"status": "succeeded", "documents": [],
                       "requirements": {"verdict": "proceed", "cause_unknown": false}});
    r["dispute"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                          "claim_code": "tests_wrong", "evidence_sha256": "e".repeat(64),
                          "evidence_count": 1});
    refused_with(
        CHECK,
        &next_declaring(c, &cur, r.clone(), WITHOUT).await,
        "refusal_dispute_not_declared",
    );
    refused_with(
        CHECK,
        &next_declaring(c, &cur, r, WITH).await,
        "unexpected_dispute",
    );

    // A desktop-coding run whose client stops declaring it goes on: the
    // cell switches disputes off and answers with the next step.
    let started = start_declaring(c, start_body("desktop-coding", None), WITH).await;
    assert_eq!(
        started.status,
        StatusCode::OK,
        "{CHECK}: {}",
        shown(&started.body)
    );
    let cur = Cursor::from_start(&started);
    let first = coding_receipt(&cur.stage);
    let r = next_declaring(c, &cur, first, WITHOUT).await;
    assert_eq!(r.status, StatusCode::OK, "{CHECK}: {}", shown(&r.body));
    eprintln!(">>> {CHECK}: engine 22 cases passed");
}
