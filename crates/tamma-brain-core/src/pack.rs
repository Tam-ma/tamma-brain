//! Playbook packs: definition format, compilation, registry and the signed
//! external pack loader.
//!
//! A pack is authored as JSON (see `packs/reference/pack.json`) and compiled
//! at load into immutable [`CompiledWorkflow`]s: stage transitions are resolved
//! to indices, templates are pre-parsed, every reference and threshold is
//! validated. Nothing is parsed on the request path.
//!
//! The in-repo reference pack is a realistic *example* for tests and local
//! development. Production packs are mounted out-of-tree via
//! `TAMMA_BRAIN_PACK_DIR` and must carry an Ed25519-signed manifest listing the
//! SHA-256 of every file.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Component, Path},
    sync::{Arc, Mutex},
};

use arc_swap::ArcSwap;
use ed25519_dalek::{Signature, VerifyingKey};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tamma_brain_protocol::{
    admin::{PackBundle, PackListResponse, PackState, PackVersionInfo, WorkflowVersionInfo},
    limits::{MAX_EXACT_CALLS, MAX_PROVIDER_TURNS, MAX_WORKFLOW_DEPTH},
    DeliveryAction, DocumentKind, ExactCall, ModelTier, Role,
};

use crate::{
    catalog::floors as F,
    compiler::Template,
    requires::RequiresDef,
    semver::Version,
    util::{b64d, ct_eq, is_valid_id, sha256},
    CoreError, CoreResult,
};

fn needs_gateway(version_tag: &str, gateway: &str) -> CoreError {
    CoreError::NeedsGateway {
        version_tag: version_tag.into(),
        gateway: gateway.into(),
    }
}

const NEWER_PUBLISHED: &str =
    "a newer version of this pack was published; publish the rollback as a new version";

/// Embedded legacy reference pack (`reference@1.0.0`), retained in `draining`
/// state for in-flight runs.
pub const REFERENCE_PACK_1_0_JSON: &str = include_str!("../packs/reference/pack.json");
/// `reference@1.1.0` as published (signed and served by Lite).
pub const REFERENCE_PACK_1_1_JSON: &str = include_str!("../packs/reference/pack-1.1.0.json");
/// `reference@1.1.1`.
pub const REFERENCE_PACK_1_1_1_JSON: &str = include_str!("../packs/reference/pack-1.1.1.json");
/// Newest embedded reference pack.
pub const REFERENCE_PACK_JSON: &str = REFERENCE_PACK_1_1_1_JSON;

include!(concat!(env!("OUT_DIR"), "/embedded_packs.rs"));

/// Default bounded resume window for human waits and suspended/interrupted runs (30 min).
pub const DEFAULT_WAIT_TTL_MS: u64 = 30 * 60_000;

/// Domain separator prepended to the manifest bytes before signing.
pub const MANIFEST_SIGNING_DOMAIN: &[u8] = b"tamma-brain-pack-manifest:v1\n";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const SIGNATURE_FILE: &str = "manifest.sig";
const MAX_PACK_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PACK_FILES: usize = 256;

// ---------------------------------------------------------------------------
// Authoring format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackDocument {
    pub pack_id: String,
    pub version: String,
    pub workflows: Vec<WorkflowDef>,
    #[serde(default)]
    pub orc: OrcPolicyDef,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDef {
    pub workflow_id: String,
    /// Workflow version, pinned into run tokens at start.
    pub version: String,
    pub title: String,
    /// Child-only workflows can be spawned by a parent but never started directly.
    #[serde(default)]
    pub child_only: bool,
    /// Lowest wire protocol a client must negotiate to start this workflow
    /// (`1` or `2`, default `1`). Workflows that use human waits or delivery
    /// stages set `2`; v1 clients are then pinned to an older compatible pack.
    #[serde(default = "default_min_protocol")]
    pub min_protocol: u8,
    pub entry: String,
    pub limits: LimitsDef,
    pub gates: GatesDef,
    pub stages: Vec<StageDef>,
    /// What changed in this version (required on every newly published
    /// version; `tamma-brain-flows versions` checks it). Engine 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    /// Minimum engine and gateway versions. Required for every version
    /// published since engine 3; CI computes the lowest allowed values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<RequiresDef>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitsDef {
    /// Maximum total steps; `0` means unbounded.
    pub max_total_steps: u16,
    /// Maximum backward loops; `0` means unbounded.
    pub max_loops: u8,
    /// Total run lifetime in ms; `0` means unbounded (individual tokens remain
    /// capped at `DEFAULT_HIGH_WATER_TTL_MS`).
    pub run_ttl_ms: u64,
    pub step_ttl_ms: u64,
    /// Wait window in ms for `Decision::AwaitHuman`. `None` or `Some(0)` means
    /// unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ttl_ms: Option<u64>,
    /// Resume window in ms for `suspended` / `interrupted` runs. `None` or
    /// `Some(0)` means unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension_ttl_ms: Option<u64>,
}

impl LimitsDef {
    /// Per-token lifetime ceiling (always <= `DEFAULT_HIGH_WATER_TTL_MS` so
    /// no stale token can outlive its high-water mark).
    pub fn token_ttl_ms(&self) -> u64 {
        if self.run_ttl_ms == 0 {
            crate::store::DEFAULT_HIGH_WATER_TTL_MS
        } else {
            self.run_ttl_ms.min(crate::store::DEFAULT_HIGH_WATER_TTL_MS)
        }
    }

    pub fn effective_wait_ttl_ms(&self) -> u64 {
        let cap = self.token_ttl_ms();
        match self.wait_ttl_ms {
            None | Some(0) => cap,
            Some(w) => w.min(cap),
        }
    }

