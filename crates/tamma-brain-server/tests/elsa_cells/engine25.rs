//! Tamma engine 25, against the stand-in cell: `settled_by` on an `ask`
//! receipt of `desktop-requirements` reaches the cell, an unknown value as if
//! it was not there; and the client capability `requirements_settled_by`
//! reaches the cell on a start and on the catalog, and is not kept in the run
//! token.

use tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG;
use tamma_brain_protocol::{
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_REQUIREMENTS_SETTLED_BY, CLIENT_CAPABILITIES_HEADER,
    SEALED_STEP_CAPABILITIES,
};

use super::*;

const CONTEXT: &str = r#"{"device_id": "dev-1", "thread_id": "t-1", "origin": "chat"}"#;

fn start() -> Value {
    json!({"workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
        "run_context": serde_json::from_str::<Value>(CONTEXT).expect("json")})
}

#[tokio::test]
async fn settled_by_reaches_the_cell_and_an_unknown_value_does_not() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-sb", "seat-sb").await;
    for (sent, forwarded) in [
        (json!("answers"), json!("answers")),
        (json!("left_to_tamma"), json!("left_to_tamma")),
        (json!("guessed"), Value::Null),
        (json!(["answers"]), Value::Null),
        (Value::Null, Value::Null),
    ] {
        let started = owner.post("/v1/workflows/start", start()).await;
        assert_eq!(started.status, StatusCode::OK, "{}", started.body);
        let mut cur = Cursor::from_start(&started);
        let mut r = receipt(&["plan"]);
        r["requirements"] = json!({"questions": [], "settled_by": sent});
        cur.step(&owner, r).await;
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("step");
        let got = &hit.body["receipt"]["requirements"];
        assert_eq!(got["settled_by"], forwarded, "{sent}");
        assert_eq!(got.get("settled_by").is_none(), forwarded.is_null());
    }
}

#[tokio::test]
async fn requirements_settled_by_reaches_the_cell_and_is_not_sealed() {
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_REQUIREMENTS_SETTLED_BY));
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-sc", "seat-sc").await;
    let declared = |path: &str| {
        t.desktop[0].hits_on(path).pop().expect("hit").body["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_REQUIREMENTS_SETTLED_BY))
    };
    let header = format!("{CAPABILITY_OPTIONAL_MAX_TURNS}, {CAPABILITY_REQUIREMENTS_SETTLED_BY}");

    let mut body = start();
    body["capabilities"] = json!([
        CAPABILITY_OPTIONAL_MAX_TURNS,
        CAPABILITY_REQUIREMENTS_SETTLED_BY
    ]);
    let in_body = owner.post("/v1/workflows/start", body).await;
    assert_eq!(in_body.status, StatusCode::OK, "{}", in_body.body);
    assert!(declared(PATH_START));
    let claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(in_body.body["run_token"].as_str().expect("token"))
            .expect("claims");
    assert_eq!(claims.sealed_capabilities, 0, "nothing kept");

    let in_header = owner
        .post_with_headers(
            "/v1/workflows/start",
            start(),
            &[(CLIENT_CAPABILITIES_HEADER, &header)],
        )
        .await;
    assert_eq!(in_header.status, StatusCode::OK, "{}", in_header.body);
    assert!(declared(PATH_START));

    let c = owner
        .catalog_with(&[(CLIENT_CAPABILITIES_HEADER, &header)])
        .await;
    assert_eq!(c.status, StatusCode::OK, "{}", c.body);
    assert!(declared(PATH_WORKFLOW_CATALOG));
}
