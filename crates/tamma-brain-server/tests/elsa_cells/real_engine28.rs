//! Tamma engine >= 28 feature floor (moved in engine 29 / `release/engine-29`:
//! #933, #934, #935, #938, #939) on the real cells through the gateway:
//! - #934: verify step announces `accepts_checks_absent: ["build", "lint"]`;
//!   `checks_absent: ["lint"]` without `lint_passed` advances; without
//!   `checks_absent` it routes to `repair` (released app behaviour); unknown
//!   name returns `400 invalid_checks_absent` keeping the step open; a client
//!   that ignores the field works unchanged.
//! - #938: stage-level `action.outcome` is recorded (omitting `action_key`) on
//!   `desktop-issue-cycle`/`sync` when the receipt reports `action_outcome`.
//! - #935: `desktop-debug` with `settle_choices` advances from `settle`
//!   without votes to `settle_orchestrator` -> `review_settle_person`, where an
//!   automatic `accept` hands over to the person (same `wait_id`,
//!   `person_only: true`) and a person's `accept` advances to `fix`; without
//!   `settle_choices`, exhausting `settle` stays on `settle` with `step_failed`.
//!   This shows the handover as an app sees it. It does not single out #933 (which of the choices
//!   hand over): that rule is covered by the engine's own `AutomaticAnswersTests`.
//! - #939: `delivers_changes` in `/v1/workflows/catalog` and `/v1/workflows/start`
//!   is `true` for `desktop-issue-cycle`, `false` for `fix-and-check`, and
//!   `false` for `read-notes` (reading flow with `git_read`/`forge_read`/`web_fetch`).
//!
//! Part of `real_cell_disputes` (real_engine22.rs). Made-up runs only.

use super::real_engine22::*;
use super::*;
use tamma_brain_protocol::CAPABILITY_SETTLE_CHOICES;

const CAPS_SETTLE_CHOICES: &str = "optional_max_turns, settle_choices";
const DEBUG_MAX_ROUNDS: usize = 4;
const DEBUG_MAX_RETRIES: usize = 2;

/// Engine >= 28 feature floor (moved in engine 29): run.sh reads it from their source.
pub(super) fn engine_28_found() -> bool {
    required_or_found("ENGINE_28")
}

/// Drive a code `desktop-issue-cycle` run to its `verify` step (driving the
/// spawned `desktop-coding` child to completion and fanning in its proof) and
/// return `(cursor, verify_step_body)`.
async fn cycle_to_verify(c: &Client<'_>) -> (Cursor, Value) {
    let mut cur = started(c, "desktop-issue-cycle", NONE).await;
    assert_eq!(cur.stage, "plan");

    let (kind, body) = step_as(c, &mut cur, receipt_with_doc("plan"), NONE).await;
    assert_eq!(
        kind,
        "spawn_sub_workflows",
        "plan -> spawn_sub_workflows: {}",
        shown(&body)
    );
    assert_eq!(cur.stage, "implement");
    let children = body["children"]
        .as_array()
        .expect("spawn_sub_workflows must list children");
    assert_eq!(
        children.len(),
        1,
        "code desktop-issue-cycle spawns 1 desktop-coding child: {}",
        shown(&body)
    );

    let child = &children[0];
    let child_run_id = child["child_run_id"]
        .as_str()
        .expect("child_run_id")
        .to_string();
    assert_eq!(
        child["workflow_id"].as_str(),
        Some("desktop-coding"),
        "expected desktop-coding child: {}",
        shown(child)
    );
    let mut child_cur = Cursor {
        run_token: child["child_run_token"].clone(),
        step_seq: child["directive"]["step_seq"]
            .as_u64()
            .expect("child step_seq"),
        stage: child["directive"]["stage_id"]
            .as_str()
            .expect("child stage_id")
            .to_string(),
    };
    for (stage, seq, want) in [
        ("design", 1u32, "execute"),
        ("red", 2, "execute"),
        ("green", 3, "execute"),
        ("refactor", 4, "execute"),
        ("verify", 5, "execute"),
        ("self_review", 6, "complete"),
    ] {
        assert_eq!(
            child_cur.stage, stage,
            "desktop-coding child expected stage {stage}, got {}",
            child_cur.stage
        );
        let (ck, cb) = step_as(c, &mut child_cur, passing(stage, seq), NONE).await;
        assert_eq!(
            ck,
            want,
            "desktop-coding child after {stage}: {}",
            shown(&cb)
        );
    }

    let (kind, body) = step_as(
        c,
        &mut cur,
        json!({
            "status": "succeeded",
            "documents": [],
            "child_summaries": [{
                "child_run_id": child_run_id,
                "outcome": "completed",
                "completion_proof": child_cur.run_token,
            }]
        }),
        NONE,
    )
    .await;
    assert_eq!(
        kind,
        "execute",
        "implement fan-in -> verify: {}",
        shown(&body)
    );
    assert_eq!(cur.stage, "verify");
    (cur, body)
}

