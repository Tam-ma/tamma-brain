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
    // The fixture steps together use every key, so a field Elsa adds to the
    // fixture fails here until the gateway reads it. `steps[0]` uses every
    // key but `after_calls`, which a step with `for_each` never has (Tamma
    // #803), and those of later engines, which later steps add: the entries
    // a cell has pinned never change.
    let f = fixture();
    let keys_of =
        |s: &Value| -> BTreeSet<String> { s.as_object().expect("step").keys().cloned().collect() };
    let in_fixture: BTreeSet<String> = items(&f, "steps").iter().flat_map(keys_of).collect();
    assert_eq!(in_fixture, listed, "fixture steps");
    let mut fullest = keys_of(&items(&f, "steps")[0]);
    for later in [
        "after_calls",
        "seats",
        "pass",
        "count_targets",
        "prompt",
        "read_only",
        "refusal",
        "accepts_action_outcomes",
        "accepts_checks_absent",
    ] {
        fullest.insert(later.into());
    }
    assert_eq!(fullest, listed, "fixture steps[0]");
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
        // Tagged enums: each alternative names its tag.
        if let Some(tag) = v.pointer("/properties/kind/enum/0").and_then(Value::as_str) {
            out.insert(tag.to_string());
        }
    };
    take(&s);
    for alt in s["oneOf"].as_array().into_iter().flatten() {
        take(alt);
    }
    out
}

fn name<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v).expect("ser") {
        Value::String(s) => s,
        Value::Object(m) => m["kind"].as_str().expect("kind").to_string(),
        other => panic!("not an enum value: {other}"),
    }
}

/// Every enum value, by type, that the typed fixture examples use.
#[derive(Default)]
struct Seen(std::collections::BTreeMap<&'static str, BTreeSet<String>>);

impl Seen {
    fn add<T: Serialize>(&mut self, ty: &'static str, v: &T) {
        self.0.entry(ty).or_default().insert(name(v));
    }

    fn call(&mut self, c: &ExactCall) {
        match c {
            ExactCall::ProviderTurn { role, tier, .. } => {
                self.add("role", role);
                self.add("tier", tier);
            }
            ExactCall::VerifyGate { checks, .. } => {
                for c in checks.iter().flatten() {
                    self.add("check_source", &c.source);
                }
            }
            ExactCall::ProjectProbe { probes } => {
                for p in probes {
                    self.add("probe", p);
                }
            }
            ExactCall::HygieneAction { action } => self.add("hygiene_action", action),
            _ => {}
        }
    }

    fn step(&mut self, s: &InternalStep) {
        self.add("role", &s.role);
        self.add("tier", &s.recommended_tier);
        for c in &s.exact_calls {
            self.call(c);
        }
        let x = &s.extras;
        if let Some(k) = &x.step_kind {
            self.add("step_kind", k);
        }
        if let Some(n) = &x.narration {
            self.add("importance", &n.importance);
        }
        if let Some(a) = &x.approval_policy {
            self.add("approval_mode", &a.mode);
        }
        if let Some(e) = &x.for_each {
            self.add("for_each_mode", &e.mode);
            self.add("for_each_on_error", &e.on_error);
        }
        for r in x.seats.iter().flatten() {
            self.add("role", r);
        }
        if let Some(p) = &x.pass {
            self.add("seats_pass", p);
        }
        for c in &x.accepts_checks_absent {
            self.add("absent_check", c);
        }
    }

    fn receipt(&mut self, r: &tamma_brain_protocol::StepReceipt) {
        for c in r.calls.iter().flatten() {
            self.add("call_status", &c.status);
        }
        if let Some(c) = &r.reason_code {
            self.add("fill_reason", c);
        }
        for i in r.items.iter().flatten() {
            self.add("target_status", &i.status);
            if let Some(c) = &i.reason_code {
                self.add("target_reason", c);
            }
        }
        for c in &r.checks_absent {
            self.add("absent_check", c);
        }
    }

    fn doc(&mut self, d: &Option<tamma_brain_protocol::DocumentSummary>) {
        if let Some(d) = d {
            self.add("document_kind", &d.kind);
        }
    }

    fn decision(&mut self, d: &tamma_brain_protocol::internal::InternalCellDecision) {
        use tamma_brain_protocol::internal::InternalCellDecision as D;
        self.add("decision", d);
        match d {
            D::Execute(s) => self.step(s),
            D::Complete(Some(b)) => {
                self.doc(&b.document);
                self.doc(&b.fix);
                self.doc(&b.regression_test);
            }
            D::Halt(h) => self.add("halt_code", &h.code),
            D::SpawnSubWorkflows {
                children,
                child_states,
                for_each,
                ..
            } => {
                if let Some(e) = for_each {
                    self.add("for_each_mode", &e.mode);
                    self.add("for_each_on_error", &e.on_error);
                }
                for c in child_states.iter().flatten() {
                    self.add("child_state", &c.state);
                }
                for c in children {
                    self.add("role", &c.role);
                    self.step(&c.step);
                }
            }
            D::AwaitHuman(w) => self.add("wait_kind", &w.kind),
            D::NotDelivered(Some(b)) => self.add("not_delivered_reason", &b.reason_code),
            _ => {}
        }
    }
}

fn parse<T: DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{e}: {v}"))
}

#[test]
fn every_decision_and_run_context_round_trips_unchanged() {
    let f = fixture();
    for (i, d) in items(&f, "decisions").iter().enumerate() {
        round_trips::<tamma_brain_protocol::internal::InternalCellDecision>(
            &format!("decisions[{i}]"),
            d,
        );
    }
    for (i, c) in items(&f, "run_contexts").iter().enumerate() {
        round_trips::<tamma_brain_protocol::RunContext>(&format!("run_contexts[{i}]"), c);
    }
}

/// Values are read from the typed examples (a call's `action` counts as a
/// hygiene action only on a `hygiene_action` call), and compared with every
/// value of each type a cell can send.
#[test]
fn every_enum_value_a_cell_sends_has_an_example() {
    use tamma_brain_protocol::{
        internal::{InternalActiveRun, InternalAwaitHuman, InternalCellDecision},
        CheckSource, ChildRunState, DocumentKind, ForEachMode, ForEachOnError, HaltCode,
        HumanWaitKind, HygieneOp, ImportanceLevel, ModelTier, ProjectProbeKind, Role, RunContext,
        RunOrigin, StepApprovalMode, StepKind, TargetReasonCode, TargetStatus,
    };
    use tamma_brain_protocol::{
        AbsentCheck, CallStatus, FillReasonCode, NotDeliveredReason, SeatsPass,
    };
    let f = fixture();
    let mut seen = Seen::default();
    for c in items(&f, "exact_calls") {
        seen.call(&parse(c));
    }
    for s in items(&f, "steps") {
        seen.step(&parse(s));
    }
    for w in std::iter::once(&f["waits"]["await_human"]).chain(items(&f["waits"], "kinds")) {
        let w: InternalAwaitHuman = parse(w);
        seen.add("wait_kind", &w.kind);
    }
    for d in items(&f, "decisions") {
        seen.decision(&parse::<InternalCellDecision>(d));
    }
    for c in items(&f, "run_contexts") {
        seen.add("run_origin", &parse::<RunContext>(c).origin);
    }
    for r in items(&f, "receipts") {
        seen.receipt(&parse(r));
    }
    for r in items(&f, "active_runs") {
        let r: InternalActiveRun = parse(r);
        for c in r.child_states.iter().flatten() {
            seen.add("child_state", &c.state);
        }
    }
    let want: [(&str, BTreeSet<String>); 24] = [
        ("role", enum_values::<Role>()),
        ("tier", enum_values::<ModelTier>()),
        ("step_kind", enum_values::<StepKind>()),
        ("importance", enum_values::<ImportanceLevel>()),
        ("approval_mode", enum_values::<StepApprovalMode>()),
        ("check_source", enum_values::<CheckSource>()),
        ("probe", enum_values::<ProjectProbeKind>()),
        ("hygiene_action", enum_values::<HygieneOp>()),
        ("wait_kind", enum_values::<HumanWaitKind>()),
        ("halt_code", enum_values::<HaltCode>()),
        ("document_kind", enum_values::<DocumentKind>()),
        ("run_origin", enum_values::<RunOrigin>()),
        ("decision", enum_values::<InternalCellDecision>()),
        ("child_state", enum_values::<ChildRunState>()),
        ("for_each_mode", enum_values::<ForEachMode>()),
        ("for_each_on_error", enum_values::<ForEachOnError>()),
        ("target_status", enum_values::<TargetStatus>()),
        ("target_reason", enum_values::<TargetReasonCode>()),
        ("call_status", enum_values::<CallStatus>()),
        ("fill_reason", enum_values::<FillReasonCode>()),
        ("not_delivered_reason", enum_values::<NotDeliveredReason>()),
        ("seats_pass", enum_values::<SeatsPass>()),
        ("absent_check", enum_values::<AbsentCheck>()),
        (
            "call_type",
            ExactCall::TYPES.iter().map(|s| s.to_string()).collect(),
        ),
    ];
    for c in items(&f, "exact_calls") {
        seen.0
            .entry("call_type")
            .or_default()
            .insert(c["type"].as_str().expect("type").to_string());
    }
    for (ty, all) in want {
        assert!(!all.is_empty(), "{ty}: no values read from the schema");
        let got = seen.0.get(ty).cloned().unwrap_or_default();
        let missing: Vec<_> = all.difference(&got).collect();
        assert!(missing.is_empty(), "{ty} without an example: {missing:?}");
    }
}

#[test]
fn active_runs_round_trip_unchanged() {
    let f = fixture();
    for (i, r) in items(&f, "active_runs").iter().enumerate() {
        round_trips::<tamma_brain_protocol::internal::InternalActiveRun>(
            &format!("active_runs[{i}]"),
            r,
        );
    }
}

