//! Client bodies with a repeated object key are refused: maps and `Value`
//! would keep the last one silently, so the cell would never see it.

use tamma_brain_protocol::{refuse_duplicate_keys, ERROR_DUPLICATE_KEY};

fn check(body: &str) -> Result<(), &'static str> {
    refuse_duplicate_keys(body.as_bytes())
}

#[test]
fn a_top_level_duplicate_is_refused() {
    assert_eq!(
        check(r#"{"status":"failed","status":"succeeded"}"#),
        Err(ERROR_DUPLICATE_KEY)
    );
}

#[test]
fn a_duplicate_inside_coding_is_refused() {
    let body = r#"{"run_token":"t","step_seq":1,"stage_id":"s","receipt":{"status":"succeeded",
        "coding":{"tests_written":1,"checks":[],"tests_written":2}}}"#;
    assert_eq!(check(body), Err(ERROR_DUPLICATE_KEY));
}

#[test]
fn a_duplicate_inside_an_array_of_objects_is_refused() {
    let body = r#"{"items":[{"id":"target-0","status":"succeeded"},
        {"id":"target-1","status":"failed","status":"succeeded"}]}"#;
    assert_eq!(check(body), Err(ERROR_DUPLICATE_KEY));
}

#[test]
fn an_escaped_spelling_of_the_same_key_is_a_duplicate() {
    assert_eq!(check(r#"{"a":1,"\u0061":2}"#), Err(ERROR_DUPLICATE_KEY));
    assert_eq!(
        check(r#"{"x":{"st\u0061tus":"failed","status":"ok"}}"#),
        Err(ERROR_DUPLICATE_KEY)
    );
}

#[test]
fn the_same_key_in_two_objects_is_fine() {
    let body = r#"{"a":{"id":1},"b":{"id":2},"c":[{"id":3},{"id":4}],"id":5}"#;
    assert_eq!(check(body), Ok(()));
}

#[test]
fn a_valid_receipt_passes() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/contract/brain-protocol-contract.v1.json"
    );
    let raw = std::fs::read(path).expect("read fixture");
    assert_eq!(refuse_duplicate_keys(&raw), Ok(()));
    let f: serde_json::Value = serde_json::from_slice(&raw).expect("parse");
    for r in f["receipts"].as_array().expect("receipts") {
        let body =
            serde_json::json!({"run_token": "t", "step_seq": 1, "stage_id": "s", "receipt": r});
        assert_eq!(refuse_duplicate_keys(body.to_string().as_bytes()), Ok(()));
    }
}

/// A walk that does not reach the end of the body is refused: whatever
/// stopped it (not JSON, a number out of range, trailing data), the typed
/// parse could still take what the walk never looked at.
#[test]
fn a_walk_that_does_not_finish_is_refused() {
    use tamma_brain_protocol::json_keys::ERROR_INVALID_JSON;
    assert_eq!(check("{\"a\":"), Err(ERROR_INVALID_JSON));
    assert_eq!(check("not json"), Err(ERROR_INVALID_JSON));
    assert_eq!(check("{} {}"), Err(ERROR_INVALID_JSON));
    // A number out of range in a field the typed parse ignores stops a
    // walk; the map after it names a key twice.
    let body = r#"{"receipt":{"x":1e400,"report":{"a":1,"a":2}}}"#;
    assert_eq!(check(body), Err(ERROR_INVALID_JSON));
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct Lenient {
        receipt: Inner,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct Inner {
        report: std::collections::BTreeMap<String, u32>,
    }
    // Without the check, a typed parse keeps the last `a`.
    assert!(serde_json::from_str::<Lenient>(body).is_ok());
}

#[test]
fn nesting_is_bounded() {
    use tamma_brain_protocol::json_keys::{ERROR_TOO_DEEP, MAX_JSON_DEPTH};
    let nest = |open: &str, close: &str, n: usize, inner: &str| {
        format!("{}{inner}{}", open.repeat(n), close.repeat(n))
    };
    assert_eq!(
        check(&nest("[", "]", MAX_JSON_DEPTH + 2, "")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(
        check(&nest(r#"{"a":"#, "}", MAX_JSON_DEPTH + 2, "1")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(check(&nest("[", "]", MAX_JSON_DEPTH, "")), Ok(()));
    assert_eq!(check(&nest("[", "]", MAX_JSON_DEPTH - 1, "{}")), Ok(()));
    // One more container is refused, empty or not, of either kind.
    assert_eq!(
        check(&nest("[", "]", MAX_JSON_DEPTH + 1, "")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(
        check(&nest("[", "]", MAX_JSON_DEPTH, "{}")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(
        check(&nest(r#"{"a":"#, "}", MAX_JSON_DEPTH, "{}")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(
        check(&nest(r#"{"a":"#, "}", MAX_JSON_DEPTH, "[]")),
        Err(ERROR_TOO_DEEP)
    );
    assert_eq!(
        check(&nest(r#"{"a":"#, "}", MAX_JSON_DEPTH - 1, "{}")),
        Ok(())
    );
}

/// A receipt whose `items` or `report` the typed parse refuses gets the
/// cell's code (Tamma #799, #800), as the cell would answer.
#[test]
fn malformed_receipt_values_get_the_cells_codes() {
    use tamma_brain_protocol::malformed_receipt_code;
    let body = |receipt: &str| {
        format!(r#"{{"run_token":"t","step_seq":1,"stage_id":"s","receipt":{receipt}}}"#)
    };
    for (receipt, code) in [
        (
            r#"{"status":"succeeded","report":{"met":-1}}"#,
            Some("invalid_report"),
        ),
        (
            r#"{"status":"succeeded","report":{"met":1.5}}"#,
            Some("invalid_report"),
        ),
        (
            r#"{"status":"succeeded","report":{"met":4294967296}}"#,
            Some("invalid_report"),
        ),
        (
            r#"{"status":"succeeded","report":{"met":[1]}}"#,
            Some("invalid_report"),
        ),
        (
            r#"{"status":"succeeded","report":{"met":null}}"#,
            Some("invalid_report"),
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","status":"done"}]}"#,
            Some("invalid_items"),
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","status":"failed","reason_code":"oops"}]}"#,
            Some("invalid_items"),
        ),
        // Fields the cell reads as null, then refuses as a list.
        (
            r#"{"status":"succeeded","items":[null]}"#,
            Some("invalid_items"),
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0"}]}"#,
            Some("invalid_items"),
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","status":null}]}"#,
            Some("invalid_items"),
        ),
        (
            r#"{"status":"succeeded","items":[{"status":"succeeded"}]}"#,
            Some("invalid_items"),
        ),
        (
            r#"{"status":"succeeded","items":[{"id":null,"status":"succeeded"}]}"#,
            Some("invalid_items"),
        ),
        // Not about a value: left to the typed parse's own message (the
        // cell's `invalid_body`), whatever else is wrong.
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","x":1}]}"#,
            None,
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","status":1}]}"#,
            None,
        ),
        (r#"{"status":"succeeded","items":[5]}"#, None),
        (
            r#"{"status":"succeeded","items":[null,{"id":"target-1","x":1}]}"#,
            None,
        ),
        (
            r#"{"status":"succeeded","items":[{"id":"target-0","status":"succeeded","x":1}]}"#,
            None,
        ),
        (r#"{"status":"succeeded","report":[]}"#, None),
        // A disputed refusal's closed sets (Tamma engine 22).
        (
            r#"{"status":"succeeded","verification":{"verdict":"sample"}}"#,
            Some("invalid_receipt"),
        ),
        (
            r#"{"status":"succeeded","verification":{"verdict":"lifted","facts":[{"code":"doc_match","kind":"sample"}]}}"#,
            Some("invalid_receipt"),
        ),
        (
            r#"{"status":"succeeded","verification":{"verdict":"lifted","facts":[{"code":"x"},{"code":"command_unavailable","tool_state":"sample"}]}}"#,
            Some("invalid_receipt"),
        ),
        (
            r#"{"status":"succeeded","verification":{"verdict":"lifted","facts":[{"code":"doc_match","kind":"design","tool_state":null}]}}"#,
            None,
        ),
        (
            r#"{"status":"succeeded","verification":{"verdict":1}}"#,
            None,
        ),
        (r#"{"status":"succeeded","verification":{"facts":5}}"#, None),
        (r#"{"status":"nope"}"#, None),
        (r#"{"status":"succeeded","report":{"met":1}}"#, None),
    ] {
        assert_eq!(
            malformed_receipt_code(body(receipt).as_bytes()),
            code,
            "{receipt}"
        );
    }
    assert_eq!(malformed_receipt_code(b"not json"), None);
    assert_eq!(malformed_receipt_code(br#"{"receipt":5}"#), None);
}
