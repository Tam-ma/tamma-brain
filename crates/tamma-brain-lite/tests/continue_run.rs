//! `POST /v1/lite/workflows/continue`: a seat goes on with its run after its
//! computer lost the last answer, by the run's id. The run does not move, and
//! from then on only the new token counts.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::store::{RUN_DATA_MAX_AGE_MS, RUN_DATA_RETENTION_MS};
use tamma_brain_protocol::LITE_CONTINUE_PATH;

const H: u64 = 3_600_000;

fn go_on(s: &Seat<'_>, run_id: &str) -> Resp {
    s.post(LITE_CONTINUE_PATH, json!({"run_id": run_id}))
}

/// The cursor of a run that goes on, and its answer.
fn goes_on(s: &Seat<'_>, run_id: &str) -> (Cursor, Value) {
    let r = go_on(s, run_id);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["outcome"], "continued", "{}", r.body);
    assert_eq!(r.body["run_id"], run_id);
    let next = r.body["next"].to_value();
    (cursor(&next["run_token"], &next["decision"]["body"]), next)
}

fn cursor(token: &Value, at: &Value) -> Cursor {
    Cursor {
        run_token: token.clone(),
        step_seq: at["step_seq"].as_u64().unwrap_or_default(),
        stage: at["stage_id"].as_str().unwrap_or_default().to_string(),
        action: None,
    }
}

fn started(s: &Seat<'_>, workflow: &str) -> (String, Cursor) {
    let r = s.start_v2(workflow);
    assert_eq!(r.status, 200, "{}", r.body);
    let id = r.body["run_id"].as_str().expect("run id").to_string();
    (id, Cursor::from_start(&r))
}

fn replaced(r: &Resp) {
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.body["code"], "conflict", "{}", r.body);
    assert_eq!(r.body["reason"], "token_replaced", "{}", r.body);
}

fn unknown(r: &Resp) {
    assert_eq!(r.status, 404, "{}", r.body);
}

fn blocked() -> Value {
    json!({"status": "blocked", "documents": []})
}

/// The made-up flows at v2, with `sample-fanout`.
fn with_parts(n_instances: usize) -> InProcess {
    let mut v: Value = serde_json::from_str(tamma_brain_core::sample::V1_0_0).expect("json");
    v["pack_id"] = json!("made");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        w["min_protocol"] = json!(2);
    }
    let f = Fixture::new();
    f.publish_with(2, &[("made@1.0.0", v.to_string())], |_| {});
    InProcess::new(f, n_instances)
}

/// A run of `sample-fanout` at its children: the parent and each child.
fn at_children(s: &Seat<'_>) -> (String, Cursor, Vec<(String, Cursor)>) {
    let (id, mut run) = started(s, "sample-fanout");
    let (mut kind, mut r) = run.step(s, receipt(&["plan"]));
    if kind == "execute" {
        (kind, r) = run.step(s, receipt(&["plan"]));
    }
    assert_eq!(kind, "spawn_sub_workflows", "{}", r.body);
    (id, run, children(&r.body.to_value()))
}

fn children(answer: &Value) -> Vec<(String, Cursor)> {
    let list = answer["decision"]["body"]["children"].as_array();
    let list = list.expect("children").iter();
    list.map(|c| {
        let id = c["child_run_id"].as_str().expect("id").to_string();
        (id, cursor(&c["child_run_token"], &c["directive"]))
    })
    .collect()
}

#[test]
fn the_same_step_is_given_again_and_only_the_new_token_counts() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-lc", "seat-1");
    assert_eq!(s.register().status, 201);
    let (id, first) = started(&s, "sample-main");
    let mut lost = first.clone();
    let (kind, answer) = lost.step(&s, receipt(&["plan"]));
    assert_eq!(kind, "execute");
    t.restart();

    let (mut cur, next) = goes_on(&s, &id);
    let (was, is) = (&answer.body["decision"]["body"], &next["decision"]["body"]);
    for same in ["step_id", "step_seq", "stage_id", "role", "exact_calls"] {
        assert_eq!(was[same], is[same], "{same}");
    }
    // Every token from before, also for an answer that is kept.
    replaced(&s.next(&first, receipt(&["plan"])));
    replaced(&s.next(&lost, receipt(&["test_report"])));
    replaced(&s.respond(json!({"run_token": lost.run_token, "resume_state": "interrupted"})));
    replaced(&s.events(&lost.run_token, 0));
    replaced(&s.post("/v1/workflows/cancel", json!({"run_token": lost.run_token})));

    let kinds = event_kinds(&s.events(&cur.run_token, 0).body);
    assert_eq!(kinds.last().map(String::as_str), Some("run.continued"));
    let before = cur.step_seq;
    assert_eq!(cur.step(&s, receipt(&["test_report"])).0, "execute");
    assert_eq!(cur.step_seq, before + 1);
}

