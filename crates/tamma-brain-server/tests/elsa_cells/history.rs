//! Tamma engine 20 (#869): a run whose saved events cannot be read. The
//! cell answers `/workflows/events` `200` with `history_incomplete: true`:
//! with no events until it replaces the unreadable list, then with a new
//! list that starts with a `run.history_incomplete` event. The gateway
//! passes the flag and the events on, on v2 and v1, with an empty list
//! too; without the flag the answer is as before. A cell older than #869
//! answers `500 events_unreadable`: the client gets an error. Made-up runs
//! only.

use super::*;

/// What a cell that set the old list aside answers: the new list, starting
/// with `run.history_incomplete`, numbered on from the last event that can
/// still be seen.
fn set_aside(cell: &MockCell, extra: &[Value]) {
    let mut events = vec![
        json!({"seq": 7, "at_ms": 1_000, "kind": "run.history_incomplete"}),
        json!({"seq": 8, "at_ms": 1_001, "kind": "stage.entered", "stage_id": "plan"}),
    ];
    events.extend_from_slice(extra);
    cell.fail_next_with_body(
        200,
        json!({
            "protocol_version": "v1", "run_id": "made-up", "workflow_version": "2.3.0",
            "events": events, "history_incomplete": true,
        }),
    );
}

async fn events(c: &Client<'_>, token: &Value) -> Resp {
    c.post(
        "/v1/workflows/events",
        json!({"run_token": token, "after_seq": 0}),
    )
    .await
}

#[tokio::test]
async fn history_incomplete_and_its_event_reach_a_v2_client() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-hi", "seat-hi").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    set_aside(&t.desktop[0], &[]);
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["history_incomplete"], json!(true), "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v2", "{}", r.body);
    let kinds: Vec<&str> = r.body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["run.history_incomplete", "stage.entered"]);
    assert_eq!(
        r.body["events"][0],
        json!({"seq": 7, "at_ms": 1_000, "kind": "run.history_incomplete"})
    );
}

/// v1 gets the flag and the event too: v1's filter drops only the
/// `run.context` events.
#[tokio::test]
async fn history_incomplete_and_its_event_reach_a_v1_client() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-h1", "seat-h1").await;
    let cur = Cursor::from_start(&owner.start("single-issue-cycle").await);
    set_aside(
        &t.desktop[0],
        &[json!({"seq": 9, "at_ms": 1_002, "kind": "run.context.updated"})],
    );
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1", "{}", r.body);
    assert_eq!(r.body["history_incomplete"], json!(true), "{}", r.body);
    let kinds: Vec<&str> = r.body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["run.history_incomplete", "stage.entered"]);
}

/// Before the cell replaces the unreadable list it answers `200` with no
/// events and the flag: the client gets both, on v2 and v1, never an error.
/// On v1 a list of only `run.context` events, filtered to empty, keeps the
/// flag too.
#[tokio::test]
async fn history_incomplete_with_no_events_reaches_the_client() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-he", "seat-he").await;
    let v2 = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let v1 = Cursor::from_start(&owner.start("single-issue-cycle").await);
    let only_context = [json!({"seq": 3, "at_ms": 1_000, "kind": "run.context.updated"})];
    for (what, token, version, events_sent) in [
        ("v2", &v2.run_token, "v2", &[][..]),
        ("v1", &v1.run_token, "v1", &[][..]),
        ("v1, context only", &v1.run_token, "v1", &only_context[..]),
    ] {
        t.desktop[0].fail_next_with_body(
            200,
            json!({"protocol_version": "v1", "run_id": "made-up", "workflow_version": "2.3.0",
                   "events": events_sent, "history_incomplete": true}),
        );
        let r = events(&owner, token).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        assert_eq!(r.body["protocol_version"], version, "{what}: {}", r.body);
        assert_eq!(
            r.body["history_incomplete"],
            json!(true),
            "{what}: {}",
            r.body
        );
        assert_eq!(r.body["events"], json!([]), "{what}: {}", r.body);
    }
}

/// A complete history has no `history_incomplete` key at all.
#[tokio::test]
async fn a_complete_history_has_no_flag() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-hc", "seat-hc").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("history_incomplete"), "{raw}");

    // A cell that says `false` is the same.
    t.desktop[0].fail_next_with_body(
        200,
        json!({"protocol_version": "v1", "run_id": "made-up", "workflow_version": "2.3.0",
               "events": [], "history_incomplete": false}),
    );
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("history_incomplete"), "{raw}");
}

/// Before #869 a cell that cannot read the events answers
/// `500 events_unreadable`: the client gets the gateway's upstream error
/// (`502 CELL.UPSTREAM_ERROR`), not a `200` with no events and no flag.
#[tokio::test]
async fn unreadable_events_are_an_error_never_an_empty_list() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-hu", "seat-hu").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].fail_next_with_error(500, "events_unreadable");
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR", "{}", r.body);
    assert!(r.body.get("events").is_none(), "{}", r.body);

    // The run goes on: the next read is answered as usual.
    let r = events(&owner, &cur.run_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}