fn receipt_with_doc(kind: &str) -> Value {
    json!({
        "status": "succeeded",
        "documents": [{
            "kind": kind,
            "sha256": "a".repeat(64),
            "byte_len": 12,
            "summary": format!("{kind} done")
        }]
    })
}

/// #934 (`checks_absent` / `accepts_checks_absent`) and #938 (stage-level
/// `action.outcome` on `desktop-issue-cycle`/`sync`).
pub(super) async fn checks_absent_and_sync_outcome_on_real_cells(c: &Client<'_>) {
    // 1. Verify step announces accepts_checks_absent: ["build", "lint"].
    //    Unknown check -> 400 invalid_checks_absent (step stays open).
    //    Missing lint_passed WITHOUT checks_absent -> does not advance to sync (goes to repair).
    let (mut cur_a, verify_body) = cycle_to_verify(c).await;
    let announced: Vec<&str> = verify_body["accepts_checks_absent"]
        .as_array()
        .expect("verify step must announce accepts_checks_absent")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        announced,
        vec!["build", "lint"],
        "{CHECK}: engine 28 verify must announce accepts_checks_absent=[\"build\",\"lint\"]: {}",
        shown(&verify_body)
    );

    let bad = next_declaring(
        c,
        &cur_a,
        json!({
            "status": "succeeded",
            "tests_passed": true,
            "checks_absent": ["unknown_check"],
            "documents": []
        }),
        NONE,
    )
    .await;
    assert_eq!(
        bad.status,
        StatusCode::BAD_REQUEST,
        "{CHECK}: unknown checks_absent must return 400: {}",
        shown(&bad.body)
    );
    assert_eq!(
        bad.body["code"].as_str(),
        Some("bad_request"),
        "{CHECK}: unknown checks_absent must return code bad_request: {}",
        shown(&bad.body)
    );
    assert_eq!(
        bad.body["message"].as_str(),
        Some("bad request: invalid_checks_absent"),
        "{CHECK}: unknown checks_absent must surface cell code invalid_checks_absent: {}",
        shown(&bad.body)
    );

    // Step stayed open; omitting lint_passed without checks_absent must NOT advance to sync.
    let (kind, body) = step_as(
        c,
        &mut cur_a,
        json!({
            "status": "succeeded",
            "tests_passed": true,
            "documents": []
        }),
        NONE,
    )
    .await;
    assert_eq!(kind, "execute", "missing lint_passed: {}", shown(&body));
    assert_eq!(
        cur_a.stage, "repair",
        "{CHECK}: omitting lint_passed without checks_absent must route to repair, not sync"
    );
    cancelled(c, CHECK, &cur_a).await;

    // 2. With checks_absent: ["lint"] and no lint_passed -> advances to sync.
    //    Then at sync (#938): report action_outcome: "done" -> events record
    //    stage-level action.outcome under stage_id="sync" omitting action_key.
    let (mut cur_b, _) = cycle_to_verify(c).await;
    let (kind, body) = step_as(
        c,
        &mut cur_b,
        json!({
            "status": "succeeded",
            "tests_passed": true,
            "checks_absent": ["lint"],
            "documents": []
        }),
        NONE,
    )
    .await;
    assert_eq!(
        kind,
        "execute",
        "verify with checks_absent=[lint]: {}",
        shown(&body)
    );
    assert_eq!(
        cur_b.stage, "sync",
        "{CHECK}: verify with checks_absent=[\"lint\"] must advance to sync"
    );

    let (kind, body) = step_as(
        c,
        &mut cur_b,
        json!({
            "status": "succeeded",
            "documents": [],
            "action_outcome": "done"
        }),
        NONE,
    )
    .await;
    assert_eq!(kind, "execute", "sync -> review: {}", shown(&body));
    assert_eq!(cur_b.stage, "review");

    let ev_resp = c
        .post(
            "/v1/workflows/events",
            json!({"run_token": cur_b.run_token}),
        )
        .await;
    assert_eq!(
        ev_resp.status,
        StatusCode::OK,
        "{CHECK}: events after sync: {}",
        shown(&ev_resp.body)
    );
    let events = ev_resp.body["events"]
        .as_array()
        .expect("events array in /v1/workflows/events");
    let sync_outcomes: Vec<&Value> = events
        .iter()
        .filter(|e| {
            e["kind"].as_str() == Some("action.outcome") && e["stage_id"].as_str() == Some("sync")
        })
        .collect();
    assert_eq!(
        sync_outcomes.len(),
        1,
        "{CHECK}: expected 1 stage-level action.outcome event for sync: {}",
        shown(&ev_resp.body)
    );
    assert_eq!(
        sync_outcomes[0]["action_outcome"].as_str(),
        Some("done"),
        "{CHECK}: sync action.outcome must have action_outcome=done: {}",
        shown(sync_outcomes[0])
    );
    assert!(
        sync_outcomes[0].get("action_key").is_none() || sync_outcomes[0]["action_key"].is_null(),
        "{CHECK}: stage-level action.outcome on sync must omit action_key: {}",
        shown(sync_outcomes[0])
    );
    cancelled(c, CHECK, &cur_b).await;

    // 3. A client that ignores accepts_checks_absent (sends lint_passed: true without
    //    checks_absent) works unchanged.
    let (mut cur_c, _) = cycle_to_verify(c).await;
    let (kind, body) = step_as(
        c,
        &mut cur_c,
        json!({
            "status": "succeeded",
            "tests_passed": true,
            "lint_passed": true,
            "documents": []
        }),
        NONE,
    )
    .await;
    assert_eq!(
        kind,
        "execute",
        "verify ignoring accepts_checks_absent: {}",
        shown(&body)
    );
    assert_eq!(cur_c.stage, "sync");
    cancelled(c, CHECK, &cur_c).await;

    eprintln!(
        ">>> {CHECK}: engine 28 #934 (checks_absent) and #938 (sync stage-level action.outcome) passed"
    );
}

