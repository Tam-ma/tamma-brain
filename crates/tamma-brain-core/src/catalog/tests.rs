use crate::sample;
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
    // Call inputs live in the tagged ExactCall alternatives.
    for (ty, inputs) in call_schemas() {
        for k in inputs["properties"]
            .as_object()
            .expect("call properties")
            .keys()
        {
            in_schema.insert(format!("ExactCall.{ty}.{k}"));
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
        Some(ActionOutcome::NothingToDo),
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
                                // Nothing was done, so nothing is delivered.
                                if stage.kind == StageKind::Deliver
                                    && ao == Some(ActionOutcome::NothingToDo)
                                {
                                    assert_ne!(o, outcome::PASS);
                                }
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
    for p in [sample::V1_0_0, sample::V1_1_0] {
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

// ---------------------------------------------------------------------------
// Routing, driven through the real engine from the serialized catalog.
// ---------------------------------------------------------------------------

mod routing {
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tamma_brain_protocol::{
        Decision, IssueContext, NextStepRequest, StartRunRequest, StepReceipt,
    };

    use super::{catalog, gates, outcome};
    use crate::{
        auth::AuthContext,
        engine::Engine,
        pack::{CompiledPack, PlaybookRegistry},
        token::TokenCodec,
        watermark::Watermarker,
    };

    const NOW: u64 = 1_800_000_000_000;

    fn auth() -> AuthContext {
        AuthContext {
            tenant_id: "tenant-a".into(),
            seat_id: "seat-1".into(),
            device_id: "dev-1".into(),
            pool: tamma_brain_protocol::CellPool::Desktop,
            seat_tier: tamma_brain_protocol::SeatTier::Pro,
            test_seat: false,
        }
    }

    fn marker(id: &str) -> Value {
        json!({"stage_id": id, "title": id, "role": "implementer", "tier": "fast", "kind": "work",
               "template": "x", "max_retries": 0, "on_pass": "complete", "on_fail": "halt"})
    }

    /// Stage `s` of `kind` first (the entry), with every route field it may
    /// carry pointing at its own marker stage `m_<field>`.
    fn pack(kind: &str, routes: &[&str], extra: Value) -> String {
        let mut s = json!({"stage_id": "s", "title": "s", "role": "implementer", "tier": "fast",
            "kind": kind, "template": "x", "max_retries": 1});
        if kind == "deliver" {
            s["exact_calls"] = json!([{"type": "git_action", "action_key": "merge"}]);
        }
        let mut stages = vec![];
        for r in routes {
            s[*r] = json!({"goto": format!("m_{r}")});
            stages.push(marker(&format!("m_{r}")));
        }
        for (k, v) in extra.as_object().expect("object") {
            s[k] = v.clone();
        }
        stages.insert(0, s);
        // A deliver stage's on_revise goes back (engine 7): its marker comes first.
        let revise_marker = stages
            .iter()
            .position(|m| m["stage_id"] == "m_on_revise")
            .filter(|_| kind == "deliver");
        if let Some(i) = revise_marker {
            let m = stages.remove(i);
            stages.insert(0, m);
        }
        // This engine, so every route the catalog lists is followed.
        let requires = json!({
            "engine": format!(">={}", crate::catalog::ENGINE_VERSION),
            "gateway": format!(">={}", crate::requires::GATEWAY_VERSION),
        });
        json!({"pack_id": "t", "version": "1.0.0", "workflows": [{
            "workflow_id": "w", "version": "1.0.0", "title": "w", "entry": "s", "min_protocol": 2,
            "requires": requires,
            "limits": {"max_total_steps": 0, "max_loops": 2, "run_ttl_ms": 0, "step_ttl_ms": 60000},
            "gates": gates(), "stages": stages}]})
        .to_string()
    }

    struct Run {
        e: Engine,
        token: String,
        seq: u32,
        stage: String,
    }

    impl Run {
        fn start(pack_json: &str) -> Self {
            let pack = CompiledPack::compile(pack_json, &|_| None).expect("compile");
            let reg = Arc::new(PlaybookRegistry::new(pack, NOW));
            let e = Engine::new(reg, TokenCodec::generate(1), Watermarker::generate());
            let r = e
                .start_run(
                    &auth(),
                    &StartRunRequest {
                        capabilities: Some(vec![
                            tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into(),
                        ]),
                        run_context: None,
                        workflow_id: "w".into(),
                        issue: IssueContext {
                            assumptions: None,
                            title: "Fix the login timeout bug".into(),
                            summary: "Users are logged out after a minute.".into(),
                            labels: vec![],
                            language: None,
                        },
                        client_request_id: None,
                        protocol_version: Some("v2".into()),
                        inputs: None,
                        measured_failure: None,
                    },
                    NOW,
                )
                .expect("start");
            Self {
                e,
                token: r.run_token,
                seq: r.directive.step_seq,
                stage: r.directive.stage_id,
            }
        }

        /// Submit `r`; the next stage id, or the decision kind when none.
        fn step(&mut self, r: StepReceipt) -> String {
            let claims = self
                .e
                .open_bound(&auth(), &self.token, NOW + 1)
                .expect("open");
            let req = NextStepRequest {
                run_token: self.token.clone(),
                step_seq: self.seq,
                stage_id: self.stage.clone(),
                receipt: r,
            };
            let out = self.e.advance(claims, &req, NOW + 1).expect("advance");
            self.token = out.response.run_token.clone();
            match out.response.decision {
                Decision::Execute(d) => {
                    self.seq = d.step_seq;
                    self.stage = d.stage_id.clone();
                    d.stage_id
                }
                Decision::AwaitHuman(_) => "await_human".into(),
                Decision::Complete(_) => "complete".into(),
                Decision::Escalate(_) => "escalate".into(),
                Decision::Halt(_) => "halt".into(),
                Decision::SpawnSubWorkflows(_) => "spawn".into(),
            }
        }
    }

    fn receipt(v: Value) -> StepReceipt {
        let mut base = json!({"status": "succeeded", "documents": [], "tests_passed": true,
            "lint_passed": true, "review_approved": true});
        for (k, x) in v.as_object().expect("object") {
            base[k] = x.clone();
        }
        serde_json::from_value(base).expect("receipt")
    }

    /// A receipt the engine classifies as `outcome` at a stage of `kind`.
    fn receipt_for(kind: &str, outcome: &str) -> Option<StepReceipt> {
        let deliver = kind == "deliver";
        Some(match outcome {
            outcome::PASS if deliver => {
                receipt(json!({"action_key": "merge", "action_outcome": "done"}))
            }
            outcome::PASS => receipt(json!({})),
            outcome::FAIL => receipt(json!({"status": "failed"})),
            outcome::REVISE => receipt(json!({"status": "needs_revision"})),
            outcome::BLOCKED => receipt(json!({"status": "blocked"})),
            outcome::REVIEW_APPROVAL_UNKNOWN => receipt(json!({"review_approved": null})),
            outcome::DENIED => receipt(json!({"action_key": "merge", "action_outcome": "denied"})),
            outcome::NEEDS_APPROVAL => {
                receipt(json!({"action_key": "merge", "action_outcome": "needs_approval"}))
            }
            _ => return None,
        })
    }

    fn catalog_outcomes(kind: &str) -> Vec<Value> {
        catalog()["stage_kinds"]
            .as_array()
            .expect("kinds")
            .iter()
            .find(|k| k["id"] == kind)
            .expect("kind")["outcomes"]
            .as_array()
            .expect("outcomes")
            .clone()
    }

    fn route_fields(kind: &str) -> Vec<String> {
        catalog_outcomes(kind)
            .iter()
            .filter_map(|o| o["route"].as_str().map(String::from))
            .collect()
    }

    #[test]
    fn each_routed_outcome_follows_the_field_the_catalog_names() {
        let mut checked = 0;
        for kind in ["work", "verify", "review", "deliver"] {
            let fields = route_fields(kind);
            let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
            for o in catalog_outcomes(kind) {
                let (Some(name), Some(field)) = (o["outcome"].as_str(), o["route"].as_str()) else {
                    continue;
                };
                if name == outcome::EXHAUSTED {
                    continue; // below
                }
                let r = receipt_for(kind, name).unwrap_or_else(|| panic!("no receipt for {name}"));
                let mut run = Run::start(&pack(kind, &refs, json!({})));
                assert_eq!(run.step(r), format!("m_{field}"), "{kind}/{name}");
                checked += 1;
            }
        }
        assert!(checked >= 10, "only {checked} routes checked");
    }

    #[test]
    fn each_fixed_outcome_goes_where_the_catalog_says() {
        for kind in ["work", "verify", "review", "deliver"] {
            let fields = route_fields(kind);
            let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
            for o in catalog_outcomes(kind) {
                let (Some(name), Some(fixed)) = (o["outcome"].as_str(), o["fixed"].as_str()) else {
                    continue;
                };
                let Some(r) = receipt_for(kind, name) else {
                    continue; // checks_failed: below
                };
                let mut run = Run::start(&pack(kind, &refs, json!({})));
                // Protocol 2: escalate pauses for the person.
                let want = if fixed == "escalate" {
                    "await_human"
                } else {
                    fixed
                };
                assert_eq!(run.step(r), want, "{kind}/{name}");
            }
        }
    }

    #[test]
    fn exhaustion_follows_on_exhausted_only_for_a_goto() {
        let mut run = Run::start(&pack(
            "work",
            &["on_pass", "on_exhausted"],
            json!({"on_fail": "retry"}),
        ));
        let fail = || receipt(json!({"status": "failed"}));
        assert_eq!(run.step(fail()), "s", "first failure retries");
        assert_eq!(run.step(fail()), "m_on_exhausted", "max_retries 1 used up");

        // on_exhausted escalate on a work stage: retries never run out.
        let mut run = Run::start(&pack(
            "work",
            &["on_pass"],
            json!({"on_fail": "retry", "on_exhausted": "escalate"}),
        ));
        for _ in 0..5 {
            assert_eq!(run.step(fail()), "s");
        }
    }

    #[test]
    fn checks_failed_goes_to_the_verify_stages_repair_within_max_loops() {
        let mut v: Value =
            serde_json::from_str(&pack("deliver", &["on_pass"], json!({}))).expect("json");
        // verify (entry) -> deliver; verify's on_fail goes to `repair`.
        let stages = v["workflows"][0]["stages"].as_array_mut().expect("stages");
        stages.insert(
            0,
            json!({"stage_id": "verify", "title": "v", "role": "tester", "tier": "fast",
                   "kind": "verify", "template": "x", "max_retries": 0,
                   "on_pass": {"goto": "s"}, "on_fail": {"goto": "repair"}}),
        );
        let mut repair = super::routing::marker("repair");
        repair["on_pass"] = json!({"goto": "verify"});
        stages.push(repair);
        stages[1]["on_fail"] = json!("halt");
        v["workflows"][0]["entry"] = json!("verify");
        let premerge =
            || receipt(json!({"status": "failed", "notes": crate::engine::PREMERGE_FAILED}));
        let mut run = Run::start(&v.to_string());
        assert_eq!(run.step(receipt(json!({}))), "s");
        assert_eq!(run.step(premerge()), "repair", "loop 1 of 2");

        // max_loops 0: no repair round, the person decides.
        v["workflows"][0]["limits"]["max_loops"] = json!(0);
        let mut run = Run::start(&v.to_string());
        assert_eq!(run.step(receipt(json!({}))), "s");
        assert_eq!(run.step(premerge()), "await_human");

        // No earlier verify stage: on_fail.
        let mut run = Run::start(&pack("deliver", &["on_pass", "on_fail"], json!({})));
        assert_eq!(run.step(premerge()), "m_on_fail");
    }
}

#[test]
fn the_compiler_enforces_the_floor_values_the_catalog_exports() {
    let c = catalog();
    let floor = |path: &str, key: &str| -> u64 {
        c["floors"]
            .as_array()
            .expect("floors")
            .iter()
            .find(|f| f["path"] == path)
            .and_then(|f| f[key].as_u64())
            .unwrap_or_else(|| panic!("{path}.{key}"))
    };
    let retries = floor("workflows[].stages[].max_retries", "max");
    assert!(compiles(json!({"max_retries": retries}), limits()));
    assert!(!compiles(json!({"max_retries": retries + 1}), limits()));

    let step = floor("workflows[].limits.step_ttl_ms", "min");
    let mut l = limits();
    l["step_ttl_ms"] = json!(step);
    assert!(compiles(json!({}), l.clone()));
    l["step_ttl_ms"] = json!(step - 1);
    assert!(!compiles(json!({}), l));

    for (field, path) in [
        ("run_ttl_ms", "workflows[].limits.run_ttl_ms"),
        ("wait_ttl_ms", "workflows[].limits.wait_ttl_ms"),
        ("suspension_ttl_ms", "workflows[].limits.suspension_ttl_ms"),
    ] {
        let (lo, hi) = (floor(path, "min"), floor(path, "max"));
        let mut l = limits();
        l["run_ttl_ms"] = json!(0);
        l[field] = json!(lo);
        assert!(compiles(json!({}), l.clone()), "{field} = min");
        l[field] = json!(lo - 1);
        assert!(!compiles(json!({}), l.clone()), "{field} < min");
        l[field] = json!(hi);
        // step_ttl_ms must stay within run_ttl_ms when that is the field.
        if field == "run_ttl_ms" {
            l["step_ttl_ms"] = json!(60_000);
        }
        assert!(compiles(json!({}), l.clone()), "{field} = max");
        l[field] = json!(hi + 1);
        assert!(!compiles(json!({}), l), "{field} > max");
    }

    let turns = floor("exact_calls[provider_turn].max_turns", "max");
    let call = |n: u64| {
        json!({"exact_calls": [{"type": "provider_turn", "role": "implementer", "tier": "fast",
            "allowed_tools": [], "max_turns": n}]})
    };
    assert!(compiles(call(turns), limits()));
    assert!(!compiles(call(turns + 1), limits()));

    let tools = floor("exact_calls[provider_turn].allowed_tools", "max_items") as usize;
    let names: Vec<String> = (0..=tools).map(|i| format!("t{i}")).collect();
    let with = |t: &[String]| {
        json!({"exact_calls": [{"type": "provider_turn", "role": "implementer", "tier": "fast",
            "allowed_tools": t}]})
    };
    assert!(compiles(with(&names[..tools]), limits()));
    assert!(!compiles(with(&names), limits()));

    let chars = floor("exact_calls[*] names", "max_chars") as usize;
    assert!(compiles(with(&["a".repeat(chars)]), limits()));
    assert!(!compiles(with(&["a".repeat(chars + 1)]), limits()));

    let stages = floor("workflows[].stages", "max_items") as usize;
    let many = |n: usize| -> bool {
        let mut list = vec![stage(json!({"on_pass": {"goto": "s1"}}))];
        for i in 1..n {
            let mut s = stage(json!({}));
            s["stage_id"] = json!(format!("s{i}"));
            if i + 1 < n {
                s["on_pass"] = json!({"goto": format!("s{}", i + 1)});
            }
            list.push(s);
        }
        let v = json!({"pack_id": "t", "version": "1.0.0", "workflows": [{"workflow_id": "w",
            "version": "1.0.0", "title": "w", "entry": "s", "limits": limits(), "gates": gates(),
            "stages": list}]});
        CompiledPack::compile(&v.to_string(), &|_| None).is_ok()
    };
    assert!(many(stages));
    assert!(!many(stages + 1));

    let label = floor("workflows[].stages[].spawn[].label", "max_bytes") as usize;
    let fan = |label: &str| -> bool {
        let v = json!({"pack_id": "t", "version": "1.0.0", "workflows": [
            {"workflow_id": "c", "version": "1.0.0", "title": "c", "entry": "s", "child_only": true,
             "limits": limits(), "gates": gates(), "stages": [stage(json!({}))]},
            {"workflow_id": "w", "version": "1.0.0", "title": "w", "entry": "s",
             "limits": limits(), "gates": gates(), "stages": [
                stage(json!({"on_pass": {"goto": "f"}})),
                {"stage_id": "f", "title": "f", "role": "orchestrator", "tier": "fast",
                 "kind": "fanout", "max_retries": 0, "on_pass": "complete", "on_fail": "halt",
                 "spawn": [{"workflow_id": "c", "role": "implementer", "label": label}]}]}]});
        CompiledPack::compile(&v.to_string(), &|_| None).is_ok()
    };
    assert!(fan(&"a".repeat(label)));
    assert!(!fan(&"a".repeat(label + 1)));
    // Bytes, not characters: 33 two-byte characters are 66 bytes.
    assert!(!fan(&"é".repeat(label / 2 + 1)));
}
