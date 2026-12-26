//! Tamma engine 22 (#877, #878, #880, #887 at b1bd00b5): a disputed refusal
//! of `desktop-coding` and the flows it can start, against the stand-in
//! cell.
//!
//! The capabilities `refusal_dispute` and `refusal_flows` are the client's
//! own: passed on from each request (start, next-step, respond), never
//! added, never kept in the token. A cell ends a run's disputes when its
//! client stops declaring them, so a request without them says so to the
//! cell (an empty list, not a missing one). What the cell sends about a
//! dispute reaches only a client that declares its capability (`422`
//! otherwise); what a client sends is passed on in any case, and judged by
//! the cell. The person-only options of the `refusal_disputed` wait are the
//! cell's to enforce: its `400`s pass on unchanged.
//!
//! The values are those of the contract file's engine 22 examples.

use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalStep};
use tamma_brain_protocol::{CLIENT_CAPABILITIES_HEADER, ENGINE_22_CELL_ERRORS};

use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// A client that declares `refusal_dispute`, one that also declares
/// `refusal_flows`, and one that declares neither.
const WITH: &str = "optional_max_turns, refusal_dispute";
const FLOWS: &str = "optional_max_turns, refusal_dispute, refusal_flows";
const WITHOUT: &str = "optional_max_turns";

const NEXT: &str = "/v1/workflows/next-step";
const RESPOND: &str = "/v1/workflows/respond";

fn step_refusal() -> Value {
    json!({"refusal_id": "rf-0123456789abcdef", "code": "red_tests_edited", "stage": "green",
           "step_seq": 4, "subject_sha256": B, "measured_seq": 10, "dispute_allowed": true})
}

fn verify_call() -> Value {
    json!({"type": "verify_refusal", "refusal_id": "rf-0123456789abcdef",
           "dispute_id": "dp-0123456789abcdef", "evidence_sha256": E})
}

fn measured_failure() -> Value {
    json!({"measured_seq": 11, "stage": "green", "tests_total": 9, "tests_failed": 2,
           "failed_checks": [], "red_tests_sha256": A, "change_sha256": C})
}

/// The cell's step at `stage`, with `edit` applied to its JSON.
fn cell_step(stage: &str, edit: impl FnOnce(&mut Value)) -> InternalCellDecision {
    let InternalCellDecision::Execute(s) = execute(stage) else {
        unreachable!()
    };
    let mut v = serde_json::to_value(s).expect("step");
    edit(&mut v);
    InternalCellDecision::Execute(serde_json::from_value::<InternalStep>(v).expect("step"))
}

fn with_refusal() -> InternalCellDecision {
    cell_step("green", |s| s["refusal"] = step_refusal())
}

fn with_verify_call() -> InternalCellDecision {
    cell_step("verify_refusal", |s| {
        s["role"] = json!("orchestrator");
        s["exact_calls"] = json!([verify_call()]);
    })
}

fn disputed_wait() -> Value {
    json!({"wait_id": "wait-green-1", "stage_id": "green", "kind": "escalation",
           "reason_code": "refusal_disputed", "question": "Sample question?",
           "options": [{"id": "refusal_agreed", "label": "The refusal is right: fix it", "orchestrator": true},
                       {"id": "real_bug", "label": "It is a bug: debug it", "orchestrator": true},
                       {"id": "refusal_wrong", "label": "The refusal is wrong", "orchestrator": true},
                       {"id": "unsettled", "label": "None of these: go on with my answer"},
                       {"id": "abort", "label": "Stop this work", "orchestrator": true}],
           "expires_at_ms": 0})
}

/// The same wait for another reason: no part of a dispute.
fn open_wait() -> Value {
    let mut w = disputed_wait();
    w["reason_code"] = json!("blocked");
    w
}

fn debug_wait() -> Value {
    json!({"wait_id": "wait-green-2", "stage_id": "green", "kind": "escalation",
           "reason_code": "needs_debug", "question": "Sample question?",
           "options": [{"id": "retry", "label": "Retry with the root cause"},
                       {"id": "abort", "label": "Stop the run"}],
           "measured_failure": measured_failure(), "expires_at_ms": 0})
}

