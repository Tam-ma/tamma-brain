//! `desktop-debug` drops wait answer text, with one exception (Tamma #918):
//! choice `"retry"` carrying exactly `direction document sha256:<64 lowercase hex>`
//! crosses to the cell unchanged. Near misses and other local-answer workflows
//! stay dropped; `desktop-coding` and `desktop-issue-cycle` stay unchanged.

use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};

use super::*;

const START: &str = "/v1/workflows/start";
const RESPOND: &str = "/v1/workflows/respond";
const HEX64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn wait_with_retry(wait_id: &str) -> InternalCellDecision {
    InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: wait_id.into(),
        stage_id: "plan".into(),
        kind: HumanWaitKind::Escalation,
        reason_code: Some("retries_exhausted".into()),
        question: "How should we proceed?".into(),
        options: vec![
            WaitOption {
                id: "retry".into(),
                label: "Try again".into(),
                orchestrator: false,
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
    cell.next_step_with(wait_with_retry(wait_id));
    let step_receipt = if workflow_id == "desktop-triage" {
        json!({"status": "succeeded"})
    } else {
        receipt(&["plan"])
    };
    let (kind, paused) = cur.step(owner, step_receipt).await;
    assert_eq!(kind, "await_human", "{workflow_id}: {}", paused.body);
    cur
}

async fn respond_and_forwarded_answer(
    owner: &Client<'_>,
    cell: &MockCell,
    workflow_id: &str,
    wait_id: &str,
    choice: &str,
    answer: &str,
) -> Value {
    let cur = start_at_wait(owner, cell, workflow_id, wait_id).await;
    let before = cell.hits_on(PATH_RESPOND).len();
    let resp = owner
        .post(
            RESPOND,
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": choice,
                "answered_by": "user",
                "answer": answer,
            }),
        )
        .await;
    assert_eq!(
        resp.status,
        StatusCode::OK,
        "{workflow_id}/{choice}: {}",
        resp.body
    );
    let hits = cell.hits_on(PATH_RESPOND);
    assert_eq!(hits.len(), before + 1);
    hits.last().expect("respond hit").body["answer"].clone()
}

#[tokio::test]
async fn debug_retry_passes_exact_direction_document_hash_and_drops_near_misses() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-dbh-1", "seat-dbh-1", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];
    let exact = format!("direction document sha256:{HEX64}");

    // Exact form on desktop-debug + retry crosses unchanged.
    let fwd =
        respond_and_forwarded_answer(&owner, cell, "desktop-debug", "wait-exact", "retry", &exact)
            .await;
    assert_eq!(fwd, json!(exact));

    // Exact string with another choice is dropped.
    let fwd_abort =
        respond_and_forwarded_answer(&owner, cell, "desktop-debug", "wait-abort", "abort", &exact)
            .await;
    assert!(fwd_abort.is_null(), "abort must drop: {fwd_abort}");

    // Near misses on desktop-debug + retry are all dropped.
    let near_misses = [
        ("upper-prefix", format!("Direction document sha256:{HEX64}")),
        ("upper-algo", format!("direction document SHA256:{HEX64}")),
        (
            "upper-hex",
            format!("direction document sha256:{}", HEX64.to_ascii_uppercase()),
        ),
        (
            "leading-space",
            format!(" direction document sha256:{HEX64}"),
        ),
        (
            "trailing-space",
            format!("direction document sha256:{HEX64} "),
        ),
        (
            "trailing-nl",
            format!("direction document sha256:{HEX64}\n"),
        ),
        (
            "double-space",
            format!("direction  document sha256:{HEX64}"),
        ),
        ("space-colon", format!("direction document sha256: {HEX64}")),
        (
            "extra-prefix",
            format!("note: direction document sha256:{HEX64}"),
        ),
        (
            "extra-suffix",
            format!("direction document sha256:{HEX64} extra"),
        ),
        (
            "short-hex",
            format!("direction document sha256:{}", &HEX64[..63]),
        ),
        ("long-hex", format!("direction document sha256:{HEX64}0")),
        (
            "non-hex",
            format!("direction document sha256:{}g", &HEX64[..63]),
        ),
        ("free-text", "Look at auth.rs line 42".to_string()),
    ];
    for (tag, miss) in near_misses {
        let fwd = respond_and_forwarded_answer(
            &owner,
            cell,
            "desktop-debug",
            &format!("wait-{tag}"),
            "retry",
            &miss,
        )
        .await;
        assert!(fwd.is_null(), "near miss {tag} must be dropped, got {fwd}");
    }
}

#[tokio::test]
async fn coding_cycle_and_other_local_workflows_are_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-dbh-2", "seat-dbh-2", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];
    let exact = format!("direction document sha256:{HEX64}");

    // desktop-coding and desktop-issue-cycle keep forwarding ordinary answers.
    for wf in ["desktop-coding", "desktop-issue-cycle"] {
        let note = "Focus on the retry handler";
        let fwd_retry =
            respond_and_forwarded_answer(&owner, cell, wf, "wait-r", "retry", note).await;
        assert_eq!(fwd_retry, json!(note), "{wf} retry must keep answer");
        let fwd_abort =
            respond_and_forwarded_answer(&owner, cell, wf, "wait-a", "abort", note).await;
        assert_eq!(fwd_abort, json!(note), "{wf} abort must keep answer");
    }

    // Other workflows whose answers stay local still drop even the exact hash on retry.
    for wf in ["desktop-requirements", "desktop-triage"] {
        let fwd = respond_and_forwarded_answer(&owner, cell, wf, "wait-loc", "retry", &exact).await;
        assert!(
            fwd.is_null(),
            "{wf} must still drop exact hash on retry, got {fwd}"
        );
    }
}
