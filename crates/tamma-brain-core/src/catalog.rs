//! What a Lite playbook can use, as data.
//!
//! The pack compiler enforces these floors, and the flow catalog exported to
//! `schemas/flows/v1/lite-catalog.json` is built from the same constants and
//! tables, so the editor and the gateway can never disagree. Everything a
//! playbook may choose (stages, routes, limits, templates, calls) lives in the
//! pack; code keeps only the step kinds, the calls the client executes, and the
//! safety floors below.
//!
//! Drift guards live in this module's tests: every enum variant the schema
//! allows has a catalog entry, every stage outcome the engine can produce is
//! listed, and every authoring field has an engine-version entry.

use schemars::{schema::RootSchema, schema_for};
use serde_json::{json, Map, Value};
use tamma_brain_protocol::{
    limits::{MAX_EXACT_CALLS, MAX_PROVIDER_TURNS, MAX_WORKFLOW_DEPTH},
    DeliveryAction, DocumentKind, ExactCall, HaltCode, ModelTier, Role, RunOutcome,
};

use crate::{
    compiler::Var,
    pack::{PackDocument, StageKind, TargetDef},
};

/// Version of the catalog file's own layout.
pub const CATALOG_FORMAT: u32 = 1;

/// Engine API version of this build. It rises whenever the pack format, a
/// stage kind, a call, a route, a template variable or an event shape is added
/// or changed. Every feature in [`ENGINE_FEATURES`] names the version that
/// introduced it.
pub const ENGINE_VERSION: u32 = 7;

/// Engine that follows a deliver stage's `on_revise` for a `needs_revision`
/// receipt (feature `route:deliver.on_revise`). A playbook declaring an older
/// engine keeps such a receipt a failed attempt, even with `on_revise` set.
pub const DELIVER_REVISE_ENGINE: u32 = 7;

/// Oldest engine version the catalog describes.
pub const ENGINE_BASELINE: u32 = 1;

/// Safety floors: code ceilings and minimums a pack must stay within. The
/// compiler enforces exactly these values.
pub mod floors {
    use crate::store::DEFAULT_HIGH_WATER_TTL_MS;

    pub const MIN_STAGES: usize = 1;
    pub const MAX_STAGES: usize = 64;
    pub const MAX_RETRIES: u8 = 10;
    /// `step_ttl_ms` lower bound; the upper bound is the run's token lifetime.
    pub const MIN_STEP_TTL_MS: u64 = 10_000;
    /// `run_ttl_ms` bounds when not `0` (unbounded).
    pub const MIN_RUN_TTL_MS: u64 = 60_000;
    pub const MAX_TOKEN_TTL_MS: u64 = DEFAULT_HIGH_WATER_TTL_MS;
    /// `wait_ttl_ms` / `suspension_ttl_ms` lower bound when not `0`.
    pub const MIN_WAIT_TTL_MS: u64 = 1_000;
    pub const MIN_PROTOCOL: u8 = 1;
    pub const MAX_PROTOCOL: u8 = 2;
    pub const MIN_SPAWN: usize = 1;
    pub const MAX_SPAWN: usize = crate::token::MAX_PENDING_CHILDREN;
    /// UTF-8 bytes, not characters.
    pub const MAX_SPAWN_LABEL_BYTES: usize = 64;
    /// `reads_stages` entries per stage.
    pub const MAX_READS_STAGES: usize = 8;
    pub const MAX_ALLOWED_TOOLS: usize = 64;
    pub const MAX_REQUIRED_CHECKS: usize = 32;
    /// Length of a tool name, gate id, check id, action key or MCP name.
    pub const MAX_CALL_TOKEN_CHARS: usize = 128;
    /// Characters allowed in those tokens besides ASCII letters and digits.
    pub const CALL_TOKEN_EXTRA_CHARS: &str = "-_.:/#";
}

/// How a stage kind's step results route. `route` names the stage field the
/// engine follows; `fixed` is used when the route is decided by code.
const EXHAUSTED_MEANING: &str = "Retries used up. Applies only when on_exhausted is a goto, or on a protocol-2 deliver stage whose on_exhausted is escalate and on_denied is not; otherwise a retrying stage keeps retrying (runs work until done).";

struct OutcomeRoute {
    outcome: &'static str,
    route: Option<&'static str>,
    fixed: Option<&'static str>,
    meaning: &'static str,
}