fn debug_doc(kind: &str, ch: char) -> Value {
    json!([{
        "kind": kind,
        "sha256": ch.to_string().repeat(64),
        "byte_len": 16
    }])
}

fn debug_ran(name: &str) -> Value {
    json!({"check": name, "status": "done", "commands": 1})
}

/// Walk `desktop-debug` from start to `settle` after exhausting root-cause
/// review rounds with an open minor finding.
async fn walk_debug_to_settle(c: &Client<'_>, caps: &str) -> Cursor {
    let mut cur = started(c, "desktop-debug", caps).await;
    assert_eq!(cur.stage, "intake");

    let (kind, _) = step_as(
        c,
        &mut cur,
        json!({
            "status": "succeeded",
            "documents": debug_doc("other", 'a'),
            "debug": {"verdict": "ready", "environment": "local"}
        }),
        caps,
    )
    .await;
    assert_eq!(kind, "execute");
    assert_eq!(cur.stage, "gather");

    let (kind, _) = step_as(
        c,
        &mut cur,
        json!({
            "status": "succeeded",
            "documents": debug_doc("other", 'b'),
            "debug": {
                "evidence": "enough",
                "checks": [
                    debug_ran("logs"),
                    debug_ran("data"),
                    debug_ran("config"),
                    debug_ran("changes"),
                    debug_ran("traces")
                ]
            }
        }),
        caps,
    )
    .await;
    assert_eq!(kind, "execute");
    assert_eq!(cur.stage, "reproduce");

    let (kind, _) = step_as(
        c,
        &mut cur,
        json!({
            "status": "succeeded",
            "documents": debug_doc("test_report", 'c'),
            "debug": {
                "reproduced": true,
                "checks": [{"check": "repro", "status": "failed", "commands": 1}]
            }
        }),
        caps,
    )
    .await;
    assert_eq!(kind, "execute");
    assert_eq!(cur.stage, "hypothesize");

    for round in 1..=DEBUG_MAX_ROUNDS {
        let hid = format!("h{round}");
        let (kind, _) = step_as(
            c,
            &mut cur,
            json!({
                "status": "succeeded",
                "documents": debug_doc("other", 'e'),
                "debug": {"hypotheses": [{"id": hid, "rank": 1}]}
            }),
            caps,
        )
        .await;
        assert_eq!(kind, "execute");
        assert_eq!(cur.stage, "experiment");

        let (kind, _) = step_as(
            c,
            &mut cur,
            json!({
                "status": "succeeded",
                "documents": debug_doc("other", 'f'),
                "debug": {
                    "results": [{"id": hid, "result": "confirmed", "predicted": true, "variables": 1}],
                    "instrumentation_added": false
                }
            }),
            caps,
        )
        .await;
        assert_eq!(kind, "execute");
        assert_eq!(cur.stage, "root_cause");

        let (kind, _) = step_as(
            c,
            &mut cur,
            json!({
                "status": "succeeded",
                "documents": debug_doc("summary", 'd'),
                "debug": {
                    "sections": [
                        "cause",
                        "evidence",
                        "ruled_out",
                        "blast_radius",
                        "instrumentation",
                        "observability_followups"
                    ]
                }
            }),
            caps,
        )
        .await;
        assert_eq!(kind, "execute");
        assert_eq!(cur.stage, "root_cause_review");

        let (kind, _) = step_as(
            c,
            &mut cur,
            json!({
                "status": "succeeded",
                "documents": [],
                "review_approved": false,
                "review_issues": [{"id": "rc1", "severity": "minor", "category": "style"}]
            }),
            caps,
        )
        .await;
        assert_eq!(kind, "execute");
    }
    assert_eq!(
        cur.stage, "settle",
        "{CHECK}: desktop-debug must enter settle after {DEBUG_MAX_ROUNDS} rejected review rounds"
    );
    cur
}

