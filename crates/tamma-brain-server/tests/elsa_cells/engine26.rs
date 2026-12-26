//! Tamma engine 26, against the stand-in cell: "Change something first" at an
//! approval (`approval_changes`). The option, the step's `rework` and the
//! receipt's `changed` pass on unchanged; what such a run answers is held
//! back from a client that does not declare the capability; and every request
//! for a run tells the cell whether the client declares it.

use tamma_brain_protocol::internal::{
    InternalAwaitHuman, InternalStep, PATH_ACTIVE, PATH_CONTINUE, PATH_OPEN,
};
use tamma_brain_protocol::{CAPABILITY_APPROVAL_CHANGES, CLIENT_CAPABILITIES_HEADER};

use super::*;

const NEXT: &str = "/v1/workflows/next-step";
const RESPOND: &str = "/v1/workflows/respond";
const CONTINUE: &str = "/v1/workflows/continue";
const ACTIVE: &str = "/v1/workflows/active";
const OPEN: &str = "/v1/workflows/open";
const WITH: &str = "optional_max_turns, approval_changes";
const WITHOUT: &str = "optional_max_turns, marked_answers";

/// The contract's step with `rework`.
fn reworked() -> Value {
    let f = contract_fixture();
    let steps = f["steps"].as_array().expect("steps");
    steps
        .iter()
        .find(|s| s["rework"]["wait_id"] == "wait-push-7")
        .expect("a step with rework")
        .clone()
}

/// The contract's approval that offers the change.
fn approval() -> Value {
    let f = contract_fixture();
    let kinds = f["waits"]["kinds"].as_array().expect("kinds");
    kinds
        .iter()
        .find(|w| w["wait_id"] == "wait-push-7")
        .expect("the approval")
        .clone()
}

fn wait() -> InternalCellDecision {
    let w: InternalAwaitHuman = serde_json::from_value(approval()).expect("wait");
    InternalCellDecision::AwaitHuman(w)
}

fn step(v: Value) -> InternalCellDecision {
    let s: InternalStep = serde_json::from_value(v).expect("step");
    InternalCellDecision::Execute(s)
}

async fn post(c: &Client<'_>, path: &str, body: Value, caps: &str) -> Resp {
    c.post_with_headers(path, body, &[(CLIENT_CAPABILITIES_HEADER, caps)])
        .await
}

async fn next(c: &Client<'_>, cur: &Cursor, receipt: Value, caps: &str) -> Resp {
    let body = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
        "stage_id": cur.stage, "receipt": receipt});
    post(c, NEXT, body, caps).await
}

fn update_required(r: &Resp) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
    let said = String::from_utf8_lossy(&r.raw);
    assert!(!said.contains("request_changes") && !said.contains("changes_requested"));
}

/// What the cell was last told on `path`.
fn told(t: &Topology, path: &str) -> Value {
    let hit = t.desktop[0].hits_on(path).pop().expect("hit");
    hit.body["approval_changes"].clone()
}

#[tokio::test]
async fn the_change_goes_round_for_a_client_that_declares_it() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26a", "seat-26a", CellPool::Desktop)
            .await;
    let start = json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r = post(&c, "/v1/workflows/start", start, WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let declared = &t.desktop[0].hits_on(PATH_START).pop().expect("start").body["capabilities"];
    assert!(declared.to_string().contains(CAPABILITY_APPROVAL_CHANGES));
    let mut cur = Cursor::from_start(&r);

    // The approval, held back from an older client that asks for it again.
    t.desktop[0].next_step_with(wait());
    let asked = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(told(&t, PATH_NEXT_STEP), true);
    let old = cur.run_token.clone();
    update_required(&next(&c, &cur, receipt(&["plan"]), WITHOUT).await);
    assert_eq!(cur.apply(&asked), "await_human");
    assert_ne!(old, cur.run_token);
    let shown = &asked.body["decision"]["body"];
    assert_eq!(shown["options"], approval()["options"], "{shown}");

    // The person's answer, and the step that does the work again.
    t.desktop[0].respond_with(step(reworked()));
    let answer = json!({"run_token": cur.run_token, "wait_id": "wait-push-7",
        "choice": "request_changes", "answered_by": "user"});
    let again = post(&c, RESPOND, answer.clone(), WITH).await;
    assert_eq!(told(&t, PATH_RESPOND), true);
    update_required(&post(&c, RESPOND, answer, WITHOUT).await);
    assert_eq!(cur.apply(&again), "execute");
    let body = &again.body["decision"]["body"];
    assert_eq!(body["rework"], reworked()["rework"], "{body}");
}

