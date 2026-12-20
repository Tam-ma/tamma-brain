//! Version rules for Lite playbooks (owner rule, the same for Desktop, Lite
//! and Brain):
//!
//! * each playbook is `workflow_id@major.minor.patch`: patch for a fix, minor
//!   for a compatible addition, major for a contract change;
//! * a pack's version moves at least as far as the largest move of its
//!   playbooks;
//! * published versions are immutable and stay loadable: a `pack_id@version`
//!   on the base branch must be unchanged on the head, and a
//!   `workflow_id@version` names one content everywhere;
//! * a new version is newer than every published one (a rollback is a new
//!   version), carries a `changelog`, and pins each spawned child with a range.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use tamma_brain_core::{
    pack::{CompiledPack, CompiledStage, CompiledWorkflow, StageKind, Target},
    semver::{Bump, Version},
};

/// One pack file: where it came from and its parsed JSON.
#[derive(Debug, Clone)]
pub struct PackFile {
    pub origin: String,
    pub doc: Value,
}

impl PackFile {
    pub fn tag(&self) -> String {
        format!("{}@{}", s(&self.doc["pack_id"]), s(&self.doc["version"]))
    }
    fn pack_id(&self) -> &str {
        s(&self.doc["pack_id"])
    }
    fn version(&self) -> &str {
        s(&self.doc["version"])
    }
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// A broken version rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub code: &'static str,
    /// `pack_id@version`.
    pub pack: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    pub message: String,
}

/// The bump a change needs, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Required {
    pub bump: &'static str,
    pub reasons: Vec<String>,
}

fn bump_name(b: Bump) -> &'static str {
    b.as_str()
}

/// How a run of a workflow can end, read from the routes the engine takes.
/// `on_exhausted` never ends a run: the engine follows it only when it is a
/// goto, or an escalation on a v2 deliver stage (which escalates anyway).
fn ends(wf: &CompiledWorkflow) -> BTreeSet<&'static str> {
    // Any stage can be blocked, which escalates.
    let mut out = BTreeSet::from(["escalated"]);
    for st in &wf.stages {
        let mut targets = vec![st.on_pass, st.on_fail];
        targets.extend(st.on_revise);
        if st.kind == StageKind::Fanout {
            targets.push(st.on_depth_limit);
        }
        if st.kind == StageKind::Deliver {
            if st.on_denied == Target::Complete {
                out.insert("not_delivered");
            } else {
                targets.push(st.on_denied);
            }
        }
        for t in targets {
            match t {
                Target::Complete => {
                    out.insert("succeeded");
                }
                Target::Halt => {
                    out.insert("halted");
                }
                _ => {}
            }
        }
    }
    out
}

fn calls(st: &CompiledStage) -> BTreeSet<String> {
    use tamma_brain_protocol::ExactCall as C;
    let mut out = BTreeSet::new();
    for c in &st.exact_calls {
        match c {
            C::ProviderTurn { allowed_tools, .. } => {
                out.insert("provider_turn".to_string());
                out.extend(allowed_tools.iter().map(|t| format!("tool:{t}")));
            }
            C::VerifyGate {
                required_checks, ..
            } => {
                out.insert("verify_gate".to_string());
                out.extend(required_checks.iter().map(|c| format!("check:{c}")));
            }
            C::GitAction { action_key } => {
                out.insert(format!("git_action:{action_key}"));
            }
            C::McpTool { server, tool, .. } => {
                out.insert(format!("mcp_tool:{server}/{tool}"));
            }
        }
    }
    out
}

fn requirements(st: &CompiledStage) -> BTreeSet<String> {
    let r = &st.requires;
    let mut out: BTreeSet<String> = r
        .documents
        .iter()
        .map(|d| format!("document {}", json_name(d)))
        .collect();
    if r.tests_pass {
        out.insert("tests_pass".into());
    }
    if r.lint_pass {
        out.insert("lint_pass".into());
    }
    out
}

/// Alternative document kinds accepted for a required one (`kind<-alias`).
fn accepted(st: &CompiledStage) -> BTreeSet<String> {
    st.requires
        .document_aliases
        .iter()
        .flat_map(|(k, aliases)| {
            aliases
                .iter()
                .map(move |a| format!("{} in place of {}", json_name(a), json_name(k)))
        })
        .collect()
}