/// #935 (`settle_choices` on `desktop-debug`, with and without capability) and
/// the handover (automatic `accept` on open-findings settle hands over to the person;
/// person's `accept` is taken).
pub(super) async fn settle_choices_and_person_handover_on_real_cells(c: &Client<'_>) {
    // Ensure the gateway declares settle_choices.
    assert_eq!(CAPABILITY_SETTLE_CHOICES, "settle_choices");

    // 1. With settle_choices: exhausting settle without votes moves to
    //    settle_orchestrator -> review_settle_person.
    let mut with_cap = walk_debug_to_settle(c, CAPS_SETTLE_CHOICES).await;
    for _ in 0..=DEBUG_MAX_RETRIES {
        let (kind, _) = step_as(
            c,
            &mut with_cap,
            json!({"status": "succeeded", "documents": []}),
            CAPS_SETTLE_CHOICES,
        )
        .await;
        assert_eq!(kind, "execute");
    }
    assert_eq!(
        with_cap.stage, "settle_orchestrator",
        "{CHECK}: #935 settle_choices must advance to settle_orchestrator after exhausting settle without votes"
    );

    let (kind, wait) = step_as(
        c,
        &mut with_cap,
        json!({"status": "succeeded", "documents": []}),
        CAPS_SETTLE_CHOICES,
    )
    .await;
    assert_eq!(kind, "await_human", "settle_orchestrator: {}", shown(&wait));
    assert_eq!(wait["stage_id"].as_str(), Some("settle_orchestrator"));
    assert_eq!(wait["reason_code"].as_str(), Some("review_settle_person"));
    let opt_ids: Vec<&str> = wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|o| o["id"].as_str())
        .collect();
    assert_eq!(
        opt_ids,
        vec!["accept", "revise", "escalate"],
        "{CHECK}: #935 review_settle_person options: {}",
        shown(&wait)
    );

    // An automatic answer to accept open findings hands over to the person
    // (same wait_id, and a subsequent automatic answer is refused with
    // approval_requires_user; see AutomaticAnswers.cs:43-56).
    let (kind, handed) = answered(
        c,
        &mut with_cap,
        &wait,
        ("accept", Some("auto")),
        CAPS_SETTLE_CHOICES,
    )
    .await;
    assert_eq!(
        kind,
        "await_human",
        "{CHECK}: automatic accept on open findings must hand over to the person: {}",
        shown(&handed)
    );
    assert_eq!(
        handed["wait_id"], wait["wait_id"],
        "{CHECK}: handover must keep the same wait_id"
    );
    let second_auto = answer_as(
        c,
        &with_cap,
        &handed,
        ("accept", Some("auto")),
        CAPS_SETTLE_CHOICES,
    )
    .await;
    assert_eq!(
        second_auto.status,
        StatusCode::BAD_REQUEST,
        "{CHECK}: second automatic accept after handover must be refused: {}",
        shown(&second_auto.body)
    );
    assert_eq!(
        second_auto.body["message"].as_str(),
        Some("bad request: approval_requires_user"),
        "{CHECK}: second automatic accept after handover must report approval_requires_user: {}",
        shown(&second_auto.body)
    );

    // The person's answer IS taken and advances to fix.
    let (kind, next_body) = answered(
        c,
        &mut with_cap,
        &handed,
        ("accept", Some("user")),
        CAPS_SETTLE_CHOICES,
    )
    .await;
    assert_eq!(
        kind,
        "execute",
        "{CHECK}: person's accept must advance run: {}",
        shown(&next_body)
    );
    assert_eq!(with_cap.stage, "fix");
    cancelled(c, CHECK, &with_cap).await;

    // 2. Without settle_choices: exhausting settle without votes stays on settle
    //    with await_human reason_code=step_failed (unchanged behaviour).
    let mut without_cap = walk_debug_to_settle(c, NONE).await;
    let mut last_kind = String::new();
    let mut last_body = Value::Null;
    for _ in 0..=DEBUG_MAX_RETRIES {
        let (kind, body) = step_as(
            c,
            &mut without_cap,
            json!({"status": "succeeded", "documents": []}),
            NONE,
        )
        .await;
        last_kind = kind;
        last_body = body;
    }
    assert_eq!(
        last_kind,
        "await_human",
        "{CHECK}: without settle_choices, exhausting settle must await_human: {}",
        shown(&last_body)
    );
    assert_eq!(last_body["stage_id"].as_str(), Some("settle"));
    assert_eq!(last_body["reason_code"].as_str(), Some("step_failed"));
    cancelled(c, CHECK, &without_cap).await;

    eprintln!(
        ">>> {CHECK}: engine 28 #935 (settle_choices on/off) and the handover (auto accept -> person accept) passed"
    );
}