fn wait(v: Value) -> InternalCellDecision {
    InternalCellDecision::AwaitHuman(serde_json::from_value::<InternalAwaitHuman>(v).expect("wait"))
}

async fn next_as(c: &Client<'_>, cur: &Cursor, r: Value, caps: Option<&str>) -> Resp {
    let body = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                      "stage_id": cur.stage, "receipt": r});
    match caps {
        Some(h) => {
            c.post_with_headers(NEXT, body, &[(CLIENT_CAPABILITIES_HEADER, h)])
                .await
        }
        None => c.post(NEXT, body).await,
    }
}

async fn respond_as(c: &Client<'_>, body: Value, caps: &str) -> Resp {
    c.post_with_headers(RESPOND, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

/// A `desktop-coding` run at its first step, started as a client with
/// `caps` starts one.
async fn started_as<'a>(t: &'a Topology, tenant: &str, caps: &str) -> (Client<'a>, Cursor) {
    let owner =
        t.h.client_on(tenant, &format!("{tenant}-seat"), CellPool::Desktop)
            .await;
    let start = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2",
                   "run_context": {"device_id": "dev-1", "thread_id": tenant, "origin": "chat"}}),
            &[(CLIENT_CAPABILITIES_HEADER, caps)],
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    (owner, cur)
}

async fn started<'a>(t: &'a Topology, tenant: &str) -> (Client<'a>, Cursor) {
    started_as(t, tenant, WITH).await
}

/// The run of `cur`, moved on by the cell to `decision`: the answer, and
/// the cursor on it.
async fn moved_to(
    t: &Topology,
    c: &Client<'_>,
    cur: &Cursor,
    decision: InternalCellDecision,
) -> (Cursor, Resp) {
    t.desktop[0].next_step_with(decision);
    let r = next_as(c, cur, receipt(&["plan"]), Some(FLOWS)).await;
    let mut at = Cursor {
        run_token: cur.run_token.clone(),
        step_seq: cur.step_seq,
        stage: cur.stage.clone(),
    };
    at.apply(&r);
    (at, r)
}

fn answer(token: &Value, wait_id: &str, choice: &str, by: Option<&str>) -> Value {
    let mut a = json!({"run_token": token, "wait_id": wait_id, "choice": choice});
    if let Some(b) = by {
        a["answered_by"] = json!(b);
    }
    a
}

fn resume(token: &Value) -> Value {
    json!({"run_token": token, "resume_state": "interrupted"})
}

fn last(t: &Topology, path: &str) -> Value {
    t.desktop[0].hits_on(path).pop().expect("hit").body
}

/// The flow a disputed refusal starts, as the cell answers it.
fn flow_spawn(workflow_id: &str, inputs: Value) -> InternalCellDecision {
    let mut v = serde_json::to_value(execute("ask")).expect("step");
    let step = v["body"].take();
    serde_json::from_value(json!({"kind": "spawn_sub_workflows", "body": {
        "stage_id": "refusal_flow", "await_all": true,
        "children": [{"elsa_instance_id": "flow-made-up-1", "bookmark_token": "flow-bookmark-1",
                      "workflow_id": workflow_id, "role": "orchestrator", "step": step,
                      "inputs": inputs}],
        "child_states": [{"child_run_id": "flow-made-up-1", "state": "running"}]}}))
    .expect("spawn")
}

fn tool_inputs() -> Value {
    json!({"needed_for": "green", "missing_code": "exit_127", "from_run_id": "run-made-up-1"})
}

fn hold_back(r: &Resp) {
    held_back(r, "refusal_dispute");
}

/// Held back from a client that lacks `capability`.
fn held_back(r: &Resp, capability: &str) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
    assert!(
        r.body["message"]
            .as_str()
            .is_some_and(|m| m.contains(capability)),
        "{}",
        r.body
    );
}

fn bad_request(r: &Resp, code: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(
        r.body["message"],
        format!("bad request: {code}"),
        "{}",
        r.body
    );
}