/// The cell refuses an older client before it takes anything, so the same
/// receipt from the newer one goes on.
#[tokio::test]
async fn an_older_client_is_named_to_the_cell_and_its_receipt_is_not_used_up() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26b", "seat-26b", CellPool::Desktop)
            .await;
    let start = c.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let id = json!({"run_id": start.body["run_id"]});

    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&next(&c, &cur, receipt(&["plan"]), WITHOUT).await);
    assert_eq!(told(&t, PATH_NEXT_STEP), false);
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&post(&c, CONTINUE, id.clone(), WITHOUT).await);
    assert_eq!(told(&t, PATH_CONTINUE), false);

    let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    let resume = json!({"run_token": cur.run_token, "resume_state": "suspended"});
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&post(&c, RESPOND, resume.clone(), WITHOUT).await);
    assert_eq!(told(&t, PATH_RESPOND), false);
    let r = post(&c, RESPOND, resume, WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    let r = post(&c, CONTINUE, id, WITH).await;
    assert_eq!(r.body["outcome"], "continued", "{}", r.body);
    assert_eq!(told(&t, PATH_CONTINUE), true);
    cur.run_token = r.body["next"]["run_token"].clone();

    // Point 5: resume at an open approval by an older client passes the cell's
    // 422 client_update_required on instead of turning it into 409 awaiting_human.
    t.desktop[0].next_step_with(wait());
    let asked = next(&c, &cur, receipt(&["test_report"]), WITH).await;
    assert_eq!(cur.apply(&asked), "await_human");
    let wait_resume = json!({"run_token": cur.run_token, "resume_state": "suspended"});
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&post(&c, RESPOND, wait_resume, WITHOUT).await);
    assert_eq!(told(&t, PATH_RESPOND), false);
}

/// A run that waits for its children, and a child: the cell is told of them
/// too, though it gets no list of capabilities for them.
#[tokio::test]
async fn the_cell_is_told_for_a_child_and_for_a_waiting_parent() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26c", "seat-26c", CellPool::Desktop)
            .await;
    let (parent, _, child) = child_one_step_on(&t, &c).await;
    for (caps, says) in [(WITHOUT, false), (WITH, true)] {
        let resume = json!({"run_token": parent.run_token, "resume_state": "suspended"});
        post(&c, RESPOND, resume, caps).await;
        let hit = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("resume");
        assert_eq!(hit.body["approval_changes"], says);
        assert!(hit.body.get("capabilities").is_none(), "{}", hit.body);
    }
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    update_required(&next(&c, &child, receipt(&["test_report"]), WITHOUT).await);
    assert_eq!(told(&t, PATH_NEXT_STEP), false);

    // Point 7: changed: false on an ordinary non-rework step is refused.
    let mut unchanged = receipt(&["test_report"]);
    unchanged["changed"] = json!(false);
    let r = next(&c, &child, unchanged, WITH).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

#[tokio::test]
async fn the_active_list_holds_the_approval_back() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26d", "seat-26d", CellPool::Desktop)
            .await;
    let cur = Cursor::from_start(&c.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(wait());
    let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    for (caps, shown) in [(WITH, true), (WITHOUT, false)] {
        let r = post(&c, ACTIVE, json!({}), caps).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["runs"].as_array().map(Vec::len), Some(1));
        assert_eq!(r.body["runs"][0]["wait"].is_object(), shown, "{}", r.body);
    }
}