const fn via(outcome: &'static str, route: &'static str, meaning: &'static str) -> OutcomeRoute {
    OutcomeRoute {
        outcome,
        route: Some(route),
        fixed: None,
        meaning,
    }
}

const fn fixed(outcome: &'static str, to: &'static str, meaning: &'static str) -> OutcomeRoute {
    OutcomeRoute {
        outcome,
        route: None,
        fixed: Some(to),
        meaning,
    }
}

/// Stage outcome names. [`crate::engine::Outcome`] maps onto these one to one
/// (see the tests), plus `exhausted` (retries used up) and `depth_limit`.
pub mod outcome {
    pub const PASS: &str = "pass";
    pub const FAIL: &str = "fail";
    pub const REVISE: &str = "revise";
    pub const BLOCKED: &str = "blocked";
    pub const EXHAUSTED: &str = "exhausted";
    pub const REVIEW_APPROVAL_UNKNOWN: &str = "review_approval_unknown";
    pub const NEEDS_APPROVAL: &str = "needs_approval";
    pub const DENIED: &str = "denied";
    pub const CHECKS_FAILED: &str = "checks_failed";
    pub const DEPTH_LIMIT: &str = "depth_limit";
}

/// The catalog name of an engine step outcome. Exhaustive, so a new
/// [`crate::engine::Outcome`] cannot ship without a catalog entry.
pub const fn outcome_name(o: &crate::engine::Outcome) -> &'static str {
    use crate::engine::Outcome as O;
    match o {
        O::Pass => outcome::PASS,
        O::Fail => outcome::FAIL,
        O::Revise => outcome::REVISE,
        O::Blocked => outcome::BLOCKED,
        O::ReviewApprovalUnknown => outcome::REVIEW_APPROVAL_UNKNOWN,
        O::ActionNeedsApproval => outcome::NEEDS_APPROVAL,
        O::DeliveryDenied => outcome::DENIED,
        O::ChecksFailed => outcome::CHECKS_FAILED,
    }
}

/// The outcomes a stage of kind `k` can end with, by catalog name.
pub fn stage_outcomes(k: StageKind) -> Vec<&'static str> {
    stage_kind_info(k).2.iter().map(|o| o.outcome).collect()
}

fn stage_kind_info(k: StageKind) -> (&'static str, &'static str, Vec<OutcomeRoute>, u8) {
    use outcome::*;
    let common = || {
        vec![
            via(PASS, "on_pass", "The step met the stage's requirements."),
            via(FAIL, "on_fail", "The step failed or missed a requirement."),
            via(
                REVISE,
                "on_revise",
                "The step asked for a revision (falls back to on_fail when on_revise is not set).",
            ),
            fixed(BLOCKED, "escalate", "The client reported it cannot go on."),
            via(EXHAUSTED, "on_exhausted", EXHAUSTED_MEANING),
        ]
    };
    match k {
        StageKind::Work => (
            "Work",
            "One governed model turn that produces documents (plan, patch, report).",
            common(),
            1,
        ),
        StageKind::Verify => (
            "Verify",
            "A model turn plus a verification gate; requires.tests_pass / lint_pass must be reported true.",
            common(),
            1,
        ),
        StageKind::Review => {
            let mut v = common();
            v.push(fixed(
                REVIEW_APPROVAL_UNKNOWN,
                "await_human",
                "No verdict reported (protocol v2 asks the person; v1 counts it as fail).",
            ));
            (
                "Review",
                "A model review; review_approved routes pass, changes requested routes revise.",
                v,
                1,
            )
        }
        StageKind::Fanout => (
            "Fan-out",
            "Spawns child playbooks (spawn) and waits for their fan-in. Cannot be the entry or retry.",
            vec![
                via(PASS, "on_pass", "Every awaited child succeeded."),
                via(FAIL, "on_fail", "A child failed."),
                via(
                    DEPTH_LIMIT,
                    "on_depth_limit",
                    "Spawning would exceed the depth floor (default halt).",
                ),
            ],
            1,
        ),
        StageKind::Deliver => (
            "Deliver",
            "Requests exactly one delivery action (git_action push, open_pull_request or merge); the client gates it by the user's automation level. Protocol v2 only.",
            vec![
                via(PASS, "on_pass", "The action ran (outcome done)."),
                via(FAIL, "on_fail", "The step failed."),
                via(
                    REVISE,
                    "on_revise",
                    "Engine 7: the action was not taken because the change must be checked again (receipt needs_revision, e.g. notes git_action.unverified_change when the change is no longer verified). Followed only when on_revise is set and the playbook declares requires.engine >=7; otherwise it counts as fail. A route back counts as a loop: while the run's loop count is below limits.max_loops it goes there and through the stages that follow, else the run asks the person (change_unverified).",
                ),
                fixed(
                    BLOCKED,
                    "escalate",
                    "The client reported it cannot go on and gave no action outcome.",
                ),
                fixed(
                    NEEDS_APPROVAL,
                    "await_human",
                    "The action waits for the person's approval.",
                ),
                via(
                    DENIED,
                    "on_denied",
                    "The action was denied (default: complete as not_delivered).",
                ),
                fixed(
                    CHECKS_FAILED,
                    "repair",
                    "The change failed its done checks before the action (receipt notes git_action.premerge_failed). It goes where the nearest earlier verify stage's on_fail goto points while the run's loop count is below limits.max_loops (0 allows no repair round), then escalates. With no such verify stage it follows on_fail.",
                ),
                via(EXHAUSTED, "on_exhausted", EXHAUSTED_MEANING),
            ],
            2,
        ),
    }
}

