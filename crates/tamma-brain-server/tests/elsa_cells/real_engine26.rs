//! Tamma engine 26 (#909, `approval_changes`) on the real cells: "Change
//! something first" at an approval (`request_changes` -> `rework` step ->
//! `changed: false` asks again -> `approve`), refusal with `422
//! PROTOCOL.UPDATE_REQUIRED` and hidden wait in `/active` when a client omits
//! `approval_changes`, and rollback to engine 25 (`6ddd6c0f`) leaving an
//! opted-in run untouched (`409 needs_newer_cell`) until engine 26+ cells
//! return.
//!
//! Part of `real_cell_disputes` (real_engine22.rs). Made-up runs only.

use super::real_engine22::*;
use super::*;
use tamma_brain_protocol::{
    CAPABILITY_APPROVAL_CHANGES, CLIENT_CAPABILITIES_HEADER, GATEWAY_CAPABILITIES_HEADER,
};

const WITH: &str = "optional_max_turns, marked_answers, approval_changes";
const WITHOUT: &str = "optional_max_turns, marked_answers";

/// Cells with `approval_changes` (Tamma #909, engine 26): run.sh reads it from
/// their source.
pub(super) fn engine_26_found() -> bool {
    required_or_found("ENGINE_26")
}

async fn start_docs_cycle(c: &Client<'_>, title: &str, caps: &str) -> (Cursor, Resp) {
    let body = made_up_cycle(title, &[]);
    let r = c
        .post_with_headers(START, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "start {title}: {}",
        shown(&r.body)
    );
    (Cursor::from_start(&r), r)
}

async fn at_commit_approval(c: &Client<'_>, title: &str, caps: &str) -> (Cursor, Value) {
    let (mut cur, start_resp) = start_docs_cycle(c, title, caps).await;
    if std::env::var("REQUIRE_GATEWAY_APPROVAL_CHANGES").is_ok_and(|v| v == "1") {
        let gw_caps = start_resp
            .headers
            .get(GATEWAY_CAPABILITIES_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            gw_caps
                .split(',')
                .any(|t| t.trim() == CAPABILITY_APPROVAL_CHANGES),
            "{CHECK}: REQUIRE_GATEWAY_APPROVAL_CHANGES=1, but gateway header was '{gw_caps}'"
        );
    }
    let (kind, step) = step_as(c, &mut cur, receipt(&["plan"]), caps).await;
    assert_eq!(kind, "execute", "after plan: {}", shown(&step));
    assert_eq!(cur.stage, "implement", "after plan: {}", shown(&step));

    let needs_approval = json!({
        "status": "succeeded",
        "documents": [],
        "action_key": "commit",
        "action_outcome": "needs_approval"
    });
    let (kind, wait) = step_as(c, &mut cur, needs_approval, caps).await;
    assert_eq!(kind, "await_human", "commit approval: {}", shown(&wait));
    assert_eq!(wait["kind"], "action_approval", "{}", shown(&wait));
    assert_eq!(wait["purpose"], "approval", "{}", shown(&wait));
    assert_eq!(
        wait["reason_code"],
        "action_approval_required",
        "{}",
        shown(&wait)
    );
    assert_eq!(wait["action_key"], "commit", "{}", shown(&wait));
    let options = wait["options"].as_array().expect("options");
    let ids: Vec<&str> = options.iter().filter_map(|o| o["id"].as_str()).collect();
    assert_eq!(
        ids,
        vec!["approve", "request_changes", "deny"],
        "{CHECK}: engine 26 commit approval options: {}",
        shown(&wait)
    );
    let rc_opt = options
        .iter()
        .find(|o| o["id"] == "request_changes")
        .expect("request_changes option");
    assert_ne!(
        rc_opt.get("orchestrator"),
        Some(&json!(true)),
        "{CHECK}: request_changes must be person-only: {}",
        shown(&wait)
    );
    (cur, wait)
}

