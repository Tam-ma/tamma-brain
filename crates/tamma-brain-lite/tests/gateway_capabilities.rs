//! Lite does not send `x-tamma-gateway-capabilities`: it takes none of the
//! fields named there. `refusal_tool_hash` is `tool_sha256` on a fact of a
//! `verification`, and Lite refuses every `verification`. A client keeps
//! what Full listed apart from Lite (docs/DESKTOP-CLIENT.md). Should Lite
//! take the field one day, it must list the name too.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_lite::LiteResponse;
use tamma_brain_protocol::GATEWAY_CAPABILITIES_HEADER;

fn lists_nothing(what: &str, r: &LiteResponse) {
    assert!(
        !r.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(GATEWAY_CAPABILITIES_HEADER)),
        "{what}: {:?}",
        r.headers
    );
}

#[test]
fn lite_refuses_a_verification_and_lists_no_capability() {
    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-caps", "seat-caps");
    assert_eq!(s.register().status, 201);
    let start = s.start_v2("sample-main");
    let run = Cursor::from_start(&start);
    let mut next = json!({"run_token": run.run_token, "step_seq": run.step_seq,
                          "stage_id": run.stage, "receipt": receipt(&["plan"])});
    let good = next.clone();
    let hash = "e".repeat(64);
    next["receipt"]["verification"] = json!({"refusal_id": "rf-0123456789abcdef",
        "dispute_id": "dp-0123456789abcdef", "verdict": "inconclusive",
        "facts": [{"code": "command_not_found", "tool_state": "absent", "tool_sha256": hash}],
        "measured_seq": 1, "evidence_sha256": hash, "allowed_outcomes": []});
    let send = |body: &Value| t.send(s.request("/v1/workflows/next-step", body));
    let r = send(&next);
    assert_eq!(r.status, 400);
    let body: Value = serde_json::from_slice(&r.body).expect("json");
    assert_eq!(body["message"], "bad request: unexpected_dispute", "{body}");
    lists_nothing("a refused verification", &r);
    let r = send(&good);
    assert_eq!(r.status, 200);
    lists_nothing("a step", &r);
    let r = send(&good);
    assert_eq!(r.status, 200);
    lists_nothing("a replay", &r);
    lists_nothing("the catalog", &t.send(s.catalog_request(Some("v2"), None)));
    let start = json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2"});
    let r = t.send(s.request("/v1/workflows/start", &start));
    assert_eq!(r.status, 200);
    lists_nothing("a start", &r);
}