/// Start, next-step and respond pass on what the request itself declares:
/// known ones, in the gateway's order, and an empty list when it declares
/// none. The run's own sealed ones or those of its start are never added.
#[tokio::test]
async fn every_request_carries_the_clients_own_capabilities() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, (caps, want)) in [
        (Some(WITH), json!(["optional_max_turns", "refusal_dispute"])),
        (
            Some("refusal_flows, refusal_dispute, sample_future_capability, optional_max_turns"),
            json!(["optional_max_turns", "refusal_dispute", "refusal_flows"]),
        ),
        // Separate: one never brings the other.
        (Some("refusal_flows"), json!(["refusal_flows"])),
        // It stops declaring them: the cell ends disputes.
        (Some(WITHOUT), json!(["optional_max_turns"])),
        // None at all is an empty list: a missing one would keep them.
        (None, json!([])),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started_as(&t, &format!("tenant-e22c{i}"), FLOWS).await;
        assert_eq!(
            last(&t, PATH_START)["capabilities"],
            json!(["optional_max_turns", "refusal_dispute", "refusal_flows"])
        );
        t.desktop[0].next_step_with(wait(open_wait()));
        let r = next_as(&owner, &cur, receipt(&["plan"]), caps).await;
        assert_eq!(r.status, StatusCode::OK, "{i}: {}", r.body);
        assert_eq!(last(&t, PATH_NEXT_STEP)["capabilities"], want, "{i}");
        let a = answer(
            &r.body["run_token"],
            "wait-green-1",
            "unsettled",
            Some("user"),
        );
        let r = match caps {
            Some(c) => respond_as(&owner, a, c).await,
            None => owner.post(RESPOND, a).await,
        };
        assert_eq!(r.status, StatusCode::OK, "{i}: {}", r.body);
        assert_eq!(last(&t, PATH_RESPOND)["capabilities"], want, "{i}");
    }

    let (_, _) = started_as(&t, "tenant-e22cs", WITHOUT).await;
    assert_eq!(
        last(&t, PATH_START)["capabilities"],
        json!(["optional_max_turns"])
    );
}

/// Where the cell would move another run than the asking one, the gateway
/// says nothing about capabilities, and the cell keeps what it has: a child
/// run that is not a coding run (a flow a refusal started, whose request
/// would cancel it), and a resume of a run that waits for children.
#[tokio::test]
async fn a_request_that_would_move_another_run_carries_none() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-e22n", "seat-e22n", CellPool::Desktop)
            .await;
    let mut parent = Cursor::from_start(&owner.start_v2("nested-fanout").await);
    let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (_, child) = child_of(&spawn);
    let r = next_as(&owner, &child, receipt(&["plan"]), Some(WITHOUT)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(last(&t, PATH_NEXT_STEP).get("capabilities").is_none());

    // The coding child of this one speaks for itself; its parent does not.
    let mut parent = Cursor::from_start(&owner.start_v2("subflow-parent").await);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (_, child) = child_of(&spawn);
    let r = respond_as(&owner, resume(&parent.run_token), WITHOUT).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(last(&t, PATH_RESPOND).get("capabilities").is_none());
    let r = next_as(&owner, &child, receipt(&["plan"]), Some(WITHOUT)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        last(&t, PATH_NEXT_STEP)["capabilities"],
        json!(["optional_max_turns"])
    );

    // Nor does a fan-in, on a next-step: one of two children is enough for
    // the gateway, and the cell acts on the capabilities before it looks at
    // the children, so it could move the one that still runs.
    let mut parent = Cursor::from_start(&owner.start_v2("fanout-review").await);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let children = &spawn.body["decision"]["body"]["children"];
    assert_eq!(children.as_array().map(Vec::len), Some(2), "{children}");
    let joined = fan_in_as(&t, &owner, &parent, &spawn, WITHOUT).await;
    let sent = last(&t, PATH_NEXT_STEP);
    assert_eq!(
        sent["children"].as_array().map(Vec::len),
        Some(1),
        "{}",
        joined.body
    );
    assert!(sent.get("capabilities").is_none(), "{sent}");
}

