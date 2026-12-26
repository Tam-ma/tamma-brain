//! `desktop-debug` and `desktop-coding` direction-by-hash rules (Tamma #918):
//! - Automatic (`answered_by != user`) `retry` on `desktop-debug` or
//!   `desktop-coding` whose sanitised, trimmed answer starts with
//!   `direction document` (case-insensitive) but whose raw answer is not
//!   exactly `direction document sha256:<64 lowercase hex>` is rejected with
//!   `400 invalid_direction_answer` before calling the cell, leaving the run
//!   token open for the corrected retry.
//! - The exact marker reaches the cell unchanged on both workflows.
//! - Plain automatic text on `desktop-debug` is still dropped; plain text on
//!   `desktop-coding` still reaches the cell; a person's answers, empty
//!   retries, `desktop-issue-cycle`, and other local-answer workflows behave as
//!   before.

use tamma_brain_protocol::{
    internal::InternalAwaitHuman, HumanWaitKind, WaitOption, CELL_ERROR_INVALID_DIRECTION_ANSWER,
};

use super::*;

const START: &str = "/v1/workflows/start";
const RESPOND: &str = "/v1/workflows/respond";
const HEX64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A stuck-review wait whose `retry` option the Orchestrator may pick.
fn stuck_review_wait(wait_id: &str) -> InternalCellDecision {
    InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: wait_id.into(),
        stage_id: "settle_orchestrator".into(),
        kind: HumanWaitKind::Escalation,
        reason_code: Some("stuck".into()),
        question: "The review loop is stuck. How should we proceed?".into(),
        options: vec![
            WaitOption {
                id: "retry".into(),
                label: "Try again with direction".into(),
                orchestrator: true,
                approves: false,
                action_key: None,
            },
            WaitOption {
                id: "abort".into(),
                label: "Stop".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
        ],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    })
}

async fn start_at_wait(
    owner: &Client<'_>,
    cell: &MockCell,
    workflow_id: &str,
    wait_id: &str,
) -> Cursor {
    let start_body = if workflow_id == "desktop-triage" {
        json!({
            "workflow_id": workflow_id,
            "issue": issue(),
            "protocol_version": "v3",
            "capabilities": ["optional_max_turns"],
        })
    } else if workflow_id == "desktop-issue-cycle" {
        json!({
            "workflow_id": workflow_id,
            "issue": issue(),
            "protocol_version": "v2",
        })
    } else {
        json!({
            "workflow_id": workflow_id,
            "issue": issue(),
            "protocol_version": "v2",
            "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"},
        })
    };
    let started = owner.post(START, start_body).await;
    assert_eq!(
        started.status,
        StatusCode::OK,
        "start {workflow_id}: {}",
        started.body
    );
    let mut cur = Cursor::from_start(&started);
    cell.next_step_with(stuck_review_wait(wait_id));
    let step_receipt = if workflow_id == "desktop-triage" {
        json!({"status": "succeeded"})
    } else {
        receipt(&["plan"])
    };
    let (kind, paused) = cur.step(owner, step_receipt).await;
    assert_eq!(kind, "await_human", "{workflow_id}: {}", paused.body);
    cur
}

async fn respond_at(
    owner: &Client<'_>,
    cur: &Cursor,
    wait_id: &str,
    choice: &str,
    answered_by: Option<&str>,
    answer: Option<&str>,
) -> Resp {
    let mut body = json!({
        "run_token": cur.run_token,
        "wait_id": wait_id,
        "choice": choice,
    });
    if let Some(by) = answered_by {
        body["answered_by"] = json!(by);
    }
    if let Some(ans) = answer {
        body["answer"] = json!(ans);
    }
    owner.post(RESPOND, body).await
}

async fn respond_and_forwarded_answer(
    owner: &Client<'_>,
    cell: &MockCell,
    workflow_id: &str,
    wait_id: &str,
    choice: &str,
    answered_by: Option<&str>,
    answer: Option<&str>,
) -> Value {
    let cur = start_at_wait(owner, cell, workflow_id, wait_id).await;
    let before = cell.hits_on(PATH_RESPOND).len();
    let resp = respond_at(owner, &cur, wait_id, choice, answered_by, answer).await;
    assert_eq!(
        resp.status,
        StatusCode::OK,
        "{workflow_id}/{choice}/{answered_by:?}: {}",
        resp.body
    );
    let hits = cell.hits_on(PATH_RESPOND);
    assert_eq!(hits.len(), before + 1);
    hits.last().expect("respond hit").body["answer"].clone()
}