/// #939 (`delivers_changes` in catalog and start answer).
pub(super) async fn delivers_changes_on_real_cells(c: &Client<'_>) {
    let cat = c.catalog().await;
    assert_eq!(
        cat.status,
        StatusCode::OK,
        "{CHECK}: catalog: {}",
        shown(&cat.body)
    );
    let workflows = cat.body["workflows"]
        .as_array()
        .expect("workflows array in /v1/workflows/catalog");
    let catalog_delivers = |fid: &str| -> bool {
        let entry = workflows
            .iter()
            .find(|f| f["id"].as_str() == Some(fid))
            .unwrap_or_else(|| panic!("{CHECK}: {fid} missing from catalog"));
        entry["delivers_changes"]
            .as_bool()
            .unwrap_or_else(|| panic!("{CHECK}: {fid} missing bool delivers_changes in catalog"))
    };

    for (fid, want) in [
        ("desktop-issue-cycle", true),
        ("fix-and-check", false),
        ("read-notes", false),
    ] {
        assert_eq!(
            catalog_delivers(fid),
            want,
            "{CHECK}: #939 catalog delivers_changes for {fid} must be {want}"
        );
        let start = start_in_context(c, fid, None, NONE).await;
        assert_eq!(
            start.status,
            StatusCode::OK,
            "{CHECK}: start {fid}: {}",
            shown(&start.body)
        );
        assert_eq!(
            start.body["delivers_changes"].as_bool(),
            Some(want),
            "{CHECK}: #939 start delivers_changes for {fid} must be {want}: {}",
            shown(&start.body)
        );
        let cur = Cursor::from_start(&start);
        cancelled(c, CHECK, &cur).await;
    }

    eprintln!(
        ">>> {CHECK}: engine 28 #939 (delivers_changes: cycle=true, fix-and-check=false, read-notes=false) passed"
    );
}