/// The first child of `spawn` ends, and its parent reports that one child
/// on a next-step declaring `caps`.
async fn fan_in_as(
    t: &Topology,
    c: &Client<'_>,
    parent: &Cursor,
    spawn: &Resp,
    caps: &str,
) -> Resp {
    let (id, child) = child_of(spawn);
    // The child's own ending is not under test: its last token is made here.
    let tokens = t.h.state.engine.tokens();
    use tamma_brain_core::token;
    let mut ended = tokens
        .open_unchecked_expiry(child.run_token.as_str().expect("token"))
        .expect("claims");
    ended.flags |= token::FLAG_TERMINAL | token::FLAG_COMPLETED;
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{"child_run_id": id, "outcome": "completed",
        "completion_proof": tokens.seal(&ended).expect("seal")}]);
    next_as(c, parent, r, Some(caps)).await
}

/// A coding run that waits for its refusal's flow speaks for itself, on a
/// next-step as on a resume: the cell ends the flow and moves that run.
#[tokio::test]
async fn a_next_step_at_a_refusals_flow_carries_the_capabilities() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22nf").await;
    let flow = flow_spawn("tool-availability", tool_inputs());
    let (at, spawn) = moved_to(&t, &owner, &cur, flow).await;
    fan_in_as(&t, &owner, &at, &spawn, WITHOUT).await;
    let sent = last(&t, PATH_NEXT_STEP);
    assert_eq!(sent["stage_id"], "refusal_flow", "{sent}");
    assert_eq!(sent["capabilities"], json!(["optional_max_turns"]));
}

/// A client that no longer declares the capability resumes its run at a
/// disputed refusal: the cell ends the dispute and answers with the step
/// the run goes on at, from a step, from the open wait and from the flow
/// alike. That step is the client's next one: its token takes a receipt.
#[tokio::test]
async fn a_resume_that_ends_a_dispute_gets_the_runs_next_step() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, at) in [
        with_verify_call(),
        wait(disputed_wait()),
        flow_spawn("tool-availability", tool_inputs()),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started_as(&t, &format!("tenant-e22m{i}"), FLOWS).await;
        let (at, _) = moved_to(&t, &owner, &cur, at).await;
        t.desktop[0].resume_moves_to(execute("green"));
        let r = respond_as(&owner, resume(&at.run_token), WITHOUT).await;
        assert_eq!(r.status, StatusCode::OK, "{i}: {}", r.body);
        assert_eq!(
            last(&t, PATH_RESPOND)["capabilities"],
            json!(["optional_max_turns"]),
            "{i}"
        );
        let mut on = at;
        assert_eq!(on.apply(&r), "execute", "{i}");
        assert_eq!(on.stage, "green", "{i}");
        t.desktop[0].next_step_with(execute("refactor"));
        let r = next_as(&owner, &on, receipt(&["plan"]), Some(WITHOUT)).await;
        assert_eq!(r.status, StatusCode::OK, "{i}: {}", r.body);
    }

    // With both capabilities nothing of that kind can have happened: the
    // open wait refuses a resume as ever.
    let (owner, cur) = started_as(&t, "tenant-e22mo", FLOWS).await;
    let (at, _) = moved_to(&t, &owner, &cur, wait(disputed_wait())).await;
    let r = respond_as(&owner, resume(&at.run_token), FLOWS).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
}

