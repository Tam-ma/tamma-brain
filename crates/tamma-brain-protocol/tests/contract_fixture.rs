//! The shared contract fixture (`schemas/contract/brain-protocol-contract.v1.json`)
//! round-trips exactly through the gateway's types: a field the gateway does
//! not read, or drops, fails here.

use std::collections::BTreeSet;

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use tamma_brain_protocol::{internal::InternalStep, EscalationDirective, ExactCall};

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/contract/brain-protocol-contract.v1.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
}

fn round_trips<T: DeserializeOwned + Serialize>(what: &str, v: &Value) {
    let parsed: T = serde_json::from_value(v.clone())
        .unwrap_or_else(|e| panic!("{what} does not parse: {e}\n{v}"));
    let back = serde_json::to_value(&parsed).expect("serialize");
    assert_eq!(&back, v, "{what} changed on the way through");
}

fn items<'a>(f: &'a Value, key: &str) -> &'a Vec<Value> {
    f[key].as_array().unwrap_or_else(|| panic!("{key} list"))
}

#[test]
fn every_exact_call_round_trips_unchanged() {
    let f = fixture();
    for (i, c) in items(&f, "exact_calls").iter().enumerate() {
        round_trips::<ExactCall>(&format!("exact_calls[{i}]"), c);
    }
}

#[test]
fn the_fixture_covers_every_call_type_the_gateway_reads() {
    let f = fixture();
    let in_fixture: BTreeSet<&str> = items(&f, "exact_calls")
        .iter()
        .map(|c| c["type"].as_str().expect("type"))
        .collect();
    let read: BTreeSet<&str> = ExactCall::TYPES.into_iter().collect();
    assert_eq!(in_fixture, read);
    // TYPES matches the enum itself.
    let schema = serde_json::to_value(schemars::schema_for!(ExactCall)).expect("schema");
    let in_enum: BTreeSet<String> = schema["oneOf"]
        .as_array()
        .expect("oneOf")
        .iter()
        .map(|alt| {
            alt["properties"]["type"]["enum"][0]
                .as_str()
                .expect("tag")
                .to_string()
        })
        .collect();
    assert_eq!(
        in_enum,
        read.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()
    );
}

#[test]
fn every_step_round_trips_unchanged() {
    let f = fixture();
    for (i, s) in items(&f, "steps").iter().enumerate() {
        round_trips::<InternalStep>(&format!("steps[{i}]"), s);
    }
}

#[test]
fn escalation_reason_codes_round_trip_unchanged() {
    let f = fixture();
    for (i, e) in items(&f, "escalations").iter().enumerate() {
        round_trips::<EscalationDirective>(&format!("escalations[{i}]"), e);
    }
}

#[test]
fn an_unknown_call_type_or_field_does_not_parse() {
    let f = fixture();
    let unknown = &f["unknown_exact_call"]["call"];
    assert!(serde_json::from_value::<ExactCall>(unknown.clone()).is_err());
    assert_eq!(
        serde_json::to_value(tamma_brain_protocol::ErrorCode::CellUnknownCallType).expect("code"),
        f["unknown_exact_call"]["error_code"]
    );
    let mut extra = items(&f, "exact_calls")[0].clone();
    extra["sample_future_field"] = Value::Bool(true);
    assert!(serde_json::from_value::<ExactCall>(extra).is_err());
}

#[test]
fn step_keys_match_the_type_and_the_fixture() {
    let schema = serde_json::to_value(schemars::schema_for!(InternalStep)).expect("schema");
    let in_type: BTreeSet<String> = schema["properties"]
        .as_object()
        .expect("properties")
        .keys()
        .cloned()
        .collect();
    let listed: BTreeSet<String> = InternalStep::KEYS.iter().map(|k| k.to_string()).collect();
    assert_eq!(in_type, listed, "InternalStep::KEYS");
    // The fullest fixture step uses every key, so a field Elsa adds to the
    // fixture fails here until the gateway reads it.
    let f = fixture();
    let in_fixture: BTreeSet<String> = items(&f, "steps")[0]
        .as_object()
        .expect("step")
        .keys()
        .cloned()
        .collect();
    assert_eq!(in_fixture, listed, "fixture steps[0]");
}