/// Every stage kind, in catalog order. A new [`StageKind`] variant fails the
/// exhaustive match in [`stage_kind_info`] until it is described here.
pub const STAGE_KINDS: &[StageKind] = &[
    StageKind::Work,
    StageKind::Verify,
    StageKind::Review,
    StageKind::Fanout,
    StageKind::Deliver,
];

fn target_info(t: &TargetDef) -> (&'static str, &'static str) {
    match t {
        TargetDef::Goto(_) => ("goto", "Go to the named stage ({\"goto\": \"stage_id\"})."),
        TargetDef::Complete => ("complete", "Finish the run as succeeded."),
        TargetDef::Retry => (
            "retry",
            "Run the same stage again (counts against max_retries; not allowed for on_pass, on_exhausted, on_depth_limit, on_denied).",
        ),
        TargetDef::Escalate => (
            "escalate",
            "Hand the run to the person: protocol 2 pauses for an answer (await_human); protocol 1 ends the run escalated.",
        ),
        TargetDef::Halt => ("halt", "Stop the run (policy violation)."),
    }
}

fn targets() -> Vec<TargetDef> {
    vec![
        TargetDef::Goto(String::new()),
        TargetDef::Complete,
        TargetDef::Retry,
        TargetDef::Escalate,
        TargetDef::Halt,
    ]
}

pub const ROLES: &[Role] = &Role::ALL;

/// Engine version that introduced each wire role: the original 6 roles came in
/// engine 1; the 12 newly added canonical roles (Story D15-1) came in engine 4.
pub const fn role_engine_version(r: Role) -> u32 {
    match r {
        Role::Orchestrator
        | Role::Tester
        | Role::Reviewer
        | Role::Planner
        | Role::Implementer
        | Role::Repairer => 1,
        Role::ProductOwner
        | Role::Developer
        | Role::Devops
        | Role::Sre
        | Role::Architect
        | Role::Pentester
        | Role::TechWriter
        | Role::UxDesigner
        | Role::Researcher
        | Role::Dba
        | Role::ScrumMaster
        | Role::Support => 4,
    }
}

pub const TIERS: &[ModelTier] = &[ModelTier::Fast, ModelTier::Balanced, ModelTier::Frontier];

pub const DOCUMENT_KINDS: &[DocumentKind] = &[
    DocumentKind::Plan,
    DocumentKind::Patch,
    DocumentKind::Review,
    DocumentKind::TestReport,
    DocumentKind::Summary,
    DocumentKind::Other,
];

pub const DELIVERY_ACTIONS: &[DeliveryAction] = &[
    DeliveryAction::Push,
    DeliveryAction::OpenPullRequest,
    DeliveryAction::Merge,
];

pub const RUN_OUTCOMES: &[RunOutcome] = &[
    RunOutcome::Succeeded,
    RunOutcome::NotDelivered,
    RunOutcome::Escalated,
    RunOutcome::Halted,
    RunOutcome::WaitExpired,
];

/// Halt codes the pack engine itself produces (the rest belong to the wire
/// protocol and other backends).
pub const ENGINE_HALT_CODES: &[HaltCode] = &[HaltCode::PolicyViolation, HaltCode::Cancelled];

