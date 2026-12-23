//! A start the cell refuses with `503 flow_unavailable` (Tamma
//! `BrainCellBridgeService.FlowUnavailable`, reasons in
//! `Tamma.FlowStore.BrainFlowReasons`). A reason that says the cell holds
//! no valid version of the flow (`not_in_store`, `no_valid_version`) will
//! not pass on a retry: the client sees `409 WORKFLOW.NOT_AVAILABLE` with no
//! retry-after. Every other refusal may pass later and stays
//! `503 CELL.UNAVAILABLE` with its retry-after. The reason itself never
//! reaches the client.

use super::*;

/// The reason in each refusal, so a test can tell it never leaks.
fn leaks_reason(r: &Resp, reason: &str) -> bool {
    String::from_utf8_lossy(&r.raw).contains(reason)
}

#[tokio::test]
async fn a_flow_the_cell_has_no_version_of_is_not_available_without_retry() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c =
        t.h.client_on("tenant-fu", "seat-1", CellPool::Desktop)
            .await;
    for reason in ["not_in_store", "no_valid_version"] {
        t.desktop[0]
            .fail_next_with_body(503, json!({"error": "flow_unavailable", "reason": reason}));
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{reason}: {}", r.body);
        assert_eq!(
            r.body["code"], "WORKFLOW.NOT_AVAILABLE",
            "{reason}: {}",
            r.body
        );
        assert!(
            r.body.get("retry_after_ms").is_none(),
            "{reason}: {}",
            r.body
        );
        assert!(r.headers.get("retry-after").is_none(), "{reason}");
        assert!(!leaks_reason(&r, reason), "{reason}: {}", r.body);
        assert!(
            !leaks_reason(&r, "flow_unavailable"),
            "{reason}: {}",
            r.body
        );
    }
}

#[tokio::test]
async fn a_refusal_that_may_pass_stays_cell_unavailable_with_retry() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c =
        t.h.client_on("tenant-fr", "seat-1", CellPool::Desktop)
            .await;
    let cases: Vec<(&str, u16, Value)> = vec![
        (
            "store not checked yet",
            503,
            json!({"error": "flow_unavailable", "reason": "store_not_checked_yet"}),
        ),
        (
            "store unreachable",
            503,
            json!({"error": "flow_unavailable", "reason": "store_unreachable"}),
        ),
        (
            "cell error",
            503,
            json!({"error": "flow_unavailable", "reason": "cell_error"}),
        ),
        (
            "unknown reason",
            503,
            json!({"error": "flow_unavailable", "reason": "a_reason_from_later"}),
        ),
        (
            "reason not a string",
            503,
            json!({"error": "flow_unavailable", "reason": 7}),
        ),
        ("missing reason", 503, json!({"error": "flow_unavailable"})),
        // The mapped reason under another code is not this refusal.
        (
            "subflow unavailable",
            503,
            json!({"error": "subflow_unavailable", "reason": "not_in_store"}),
        ),
        (
            "other 503 code",
            503,
            json!({"error": "overloaded", "reason": "no_valid_version"}),
        ),
        ("plain 503", 503, Value::Null),
        (
            "502 with the mapped reason",
            502,
            json!({"error": "flow_unavailable", "reason": "not_in_store"}),
        ),
        (
            "504 with the mapped reason",
            504,
            json!({"error": "flow_unavailable", "reason": "no_valid_version"}),
        ),
        ("plain 502", 502, Value::Null),
    ];
    for (name, status, body) in cases {
        if body.is_null() {
            t.desktop[0].fail_next_with(status);
        } else {
            t.desktop[0].fail_next_with_body(status, body.clone());
        }
        let r = c.start("single-issue-cycle").await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{name}: {}",
            r.body
        );
        assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{name}: {}", r.body);
        assert!(
            r.body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
            "{name}: {}",
            r.body
        );
        assert!(r.headers.get("retry-after").is_some(), "{name}");
        if let Some(reason) = body.get("reason").and_then(Value::as_str) {
            assert!(!leaks_reason(&r, reason), "{name}: {}", r.body);
        }
    }
    // The cell is fine again afterwards: the next start runs.
    let ok = c.start("single-issue-cycle").await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

/// A start's body that does not parse, or is over the 4 KiB the gateway
/// reads, is the plain `503`, even if it begins as a mapped refusal.
#[tokio::test]
async fn an_unreadable_refusal_stays_cell_unavailable_with_retry() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c =
        t.h.client_on("tenant-fx", "seat-1", CellPool::Desktop)
            .await;
    let oversized = format!(
        r#"{{"error":"flow_unavailable","reason":"not_in_store","pad":"{}"}}"#,
        "x".repeat(5000)
    );
    for (name, text) in [
        (
            "unparsable",
            r#"{"error":"flow_unavailable","reason":"not_in_store""#.to_string(),
        ),
        ("over 4 KiB", oversized),
    ] {
        t.desktop[0].fail_next_with_text(503, text);
        let r = c.start("single-issue-cycle").await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{name}: {}",
            r.body
        );
        assert_eq!(r.body["code"], "CELL.UNAVAILABLE", "{name}: {}", r.body);
        assert!(
            r.body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
            "{name}: {}",
            r.body
        );
        assert!(!leaks_reason(&r, "not_in_store"), "{name}: {}", r.body);
    }
}

fn assert_retryable(r: &Resp, what: &str) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: {}",
        shown(&r.body)
    );
    assert_eq!(
        r.body["code"],
        "CELL.UNAVAILABLE",
        "{what}: {}",
        shown(&r.body)
    );
    assert!(
        r.body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
        "{what}: {}",
        shown(&r.body)
    );
    assert!(
        !leaks_reason(r, "not_in_store"),
        "{what}: {}",
        shown(&r.body)
    );
}

/// Only a start maps the refusal. On a step, an answer or a cancel of a run
/// that exists, the same `503` stays retryable, and a cancel is never taken
/// for the run having finished.
#[tokio::test]
async fn a_refusal_on_a_later_call_stays_cell_unavailable_with_retry() {
    let refusal = || json!({"error": "flow_unavailable", "reason": "not_in_store"});
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-fl", "seat-1", CellPool::Desktop)
            .await;

    // next-step
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(503, refusal());
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_retryable(&r, "next-step");

    // respond, at a person's wait
    let wait = at_a_wait(&t, &owner).await;
    t.desktop[0].fail_next_with_body(503, refusal());
    let r = owner
        .respond(json!({"run_token": wait.run_token, "wait_id": "wait-1", "choice": "go"}))
        .await;
    assert_retryable(&r, "respond");

    // cancel: retryable, and the run is still open, so a second cancel ends it.
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    t.desktop[0].fail_next_with_body(503, refusal());
    let r = cancel(&owner, &cur.run_token).await;
    assert_retryable(&r, "cancel");
    assert_ne!(r.body["code"], "instance_finished", "{}", shown(&r.body));
    let ended = cancel(&owner, &cur.run_token).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", shown(&ended.body));
    assert_eq!(
        ended.body["decision"]["kind"],
        "halt",
        "{}",
        shown(&ended.body)
    );
}
