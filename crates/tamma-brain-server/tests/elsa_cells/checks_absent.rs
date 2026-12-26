//! Gateway tests for `checks_absent` on receipts and `accepts_checks_absent` on steps.

use super::*;

fn verify_step(accepts: Option<Value>) -> Value {
    let mut step = json!({
        "stage_id": "verify",
        "role": "tester",
        "recommended_tier": "balanced",
        "brief": "Run the build, the tests and the linter.",
        "acceptance_checks": ["build passes", "tests pass", "lint passes"],
        "exact_calls": [
            {"type": "verify_gate", "gate_id": "verify", "required_checks": ["build", "test", "lint"]}
        ],
        "max_retries": 3
    });
    if let Some(v) = accepts {
        step["accepts_checks_absent"] = v;
    }
    step
}

#[tokio::test]
async fn accepts_checks_absent_reaches_client_unchanged_and_omits_empty() {
    const KEY: &str = "accepts_checks_absent";
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ca", "seat-ca", CellPool::Desktop)
            .await;

    let send = |step: Value| {
        let owner = &owner;
        let t = &t;
        async move {
            let start = owner.start_v2("single-issue-cycle").await;
            let cur = Cursor::from_start(&start);
            t.desktop[0].fail_next_with_body(
                200,
                cell_answer(&start.body, json!({"kind": "execute", "body": step})),
            );
            let r = owner
                .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
                .await;
            (cur, r)
        }
    };

    for list in [
        json!(["lint"]),
        json!(["build", "lint"]),
        json!(["build", "lint", "typecheck"]),
    ] {
        let (cur, r) = send(verify_step(Some(list.clone()))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["body"][KEY], list, "{}", r.body);
        let again = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert!(replayed(&again) && again.raw == r.raw);
    }

    // Left out or empty: no key on the client step.
    for step in [verify_step(None), verify_step(Some(json!([])))] {
        let (_, r) = send(step).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(r.body["decision"]["body"].get(KEY).is_none(), "{}", r.body);
    }

    // Closed set checked on the cell's step: unknown or invalid values are 502.
    for bad in [
        json!(["tests"]),
        json!(["test"]),
        json!(["unknown"]),
        json!([""]),
        json!("lint"),
        Value::Null,
    ] {
        let (_, r) = send(verify_step(Some(bad.clone()))).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{bad}: {}", r.body);
    }

    // First step on /start also carries accepts_checks_absent.
    let first = owner.start_v2("single-issue-cycle").await;
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(
            &first.body,
            json!({"kind": "execute", "body": verify_step(Some(json!(["build", "lint"])))}),
        ),
    );
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(
        started.body["directive"][KEY],
        json!(["build", "lint"]),
        "{}",
        started.body
    );
}

#[tokio::test]
async fn checks_absent_forwards_to_cell_unchanged_and_rejects_invalid_values() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-car", "seat-car", CellPool::Desktop)
            .await;

    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let before_calls = t.desktop[0].hit_count();

    // Invalid values return 400 with invalid_checks_absent without contacting the cell.
    for bad in [
        json!(["tests"]),
        json!(["test"]),
        json!(["lint", "tests"]),
        json!(["unknown"]),
        json!([""]),
        json!(["Lint"]),
        json!([null]),
    ] {
        let mut r = receipt(&["plan"]);
        r["checks_absent"] = bad.clone();
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{bad}: {}", resp.body);
        assert!(
            resp.body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("invalid_checks_absent"),
            "{bad}: {}",
            resp.body
        );
    }
    assert_eq!(
        t.desktop[0].hit_count(),
        before_calls,
        "invalid checks_absent must not reach the cell"
    );

    // Valid checks_absent (including duplicates) forwards unchanged to the cell.
    let mut good = receipt(&["plan"]);
    good["checks_absent"] = json!(["build", "lint", "lint"]);
    let resp = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, good)
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let forwarded = t.desktop[0].hits().pop().expect("forwarded call");
    assert_eq!(
        forwarded.body["receipt"]["checks_absent"],
        json!(["build", "lint", "lint"]),
        "{}",
        forwarded.body
    );

    // Older cell compatibility: empty or omitted checks_absent sends no checks_absent key.
    let start2 = owner.start_v2("single-issue-cycle").await;
    let cur2 = Cursor::from_start(&start2);
    let mut empty = receipt(&["plan"]);
    empty["checks_absent"] = json!([]);
    let resp2 = owner
        .next(&cur2.run_token, cur2.step_seq, &cur2.stage, empty)
        .await;
    assert_eq!(resp2.status, StatusCode::OK, "{}", resp2.body);
    let forwarded2 = t.desktop[0].hits().pop().expect("forwarded call");
    assert!(
        forwarded2.body["receipt"].get("checks_absent").is_none(),
        "{}",
        forwarded2.body
    );
}