/// What each `limits` field does at run time. Only `step_ttl_ms` and
/// `max_loops` change how a pack-engine run behaves; the others are checked
/// at load and bound token lifetimes but end no run (owner decision: runs
/// work until done).
pub const LIMITS: &[(&str, bool, &str)] = &[
    (
        "max_total_steps",
        false,
        "Checked at load; not enforced (runs work until done).",
    ),
    (
        "max_loops",
        true,
        "Repair rounds after a deliver stage's done checks fail, and (engine 7) rounds back from a deliver stage's on_revise; 0 allows none.",
    ),
    (
        "run_ttl_ms",
        false,
        "Checked at load; caps step_ttl_ms, wait_ttl_ms and suspension_ttl_ms. 0 = unbounded.",
    ),
    (
        "step_ttl_ms",
        true,
        "How long a step's token stays valid (the client resumes an expired step with respond).",
    ),
    (
        "wait_ttl_ms",
        false,
        "Checked at load; human waits are bounded by the token's idle window.",
    ),
    (
        "suspension_ttl_ms",
        false,
        "Checked at load; suspended runs are bounded by the token's idle window.",
    ),
];

/// Wire-protocol halt codes.
pub const HALT_CODES: &[HaltCode] = &[
    HaltCode::StepBudgetExhausted,
    HaltCode::RunExpired,
    HaltCode::PolicyViolation,
    HaltCode::WaitExpired,
    HaltCode::Cancelled,
];

/// Tools a stage gets when it does not author `exact_calls`. The compiler's
/// default calls read this table.
pub const fn default_tools(role: Role) -> &'static [&'static str] {
    match role {
        Role::Planner
        | Role::Architect
        | Role::Reviewer
        | Role::Pentester
        | Role::ProductOwner
        | Role::Researcher
        | Role::UxDesigner
        | Role::TechWriter
        | Role::ScrumMaster
        | Role::Support => &["read_file", "search"],
        Role::Implementer
        | Role::Repairer
        | Role::Developer
        | Role::Devops
        | Role::Sre
        | Role::Dba => &["read_file", "search", "edit_file", "run_tests"],
        Role::Tester => &["read_file", "search", "run_tests", "run_lint"],
        Role::Orchestrator => &[],
    }
}

fn call_info(type_id: &str) -> (&'static str, bool, &'static str) {
    match type_id {
        "provider_turn" => (
            "Model turn",
            true,
            "One model conversation as role on a tier, limited to allowed_tools and an optional turn budget.",
        ),
        "verify_gate" => (
            "Verification gate",
            false,
            "Run checks; every required check must be reported.",
        ),
        "git_action" => (
            "Git action",
            true,
            "A pre-approved git action by key. In deliver stages: push, open_pull_request or merge, gated by the user's automation level.",
        ),
        "mcp_tool" => (
            "MCP tool",
            true,
            "Invoke one MCP tool whose arguments validate against the referenced schema.",
        ),
        _ => ("", true, ""),
    }
}

/// The engine version that introduced each feature a pack can use. Feature
/// keys: `stage_kind:<id>`, `target:<id>`, `call:<type>`,
/// `delivery_action:<key>`, `template_var:<name>`, `field:<Type>.<field>`,
/// `route:<stage kind>.<field>` (a route a stage kind newly follows).
pub fn engine_features() -> Vec<(String, u32)> {
    let mut f: Vec<(String, u32)> = Vec::new();
    for k in STAGE_KINDS {
        f.push((format!("stage_kind:{}", ser_name(k)), 1));
    }
    for t in targets() {
        f.push((format!("target:{}", target_info(&t).0), 1));
    }
    for c in call_types() {
        f.push((format!("call:{c}"), 1));
    }
    for a in DELIVERY_ACTIONS {
        f.push((format!("delivery_action:{}", a.action_key()), 1));
    }
    for r in ROLES {
        f.push((format!("role:{}", r.as_str()), role_engine_version(*r)));
    }
    for (name, _) in Var::ALL {
        f.push((format!("template_var:{name}"), 1));
    }
    // Event shape: every pack-engine event names its flow and version.
    for field in ["flow_id", "flow_version", "pack_version"] {
        f.push((format!("event_field:{field}"), 2));
    }
    // Routing a field already had, newly followed for a stage kind.
    f.push(("route:deliver.on_revise".to_string(), DELIVER_REVISE_ENGINE));
    for (ty, field, ver) in FIELD_VERSIONS {
        f.push((format!("field:{ty}.{field}"), *ver));
    }
    f.sort();
    f
}