/// `child_states` is a closed set: a state the gateway does not know
/// refuses the whole answer, on a spawn and on an active run.
#[test]
fn an_unknown_child_state_does_not_parse() {
    use tamma_brain_protocol::internal::{InternalActiveRun, InternalCellDecision};
    let f = fixture();
    let spawn = items(&f, "decisions")
        .iter()
        .find(|d| d["body"].get("child_states").is_some())
        .expect("a sub_flow spawn");
    let mut bad = spawn.clone();
    bad["body"]["child_states"][0]["state"] = Value::from("paused");
    assert!(serde_json::from_value::<InternalCellDecision>(bad).is_err());
    let mut bad = items(&f, "active_runs")[0].clone();
    bad["child_states"][0]["state"] = Value::from("Running");
    assert!(serde_json::from_value::<InternalActiveRun>(bad).is_err());
}

#[test]
fn every_complete_names_its_stage() {
    let f = fixture();
    for d in items(&f, "decisions")
        .iter()
        .filter(|d| d["kind"] == "complete")
    {
        assert!(d["body"]["stage_id"].is_string(), "{d}");
    }
}

/// Tamma AI Lite's answers: the workflow catalog and a start that says
/// whether its flow delivers the change.
#[test]
fn lite_answers_round_trip_unchanged() {
    use tamma_brain_protocol::{StartRunResponse, WorkflowCatalogResponse};
    let f = fixture();
    let catalog = &f["lite"]["workflow_catalog"];
    round_trips::<WorkflowCatalogResponse>("lite.workflow_catalog", catalog);
    let entries = items(catalog, "workflows");
    assert!(entries.iter().any(|w| w["available"] == true));
    assert!(entries
        .iter()
        .any(|w| w["available"] == false && w["unavailable_reason"].is_string()));
    let start = &f["lite"]["start_run_response"];
    round_trips::<StartRunResponse>("lite.start_run_response", start);
    assert!(start["delivers_changes"].is_boolean());
}

/// The Full gateway's catalog, the cell's catalog request and answer it is
/// made from, and a cell start answer that says `delivers_changes`.
#[test]
fn full_answers_round_trip_unchanged() {
    use tamma_brain_protocol::{
        internal::{
            InternalCellCatalogRequest, InternalCellCatalogResponse, InternalCellDirectiveResponse,
        },
        WorkflowCatalogResponse, WORKFLOW_UNAVAILABLE_REASON,
    };
    let f = fixture();
    let full = &f["full"];
    round_trips::<InternalCellCatalogRequest>(
        "full.cell_catalog_request",
        &full["cell_catalog_request"],
    );
    round_trips::<InternalCellCatalogResponse>(
        "full.cell_catalog_response",
        &full["cell_catalog_response"],
    );
    let catalog = &full["workflow_catalog"];
    round_trips::<WorkflowCatalogResponse>("full.workflow_catalog", catalog);
    let entries = items(catalog, "workflows");
    assert!(entries.iter().all(|w| w["tier"] == "full"));
    assert!(entries.iter().any(|w| w["available"] == true));
    assert!(
        entries
            .iter()
            .any(|w| w["available"] == false
                && w["unavailable_reason"] == WORKFLOW_UNAVAILABLE_REASON)
    );
    // The public list is the cell's, sorted by id.
    let ids = |list: &Vec<Value>| -> Vec<String> {
        list.iter()
            .map(|w| w["id"].as_str().expect("id").to_string())
            .collect()
    };
    let mut cell_ids = ids(items(&full["cell_catalog_response"], "workflows"));
    cell_ids.sort();
    assert_eq!(ids(entries), cell_ids);
    let start = &full["cell_start_response"];
    round_trips::<InternalCellDirectiveResponse>("full.cell_start_response", start);
    assert!(start["delivers_changes"].is_boolean());
    // Lite and Full give the same neutral reason.
    let lite = items(&f["lite"]["workflow_catalog"], "workflows");
    assert!(lite
        .iter()
        .any(|w| w["unavailable_reason"] == WORKFLOW_UNAVAILABLE_REASON));
}

/// A `tracker_action` that files an issue: a literal multi-line body and
/// labels.
#[test]
fn a_file_issue_tracker_action_has_an_example() {
    let f = fixture();
    let call = items(&f, "exact_calls")
        .iter()
        .find(|c| c["type"] == "tracker_action" && c["action"] == "file_issue")
        .expect("a file_issue tracker_action");
    round_trips::<ExactCall>("tracker_action file_issue", call);
    assert!(call["params"]["title"].is_string());
    assert!(call["params"]["body"]
        .as_str()
        .is_some_and(|b| b.contains('\n')));
    assert_eq!(call["params"]["labels"], serde_json::json!(["known-issue"]));
}

/// Tamma #799: a `for_each` receipt's `items`. An empty list stays `[]` on
/// the way through (left out means "not reported"); the closed values and
/// fields refuse anything else, as `child_states` do.
#[test]
fn for_each_items_keep_an_empty_list_and_refuse_unknown_values() {
    use tamma_brain_protocol::StepReceipt;
    let f = fixture();
    let receipts = items(&f, "receipts");
    let empty = receipts
        .iter()
        .find(|r| r["items"].as_array().is_some_and(Vec::is_empty))
        .expect("a receipt with items: []");
    let back = serde_json::to_value(parse::<StepReceipt>(empty)).expect("ser");
    assert_eq!(back["items"], Value::Array(vec![]));
    // Left out: still left out.
    let none = serde_json::to_value(parse::<StepReceipt>(&receipts[1])).expect("ser");
    assert!(none.get("items").is_none());

    let listed = receipts
        .iter()
        .find(|r| r["items"].as_array().is_some_and(|i| !i.is_empty()))
        .expect("a receipt with items");
    for (what, edit) in [
        ("status", ("status", Value::from("done"))),
        (
            "reason_code",
            ("reason_code", Value::from("the disk was full")),
        ),
        ("unknown field", ("note", Value::from("text"))),
    ] {
        let mut bad = listed.clone();
        bad["items"][1][edit.0] = edit.1;
        assert!(
            serde_json::from_value::<StepReceipt>(bad).is_err(),
            "{what}"
        );
    }
}

/// `for_each` on a step: closed `mode` and `on_error`, no unknown fields.
/// (`parallel` and `continue` parse since Tamma #806; the gateway refuses
/// them on a step, where the cell never sends them.)
#[test]
fn for_each_refuses_unknown_values_and_fields() {
    let f = fixture();
    let step = &items(&f, "steps")[0];
    assert!(step["for_each"].is_object());
    for (key, value) in [
        ("mode", Value::from("batched")),
        ("on_error", Value::from("retry")),
        ("sample_future_field", Value::Bool(true)),
    ] {
        let mut bad = step.clone();
        bad["for_each"][key] = value;
        assert!(
            serde_json::from_value::<InternalStep>(bad).is_err(),
            "{key}"
        );
    }
}

/// The cell's `4xx` codes the client must see unchanged.
#[test]
fn cell_error_codes_are_listed() {
    let f = fixture();
    let codes: BTreeSet<(u64, &str)> = items(&f, "cell_errors")
        .iter()
        .map(|e| {
            (
                e["status"].as_u64().expect("status"),
                e["error"].as_str().expect("error"),
            )
        })
        .collect();
    for want in [
        (400, "invalid_items"),
        (400, "unexpected_items"),
        (422, "client_update_required"),
        (400, "missing_inputs"),
        (400, "invalid_inputs"),
        (400, "unexpected_inputs"),
        (400, "invalid_report"),
        (400, "unexpected_report"),
        (400, "invalid_hashes"),
        (400, "unexpected_hashes"),
        (400, "unexpected_calls"),
        (400, "invalid_calls"),
        (400, "invalid_reason_code"),
        (400, "unexpected_reason_code"),
        (400, "unexpected_votes"),
        (400, "invalid_votes"),
        (400, "unexpected_targets"),
        (400, "invalid_targets"),
    ] {
        assert!(codes.contains(&want), "{want:?}");
    }
    for want in tamma_brain_protocol::CELL_CONFLICT_CODES {
        assert!(codes.contains(&(409, want)), "409 {want}");
    }
}

/// Every reason a `for_each` stage fails with has an escalation example.
#[test]
fn for_each_failure_reasons_have_examples() {
    let f = fixture();
    let codes: BTreeSet<&str> = items(&f, "escalations")
        .iter()
        .map(|e| e["reason_code"].as_str().expect("reason_code"))
        .collect();
    for want in tamma_brain_protocol::FOR_EACH_FAILURE_REASONS
        .into_iter()
        .chain(tamma_brain_protocol::CALLS_FAILURE_REASONS)
        .chain(tamma_brain_protocol::SEATS_FAILURE_REASONS)
        .chain(tamma_brain_protocol::FOR_EACH_FLOWS_FAILURE_REASONS)
    {
        assert!(codes.contains(want), "{want}");
    }
}

/// Tamma #800 (engine 8): a step's `output` and `hash`, a receipt's
/// `report` and `hashes`, a wait's `binds` and a start's `inputs` round-trip
/// unchanged, and their closed parts refuse anything else.
#[test]
fn engine_8_fields_round_trip_and_refuse_unknown_fields() {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, StartRunRequest, StepReceipt};
    let f = fixture();
    let step = &items(&f, "steps")[0];
    for key in ["output", "hash"] {
        assert!(step[key].is_object(), "steps[0].{key}");
    }
    assert!(items(&f, "steps")
        .iter()
        .any(|s| s["hash"]["lock"].is_string()));
    let receipt = items(&f, "receipts")
        .iter()
        .find(|r| r.get("report").is_some() && r.get("hashes").is_some())
        .expect("a receipt with report and hashes");
    round_trips::<StepReceipt>("receipt with report", receipt);
    let wait = items(&f["waits"], "kinds")
        .iter()
        .find(|w| w.get("binds").is_some())
        .expect("a wait with binds");
    round_trips::<InternalAwaitHuman>("wait with binds", wait);
    for (i, s) in items(&f, "start_requests").iter().enumerate() {
        round_trips::<StartRunRequest>(&format!("start_requests[{i}]"), s);
    }
    assert!(items(&f, "start_requests")
        .iter()
        .any(|s| s["inputs"].is_object()));

    let refused = |what: &str, v: Value, ok: bool| {
        assert_eq!(
            serde_json::from_value::<InternalStep>(v).is_ok(),
            ok,
            "{what}"
        );
    };
    for (key, field) in [
        ("output", "sample_future_field"),
        ("hash", "sample_future_field"),
    ] {
        let mut bad = step.clone();
        bad[key][field] = Value::Bool(true);
        refused(key, bad, false);
    }
    let mut bad = step.clone();
    bad["output"]["report"]["met"] = serde_json::json!({"count": true, "range": 3});
    refused("report field", bad, false);
    let mut bad = wait.clone();
    bad["binds"]["sample_future_field"] = Value::Bool(true);
    assert!(serde_json::from_value::<InternalAwaitHuman>(bad).is_err());
    // A report value is an id, a count, a bool or a sha256: never an
    // object, a list or a fraction.
    for v in [
        serde_json::json!({"a": 1}),
        serde_json::json!([1]),
        serde_json::json!(1.5),
        serde_json::json!(-1),
    ] {
        let mut bad = receipt.clone();
        bad["report"]["met"] = v.clone();
        assert!(serde_json::from_value::<StepReceipt>(bad).is_err(), "{v}");
    }
}

