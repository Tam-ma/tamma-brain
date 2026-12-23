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