/// A step with a refusal or the `verify_refusal` call, a `refusal_disputed`
/// wait and a wait with a measured failure reach only a client that
/// declares `refusal_dispute`; to any other they are held back (`422`),
/// and the same request with the capability gets them unchanged.
#[tokio::test]
async fn engine_22_answers_are_held_back_from_a_client_without_the_capability() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, (decision, path, want)) in [
        (with_refusal(), "/decision/body/refusal", step_refusal()),
        (
            with_verify_call(),
            "/decision/body/exact_calls/0",
            verify_call(),
        ),
        (
            wait(disputed_wait()),
            "/decision/body/reason_code",
            json!("refusal_disputed"),
        ),
        (
            wait(debug_wait()),
            "/decision/body/measured_failure",
            measured_failure(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started(&t, &format!("tenant-e22h{i}")).await;
        t.desktop[0].next_step_with(decision);
        hold_back(&next_as(&owner, &cur, receipt(&["plan"]), Some(WITHOUT)).await);
        let got = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
        assert_eq!(got.status, StatusCode::OK, "{i}: {}", got.body);
        assert_eq!(got.body.pointer(path), Some(&want), "{i}: {}", got.body);
    }
}

/// A plain answer reads as before: none of the engine 22 keys.
#[tokio::test]
async fn without_engine_22_fields_the_wire_is_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22p").await;
    let r = next_as(&owner, &cur, receipt(&["plan"]), Some(WITHOUT)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    for k in ["refusal", "dispute", "verification", "measured"] {
        assert!(!raw.contains(k), "{k}: {raw}");
    }
}

fn engine_22_receipts() -> Vec<Value> {
    let mut out = Vec::new();
    let mut r = receipt(&["plan"]);
    r["refusal"] =
        json!({"code": "existing_tests_edited", "subject_sha256": B, "measured_seq": 10});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["dispute"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                          "claim_code": "tests_wrong", "evidence_sha256": E, "evidence_count": 2,
                          "reason_sha256": C});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["verification"] = json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
        "verdict": "upheld", "facts": [{"code": "check_denied", "tool_state": "denied"}],
        "measured_seq": 11, "evidence_sha256": E,
        "allowed_outcomes": ["refusal_agreed", "real_bug", "unsettled"],
        "measured": {"tests_total": 9, "tests_failed": 2, "failed_checks": []}});
    out.push(r);
    let mut r = receipt(&["plan"]);
    r["coding"] = json!({"tests_total": 9, "measured_seq": 10});
    out.push(r);
    out
}

/// A receipt's engine 22 fields reach the cell unchanged, whatever the
/// request declares: the cell reads the same capabilities and answers for
/// itself. Out of the cell's bounds they are `invalid_receipt` before the
/// cell is asked.
#[tokio::test]
async fn engine_22_receipt_fields_reach_the_cell() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, r) in engine_22_receipts().into_iter().enumerate() {
        for (j, caps) in [Some(WITH), Some(WITHOUT), None].into_iter().enumerate() {
            let (owner, cur) = started(&t, &format!("tenant-e22r{i}{j}")).await;
            let ok = next_as(&owner, &cur, r.clone(), caps).await;
            assert_eq!(ok.status, StatusCode::OK, "{i}: {}", ok.body);
            let sent = last(&t, PATH_NEXT_STEP);
            for k in ["refusal", "dispute", "verification", "coding"] {
                assert_eq!(sent["receipt"].get(k), r.get(k), "{k}");
            }
        }
    }

    let (owner, cur) = started(&t, "tenant-e22rb").await;
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for (key, value) in [
        (
            "refusal",
            json!({"code": "Not A Code", "subject_sha256": B}),
        ),
        (
            "dispute",
            json!({"refusal_id": "rf-0123456789abcdef", "dispute_id": "dp-0123456789abcdef",
                   "claim_code": "tests_wrong", "evidence_sha256": E, "evidence_count": 17}),
        ),
        ("coding", json!({"tests_total": 9, "measured_seq": -1})),
    ] {
        let mut r = receipt(&["plan"]);
        r[key] = value;
        bad_request(
            &next_as(&owner, &cur, r, Some(WITH)).await,
            "invalid_receipt",
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
}

fn debug_start(measured: Option<Value>) -> Value {
    let mut b = json!({"workflow_id": "desktop-debug", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "thread-e22", "origin": "chat"}});
    if let Some(m) = measured {
        b["measured_failure"] = m;
    }
    b
}