/// Out of shape it is the cell's fault; a reason of a later engine passes.
#[tokio::test]
async fn rework_is_two_ids() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26e", "seat-26e", CellPool::Desktop)
            .await;
    for (reason, wait_id, ok) in [
        ("a_later_reason", "wait-push-7", true),
        ("some words of a person", "wait-push-7", false),
        ("changes_requested", "", false),
    ] {
        let mut s = reworked();
        s["rework"] = json!({"reason": reason, "wait_id": wait_id});
        let cur = Cursor::from_start(&c.start_v2("single-issue-cycle").await);
        t.desktop[0].next_step_with(step(s));
        let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
        assert_eq!(r.status == StatusCode::OK, ok, "{reason}: {}", r.body);
        assert_eq!(r.status == StatusCode::BAD_GATEWAY, !ok, "{}", r.body);
    }
}

/// Point 4: a replayed answer holding an ordinary step is still held back from
/// an older client when the run opted into `approval_changes`; answers stored
/// before the mark and runs that never opted in still replay as today.
#[tokio::test]
async fn a_replayed_ordinary_step_is_held_back_from_an_older_client_when_run_opted_in() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26r", "seat-26r", CellPool::Desktop)
            .await;

    // 1. Run that opted in: next-step replay of an ordinary step is refused for WITHOUT, allowed for WITH.
    let start = json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r = post(&c, "/v1/workflows/start", start.clone(), WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let cur1 = Cursor::from_start(&r);
    let step1 = next(&c, &cur1, receipt(&["plan"]), WITH).await;
    assert_eq!(step1.status, StatusCode::OK, "{}", step1.body);
    assert_eq!(step1.body["decision"]["kind"], "execute");
    assert!(step1.body["decision"]["body"].get("rework").is_none());

    let replay_old = next(&c, &cur1, receipt(&["plan"]), WITHOUT).await;
    update_required(&replay_old);
    let replay_new = next(&c, &cur1, receipt(&["plan"]), WITH).await;
    assert_eq!(replay_new.status, StatusCode::OK, "{}", replay_new.body);
    assert_eq!(replay_new.raw, step1.raw);

    // 2. Run that opted in: respond replay (both by client_request_id and by step_seq) of an ordinary step is refused for WITHOUT.
    let mut cur2 = cur1.clone();
    cur2.apply(&step1);
    t.desktop[0].next_step_with(wait());
    let asked = next(&c, &cur2, receipt(&["test_report"]), WITH).await;
    assert_eq!(cur2.apply(&asked), "await_human");
    let ans = json!({"run_token": cur2.run_token, "wait_id": "wait-push-7",
        "choice": "approve", "answered_by": "user", "client_request_id": "cid-ordinary-1"});
    let ordinary = post(&c, RESPOND, ans.clone(), WITH).await;
    assert_eq!(ordinary.status, StatusCode::OK, "{}", ordinary.body);
    assert_eq!(ordinary.body["decision"]["kind"], "execute");
    assert!(ordinary.body["decision"]["body"].get("rework").is_none());

    update_required(&post(&c, RESPOND, ans.clone(), WITHOUT).await);
    let replay_ans = post(&c, RESPOND, ans, WITH).await;
    assert_eq!(replay_ans.status, StatusCode::OK, "{}", replay_ans.body);
    assert_eq!(replay_ans.raw, ordinary.raw);

    // 3. Run that never opted in: ordinary step replays for WITHOUT even if WITH advanced it.
    let old_start = post(&c, "/v1/workflows/start", start.clone(), WITHOUT).await;
    assert_eq!(old_start.status, StatusCode::OK, "{}", old_start.body);
    let old_cur = Cursor::from_start(&old_start);
    let old_step = next(&c, &old_cur, receipt(&["plan"]), WITH).await;
    assert_eq!(old_step.status, StatusCode::OK, "{}", old_step.body);
    let old_replay = next(&c, &old_cur, receipt(&["plan"]), WITHOUT).await;
    assert_eq!(old_replay.status, StatusCode::OK, "{}", old_replay.body);
    assert_eq!(old_replay.raw, old_step.raw);

    // 4. Legacy stored answer from before this change (token minted by 61250298
    // without FLAG_APPROVAL_CHANGES, plain JSON in idem) still replays as today.
    let legacy_start = post(&c, "/v1/workflows/start", start, WITH).await;
    assert_eq!(legacy_start.status, StatusCode::OK, "{}", legacy_start.body);
    let legacy_cur = Cursor::from_start(&legacy_start);
    let legacy_req = json!({"run_token": legacy_cur.run_token, "step_seq": legacy_cur.step_seq,
        "stage_id": legacy_cur.stage, "receipt": receipt(&["plan"])});
    let legacy_ans = post(&c, NEXT, legacy_req.clone(), WITH).await;
    assert_eq!(legacy_ans.status, StatusCode::OK, "{}", legacy_ans.body);
    let legacy_claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(legacy_cur.run_token.as_str().expect("token"))
            .expect("claims");
    let mut plain_req: tamma_brain_protocol::NextStepRequest =
        serde_json::from_value(legacy_req.clone()).expect("req");
    plain_req.receipt.notes = Some("legacy-unmarked".into());
    let plain_key = tamma_brain_core::store::IdemKey {
        scope: *legacy_claims.run_id.as_bytes(),
        step_seq: legacy_cur.step_seq as u32 + 100,
        op: tamma_brain_core::store::Op::NextStep,
    };
    let mut legacy_token_claims = legacy_claims.clone();
    legacy_token_claims.flags &= !tamma_brain_core::token::FLAG_APPROVAL_CHANGES;
    legacy_token_claims.step_seq += 100;
    let legacy_token =
        t.h.state
            .engine
            .tokens()
            .seal(&legacy_token_claims)
            .expect("seal");
    plain_req.run_token = legacy_token;
    plain_req.step_seq += 100;
    let plain_fp = tamma_brain_core::util::sha256(&[&serde_json::to_vec(&plain_req).expect("enc")]);
    t.h.state.idem.store(
        plain_key,
        plain_fp,
        legacy_ans.raw.clone().into(),
        t.h.now(),
    );
    let legacy_replay = post(
        &c,
        NEXT,
        serde_json::to_value(&plain_req).expect("json"),
        WITHOUT,
    )
    .await;
    assert_eq!(
        legacy_replay.status,
        StatusCode::OK,
        "{}",
        legacy_replay.body
    );
    assert_eq!(legacy_replay.raw, legacy_ans.raw);
}