/// Tamma #803 (engine 9): a step's `brief_fill` and `after_calls`, a
/// `tracker_action`'s `params`, a receipt's `calls` and `reason_code`, a
/// wait's `question_fill`, `questions_from` and `reads_stages`, a respond's
/// `reason_code` and `not_delivered`'s body round-trip unchanged, and their
/// closed parts refuse anything else.
#[test]
fn engine_9_fields_round_trip_and_refuse_unknown_values() {
    use tamma_brain_protocol::{
        internal::{InternalAwaitHuman, InternalCellDecision},
        malformed_receipt_code, RespondRequest, StepReceipt,
    };
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s.get("after_calls").is_some())
        .expect("a step with after_calls");
    assert!(step["brief_fill"]["fill"].is_string());
    assert!(step["after_calls"].is_u64());
    // `after` never goes with `for_each`; the calls after the turn are the
    // last ones, after a provider turn.
    for s in items(&f, "steps") {
        assert!(
            s.get("after_calls").is_none() || s.get("for_each").is_none(),
            "{s}"
        );
    }
    let calls = step["exact_calls"].as_array().expect("calls");
    let n = usize::try_from(step["after_calls"].as_u64().expect("n")).expect("n");
    assert!(calls[..calls.len() - n]
        .iter()
        .any(|c| c["type"] == "provider_turn"));
    assert!(calls[calls.len() - n..]
        .iter()
        .all(|c| c["type"] != "provider_turn"));
    let refused = |what: &str, v: Value| {
        assert!(serde_json::from_value::<InternalStep>(v).is_err(), "{what}");
    };
    let mut bad = step.clone();
    bad["brief_fill"]["sample_future_field"] = Value::Bool(true);
    refused("brief_fill field", bad);
    let mut bad = step.clone();
    bad["brief_fill"] = Value::from("Build {plan.files} files.");
    refused("brief_fill as text", bad);
    let mut bad = step.clone();
    bad["after_calls"] = Value::from(-1);
    refused("after_calls below zero", bad);

    let with_params = items(&f, "exact_calls")
        .iter()
        .find(|c| c["params"].is_object())
        .expect("a tracker_action with params");
    round_trips::<ExactCall>("tracker_action with params", with_params);
    let mut bad = with_params.clone();
    bad["params"] = Value::from("labels");
    assert!(serde_json::from_value::<ExactCall>(bad).is_err());

    let receipts = items(&f, "receipts");
    let with_calls = receipts
        .iter()
        .find(|r| r["calls"].as_array().is_some_and(|c| c.len() > 1))
        .expect("a receipt with calls");
    let with_reason = receipts
        .iter()
        .find(|r| r["reason_code"].is_string())
        .expect("a receipt with reason_code");
    let body = |receipt: &Value| {
        serde_json::to_vec(&serde_json::json!({"run_token": "t", "receipt": receipt}))
            .expect("body")
    };
    for (what, edit, code) in [
        ("status", ("status", Value::from("ok")), "invalid_calls"),
        ("null status", ("status", Value::Null), "invalid_calls"),
        ("null id", ("id", Value::Null), "invalid_calls"),
        ("field", ("note", Value::from("text")), ""),
        ("number status", ("status", Value::from(1)), ""),
    ] {
        let mut bad = with_calls.clone();
        bad["calls"][1][edit.0] = edit.1;
        assert!(
            serde_json::from_value::<StepReceipt>(bad.clone()).is_err(),
            "{what}"
        );
        assert_eq!(
            malformed_receipt_code(&body(&bad)).unwrap_or(""),
            code,
            "{what}"
        );
    }
    // A call that is `null`, or names its id or status as `null`, is not
    // well formed (the cell's `AreWellFormed`). One without an id or status
    // the cell cannot read at all (both are required when it reads the body,
    // `invalid_body`), nor one that is not an object: the gateway's generic
    // invalid-body answer, not `invalid_calls`.
    for (call, code) in [
        (Value::Null, "invalid_calls"),
        (
            serde_json::json!({"id": "call-1", "status": null}),
            "invalid_calls",
        ),
        (
            serde_json::json!({"id": null, "status": "done"}),
            "invalid_calls",
        ),
        (
            serde_json::json!({"id": null, "status": null}),
            "invalid_calls",
        ),
        (serde_json::json!({"id": "call-1"}), ""),
        (serde_json::json!({"status": "done"}), ""),
        (serde_json::json!({}), ""),
        (Value::from("call-1"), ""),
    ] {
        let mut bad = with_calls.clone();
        bad["calls"][1] = call.clone();
        assert!(
            serde_json::from_value::<StepReceipt>(bad.clone()).is_err(),
            "{call}"
        );
        assert_eq!(
            malformed_receipt_code(&body(&bad)).unwrap_or(""),
            code,
            "{call}"
        );
    }
    let mut bad = with_reason.clone();
    bad["reason_code"] = Value::from("the text was too long");
    assert!(serde_json::from_value::<StepReceipt>(bad.clone()).is_err());
    assert_eq!(
        malformed_receipt_code(&body(&bad)),
        Some("invalid_reason_code")
    );

    let wait = items(&f["waits"], "kinds")
        .iter()
        .find(|w| w.get("questions_from").is_some())
        .expect("a wait with questions_from");
    assert!(wait["question_fill"]["fill"].is_string());
    assert!(wait["reads_stages"].is_array());
    assert_eq!(wait["answer_stays_local"], Value::Bool(true));
    for key in ["question_fill", "questions_from"] {
        let mut bad = wait.clone();
        bad[key]["sample_future_field"] = Value::Bool(true);
        assert!(
            serde_json::from_value::<InternalAwaitHuman>(bad).is_err(),
            "{key}"
        );
    }

    let mut answer = f["waits"]["answer_not_shown"].clone();
    assert!(answer.get("choice").is_none());
    answer["run_token"] = Value::from("v1.sample-token");
    round_trips::<RespondRequest>("waits.answer_not_shown", &answer);
    answer["reason_code"] = Value::from("could not show it");
    assert!(serde_json::from_value::<RespondRequest>(answer.clone()).is_err());
    assert_eq!(
        malformed_receipt_code(&serde_json::to_vec(&answer).expect("body")),
        Some("invalid_reason_code")
    );

    let decisions = items(&f, "decisions");
    let with_body = decisions
        .iter()
        .find(|d| d["kind"] == "not_delivered" && d.get("body").is_some())
        .expect("not_delivered with a body");
    assert_eq!(with_body["body"]["reason_code"], "undo_failed");
    assert!(decisions
        .iter()
        .any(|d| d["kind"] == "not_delivered" && d.get("body").is_none()));
    for bad in [
        serde_json::json!({"kind": "not_delivered", "body": {"reason_code": "declined"}}),
        serde_json::json!({"kind": "not_delivered", "body": {"reason_code": "undo_failed", "note": "x"}}),
    ] {
        assert!(
            serde_json::from_value::<InternalCellDecision>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

/// Tamma #805 (engine 10): a step's `seats` and `pass`, a receipt's `votes`,
/// a start's capability `seats` and `complete`'s `next_flow` round-trip
/// unchanged, and their closed parts refuse anything else.
#[test]
fn engine_10_fields_round_trip_and_refuse_unknown_values() {
    use tamma_brain_protocol::{
        internal::InternalCellDecision, votes_ok, StartRunRequest, StepReceipt, StepVotes,
        MAX_SEATS,
    };
    let f = fixture();
    let steps = items(&f, "steps");
    let panel = steps
        .iter()
        .find(|s| s["seats"].as_array().is_some_and(|r| r.len() == MAX_SEATS))
        .expect("a step with six seats");
    assert_eq!(panel["review_vote"], true);
    assert!(steps.iter().any(|s| s["pass"] == "majority"));
    assert!(steps.iter().any(|s| s["pass"] == "all"));
    for (what, key, bad) in [
        ("pass", "pass", Value::from("most")),
        ("seat", "seats", serde_json::json!(["reviewer", "boss"])),
        ("seats as text", "seats", Value::from("reviewer")),
    ] {
        let mut s = panel.clone();
        s[key] = bad;
        assert!(serde_json::from_value::<InternalStep>(s).is_err(), "{what}");
    }

    let receipts = items(&f, "receipts");
    let voted: Vec<&Value> = receipts
        .iter()
        .filter(|r| r.get("votes").is_some())
        .collect();
    assert!(voted.len() >= 2);
    for r in &voted {
        assert!(["approved", "rejected"].contains(&r["result"].as_str().expect("result")));
        let parsed: StepReceipt = parse(r);
        assert!(votes_ok(parsed.votes.as_ref().expect("votes")), "{r}");
    }
    // All three counts, and nothing else; whole numbers the cell can read.
    for (what, votes) in [
        (
            "missing count",
            serde_json::json!({"approved": 1, "rejected": 0}),
        ),
        (
            "unknown field",
            serde_json::json!({"approved": 1, "rejected": 0, "undecided": 0, "absent": 1}),
        ),
        (
            "fraction",
            serde_json::json!({"approved": 1.5, "rejected": 0, "undecided": 0}),
        ),
        (
            "past the cell's int",
            serde_json::json!({"approved": 2_147_483_648_u64, "rejected": 0, "undecided": 0}),
        ),
        ("a list", serde_json::json!([1, 0, 0])),
    ] {
        let mut bad = voted[0].clone();
        bad["votes"] = votes;
        assert!(
            serde_json::from_value::<StepReceipt>(bad).is_err(),
            "{what}"
        );
    }
    // What the cell reads and then refuses (`invalid_votes`) parses here too,
    // so the shared receipt check can refuse it with the cell's code.
    let v = |a: i32, r: i32, u: i32| StepVotes {
        approved: a,
        rejected: r,
        undecided: u,
    };
    assert!(votes_ok(&v(6, 0, 0)));
    assert!(votes_ok(&v(0, 0, 0)));
    for bad in [
        v(-1, 0, 0),
        v(0, -1, 2),
        v(4, 2, 1),
        v(i32::MAX, i32::MAX, 2),
    ] {
        assert!(!votes_ok(&bad), "{bad:?}");
    }

    assert!(items(&f, "start_requests").iter().any(|s| {
        parse::<StartRunRequest>(s)
            .capabilities
            .is_some_and(|c| c.iter().any(|c| c == "seats"))
    }));

    let decisions = items(&f, "decisions");
    let offer = decisions
        .iter()
        .find(|d| d["kind"] == "complete" && d["body"].get("next_flow").is_some())
        .expect("complete with next_flow");
    assert!(decisions
        .iter()
        .any(|d| d["kind"] == "complete" && d["body"].get("next_flow").is_none()));
    for (what, next) in [
        (
            "unknown field",
            serde_json::json!({"workflow_id": "a", "version": "1.0.0", "x": 1}),
        ),
        ("no version", serde_json::json!({"workflow_id": "a"})),
        ("a text", Value::from("sample-release")),
        ("a list", serde_json::json!(["sample-release", "1.0.0"])),
    ] {
        let mut bad = offer.clone();
        bad["body"]["next_flow"] = next;
        assert!(
            serde_json::from_value::<InternalCellDecision>(bad).is_err(),
            "{what}"
        );
    }
}

/// Tamma #805: the flow ids and versions a `next_flow` names, as the cell
/// makes them (`FlowIdPattern`, `FlowSemVer`).
#[test]
fn next_flow_ids_and_versions_follow_the_cell() {
    use tamma_brain_protocol::{next_flow_ok, NextFlow};
    let ok = |id: &str, version: &str| {
        next_flow_ok(&NextFlow {
            workflow_id: id.into(),
            version: version.into(),
        })
    };
    assert!(ok("sample-release", "1.0.0"));
    assert!(ok("a", "0.10.999999999"));
    assert!(ok(&"a".repeat(64), "1.2.3"));
    for (id, version) in [
        ("", "1.0.0"),
        (&"a".repeat(65), "1.0.0"),
        ("Sample", "1.0.0"),
        ("1sample", "1.0.0"),
        ("sample-", "1.0.0"),
        ("sample--release", "1.0.0"),
        ("sample_release", "1.0.0"),
        ("sample", "1.0"),
        ("sample", "^1.0.0"),
        ("sample", "01.0.0"),
        ("sample", "1.0.0-rc1"),
        ("sample", "1.0.1234567890"),
        ("sample", " 1.0.0"),
    ] {
        assert!(!ok(id, version), "{id} {version}");
    }
}

/// Tamma #806 (engine 11): a flow per target. The spawn's `for_each`,
/// `output` and `count_targets`, each child's and child state's `target`,
/// `ended`, a step's `count_targets`, a receipt's `targets` and
/// `merge_conflict` round-trip unchanged, and their closed parts refuse
/// anything else.
#[test]
fn engine_11_fields_round_trip_and_refuse_unknown_values() {
    use tamma_brain_protocol::{
        internal::{InternalActiveRun, InternalCellDecision},
        targets_ok, StartRunRequest, StepReceipt, MAX_FOR_EACH_FLOWS,
    };
    let f = fixture();
    let spawns: Vec<&Value> = items(&f, "decisions")
        .iter()
        .filter(|d| d["body"].get("for_each").is_some())
        .collect();
    let parallel = spawns
        .iter()
        .find(|d| d["body"]["for_each"]["mode"] == "parallel")
        .expect("a parallel spawn");
    // `count_targets` only on the ordinary child that makes the list
    // (`SubFlowJson`), whose fan-in then says how many; never on a flow
    // per target.
    assert!(spawns
        .iter()
        .all(|d| d["body"].get("count_targets").is_none()));
    assert!(spawns
        .iter()
        .any(|d| d["body"]["for_each"]["mode"] == "sequential"));
    let decisions = items(&f, "decisions");
    let lister = decisions
        .iter()
        .find(|d| d["body"]["count_targets"] == true)
        .expect("a child that makes the list");
    assert!(lister["body"].get("for_each").is_none());
    assert!(lister["body"]["children"][0].get("target").is_none());
    assert!(items(&f, "receipts")
        .iter()
        .any(|r| r.get("targets").is_some() && r.get("child_summaries").is_some()));
    // A round that starts again names only the targets left.
    let numbers = |d: &Value| -> Vec<String> {
        d["body"]["children"]
            .as_array()
            .expect("children")
            .iter()
            .map(|c| c["target"].as_str().expect("target").to_string())
            .collect()
    };
    assert!(spawns
        .iter()
        .any(|d| numbers(d) == ["target-1", "target-4"]));
    for want in [vec!["target-1", "target-4"], vec!["target-3"]] {
        assert!(
            items(&f, "receipts")
                .iter()
                .any(|r| r["items"].as_array().is_some_and(|i| i
                    .iter()
                    .map(|i| i["id"].as_str())
                    .collect::<Vec<_>>()
                    == want.iter().map(|w| Some(*w)).collect::<Vec<_>>())),
            "{want:?}"
        );
    }
    let body = &parallel["body"];
    assert_eq!(body["for_each"]["on_error"], "continue");
    assert!(body["output"]["local"].is_object());
    assert!(body["output"].get("report").is_none());
    let states = body["child_states"].as_array().expect("child_states");
    assert!(states.iter().any(|s| s["state"] == "ended"));
    assert!(states.iter().all(|s| s["target"].is_string()));
    for c in body["children"].as_array().expect("children") {
        let target = c["target"].as_str().expect("target");
        assert_eq!(c["inputs"]["index"], target.trim_start_matches("target-"));
        assert!(c["inputs"]["count"].is_string());
        assert!(!states
            .iter()
            .any(|s| s["child_run_id"] == c["elsa_instance_id"] && s["state"] == "ended"));
    }
    for (what, path, bad) in [
        ("mode", "/body/for_each/mode", Value::from("batched")),
        ("on_error", "/body/for_each/on_error", Value::from("retry")),
        ("state", "/body/child_states/1/state", Value::from("done")),
        ("target", "/body/child_states/1/target", Value::from(1)),
        ("count_targets", "/body/count_targets", Value::from("yes")),
        ("child target", "/body/children/0/target", Value::from(0)),
    ] {
        let mut d = (*parallel).clone();
        let (parent, key) = path.rsplit_once('/').expect("path");
        d.pointer_mut(parent).expect(parent)[key] = bad;
        assert!(
            serde_json::from_value::<InternalCellDecision>(d).is_err(),
            "{what}"
        );
    }

    let steps = items(&f, "steps");
    let find = steps
        .iter()
        .find(|s| s["count_targets"] == true)
        .expect("a step with count_targets");
    let mut bad = find.clone();
    bad["count_targets"] = Value::from(1);
    assert!(serde_json::from_value::<InternalStep>(bad).is_err());

    let receipts = items(&f, "receipts");
    let counted = receipts
        .iter()
        .find(|r| r.get("targets").is_some())
        .expect("a receipt with targets");
    let r: StepReceipt = parse(counted);
    assert!(r.targets.is_some_and(targets_ok));
    for bad in [
        Value::from("3"),
        Value::from(1.5),
        Value::from(5_000_000_000_i64),
    ] {
        let mut b = counted.clone();
        b["targets"] = bad;
        assert!(serde_json::from_value::<StepReceipt>(b).is_err());
    }
    assert!(targets_ok(0) && targets_ok(1_000_000));
    assert!(!targets_ok(-1) && !targets_ok(1_000_001));
    assert!(receipts.iter().any(|r| r["items"]
        .as_array()
        .is_some_and(|i| i.iter().any(|i| i["reason_code"] == "merge_conflict"))));
    // `merge_conflict` exists only at the fan-in of a flow per target, where
    // the cell takes exactly one child per item (`409 awaiting_children`
    // without them): every such example carries them, a completed child for
    // each item that succeeded or could not be merged.
    for r in receipts.iter().filter(|r| {
        r["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["reason_code"] == "merge_conflict"))
    }) {
        let items = r["items"].as_array().expect("items");
        let children = r["child_summaries"].as_array().expect("child_summaries");
        assert_eq!(children.len(), items.len(), "{r}");
        // Each item with its own target's child (`child-run-part-N` for
        // `target-N` in these examples), as the cell pairs them: only a
        // child that completed succeeds or could not be merged.
        for item in items {
            let n = item["id"]
                .as_str()
                .and_then(|id| id.strip_prefix("target-"))
                .expect("a target id");
            let child = children
                .iter()
                .find(|c| c["child_run_id"] == format!("child-run-part-{n}").as_str())
                .unwrap_or_else(|| panic!("no child for target-{n}: {r}"));
            let completed = child["outcome"] == "completed";
            let should = item["status"] == "succeeded" || item["reason_code"] == "merge_conflict";
            assert_eq!(completed, should, "target-{n}: {r}");
        }
    }

    let ended = items(&f, "active_runs")
        .iter()
        .find(|r| {
            r["child_states"]
                .as_array()
                .is_some_and(|s| s.iter().any(|s| s["state"] == "ended"))
        })
        .expect("an active run with an ended child");
    let r: InternalActiveRun = parse(ended);
    assert!(r.child_states.iter().flatten().all(|s| s.target.is_some()));
    // The cell keeps every id of the round, ended ones too.
    let ids = r.child_instance_ids.clone().unwrap_or_default();
    assert!(r
        .child_states
        .iter()
        .flatten()
        .all(|s| ids.contains(&s.child_run_id)));

    assert!(items(&f, "start_requests").iter().any(|s| {
        parse::<StartRunRequest>(s).capabilities.is_some_and(|c| {
            c.iter()
                .any(|c| c == tamma_brain_protocol::CAPABILITY_FOR_EACH_FLOWS)
        })
    }));
    assert_eq!(MAX_FOR_EACH_FLOWS, 8);
}

/// Targets are named as the cell names them: `target-0` up, no leading
/// zero, below the stage's `max`.
#[test]
fn target_ids_follow_the_cell() {
    use tamma_brain_protocol::target_number;
    assert_eq!(target_number("target-0", 8), Some(0));
    assert_eq!(target_number("target-7", 8), Some(7));
    assert_eq!(target_number("target-3", 4), Some(3));
    for bad in [
        "target-8",
        "target-4x",
        "target-01",
        "target-",
        "target--1",
        "target-+1",
        "Target-1",
        "target-1 ",
        "t-1",
        "",
    ] {
        assert_eq!(target_number(bad, 8), None, "{bad}");
    }
    assert_eq!(target_number("target-4", 4), None);
}

/// Tamma engine 13: a step's `prompt` parts reach the client in the step
/// body unchanged and in order, and are left out when absent. Each source
/// takes exactly its own names; names, part count and text sizes are
/// bounded at their maxima. A failed receipt's `prompt.template_invalid`
/// round-trips with its dot, and a start's `stage_prompts` as sent.
#[test]
fn engine_13_prompts_round_trip_and_refuse_out_of_bounds() {
    use serde_json::json;
    use tamma_brain_protocol::{
        internal::InternalCellDecision, limits as L, malformed_receipt_code, prompt_name_ok,
        FillReasonCode, PromptPart, StartRunRequest, StepDirective, StepPrompt, StepReceipt,
    };
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s.get("prompt").is_some())
        .expect("a step with prompt")
        .clone();
    round_trips::<InternalStep>("step with prompt", &step);
    let parsed: InternalStep = parse(&step);
    let prompt = parsed.extras.prompt.clone().expect("prompt");
    assert!(prompt.is_valid());
    // Every source, in the order sent; a placeholder left unfilled.
    let sources: Vec<&str> = step["prompt"]["parts"]
        .as_array()
        .expect("parts")
        .iter()
        .map(|p| p["source"].as_str().expect("source"))
        .collect();
    assert_eq!(sources, ["role", "action", "step"]);
    assert!(prompt.parts.iter().any(|p| p.text().contains("{{")));

    // In an execute decision, `prompt` sits on the body next to `stage_id`
    // and `brief`.
    let decision = items(&f, "decisions")
        .iter()
        .find(|d| d["kind"] == "execute" && d["body"].get("prompt").is_some())
        .expect("an execute with prompt");
    round_trips::<InternalCellDecision>("execute with prompt", decision);
    assert!(decision["body"]["stage_id"].is_string());
    assert!(decision["body"]["brief"].is_string());

    // Absent: left out, never null.
    let mut without = step.clone();
    without.as_object_mut().expect("step").remove("prompt");
    round_trips::<InternalStep>("step without prompt", &without);
    let parsed: InternalStep = parse(&without);
    assert!(parsed.extras.prompt.is_none());
    assert!(serde_json::to_value(&parsed)
        .expect("ser")
        .get("prompt")
        .is_none());

    // The client's step directive carries it flattened, as the cell sent it.
    let mut directive = json!({
        "step_id": "s", "step_seq": 1, "stage_id": "threat-model",
        "pack_version": "p@1", "workflow_version": "w@1", "role": "architect",
        "recommended_tier": "balanced", "compiled_brief": "b",
        "acceptance_checks": [], "exact_calls": [], "max_retries": 0,
        "directive_hash": "h", "expires_at_ms": 1, "watermark_id": "m",
    });
    round_trips::<StepDirective>("directive without prompt", &directive);
    directive["prompt"] = step["prompt"].clone();
    round_trips::<StepDirective>("directive with prompt", &directive);

    // Source and name combinations: only a role part's role, an action
    // part's role and action, and a step part's neither.
    let decodes = |part: Value| serde_json::from_value::<PromptPart>(part).is_ok();
    for (ok, part) in [
        (
            true,
            json!({"source": "role", "role": "security", "text": "t"}),
        ),
        (
            true,
            json!({"source": "action", "role": "security", "action": "threat-model", "text": "t"}),
        ),
        (true, json!({"source": "step", "text": "t"})),
        // An empty text decodes, and is then out of bounds (below).
        (true, json!({"source": "step", "text": ""})),
        (false, json!({"source": "role", "text": "t"})),
        (
            false,
            json!({"source": "role", "role": "security", "action": "threat-model", "text": "t"}),
        ),
        (
            false,
            json!({"source": "action", "role": "security", "text": "t"}),
        ),
        (
            false,
            json!({"source": "action", "action": "threat-model", "text": "t"}),
        ),
        (
            false,
            json!({"source": "step", "role": "security", "text": "t"}),
        ),
        (
            false,
            json!({"source": "step", "action": "threat-model", "text": "t"}),
        ),
        (false, json!({"source": "pack", "text": "t"})),
        (
            false,
            json!({"source": "Role", "role": "security", "text": "t"}),
        ),
        (false, json!({"role": "security", "text": "t"})),
        (false, json!({"source": "step"})),
        (false, json!({"source": "step", "text": "t", "note": "x"})),
        (false, json!({"source": "role", "role": null, "text": "t"})),
        (false, json!({"source": "step", "text": 7})),
    ] {
        assert_eq!(decodes(part.clone()), ok, "{part}");
    }
    let refused = |what: &str, v: Value| {
        assert!(serde_json::from_value::<InternalStep>(v).is_err(), "{what}");
    };
    let mut bad = step.clone();
    bad["prompt"]["note"] = Value::from("x");
    refused("an extra key on prompt", bad);
    let mut bad = step.clone();
    bad["prompt"] = json!({});
    refused("no parts", bad);
    let mut bad = step.clone();
    bad["prompt"] = Value::from("text");
    refused("a string", bad);
    // Objects only, never positional arrays; `null` is not "left out".
    let mut bad = step.clone();
    bad["prompt"] = Value::Null;
    refused("prompt null", bad);
    for (what, prompt) in [
        (
            "prompt as an array",
            json!([[{"source": "step", "text": "hello"}]]),
        ),
        ("a part as an array", json!({"parts": [["step", "hello"]]})),
        (
            "a role part as an array",
            json!({"parts": [["role", "security", "hello"]]}),
        ),
        ("parts null", json!({"parts": null})),
        ("a part null", json!({"parts": [null]})),
        (
            "a numeric source",
            json!({"parts": [{"source": 2, "text": "hello"}]}),
        ),
        (
            "a source index 0",
            json!({"parts": [{"source": 0, "role": "security", "text": "hello"}]}),
        ),
        (
            "a bool source",
            json!({"parts": [{"source": true, "text": "hello"}]}),
        ),
        (
            "a null source",
            json!({"parts": [{"source": null, "text": "hello"}]}),
        ),
        (
            "a null text",
            json!({"parts": [{"source": "step", "text": null}]}),
        ),
    ] {
        let mut bad = step.clone();
        bad["prompt"] = prompt;
        refused(what, bad);
    }
    let doubled = r#"{"parts": [{"source": "step", "source": "step", "text": "t"}]}"#;
    assert!(serde_json::from_str::<StepPrompt>(doubled).is_err());
    let doubled = r#"{"parts": [], "parts": []}"#;
    assert!(serde_json::from_str::<StepPrompt>(doubled).is_err());

    // Names: 1 to 64 of a-z, 0-9, - and _.
    let long = "a".repeat(L::MAX_PROMPT_NAME_CHARS);
    for ok in ["security", "threat-model", "a", "x_9-y", long.as_str()] {
        assert!(prompt_name_ok(ok), "{ok:?}");
    }
    let too_long = "a".repeat(L::MAX_PROMPT_NAME_CHARS + 1);
    for bad in [
        "",
        too_long.as_str(),
        "Security",
        "threat model",
        "security/threat",
        "sécurité",
        "threat.model",
    ] {
        assert!(!prompt_name_ok(bad), "{bad:?}");
        for part in [
            json!({"source": "role", "role": bad, "text": "t"}),
            json!({"source": "action", "role": bad, "action": "a", "text": "t"}),
            json!({"source": "action", "role": "r", "action": bad, "text": "t"}),
        ] {
            let p: PromptPart = parse(&part);
            assert!(!p.is_valid(), "{part}");
            assert!(!StepPrompt { parts: vec![p] }.is_valid(), "{part}");
        }
    }

    // Bounds at their maxima pass; one more fails.
    let step_part = |bytes: usize| PromptPart::Step {
        text: "x".repeat(bytes),
    };
    let half = L::MAX_PROMPT_TEXT_BYTES / L::MAX_PROMPT_PARTS;
    let prompt_of = |parts: Vec<PromptPart>| StepPrompt { parts };
    assert!(!prompt_of(vec![]).is_valid(), "no parts");
    // A text is 1 character at least.
    assert!(!prompt_of(vec![step_part(0)]).is_valid(), "an empty text");
    assert!(
        prompt_of(vec![step_part(1)]).is_valid(),
        "a 1-character text"
    );
    for empty in [
        json!({"source": "role", "role": "security", "text": ""}),
        json!({"source": "action", "role": "security", "action": "threat-model", "text": ""}),
        json!({"source": "step", "text": ""}),
    ] {
        let p: PromptPart = parse(&empty);
        assert!(!p.is_valid(), "{empty}");
        assert!(!prompt_of(vec![step_part(1), p]).is_valid(), "{empty}");
    }
    // No example in the fixture has an empty text.
    for s in items(&f, "steps") {
        for p in s["prompt"]["parts"].as_array().into_iter().flatten() {
            assert!(!p["text"].as_str().expect("text").is_empty(), "{p}");
        }
    }
    assert!(prompt_of((0..L::MAX_PROMPT_PARTS).map(|_| step_part(half)).collect()).is_valid());
    assert!(
        !prompt_of((0..=L::MAX_PROMPT_PARTS).map(|_| step_part(1)).collect()).is_valid(),
        "nine parts"
    );
    assert!(prompt_of(vec![step_part(L::MAX_PROMPT_PART_TEXT_BYTES)]).is_valid());
    assert!(!prompt_of(vec![step_part(L::MAX_PROMPT_PART_TEXT_BYTES + 1)]).is_valid());
    // A multi-byte character counts by its bytes.
    let e_acute = "é".repeat(L::MAX_PROMPT_PART_TEXT_BYTES / 2);
    assert!(prompt_of(vec![PromptPart::Step {
        text: e_acute.clone()
    }])
    .is_valid());
    assert!(!prompt_of(vec![PromptPart::Step {
        text: format!("{e_acute}x")
    }])
    .is_valid());
    let full = || step_part(L::MAX_PROMPT_PART_TEXT_BYTES);
    assert_eq!(2 * L::MAX_PROMPT_PART_TEXT_BYTES, L::MAX_PROMPT_TEXT_BYTES);
    assert!(prompt_of(vec![full(), full()]).is_valid());
    assert!(!prompt_of(vec![full(), full(), step_part(1)]).is_valid());
    assert!(!prompt_of(vec![full(), full(), step_part(0)]).is_valid());

    // The reason code, with its dot, on a failed receipt; the dropped
    // `prompt.not_found` and other spellings are refused.
    let receipts = items(&f, "receipts");
    let r = receipts
        .iter()
        .find(|r| r["reason_code"] == "prompt.template_invalid")
        .expect("a receipt with prompt.template_invalid");
    assert_eq!(r["status"], "failed");
    round_trips::<StepReceipt>("prompt.template_invalid", r);
    assert_eq!(
        parse::<StepReceipt>(r).reason_code,
        Some(FillReasonCode::PromptTemplateInvalid)
    );
    let body =
        |r: &Value| serde_json::to_vec(&json!({"run_token": "t", "receipt": r})).expect("body");
    assert_eq!(malformed_receipt_code(&body(r)), None);
    // A reason code is a string only, never an object naming one.
    for code in [
        "fill_too_long",
        "missing_stage_output",
        "prompt.template_invalid",
    ] {
        let c: FillReasonCode = parse(&Value::from(code));
        assert_eq!(serde_json::to_value(c).expect("ser"), Value::from(code));
        let mut b = r.clone();
        b["reason_code"] = json!({ code: null });
        assert!(
            serde_json::from_value::<StepReceipt>(b.clone()).is_err(),
            "{code}"
        );
        assert!(serde_json::from_value::<FillReasonCode>(json!([code])).is_err());
    }
    for bad in [
        "prompt.not_found",
        "prompt_template_invalid",
        "prompt.Template_Invalid",
        "template_invalid",
    ] {
        let mut b = r.clone();
        b["reason_code"] = Value::from(bad);
        assert!(
            serde_json::from_value::<StepReceipt>(b.clone()).is_err(),
            "{bad}"
        );
        assert_eq!(
            malformed_receipt_code(&body(&b)),
            Some("invalid_reason_code"),
            "{bad}"
        );
    }

    // A start that declares stage_prompts.
    let start = items(&f, "start_requests")
        .iter()
        .find(|s| {
            s["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c == "stage_prompts"))
        })
        .expect("a start with stage_prompts");
    round_trips::<StartRunRequest>("start with stage_prompts", start);
}

/// A step's `step` prompt part is its brief, byte for byte: the text the
/// client would send without the prompt. In every step and every execute
/// decision of the fixture, and it comes last.
#[test]
fn every_step_part_is_its_brief() {
    let f = fixture();
    let decisions = items(&f, "decisions")
        .iter()
        .filter(|d| d["kind"] == "execute")
        .map(|d| &d["body"]);
    let mut seen = 0;
    for step in items(&f, "steps").iter().chain(decisions) {
        let Some(prompt) = step.get("prompt") else {
            continue;
        };
        let parts = prompt["parts"].as_array().expect("parts");
        let steps: Vec<&Value> = parts.iter().filter(|p| p["source"] == "step").collect();
        assert_eq!(steps.len(), 1, "{step}");
        assert_eq!(
            parts.last(),
            Some(steps[0]),
            "the step part comes last: {step}"
        );
        let brief = step["brief"].as_str().expect("brief");
        assert_eq!(steps[0]["text"].as_str(), Some(brief), "{step}");
        seen += 1;
    }
    assert!(seen >= 2, "a step and an execute decision with a prompt");
}

/// Tamma engine 14: a tracker_action's `{"from": "stage.field"}` param
/// round-trips unchanged, as a call and inside the step example that makes
/// it (only there: `exact_calls` is at the step's cap of 16); the
/// stage it names is one the step reads. A start's `data_calls` round-trips
/// as sent.
#[test]
fn engine_14_data_calls_round_trip() {
    use tamma_brain_protocol::{StartRunRequest, CAPABILITY_DATA_CALLS};
    let f = fixture();
    let want = serde_json::json!({
        "type": "tracker_action",
        "action": "tracker.issue.create",
        "params": {"items": {"from": "draft_issues.issues"}}
    });
    round_trips::<ExactCall>("call with from", &want);
    let step = items(&f, "steps")
        .iter()
        .find(|s| {
            s["exact_calls"]
                .as_array()
                .is_some_and(|cs| cs.contains(&want))
        })
        .expect("a step with a from call");
    round_trips::<InternalStep>("step with a from call", step);
    let (stage, _) = want["params"]["items"]["from"]
        .as_str()
        .and_then(|p| p.rsplit_once('.'))
        .expect("stage.field");
    assert!(
        items(step, "reads_stages").iter().any(|r| r == stage),
        "{step}"
    );
    let start = items(&f, "start_requests")
        .iter()
        .find(|s| {
            s["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_DATA_CALLS))
        })
        .expect("a start with data_calls");
    round_trips::<StartRunRequest>("start with data_calls", start);
}

/// Tamma engine 15: a wait option's `orchestrator` flag round-trips as the
/// cell sent it; left out it stays out (never `false` on the wire), and a
/// value that is not a JSON boolean does not parse. The answer the
/// Orchestrator sends names `answered_by: auto`.
#[test]
fn an_orchestrator_option_round_trips_and_is_a_boolean() {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, RespondRequest, WaitOption};
    let f = fixture();
    let wait = items(&f["waits"], "kinds")
        .iter()
        .find(|w| {
            w["options"]
                .as_array()
                .is_some_and(|o| o.iter().any(|o| o.get("orchestrator").is_some()))
        })
        .expect("a wait with an orchestrator option")
        .clone();
    round_trips::<InternalAwaitHuman>("wait with orchestrator", &wait);
    let parsed: InternalAwaitHuman = serde_json::from_value(wait.clone()).expect("wait");
    assert!(parsed.options[0].orchestrator);
    assert!(!parsed.options[1].orchestrator);
    assert!(wait["options"][1].get("orchestrator").is_none());

    // `false` is never written; an explicit `false` reads as left out.
    let person_only = WaitOption {
        id: "stop".into(),
        label: "Stop here".into(),
        orchestrator: false,
        approves: false,
        action_key: None,
    };
    assert_eq!(
        serde_json::to_string(&person_only).expect("ser"),
        r#"{"id":"stop","label":"Stop here"}"#
    );
    let explicit: WaitOption =
        serde_json::from_str(r#"{"id":"stop","label":"Stop here","orchestrator":false}"#)
            .expect("explicit false");
    assert_eq!(explicit, person_only);

    for bad in [
        Value::from("true"),
        Value::from(1),
        Value::from(0),
        Value::Null,
        serde_json::json!([true]),
        serde_json::json!({}),
    ] {
        let mut w = wait.clone();
        w["options"][0]["orchestrator"] = bad.clone();
        assert!(
            serde_json::from_value::<InternalAwaitHuman>(w).is_err(),
            "orchestrator {bad} must not parse"
        );
    }

    let mut answer = f["waits"]["answer_by_orchestrator"].clone();
    assert_eq!(answer["answered_by"], "auto");
    assert_eq!(answer["wait_id"], wait["wait_id"]);
    answer["run_token"] = Value::from("v1.sample-token");
    round_trips::<RespondRequest>("waits.answer_by_orchestrator", &answer);
}

/// Engine 26: "Change something first" at an approval, the step that does the
/// work again and its receipt.
#[test]
fn a_change_before_an_approval_round_trips() {
    use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalStep};
    use tamma_brain_protocol::{step_capabilities, RespondRequest, StepReceipt};
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s["rework"]["wait_id"] == "wait-push-7")
        .expect("a step with rework");
    round_trips::<InternalStep>("rework", step);
    let extras = serde_json::from_value::<InternalStep>(step.clone())
        .expect("step")
        .extras;
    assert_eq!(step_capabilities(&extras, &[]), ["approval_changes"]);
    let wait = f["waits"]["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .find(|w| w["wait_id"] == step["rework"]["wait_id"])
        .expect("its approval");
    round_trips::<InternalAwaitHuman>("approval", wait);
    let option = &wait["options"][1];
    assert_eq!(
        option,
        &serde_json::json!({"id": "request_changes", "label": "Change something first"})
    );
    let mut answer = f["waits"]["answer_request_changes"].clone();
    assert_eq!(answer["wait_id"], wait["wait_id"]);
    answer["run_token"] = Value::from("v1.sample-token");
    round_trips::<RespondRequest>("waits.answer_request_changes", &answer);
    let unchanged = items(&f, "receipts")
        .iter()
        .find(|r| r["changed"] == false)
        .expect("a receipt of nothing changed");
    round_trips::<StepReceipt>("unchanged", unchanged);
}

/// Tamma #893: `nothing_to_do` is an outcome of its own and round-trips; the
/// list of outcomes stays closed.
#[test]
fn nothing_to_do_round_trips_and_the_outcomes_stay_closed() {
    use tamma_brain_protocol::{ActionOutcome, StepReceipt};
    let f = fixture();
    let receipt = items(&f, "receipts")
        .iter()
        .find(|r| r["action_outcome"] == "nothing_to_do")
        .expect("a receipt with nothing_to_do");
    round_trips::<StepReceipt>("nothing_to_do", receipt);
    assert_eq!(
        parse::<StepReceipt>(receipt).action_outcome,
        Some(ActionOutcome::NothingToDo)
    );
    for bad in ["nothing-to-do", "NothingToDo", "nothing", "skipped"] {
        let mut r = receipt.clone();
        r["action_outcome"] = Value::from(bad);
        assert!(serde_json::from_value::<StepReceipt>(r).is_err(), "{bad}");
    }
}

/// Tamma #893: the list by which a cell announces such outcomes round-trips
/// in its order, names no one knows included; empty and left out are the
/// same step with no key at all.
#[test]
fn accepted_outcomes_round_trip_and_are_never_written_empty() {
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s.get("accepts_action_outcomes").is_some())
        .expect("a step with accepts_action_outcomes");
    let mut named = step.clone();
    named["accepts_action_outcomes"] = serde_json::json!(["later_value", "nothing_to_do"]);
    round_trips::<InternalStep>("unknown names", &named);

    let mut without = step.clone();
    without
        .as_object_mut()
        .expect("step")
        .remove("accepts_action_outcomes");
    let plain: InternalStep = parse(&without);
    assert!(plain.extras.is_empty());
    let mut empty = step.clone();
    empty["accepts_action_outcomes"] = serde_json::json!([]);
    let empty: InternalStep = parse(&empty);
    assert_eq!(empty, plain);
    let text = serde_json::to_string(&empty).expect("ser");
    assert!(!text.contains("accepts_action_outcomes"), "{text}");

    for bad in [
        Value::Null,
        Value::from("nothing_to_do"),
        serde_json::json!([1]),
    ] {
        let mut s = step.clone();
        s["accepts_action_outcomes"] = bad.clone();
        assert!(serde_json::from_value::<InternalStep>(s).is_err(), "{bad}");
    }
}

/// Engine 28: `accepts_checks_absent` on steps and `checks_absent` on receipts
/// round-trip with closed values `build`, `lint`, `typecheck`, omit when empty,
/// and map invalid receipt values to `invalid_checks_absent`.
#[test]
fn checks_absent_and_accepts_checks_absent_round_trip_and_validate() {
    use tamma_brain_protocol::{
        malformed_receipt_code, StepReceipt, CELL_ERROR_INVALID_CHECKS_ABSENT,
    };
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s.get("accepts_checks_absent").is_some())
        .expect("a step with accepts_checks_absent");
    round_trips::<InternalStep>("accepts_checks_absent", step);

    let mut without = step.clone();
    without
        .as_object_mut()
        .expect("step")
        .remove("accepts_checks_absent");
    let plain: InternalStep = parse(&without);
    assert!(plain.extras.is_empty());
    let mut empty = step.clone();
    empty["accepts_checks_absent"] = serde_json::json!([]);
    let empty: InternalStep = parse(&empty);
    assert_eq!(empty, plain);
    assert!(!serde_json::to_string(&empty)
        .expect("ser")
        .contains("accepts_checks_absent"));

    for bad in [
        serde_json::json!(["tests"]),
        serde_json::json!(["unknown"]),
        serde_json::json!([{"lint": null}]),
        Value::Null,
        Value::from("lint"),
    ] {
        let mut s = step.clone();
        s["accepts_checks_absent"] = bad.clone();
        assert!(serde_json::from_value::<InternalStep>(s).is_err(), "{bad}");
    }

    // Every announced name in the fixture step belongs to its verify_gate checks.
    let gate_checks: BTreeSet<&str> = step["exact_calls"]
        .as_array()
        .expect("exact_calls")
        .iter()
        .filter(|c| c["type"] == "verify_gate")
        .flat_map(|c| c["required_checks"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    for name in step["accepts_checks_absent"]
        .as_array()
        .expect("accepts_checks_absent")
    {
        let name = name.as_str().expect("string");
        assert!(
            gate_checks.contains(name),
            "announced {name} not in step checks {gate_checks:?}"
        );
    }

    // Schemas match the reader's bounds and nullability.
    let next_req: Value =
        serde_json::to_value(schemars::schema_for!(tamma_brain_protocol::NextStepRequest))
            .expect("schema");
    let ca_schema = &next_req["definitions"]["StepReceipt"]["properties"]["checks_absent"];
    assert_eq!(ca_schema["maxItems"], 16, "{ca_schema}");
    assert_eq!(
        ca_schema["type"],
        serde_json::json!(["array", "null"]),
        "{ca_schema}"
    );
    let next_resp: Value = serde_json::to_value(schemars::schema_for!(
        tamma_brain_protocol::NextStepResponse
    ))
    .expect("schema");
    let aca_schema =
        &next_resp["definitions"]["StepDirective"]["properties"]["accepts_checks_absent"];
    assert_eq!(aca_schema["maxItems"], 16, "{aca_schema}");
    assert_eq!(aca_schema["type"], "array", "{aca_schema}");

    let receipt = items(&f, "receipts")
        .iter()
        .find(|r| r.get("checks_absent").is_some())
        .expect("a receipt with checks_absent");
    round_trips::<StepReceipt>("checks_absent", receipt);

    // checks_absent is in the StepReceipt schema and is never reported as unread.
    assert!(tamma_brain_protocol::unread_receipt_fields(
        br#"{"receipt":{"status":"succeeded","checks_absent":["lint"]}}"#
    )
    .is_empty());

    let empty_r: StepReceipt =
        serde_json::from_value(serde_json::json!({"status": "succeeded", "checks_absent": []}))
            .expect("empty");
    assert!(empty_r.checks_absent.is_empty());
    assert!(!serde_json::to_string(&empty_r)
        .expect("ser")
        .contains("checks_absent"));

    let null_r: StepReceipt =
        serde_json::from_value(serde_json::json!({"status": "succeeded", "checks_absent": null}))
            .expect("null");
    assert!(null_r.checks_absent.is_empty());

    let sixteen = Value::Array(vec![Value::from("lint"); 16]);
    let seventeen = Value::Array(vec![Value::from("lint"); 17]);
    let ok_16: StepReceipt = serde_json::from_value(
        serde_json::json!({"status": "succeeded", "checks_absent": sixteen}),
    )
    .expect("16 entries");
    assert_eq!(ok_16.checks_absent.len(), 16);

    for bad in [
        serde_json::json!(["tests"]),
        serde_json::json!(["lint", "tests"]),
        serde_json::json!(["unknown"]),
        serde_json::json!([""]),
        serde_json::json!([null]),
        serde_json::json!("lint"),
        serde_json::json!({}),
        serde_json::json!([1]),
        serde_json::json!([{"lint": null}]),
    ] {
        let body = serde_json::json!({"receipt": {"status": "succeeded", "checks_absent": bad}});
        assert!(
            serde_json::from_value::<StepReceipt>(body["receipt"].clone()).is_err(),
            "{bad}"
        );
        let bytes = serde_json::to_vec(&body).expect("bytes");
        assert_eq!(
            malformed_receipt_code(&bytes),
            Some(CELL_ERROR_INVALID_CHECKS_ABSENT),
            "{bad}"
        );
    }
    let body_17 =
        serde_json::json!({"receipt": {"status": "succeeded", "checks_absent": seventeen}});
    assert!(serde_json::from_value::<StepReceipt>(body_17["receipt"].clone()).is_err());
    assert_eq!(
        malformed_receipt_code(&serde_json::to_vec(&body_17).expect("bytes")),
        Some(CELL_ERROR_INVALID_CHECKS_ABSENT)
    );
}

/// Tamma #892: a wait option's `approves` round-trips as the cell sent it;
/// left out it stays out (never `false` on the wire), and a value that is not
/// a JSON boolean does not parse. It is apart from `orchestrator`.
#[test]
fn an_approving_option_round_trips_and_is_a_boolean() {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, WaitOption};
    let f = fixture();
    let wait = items(&f["waits"], "kinds")
        .iter()
        .find(|w| w["wait_id"] == "wait-approves")
        .expect("a wait with an approving option")
        .clone();
    round_trips::<InternalAwaitHuman>("wait with approves", &wait);
    let parsed: InternalAwaitHuman = serde_json::from_value(wait.clone()).expect("wait");
    assert!(parsed.options[0].approves && !parsed.options[0].orchestrator);
    assert!(!parsed.options[1].approves);
    assert!(wait["options"][1].get("approves").is_none());

    // An explicit `false` reads as left out and is never written.
    for text in [
        r#"{"id":"skip","label":"Skip","approves":false}"#,
        r#"{"id":"skip","label":"Skip"}"#,
    ] {
        let option: WaitOption = serde_json::from_str(text).expect("option");
        assert!(!option.approves);
        assert_eq!(
            serde_json::to_string(&option).expect("ser"),
            r#"{"id":"skip","label":"Skip"}"#
        );
    }
    let both = r#"{"id":"go","label":"Go","orchestrator":true,"approves":true}"#;
    let option: WaitOption = serde_json::from_str(both).expect("option");
    assert_eq!(serde_json::to_string(&option).expect("ser"), both);

    for bad in [
        Value::from("true"),
        Value::from(1),
        Value::Null,
        serde_json::json!([true]),
        serde_json::json!({}),
    ] {
        let mut w = wait.clone();
        w["options"][0]["approves"] = bad.clone();
        assert!(
            serde_json::from_value::<InternalAwaitHuman>(w).is_err(),
            "approves {bad} must not parse"
        );
    }
}

/// Tamma engine 16: a `git.release.publish` tracker_action with a
/// `{"from": "stage.field"}` param round-trips unchanged, as a call and
/// inside the step example that makes it; the stage it names is one the step
/// reads. A start's `release_publish` round-trips as sent. The wire shape is
/// engine 14's: only the action name and the capability are new.
#[test]
fn engine_16_release_publish_round_trips() {
    use tamma_brain_protocol::{StartRunRequest, CAPABILITY_RELEASE_PUBLISH};
    let f = fixture();
    let want = serde_json::json!({
        "type": "tracker_action",
        "action": "git.release.publish",
        "params": {"items": {"from": "draft_release.releases"}}
    });
    round_trips::<ExactCall>("release publish call", &want);
    let step = items(&f, "steps")
        .iter()
        .find(|s| {
            s["exact_calls"]
                .as_array()
                .is_some_and(|cs| cs.contains(&want))
        })
        .expect("a step with a release publish call");
    round_trips::<InternalStep>("step with a release publish call", step);
    let (stage, _) = want["params"]["items"]["from"]
        .as_str()
        .and_then(|p| p.rsplit_once('.'))
        .expect("stage.field");
    assert!(
        items(step, "reads_stages").iter().any(|r| r == stage),
        "{step}"
    );
    let start = items(&f, "start_requests")
        .iter()
        .find(|s| {
            s["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_RELEASE_PUBLISH))
        })
        .expect("a start with release_publish");
    round_trips::<StartRunRequest>("start with release_publish", start);
}

/// Tamma engine 17: a step's `read_only: true` round-trips unchanged, as a
/// step and inside an execute decision; it is only ever `true`. A step
/// without it serializes byte for byte as before: no `read_only` key, and
/// the same text as the step with the flag taken out. A start's
/// `read_only_steps` round-trips as sent.
#[test]
fn engine_17_read_only_round_trips() {
    use tamma_brain_protocol::{
        internal::InternalCellDecision, StartRunRequest, StepExtras, CAPABILITY_READ_ONLY_STEPS,
    };
    let f = fixture();
    let step = items(&f, "steps")
        .iter()
        .find(|s| s.get("read_only").is_some())
        .expect("a read-only step");
    assert_eq!(step["read_only"], Value::Bool(true));
    round_trips::<InternalStep>("read-only step", step);
    let decision = items(&f, "decisions")
        .iter()
        .find(|d| d["kind"] == "execute" && d["body"].get("read_only").is_some())
        .expect("an execute decision with a read-only step");
    assert_eq!(decision["body"]["read_only"], Value::Bool(true));
    round_trips::<InternalCellDecision>("read-only execute", decision);
    // Every other step leaves it out: only ever true.
    for s in items(&f, "steps") {
        assert!(s.get("read_only").is_none_or(|v| v == true), "{s}");
    }

    // Without it: no key, and the same bytes as the flagged step with the
    // flag taken out.
    let parsed: InternalStep = serde_json::from_value(step.clone()).expect("parse");
    assert_eq!(parsed.extras.read_only, Some(true));
    let mut without = parsed.clone();
    without.extras.read_only = None;
    let text = serde_json::to_string(&without).expect("serialize");
    assert!(!text.contains("read_only"), "{text}");
    let mut want = step.clone();
    want.as_object_mut().expect("step").remove("read_only");
    let from_value: InternalStep = serde_json::from_value(want).expect("parse");
    assert_eq!(serde_json::to_string(&from_value).expect("serialize"), text);
    // Extras with nothing set are still empty, so a step's hash is as before.
    assert!(StepExtras::default().is_empty());
    assert_eq!(StepExtras::NONE, StepExtras::default());

    let start = items(&f, "start_requests")
        .iter()
        .find(|s| {
            s["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_READ_ONLY_STEPS))
        })
        .expect("a start with read_only_steps");
    round_trips::<StartRunRequest>("start with read_only_steps", start);
}

/// Tamma engine 18: `merge_pull_request` (a git_action with no other
/// field), `forge.pr.checks.wait` (with a fill and a whole number, and with
/// no params) and `preview.teardown` (a fill) round-trip unchanged, as calls
/// and in their steps; their receipts' results round-trip; a start's
/// `pr_delivery` and `preview_teardown` round-trip as sent.
#[test]
fn engine_18_calls_round_trip() {
    use tamma_brain_protocol::{
        StartRunRequest, StepReceipt, CAPABILITY_PREVIEW_TEARDOWN, CAPABILITY_PR_DELIVERY,
    };
    let f = fixture();
    let with = |key: &str, name: &str| -> Vec<Value> {
        items(&f, "steps")
            .iter()
            .filter(|s| items(s, "exact_calls").iter().any(|c| c[key] == name))
            .cloned()
            .collect()
    };
    let merges = with("action_key", "merge_pull_request");
    let waits = with("action", "forge.pr.checks.wait");
    let teardowns = with("action", "preview.teardown");
    assert_eq!((merges.len(), waits.len(), teardowns.len()), (1, 2, 1));
    assert_eq!(
        merges[0]["exact_calls"][0],
        serde_json::json!({"type": "git_action", "action_key": "merge_pull_request"})
    );
    assert!(waits
        .iter()
        .any(|s| s["exact_calls"][0]["params"]["deadline_minutes"].is_u64()));
    assert!(waits
        .iter()
        .any(|s| s["exact_calls"][0].get("params").is_none()));
    assert!(teardowns[0]["exact_calls"][0]["params"]["environment_id"]["fill"].is_string());
    for s in merges.iter().chain(&waits).chain(&teardowns) {
        round_trips::<InternalStep>("engine 18 step", s);
        for c in items(s, "exact_calls") {
            round_trips::<ExactCall>("engine 18 call", c);
        }
    }
    for result in ["passed", "checks_failed", "still_running"] {
        let r = items(&f, "receipts")
            .iter()
            .find(|r| r["result"] == result)
            .unwrap_or_else(|| panic!("a receipt with {result}"));
        round_trips::<StepReceipt>(result, r);
    }
    for cap in [CAPABILITY_PR_DELIVERY, CAPABILITY_PREVIEW_TEARDOWN] {
        let start = items(&f, "start_requests")
            .iter()
            .find(|s| {
                s["capabilities"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|c| c == cap))
            })
            .unwrap_or_else(|| panic!("a start with {cap}"));
        round_trips::<StartRunRequest>(cap, start);
    }
}

/// Tamma engine 19: `local_flow.run` with a literal `flow` (and a filled
/// `repository`, or none) round-trips unchanged, as do its receipts and a
/// start's `local_flows`.
#[test]
fn engine_19_local_flow_run_round_trips() {
    use tamma_brain_protocol::{StartRunRequest, StepReceipt, CAPABILITY_LOCAL_FLOWS};
    let f = fixture();
    let steps: Vec<&Value> = items(&f, "steps")
        .iter()
        .filter(|s| s["exact_calls"][0]["action"] == "local_flow.run")
        .collect();
    assert_eq!(steps.len(), 2);
    for s in &steps {
        assert_eq!(
            s["exact_calls"][0]["params"]["flow"],
            "run.worktrees.prepare"
        );
        round_trips::<InternalStep>("local_flow.run step", s);
    }
    assert!(steps
        .iter()
        .any(|s| s["exact_calls"][0]["params"]["repository"]["fill"].is_string()));
    let receipts: Vec<&Value> = items(&f, "receipts")
        .iter()
        .filter(|r| r["action_key"] == "local_flow.run")
        .collect();
    assert_eq!(receipts.len(), 3);
    for r in receipts {
        round_trips::<StepReceipt>("local_flow.run receipt", r);
    }
    let start = items(&f, "start_requests")
        .iter()
        .find(|s| {
            s["capabilities"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_LOCAL_FLOWS))
        })
        .expect("a start with local_flows");
    round_trips::<StartRunRequest>("start with local_flows", start);
}

/// Tamma engine 21: `git_action` with `params` and the call type
/// `forge_action` round-trip unchanged; a `red_review` receipt with
/// `coding.red_change_repeat`, the `red_tests_edited` wait (no option for
/// the Orchestrator) and `full.cell_ended_response` with `ended_by_cell`
/// too.
#[test]
fn engine_21_examples_round_trip() {
    use tamma_brain_protocol::{
        internal::{InternalAwaitHuman, InternalCellDirectiveResponse},
        StepReceipt,
    };
    let f = fixture();
    let calls = items(&f, "exact_calls");
    let delete = calls
        .iter()
        .find(|c| c["type"] == "git_action" && c["action_key"] == "git.branch.delete.local")
        .expect("a git.branch.delete.local git_action");
    assert!(delete["params"]["items"]["from"].is_string());
    let forge: Vec<&Value> = calls
        .iter()
        .filter(|c| c["type"] == "forge_action")
        .collect();
    let actions: BTreeSet<&str> = forge
        .iter()
        .map(|c| c["action"].as_str().expect("action"))
        .collect();
    assert_eq!(
        actions,
        BTreeSet::from(["forge.pr.comment", "forge.pr.review.comment"])
    );
    for c in forge.into_iter().chain([delete]) {
        round_trips::<ExactCall>("engine 21 call", c);
    }
    let repeat = items(&f, "receipts")
        .iter()
        .find(|r| r["coding"]["red_change_repeat"].is_string())
        .expect("a receipt with red_change_repeat");
    assert_eq!(repeat["coding"]["red_change_repeat"], "criterion_backed");
    assert_eq!(repeat["review_approved"], false);
    round_trips::<StepReceipt>("red_change_repeat receipt", repeat);
    let wait = f["waits"]["kinds"]
        .as_array()
        .expect("waits")
        .iter()
        .find(|w| w["reason_code"] == "red_tests_edited")
        .expect("a red_tests_edited wait");
    assert!(items(wait, "options")
        .iter()
        .all(|o| o.get("orchestrator").is_none()));
    round_trips::<InternalAwaitHuman>("red_tests_edited wait", wait);
    let ended = &f["full"]["cell_ended_response"];
    assert_eq!(ended["ended_by_cell"], true);
    round_trips::<InternalCellDirectiveResponse>("full.cell_ended_response", ended);
}