fn json_name<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

fn spawns(wf: &CompiledWorkflow) -> BTreeSet<String> {
    wf.stages
        .iter()
        .flat_map(|s| s.spawn.iter().map(|sp| sp.workflow_id.clone()))
        .collect()
}

/// Strip what may differ between versions without being a change.
fn content(wf: &Value) -> Value {
    let mut v = wf.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("version");
        o.remove("changelog");
    }
    v
}

/// The bump that takes `old` to `new` (both compiled from the same
/// workflow id), with the reasons. `Bump::None` when nothing changed.
pub fn required_bump(
    old: &CompiledWorkflow,
    old_json: &Value,
    new: &CompiledWorkflow,
    new_json: &Value,
) -> (Bump, Vec<String>) {
    let mut major = Vec::new();
    let mut minor = Vec::new();
    let idx = |wf: &CompiledWorkflow| -> BTreeMap<String, usize> {
        wf.stages
            .iter()
            .enumerate()
            .map(|(i, s)| (s.stage_id.clone(), i))
            .collect()
    };
    let (oi, ni) = (idx(old), idx(new));
    for (id, &i) in &oi {
        let Some(&j) = ni.get(id) else {
            major.push(format!("stage '{id}' removed"));
            continue;
        };
        let (a, b) = (&old.stages[i], &new.stages[j]);
        if a.kind != b.kind {
            major.push(format!("stage '{id}' kind changed"));
        }
        if a.role != b.role {
            major.push(format!("stage '{id}' role changed"));
        }
        let (ca, cb) = (calls(a), calls(b));
        for c in cb.difference(&ca) {
            minor.push(format!("stage '{id}' adds {c}"));
        }
        // Receipt requirements: what a succeeded receipt must show. A
        // tighter rule fails receipts that passed before (major); a looser
        // one accepts more (minor).
        let (ra, rb) = (requirements(a), requirements(b));
        for r in rb.difference(&ra) {
            major.push(format!("stage '{id}' now requires {r}"));
        }
        for r in ra.difference(&rb) {
            minor.push(format!("stage '{id}' no longer requires {r}"));
        }
        let (aa, ab) = (accepted(a), accepted(b));
        for d in aa.difference(&ab) {
            major.push(format!("stage '{id}' no longer accepts {d}"));
        }
        for d in ab.difference(&aa) {
            minor.push(format!("stage '{id}' now accepts {d}"));
        }
    }
    for id in ni.keys().filter(|id| !oi.contains_key(*id)) {
        minor.push(format!("stage '{id}' added"));
    }
    if old.stages[old.entry as usize].stage_id != new.stages[new.entry as usize].stage_id {
        major.push("entry stage changed".into());
    }
    if new.min_protocol > old.min_protocol {
        major.push(format!(
            "min_protocol raised to {} (older clients lose it)",
            new.min_protocol
        ));
    } else if new.min_protocol < old.min_protocol {
        minor.push("min_protocol lowered".into());
    }
    if new.child_only && !old.child_only {
        major.push("child_only set (no longer startable directly)".into());
    } else if old.child_only && !new.child_only {
        minor.push("child_only cleared".into());
    }
    let (eo, en) = (ends(old), ends(new));
    for e in eo.difference(&en) {
        major.push(format!("a run can no longer end {e}"));
    }
    for e in en.difference(&eo) {
        minor.push(format!("a run can now end {e}"));
    }
    let (so, sn) = (spawns(old), spawns(new));
    for c in so.difference(&sn) {
        major.push(format!("no longer spawns '{c}'"));
    }
    for c in sn.difference(&so) {
        minor.push(format!("spawns '{c}'"));
    }
    if !major.is_empty() {
        major.extend(minor);
        return (Bump::Major, major);
    }
    if !minor.is_empty() {
        return (Bump::Minor, minor);
    }
    if content(old_json) != content(new_json) {
        return (Bump::Patch, vec!["behaviour or wording changed".into()]);
    }
    (Bump::None, Vec::new())
}

struct Loaded<'a> {
    file: &'a PackFile,
    pack: Option<CompiledPack>,
    version: Option<Version>,
}