#[test]
fn a_duplicate_step_key_does_not_parse() {
    let f = fixture();
    let step = items(&f, "steps")[2].to_string();
    let doubled = step.replacen('{', r#"{"timeout_ms": 5, "timeout_ms": 6, "#, 1);
    assert!(serde_json::from_str::<InternalStep>(&doubled).is_err());
}

#[test]
fn every_receipt_round_trips_unchanged_and_results_are_checked() {
    let f = fixture();
    for (i, r) in items(&f, "receipts").iter().enumerate() {
        round_trips::<tamma_brain_protocol::StepReceipt>(&format!("receipts[{i}]"), r);
        if let Some(res) = r.get("result").and_then(Value::as_str) {
            assert!(tamma_brain_protocol::receipt_result_ok(res), "{res}");
        }
    }
    for bad in items(&f, "malformed_receipt_results") {
        let bad = bad.as_str().expect("string");
        assert!(!tamma_brain_protocol::receipt_result_ok(bad), "{bad:?}");
    }
}

#[test]
fn a_wait_with_named_choices_round_trips_unchanged() {
    use tamma_brain_protocol::internal::InternalAwaitHuman;
    let f = fixture();
    let wait = &f["waits"]["await_human"];
    round_trips::<InternalAwaitHuman>("waits.await_human", wait);
    for (i, w) in items(&f["waits"], "kinds").iter().enumerate() {
        round_trips::<InternalAwaitHuman>(&format!("waits.kinds[{i}]"), w);
    }
    let options = wait["options"].as_array().expect("options");
    assert!(options.len() <= 6);
    for o in options {
        assert!(o["label"].as_str().expect("label").chars().count() <= 40);
        assert!(!["approve", "deny", "retry", "abort"].contains(&o["id"].as_str().expect("id")));
    }
}

/// Every value of an enum the cell sends, read from the type's schema.
fn enum_values<T: schemars::JsonSchema>() -> BTreeSet<String> {
    let s = serde_json::to_value(schemars::schema_for!(T)).expect("schema");
    let mut out = BTreeSet::new();
    let mut take = |v: &Value| {
        for e in v["enum"].as_array().into_iter().flatten() {
            out.insert(e.as_str().expect("string").to_string());
        }
    };
    take(&s);
    for alt in s["oneOf"].as_array().into_iter().flatten() {
        take(alt);
    }
    out
}

/// Every string at `key` anywhere in `v`.
fn values_at(v: &Value, key: &str, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match x {
                    Value::String(s) if k == key => {
                        out.insert(s.clone());
                    }
                    Value::Array(a) if k == key => {
                        out.extend(a.iter().filter_map(Value::as_str).map(String::from));
                    }
                    _ => values_at(x, key, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| values_at(x, key, out)),
        _ => {}
    }
}

#[test]
fn every_enum_value_a_cell_sends_has_an_example() {
    use tamma_brain_protocol::{
        CheckSource, HumanWaitKind, HygieneOp, ImportanceLevel, ModelTier, ProjectProbeKind, Role,
        StepApprovalMode, StepKind,
    };
    let f = fixture();
    let sections = Value::Array(vec![
        f["exact_calls"].clone(),
        f["steps"].clone(),
        f["waits"].clone(),
    ]);
    let seen = |keys: &[&str]| {
        let mut out = BTreeSet::new();
        for k in keys {
            values_at(&sections, k, &mut out);
        }
        out
    };
    let check = |name: &str, want: BTreeSet<String>, keys: &[&str]| {
        let got = seen(keys);
        let missing: Vec<_> = want.difference(&got).collect();
        assert!(missing.is_empty(), "{name} without an example: {missing:?}");
    };
    check("role", enum_values::<Role>(), &["role"]);
    check(
        "tier",
        enum_values::<ModelTier>(),
        &["tier", "recommended_tier"],
    );
    check("step_kind", enum_values::<StepKind>(), &["step_kind"]);
    check(
        "importance",
        enum_values::<ImportanceLevel>(),
        &["importance"],
    );
    check(
        "approval mode",
        enum_values::<StepApprovalMode>(),
        &["mode"],
    );
    check("check source", enum_values::<CheckSource>(), &["source"]);
    check("probe", enum_values::<ProjectProbeKind>(), &["probes"]);
    check("hygiene action", enum_values::<HygieneOp>(), &["action"]);
    check("wait kind", enum_values::<HumanWaitKind>(), &["kind"]);
}
