//! Tamma engine 23 (#889): `tool_sha256` on a fact of a verification, which
//! the cell gets, and `accepted_open_findings` beside an ending, which the
//! client gets. The examples are the shared contract file's.

use serde_json::{json, Value};
use tamma_brain_protocol::{
    internal::InternalCellDirectiveResponse, NextStepResponse, StepReceipt,
};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../schemas/contract/brain-protocol-contract.v1.json"
    ))
    .expect("fixture")
}

/// The contract's receipt whose verification names a missing tool.
fn receipt_with_a_tool(f: &Value) -> Value {
    f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .find(|r| {
            r["verification"]["facts"]
                .as_array()
                .is_some_and(|facts| facts.iter().any(|f| f["tool_sha256"].is_string()))
        })
        .expect("a receipt with tool_sha256")
        .clone()
}

#[test]
fn the_contracts_engine_23_examples_round_trip() {
    let f = fixture();
    let receipt = receipt_with_a_tool(&f);
    let read: StepReceipt = serde_json::from_value(receipt.clone()).expect("receipt");
    assert!(read.refusals().is_valid());
    assert_eq!(serde_json::to_value(read).expect("json"), receipt);

    let ended = &f["full"]["cell_ended_response"];
    assert_eq!(
        ended["accepted_open_findings"],
        json!(["review", "confirm"])
    );
    let read: InternalCellDirectiveResponse =
        serde_json::from_value(ended.clone()).expect("ending");
    assert_eq!(&serde_json::to_value(read).expect("json"), ended);
}

/// The cell counts a `tool_sha256` in any other spelling, or on a fact about
/// something else, as absent and takes the receipt. So does the gateway:
/// it reads the receipt and passes the value on as it came.
#[test]
fn a_tool_sha256_the_cell_ignores_is_no_reason_to_refuse() {
    let base = receipt_with_a_tool(&fixture());
    let at = base["verification"]["facts"]
        .as_array()
        .expect("facts")
        .iter()
        .position(|f| f["tool_sha256"].is_string())
        .expect("fact");
    for value in ["", "abc", &"E".repeat(64), &"e".repeat(65), "not a hash"] {
        let mut r = base.clone();
        r["verification"]["facts"][at]["tool_sha256"] = json!(value);
        // On a fact that names no missing tool as well.
        r["verification"]["facts"][0]["tool_sha256"] = json!(value);
        let read: StepReceipt = serde_json::from_value(r.clone()).expect("receipt");
        assert!(read.refusals().is_valid(), "{value}");
        assert_eq!(serde_json::to_value(read).expect("json"), r);
    }
    // `null` says the same as nothing.
    let mut r = base.clone();
    r["verification"]["facts"][at]["tool_sha256"] = Value::Null;
    let read: StepReceipt = serde_json::from_value(r).expect("receipt");
    assert!(read.refusals().is_valid());
}

/// Whatever `accepted_open_findings` holds, the cell's answer reads.
#[test]
fn a_malformed_list_does_not_lose_the_cells_answer() {
    let ended = fixture()["full"]["cell_ended_response"].clone();
    for value in [
        json!(null),
        json!([]),
        json!("review"),
        json!([1]),
        json!({"a": 1}),
    ] {
        let mut v = ended.clone();
        v["accepted_open_findings"] = value.clone();
        serde_json::from_value::<InternalCellDirectiveResponse>(v)
            .unwrap_or_else(|e| panic!("{value}: {e}"));
    }
}

/// A response without the field has none on the wire, as before engine 23.
#[test]
fn an_ending_without_the_list_is_unchanged() {
    let v = json!({"protocol_version": "v2", "run_token": "made-up",
                   "decision": {"kind": "halt", "body": {"code": "cancelled", "message": "cancelled"}}});
    let read: NextStepResponse = serde_json::from_value(v.clone()).expect("response");
    assert_eq!(read.accepted_open_findings, None);
    assert_eq!(serde_json::to_value(read).expect("json"), v);
}
