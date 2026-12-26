//! Tamma engine 27 (#912, `temporary_error_retry`) on the real cells with
//! today's gateway: this gateway does NOT declare or forward
//! `temporary_error_retry` yet, so even if a client sends it in headers or
//! body, runs on engine 27 cells keep today's exact behaviour (no `wait_retry`
//! decision; ordinary failure route and 400 on temporary-error-only fields).
//!
//! Part of `real_cell_disputes` (real_engine22.rs). Made-up runs only.

use super::real_engine22::*;
use super::*;
use tamma_brain_protocol::{CLIENT_CAPABILITIES_HEADER, GATEWAY_CAPABILITIES_HEADER};

const TEMP_RETRY_CAP: &str = "temporary_error_retry";
const CAPS_WITH_UNKNOWN_TEMP_RETRY: &str =
    "optional_max_turns, read_only_steps, temporary_error_retry";

/// Cells with `temporary_error_retry` (Tamma #912, engine 27): run.sh reads it
/// from their source.
pub(super) fn engine_27_found() -> bool {
    required_or_found("ENGINE_27")
}

/// Today's gateway neither advertises nor forwards `temporary_error_retry`:
/// a reading-only flow (`look-first`) on engine 27 cells never enters
/// `wait_retry`, and `reason_code: "rate_limit"` is refused as an unknown
/// failure code just as on engine 25 cells.
pub(super) async fn old_clients_and_today_gateway_keep_behaviour_on_engine_27(c: &Client<'_>) {
    let body = json!({
        "workflow_id": "look-first",
        "issue": issue(),
        "protocol_version": "v2",
        "capabilities": ["optional_max_turns", "read_only_steps", TEMP_RETRY_CAP]
    });
    let start = c
        .post_with_headers(
            START,
            body,
            &[(CLIENT_CAPABILITIES_HEADER, CAPS_WITH_UNKNOWN_TEMP_RETRY)],
        )
        .await;
    assert_eq!(
        start.status,
        StatusCode::OK,
        "start look-first: {}",
        shown(&start.body)
    );
    let gw_caps = start
        .headers
        .get(GATEWAY_CAPABILITIES_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !gw_caps.split(',').any(|t| t.trim() == TEMP_RETRY_CAP),
        "{CHECK}: today's gateway must not advertise {TEMP_RETRY_CAP}: '{gw_caps}'"
    );

    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.stage, "inspect");

    // Sending a temporary-error-only reason_code is refused because the gateway
    // did not forward temporary_error_retry to the cell (old-client behaviour).
    let tagged_fail = json!({
        "status": "failed",
        "documents": [],
        "executed_role": "devops",
        "reason_code": "rate_limit"
    });
    let refused = next_declaring(c, &cur, tagged_fail, CAPS_WITH_UNKNOWN_TEMP_RETRY).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{CHECK}: rate_limit must be refused while temporary_error_retry is not negotiated: {}",
        shown(&refused.body)
    );

    // An ordinary failed receipt takes today's normal path (never wait_retry).
    let plain_fail = json!({
        "status": "failed",
        "documents": [],
        "executed_role": "devops"
    });
    let r = next_declaring(c, &cur, plain_fail, CAPS_WITH_UNKNOWN_TEMP_RETRY).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "plain fail on look-first: {}",
        shown(&r.body)
    );
    let kind = r.body["decision"]["kind"].as_str().unwrap_or("");
    assert_ne!(
        kind, "wait_retry",
        "{CHECK}: engine 27 cell must not return wait_retry without negotiated temporary_error_retry: {}",
        shown(&r.body)
    );
    if kind == "execute" || kind == "await_human" {
        let _ = cur.apply(&r);
        cancelled(c, CHECK, &cur).await;
    }
    eprintln!(
        ">>> {CHECK}: engine 27: today's gateway keeps old-client behaviour (decision={kind}, no wait_retry)"
    );
}