#[test]
fn another_computer_takes_the_run_over() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-lc", "seat-2");
    assert_eq!(s.register().status, 201);
    let laptop = s.other_device(k, "dev-laptop");
    assert_eq!(enrol(&s, &laptop).status, 201);
    let (id, _) = started(&s, "sample-main");
    let (here, _) = goes_on(&s, &id);
    let (mut there, _) = goes_on(&laptop, &id);
    replaced(&s.next(&here, receipt(&["plan"])));
    assert_eq!(there.step(&laptop, receipt(&["plan"])).0, "execute");
}

/// Registers `new` with the approval of `s`'s device.
fn enrol(s: &Seat<'_>, new: &Seat<'_>) -> Resp {
    use tamma_brain_core::{auth::client, util::b64e};
    let path = "/v1/devices/register";
    let key = new.device.verifying_key();
    let body = json!({"device_id": new.device_id, "public_key": b64e(key.as_bytes())});
    let mut req = new.request(path, &body);
    let (id, at) = (&new.device_id, s.t.now());
    let approval = client::dpop_authorizer_proof(
        &s.device,
        &s.device_id,
        "POST",
        path,
        &new.bearer,
        at,
        id,
        &key,
    );
    req.headers.push((
        tamma_brain_protocol::DPOP_AUTHORIZER_HEADER.into(),
        approval,
    ));
    to_resp(s.t.send(req))
}

/// A question has no end: the run is there past every time a run's data is
/// otherwise deleted, and once answered those times count again.
#[test]
fn a_run_that_waits_for_a_person_is_kept_until_the_answer() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-3");
    assert_eq!(s.register().status, 201);
    let (id, mut run) = started(&s, "sample-main");
    let (kind, r) = run.step(&s, blocked());
    assert_eq!(kind, "await_human");
    let wait = r.body["decision"]["body"].clone();
    for hours in [1, 23, 22, 120, 24 * 30] {
        t.advance(hours * H);
        t.fire_alarms();
        s.refresh(k);
        let (again, next) = goes_on(&s, &id);
        assert_eq!(next["decision"]["body"], wait, "after {hours} h more");
        run.run_token = again.run_token;
    }
    let r = s.respond(
        json!({"run_token": run.run_token, "wait_id": wait["wait_id"],
                             "choice": "retry", "answered_by": "user"}),
    );
    assert_eq!(run.apply(&r), "execute", "{}", r.body);

    t.advance(RUN_DATA_RETENTION_MS - H);
    t.fire_alarms();
    s.refresh(k);
    goes_on(&s, &id);
    // Going on moved nothing, but the run was heard of.
    t.advance(RUN_DATA_RETENTION_MS + H);
    t.fire_alarms();
    s.refresh(k);
    unknown(&go_on(&s, &id));
    let left = t.storage("tenant-lc/seat-3").run_state();
    assert!(!left.iter().any(|l| l.starts_with("head")), "{left:?}");
}

/// However often it is heard of, a run at a step is not kept past its age.
#[test]
fn a_run_at_a_step_has_the_age_every_run_has() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-4");
    assert_eq!(s.register().status, 201);
    let (id, _) = started(&s, "sample-main");
    let mut age = 0;
    while age + 24 * H < RUN_DATA_MAX_AGE_MS {
        t.advance(24 * H);
        age += 24 * H;
        t.fire_alarms();
        s.refresh(k);
        goes_on(&s, &id);
    }
    t.advance(24 * H);
    t.fire_alarms();
    s.refresh(k);
    unknown(&go_on(&s, &id));
}

