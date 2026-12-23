//! A start may declare up to `MAX_CAPABILITIES` (64) capabilities, in the
//! body or in `x-tamma-client-capabilities`, end to end through Lite's
//! front, seat and engine; 65 are refused with `400`.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_protocol::{
    limits::{MAX_CAPABILITIES, MAX_CAPABILITY_CHARS},
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READS_STAGES, CAPABILITY_STAGE_PROMPTS,
    CLIENT_CAPABILITIES_HEADER,
};

/// What a current client must declare to start `sample-main`.
const REQUIRED: [&str; 3] = [
    CAPABILITY_OPTIONAL_MAX_TURNS,
    CAPABILITY_READS_STAGES,
    CAPABILITY_STAGE_PROMPTS,
];

/// `n` made-up names of `MAX_CAPABILITY_CHARS` characters each, distinct.
fn made_up(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            format!(
                "made_up_{i:0>w$}",
                w = MAX_CAPABILITY_CHARS - "made_up_".len()
            )
        })
        .collect()
}

/// A start with `capabilities` in the body and `header` as the only
/// capability header lines.
fn start(s: &Seat<'_>, t: &InProcess, capabilities: Vec<String>, header: &[String]) -> Resp {
    let mut req = s.request_as_old_client(
        "/v1/workflows/start",
        &json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2",
                "capabilities": capabilities}),
    );
    for line in header {
        req.headers
            .push((CLIENT_CAPABILITIES_HEADER.into(), line.clone()));
    }
    to_resp(t.send(req))
}

fn required() -> Vec<String> {
    REQUIRED.iter().map(|c| c.to_string()).collect()
}

fn refused(r: &Resp, why: &str) {
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.body["code"], "bad_request", "{}", r.body);
    assert!(
        r.body["message"].as_str().unwrap_or_default().contains(why),
        "{why}: {}",
        r.body
    );
}

fn started(r: &Resp) {
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body["run_token"] != Value::Null, "{}", r.body);
}

#[test]
fn sixty_four_capabilities_start_and_sixty_five_are_refused() {
    assert_eq!(MAX_CAPABILITIES, 64);
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-caps", "seat-caps");
    assert_eq!(s.register().status, 201);

    // Body: the 3 a start needs and 61 made-up names make 64.
    let body = |n| [required(), made_up(n)].concat();
    started(&start(&s, &t, body(61), &[]));
    refused(&start(&s, &t, body(62), &[]), "too many capabilities");

    // Header: 64 made-up names of the longest length, on one line or one
    // a line, beside the body's 3; 65 on one line break the header's byte
    // bound (2208 > 2176 bytes). This in-process harness keeps repeated
    // lines apart, and unknown names are not counted, so 65 lines here
    // would only be 2080 bytes. The deployed worker joins repeated lines
    // with ", " (`req.headers().entries()`), so there 65 lines arrive as
    // the one 2208-byte line refused below. The server caps the lines.
    started(&start(&s, &t, required(), &[made_up(64).join(", ")]));
    started(&start(&s, &t, required(), &made_up(64)));
    refused(
        &start(&s, &t, required(), &[made_up(65).join(", ")]),
        "capability header too long",
    );

    // Header: the 3 a start needs, 64 names in all, then 65.
    let header = |n| [required(), made_up(n)].concat().join(",");
    started(&start(&s, &t, vec![], &[header(61)]));
    let known = |n| vec![CAPABILITY_READS_STAGES; n].join(",");
    started(&start(&s, &t, required(), &[known(64)]));
    refused(
        &start(&s, &t, required(), &[known(65)]),
        "too many capabilities",
    );
}