/// Review 2 point 1 + Review 3 point 3:
/// - Opted-in runs store plain `NextStepResponse` JSON in `idem` under a
///   domain-tagged fingerprint (`"approval_changes\0"` + encoded request).
/// - A rolled-back gateway (`61250298`, which fingerprints `sha256(&[body])`
///   without the tag) therefore gets `IdemOutcome::Conflict` (`409 Conflict`)
///   on replay of `next-step` (including a `request_changes` approval) and
///   `respond` (both `client_request_id` and `step_seq` keys): it never
///   replays the opted-in answer to an older client, never returns 500, and
///   never re-runs the step or breaks the sequence.
/// - Non-opted-in runs keep the exact `61250298` fingerprint so rollback
///   replays them unchanged.
#[tokio::test]
async fn opted_in_replay_entries_conflict_on_rolled_back_gateway_and_keep_plain_json() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26rb", "seat-26rb", CellPool::Desktop)
            .await;

    let start = json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r = post(&c, "/v1/workflows/start", start.clone(), WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mut cur = Cursor::from_start(&r);

    // 1. next-step returning an approval with `request_changes`:
    //    61250298's plain fingerprint gets Conflict (409), never Hit or Miss.
    t.desktop[0].next_step_with(wait());
    let next_req = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
        "stage_id": cur.stage, "receipt": receipt(&["plan"])});
    let asked = post(&c, NEXT, next_req.clone(), WITH).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    assert_eq!(asked.body["decision"]["kind"], "await_human");
    let claims1 =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
            .expect("claims");
    let parsed_next: tamma_brain_protocol::NextStepRequest =
        serde_json::from_value(next_req).expect("req");
    let encoded1 = serde_json::to_vec(&parsed_next).expect("enc");
    let old_fp1 = tamma_brain_core::util::sha256(&[&encoded1]);
    let opted_fp1 = tamma_brain_core::util::sha256(&[b"approval_changes\0", &encoded1]);
    let key1 = tamma_brain_core::store::IdemKey {
        scope: *claims1.run_id.as_bytes(),
        step_seq: cur.step_seq as u32,
        op: tamma_brain_core::store::Op::NextStep,
    };
    assert!(
        matches!(
            t.h.state.idem.lookup(&key1, &old_fp1, t.h.now()),
            tamma_brain_core::store::IdemOutcome::Conflict
        ),
        "61250298 must see Conflict (409) on opted-in next-step replay, not Hit or Miss"
    );
    let tamma_brain_core::store::IdemOutcome::Hit(raw1) =
        t.h.state.idem.lookup(&key1, &opted_fp1, t.h.now())
    else {
        panic!("expected cached next-step answer under opted-in fingerprint");
    };
    let decoded1: tamma_brain_protocol::NextStepResponse =
        serde_json::from_slice(&raw1).expect("stored next-step bytes must remain plain JSON");
    assert_eq!(decoded1.run_token, asked.body["run_token"]);
    assert_eq!(
        t.h.state
            .idem
            .high_water(&key1.scope, t.h.now())
            .expect("hwm"),
        Some(cur.step_seq as u32)
    );

    // 2. respond returning a `rework` step (both step_seq and client_request_id keys):
    //    61250298's plain fingerprint gets Conflict (409) on both keys.
    assert_eq!(cur.apply(&asked), "await_human");
    t.desktop[0].respond_with(step(reworked()));
    let ans = json!({"run_token": cur.run_token, "wait_id": "wait-push-7",
        "choice": "request_changes", "answered_by": "user", "client_request_id": "cid-rb-1"});
    let resp = post(&c, RESPOND, ans.clone(), WITH).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let claims2 =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
            .expect("claims");
    let parsed_ans: tamma_brain_protocol::RespondRequest =
        serde_json::from_value(ans).expect("ans");
    let encoded2 = serde_json::to_vec(&parsed_ans).expect("enc");
    let old_fp2 = tamma_brain_core::util::sha256(&[&encoded2]);
    let opted_fp2 = tamma_brain_core::util::sha256(&[b"approval_changes\0", &encoded2]);
    let key2 = tamma_brain_core::store::IdemKey {
        scope: *claims2.run_id.as_bytes(),
        step_seq: claims2.step_seq,
        op: tamma_brain_core::store::Op::Respond,
    };
    assert!(
        matches!(
            t.h.state.idem.lookup(&key2, &old_fp2, t.h.now()),
            tamma_brain_core::store::IdemOutcome::Conflict
        ),
        "61250298 must see Conflict (409) on opted-in respond step_seq replay"
    );
    let cid_scope_full = tamma_brain_core::util::sha256(&[
        b"tenant-26rb",
        b"\0",
        b"seat-26rb",
        b"\0respond\0",
        claims2.run_id.as_bytes(),
        b"\0",
        b"cid-rb-1",
    ]);
    let mut cid_scope = [0u8; 16];
    cid_scope.copy_from_slice(&cid_scope_full[..16]);
    let cid_key = tamma_brain_core::store::IdemKey {
        scope: cid_scope,
        step_seq: 0,
        op: tamma_brain_core::store::Op::Respond,
    };
    assert!(
        matches!(
            t.h.state.idem.lookup(&cid_key, &old_fp2, t.h.now()),
            tamma_brain_core::store::IdemOutcome::Conflict
        ),
        "61250298 must see Conflict (409) on opted-in respond client_request_id replay"
    );
    let tamma_brain_core::store::IdemOutcome::Hit(raw2) =
        t.h.state.idem.lookup(&key2, &opted_fp2, t.h.now())
    else {
        panic!("expected cached respond answer under opted-in fingerprint");
    };
    let decoded2: tamma_brain_protocol::NextStepResponse =
        serde_json::from_slice(&raw2).expect("stored respond bytes must remain plain JSON");
    assert_eq!(decoded2.run_token, resp.body["run_token"]);

    // 3. Non-opted-in run keeps the exact 61250298 fingerprint (Hit on rollback).
    let plain_start = post(&c, "/v1/workflows/start", start, WITHOUT).await;
    assert_eq!(plain_start.status, StatusCode::OK, "{}", plain_start.body);
    let pcur = Cursor::from_start(&plain_start);
    let pnext_req = json!({"run_token": pcur.run_token, "step_seq": pcur.step_seq,
        "stage_id": pcur.stage, "receipt": receipt(&["plan"])});
    let pstep = post(&c, NEXT, pnext_req.clone(), WITHOUT).await;
    assert_eq!(pstep.status, StatusCode::OK, "{}", pstep.body);
    let pclaims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(pcur.run_token.as_str().expect("token"))
            .expect("claims");
    let pparsed: tamma_brain_protocol::NextStepRequest =
        serde_json::from_value(pnext_req).expect("req");
    let pfp = tamma_brain_core::util::sha256(&[&serde_json::to_vec(&pparsed).expect("enc")]);
    let pkey = tamma_brain_core::store::IdemKey {
        scope: *pclaims.run_id.as_bytes(),
        step_seq: pcur.step_seq as u32,
        op: tamma_brain_core::store::Op::NextStep,
    };
    assert!(
        matches!(
            t.h.state.idem.lookup(&pkey, &pfp, t.h.now()),
            tamma_brain_core::store::IdemOutcome::Hit(_)
        ),
        "non-opted-in run must keep 61250298 fingerprint"
    );
}

