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

/// Not JSON at all is for the typed parse to report, with its own message.
#[test]
fn malformed_json_is_left_to_the_parser() {
    assert_eq!(check("{\"a\":"), Ok(()));
    assert_eq!(check("not json"), Ok(()));
}

#[test]
fn nesting_is_bounded() {
    use tamma_brain_protocol::json_keys::{ERROR_TOO_DEEP, MAX_JSON_DEPTH};
    let deep = format!(
        "{}{}",
        "[".repeat(MAX_JSON_DEPTH + 2),
        "]".repeat(MAX_JSON_DEPTH + 2)
    );
    assert_eq!(check(&deep), Err(ERROR_TOO_DEEP));
    let deep = format!(
        "{}1{}",
        r#"{"a":"#.repeat(MAX_JSON_DEPTH + 2),
        "}".repeat(MAX_JSON_DEPTH + 2)
    );
    assert_eq!(check(&deep), Err(ERROR_TOO_DEEP));
    let ok = format!(
        "{}{}",
        "[".repeat(MAX_JSON_DEPTH),
        "]".repeat(MAX_JSON_DEPTH)
    );
    assert_eq!(check(&ok), Ok(()));
}