#[test]
fn anyone_else_gets_the_answer_for_a_run_that_does_not_exist() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-lc", "seat-5");
    assert_eq!(s.register().status, 201);
    let (id, mut run) = started(&s, "sample-main");
    for (tenant, seat) in [("tenant-lc", "seat-6"), ("tenant-other", "seat-5")] {
        let other = Seat::new(&t, k, tenant, seat);
        assert_eq!(other.register().status, 201);
        let theirs = go_on(&other, &id);
        let none = go_on(&other, "0190a5a8-0000-7000-8000-000000000000");
        unknown(&theirs);
        assert_eq!(theirs.body, none.body);
    }
    assert_eq!(go_on(&s, "run-1").status, 400);
    assert_eq!(run.step(&s, receipt(&["plan"])).0, "execute");
}

#[test]
fn a_run_that_is_over_says_how_and_keeps_nothing_of_the_request() {
    let t = InProcess::new(Fixture::new(), 1);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-lc", "seat-7");
    assert_eq!(s.register().status, 201);
    let (cancelled, run) = started(&s, "sample-main");
    let r = s.post("/v1/workflows/cancel", json!({"run_token": run.run_token}));
    assert_eq!(r.status, 200, "{}", r.body);

    let mut run = at_push(&s, k);
    let tokens = t.fixture.settings.token_codec().expect("codec");
    let claims = |v: &Value| {
        let token = v.as_str().expect("token");
        tokens.open_unchecked_expiry(token).expect("claims")
    };
    let done = claims(&run.run_token).run_id.to_string();
    let mut kind = run.step(&s, action_receipt("push", "done")).0;
    if kind == "execute" {
        kind = run.step(&s, action_receipt("open_pull_request", "done")).0;
    }
    assert_eq!(kind, "complete");

    for (id, how) in [
        (
            &cancelled,
            json!({"ended": "halt", "ended_code": "cancelled"}),
        ),
        (&done, json!({"ended": "complete"})),
    ] {
        let r = go_on(&s, id);
        assert_eq!(r.status, 200, "{}", r.body);
        let mut want = json!({"protocol_version": "v2", "run_id": id, "outcome": "already_ended"});
        for (k, v) in how.as_object().expect("map") {
            want[k] = v.clone();
        }
        assert_eq!(r.body, want);
        use tamma_brain_lite::SeatStorage;
        let kept = t.storage("tenant-lc/seat-7").head_get(id);
        let kept = kept.expect("read").expect("head");
        assert_eq!(claims(&json!(kept.token)).issue.title, "");
    }
}