/// A start's measured failure reaches the cell unchanged; out of the
/// cell's shape it is refused with the cell's code, unasked.
#[tokio::test]
async fn a_debug_start_carries_a_measured_failure() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-e22s", "seat-e22s").await;
    let start = |caps: &'static str, m: Option<Value>| {
        let owner = &owner;
        async move {
            owner
                .post_with_headers(
                    "/v1/workflows/start",
                    debug_start(m),
                    &[(CLIENT_CAPABILITIES_HEADER, caps)],
                )
                .await
        }
    };
    let before = t.desktop[0].hits_on(PATH_START).len();
    let mut bad = measured_failure();
    bad["failed_checks"] = json!(["lint"]);
    bad_request(&start(WITH, Some(bad)).await, "no_measured_failure");
    let mut elsewhere = debug_start(Some(json!({})));
    elsewhere["workflow_id"] = json!("desktop-coding");
    elsewhere["measured_failure"] = measured_failure();
    elsewhere["measured_failure"]["stage"] = json!("Not A Stage");
    bad_request(
        &owner
            .post_with_headers(
                "/v1/workflows/start",
                elsewhere,
                &[(CLIENT_CAPABILITIES_HEADER, WITH)],
            )
            .await,
        "unexpected_measured_failure",
    );
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), before);

    let ok = start(WITH, Some(measured_failure())).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(hit.body["measured_failure"], measured_failure());
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "refusal_dispute"])
    );

    // Without it, no key; and the gateway never adds the capability.
    let ok = start(WITHOUT, None).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(hit.body.get("measured_failure").is_none());
    assert_eq!(hit.body["capabilities"], json!(["optional_max_turns"]));
}

/// The options and marks of a `refusal_disputed` wait reach the client as
/// the cell sent them, and every answer the cell, with who gave it: which
/// option is the person's alone is the cell's to say, and its refusal
/// passes on. The token keeps nothing about the wait.
#[tokio::test]
async fn answers_to_a_disputed_refusal_are_the_cells_to_judge() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let (owner, cur) = started(&t, "tenant-e22w").await;
    let (at, w) = moved_to(&t, &owner, &cur, wait(disputed_wait())).await;
    assert_eq!(
        w.body["decision"]["body"]["options"],
        disputed_wait()["options"],
        "{}",
        w.body
    );
    let claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(at.run_token.as_str().expect("token"))
            .expect("claims");
    assert_eq!(claims.pending_wait, None, "no wait is kept in the token");
    for (choice, by) in [
        ("abort", Some("auto")),
        ("refusal_wrong", Some("auto")),
        ("unsettled", None),
    ] {
        t.desktop[0].fail_next_with_error(400, "approval_requires_user");
        let r = respond_as(
            &owner,
            answer(&at.run_token, "wait-green-1", choice, by),
            WITH,
        )
        .await;
        bad_request(&r, "approval_requires_user");
        let asked = last(&t, PATH_RESPOND);
        assert_eq!(asked["choice"], choice);
        assert_eq!(asked.get("answered_by").and_then(Value::as_str), by);
    }
    // A refused answer changed nothing: a marked option is taken from
    // `auto`, at once.
    let a = answer(&at.run_token, "wait-green-1", "real_bug", Some("auto"));
    let ok = respond_as(&owner, a, WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(last(&t, PATH_RESPOND)["answered_by"], "auto");
}

/// On a child run the wait is answered only by the run's owner: the token
/// is bound to the seat, and another's answer never reaches the cell.
#[tokio::test]
async fn on_a_child_run_only_the_owner_answers_a_disputed_refusal() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e22k", "seat-e22k", CellPool::Desktop)
            .await;
    let other =
        t.h.client_on("tenant-e22k", "seat-e22k-other", CellPool::Desktop)
            .await;
    let mut parent = Cursor::from_start(&owner.start_v2("subflow-parent").await);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (_, child) = child_of(&spawn);
    let (at, w) = moved_to(&t, &owner, &child, wait(disputed_wait())).await;
    assert_eq!(
        w.body["decision"]["body"]["reason_code"],
        "refusal_disputed"
    );
    let before = t.desktop[0].hits_on(PATH_RESPOND).len();
    let a = answer(&at.run_token, "wait-green-1", "abort", Some("user"));
    let r = respond_as(&other, a.clone(), WITH).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(
        t.desktop[0].hits_on(PATH_RESPOND).len(),
        before,
        "not asked"
    );
    let ok = respond_as(&owner, a, WITH).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