/// Real-cell round trip of engine 26 (`approval_changes`):
/// 1. Client with `approval_changes` reaches a commit approval offering `request_changes`.
/// 2. Client without `approval_changes` gets `422 PROTOCOL.UPDATE_REQUIRED` on respond/resume,
///    and `/active` hides the approval wait from it while showing it to the capable client.
/// 3. Person chooses `request_changes` -> `implement` step carries `rework`.
/// 4. Receipt with `changed: false` asks the person again with the unchanged note.
/// 5. Person approves -> `implement` re-emitted; run cancels cleanly.
pub(super) async fn approval_changes_on_real_cells(c: &Client<'_>) {
    let (mut cur, wait) = at_commit_approval(c, "Engine 26 rework", WITH).await;

    // Older client without approval_changes: /active hides wait, respond/resume get 422.
    let active_without = only_run(c, WITHOUT).await;
    assert!(
        active_without.get("wait").is_none() || active_without["wait"].is_null(),
        "{CHECK}: /active without approval_changes must hide wait: {}",
        shown(&active_without)
    );
    let active_with = only_run(c, WITH).await;
    assert_eq!(
        active_with["wait"]["wait_id"],
        wait["wait_id"],
        "{CHECK}: /active with approval_changes must show wait: {}",
        shown(&active_with)
    );

    let r = answer_as(c, &cur, &wait, ("request_changes", Some("user")), WITHOUT).await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&r.body)
    );
    assert_eq!(
        r.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&r.body)
    );

    let r = resumed_as(c, &cur, WITHOUT).await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&r.body)
    );
    assert_eq!(
        r.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&r.body)
    );

    // Capable client: request_changes -> rework step at implement.
    let (kind, rework_step) =
        answered(c, &mut cur, &wait, ("request_changes", Some("user")), WITH).await;
    assert_eq!(
        kind,
        "execute",
        "after request_changes: {}",
        shown(&rework_step)
    );
    assert_eq!(cur.stage, "implement", "{}", shown(&rework_step));
    assert_eq!(
        rework_step["rework"]["reason"],
        "changes_requested",
        "{}",
        shown(&rework_step)
    );
    assert_eq!(
        rework_step["rework"]["wait_id"],
        wait["wait_id"],
        "{}",
        shown(&rework_step)
    );

    // Rework reports changed: false -> person is told and asked the same approval again.
    let mut unchanged = receipt(&["patch"]);
    unchanged["action_outcome"] = json!("done");
    unchanged["changed"] = json!(false);
    let (kind, asked_again) = step_as(c, &mut cur, unchanged, WITH).await;
    assert_eq!(
        kind,
        "await_human",
        "after changed:false: {}",
        shown(&asked_again)
    );
    assert_ne!(
        asked_again["wait_id"],
        wait["wait_id"],
        "{CHECK}: unchanged rework must open a new wait_id: {}",
        shown(&asked_again)
    );
    let q = asked_again["question"].as_str().unwrap_or("");
    assert!(
        q.starts_with("The work came back without a change.")
            && q.contains("What was tried and why nothing changed"),
        "{CHECK}: unchanged rework must tell the person: {}",
        shown(&asked_again)
    );
    let ids: Vec<&str> = asked_again["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["approve", "request_changes", "deny"], "{ids:?}");

    // Person approves -> implement step re-emitted without rework; cancel cleanly.
    let (kind, approved) =
        answered(c, &mut cur, &asked_again, ("approve", Some("user")), WITH).await;
    assert_eq!(kind, "execute", "after approve: {}", shown(&approved));
    assert_eq!(cur.stage, "implement", "{}", shown(&approved));
    assert!(
        approved.get("rework").is_none() || approved["rework"].is_null(),
        "{CHECK}: approved implement step must not carry rework: {}",
        shown(&approved)
    );
    cancelled(c, CHECK, &cur).await;
    eprintln!(">>> {CHECK}: engine 26 (approval_changes) passed on real cells");
}

/// An opted-in engine-26 (`approval_changes`) run left across rollback to engine 25:
/// engine 25 cells must refuse every request (respond, resume, cancel) with
/// `409 needs_newer_cell` and leave it untouched; once engine 26+ cells return,
/// the run resumes and cancels cleanly.
pub(super) struct Engine26Left<'a> {
    seat: Client<'a>,
    cur: Cursor,
    wait: Value,
}

impl<'a> Engine26Left<'a> {
    pub(super) async fn leave(h: &'a Harness) -> Self {
        let seat = h
            .client_on("disputes", "e26-approval", CellPool::Desktop)
            .await;
        let (cur, wait) = at_commit_approval(&seat, "Engine 26 rollback", WITH).await;
        Self { seat, cur, wait }
    }

    pub(super) async fn on_rollback_cells(&self) {
        let list = after_swap(RB, "e26 seat's runs", || list_as(&self.seat, WITH)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let r = answer_as(
            &self.seat,
            &self.cur,
            &self.wait,
            ("request_changes", Some("user")),
            WITH,
        )
        .await;
        too_new("engine 26 approval_changes run", "answered", &r);
        let r = resumed_as(&self.seat, &self.cur, WITH).await;
        too_new("engine 26 approval_changes run", "resumed", &r);
        let r = cancel(&self.seat, &self.cur.run_token).await;
        too_new("engine 26 approval_changes run", "cancelled", &r);
    }

    pub(super) async fn on_new_cells_again(mut self) {
        let list = after_swap(RB, "e26 seat's runs", || list_as(&self.seat, WITH)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let (kind, step) = answered(
            &self.seat,
            &mut self.cur,
            &self.wait,
            ("request_changes", Some("user")),
            WITH,
        )
        .await;
        assert_eq!(kind, "execute", "{}", shown(&step));
        assert_eq!(
            step["rework"]["reason"],
            "changes_requested",
            "{}",
            shown(&step)
        );
        cancelled(&self.seat, RB, &self.cur).await;
        eprintln!(
            ">>> {RB}: engine 26: opted-in approval_changes run survived rollback and went on"
        );
    }
}