/// A parent goes on with its parts, and each part also by its own id.
#[test]
fn a_parent_and_its_parts_go_on() {
    let t = with_parts(2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-8");
    assert_eq!(s.register().status, 201);
    let (id, parent, parts) = at_children(&s);
    assert!(parts.len() >= 2, "{}", parts.len());
    let (own, _) = goes_on(&s, &parts[0].0);
    assert_eq!(
        (own.step_seq, &own.stage),
        (parts[0].1.step_seq, &parts[0].1.stage)
    );

    let (mut parent_now, next) = goes_on(&s, &id);
    let mut again = children(&next);
    let ids = |l: &[(String, Cursor)]| l.iter().map(|c| c.0.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&again), ids(&parts));
    replaced(&s.next(&parent, receipt(&["plan"])));
    replaced(&s.next(&own, receipt(&["plan"])));
    replaced(&s.next(&parts[1].1, receipt(&["plan"])));

    // One part waits for a person: it holds the parent too, for months.
    let (kind, r) = again[0].1.step(&s, blocked());
    assert_eq!(kind, "await_human");
    let wait = r.body["decision"]["body"]["wait_id"].clone();
    let mut proofs = Vec::new();
    let finish = |s: &Seat<'_>, part: &mut Cursor| {
        let (kind, r) = part.step(s, receipt(&["patch"]));
        assert_eq!(kind, "complete", "{}", r.body);
        r.body["run_token"].clone()
    };
    for (id, part) in &mut again[1..] {
        proofs.push((id.clone(), finish(&s, part)));
    }
    t.advance(24 * 60 * H);
    t.fire_alarms();
    s.refresh(k);
    let (now, next) = goes_on(&s, &id);
    parent_now.run_token = now.run_token;
    let body = &next["decision"]["body"];
    assert_eq!(body["children"], json!([]), "{body}");
    let states = body["child_states"].as_array().expect("states");
    let state = |i: usize| states[i]["state"].as_str().expect("state");
    assert_eq!((state(0), state(1)), ("waiting_for_person", "ended"));
    assert_eq!(states[0].get("completion_proof"), None);
    assert_eq!(states[1]["outcome"], "completed");
    // What the first computer lost with the part's last answer.
    proofs[0].1 = Body::from(states[1]["completion_proof"].clone());

    // The part's older token stopped with the parent's.
    let answer = |token: &Value| json!({"run_token": token, "wait_id": wait, "choice": "retry", "answered_by": "user"});
    replaced(&s.respond(answer(&again[0].1.run_token)));
    let (mut part, _) = goes_on(&s, &parts[0].0);
    let r = s.respond(answer(&part.run_token));
    assert_eq!(part.apply(&r), "execute", "{}", r.body);
    proofs.push((parts[0].0.clone(), finish(&s, &mut part)));
    let mut joined = receipt(&[]);
    joined["child_summaries"] = proofs
        .iter()
        .map(|(id, p)| json!({"child_run_id": id, "outcome": "completed", "completion_proof": p}))
        .collect();
    let (kind, r) = parent_now.step(&s, joined);
    assert_ne!(kind, "spawn_sub_workflows", "{}", r.body);
}

/// One part waits for a person and another is at a step: the parent needs
/// both, so both are kept.
#[test]
fn a_part_beside_a_waiting_one_is_kept() {
    let t = with_parts(2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-11");
    assert_eq!(s.register().status, 201);
    let (id, _, mut parts) = at_children(&s);
    assert_eq!(parts[0].1.step(&s, blocked()).0, "await_human");
    t.advance(24 * 60 * H);
    t.fire_alarms();
    s.refresh(k);
    let (_, next) = goes_on(&s, &id);
    let mut given = children(&next);
    assert_eq!(given[0].0, parts[1].0, "{next}");
    let (kind, r) = given[0].1.step(&s, receipt(&["patch"]));
    assert_eq!(kind, "complete", "{}", r.body);
}

/// A token that was left behind says so also when it is past its own time:
/// its computer must not take the run back by itself.
#[test]
fn an_older_token_says_that_it_was_replaced_also_past_its_time() {
    let t = with_parts(1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-12");
    assert_eq!(s.register().status, 201);
    let (id, old) = started(&s, "sample-fanout");
    goes_on(&s, &id);
    t.advance(5 * H);
    s.refresh(k);
    replaced(&s.next(&old, receipt(&["plan"])));
}

/// Nobody waits for a part of a run that is over, so it is deleted.
#[test]
fn a_waiting_part_of_a_cancelled_run_is_not_kept() {
    let t = with_parts(1);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-lc", "seat-9");
    assert_eq!(s.register().status, 201);
    let (_, parent, mut parts) = at_children(&s);
    assert_eq!(parts[0].1.step(&s, blocked()).0, "await_human");
    let r = s.post(
        "/v1/workflows/cancel",
        json!({"run_token": parent.run_token}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    t.advance(49 * H);
    t.fire_alarms();
    s.refresh(k);
    unknown(&go_on(&s, &parts[0].0));
    assert_eq!(t.alarm("tenant-lc/seat-9"), None);
}

#[test]
fn it_can_be_asked_twenty_times_at_once() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-lc", "seat-10");
    assert_eq!(s.register().status, 201);
    let (id, _) = started(&s, "sample-main");
    let mut refused = 0;
    for _ in 0..30 {
        let body = json!({"run_id": id});
        let r = to_resp(t.send(s.request(LITE_CONTINUE_PATH, &body)));
        refused += u32::from(r.status == 429);
    }
    assert!((8..=10).contains(&refused), "{refused}");
}