/// Authoring fields and the engine version that introduced each. The test
/// `every_schema_field_has_an_engine_version` keeps this complete.
pub const FIELD_VERSIONS: &[(&str, &str, u32)] = &[
    ("PackDocument", "pack_id", 1),
    ("PackDocument", "version", 1),
    ("PackDocument", "workflows", 1),
    ("PackDocument", "orc", 1),
    ("WorkflowDef", "workflow_id", 1),
    ("WorkflowDef", "version", 1),
    ("WorkflowDef", "title", 1),
    ("WorkflowDef", "child_only", 1),
    ("WorkflowDef", "min_protocol", 1),
    ("WorkflowDef", "entry", 1),
    ("WorkflowDef", "limits", 1),
    ("WorkflowDef", "gates", 1),
    ("WorkflowDef", "stages", 1),
    ("WorkflowDef", "changelog", 2),
    ("WorkflowDef", "requires", 3),
    ("RequiresDef", "engine", 3),
    ("RequiresDef", "gateway", 3),
    ("LimitsDef", "max_total_steps", 1),
    ("LimitsDef", "max_loops", 1),
    ("LimitsDef", "run_ttl_ms", 1),
    ("LimitsDef", "step_ttl_ms", 1),
    ("LimitsDef", "wait_ttl_ms", 1),
    ("LimitsDef", "suspension_ttl_ms", 1),
    ("GatesDef", "ambiguity", 1),
    ("GatesDef", "plan", 1),
    ("GatesDef", "gate", 1),
    ("GatesDef", "autonomy", 1),
    ("Band", "pass_at", 1),
    ("Band", "revise_at", 1),
    ("AutonomyDef", "guided", 1),
    ("AutonomyDef", "autonomous", 1),
    ("StageDef", "stage_id", 1),
    ("StageDef", "title", 1),
    ("StageDef", "role", 1),
    ("StageDef", "tier", 1),
    ("StageDef", "kind", 1),
    ("StageDef", "template", 1),
    ("StageDef", "template_file", 1),
    ("StageDef", "acceptance_checks", 1),
    ("StageDef", "max_retries", 1),
    ("StageDef", "requires", 1),
    ("StageDef", "on_pass", 1),
    ("StageDef", "on_fail", 1),
    ("StageDef", "on_revise", 1),
    ("StageDef", "on_exhausted", 1),
    ("StageDef", "spawn", 1),
    ("StageDef", "await_all", 1),
    ("StageDef", "on_depth_limit", 1),
    ("StageDef", "exact_calls", 1),
    ("StageDef", "on_denied", 1),
    ("StageDef", "reads_stages", 5),
    ("StageDef", "prompt", 6),
    ("StagePromptDef", "role", 6),
    ("StagePromptDef", "action", 6),
    ("Requirements", "tests_pass", 1),
    ("Requirements", "lint_pass", 1),
    ("Requirements", "documents", 1),
    ("Requirements", "document_aliases", 1),
    ("SpawnDef", "workflow_id", 1),
    ("SpawnDef", "role", 1),
    ("SpawnDef", "label", 1),
    ("SpawnDef", "version", 2),
    ("OrcPolicyDef", "role_providers", 1),
    ("OrcPolicyDef", "cross_provider_review", 1),
    ("ExactCall.provider_turn", "role", 1),
    ("ExactCall.provider_turn", "tier", 1),
    ("ExactCall.provider_turn", "allowed_tools", 1),
    ("ExactCall.provider_turn", "max_turns", 1),
    ("ExactCall.verify_gate", "gate_id", 1),
    ("ExactCall.verify_gate", "required_checks", 1),
    ("ExactCall.git_action", "action_key", 1),
    ("ExactCall.mcp_tool", "server", 1),
    ("ExactCall.mcp_tool", "tool", 1),
    ("ExactCall.mcp_tool", "args_schema_ref", 1),
];

fn ser_name<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        Ok(Value::Object(m)) => m.keys().next().cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

/// The `type` of every [`ExactCall`] variant, read from its schema.
fn call_types() -> Vec<String> {
    call_schemas().into_iter().map(|(t, _)| t).collect()
}

