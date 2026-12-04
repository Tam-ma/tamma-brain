//! Owner-made test seats (`test_seat: true` in the seat token, used by
//! benchmarks): a stricter rate limit, marked audit events, and analytics
//! that keep their runs apart from customers'.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use tamma_brain_core::limits::RateConfig;
use tamma_brain_protocol::admin::AdminAnalyticsResponse;

async fn audit_events(h: &Harness, at_least: usize) -> Vec<tamma_brain_core::store::AuditEvent> {
    // The flusher runs every 250 ms.
    let mut events = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        events = h.audit.events();
        if events.len() >= at_least {
            break;
        }
    }
    events
}

#[tokio::test]
async fn a_test_seats_events_are_marked_and_a_customers_are_not() {
    let h = Harness::new();
    let bench = h.test_seat_client("tenant-bench", "seat-bench").await;
    let customer = h.client("tenant-a", "seat-1").await;
    assert_eq!(bench.start("issue-to-pr").await.status, StatusCode::OK);
    assert_eq!(customer.start("issue-to-pr").await.status, StatusCode::OK);

    let events = audit_events(&h, 4).await;
    assert!(events.len() >= 4, "two registrations + two starts");
    for e in &events {
        assert_eq!(e.test_seat, e.tenant_id == "tenant-bench", "{e:?}");
    }
    let dump = serde_json::to_string(&events).expect("json");
    // Marked on the wire only when true.
    assert_eq!(dump.matches("\"test_seat\":true").count(), 2, "{dump}");
    assert!(!dump.contains("\"test_seat\":false"));
}

#[tokio::test]
async fn analytics_count_a_test_seats_runs_apart_from_customers() {
    let h = Harness::new();
    let bench = h.test_seat_client("tenant-bench", "seat-bench").await;
    let customer = h.client("tenant-a", "seat-1").await;
    assert_eq!(bench.start("issue-to-pr").await.status, StatusCode::OK);
    assert_eq!(bench.start("issue-to-pr").await.status, StatusCode::OK);
    assert_eq!(customer.start("issue-to-pr").await.status, StatusCode::OK);

    let resp = h.admin(Method::GET, "/v1/admin/analytics", None).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let snap: AdminAnalyticsResponse = serde_json::from_value(resp.body).expect("analytics");
    assert_eq!(snap.totals.runs_started, 1, "customers only");
    assert_eq!(snap.totals.test_seat_runs_started, 2);
}

#[tokio::test]
async fn a_test_seat_hits_its_own_smaller_budget_and_a_customer_does_not() {
    let h = Harness::with(Options {
        test_seat_rate: RateConfig {
            burst: 3,
            per_second: 0.001,
        },
        ..Options::default()
    });
    // Registration spends one token of the test bucket.
    let bench = h.test_seat_client("tenant-bench", "seat-bench").await;
    let customer = h.client("tenant-a", "seat-1").await;

    assert_eq!(bench.start("issue-to-pr").await.status, StatusCode::OK);
    assert_eq!(bench.start("issue-to-pr").await.status, StatusCode::OK);
    let limited = bench.start("issue-to-pr").await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.body
    );

    for _ in 0..5 {
        assert_eq!(customer.start("issue-to-pr").await.status, StatusCode::OK);
    }

    let resp = h.admin(Method::GET, "/v1/admin/analytics", None).await;
    let snap: AdminAnalyticsResponse = serde_json::from_value(resp.body).expect("analytics");
    assert_eq!(snap.totals.test_seat_rate_limited, 1);
    assert_eq!(snap.totals.rate_limited, 0);
}

#[tokio::test]
async fn a_seat_token_without_the_claim_is_not_a_test_seat() {
    let h = Harness::new();
    let bearer = h.bearer_for(
        "tenant-a",
        "seat-1",
        tamma_brain_protocol::SeatTier::Pro,
        true,
    );
    let claims = h
        .state
        .auth
        .seats
        .verify(&bearer, h.now())
        .expect("verifies");
    assert!(!claims.test_seat);
    let payload = bearer.split('.').nth(1).expect("payload");
    let raw = tamma_brain_core::util::b64d(payload).expect("b64");
    assert!(!String::from_utf8_lossy(&raw).contains("test_seat"));

    let bearer = h.test_seat_bearer(
        "tenant-b",
        "seat-2",
        tamma_brain_protocol::SeatTier::Free,
        false,
    );
    assert!(
        h.state
            .auth
            .seats
            .verify(&bearer, h.now())
            .expect("verifies")
            .test_seat
    );
}