/// Point 7: `changed: false` on a work stage is refused on ordinary steps
/// (including runs that opted in) and accepted on a rework step of an opted-in run.
#[tokio::test]
async fn changed_false_is_only_allowed_on_a_rework_step_of_an_opted_in_run() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26c7", "seat-26c7", CellPool::Desktop)
            .await;

    let start_body = json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let opted = post(&c, "/v1/workflows/start", start_body.clone(), WITH).await;
    assert_eq!(opted.status, StatusCode::OK, "{}", opted.body);
    let mut cur = Cursor::from_start(&opted);
    // Advance from plan to an ordinary implement step (no rework).
    let r = next(&c, &cur, receipt(&["plan"]), WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    assert_eq!(cur.stage, "implement");
    let mut unchanged = receipt(&["test_report"]);
    unchanged["changed"] = json!(false);
    let refused = next(&c, &cur, unchanged.clone(), WITH).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "ordinary implement step must refuse changed: {}",
        refused.body
    );

    // Move to a rework step (stage repair with rework metadata): changed: false is accepted.
    t.desktop[0].next_step_with(step(reworked()));
    let r = next(&c, &cur, receipt(&["test_report"]), WITH).await;
    assert_eq!(cur.apply(&r), "execute");
    assert_eq!(cur.stage, "repair");
    t.desktop[0].next_step_with(wait());
    let ok = next(&c, &cur, unchanged.clone(), WITH).await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "rework step of opted-in run must accept changed: false: {}",
        ok.body
    );
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
    assert_eq!(hit.body["receipt"]["changed"], false);

    // Run that never opted in: ordinary implement step refuses changed: false.
    let plain = post(&c, "/v1/workflows/start", start_body, WITHOUT).await;
    let mut pcur = Cursor::from_start(&plain);
    let r = next(&c, &pcur, receipt(&["plan"]), WITHOUT).await;
    assert_eq!(pcur.apply(&r), "execute");
    let refused_plain = next(&c, &pcur, unchanged, WITHOUT).await;
    assert_eq!(
        refused_plain.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused_plain.body
    );
}

