//! Lite refuses a client body that names an object key twice, and a start
//! that declares `for_each` runs as before (Lite only passes capabilities).

mod common;

use common::*;
use serde_json::json;
use tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

/// POST `body` exactly as written.
fn post_text(t: &InProcess, s: &Seat<'_>, path: &str, body: &str) -> Resp {
    let mut req = s.request(path, &json!({}));
    req.body = body.as_bytes().to_vec();
    to_resp(t.send(req))
}

#[test]
fn a_repeated_key_is_refused_and_a_plain_body_passes() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-dk", "seat-dk");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-main");
    let cur = Cursor::from_start(&start);
    let token = cur.run_token.as_str().expect("token");
    let next = |receipt: &str| {
        format!(
            r#"{{"run_token":"{token}","step_seq":{},"stage_id":"{}","receipt":{receipt}}}"#,
            cur.step_seq, cur.stage
        )
    };
    for body in [
        next(r#"{"status":"failed","status":"succeeded"}"#),
        next(r#"{"status":"succeeded","coding":{"tests_written":1,"tests_written":2}}"#),
        next(
            r#"{"status":"succeeded","items":[{"id":"target-0","status":"failed","status":"succeeded"}]}"#,
        ),
        next(r#"{"status":"succeeded","notes":"a","not\u0065s":"b"}"#),
    ] {
        let r = post_text(&t, &s, "/v1/workflows/next-step", &body);
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert_eq!(r.body["code"], "bad_request", "{}", r.body);
        assert!(
            r.body["message"]
                .as_str()
                .expect("message")
                .contains("duplicate_key"),
            "{}",
            r.body
        );
    }
    // The same key in two objects passes, and the run goes on.
    let ok = post_text(
        &t,
        &s,
        "/v1/workflows/next-step",
        &next(r#"{"status":"succeeded","documents":[],"review_issues":[{"id":"a"},{"id":"b"}]}"#),
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(ok.body["decision"]["kind"].is_string(), "{}", ok.body);
}

/// The bodies Lite reads before the seat service does go through the same
/// check: the front's admin erase and admin revocation, which pick the
/// seat, and the run token that picks the pack version.
#[test]
fn early_readers_refuse_a_repeated_key_too() {
    use tamma_brain_lite::{front::Front, packs::Need, LiteRequest};
    let t = InProcess::new(Fixture::new(), 1);
    let admin = t.fixture.keys.admin_token.clone().expect("admin token");
    let front = Front::new(&t.fixture.settings);
    let request = |path: &str, bearer: &str, body: &str| LiteRequest {
        method: "POST".into(),
        path: path.into(),
        headers: vec![
            ("authorization".into(), format!("Bearer {bearer}")),
            ("content-type".into(), "application/json".into()),
        ],
        body: body.as_bytes().to_vec(),
    };
    for (path, good, twice) in [
        (
            tamma_brain_lite::seat::ERASE_PATH,
            r#"{"tenant_id":"tenant-e","seat_id":"seat-1"}"#,
            r#"{"tenant_id":"tenant-e","seat_id":"seat-1","note":"a","note":"b"}"#,
        ),
        (
            "/v1/devices/revoke",
            r#"{"device_id":"dev-1","tenant_id":"tenant-e","seat_id":"seat-1"}"#,
            r#"{"device_id":"dev-1","tenant_id":"tenant-e","seat_id":"seat-1","x":{"a":1,"a":2}}"#,
        ),
    ] {
        let Ok(seat) = front.seat_for(&request(path, &admin, good), 0) else {
            panic!("{path}: a good body is routed");
        };
        assert_eq!(seat, "tenant-e/seat-1", "{path}");
        let Err(refused) = front.seat_for(&request(path, &admin, twice), 0) else {
            panic!("{path}: a repeated key is refused");
        };
        assert_eq!(refused.status, 400, "{path}");
        let body: serde_json::Value = serde_json::from_slice(&refused.body).expect("json");
        assert!(
            body["message"]
                .as_str()
                .expect("message")
                .contains("duplicate_key"),
            "{path}: {body}"
        );
    }

    // The pack version comes from a token in a body read whole.
    let s = Seat::new(&t, &t.fixture.keys, "tenant-pv", "seat-pv");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-main");
    let cur = Cursor::from_start(&start);
    let token = cur.run_token.as_str().expect("token");
    // A whole body: one the seat service would not take picks no version.
    let rest = format!(
        r#""stage_id":{},"receipt":{}"#,
        json!(cur.stage),
        receipt(&["plan"])
    );
    let good = format!(r#"{{"run_token":"{token}","step_seq":1,{rest}}}"#);
    let twice = format!(r#"{{"run_token":"{token}","step_seq":1,"step_seq":2,{rest}}}"#);
    let need = |body: &str| {
        Need::of(
            &request("/v1/workflows/next-step", "x", body),
            &t.fixture.settings,
            &tamma_brain_lite::MemSeatStorage::default(),
        )
    };
    assert!(matches!(need(&good), Need::Run(..)));
    assert!(matches!(need(&twice), Need::Nothing));
}

#[test]
fn a_start_declaring_for_each_still_starts() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-fe", "seat-fe");
    assert_eq!(s.register().status, 201);
    let mut req = s.request(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2",
                "capabilities": ["for_each"]}),
    );
    for (k, v) in req.headers.iter_mut() {
        if k == CLIENT_CAPABILITIES_HEADER {
            v.push_str(",for_each");
        }
    }
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 200, "{}", r.body);
}