/// Call types and fields only Elsa cells send. Lite packs refuse them (see
/// `validate_exact_calls`), so the flow catalog leaves them out.
pub(crate) const CELL_ONLY_CALLS: &[&str] = &[
    "file_issue",
    "project_probe",
    "hygiene_action",
    "done_facts",
    "tracker_action",
    "forge_action",
    // Tamma engine 22: a disputed refusal's check; a pack refuses nothing.
    "verify_refusal",
];
pub(crate) const CELL_ONLY_FIELDS: &[(&str, &str)] = &[
    ("provider_turn", "timeout_ms"),
    ("provider_turn", "skill"),
    ("verify_gate", "checks"),
    ("git_action", "base_ref"),
    ("git_action", "allow_detached"),
    ("git_action", "params"),
];

/// Each [`ExactCall`] variant a Lite pack may use, with its input schema,
/// split out of the tagged enum.
fn call_schemas() -> Vec<(String, Value)> {
    let root = serde_json::to_value(schema_for!(ExactCall)).unwrap_or(Value::Null);
    let defs = root.get("definitions").cloned().unwrap_or(Value::Null);
    let mut out = Vec::new();
    for v in root
        .get("oneOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let ty = v
            .pointer("/properties/type/enum/0")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if CELL_ONLY_CALLS.contains(&ty.as_str()) {
            continue;
        }
        let mut s = v.clone();
        if let Some(props) = s.get_mut("properties").and_then(Value::as_object_mut) {
            props.remove("type");
            for (_, field) in CELL_ONLY_FIELDS.iter().filter(|(t, _)| *t == ty) {
                props.remove(*field);
            }
        }
        if let Some(req) = s.get_mut("required").and_then(Value::as_array_mut) {
            req.retain(|r| r != "type");
        }
        if let Some(o) = s.as_object_mut() {
            o.remove("description");
            if defs.is_object() {
                o.insert("definitions".into(), defs.clone());
            }
        }
        out.push((ty, inline_refs(s)));
    }
    out
}

/// Replace `#/definitions/X` references by the definition itself, so each
/// call's input schema stands alone.
fn inline_refs(mut v: Value) -> Value {
    let defs = v
        .as_object_mut()
        .and_then(|o| o.remove("definitions"))
        .unwrap_or(Value::Null);
    fn walk(v: &mut Value, defs: &Value) {
        match v {
            Value::Object(o) => {
                if let Some(r) = o.get("$ref").and_then(Value::as_str) {
                    if let Some(name) = r.strip_prefix("#/definitions/") {
                        if let Some(d) = defs.get(name) {
                            let mut d = d.clone();
                            walk(&mut d, defs);
                            *v = d;
                            return;
                        }
                    }
                }
                for (_, x) in o.iter_mut() {
                    walk(x, defs);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, defs)),
            _ => {}
        }
    }
    walk(&mut v, &defs);
    v
}

/// JSON Schema of a Lite pack file (`packs/<pack_id>/pack-<version>.json`).
pub fn pack_schema() -> RootSchema {
    let mut s = schema_for!(PackDocument);
    let meta = s.schema.metadata();
    meta.id = Some(PACK_SCHEMA_ID.into());
    meta.title = Some("Tamma AI Lite pack".into());
    meta.description = Some(
        "A pack of Lite playbooks (workflows), run by the Tamma brain gateway. Generated from the Rust types; do not edit."
            .into(),
    );
    let mut v = serde_json::to_value(&s).unwrap_or(Value::Null);
    strip_cell_only(&mut v);
    serde_json::from_value(v).unwrap_or(s)
}