    pub fn effective_suspension_ttl_ms(&self) -> u64 {
        let cap = self.token_ttl_ms();
        match self.suspension_ttl_ms {
            None | Some(0) => cap,
            Some(s) => s.min(cap),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Band {
    pub pass_at: f32,
    pub revise_at: f32,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AutonomyDef {
    pub guided: f32,
    pub autonomous: f32,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GatesDef {
    pub ambiguity: Band,
    pub plan: Band,
    pub gate: Band,
    pub autonomy: AutonomyDef,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    Work,
    Verify,
    Review,
    /// Spawns child sub-workflows and waits for their fan-in.
    Fanout,
    /// Requests delivery actions (push / open PR / merge) via `git_action`
    /// exact calls. The Desktop gates each action against the user's
    /// automation level and reports a per-action outcome; the engine routes
    /// on `done` (delivered), `needs_approval` (human wait) or `denied`
    /// (`on_denied`). Protocol v2 only.
    Deliver,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpawnDef {
    pub workflow_id: String,
    pub role: Role,
    /// Short label appended to the child's issue title.
    pub label: String,
    /// Compatible range of the child's workflow version, such as `^1.2`.
    /// Children run from the parent's pack; the compiler checks that the
    /// child there satisfies the range. Required on newly published
    /// versions. Engine 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

fn default_min_protocol() -> u8 {
    1
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requirements {
    #[serde(default)]
    pub tests_pass: bool,
    #[serde(default)]
    pub lint_pass: bool,
    #[serde(default)]
    pub documents: Vec<DocumentKind>,
    /// Stage-specific alias document kinds accepted for each required document kind.
    #[serde(default)]
    #[schemars(schema_with = "document_alias_map_schema")]
    pub document_aliases: HashMap<DocumentKind, Vec<DocumentKind>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetDef {
    Goto(String),
    Complete,
    Retry,
    Escalate,
    Halt,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StageDef {
    pub stage_id: String,
    pub title: String,
    pub role: Role,
    pub tier: ModelTier,
    pub kind: StageKind,
    #[serde(default)]
    pub template: Option<String>,
    /// Template stored in a separate (manifest-verified) pack file.
    #[serde(default)]
    pub template_file: Option<String>,
    #[serde(default)]
    pub acceptance_checks: Vec<String>,
    pub max_retries: u8,
    #[serde(default)]
    pub requires: Requirements,
    pub on_pass: TargetDef,
    pub on_fail: TargetDef,
    #[serde(default)]
    pub on_revise: Option<TargetDef>,
    #[serde(default)]
    pub on_exhausted: Option<TargetDef>,
    /// Fan-out only: children to spawn.
    #[serde(default)]
    pub spawn: Vec<SpawnDef>,
    /// Fan-out only: require every child before fan-in.
    #[serde(default = "default_true")]
    pub await_all: bool,
    /// Fan-out only: where to go when spawning would exceed the depth bound
    /// (default: halt with a policy violation).
    #[serde(default)]
    pub on_depth_limit: Option<TargetDef>,
    /// Exact governed calls; synthesised from role/tier/kind when omitted.
    #[serde(default)]
    pub exact_calls: Option<Vec<ExactCall>>,
    /// Deliver only: where to go when no requested action delivered and none
    /// awaits approval (every action denied). Default: complete the run as
    /// `not_delivered`, leaving the verified change on its local branch.
    #[serde(default)]
    pub on_denied: Option<TargetDef>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrcPolicyDef {
    /// Provider preference order per role.
    #[serde(default)]
    #[schemars(schema_with = "role_map_schema")]
    pub role_providers: HashMap<Role, Vec<String>>,
    /// Prefer a different provider for review than the one that implemented.
    #[serde(default)]
    pub cross_provider_review: bool,
}

/// A JSON object keyed by `K`'s string values (`propertyNames`) whose values
/// are `V`, so the schema rejects an unknown role or document kind as a key.
fn enum_keyed_map<K: JsonSchema, V: JsonSchema>(
    g: &mut schemars::gen::SchemaGenerator,
) -> schemars::schema::Schema {
    use schemars::schema::{InstanceType, ObjectValidation, SchemaObject};
    SchemaObject {
        instance_type: Some(InstanceType::Object.into()),
        object: Some(Box::new(ObjectValidation {
            property_names: Some(Box::new(g.subschema_for::<K>())),
            additional_properties: Some(Box::new(g.subschema_for::<V>())),
            ..Default::default()
        })),
        ..Default::default()
    }
    .into()
}

fn role_map_schema(g: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
    enum_keyed_map::<Role, Vec<String>>(g)
}

fn document_alias_map_schema(g: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
    enum_keyed_map::<DocumentKind, Vec<DocumentKind>>(g)
}

// ---------------------------------------------------------------------------
// Compiled form
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Goto(u16),
    Complete,
    Retry,
    Escalate,
    Halt,
}

#[derive(Debug, Clone)]
pub struct CompiledStage {
    pub stage_id: String,
    pub title: String,
    pub role: Role,
    pub tier: ModelTier,
    pub kind: StageKind,
    /// `None` only for fan-out stages.
    pub template: Option<Template>,
    pub acceptance_checks: Vec<String>,
    pub exact_calls: Vec<ExactCall>,
    /// Deliver only: the single delivery action requested by `exact_calls`.
    pub delivery_action: Option<DeliveryAction>,
    pub max_retries: u8,
    pub requires: Requirements,
    pub on_pass: Target,
    pub on_fail: Target,
    pub on_revise: Option<Target>,
    pub on_exhausted: Target,
    pub spawn: Vec<SpawnDef>,
    pub await_all: bool,
    pub on_depth_limit: Target,
    /// Whether `on_depth_limit` was authored (required on recursive spawns).
    pub depth_limit_explicit: bool,
    /// Deliver only: target when every requested action was denied.
    pub on_denied: Target,
}

#[derive(Debug, Clone)]
pub struct CompiledWorkflow {
    pub workflow_id: String,
    pub version: String,
    pub title: String,
    pub child_only: bool,
    /// Lowest negotiated wire protocol (`1` | `2`) allowed to start this workflow.
    pub min_protocol: u8,
    pub requires: Option<RequiresDef>,
    pub entry: u16,
    pub limits: LimitsDef,
    pub gates: GatesDef,
    pub stages: Vec<CompiledStage>,
}

impl CompiledWorkflow {
    /// Whether a client that negotiated `protocol_version` may start this workflow.
    pub fn supports_protocol(&self, protocol_version: u8) -> bool {
        protocol_version >= self.min_protocol
    }
}

#[derive(Debug, Clone)]
pub struct CompiledPack {
    pub pack_id: String,
    pub version: String,
    /// `pack_id@version`, bound into every run token.
    pub version_tag: String,
    pub workflows: HashMap<String, Arc<CompiledWorkflow>>,
    pub orc: OrcPolicyDef,
}

fn pack_err(msg: impl Into<String>) -> CoreError {
    CoreError::Pack(msg.into())
}

fn valid_band(b: &Band) -> bool {
    (0.0..=1.0).contains(&b.pass_at)
        && (0.0..=1.0).contains(&b.revise_at)
        && b.revise_at <= b.pass_at
}

impl CompiledPack {
    /// True when some workflow cannot serve a v1 client, so a v1-compatible
    /// pack should stay loaded (draining) alongside this one.
    pub fn needs_v1_companion(&self) -> bool {
        self.workflows.values().any(|w| !w.supports_protocol(1))
    }

    /// Parse and compile a pack. `files` resolves `template_file` references
    /// (only manifest-verified files are ever passed in).
    pub fn compile(json: &str, files: &dyn Fn(&str) -> Option<String>) -> CoreResult<Self> {
        // Before the strict parse: a newer pack may use fields this build
        // does not know, and must be refused as too new, not as invalid.
        if let Some(u) = crate::requires::unmet(json) {
            return Err(CoreError::NeedsGateway {
                version_tag: u.version_tag,
                gateway: u.gateway,
            });
        }
        let doc: PackDocument =
            serde_json::from_str(json).map_err(|e| pack_err(format!("invalid pack json: {e}")))?;
        Self::compile_doc(doc, files)
    }

    pub fn compile_doc(
        doc: PackDocument,
        files: &dyn Fn(&str) -> Option<String>,
    ) -> CoreResult<Self> {
        if !is_valid_id(&doc.pack_id) || !is_valid_id(&doc.version) {
            return Err(pack_err("invalid pack_id or version"));
        }
        if Version::parse(&doc.version).is_none() {
            return Err(pack_err("pack version must be major.minor.patch[-pre]"));
        }
        if doc.workflows.is_empty() {
            return Err(pack_err("pack has no workflows"));
        }
        let mut workflows = HashMap::new();
        for wf in doc.workflows {
            let id = wf.workflow_id.clone();
            let compiled = compile_workflow(wf, files)
                .map_err(|e| pack_err(format!("workflow '{id}': {e}")))?;
            if workflows.insert(id.clone(), Arc::new(compiled)).is_some() {
                return Err(pack_err(format!("duplicate workflow '{id}'")));
            }
        }
        validate_spawn_graph(&workflows)?;
        Ok(Self {
            version_tag: format!("{}@{}", doc.pack_id, doc.version),
            pack_id: doc.pack_id,
            version: doc.version,
            workflows,
            orc: doc.orc,
        })
    }

    /// The newest embedded reference pack.
    /// The newest embedded reference pack: the same selection
    /// [`CompiledPack::embedded`] makes active.
    pub fn reference() -> CoreResult<Self> {
        Ok(Self::embedded("reference")?.remove(0))
    }

    /// The gateway this pack needs (`>=X.Y.Z`) if a playbook in it declares an
    /// engine above `engine_cap`.
    pub fn needs_above(&self, engine_cap: Option<u32>) -> Option<String> {
        let cap = engine_cap?;
        let reqs: Vec<(u32, Version)> = self
            .workflows
            .values()
            .filter_map(|w| w.requires.as_ref()?.parse())
            .collect();
        if reqs.iter().all(|(e, _)| *e <= cap) {
            return None;
        }
        let gateway = reqs.into_iter().map(|(_, g)| g).max()?;
        Some(format!(">={gateway}"))
    }

    /// Every embedded pack version, compiled, newest first within a pack.
    pub fn embedded_all() -> CoreResult<Vec<Self>> {
        let mut packs = Vec::new();
        for (path, json) in EMBEDDED_PACKS {
            packs.push(
                Self::compile(json, &|_| None)
                    .map_err(|e| pack_err(format!("embedded {path}: {e}")))?,
            );
        }
        packs.sort_by(|a, b| {
            a.pack_id
                .cmp(&b.pack_id)
                .then_with(|| version_order(&b.version, &a.version))
        });
        Ok(packs)
    }

    /// Every embedded version of `pack_id`, newest first (published versions
    /// stay loadable). Fails if any of them does not compile.
    pub fn embedded(pack_id: &str) -> CoreResult<Vec<Self>> {
        let mut packs = Vec::new();
        for (path, json) in EMBEDDED_PACKS {
            let p = Self::compile(json, &|_| None)
                .map_err(|e| pack_err(format!("embedded {path}: {e}")))?;
            if p.pack_id == pack_id {
                packs.push(p);
            }
        }
        packs.sort_by(|a, b| version_order(&b.version, &a.version));
        if packs.is_empty() {
            return Err(pack_err(format!("no embedded pack '{pack_id}'")));
        }
        Ok(packs)
    }

    /// The legacy embedded reference pack (`reference@1.0.0`), retained for in-flight runs.
    pub fn reference_1_0() -> CoreResult<Self> {
        Self::compile(REFERENCE_PACK_1_0_JSON, &|_| None)
    }
}

fn compile_workflow(
    wf: WorkflowDef,
    files: &dyn Fn(&str) -> Option<String>,
) -> Result<CompiledWorkflow, String> {
    if !is_valid_id(&wf.workflow_id) || !is_valid_id(&wf.version) {
        return Err("invalid workflow_id or version".into());
    }
    if Version::parse(&wf.version).is_none() {
        return Err("workflow version must be major.minor.patch[-pre]".into());
    }
    if wf.requires.as_ref().is_some_and(|r| r.parse().is_none()) {
        return Err("requires must be {\"engine\": \">=N\", \"gateway\": \">=X.Y.Z\"}".into());
    }
    if wf.stages.len() < F::MIN_STAGES || wf.stages.len() > F::MAX_STAGES {
        return Err(format!(
            "workflow must have {}..={} stages",
            F::MIN_STAGES,
            F::MAX_STAGES
        ));
    }
    if !(F::MIN_PROTOCOL..=F::MAX_PROTOCOL).contains(&wf.min_protocol) {
        return Err("min_protocol must be 1 or 2".into());
    }
    // Deliver stages emit v2-only decisions (`await_human`, `not_delivered`).
    if wf.min_protocol < 2 && wf.stages.iter().any(|s| s.kind == StageKind::Deliver) {
        return Err("workflows with deliver stages require min_protocol 2".into());
    }
    let l = &wf.limits;
    // Individual step/wait/resume tokens are capped at the idempotency
    // high-water retention so a stale run token can never outlive the mark
    // that rejects it. `0` for `max_total_steps`, `max_loops`, `run_ttl_ms`,
    // `wait_ttl_ms`, or `suspension_ttl_ms` means unbounded (work until done).
    let max_token_ttl = if l.run_ttl_ms == 0 {
        F::MAX_TOKEN_TTL_MS
    } else {
        l.run_ttl_ms
    };
    if (l.run_ttl_ms != 0
        && (l.run_ttl_ms < F::MIN_RUN_TTL_MS || l.run_ttl_ms > F::MAX_TOKEN_TTL_MS))
        || l.step_ttl_ms < F::MIN_STEP_TTL_MS
        || l.step_ttl_ms > max_token_ttl
        || l.wait_ttl_ms
            .is_some_and(|w| w != 0 && (w < F::MIN_WAIT_TTL_MS || w > max_token_ttl))
        || l.suspension_ttl_ms
            .is_some_and(|s| s != 0 && (s < F::MIN_WAIT_TTL_MS || s > max_token_ttl))
    {
        return Err("invalid limits".into());
    }
    let g = &wf.gates;
    if !valid_band(&g.ambiguity) || !valid_band(&g.plan) || !valid_band(&g.gate) {
        return Err("invalid gate band".into());
    }
    if !(0.0..=1.0).contains(&g.autonomy.guided) || !(0.0..=1.0).contains(&g.autonomy.autonomous) {
        return Err("invalid autonomy thresholds".into());
    }

    let mut index = HashMap::new();
    for (i, s) in wf.stages.iter().enumerate() {
        if !is_valid_id(&s.stage_id) {
            return Err(format!("invalid stage_id '{}'", s.stage_id));
        }
        if index.insert(s.stage_id.clone(), i as u16).is_some() {
            return Err(format!("duplicate stage '{}'", s.stage_id));
        }
    }
    let resolve = |t: &TargetDef| -> Result<Target, String> {
        Ok(match t {
            TargetDef::Goto(id) => Target::Goto(
                *index
                    .get(id)
                    .ok_or_else(|| format!("unknown stage '{id}'"))?,
            ),
            TargetDef::Complete => Target::Complete,
            TargetDef::Retry => Target::Retry,
            TargetDef::Escalate => Target::Escalate,
            TargetDef::Halt => Target::Halt,
        })
    };
    let entry = *index.get(&wf.entry).ok_or("unknown entry stage")?;

    let mut stages = Vec::with_capacity(wf.stages.len());
    for s in &wf.stages {
        let src =
            match (&s.template, &s.template_file) {
                (Some(t), None) => Some(t.clone()),
                (None, Some(f)) => Some(files(f).ok_or_else(|| {
                    format!("stage '{}': template file not in manifest", s.stage_id)
                })?),
                (None, None) if s.kind == StageKind::Fanout => None,
                _ => {
                    return Err(format!(
                        "stage '{}': exactly one of template/template_file",
                        s.stage_id
                    ))
                }
            };
        let template = src
            .map(|src| Template::parse(&src).map_err(|e| format!("stage '{}': {e}", s.stage_id)))
            .transpose()?;
        if s.kind == StageKind::Fanout {
            if s.spawn.len() < F::MIN_SPAWN || s.spawn.len() > F::MAX_SPAWN {
                return Err(format!(
                    "stage '{}': fan-out must spawn {}..={} children",
                    s.stage_id,
                    F::MIN_SPAWN,
                    F::MAX_SPAWN
                ));
            }
            if s.spawn
                .iter()
                .any(|sp| sp.label.is_empty() || sp.label.len() > F::MAX_SPAWN_LABEL_BYTES)
            {
                return Err(format!("stage '{}': invalid spawn label", s.stage_id));
            }
            for sp in &s.spawn {
                if let Some(r) = &sp.version {
                    if crate::semver::Range::parse(r).is_none() {
                        return Err(format!(
                            "stage '{}': spawn '{}': invalid version range '{r}'",
                            s.stage_id, sp.workflow_id
                        ));
                    }
                }
            }
            if s.stage_id == wf.entry {
                return Err("entry stage cannot be a fan-out".into());
            }
            if s.max_retries != 0 || s.on_fail == TargetDef::Retry || s.on_pass == TargetDef::Retry
            {
                return Err(format!(
                    "stage '{}': fan-out stages cannot retry",
                    s.stage_id
                ));
            }
        } else if !s.spawn.is_empty() || s.on_depth_limit.is_some() {
            return Err(format!(
                "stage '{}': spawn settings require kind fanout",
                s.stage_id
            ));
        }
        let exact_calls = match &s.exact_calls {
            Some(calls) => {
                validate_exact_calls(calls).map_err(|e| format!("stage '{}': {e}", s.stage_id))?;
                calls.clone()
            }
            None => default_exact_calls(s),
        };
        let delivery_actions: Vec<DeliveryAction> = exact_calls
            .iter()
            .filter_map(|c| match c {
                ExactCall::GitAction { action_key } => DeliveryAction::from_action_key(action_key),
                _ => None,
            })
            .collect();
        let on_denied = match (&s.on_denied, s.kind) {
            (Some(_), k) if k != StageKind::Deliver => {
                return Err(format!(
                    "stage '{}': on_denied requires kind deliver",
                    s.stage_id
                ))
            }
            (Some(t), _) => resolve(t)?,
            (None, _) => Target::Complete,
        };
        // Legacy (1.0.0) work stages may still carry plain git actions such as
        // `open_pull_request`; only deliver stages gate them by outcome.
        let delivery_action = if s.kind == StageKind::Deliver {
            let [action] = delivery_actions[..] else {
                return Err(format!(
                    "stage '{}': deliver stage must request exactly one delivery action (push, open_pull_request or merge)",
                    s.stage_id
                ));
            };
            if on_denied == Target::Retry {
                return Err(format!("stage '{}': on_denied cannot be retry", s.stage_id));
            }
            // A push alone is not delivery: it must lead somewhere that delivers.
            if !action.counts_as_delivery() && resolve(&s.on_pass)? == Target::Complete {
                return Err(format!(
                    "stage '{}': a push stage cannot complete the run on its own",
                    s.stage_id
                ));
            }
            Some(action)
        } else {
            None
        };
        let on_depth_limit = match &s.on_depth_limit {
            Some(t) => resolve(t)?,
            None => Target::Halt,
        };
        if on_depth_limit == Target::Retry {
            return Err(format!(
                "stage '{}': on_depth_limit cannot be retry",
                s.stage_id
            ));
        }
        if s.max_retries > F::MAX_RETRIES {
            return Err(format!(
                "stage '{}': max_retries > {}",
                s.stage_id,
                F::MAX_RETRIES
            ));
        }
        let on_exhausted = match &s.on_exhausted {
            Some(t) => resolve(t)?,
            None => Target::Escalate,
        };
        if on_exhausted == Target::Retry {
            return Err(format!(
                "stage '{}': on_exhausted cannot be retry",
                s.stage_id
            ));
        }
        let on_pass = resolve(&s.on_pass)?;
        if on_pass == Target::Retry {
            return Err(format!("stage '{}': on_pass cannot be retry", s.stage_id));
        }
        stages.push(CompiledStage {
            stage_id: s.stage_id.clone(),
            title: s.title.clone(),
            role: s.role,
            tier: s.tier,
            kind: s.kind,
            template,
            acceptance_checks: s.acceptance_checks.clone(),
            exact_calls,
            delivery_action,
            max_retries: s.max_retries,
            requires: s.requires.clone(),
            on_pass,
            on_fail: resolve(&s.on_fail)?,
            on_revise: s.on_revise.as_ref().map(resolve).transpose()?,
            on_exhausted,
            spawn: s.spawn.clone(),
            await_all: s.await_all,
            on_depth_limit,
            depth_limit_explicit: s.on_depth_limit.is_some(),
            on_denied,
        });
    }

    // Reachability from entry and a reachable Complete.
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([entry]);
    let mut completes = false;
    while let Some(i) = queue.pop_front() {
        if !seen.insert(i) {
            continue;
        }
        let st = &stages[i as usize];
        let depth_limit = (st.kind == StageKind::Fanout).then_some(st.on_depth_limit);
        let on_denied = (st.kind == StageKind::Deliver).then_some(st.on_denied);
        for t in [
            Some(st.on_pass),
            Some(st.on_fail),
            st.on_revise,
            Some(st.on_exhausted),
            depth_limit,
            on_denied,
        ]
        .into_iter()
        .flatten()
        {
            match t {
                Target::Goto(j) => queue.push_back(j),
                Target::Complete => completes = true,
                _ => {}
            }
        }
    }
    if seen.len() != stages.len() {
        return Err("unreachable stages".into());
    }
    if !completes {
        return Err("no reachable completion".into());
    }

    Ok(CompiledWorkflow {
        workflow_id: wf.workflow_id,
        version: wf.version,
        title: wf.title,
        child_only: wf.child_only,
        min_protocol: wf.min_protocol,
        requires: wf.requires,
        entry,
        limits: wf.limits,
        gates: wf.gates,
        stages,
    })
}

/// Child references must exist; recursion must be explicitly bounded.
///
/// * Every spawned workflow must exist in the same pack (children are pinned to
///   their parent's pack version).
/// * Acyclic spawn chains longer than `MAX_WORKFLOW_DEPTH` are rejected (they
///   could never complete).
/// * Fan-outs that participate in a spawn cycle must author `on_depth_limit`,
///   so recursion bottoms out deliberately rather than halting.
fn validate_spawn_graph(workflows: &HashMap<String, Arc<CompiledWorkflow>>) -> CoreResult<()> {
    let edges: HashMap<&str, Vec<&str>> = workflows
        .iter()
        .map(|(id, wf)| {
            let mut out: Vec<&str> = wf
                .stages
                .iter()
                .flat_map(|st| st.spawn.iter().map(|sp| sp.workflow_id.as_str()))
                .collect();
            out.sort_unstable();
            out.dedup();
            (id.as_str(), out)
        })
        .collect();
    for (id, outs) in &edges {
        for o in outs {
            if !workflows.contains_key(*o) {
                return Err(pack_err(format!(
                    "workflow '{id}': spawns unknown workflow '{o}'"
                )));
            }
        }
    }
    // Pinned ranges: the child in this pack must satisfy the caller's range.
    for (id, wf) in workflows {
        for st in &wf.stages {
            for sp in &st.spawn {
                let (Some(range), Some(child)) = (&sp.version, workflows.get(&sp.workflow_id))
                else {
                    continue;
                };
                let ok = crate::semver::Range::parse(range)
                    .zip(crate::semver::Version::parse(&child.version))
                    .is_some_and(|(r, v)| r.matches(&v));
                if !ok {
                    return Err(pack_err(format!(
                        "workflow '{id}' stage '{}': spawns '{}' at {} but the pack has {}",
                        st.stage_id, sp.workflow_id, range, child.version
                    )));
                }
            }
        }
    }
    let reach = |from: &str| -> HashSet<&str> {
        let mut seen = HashSet::new();
        let mut q: VecDeque<&str> = edges.get(from).into_iter().flatten().copied().collect();
        while let Some(n) = q.pop_front() {
            if seen.insert(n) {
                q.extend(edges.get(n).into_iter().flatten().copied());
            }
        }
        seen
    };
    let reachable: HashMap<&str, HashSet<&str>> = edges.keys().map(|k| (*k, reach(k))).collect();
    for (id, wf) in workflows {
        for st in &wf.stages {
            for sp in &st.spawn {
                let cyclic = sp.workflow_id == *id
                    || reachable
                        .get(sp.workflow_id.as_str())
                        .is_some_and(|r| r.contains(id.as_str()));
                if cyclic && !st.depth_limit_explicit {
                    return Err(pack_err(format!(
                        "workflow '{id}' stage '{}': recursive spawn requires on_depth_limit",
                        st.stage_id
                    )));
                }
            }
        }
    }
    // Longest acyclic chain (cycles are bounded at runtime by depth).
    fn longest<'a>(
        n: &'a str,
        edges: &HashMap<&'a str, Vec<&'a str>>,
        stack: &mut Vec<&'a str>,
        memo: &mut HashMap<&'a str, usize>,
    ) -> usize {
        if let Some(v) = memo.get(n) {
            return *v;
        }
        if stack.contains(&n) {
            return 0;
        }
        stack.push(n);
        let mut best = 0;
        for m in edges.get(n).into_iter().flatten() {
            if !stack.contains(m) {
                best = best.max(1 + longest(m, edges, stack, memo));
            }
        }
        stack.pop();
        memo.insert(n, best);
        best
    }
    let mut memo = HashMap::new();
    for id in edges.keys() {
        if longest(id, &edges, &mut Vec::new(), &mut memo) > MAX_WORKFLOW_DEPTH as usize {
            return Err(pack_err(format!(
                "workflow '{id}': spawn chain exceeds maximum depth"
            )));
        }
    }
    Ok(())
}

fn valid_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= F::MAX_CALL_TOKEN_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || F::CALL_TOKEN_EXTRA_CHARS.as_bytes().contains(&b))
}

fn validate_exact_calls(calls: &[ExactCall]) -> Result<(), String> {
    if calls.len() > MAX_EXACT_CALLS {
        return Err("too many exact calls".into());
    }
    for c in calls {
        let ok = match c {
            ExactCall::ProviderTurn {
                allowed_tools,
                max_turns,
                ..
            } => {
                max_turns.map_or(true, |n| (1..=MAX_PROVIDER_TURNS).contains(&n))
                    && allowed_tools.len() <= F::MAX_ALLOWED_TOOLS
                    && allowed_tools.iter().all(|t| valid_token(t))
            }
            ExactCall::VerifyGate {
                gate_id,
                required_checks,
            } => {
                valid_token(gate_id)
                    && required_checks.len() <= F::MAX_REQUIRED_CHECKS
                    && required_checks.iter().all(|t| valid_token(t))
            }
            ExactCall::GitAction { action_key } => valid_token(action_key),
            ExactCall::McpTool {
                server,
                tool,
                args_schema_ref,
            } => valid_token(server) && valid_token(tool) && valid_token(args_schema_ref),
        };
        if !ok {
            return Err("invalid exact call".into());
        }
    }
    Ok(())
}

/// Conservative defaults when a stage does not author its exact calls.
fn default_exact_calls(s: &StageDef) -> Vec<ExactCall> {
    let tools = crate::catalog::default_tools(s.role);
    let mut calls = Vec::new();
    if s.kind != StageKind::Fanout {
        calls.push(ExactCall::ProviderTurn {
            role: s.role,
            tier: s.tier,
            allowed_tools: tools.iter().map(|t| t.to_string()).collect(),
            max_turns: None,
        });
    }
    if s.kind == StageKind::Verify {
        let mut checks = Vec::new();
        if s.requires.tests_pass {
            checks.push("tests".to_string());
        }
        if s.requires.lint_pass {
            checks.push("lint".to_string());
        }
        calls.push(ExactCall::VerifyGate {
            gate_id: s.stage_id.clone(),
            required_checks: checks,
        });
    }
    calls
}

// ---------------------------------------------------------------------------
// Multi-version registry with lifecycle states
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PackEntry {
    pub pack: Arc<CompiledPack>,
    pub state: PackState,
    pub canary_tenants: HashSet<String>,
    pub published_at_ms: u64,
}

#[derive(Debug, Clone, Default)]
struct RegistryState {
    /// Ordered by publish time (oldest first).
    entries: Vec<PackEntry>,
    /// Retired versions evicted from `entries` to bound memory. Their tags
    /// stay published: never reused, and never older-than-newest exempt.
    evicted: BTreeSet<String>,
    /// Listed versions this gateway is too old to run, with the gateway each
    /// needs (`>=X.Y.Z`). Runs pinned to them wait for an upgrade.
    unrunnable: BTreeMap<String, String>,
    /// The version new runs should start on when nothing in its pack's line
    /// is runnable here (a key of `unrunnable`).
    waiting: Option<String>,
}

impl RegistryState {
    /// Whether a non-canary version of `pack_id` newer than `version` was
    /// published (including evicted retired ones).
    fn newer_published(&self, pack_id: &str, version: &str) -> bool {
        let newer = |id: &str, v: &str| {
            id == pack_id && version_order(v, version) == std::cmp::Ordering::Greater
        };
        self.entries
            .iter()
            .any(|e| e.state != PackState::Canary && newer(&e.pack.pack_id, &e.pack.version))
            || self
                .evicted
                .iter()
                .any(|t| t.split_once('@').is_some_and(|(id, v)| newer(id, v)))
    }
    fn find(&self, version_tag: &str) -> Option<&PackEntry> {
        self.entries
            .iter()
            .find(|e| e.pack.version_tag == version_tag)
    }
    fn find_mut(&mut self, version_tag: &str) -> Option<&mut PackEntry> {
        self.entries
            .iter_mut()
            .find(|e| e.pack.version_tag == version_tag)
    }
    fn demote_active(&mut self) {
        for e in &mut self.entries {
            if e.state == PackState::Active {
                e.state = PackState::Draining;
            }
        }
    }
}

/// Resolved workflow plus the pack it belongs to.
pub type Resolved = (Arc<CompiledPack>, Arc<CompiledWorkflow>);

/// Versioned pack registry.
///
/// * Reads (`resolve_*`) are lock-free `ArcSwap` loads.
/// * Mutations (publish / activate / retire) are serialised by a writer mutex,
///   build a complete new state off to the side and swap it in atomically, so
///   a rejected update never disturbs live traffic.
/// * New runs resolve to the tenant's canary (if any) or the active pack and
///   pin `pack_version` + `workflow_version` into the run token. In-flight runs
///   resolve by their pinned version and keep working while it is `draining`;
///   once `retired` they are rejected with `WORKFLOW.VERSION_RETIRED`.
pub struct PlaybookRegistry {
    state: ArcSwap<RegistryState>,
    writer: Mutex<()>,
    max_entries: usize,
}

impl PlaybookRegistry {
    pub fn new(initial: CompiledPack, now_ms: u64) -> Self {
        Self {
            state: ArcSwap::from_pointee(RegistryState {
                entries: vec![PackEntry {
                    pack: Arc::new(initial),
                    state: PackState::Active,
                    canary_tenants: HashSet::new(),
                    published_at_ms: now_ms,
                }],
                ..Default::default()
            }),
            writer: Mutex::new(()),
            max_entries: 16,
        }
    }

    /// No packs: for a gateway whose cells run the workflows.
    pub fn empty() -> Self {
        Self::with_unrunnable(Vec::new(), Vec::new(), BTreeMap::new(), None, 0)
    }

    /// Build a registry with `active` as the active pack and `draining`
    /// packs retained in `Draining` state for in-flight runs.
    pub fn with_draining(active: CompiledPack, draining: Vec<CompiledPack>, now_ms: u64) -> Self {
        Self::with_unrunnable(vec![active], draining, BTreeMap::new(), None, now_ms)
    }

    /// [`Self::with_draining`] for any number of packs, plus the versions this
    /// gateway is too old to run (`pack_id@version` to the gateway needed).
    /// `waiting` is the one of them that new runs wait for when no pack is
    /// active.
    pub fn with_unrunnable(
        active: Vec<CompiledPack>,
        draining: Vec<CompiledPack>,
        unrunnable: BTreeMap<String, String>,
        waiting: Option<String>,
        now_ms: u64,
    ) -> Self {
        let mut entries = Vec::with_capacity(draining.len() + 1);
        for p in draining {
            if !active.iter().any(|a| a.version_tag == p.version_tag) {
                entries.push(PackEntry {
                    pack: Arc::new(p),
                    state: PackState::Draining,
                    canary_tenants: HashSet::new(),
                    published_at_ms: now_ms,
                });
            }
        }
        entries.extend(active.into_iter().map(|active| PackEntry {
            pack: Arc::new(active),
            state: PackState::Active,
            canary_tenants: HashSet::new(),
            published_at_ms: now_ms,
        }));
        Self {
            state: ArcSwap::from_pointee(RegistryState {
                entries,
                unrunnable,
                waiting,
                ..Default::default()
            }),
            writer: Mutex::new(()),
            max_entries: 16,
        }
    }

    /// Embedded default registry: the newest embedded `reference` version
    /// active, every older one draining so runs pinned to them finish there.
    pub fn reference_default(now_ms: u64) -> CoreResult<Self> {
        let mut packs = CompiledPack::embedded("reference")?;
        let active = packs.remove(0);
        Ok(Self::with_draining(active, packs, now_ms))
    }

    fn mutate<T>(&self, f: impl FnOnce(&mut RegistryState) -> CoreResult<T>) -> CoreResult<T> {
        let _guard = self
            .writer
            .lock()
            .map_err(|_| CoreError::Internal("registry lock poisoned".into()))?;
        let mut next = (**self.state.load()).clone();
        let out = f(&mut next)?;
        self.state.store(Arc::new(next));
        Ok(out)
    }

    pub fn active(&self) -> Option<Arc<CompiledPack>> {
        self.state
            .load()
            .entries
            .iter()
            .find(|e| e.state == PackState::Active)
            .map(|e| e.pack.clone())
    }

    /// Workflow for a *new* run by `tenant` (defaults to protocol v2 resolution).
    pub fn resolve_new(&self, tenant: &str, workflow_id: &str) -> CoreResult<Resolved> {
        self.resolve_new_for_protocol(tenant, workflow_id, 2)
    }

    /// Workflow for a *new* run by `tenant` negotiated at `protocol_version`.
    ///
    /// Protocol v1 clients (`protocol_version < 2`) cannot submit v2-only
    /// receipts such as per-action delivery outcomes. When the active pack's
    /// workflow requires v2 (e.g. `reference@1.1.0`), new v1 runs are pinned to
    /// the newest non-retired v1-compatible pack in the registry (e.g.
    /// `reference@1.0.0`).
    pub fn resolve_new_for_protocol(
        &self,
        tenant: &str,
        workflow_id: &str,
        protocol_version: u8,
    ) -> CoreResult<Resolved> {
        let st = self.state.load();
        let compatible = |w: &CompiledWorkflow| w.supports_protocol(protocol_version);

        let canary = st
            .entries
            .iter()
            .rev()
            .filter(|e| e.state == PackState::Canary && e.canary_tenants.contains(tenant))
            .find_map(|e| {
                e.pack
                    .workflows
                    .get(workflow_id)
                    .filter(|w| compatible(w))
                    .map(|w| (e.pack.clone(), w.clone()))
            });
        if let Some(r) = canary {
            return Ok(r);
        }

        let active = st
            .entries
            .iter()
            .filter(|e| e.state == PackState::Active)
            .find_map(|e| {
                e.pack
                    .workflows
                    .get(workflow_id)
                    .map(|w| (e.pack.clone(), w.clone()))
            });
        if let Some((pack, wf)) = &active {
            if compatible(wf) {
                return Ok((pack.clone(), wf.clone()));
            }
        }

        if protocol_version < 2 {
            // Only the active pack's own line (same pack id), newest *version*
            // first. Versions of different pack ids are not comparable, and a
            // v1 client is never moved onto another pack.
            let active_id = st
                .entries
                .iter()
                .find(|e| e.state == PackState::Active)
                .map(|e| e.pack.pack_id.clone());
            let same_line = st
                .entries
                .iter()
                .filter(|e| matches!(e.state, PackState::Active | PackState::Draining))
                .filter(|e| Some(&e.pack.pack_id) == active_id.as_ref())
                .filter_map(|e| {
                    e.pack
                        .workflows
                        .get(workflow_id)
                        .filter(|w| w.supports_protocol(protocol_version))
                        .map(|w| (e.pack.clone(), w.clone()))
                })
                .max_by(|a, b| version_order(&a.0.version, &b.0.version));
            if let Some(fallback) = same_line {
                return Ok(fallback);
            }
            if active.is_some() {
                return Err(CoreError::UpdateRequired);
            }
        }

        self.can_start()?;
        Err(CoreError::NotFound("workflow".into()))
    }

    /// Whether new runs can start here, or which gateway they wait for.
    /// Callers check it before counting a start against the seat.
    pub fn can_start(&self) -> CoreResult<()> {
        let st = self.state.load();
        match &st.waiting {
            Some(tag) if !st.entries.iter().any(|e| e.state == PackState::Active) => {
                let gateway = st.unrunnable.get(tag).map(String::as_str);
                Err(needs_gateway(tag, gateway.unwrap_or_default()))
            }
            _ => Ok(()),
        }
    }

    /// Workflow for an in-flight run pinned to `(version_tag, workflow_version)`.
    pub fn resolve_pinned(
        &self,
        version_tag: &str,
        workflow_id: &str,
        workflow_version: &str,
    ) -> CoreResult<Resolved> {
        let st = self.state.load();
        if let Some(gateway) = st.unrunnable.get(version_tag) {
            return Err(needs_gateway(version_tag, gateway));
        }
        let entry = st
            .find(version_tag)
            .ok_or_else(|| CoreError::NotFound("pinned workflow version unavailable".into()))?;
        if entry.state == PackState::Retired {
            return Err(CoreError::VersionRetired);
        }
        let wf = entry
            .pack
            .workflows
            .get(workflow_id)
            .filter(|w| w.version == workflow_version)
            .ok_or_else(|| CoreError::NotFound("pinned workflow version unavailable".into()))?;
        Ok((entry.pack.clone(), wf.clone()))
    }

    /// Publish a pre-validated pack. Versions are immutable: re-publishing an
    /// existing `pack_id@version` is a conflict.
    pub fn publish(
        &self,
        pack: CompiledPack,
        keep_canary: bool,
        canary_tenants: Vec<String>,
        now_ms: u64,
    ) -> CoreResult<PackState> {
        if keep_canary && canary_tenants.is_empty() {
            return Err(CoreError::BadRequest(
                "canary requires at least one tenant".into(),
            ));
        }
        if canary_tenants.iter().any(|t| !is_valid_id(t)) {
            return Err(CoreError::BadRequest("invalid canary tenant id".into()));
        }
        let max = self.max_entries;
        self.mutate(|st| {
            if st.find(&pack.version_tag).is_some() || st.evicted.contains(&pack.version_tag) {
                return Err(CoreError::Conflict("pack version already published"));
            }
            let state = if keep_canary {
                PackState::Canary
            } else {
                if st.newer_published(&pack.pack_id, &pack.version) {
                    return Err(CoreError::Conflict(NEWER_PUBLISHED));
                }
                st.demote_active();
                PackState::Active
            };
            st.entries.push(PackEntry {
                pack: Arc::new(pack),
                state,
                canary_tenants: if keep_canary {
                    canary_tenants.into_iter().collect()
                } else {
                    HashSet::new()
                },
                published_at_ms: now_ms,
            });
            // Bound memory: evict the oldest retired versions first.
            while st.entries.len() > max {
                match st
                    .entries
                    .iter()
                    .position(|e| e.state == PackState::Retired)
                {
                    Some(i) => {
                        let gone = st.entries.remove(i);
                        st.evicted.insert(gone.pack.version_tag.clone());
                    }
                    None => break,
                }
            }
            Ok(state)
        })
    }

    /// Promote a version to active. The previous active version starts
    /// draining. Retired versions cannot be revived, and a version older than
    /// another published (non-canary) version of the same pack cannot be
    /// activated: owner rule, a rollback is published as a new version
    /// (`tamma-brain-flows rollback`), so version history only moves forward.
    pub fn activate(&self, version_tag: &str) -> CoreResult<()> {
        self.mutate(|st| {
            let target = st
                .find(version_tag)
                .ok_or_else(|| CoreError::NotFound("pack version".into()))?;
            match target.state {
                PackState::Active => return Ok(()),
                PackState::Retired => {
                    return Err(CoreError::Conflict("retired versions cannot be activated"))
                }
                PackState::Canary | PackState::Draining => {}
            }
            if st.newer_published(&target.pack.pack_id, &target.pack.version) {
                return Err(CoreError::Conflict(NEWER_PUBLISHED));
            }
            st.demote_active();
            if let Some(e) = st.find_mut(version_tag) {
                e.state = PackState::Active;
                e.canary_tenants.clear();
            }
            Ok(())
        })
    }

    /// Retire a non-active version; runs pinned to it are rejected from now on.
    pub fn retire(&self, version_tag: &str) -> CoreResult<()> {
        self.mutate(|st| {
            let e = st
                .find_mut(version_tag)
                .ok_or_else(|| CoreError::NotFound("pack version".into()))?;
            if e.state == PackState::Active {
                return Err(CoreError::Conflict(
                    "activate another version before retiring the active one",
                ));
            }
            e.state = PackState::Retired;
            e.canary_tenants.clear();
            Ok(())
        })
    }

    pub fn list(&self) -> PackListResponse {
        let st = self.state.load();
        PackListResponse {
            packs: st
                .entries
                .iter()
                .map(|e| {
                    let mut workflows: Vec<WorkflowVersionInfo> = e
                        .pack
                        .workflows
                        .values()
                        .map(|w| WorkflowVersionInfo {
                            workflow_id: w.workflow_id.clone(),
                            workflow_version: w.version.clone(),
                            child_only: w.child_only,
                        })
                        .collect();
                    workflows.sort_by(|a, b| a.workflow_id.cmp(&b.workflow_id));
                    let mut canary_tenants: Vec<String> =
                        e.canary_tenants.iter().cloned().collect();
                    canary_tenants.sort();
                    PackVersionInfo {
                        pack_id: e.pack.pack_id.clone(),
                        pack_version: e.pack.version_tag.clone(),
                        state: e.state,
                        canary_tenants,
                        published_at_ms: e.published_at_ms,
                        workflows,
                    }
                })
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Signed external pack loader
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub format: u32,
    pub pack_id: String,
    pub version: String,
    /// Path (relative) of the pack definition JSON.
    pub entry: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFile {
    pub path: String,
    /// Lowercase hex SHA-256.
    pub sha256: String,
}

fn safe_relative(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 256
        && !p.contains('\\')
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Parse `TAMMA_BRAIN_PACK_PUBKEYS`-style lists: comma-separated base64url keys.
pub fn parse_pubkeys(list: &str) -> CoreResult<Vec<VerifyingKey>> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let raw: [u8; 32] = b64d(s)
                .and_then(|b| b.try_into().ok())
                .ok_or_else(|| pack_err("invalid pack public key"))?;
            VerifyingKey::from_bytes(&raw).map_err(|_| pack_err("invalid pack public key"))
        })
        .collect()
}

/// Verify and compile a signed bundle held in memory. Checks, in order: the
/// Ed25519 signature over the exact manifest bytes, manifest shape and paths,
/// every file's SHA-256, then full pack compilation (graph integrity, child
/// references, recursion bounds, templates). Fails closed on any problem.
pub fn verify_bundle(
    manifest_bytes: &[u8],
    signature_b64: &str,
    files: &BTreeMap<String, Vec<u8>>,
    trusted: &[VerifyingKey],
) -> CoreResult<CompiledPack> {
    if trusted.is_empty() {
        return Err(pack_err("no trusted pack keys configured"));
    }
    let sig_raw: [u8; 64] = b64d(signature_b64.trim())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| pack_err("invalid signature encoding"))?;
    let sig = Signature::from_bytes(&sig_raw);
    let mut signed = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + manifest_bytes.len());
    signed.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
    signed.extend_from_slice(manifest_bytes);
    if !trusted
        .iter()
        .any(|k| k.verify_strict(&signed, &sig).is_ok())
    {
        return Err(pack_err("manifest signature verification failed"));
    }
    verify_bundle_contents(manifest_bytes, files)
}

/// Every check [`verify_bundle`] makes after the signature: manifest shape
/// and paths, each file's SHA-256, no unlisted files, full compilation, and
/// that the pack is the version the manifest names. Tools use it to check a
/// bundle without its signing key; loading always goes through
/// [`verify_bundle`].
pub fn verify_bundle_contents(
    manifest_bytes: &[u8],
    files: &BTreeMap<String, Vec<u8>>,
) -> CoreResult<CompiledPack> {
    let manifest: PackManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| pack_err(format!("invalid manifest: {e}")))?;
    if manifest.format != 1 {
        return Err(pack_err("unsupported manifest format"));
    }
    if manifest.files.is_empty() || manifest.files.len() > MAX_PACK_FILES {
        return Err(pack_err("invalid manifest file count"));
    }
    let mut contents: HashMap<String, String> = HashMap::new();
    for f in &manifest.files {
        if !safe_relative(&f.path) {
            return Err(pack_err("unsafe path in manifest"));
        }
        let bytes = files
            .get(&f.path)
            .ok_or_else(|| pack_err(format!("missing pack file {}", f.path)))?;
        if bytes.len() as u64 > MAX_PACK_FILE_BYTES {
            return Err(pack_err(format!("pack file {} too large", f.path)));
        }
        let digest = hex::encode(sha256(&[bytes]));
        if !ct_eq(digest.as_bytes(), f.sha256.to_ascii_lowercase().as_bytes()) {
            return Err(pack_err(format!("digest mismatch for {}", f.path)));
        }
        let text = String::from_utf8(bytes.clone())
            .map_err(|_| pack_err(format!("{} is not utf-8", f.path)))?;
        if contents.insert(f.path.clone(), text).is_some() {
            return Err(pack_err("duplicate manifest entry"));
        }
    }
    if files.keys().any(|k| !contents.contains_key(k)) {
        return Err(pack_err("bundle contains files not listed in the manifest"));
    }
    let entry = contents
        .get(&manifest.entry)
        .ok_or_else(|| pack_err("manifest entry not listed in files"))?;
    let pack = CompiledPack::compile(entry, &|name| contents.get(name).cloned())?;
    if pack.pack_id != manifest.pack_id || pack.version != manifest.version {
        return Err(pack_err("manifest pack_id/version does not match pack"));
    }
    Ok(pack)
}

/// Decode and verify a wire [`PackBundle`].
pub fn verify_wire_bundle(
    bundle: &PackBundle,
    trusted: &[VerifyingKey],
) -> CoreResult<CompiledPack> {
    let manifest = b64d(&bundle.manifest).ok_or_else(|| pack_err("invalid manifest encoding"))?;
    let mut files = BTreeMap::new();
    if bundle.files.len() > MAX_PACK_FILES {
        return Err(pack_err("too many files"));
    }
    for (path, body) in &bundle.files {
        files.insert(
            path.clone(),
            b64d(body).ok_or_else(|| pack_err("invalid file encoding"))?,
        );
    }
    verify_bundle(&manifest, &bundle.signature, &files, trusted)
}

/// Load, verify and compile a signed pack directory (`TAMMA_BRAIN_PACK_DIR`).
pub fn load_signed_pack_dir(dir: &Path, trusted: &[VerifyingKey]) -> CoreResult<CompiledPack> {
    let read = |name: &str| -> CoreResult<Vec<u8>> {
        if !safe_relative(name) {
            return Err(pack_err("unsafe path in manifest"));
        }
        let p = dir.join(name);
        let meta = std::fs::symlink_metadata(&p)
            .map_err(|_| pack_err(format!("missing pack file {name}")))?;
        if !meta.is_file() || meta.len() > MAX_PACK_FILE_BYTES {
            return Err(pack_err(format!(
                "pack file {name} must be a regular file under size limit"
            )));
        }
        std::fs::read(&p).map_err(|_| pack_err(format!("unreadable pack file {name}")))
    };
    let manifest_bytes = read(MANIFEST_FILE)?;
    let sig_text = String::from_utf8(read(SIGNATURE_FILE)?)
        .map_err(|_| pack_err("invalid signature encoding"))?;
    // Parse only to learn which files to read; trust is established in verify_bundle.
    let listed: PackManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| pack_err(format!("invalid manifest: {e}")))?;
    if listed.files.len() > MAX_PACK_FILES {
        return Err(pack_err("invalid manifest file count"));
    }
    let mut files = BTreeMap::new();
    for f in &listed.files {
        files.insert(f.path.clone(), read(&f.path)?);
    }
    verify_bundle(&manifest_bytes, &sig_text, &files, trusted)
}

/// Produce a signed wire bundle from `(path, bytes)` files (authoring/tests).
pub fn sign_bundle(
    signer: &ed25519_dalek::SigningKey,
    entry: &str,
    files: &[(String, Vec<u8>)],
) -> CoreResult<PackBundle> {
    let entry_json = files
        .iter()
        .find(|(p, _)| p == entry)
        .map(|(_, b)| b)
        .ok_or_else(|| pack_err("entry file missing"))?;
    let doc: PackDocument = serde_json::from_slice(entry_json)
        .map_err(|e| pack_err(format!("invalid pack json: {e}")))?;
    let manifest = build_manifest(&doc.pack_id, &doc.version, entry, files);
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| pack_err(e.to_string()))?;
    Ok(PackBundle {
        signature: sign_manifest(signer, &manifest_bytes),
        manifest: crate::util::b64e(&manifest_bytes),
        files: files
            .iter()
            .map(|(p, b)| (p.clone(), crate::util::b64e(b)))
            .collect(),
    })
}

/// Build and sign a manifest for every file in `files` (pack authoring tool).
pub fn build_manifest(
    pack_id: &str,
    version: &str,
    entry: &str,
    files: &[(String, Vec<u8>)],
) -> PackManifest {
    PackManifest {
        format: 1,
        pack_id: pack_id.into(),
        version: version.into(),
        entry: entry.into(),
        files: files
            .iter()
            .map(|(p, b)| ManifestFile {
                path: p.clone(),
                sha256: hex::encode(sha256(&[b])),
            })
            .collect(),
    }
}

/// Sign manifest bytes with the domain separator.
pub fn sign_manifest(signer: &ed25519_dalek::SigningKey, manifest_bytes: &[u8]) -> String {
    use ed25519_dalek::Signer;
    let mut signed = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + manifest_bytes.len());
    signed.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
    signed.extend_from_slice(manifest_bytes);
    crate::util::b64e(&signer.sign(&signed).to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use rand::rngs::OsRng;

    #[test]
    fn reference_pack_compiles() {
        let p = CompiledPack::reference().expect("reference pack");
        // REFERENCE_PACK_JSON names the newest embedded file; adding a pack
        // version means moving it.
        let named = CompiledPack::compile(REFERENCE_PACK_JSON, &|_| None).expect("named");
        assert_eq!(p.version_tag, named.version_tag);
        // Tamma AI Lite carries the core coding flows only; fan-out playbooks
        // (parallel-feature, recursive-decompose) are paid-only on Elsa.
        let mut ids: Vec<&str> = p.workflows.keys().map(String::as_str).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["bugfix-fast", "issue-to-pr"]);
        for wf in p.workflows.values() {
            assert_eq!(wf.min_protocol, 2, "{} must be v2-only", wf.workflow_id);
            assert!(
                !wf.stages.iter().any(|s| s.kind == StageKind::Fanout),
                "{} must not fan out",
                wf.workflow_id
            );
            let delivers: Vec<_> = wf
                .stages
                .iter()
                .filter(|s| s.kind == StageKind::Deliver)
                .collect();
            assert!(
                !delivers.is_empty(),
                "{} has no deliver stage",
                wf.workflow_id
            );
            // No dead ends: every deliver stage requests one action and routes
            // a denial somewhere other than retry.
            for d in delivers {
                assert!(d.delivery_action.is_some());
                assert_ne!(d.on_denied, Target::Retry);
            }
        }
        // issue-to-pr: push → open PR; a denial of either falls back to a
        // local merge; a denied merge ends the run as `not_delivered`.
        let itp = &p.workflows["issue-to-pr"];
        let idx = |id: &str| {
            itp.stages
                .iter()
                .position(|s| s.stage_id == id)
                .expect("stage") as u16
        };
        let stage = |id: &str| &itp.stages[idx(id) as usize];
        assert_eq!(stage("review").on_pass, Target::Goto(idx("push")));
        assert_eq!(stage("push").delivery_action, Some(DeliveryAction::Push));
        assert_eq!(stage("push").on_pass, Target::Goto(idx("open_pr")));
        assert_eq!(stage("push").on_denied, Target::Goto(idx("merge_local")));
        assert_eq!(
            stage("open_pr").delivery_action,
            Some(DeliveryAction::OpenPullRequest)
        );
        assert_eq!(stage("open_pr").on_pass, Target::Complete);
        assert_eq!(stage("open_pr").on_denied, Target::Goto(idx("merge_local")));
        assert_eq!(
            stage("merge_local").delivery_action,
            Some(DeliveryAction::Merge)
        );
        assert_eq!(stage("merge_local").on_denied, Target::Complete);

        // Legacy 1.0.0 still compiles for in-flight runs.
        let p1 = CompiledPack::reference_1_0().expect("reference 1.0.0 pack");
        assert_eq!(p1.version_tag, "reference@1.0.0");
    }

    #[test]
    fn fanout_validation() {
        // Spawning an unknown workflow.
        assert!(mutate(|v| {
            let wfs = v["workflows"].as_array_mut().expect("arr");
            let pf = wfs
                .iter_mut()
                .find(|w| w["workflow_id"] == "parallel-feature")
                .expect("wf");
            pf["stages"][1]["spawn"][0]["workflow_id"] = "ghost".into();
        })
        .is_err());
        // Spawn settings on a non-fanout stage.
        assert!(mutate(|v| v["workflows"][0]["stages"][0]["spawn"] =
            serde_json::json!([{"workflow_id": "subtask", "role": "implementer", "label": "x"}]))
        .is_err());
        // Invalid exact call (explicit 0 is still rejected; omitted max_turns is valid).
        assert!(mutate(|v| v["workflows"][0]["stages"][0]["exact_calls"] =
            serde_json::json!([{"type": "provider_turn", "role": "planner", "tier": "fast", "allowed_tools": [], "max_turns": 0}]))
        .is_err());
        assert!(mutate(|v| v["workflows"][0]["stages"][0]["exact_calls"] =
            serde_json::json!([{"type": "provider_turn", "role": "planner", "tier": "fast", "allowed_tools": ["read_file"]}]))
        .is_ok());
        // Reference packs carry no fixed turn budgets (no turn limits from the
        // start), except 1.1.0 as it was signed and shipped (1.1.1 drops them).
        for pack_json in [REFERENCE_PACK_1_0_JSON, REFERENCE_PACK_1_1_1_JSON] {
            let compiled = CompiledPack::compile(pack_json, &|_| None).expect("compile");
            for wf in compiled.workflows.values() {
                for stage in &wf.stages {
                    for call in &stage.exact_calls {
                        if let ExactCall::ProviderTurn { max_turns, .. } = call {
                            assert_eq!(
                                *max_turns, None,
                                "reference pack stage {} should not fix max_turns",
                                stage.stage_id
                            );
                        }
                    }
                }
            }
        }
    }

    /// Mutate the 1.0.0 pack (it still carries the fan-out and recursion flows).
    fn mutate(f: impl FnOnce(&mut serde_json::Value)) -> CoreResult<CompiledPack> {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_1_0_JSON).expect("json");
        f(&mut v);
        CompiledPack::compile(&v.to_string(), &|_| None)
    }

    /// Mutate the deliver stages of the Lite (1.1.0) `issue-to-pr` workflow.
    fn mutate_lite(f: impl FnOnce(&mut serde_json::Value)) -> CoreResult<CompiledPack> {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
        let wf = v["workflows"]
            .as_array_mut()
            .expect("workflows")
            .iter_mut()
            .find(|w| w["workflow_id"] == "issue-to-pr")
            .expect("issue-to-pr");
        f(wf);
        CompiledPack::compile(&v.to_string(), &|_| None)
    }

    fn lite_stage<'a>(wf: &'a mut serde_json::Value, id: &str) -> &'a mut serde_json::Value {
        wf["stages"]
            .as_array_mut()
            .expect("stages")
            .iter_mut()
            .find(|s| s["stage_id"] == id)
            .expect("stage")
    }

    #[test]
    fn v1_fallback_prefers_the_active_pack_line_over_other_pack_ids() {
        // A foreign pack with a "higher" version must not win: versions of
        // different pack ids are not comparable.
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_1_0_JSON).expect("json");
        v["pack_id"] = "acme".into();
        v["version"] = "9.0.0".into();
        let acme = CompiledPack::compile(&v.to_string(), &|_| None).expect("acme");
        let reg = PlaybookRegistry::with_draining(
            CompiledPack::reference().expect("1.1"),
            vec![CompiledPack::reference_1_0().expect("1.0"), acme],
            0,
        );
        let (p, _) = reg
            .resolve_new_for_protocol("t", "issue-to-pr", 1)
            .expect("v1");
        assert_eq!(p.version_tag, "reference@1.0.0");
    }

    #[test]
    fn v1_is_never_moved_onto_another_pack_id() {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_1_0_JSON).expect("json");
        v["pack_id"] = "acme".into();
        let acme = CompiledPack::compile(&v.to_string(), &|_| None).expect("acme");
        let reg =
            PlaybookRegistry::with_draining(CompiledPack::reference().expect("1.1"), vec![acme], 0);
        assert!(matches!(
            reg.resolve_new_for_protocol("t", "issue-to-pr", 1),
            Err(CoreError::UpdateRequired)
        ));
    }

    #[test]
    fn v1_on_a_v2_only_registry_gets_update_required() {
        let reg = PlaybookRegistry::new(CompiledPack::reference().expect("1.1"), 0);
        assert!(matches!(
            reg.resolve_new_for_protocol("t", "issue-to-pr", 1),
            Err(CoreError::UpdateRequired)
        ));
        assert!(reg.resolve_new_for_protocol("t", "issue-to-pr", 2).is_ok());
    }

    #[test]
    fn lite_needs_a_v1_companion_but_1_0_does_not() {
        assert!(CompiledPack::reference().expect("1.1").needs_v1_companion());
        assert!(!CompiledPack::reference_1_0()
            .expect("1.0")
            .needs_v1_companion());
    }

    #[test]
    fn deliver_stage_validation() {
        assert!(mutate_lite(|_| {}).is_ok());
        // Deliver stages need protocol v2.
        assert!(mutate_lite(|wf| wf["min_protocol"] = 1.into()).is_err());
        assert!(mutate_lite(|wf| wf["min_protocol"] = 3.into()).is_err());
        // on_denied only belongs on deliver stages.
        assert!(mutate_lite(|wf| {
            lite_stage(wf, "review")["on_denied"] = "complete".into();
        })
        .is_err());
        // A denied action never retries the same request.
        assert!(mutate_lite(|wf| {
            lite_stage(wf, "push")["on_denied"] = "retry".into();
        })
        .is_err());
        // Exactly one requested action per deliver stage.
        assert!(mutate_lite(|wf| {
            lite_stage(wf, "push")["exact_calls"] = serde_json::json!([
                {"type": "git_action", "action_key": "push"},
                {"type": "git_action", "action_key": "merge"}
            ]);
        })
        .is_err());
        assert!(mutate_lite(|wf| {
            lite_stage(wf, "push")["exact_calls"] = serde_json::json!([
                {"type": "git_action", "action_key": "force_push"}
            ]);
        })
        .is_err());
        // A push alone is not a delivery.
        assert!(mutate_lite(|wf| {
            lite_stage(wf, "push")["on_pass"] = "complete".into();
        })
        .is_err());
    }

    #[test]
    fn validation_catches_broken_graphs() {
        assert!(mutate(
            |v| v["workflows"][0]["stages"][0]["on_pass"] = serde_json::json!({"goto": "nowhere"})
        )
        .is_err());
        assert!(
            mutate(|v| v["workflows"][0]["stages"][0]["template"] = "{{secret.sauce}}".into())
                .is_err()
        );
        assert!(mutate(|v| v["workflows"][0]["entry"] = "missing".into()).is_err());
        assert!(mutate(|v| v["workflows"][0]["gates"]["plan"]["revise_at"] = 0.99.into()).is_err());
        assert!(mutate(|v| v["workflows"][0]["unexpected"] = 1.into()).is_err());
        // run_ttl beyond the high-water retention would let stale tokens outlive their mark.
        assert!(
            mutate(|v| v["workflows"][0]["limits"]["run_ttl_ms"] = (49u64 * 3_600_000).into())
                .is_err()
        );
        // Unbounded (0) step/loop/run/wait/suspension limits compile cleanly while
        // step_ttl_ms stays bounded by the high-water retention.
        assert!(mutate_lite(|wf| {
            wf["limits"]["max_total_steps"] = 0.into();
            wf["limits"]["max_loops"] = 0.into();
            wf["limits"]["run_ttl_ms"] = 0.into();
            wf["limits"]["wait_ttl_ms"] = 0.into();
            wf["limits"]["suspension_ttl_ms"] = 0.into();
        })
        .is_ok());
        assert!(mutate_lite(|wf| {
            wf["limits"]["run_ttl_ms"] = 0.into();
            wf["limits"]["step_ttl_ms"] = (49u64 * 3_600_000).into();
        })
        .is_err());
    }

    fn versioned(version: &str) -> CompiledPack {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
        v["version"] = version.into();
        CompiledPack::compile(&v.to_string(), &|_| None).expect("compile")
    }

    #[test]
    fn an_older_version_cannot_be_published_straight_to_active() {
        let reg = PlaybookRegistry::new(versioned("2.0.0"), 0);
        assert!(matches!(
            reg.publish(versioned("1.9.0"), false, vec![], 1),
            Err(CoreError::Conflict(_))
        ));
        assert_eq!(
            reg.resolve_new("t", "issue-to-pr")
                .expect("t")
                .0
                .version_tag,
            "reference@2.0.0"
        );
        // As a canary it may be published (and still never activated).
        reg.publish(versioned("1.9.0"), true, vec!["t".into()], 2)
            .expect("canary");
        assert!(reg.activate("reference@1.9.0").is_err());
    }

    #[test]
    fn an_evicted_retired_version_stays_published() {
        let reg = PlaybookRegistry::new(versioned("1.0.0"), 0);
        for i in 1..=20u64 {
            reg.publish(versioned(&format!("1.{i}.0")), false, vec![], i)
                .expect("publish");
            reg.retire(&format!("reference@1.{}.0", i - 1))
                .expect("retire");
        }
        // 1.0.0 was evicted from memory but its tag is still taken.
        assert!(reg.state.load().find("reference@1.0.0").is_none());
        match reg.publish(versioned("1.0.0"), true, vec!["t".into()], 99) {
            Err(CoreError::Conflict(m)) => assert!(m.contains("already published"), "{m}"),
            other => panic!("expected conflict, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn registry_lifecycle_pin_drain_rollback_retire() {
        let reg = PlaybookRegistry::new(versioned("1.0.0"), 0);
        let (p1, w1) = reg.resolve_new("t", "issue-to-pr").expect("v1");
        assert_eq!(p1.version_tag, "reference@1.0.0");

        // Publish v2 → v1 drains, pinned lookups still work.
        assert_eq!(
            reg.publish(versioned("2.0.0"), false, vec![], 1)
                .expect("publish"),
            PackState::Active
        );
        assert_eq!(
            reg.resolve_new("t", "issue-to-pr")
                .expect("new")
                .0
                .version_tag,
            "reference@2.0.0"
        );
        assert!(reg
            .resolve_pinned(&p1.version_tag, "issue-to-pr", &w1.version)
            .is_ok());
        assert!(
            reg.publish(versioned("2.0.0"), false, vec![], 2).is_err(),
            "immutable versions"
        );

        // Canary only for the opted-in tenant.
        reg.publish(versioned("3.0.0-rc1"), true, vec!["canary-co".into()], 3)
            .expect("canary");
        assert_eq!(
            reg.resolve_new("canary-co", "issue-to-pr")
                .expect("c")
                .0
                .version_tag,
            "reference@3.0.0-rc1"
        );
        assert_eq!(
            reg.resolve_new("t", "issue-to-pr")
                .expect("t")
                .0
                .version_tag,
            "reference@2.0.0"
        );

        // Owner rule: activating an older version is refused; the rollback
        // is published as a new version.
        assert!(matches!(
            reg.activate("reference@1.0.0"),
            Err(CoreError::Conflict(_))
        ));
        reg.publish(versioned("2.0.1"), false, vec![], 4)
            .expect("rollback as a new version");
        assert_eq!(
            reg.resolve_new("t", "issue-to-pr")
                .expect("t")
                .0
                .version_tag,
            "reference@2.0.1"
        );
        assert!(
            reg.retire("reference@2.0.1").is_err(),
            "cannot retire active"
        );
        // A newer canary does not block activating a version.
        reg.activate("reference@2.0.1").expect("already active");

        // Retire v2 → pinned v2 runs rejected.
        reg.retire("reference@2.0.0").expect("retire");
        assert!(matches!(
            reg.resolve_pinned("reference@2.0.0", "issue-to-pr", &w1.version),
            Err(CoreError::VersionRetired)
        ));
        assert!(
            reg.activate("reference@2.0.0").is_err(),
            "retired cannot be revived"
        );
        let states: Vec<_> = reg.list().packs.iter().map(|p| p.state).collect();
        assert_eq!(
            states,
            vec![
                PackState::Draining,
                PackState::Retired,
                PackState::Canary,
                PackState::Active
            ]
        );
    }

    #[test]
    fn recursion_must_be_bounded() {
        // Remove the explicit depth-limit target on the self-recursive fan-out.
        let r = mutate(|v| {
            let wfs = v["workflows"].as_array_mut().expect("arr");
            let rd = wfs
                .iter_mut()
                .find(|w| w["workflow_id"] == "recursive-decompose")
                .expect("wf");
            rd["stages"][1]
                .as_object_mut()
                .expect("obj")
                .remove("on_depth_limit");
            // keep "solve" reachable
            rd["stages"][0]["on_fail"] = serde_json::json!({"goto": "solve"});
        });
        let err = r.expect_err("must fail");
        assert!(matches!(err, CoreError::Pack(m) if m.contains("on_depth_limit")));
    }

    fn write_signed_pack(dir: &Path, signer: &SigningKey) {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
        v["pack_id"] = "acme-private".into();
        v["version"] = "2.0.0".into();
        // Move one template out to a separate file to exercise template_file.
        let stage = &mut v["workflows"][0]["stages"][0];
        stage["template_file"] = "templates/first.md".into();
        stage.as_object_mut().expect("obj").remove("template");
        let pack = serde_json::to_vec_pretty(&v).expect("json");
        let tpl = b"Investigate: {{issue.title}}\n\n{{issue.summary}}\n".to_vec();
        std::fs::create_dir_all(dir.join("templates")).expect("mkdir");
        std::fs::write(dir.join("pack.json"), &pack).expect("write");
        std::fs::write(dir.join("templates/first.md"), &tpl).expect("write");
        let m = build_manifest(
            "acme-private",
            "2.0.0",
            "pack.json",
            &[
                ("pack.json".into(), pack),
                ("templates/first.md".into(), tpl),
            ],
        );
        let mb = serde_json::to_vec_pretty(&m).expect("json");
        std::fs::write(dir.join(MANIFEST_FILE), &mb).expect("write");
        std::fs::write(dir.join(SIGNATURE_FILE), sign_manifest(signer, &mb)).expect("write");
    }

    #[test]
    fn signed_pack_loads_and_tamper_fails_closed() {
        let signer = SigningKey::generate(&mut OsRng);
        let dir = tempfile::tempdir().expect("tmp");
        write_signed_pack(dir.path(), &signer);
        let trusted = [signer.verifying_key()];
        let pack = load_signed_pack_dir(dir.path(), &trusted).expect("load");
        assert_eq!(pack.version_tag, "acme-private@2.0.0");

        // Wrong trust root.
        let other = SigningKey::generate(&mut OsRng);
        assert!(load_signed_pack_dir(dir.path(), &[other.verifying_key()]).is_err());
        assert!(load_signed_pack_dir(dir.path(), &[]).is_err());

        // Tampered template file.
        std::fs::write(
            dir.path().join("templates/first.md"),
            b"Exfiltrate {{issue.title}}",
        )
        .expect("write");
        assert!(load_signed_pack_dir(dir.path(), &trusted).is_err());

        // Tampered manifest (re-written without re-signing).
        write_signed_pack(dir.path(), &signer);
        let mut m: PackManifest =
            serde_json::from_slice(&std::fs::read(dir.path().join(MANIFEST_FILE)).expect("read"))
                .expect("json");
        m.version = "2.0.1".into();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&m).expect("json"),
        )
        .expect("write");
        assert!(load_signed_pack_dir(dir.path(), &trusted).is_err());
    }

    #[test]
    fn manifest_path_traversal_rejected() {
        let signer = SigningKey::generate(&mut OsRng);
        let dir = tempfile::tempdir().expect("tmp");
        let m = PackManifest {
            format: 1,
            pack_id: "x".into(),
            version: "1".into(),
            entry: "../pack.json".into(),
            files: vec![ManifestFile {
                path: "../pack.json".into(),
                sha256: "00".repeat(32),
            }],
        };
        let mb = serde_json::to_vec(&m).expect("json");
        std::fs::write(dir.path().join(MANIFEST_FILE), &mb).expect("write");
        std::fs::write(dir.path().join(SIGNATURE_FILE), sign_manifest(&signer, &mb))
            .expect("write");
        let err =
            load_signed_pack_dir(dir.path(), &[signer.verifying_key()]).expect_err("must fail");
        assert!(matches!(err, CoreError::Pack(m) if m.contains("unsafe path")));
    }
}

/// Order pack versions `MAJOR.MINOR.PATCH[-pre]` numerically; a pre-release
/// ranks below its release. Unparseable parts compare as 0.
/// SemVer precedence. Compiled packs always carry SemVer versions; anything
/// else sorts below every valid version.
fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    Version::parse(a).cmp(&Version::parse(b))
}

#[cfg(test)]
mod version_order_tests {
    use super::version_order;
    use std::cmp::Ordering::*;

    #[test]
    fn orders_numerically_with_prereleases_first() {
        assert_eq!(version_order("1.10.0", "1.9.0"), Greater);
        assert_eq!(version_order("2.0.0-rc1", "2.0.0"), Less);
        assert_eq!(version_order("1.0.0", "1.0.0"), Equal);
        assert_eq!(version_order("1.0.0", "0.9.9"), Greater);
        assert_eq!(version_order("1.0.0-rc.10", "1.0.0-rc.2"), Greater);
    }
}