/// On both `desktop-debug` and `desktop-coding`, malformed automatic direction
/// markers on `retry` fail with `400 invalid_direction_answer` without calling
/// the cell (and without echoing the answer), and the corrected exact marker
/// then succeeds with the very same run token.
#[tokio::test]
async fn automatic_malformed_direction_marker_is_refused_and_corrected_retry_works() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-dbh-1", "seat-dbh-1", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];
    let exact = format!("direction document sha256:{HEX64}");
    let upper = HEX64.to_ascii_uppercase();
    let malformed = [
        ("upper-digest", format!("direction document sha256:{upper}")),
        ("upper-prefix", format!("Direction Document sha256:{HEX64}")),
        (
            "extra-text",
            format!("direction document sha256:{HEX64} extra"),
        ),
        (
            "trailing-cr",
            format!("direction document sha256:{HEX64}\r"),
        ),
        (
            "inner-zwsp",
            format!("direction\u{200B} document sha256:{HEX64}"),
        ),
        (
            "trailing-zwsp",
            format!("direction document sha256:{HEX64}\u{200B}"),
        ),
        (
            "leading-space",
            format!(" direction document sha256:{HEX64}"),
        ),
        (
            "short-hex",
            format!("direction document sha256:{}", &HEX64[..63]),
        ),
    ];

    for wf in ["desktop-debug", "desktop-coding"] {
        let wait_id = format!("wait-stuck-{wf}");
        let cur = start_at_wait(&owner, cell, wf, &wait_id).await;
        let before = cell.hits_on(PATH_RESPOND).len();

        // Both `answered_by: "auto"` and omitted `answered_by` are rejected.
        for (tag, bad) in &malformed {
            for by in [Some("auto"), None] {
                let r = respond_at(&owner, &cur, &wait_id, "retry", by, Some(bad)).await;
                assert_eq!(
                    r.status,
                    StatusCode::BAD_REQUEST,
                    "{wf}/{tag}/{by:?}: {}",
                    r.body
                );
                assert_eq!(r.body["code"], "bad_request", "{wf}/{tag}: {}", r.body);
                assert_eq!(
                    r.body["message"],
                    format!("bad request: {CELL_ERROR_INVALID_DIRECTION_ANSWER}"),
                    "{wf}/{tag}: {}",
                    r.body
                );
                let raw = String::from_utf8_lossy(&r.raw);
                assert!(!raw.contains(HEX64) && !raw.contains(&upper), "{raw}");
                assert_eq!(
                    cell.hits_on(PATH_RESPOND).len(),
                    before,
                    "{wf}/{tag} must not call cell"
                );
            }
        }

        // The cell reads the choice in any case, so the check does too. Then the
        // corrected exact marker with the SAME run token and request id -> 200
        // OK, and once more -> the same answer without a second cell call.
        let send = |choice: &'static str, answer: String| {
            owner.post(
                RESPOND,
                json!({
                    "run_token": cur.run_token,
                    "wait_id": wait_id,
                    "choice": choice,
                    "answered_by": "auto",
                    "answer": answer,
                    "client_request_id": format!("req-direction-{wf}"),
                }),
            )
        };
        let bad = send("RETRY", format!("{exact}\r")).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{wf}: {}", bad.body);
        assert_eq!(cell.hits_on(PATH_RESPOND).len(), before);
        let ok = send("retry", exact.clone()).await;
        assert_eq!(ok.status, StatusCode::OK, "{wf} corrected: {}", ok.body);
        let again = send("retry", exact.clone()).await;
        assert_eq!(
            again.status,
            StatusCode::OK,
            "{wf} repeated: {}",
            again.body
        );
        assert_eq!(again.body, ok.body, "{wf} repeated");
        let hits = cell.hits_on(PATH_RESPOND);
        assert_eq!(hits.len(), before + 1);
        assert_eq!(hits.last().expect("hit").body["answer"], json!(exact));
    }
}

