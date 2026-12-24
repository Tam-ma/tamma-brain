//! Tamma engine 22 on the pack engine (Lite). A pack never refuses a
//! change, so a receipt's `refusal`, `dispute`, `verification` or
//! `coding.measured_seq` is refused with the cell's `unexpected_dispute`,
//! and a start with a `measured_failure` with the cell's
//! `unexpected_measured_failure`; never taken silently. Out of their
//! bounds, any of them is `invalid_receipt` first, as the cell's bounds
//! come before the flow's. Made-up values only.

use serde_json::json;

use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn with(extra: serde_json::Value) -> StepReceipt {
    let mut v = serde_json::to_value(ok(&[DocumentKind::Plan])).expect("receipt");
    for (k, x) in extra.as_object().expect("object") {
        v[k] = x.clone();
    }
    serde_json::from_value(v).expect("receipt")
}

fn refused(e: &Engine, r: StepReceipt) -> String {
    let (run, _) = start_with(e, "sample-main", Some("v2"));
    let claims = e.open_bound(&auth(), &run.sealed, NOW + 1).expect("open");
    let req = NextStepRequest {
        run_token: run.sealed.clone(),
        step_seq: run.seq,
        stage_id: run.stage.clone(),
        receipt: r,
    };
    match e.advance(claims, &req, NOW + 1) {
        Err(CoreError::BadRequest(m)) => m,
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("taken"),
    }
}

#[test]
fn pack_runs_refuse_the_engine_22_receipt_fields_with_the_cells_code() {
    let e = engine();
    for extra in [
        json!({"refusal": {"code": "sample_refusal", "subject_sha256": A}}),
        json!({"dispute": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                           "claim_code": "sample_claim", "evidence_sha256": A, "evidence_count": 1}}),
        json!({"verification": {"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                                "verdict": "inconclusive", "facts": [], "measured_seq": 1,
                                "evidence_sha256": A, "allowed_outcomes": []}}),
        json!({"coding": {"measured_seq": 1}}),
    ] {
        assert_eq!(
            refused(&e, with(extra.clone())),
            "unexpected_dispute",
            "{extra}"
        );
    }
    // Out of bounds, the receipt is invalid before anything else.
    assert_eq!(
        refused(
            &e,
            with(json!({"refusal": {"code": "Sample Refusal", "subject_sha256": A}}))
        ),
        "invalid_receipt"
    );
    assert_eq!(
        refused(&e, with(json!({"coding": {"measured_seq": -1}}))),
        "invalid_receipt"
    );
}

#[test]
fn pack_runs_never_start_from_a_measured_failure() {
    let e = engine();
    let mut req = StartRunRequest {
        capabilities: Some(vec![
            tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into(),
            "refusal_dispute".into(),
        ]),
        run_context: None,
        workflow_id: "sample-main".into(),
        issue: issue(),
        client_request_id: None,
        protocol_version: Some("v2".into()),
        inputs: None,
        measured_failure: Some(
            serde_json::from_value(json!({"measured_seq": 1, "stage": "green",
                "tests_total": 3, "tests_failed": 1, "failed_checks": [], "red_tests_sha256": A}))
            .expect("measured failure"),
        ),
    };
    assert!(matches!(
        e.start_run(&auth(), &req, NOW),
        Err(CoreError::BadRequest(m)) if m == "unexpected_measured_failure"
    ));
    req.measured_failure = None;
    assert!(e.start_run(&auth(), &req, NOW).is_ok());
}