/// Review 2 point 4: the gateway takes the opt-in mark from what the cell
/// really did on start, not from the client header. A non-opting flow
/// (`desktop-requirements`) or an older engine-25 cell does not mark the run,
/// so an older client can repeat its receipt without getting 422.
#[tokio::test]
async fn an_older_client_can_replay_when_the_cell_did_not_opt_in() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26p4", "seat-26p4", CellPool::Desktop)
            .await;

    // 1. Non-opting flow started by a capable client (`WITH`): cell does not opt it in.
    let req_start = json!({"workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r = post(&c, "/v1/workflows/start", req_start, WITH).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let cur = Cursor::from_start(&r);
    let mut clarify = receipt(&["plan"]);
    clarify["requirements"] = json!({"verdict": "clarify"});
    let first = next(&c, &cur, clarify.clone(), WITH).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["kind"], "await_human");
    // Repeating the receipt from an older client must replay (200), not 422.
    let replay = next(&c, &cur, clarify, WITHOUT).await;
    assert_eq!(
        replay.status,
        StatusCode::OK,
        "non-opting flow must not require approval_changes on replay: {}",
        replay.body
    );
    assert_eq!(replay.raw, first.raw);

    // 2. Engine-25 cell starting an approval-asking flow for a capable client (`WITH`):
    //    cell omits `approval_changes` on start, so older client can repeat its receipt.
    t.desktop[0].engine_25();
    let e25_start = json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
        "run_context": {"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}});
    let r25 = post(&c, "/v1/workflows/start", e25_start, WITH).await;
    assert_eq!(r25.status, StatusCode::OK, "{}", r25.body);
    let cur25 = Cursor::from_start(&r25);
    let step25 = next(&c, &cur25, receipt(&["plan"]), WITH).await;
    assert_eq!(step25.status, StatusCode::OK, "{}", step25.body);
    let replay25 = next(&c, &cur25, receipt(&["plan"]), WITHOUT).await;
    assert_eq!(
        replay25.status,
        StatusCode::OK,
        "engine-25 run must not require approval_changes on replay: {}",
        replay25.body
    );
    assert_eq!(replay25.raw, step25.raw);
}

/// Review 2 point 3 (gateway): both `/v1/workflows/active` and
/// `/v1/workflows/open` explicitly tell the cell `approval_changes: true|false`
/// from the client's declared capabilities.
#[tokio::test]
async fn active_and_open_runs_tell_the_cell_about_approval_changes() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let c =
        t.h.client_on("tenant-26p3", "seat-26p3", CellPool::Desktop)
            .await;
    let _ = c.start_v2("single-issue-cycle").await;

    for (caps, expected) in [(WITH, true), (WITHOUT, false)] {
        let a = post(&c, ACTIVE, json!({}), caps).await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        assert_eq!(told(&t, PATH_ACTIVE), expected);

        let o = post(&c, OPEN, json!({}), caps).await;
        assert_eq!(o.status, StatusCode::OK, "{}", o.body);
        assert_eq!(told(&t, PATH_OPEN), expected);
    }

    // No capability header at all still sends explicit `false`.
    let a0 = c.post(ACTIVE, json!({})).await;
    assert_eq!(a0.status, StatusCode::OK, "{}", a0.body);
    assert_eq!(told(&t, PATH_ACTIVE), false);
    let o0 = c.post(OPEN, json!({})).await;
    assert_eq!(o0.status, StatusCode::OK, "{}", o0.body);
    assert_eq!(told(&t, PATH_OPEN), false);
}
