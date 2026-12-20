use std::collections::BTreeSet;

use serde_json::{json, Value};
use tamma_brain_protocol::{ActionOutcome, ReceiptStatus, StepReceipt};

use super::*;
use crate::{engine::classify, pack::CompiledPack};

fn schema() -> Value {
    serde_json::to_value(pack_schema()).expect("schema json")
}

fn enum_values(schema: &Value, def: &str) -> BTreeSet<String> {
    let d = &schema["definitions"][def];
    let mut out = BTreeSet::new();
    let mut collect = |v: &Value| {
        if let Some(a) = v.get("enum").and_then(Value::as_array) {
            out.extend(a.iter().filter_map(Value::as_str).map(String::from));
        }
        // Externally tagged variants with data: {"required": ["goto"], ...}.
        if let Some(r) = v.get("required").and_then(Value::as_array) {
            out.extend(r.iter().filter_map(Value::as_str).map(String::from));
        }
    };
    collect(d);
    for alt in d
        .get("oneOf")
        .or_else(|| d.get("anyOf"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect(alt);
    }
    out
}

fn names<T: serde::Serialize>(xs: &[T]) -> BTreeSet<String> {
    xs.iter().map(ser_name).collect()
}

#[test]
fn every_enum_the_schema_allows_is_in_the_catalog() {
    let s = schema();
    assert_eq!(enum_values(&s, "StageKind"), names(STAGE_KINDS));
    assert_eq!(enum_values(&s, "Role"), names(ROLES));
    assert_eq!(enum_values(&s, "ModelTier"), names(TIERS));
    assert_eq!(enum_values(&s, "DocumentKind"), names(DOCUMENT_KINDS));
    let targets: BTreeSet<String> = targets()
        .iter()
        .map(|t| target_info(t).0.to_string())
        .collect();
    assert_eq!(enum_values(&s, "TargetDef"), targets);
    assert_eq!(
        call_types().into_iter().collect::<BTreeSet<_>>(),
        ["git_action", "mcp_tool", "provider_turn", "verify_gate"]
            .map(String::from)
            .into(),
    );
}

#[test]
fn every_schema_field_has_an_engine_version() {
    let s = schema();
    let mut in_schema = BTreeSet::new();
    let root_props = s["properties"].as_object().expect("root properties");
    for k in root_props.keys() {
        in_schema.insert(format!("PackDocument.{k}"));
    }
    for (def, body) in s["definitions"].as_object().expect("definitions") {
        if let Some(props) = body.get("properties").and_then(Value::as_object) {
            for k in props.keys() {
                in_schema.insert(format!("{def}.{k}"));
            }
        }
    }
    let listed: BTreeSet<String> = FIELD_VERSIONS
        .iter()
        .map(|(t, f, _)| format!("{t}.{f}"))
        .collect();
    let missing: Vec<_> = in_schema.difference(&listed).collect();
    let extra: Vec<_> = listed.difference(&in_schema).collect();
    assert!(
        missing.is_empty(),
        "fields without an engine version: {missing:?}"
    );
    assert!(
        extra.is_empty(),
        "engine versions for unknown fields: {extra:?}"
    );
}

#[test]
fn engine_features_never_exceed_the_engine() {
    let f = engine_features();
    assert!(!f.is_empty());
    for (k, v) in &f {
        assert!(
            (ENGINE_BASELINE..=ENGINE_VERSION).contains(v),
            "{k} needs engine {v}"
        );
    }
    let keys: BTreeSet<_> = f.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(keys.len(), f.len(), "duplicate feature keys");
    for k in [
        "stage_kind:deliver",
        "target:goto",
        "call:provider_turn",
        "delivery_action:merge",
        "template_var:issue.title",
        "field:StageDef.on_denied",
    ] {
        assert!(keys.contains(k), "{k}");
    }
}

fn receipt(v: Value) -> StepReceipt {
    serde_json::from_value(v).expect("receipt")
}

/// A one-workflow pack with a stage of every kind, so each can be classified.
fn all_kinds_pack() -> CompiledPack {
    let pack = json!({
        "pack_id": "t", "version": "1.0.0",
        "workflows": [
            {"workflow_id": "child", "version": "1.0.0", "title": "c", "child_only": true,
             "entry": "w", "min_protocol": 2,
             "limits": {"max_total_steps": 10, "max_loops": 2, "run_ttl_ms": 3600000, "step_ttl_ms": 60000},
             "gates": gates(),
             "stages": [{"stage_id": "w", "title": "w", "role": "implementer", "tier": "fast", "kind": "work",
                         "template": "x", "max_retries": 0, "on_pass": "complete", "on_fail": "halt"}]},
            {"workflow_id": "all", "version": "1.0.0", "title": "a", "entry": "work", "min_protocol": 2,
             "limits": {"max_total_steps": 10, "max_loops": 2, "run_ttl_ms": 3600000, "step_ttl_ms": 60000},
             "gates": gates(),
             "stages": [
                {"stage_id": "work", "title": "w", "role": "implementer", "tier": "fast", "kind": "work",
                 "template": "x", "max_retries": 1, "on_pass": {"goto": "verify"}, "on_fail": "retry",
                 "on_revise": {"goto": "work"}},
                {"stage_id": "verify", "title": "v", "role": "tester", "tier": "fast", "kind": "verify",
                 "template": "x", "max_retries": 1, "requires": {"tests_pass": true},
                 "on_pass": {"goto": "review"}, "on_fail": {"goto": "repair"}},
                {"stage_id": "repair", "title": "r", "role": "repairer", "tier": "fast", "kind": "work",
                 "template": "x", "max_retries": 1, "on_pass": {"goto": "verify"}, "on_fail": "escalate"},
                {"stage_id": "review", "title": "r", "role": "reviewer", "tier": "fast", "kind": "review",
                 "template": "x", "max_retries": 1, "on_pass": {"goto": "fan"}, "on_fail": "escalate",
                 "on_revise": {"goto": "repair"}},
                {"stage_id": "fan", "title": "f", "role": "orchestrator", "tier": "fast", "kind": "fanout",
                 "max_retries": 0, "spawn": [{"workflow_id": "child", "role": "implementer", "label": "c"}],
                 "on_pass": {"goto": "merge"}, "on_fail": "escalate"},
                {"stage_id": "merge", "title": "m", "role": "implementer", "tier": "fast", "kind": "deliver",
                 "template": "x", "max_retries": 1,
                 "exact_calls": [{"type": "git_action", "action_key": "merge"}],
                 "on_pass": "complete", "on_fail": "escalate"}
             ]}
        ]
    });
    CompiledPack::compile(&pack.to_string(), &|_| None).expect("compile")
}

fn gates() -> Value {
    json!({"ambiguity": {"pass_at": 0.7, "revise_at": 0.4}, "plan": {"pass_at": 0.7, "revise_at": 0.4},
           "gate": {"pass_at": 0.7, "revise_at": 0.4}, "autonomy": {"guided": 0.5, "autonomous": 0.8}})
}

#[test]
fn every_outcome_the_engine_classifies_is_listed_for_its_stage_kind() {
    let pack = all_kinds_pack();
    let wf = &pack.workflows["all"];
    let statuses = [
        ReceiptStatus::Succeeded,
        ReceiptStatus::Failed,
        ReceiptStatus::NeedsRevision,
        ReceiptStatus::Blocked,
    ];
    let outcomes = [
        None,
        Some(ActionOutcome::Done),
        Some(ActionOutcome::NeedsApproval),
        Some(ActionOutcome::Denied),
    ];
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for stage in wf.stages.iter().filter(|s| s.kind != StageKind::Fanout) {
        let allowed = stage_outcomes(stage.kind);
        for status in statuses {
            for approved in [None, Some(true), Some(false)] {
                for tests in [None, Some(true), Some(false)] {
                    for ao in outcomes {
                        for notes in [None, Some(crate::engine::PREMERGE_FAILED)] {
                            let mut r = receipt(json!({"status": status, "documents": []}));
                            r.review_approved = approved;
                            r.tests_passed = tests;
                            r.action_outcome = ao;
                            r.action_key = Some("merge".into());
                            r.notes = notes.map(String::from);
                            for v2 in [false, true] {
                                let o = outcome_name(&classify(stage, &r, v2));
                                seen.insert(o);
                                assert!(
                                    allowed.contains(&o),
                                    "{:?} stage produced {o}, not in {allowed:?}",
                                    stage.kind
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    // The enumeration reaches every classified outcome at least once.
    for o in [
        outcome::PASS,
        outcome::FAIL,
        outcome::REVISE,
        outcome::BLOCKED,
        outcome::REVIEW_APPROVAL_UNKNOWN,
        outcome::NEEDS_APPROVAL,
        outcome::DENIED,
        outcome::CHECKS_FAILED,
    ] {
        assert!(seen.contains(o), "{o} never produced");
    }
}

#[test]
fn every_listed_route_is_a_stage_field() {
    let s = schema();
    let stage_props = s["definitions"]["StageDef"]["properties"]
        .as_object()
        .expect("StageDef");
    for k in STAGE_KINDS {
        for o in stage_kind_info(*k).2 {
            if let Some(r) = o.route {
                assert!(stage_props.contains_key(r), "{r}");
            }
            assert!(o.route.is_some() ^ o.fixed.is_some());
        }
    }
}

fn one_stage_pack(stage: Value, limits: Value) -> String {
    json!({
        "pack_id": "t", "version": "1.0.0",
        "workflows": [{"workflow_id": "w", "version": "1.0.0", "title": "w", "entry": "s",
            "limits": limits, "gates": gates(), "stages": [stage]}]
    })
    .to_string()
}

fn limits() -> Value {
    json!({"max_total_steps": 10, "max_loops": 2, "run_ttl_ms": 3600000, "step_ttl_ms": 60000})
}

fn stage(extra: Value) -> Value {
    let mut s = json!({"stage_id": "s", "title": "s", "role": "implementer", "tier": "fast",
        "kind": "work", "template": "x", "max_retries": 0, "on_pass": "complete", "on_fail": "halt"});
    for (k, v) in extra.as_object().expect("object") {
        s[k] = v.clone();
    }
    s
}

fn compiles(stage_extra: Value, limits: Value) -> bool {
    CompiledPack::compile(&one_stage_pack(stage(stage_extra), limits), &|_| None).is_ok()
}

#[test]
fn the_compiler_enforces_the_exported_floors() {
    use floors::*;
    assert!(compiles(json!({"max_retries": MAX_RETRIES}), limits()));
    assert!(!compiles(json!({"max_retries": MAX_RETRIES + 1}), limits()));

    let mut l = limits();
    l["step_ttl_ms"] = json!(MIN_STEP_TTL_MS);
    assert!(compiles(json!({}), l.clone()));
    l["step_ttl_ms"] = json!(MIN_STEP_TTL_MS - 1);
    assert!(!compiles(json!({}), l));

    let mut l = limits();
    l["run_ttl_ms"] = json!(MIN_RUN_TTL_MS - 1);
    assert!(!compiles(json!({}), l.clone()));
    l["run_ttl_ms"] = json!(MAX_TOKEN_TTL_MS + 1);
    assert!(!compiles(json!({}), l.clone()));
    l["run_ttl_ms"] = json!(0);
    assert!(compiles(json!({}), l));

    let mut l = limits();
    l["wait_ttl_ms"] = json!(MIN_WAIT_TTL_MS - 1);
    assert!(!compiles(json!({}), l.clone()));
    l["wait_ttl_ms"] = json!(MIN_WAIT_TTL_MS);
    assert!(compiles(json!({}), l));

    let tools: Vec<String> = (0..=MAX_ALLOWED_TOOLS).map(|i| format!("t{i}")).collect();
    let call = |tools: &[String]| {
        json!({"exact_calls": [{"type": "provider_turn", "role": "implementer", "tier": "fast",
            "allowed_tools": tools}]})
    };
    assert!(compiles(call(&tools[..MAX_ALLOWED_TOOLS]), limits()));
    assert!(!compiles(call(&tools), limits()));
    let long = "a".repeat(MAX_CALL_TOKEN_CHARS + 1);
    assert!(!compiles(call(&[long]), limits()));
    let turns = |n: u16| {
        json!({"exact_calls": [{"type": "provider_turn", "role": "implementer", "tier": "fast",
            "allowed_tools": [], "max_turns": n}]})
    };
    assert!(compiles(turns(MAX_PROVIDER_TURNS), limits()));
    assert!(!compiles(turns(MAX_PROVIDER_TURNS + 1), limits()));
    assert!(!compiles(turns(0), limits()));
}

#[test]
fn default_calls_use_the_catalog_tools() {
    let pack = CompiledPack::compile(&one_stage_pack(stage(json!({})), limits()), &|_| None)
        .expect("compile");
    let st = &pack.workflows["w"].stages[0];
    match &st.exact_calls[0] {
        ExactCall::ProviderTurn { allowed_tools, .. } => {
            assert_eq!(allowed_tools, &default_tools(Role::Implementer).to_vec());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_template_var_parses_and_unknown_ones_do_not() {
    let all: String = Var::ALL
        .iter()
        .map(|(n, _)| format!("{{{{{n}}}}} "))
        .collect();
    let t = crate::compiler::Template::parse(&all).expect("parse");
    for (_, v) in Var::ALL {
        assert!(t.uses(*v));
    }
    assert!(crate::compiler::Template::parse("{{issue.secret}}").is_err());
}

#[test]
fn the_catalog_describes_the_reference_packs() {
    let c = catalog();
    assert_eq!(c["source"], "lite");
    assert_eq!(c["engine"]["current"], json!(ENGINE_VERSION));
    let kinds: BTreeSet<&str> = c["stage_kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .filter_map(|k| k["id"].as_str())
        .collect();
    for p in [
        crate::pack::REFERENCE_PACK_1_0_JSON,
        crate::pack::REFERENCE_PACK_1_1_JSON,
    ] {
        let doc: PackDocument = serde_json::from_str(p).expect("pack");
        for w in &doc.workflows {
            for s in &w.stages {
                assert!(kinds.contains(ser_name(&s.kind).as_str()));
            }
        }
    }
    // Every call input schema stands alone (no dangling refs).
    let text = c["actions"].to_string();
    assert!(!text.contains("$ref"), "{text}");
}
