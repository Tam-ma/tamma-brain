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
    assert_ne!(ok.status, 400, "{}", ok.body);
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