/// An answer that starts a flow (`refusal_flows`): the spawn is the answer
/// to `respond`, its child with codes only. A repeat gets the same bytes
/// without the cell; a client without the capability is refused them, and
/// still gets them once it declares it.
#[tokio::test]
async fn an_answer_can_start_a_refusals_flow() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, (flow, inputs)) in [
        ("tool-availability", tool_inputs()),
        (
            "requirement-question",
            json!({"question_code": "requirement_unclear", "from_run_id": "run-made-up-1"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started_as(&t, &format!("tenant-e22f{i}"), FLOWS).await;
        let (at, _) = moved_to(&t, &owner, &cur, wait(disputed_wait())).await;
        t.desktop[0].respond_with(flow_spawn(flow, inputs.clone()));
        let mut a = answer(
            &at.run_token,
            "wait-green-1",
            "refusal_agreed",
            Some("user"),
        );
        a["client_request_id"] = json!("cid-made-up-1");
        let before = t.desktop[0].hits_on(PATH_RESPOND).len();
        held_back(&respond_as(&owner, a.clone(), WITH).await, "refusal_flows");
        let r = respond_as(&owner, a.clone(), FLOWS).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["kind"], "spawn_sub_workflows");
        let body = &r.body["decision"]["body"];
        assert_eq!(body["stage_id"], "refusal_flow");
        assert_eq!(body["children"][0]["workflow_id"], flow);
        assert_eq!(body["children"][0]["inputs"], inputs);
        assert_eq!(body["children"][0]["depth"], 1);
        // The same child, and the cell was asked once.
        assert_eq!(respond_as(&owner, a, FLOWS).await.raw, r.raw);
        assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), before + 1);

        // The coding run may ask again where it is, for itself.
        let again = r.body["run_token"].clone();
        t.desktop[0].respond_with(flow_spawn(flow, inputs));
        let r = respond_as(&owner, resume(&again), FLOWS).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["children"][0]["child_run_id"],
            body["children"][0]["child_run_id"]
        );
        assert_eq!(
            last(&t, PATH_RESPOND)["capabilities"],
            json!(["optional_max_turns", "refusal_dispute", "refusal_flows"])
        );
    }
}

/// The coding run can be a child itself: its flow is one level further
/// down, to the last level clients take (3). One more, which an engine 22
/// cell never starts, ends the run as for any other flow.
#[tokio::test]
async fn a_childs_refusal_flow_keeps_the_depth_limit() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner =
        t.h.client_on("tenant-e22d", "seat-e22d", CellPool::Desktop)
            .await;
    for depth in 1..=3u8 {
        let mut parent = Cursor::from_start(&owner.start_v2("subflow-parent").await);
        let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
        let (_, child) = child_of(&spawn);
        let (at, _) = moved_to(&t, &owner, &child, wait(disputed_wait())).await;
        let tokens = t.h.state.engine.tokens();
        let mut claims = tokens
            .open_unchecked_expiry(at.run_token.as_str().expect("token"))
            .expect("claims");
        assert_eq!(claims.depth, 1);
        claims.depth = depth;
        if depth >= 2 && claims.root_run_id.is_none() {
            claims.root_run_id = claims.parent_run_id;
        }
        let token = json!(tokens.seal(&claims).expect("seal"));
        t.desktop[0].respond_with(flow_spawn("tool-availability", tool_inputs()));
        let a = answer(&token, "wait-green-1", "refusal_agreed", Some("user"));
        let r = respond_as(&owner, a, FLOWS).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let d = &r.body["decision"];
        if depth < 3 {
            assert_eq!(d["kind"], "spawn_sub_workflows", "{}", r.body);
            assert_eq!(d["body"]["children"][0]["depth"], depth + 1);
        } else {
            assert_eq!(d["kind"], "halt", "{}", r.body);
            assert_eq!(d["body"]["code"], "policy_violation", "{}", r.body);
        }
    }
}