/// Plain automatic text on `desktop-debug` is still dropped, empty retries keep
/// working, plain automatic text on `desktop-coding` still reaches the cell,
/// and a person's near misses behave as before.
#[tokio::test]
async fn plain_automatic_text_and_person_near_misses_behave_as_before() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-dbh-2", "seat-dbh-2", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];
    let exact = format!("direction document sha256:{HEX64}");
    let upper_marker = format!("direction document sha256:{}", HEX64.to_ascii_uppercase());
    let cr_marker = format!("direction document sha256:{HEX64}\r");
    let zwsp_marker = format!("direction document sha256:{HEX64}\u{200B}");
    let extra_marker = format!("direction document sha256:{HEX64} extra");

    // Plain automatic text on desktop-debug is dropped (never 400).
    let dbg_plain = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-debug",
        "wait-dbg-plain",
        "retry",
        Some("auto"),
        Some("Try checking auth.rs"),
    )
    .await;
    assert!(
        dbg_plain.is_null(),
        "plain auto text must drop: {dbg_plain}"
    );

    // Empty retry on both debug and coding still succeeds.
    for wf in ["desktop-debug", "desktop-coding"] {
        let empty = respond_and_forwarded_answer(
            &owner,
            cell,
            wf,
            &format!("wait-empty-{wf}"),
            "retry",
            Some("auto"),
            None,
        )
        .await;
        assert!(empty.is_null(), "{wf} empty retry: {empty}");
    }

    // Plain automatic text on desktop-coding still reaches the cell.
    let coding_plain = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-coding",
        "wait-coding-plain",
        "retry",
        Some("auto"),
        Some("Focus on the retry handler"),
    )
    .await;
    assert_eq!(coding_plain, json!("Focus on the retry handler"));

    // A person's exact marker on desktop-debug + retry crosses unchanged.
    let person_exact = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-debug",
        "wait-user-exact",
        "retry",
        Some("user"),
        Some(&exact),
    )
    .await;
    assert_eq!(person_exact, json!(exact));

    // A person's near misses on desktop-debug are still dropped (200 OK, not 400).
    for (tag, miss) in [
        ("upper", upper_marker.as_str()),
        ("cr", cr_marker.as_str()),
        ("zwsp", zwsp_marker.as_str()),
        ("extra", extra_marker.as_str()),
    ] {
        let fwd = respond_and_forwarded_answer(
            &owner,
            cell,
            "desktop-debug",
            &format!("wait-user-{tag}"),
            "retry",
            Some("user"),
            Some(miss),
        )
        .await;
        assert!(fwd.is_null(), "person near miss {tag} must drop: {fwd}");
    }

    // Exact marker on another choice (`abort`) on desktop-debug is dropped.
    let fwd_abort = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-debug",
        "wait-abort",
        "abort",
        Some("user"),
        Some(&exact),
    )
    .await;
    assert!(fwd_abort.is_null(), "abort must drop: {fwd_abort}");

    // A person's near miss on desktop-coding is not 400'd and still reaches the cell.
    let coding_user = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-coding",
        "wait-coding-user",
        "retry",
        Some("user"),
        Some(&upper_marker),
    )
    .await;
    assert_eq!(coding_user, json!(upper_marker));
}

/// `desktop-issue-cycle` and other local-answer workflows (`desktop-requirements`,
/// `desktop-triage`) are unchanged.
#[tokio::test]
async fn cycle_and_other_local_workflows_are_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-dbh-3", "seat-dbh-3", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];
    let exact = format!("direction document sha256:{HEX64}");
    let malformed = format!("direction document sha256:{}", HEX64.to_ascii_uppercase());

    // desktop-issue-cycle is unchanged even for an automatic malformed marker.
    let cycle_fwd = respond_and_forwarded_answer(
        &owner,
        cell,
        "desktop-issue-cycle",
        "wait-cycle",
        "retry",
        Some("auto"),
        Some(&malformed),
    )
    .await;
    assert_eq!(cycle_fwd, json!(malformed));

    // Other local-answer workflows still drop both exact and malformed markers.
    for wf in ["desktop-requirements", "desktop-triage"] {
        for (tag, by, ans) in [
            ("auto-exact", Some("auto"), exact.as_str()),
            ("auto-bad", Some("auto"), malformed.as_str()),
            ("user-exact", Some("user"), exact.as_str()),
        ] {
            let fwd = respond_and_forwarded_answer(
                &owner,
                cell,
                wf,
                &format!("wait-{wf}-{tag}"),
                "retry",
                by,
                Some(ans),
            )
            .await;
            assert!(
                fwd.is_null(),
                "{wf}/{tag} must still drop answer, got {fwd}"
            );
        }
    }
}