fn load(f: &PackFile) -> Loaded<'_> {
    Loaded {
        file: f,
        pack: CompiledPack::compile(&f.doc.to_string(), &|_| None).ok(),
        version: Version::parse(f.version()),
    }
}

fn workflow_json<'a>(doc: &'a Value, id: &str) -> Option<&'a Value> {
    doc["workflows"]
        .as_array()?
        .iter()
        .find(|w| w["workflow_id"] == id)
}

/// Check `head` against `base` (both every pack file of their tree).
/// `shipped` holds the pack inside each signed bundle, by `pack_id@version`:
/// where one exists it is the record of what was published, so the head
/// must match it even if the base had drifted from it.
pub fn check(
    base: &[PackFile],
    head: &[PackFile],
    shipped: &BTreeMap<String, Value>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let finding = |code, pack: &str, workflow: Option<&str>, message: String| Finding {
        code,
        pack: pack.to_string(),
        workflow: workflow.map(String::from),
        message,
    };

    // Published versions are immutable and stay.
    let base_tags: BTreeMap<String, &PackFile> = base.iter().map(|f| (f.tag(), f)).collect();
    let head_tags: BTreeMap<String, &PackFile> = head.iter().map(|f| (f.tag(), f)).collect();
    let published: BTreeSet<&String> = base_tags.keys().chain(shipped.keys()).collect();
    for tag in published {
        let record = shipped
            .get(tag)
            .map(|v| (v, "the signed bundle"))
            .or_else(|| base_tags.get(tag).map(|b| (&b.doc, "the base branch")));
        let Some((record, from)) = record else {
            continue;
        };
        match head_tags.get(tag) {
            None => out.push(finding(
                "removed",
                tag,
                None,
                "published version removed; published versions stay loadable".into(),
            )),
            Some(h) if h.doc != *record => out.push(finding(
                "mutated",
                tag,
                None,
                format!(
                    "{} differs from {from}; publish a change as a new version",
                    h.origin
                ),
            )),
            _ => {}
        }
    }
    let mut seen_tags = BTreeSet::new();
    for f in head {
        if !seen_tags.insert(f.tag()) {
            out.push(finding(
                "duplicate",
                &f.tag(),
                None,
                format!("{} repeats a version another file has", f.origin),
            ));
        }
    }

    // A workflow_id@version names one content everywhere.
    let mut by_wf: BTreeMap<(String, String), (Value, String)> = BTreeMap::new();
    for f in head {
        for w in f.doc["workflows"].as_array().into_iter().flatten() {
            let key = (
                s(&w["workflow_id"]).to_string(),
                s(&w["version"]).to_string(),
            );
            match by_wf.get(&key) {
                Some((c, origin)) if *c != content(w) => out.push(finding(
                    "workflow-version-reused",
                    &f.tag(),
                    Some(&key.0),
                    format!(
                        "{}@{} differs from the one in {origin}; a changed playbook needs a new version",
                        key.0, key.1
                    ),
                )),
                Some(_) => {}
                None => {
                    by_wf.insert(key, (content(w), f.tag()));
                }
            }
        }
    }

    let head_loaded: Vec<Loaded> = head.iter().map(load).collect();
    for new in head_loaded
        .iter()
        .filter(|l| !base_tags.contains_key(&l.file.tag()))
    {
        let tag = new.file.tag();
        let Some(nv) = &new.version else {
            out.push(finding(
                "not-semver",
                &tag,
                None,
                "pack version must be major.minor.patch".into(),
            ));
            continue;
        };
        let Some(np) = &new.pack else {
            out.push(finding(
                "compile",
                &tag,
                None,
                "does not compile (run validate)".into(),
            ));
            continue;
        };
        // Newer than everything published for this pack.
        let published_max = base
            .iter()
            .filter(|b| b.pack_id() == new.file.pack_id())
            .filter_map(|b| Version::parse(b.version()))
            .max();
        if let Some(m) = &published_max {
            if nv <= m {
                out.push(finding(
                    "older-than-published",
                    &tag,
                    None,
                    format!("{nv} is not newer than the published {m}; a rollback is a new, higher version"),
                ));
            }
        }
        // Each workflow: semver, changelog, pinned spawn ranges.
        for w in new.file.doc["workflows"].as_array().into_iter().flatten() {
            let id = s(&w["workflow_id"]);
            if Version::parse(s(&w["version"])).is_none() {
                out.push(finding(
                    "not-semver",
                    &tag,
                    Some(id),
                    "workflow version must be major.minor.patch".into(),
                ));
            }
            for st in w["stages"].as_array().into_iter().flatten() {
                for sp in st["spawn"].as_array().into_iter().flatten() {
                    if sp.get("version").and_then(Value::as_str).is_none() {
                        out.push(finding(
                            "range-missing",
                            &tag,
                            Some(id),
                            format!(
                                "stage '{}' spawns '{}' without a version range (such as \"^1.0\")",
                                s(&st["stage_id"]),
                                s(&sp["workflow_id"])
                            ),
                        ));
                    }
                }
            }
        }
        // The previous version of this pack (published or new in this change).
        let prev = head_loaded
            .iter()
            .filter(|l| l.file.pack_id() == new.file.pack_id())
            .filter(|l| l.version.as_ref().is_some_and(|v| v < nv))
            .max_by(|a, b| a.version.cmp(&b.version));
        let Some(prev) = prev else {
            for w in new.file.doc["workflows"].as_array().into_iter().flatten() {
                if w.get("changelog")
                    .and_then(Value::as_str)
                    .map_or(true, str::is_empty)
                {
                    out.push(finding(
                        "changelog-missing",
                        &tag,
                        Some(s(&w["workflow_id"])),
                        "a new version needs a changelog note".into(),
                    ));
                }
            }
            continue;
        };
        let (Some(pp), Some(pv)) = (&prev.pack, &prev.version) else {
            continue;
        };
        let mut pack_need = Bump::None;
        let mut pack_reasons = Vec::new();
        for (id, nwf) in &np.workflows {
            let nj = workflow_json(&new.file.doc, id)
                .cloned()
                .unwrap_or(Value::Null);
            if !pp.workflows.contains_key(id) {
                pack_need = pack_need.max(Bump::Minor);
                pack_reasons.push(format!("workflow '{id}' added"));
            }
            // Compare with the workflow's newest earlier version anywhere in
            // this pack's history, not only the previous pack: a workflow
            // dropped and brought back keeps its version line.
            let Some((hist, owf)) = newest_earlier(&head_loaded, new.file.pack_id(), nv, id) else {
                if nj
                    .get("changelog")
                    .and_then(Value::as_str)
                    .map_or(true, str::is_empty)
                {
                    out.push(finding(
                        "changelog-missing",
                        &tag,
                        Some(id),
                        "a new workflow needs a changelog note".into(),
                    ));
                }
                continue;
            };
            let oj = workflow_json(&hist.file.doc, id)
                .cloned()
                .unwrap_or(Value::Null);
            let (need, reasons) = required_bump(owf, &oj, nwf, &nj);
            let (ov, nwv) = (Version::parse(&owf.version), Version::parse(&nwf.version));
            if need == Bump::None {
                if owf.version != nwf.version {
                    out.push(finding(
                        "needless-bump",
                        &tag,
                        Some(id),
                        format!(
                            "unchanged since {}; keep version {}",
                            hist.file.tag(),
                            owf.version
                        ),
                    ));
                }
                continue;
            }
            pack_need = pack_need.max(need);
            pack_reasons.extend(reasons.iter().map(|r| format!("{id}: {r}")));
            if nj
                .get("changelog")
                .and_then(Value::as_str)
                .map_or(true, str::is_empty)
                || nj.get("changelog") == oj.get("changelog")
            {
                out.push(finding(
                    "changelog-missing",
                    &tag,
                    Some(id),
                    "a changed workflow needs a new changelog note".into(),
                ));
            }
            // A version that is not semver is reported above.
            if let (Some(ov), Some(nwv)) = (ov, nwv) {
                let got = nwv.bump_from(&ov);
                if !got.is_some_and(|g| g >= need) {
                    out.push(finding(
                        "bump-too-small",
                        &tag,
                        Some(id),
                        format!(
                            "{} -> {}: needs a {} bump ({}), got {}",
                            ov,
                            nwv,
                            bump_name(need),
                            reasons.join("; "),
                            got.map(bump_name).unwrap_or("none"),
                        ),
                    ));
                }
            }
        }
        for id in pp
            .workflows
            .keys()
            .filter(|id| !np.workflows.contains_key(*id))
        {
            pack_need = Bump::Major;
            pack_reasons.push(format!("workflow '{id}' removed"));
        }
        if pack_need == Bump::None && content_pack(&prev.file.doc) != content_pack(&new.file.doc) {
            pack_need = Bump::Patch;
            pack_reasons.push("pack settings changed".into());
        }
        if pack_need == Bump::None {
            out.push(finding(
                "needless-bump",
                &tag,
                None,
                format!(
                    "nothing changed since {}; publish no new version",
                    prev.file.tag()
                ),
            ));
            continue;
        }
        match nv.bump_from(pv) {
            Some(got) if got >= pack_need => {}
            got => out.push(finding(
                "bump-too-small",
                &tag,
                None,
                format!(
                    "{} -> {}: needs a {} bump ({}), got {}",
                    pv,
                    nv,
                    bump_name(pack_need),
                    pack_reasons.join("; "),
                    got.map(bump_name).unwrap_or("none"),
                ),
            )),
        }
    }
    out
}