/// A flow's inputs are codes. Anything else at that stage (free text, an
/// unknown input or flow, a second child) is the cell's fault: `502`,
/// without the text.
#[tokio::test]
async fn a_refusal_flow_with_free_text_is_the_cells_fault() {
    const TEXT: &str = "Which sample tool is missing?";
    let t = topology(&["d-1"], &["s-1"]).await;
    let mut two =
        serde_json::to_value(flow_spawn("tool-availability", tool_inputs())).expect("spawn");
    let mut second = two["body"]["children"][0].clone();
    second["elsa_instance_id"] = json!("flow-made-up-2");
    two["body"]["children"]
        .as_array_mut()
        .expect("children")
        .push(second);
    for (i, bad) in [
        flow_spawn("requirement-question", json!({"question_code": TEXT})),
        flow_spawn(
            "requirement-question",
            json!({"question_code": "requirement_unclear", "question": TEXT}),
        ),
        flow_spawn(
            "tool-availability",
            json!({"needed_for": TEXT, "missing_code": "exit_127"}),
        ),
        flow_spawn("tool-availability", json!({"needed_for": "green"})),
        flow_spawn("sample-flow", tool_inputs()),
        serde_json::from_value(two).expect("spawn"),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started_as(&t, &format!("tenant-e22x{i}"), FLOWS).await;
        let (at, _) = moved_to(&t, &owner, &cur, wait(disputed_wait())).await;
        t.desktop[0].respond_with(bad);
        let a = answer(
            &at.run_token,
            "wait-green-1",
            "refusal_agreed",
            Some("user"),
        );
        let r = respond_as(&owner, a, FLOWS).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{i}: {}", r.body);
        assert!(!r.body.to_string().contains(TEXT), "{i}: {}", r.body);
    }
}

/// The list of a seat's runs holds back the same: without the capability a
/// run at a disputed refusal is listed without its wait, and one at a debug
/// question without the measured failure.
#[tokio::test]
async fn the_active_list_holds_a_dispute_back() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, w) in [disputed_wait(), debug_wait()].into_iter().enumerate() {
        let (owner, cur) = started(&t, &format!("tenant-e22l{i}")).await;
        moved_to(&t, &owner, &cur, wait(w.clone())).await;
        let list = |caps: &'static str| {
            let owner = &owner;
            async move {
                let r = owner
                    .post_with_headers(
                        "/v1/workflows/active",
                        json!({}),
                        &[(CLIENT_CAPABILITIES_HEADER, caps)],
                    )
                    .await;
                assert_eq!(r.status, StatusCode::OK, "{}", r.body);
                assert_eq!(
                    r.body["runs"].as_array().map(Vec::len),
                    Some(1),
                    "{}",
                    r.body
                );
                r.body["runs"][0].clone()
            }
        };
        let with = list(WITH).await;
        assert_eq!(with["wait"]["wait_id"], w["wait_id"], "{with}");
        assert_eq!(
            with["wait"].get("measured_failure"),
            w.get("measured_failure"),
            "{with}"
        );
        let without = list(WITHOUT).await;
        assert!(!without.to_string().contains("measured"), "{without}");
        assert_eq!(
            without["wait"].is_object(),
            i == 1,
            "only the dispute's own wait is held back: {without}"
        );
    }
}

/// The cell's engine 22 answers reach the client unchanged.
#[tokio::test]
async fn the_cells_engine_22_errors_pass_on_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    for (i, code) in ENGINE_22_CELL_ERRORS.into_iter().enumerate() {
        let (owner, cur) = started(&t, &format!("tenant-e22e{i}")).await;
        t.desktop[0].fail_next_with_error(400, code);
        bad_request(
            &next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await,
            code,
        );
    }
}

/// A refusal, a check or a measured failure out of the cell's own bounds
/// is the cell's fault (`502`), never passed on.
#[tokio::test]
async fn a_cells_engine_22_fields_out_of_bounds_are_its_fault() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let mut bad_debug = debug_wait();
    bad_debug["measured_failure"]["tests_total"] = json!(10_001);
    for (i, decision) in [
        cell_step("green", |s| {
            s["refusal"] = step_refusal();
            s["refusal"]["refusal_id"] = json!("rf-XYZ");
        }),
        cell_step("green", |s| {
            s["refusal"] = step_refusal();
            s["refusal"]["code"] = json!("Not A Code");
        }),
        cell_step("verify_refusal", |s| {
            let mut c = verify_call();
            c["evidence_sha256"] = json!("short");
            s["exact_calls"] = json!([c]);
        }),
        wait(bad_debug),
    ]
    .into_iter()
    .enumerate()
    {
        let (owner, cur) = started(&t, &format!("tenant-e22b{i}")).await;
        t.desktop[0].next_step_with(decision);
        let r = next_as(&owner, &cur, receipt(&["plan"]), Some(WITH)).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{i}: {}", r.body);
    }
}