/// Remove the call types and fields only Elsa cells send from a schema that
/// holds `ExactCall` alternatives, and the definitions only they used.
fn strip_cell_only(v: &mut Value) {
    let ty_of = |alt: &Value| {
        alt.pointer("/properties/type/enum/0")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    if let Some(alts) = v
        .pointer_mut("/definitions/ExactCall/oneOf")
        .and_then(Value::as_array_mut)
    {
        alts.retain(|alt| !CELL_ONLY_CALLS.contains(&ty_of(alt).as_str()));
        for alt in alts.iter_mut() {
            let ty = ty_of(alt);
            for (_, field) in CELL_ONLY_FIELDS.iter().filter(|(t, _)| *t == ty) {
                if let Some(p) = alt.get_mut("properties").and_then(Value::as_object_mut) {
                    p.remove(*field);
                }
            }
        }
    }
    // Drop definitions nothing refers to any more (repeat: they nest).
    loop {
        let text = v.to_string();
        let Some(defs) = v.get_mut("definitions").and_then(Value::as_object_mut) else {
            return;
        };
        let unused: Vec<String> = defs
            .keys()
            .filter(|k| !text.contains(&format!("\"#/definitions/{k}\"")))
            .cloned()
            .collect();
        if unused.is_empty() {
            return;
        }
        for k in unused {
            defs.remove(&k);
        }
    }
}

pub const PACK_SCHEMA_ID: &str = "https://schemas.tamma.dev/flows/v1/lite-pack.schema.json";
pub const PACK_SCHEMA_PATH: &str = "schemas/flows/v1/lite-pack.schema.json";
pub const CATALOG_PATH: &str = "schemas/flows/v1/lite-catalog.json";

/// The flow catalog: every step kind, route, call, value set, floor and the
/// engine feature table, as data.
pub fn catalog() -> Value {
    let stage_kinds: Vec<Value> = STAGE_KINDS
        .iter()
        .map(|k| {
            let (title, description, outcomes, min_protocol) = stage_kind_info(*k);
            json!({
                "id": ser_name(k),
                "title": title,
                "description": description,
                "min_protocol": min_protocol,
                "outcomes": outcomes.iter().map(|o| {
                    let mut m = Map::new();
                    m.insert("outcome".into(), o.outcome.into());
                    if let Some(r) = o.route { m.insert("route".into(), r.into()); }
                    if let Some(f) = o.fixed { m.insert("fixed".into(), f.into()); }
                    m.insert("meaning".into(), o.meaning.into());
                    Value::Object(m)
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    let actions: Vec<Value> = call_schemas()
        .into_iter()
        .map(|(ty, inputs)| {
            let (title, mutating, description) = call_info(&ty);
            json!({
                "id": ty,
                "title": title,
                "description": description,
                "mutating": mutating,
                "inputs": inputs,
                "roles": ROLES.iter().map(ser_name).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "source": "lite",
        "format": CATALOG_FORMAT,
        "generated_by": "cargo run -p tamma-brain-flows -- export",
        "pack_schema": PACK_SCHEMA_PATH,
        "engine": {
            "baseline": ENGINE_BASELINE,
            "current": ENGINE_VERSION,
            "features": engine_features().into_iter().map(|(k, v)| (k, json!(v))).collect::<Map<_, _>>(),
        },
        "stage_kinds": stage_kinds,
        "targets": targets().iter().map(|t| {
            let (id, d) = target_info(t);
            json!({"id": id, "description": d})
        }).collect::<Vec<_>>(),
        "actions": actions,
        "delivery_actions": DELIVERY_ACTIONS.iter().map(|a| json!({
            "id": a.action_key(),
            "counts_as_delivery": a.counts_as_delivery(),
        })).collect::<Vec<_>>(),
        "roles": ROLES.iter().map(|r| json!({
            "id": ser_name(r),
            "default_tools": default_tools(*r),
            "canonical_document": ser_name(&DocumentKind::canonical_for_role(*r)),
        })).collect::<Vec<_>>(),
        "tiers": TIERS.iter().map(ser_name).collect::<Vec<_>>(),
        "document_kinds": DOCUMENT_KINDS.iter().map(|d| json!({
            "id": ser_name(d),
            "aliases": d.compatibility_aliases().iter().map(ser_name).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "template_vars": Var::ALL.iter().map(|(n, v)| json!({
            "name": n, "description": v.describe(),
        })).collect::<Vec<_>>(),
        "run_outcomes": RUN_OUTCOMES.iter().map(ser_name).collect::<Vec<_>>(),
        "halt_codes": HALT_CODES.iter().map(ser_name).collect::<Vec<_>>(),
        "engine_halt_codes": ENGINE_HALT_CODES.iter().map(ser_name).collect::<Vec<_>>(),
        "limits": LIMITS.iter().map(|(field, enforced, effect)| json!({
            "field": field, "enforced": enforced, "effect": effect,
        })).collect::<Vec<_>>(),
        "event_kinds": crate::run_events::EVENT_KINDS,
        "floors": floors_json(),
    })
}

fn floors_json() -> Value {
    use floors::*;
    let high = MAX_TOKEN_TTL_MS;
    json!([
        {"path": "workflows", "min_items": 1},
        {"path": "workflows[].stages", "min_items": MIN_STAGES, "max_items": MAX_STAGES},
        {"path": "workflows[].stages[].template", "min_chars": 1,
         "note": "Exactly one of template / template_file, except fan-out stages, which have neither."},
        {"path": "workflows[].stages[kind=fanout].max_retries", "min": 0, "max": 0,
         "note": "Fan-out stages cannot retry; nor can they be the entry stage."},
        {"path": "workflows[].min_protocol", "min": MIN_PROTOCOL, "max": MAX_PROTOCOL,
         "note": "Workflows with deliver stages need 2; Lite serves protocol 2 only."},
        {"path": "workflows[].limits.run_ttl_ms", "min": MIN_RUN_TTL_MS, "max": high, "zero": "unbounded"},
        {"path": "workflows[].limits.step_ttl_ms", "min": MIN_STEP_TTL_MS, "max": high,
         "note": "At most run_ttl_ms when that is set."},
        {"path": "workflows[].limits.wait_ttl_ms", "min": MIN_WAIT_TTL_MS, "max": high, "zero": "unbounded",
         "note": "At most run_ttl_ms when that is set."},
        {"path": "workflows[].limits.suspension_ttl_ms", "min": MIN_WAIT_TTL_MS, "max": high, "zero": "unbounded",
         "note": "At most run_ttl_ms when that is set."},
        {"path": "workflows[].limits.max_total_steps", "min": 0, "max": u16::MAX},
        {"path": "workflows[].limits.max_loops", "min": 0, "max": u8::MAX},
        {"path": "workflows[].gates.*.pass_at", "min": 0.0, "max": 1.0, "note": "revise_at <= pass_at"},
        {"path": "workflows[].gates.*.revise_at", "min": 0.0, "max": 1.0},
        {"path": "workflows[].gates.autonomy.*", "min": 0.0, "max": 1.0},
        {"path": "workflows[].stages[].max_retries", "min": 0, "max": MAX_RETRIES},
        {"path": "workflows[].stages[].spawn", "min_items": MIN_SPAWN, "max_items": MAX_SPAWN,
         "note": "Fan-out only."},
        {"path": "workflows[].stages[].spawn[].label", "min_bytes": 1, "max_bytes": MAX_SPAWN_LABEL_BYTES},
        {"path": "spawn depth", "max": MAX_WORKFLOW_DEPTH,
         "note": "Longest acyclic spawn chain; recursive spawns must set on_depth_limit."},
        {"path": "workflows[].stages[].reads_stages", "max_items": MAX_READS_STAGES,
         "note": "Stages of the same workflow; not the stage itself; no duplicates."},
        {"path": "workflows[].stages[].prompt", "min_chars": 1,
         "max_chars": tamma_brain_protocol::limits::MAX_PROMPT_NAME_CHARS, "chars": "a-z 0-9 - _",
         "note": "role and action name prompts in the flow store; action is never _system. Not on fan-out stages. The flow is offered only while the store lists both texts and they fit a step's prompt bounds."},
        {"path": "workflows[].stages[].exact_calls", "max_items": MAX_EXACT_CALLS},
        {"path": "exact_calls[provider_turn].max_turns", "min": 1, "max": MAX_PROVIDER_TURNS,
         "note": "Omitted means no turn limit."},
        {"path": "exact_calls[provider_turn].allowed_tools", "max_items": MAX_ALLOWED_TOOLS},
        {"path": "exact_calls[verify_gate].required_checks", "max_items": MAX_REQUIRED_CHECKS},
        {"path": "exact_calls[*] names", "min_chars": 1, "max_chars": MAX_CALL_TOKEN_CHARS,
         "note": "Tool names, gate and check ids, action keys, MCP server, tool and schema refs.",
         "chars": format!("A-Z a-z 0-9 {CALL_TOKEN_EXTRA_CHARS}")},
        {"path": "ids (pack_id, version, workflow_id, stage_id)", "min_chars": 1,
         "max_chars": tamma_brain_protocol::limits::MAX_ID_CHARS, "chars": "A-Z a-z 0-9 - _ . :"},
    ])
}

/// Render JSON the way the checked-in files are written.
pub fn render(v: &impl serde::Serialize) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests;