/// The newest version of workflow `id` in a pack of this line older than
/// `before`, with the pack it is in (ties go to the newer pack).
fn newest_earlier<'a>(
    loaded: &'a [Loaded<'a>],
    pack_id: &str,
    before: &Version,
    id: &str,
) -> Option<(&'a Loaded<'a>, &'a CompiledWorkflow)> {
    loaded
        .iter()
        .filter(|l| l.file.pack_id() == pack_id)
        .filter(|l| l.version.as_ref().is_some_and(|v| v < before))
        .filter_map(|l| Some((l, &**l.pack.as_ref()?.workflows.get(id)?)))
        .max_by(|(la, a), (lb, b)| {
            Version::parse(&a.version)
                .cmp(&Version::parse(&b.version))
                .then_with(|| la.version.cmp(&lb.version))
        })
}

fn content_pack(doc: &Value) -> Value {
    let mut v = doc.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("version");
        if let Some(ws) = o.get_mut("workflows").and_then(Value::as_array_mut) {
            for w in ws {
                *w = content(w);
            }
        }
    }
    v
}

/// The bump each changed workflow and the pack need between two pack
/// documents (for tools: the editor shows the reasons).
pub fn diff(old: &PackFile, new: &PackFile) -> Result<BTreeMap<String, Required>, String> {
    let compile = |f: &PackFile| {
        CompiledPack::compile(&f.doc.to_string(), &|_| None)
            .map_err(|e| format!("{}: {e}", f.origin))
    };
    let (op, np) = (compile(old)?, compile(new)?);
    let mut out = BTreeMap::new();
    for (id, nwf) in &np.workflows {
        let nj = workflow_json(&new.doc, id).cloned().unwrap_or(Value::Null);
        let (bump, reasons) = match op.workflows.get(id) {
            Some(owf) => {
                let oj = workflow_json(&old.doc, id).cloned().unwrap_or(Value::Null);
                required_bump(owf, &oj, nwf, &nj)
            }
            None => (Bump::Minor, vec!["added".into()]),
        };
        out.insert(
            id.clone(),
            Required {
                bump: bump_name(bump),
                reasons,
            },
        );
    }
    for id in op
        .workflows
        .keys()
        .filter(|id| !np.workflows.contains_key(*id))
    {
        out.insert(
            id.clone(),
            Required {
                bump: bump_name(Bump::Major),
                reasons: vec!["removed".into()],
            },
        );
    }
    Ok(out)
}

/// Republish the content of `pack_id@to` as a new version: owner rule, a
/// rollback is a new version. Each workflow's version moves from its newest
/// version anywhere in the pack's history by the bump the rollback needs;
/// every spawn is pinned to a range its child's new version satisfies; and
/// the pack's version takes the smallest bump [`check`] accepts. The result
/// is checked before it is returned. Moved workflows declare the `requires`
/// their content needs, given `releases`. Returns the new pack document.
pub fn rollback(
    head: &[PackFile],
    pack_id: &str,
    to: &str,
    note: &str,
    releases: &[crate::release::Release],
) -> Result<Value, String> {
    let line: Vec<&PackFile> = head.iter().filter(|f| f.pack_id() == pack_id).collect();
    let target = line
        .iter()
        .find(|f| f.version() == to)
        .ok_or_else(|| format!("{pack_id}@{to} not found"))?;
    let newest = line
        .iter()
        .filter_map(|f| Version::parse(f.version()).map(|v| (v, *f)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .ok_or_else(|| format!("no semver versions of {pack_id}"))?;
    if newest.1.version() == to {
        return Err(format!("{pack_id}@{to} is already the newest version"));
    }
    let loaded: Vec<Loaded> = line.iter().map(|f| load(f)).collect();
    let beyond = newest.0.bump(Bump::Major);
    let note = format!("Rollback to {pack_id}@{to}: {note}");

    // Workflow versions from history; spawn ranges follow the children's new
    // versions, which can change a parent's content, so repeat until stable.
    let mut doc = target.doc.clone();
    for _ in 0..8 {
        let before = doc.clone();
        let candidate = PackFile {
            origin: "rollback".into(),
            doc: doc.clone(),
        };
        let compiled = CompiledPack::compile(&candidate.doc.to_string(), &|_| None)
            .map_err(|e| format!("{pack_id}@{to}: {e}"))?;
        let ws = doc["workflows"]
            .as_array_mut()
            .ok_or("pack has no workflows")?;
        for w in ws.iter_mut() {
            let id = s(&w["workflow_id"]).to_string();
            let nwf = compiled.workflows.get(&id).ok_or("workflow vanished")?;
            match newest_earlier(&loaded, pack_id, &beyond, &id) {
                None => {
                    // Never published before: keep its version, note it.
                    w["changelog"] = Value::String(note.clone());
                }
                Some((hist, owf)) => {
                    let oj = workflow_json(&hist.file.doc, &id)
                        .cloned()
                        .unwrap_or(Value::Null);
                    let (need, _) = required_bump(owf, &oj, nwf, w);
                    let hv = Version::parse(&owf.version).ok_or("workflow version not semver")?;
                    if need == Bump::None {
                        // Unchanged since its newest version: keep it exactly.
                        *w = oj;
                    } else {
                        w["version"] = Value::String(hv.bump(need).to_string());
                        w["changelog"] = Value::String(note.clone());
                        w["requires"] =
                            serde_json::to_value(crate::requires::declaration(w, releases))
                                .map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        let versions: BTreeMap<String, String> = ws
            .iter()
            .map(|w| {
                (
                    s(&w["workflow_id"]).to_string(),
                    s(&w["version"]).to_string(),
                )
            })
            .collect();
        for w in ws.iter_mut() {
            // `get_mut`, not `[..]`: indexing would insert nulls.
            let stages = w.get_mut("stages").and_then(Value::as_array_mut);
            for st in stages.into_iter().flatten() {
                let spawn = st.get_mut("spawn").and_then(Value::as_array_mut);
                for sp in spawn.into_iter().flatten() {
                    let Some(child) = versions.get(s(&sp["workflow_id"])) else {
                        continue;
                    };
                    let cv = Version::parse(child).ok_or("child version not semver")?;
                    let ok = sp["version"]
                        .as_str()
                        .and_then(tamma_brain_core::semver::Range::parse)
                        .is_some_and(|r| r.matches(&cv));
                    if !ok {
                        sp["version"] = Value::String(format!("^{cv}"));
                    }
                }
            }
        }
        if doc == before {
            break;
        }
    }
    // The pack version: the smallest bump the check accepts.
    let mut last = Vec::new();
    for b in [Bump::Patch, Bump::Minor, Bump::Major] {
        doc["version"] = Value::String(newest.0.bump(b).to_string());
        let mut after: Vec<PackFile> = head.to_vec();
        after.push(PackFile {
            origin: "rollback".into(),
            doc: doc.clone(),
        });
        let findings = check(head, &after, &BTreeMap::new());
        if findings.is_empty() {
            return Ok(doc);
        }
        last = findings;
    }
    Err(format!(
        "the rollback would break the version rules: {}",
        last.iter()
            .map(|f| format!("[{}] {}", f.code, f.message))
            .collect::<Vec<_>>()
            .join("; ")
    ))
}

#[cfg(test)]
mod tests;
