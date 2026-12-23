//! The lowest engine and gateway a playbook can run on, worked out from the
//! features it uses, and the check that its `requires` says so.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use tamma_brain_core::{
    catalog,
    requires::{RequiresDef, GATEWAY_VERSION},
    semver::Version,
};

use crate::{
    release::Release,
    versions::{Finding, PackFile},
};

/// Every catalog feature (`engine.features` keys) used by `value`, an
/// instance of the pack schema's definition `def`.
fn fields(value: &Value, node: &Value, def: &str, root: &Value, out: &mut BTreeSet<String>) {
    if let Some(name) = node["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/definitions/"))
    {
        return fields(value, &root["definitions"][name], name, root, out);
    }
    // schemars wraps a described or optional reference.
    for k in ["allOf", "anyOf"] {
        for n in node[k].as_array().into_iter().flatten() {
            fields(value, n, def, root, out);
        }
    }
    // A tagged enum: follow the variant `type` names.
    for n in node["oneOf"].as_array().into_iter().flatten() {
        let tag = &n["properties"]["type"]["enum"][0];
        if tag.is_string() && *tag == value["type"] {
            let name = format!("{def}.{}", tag.as_str().unwrap_or_default());
            fields(value, n, &name, root, out);
        }
    }
    match value {
        Value::Object(o) => {
            for (k, v) in o {
                let prop = &node["properties"][k];
                if prop.is_null() {
                    fields(v, &node["additionalProperties"], def, root, out);
                } else {
                    out.insert(format!("field:{def}.{k}"));
                    fields(v, prop, def, root, out);
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                fields(v, &node["items"], def, root, out);
            }
        }
        _ => {}
    }
}

/// Every catalog feature workflow `wf` uses.
pub fn features(wf: &Value) -> BTreeSet<String> {
    let root = serde_json::to_value(catalog::pack_schema()).unwrap_or(Value::Null);
    let mut out = BTreeSet::new();
    fields(
        wf,
        &json!({"$ref": "#/definitions/WorkflowDef"}),
        "",
        &root,
        &mut out,
    );
    // `type` is the enum tag itself, counted as `call:<type>`.
    out.retain(|f| !(f.starts_with("field:ExactCall.") && f.ends_with(".type")));
    for st in wf["stages"].as_array().into_iter().flatten() {
        if let Some(k) = st["kind"].as_str() {
            out.insert(format!("stage_kind:{k}"));
        }
        if let Some(r) = st["role"].as_str() {
            out.insert(format!("role:{r}"));
        }
        for sp in st["spawn"].as_array().into_iter().flatten() {
            if let Some(r) = sp["role"].as_str() {
                out.insert(format!("role:{r}"));
            }
        }
        for (_, t) in st
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| k.starts_with("on_"))
        {
            let name = t
                .as_str()
                .or_else(|| t.as_object()?.keys().next().map(String::as_str));
            out.extend(name.map(|n| format!("target:{n}")));
        }
        // Engine 7 follows a deliver stage's `on_revise`.
        if st["kind"] == "deliver" && st.get("on_revise").is_some_and(|t| !t.is_null()) {
            out.insert("route:deliver.on_revise".into());
        }
        for c in st["exact_calls"].as_array().into_iter().flatten() {
            out.extend(c["type"].as_str().map(|t| format!("call:{t}")));
            if let Some(r) = c["role"].as_str() {
                out.insert(format!("role:{r}"));
            }
            if st["kind"] == "deliver" {
                out.extend(
                    c["action_key"]
                        .as_str()
                        .map(|a| format!("delivery_action:{a}")),
                );
            }
        }
        for part in st["template"].as_str().unwrap_or("").split("{{").skip(1) {
            if let Some((var, _)) = part.split_once("}}") {
                out.insert(format!("template_var:{}", var.trim()));
            }
        }
    }
    out
}

/// The oldest engine that has every feature `wf` uses.
pub fn min_engine(wf: &Value) -> u32 {
    let known: BTreeMap<String, u32> = catalog::engine_features().into_iter().collect();
    features(wf)
        .iter()
        .filter_map(|f| known.get(f).copied())
        .max()
        .unwrap_or(catalog::ENGINE_BASELINE)
}

/// The oldest released gateway with engine `engine` or newer.
fn gateway_for(engine: u32, releases: &[Release]) -> Version {
    releases
        .iter()
        .filter(|r| r.engine >= engine)
        .filter_map(|r| Version::parse(&r.gateway))
        .min()
        .or_else(|| Version::parse(GATEWAY_VERSION))
        .unwrap_or(Version::new(0, 0, 0))
}

/// The lowest `requires` a playbook with `wf`'s content may declare: the
/// oldest engine with its features and the oldest released gateway with it.
pub fn minimum(wf: &Value, releases: &[Release]) -> (u32, Version) {
    let engine = min_engine(wf);
    let mut gateway = gateway_for(engine, releases);
    // Engine 5 gateways before 0.5.1 named a later stage before it ran.
    if reads_later_stage(wf) {
        gateway = gateway.max(Version::new(0, 5, 1));
    }
    (engine, gateway)
}

/// Whether a stage of `wf` reads a stage that comes later in its list.
fn reads_later_stage(wf: &Value) -> bool {
    let stages = wf["stages"].as_array().cloned().unwrap_or_default();
    let at = |id: &str| stages.iter().position(|s| s["stage_id"] == id);
    stages.iter().enumerate().any(|(i, s)| {
        s["reads_stages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|r| at(r).is_some_and(|j| j > i))
    })
}

/// [`minimum`] for a playbook that will carry the `requires` field itself.
pub fn declaration(wf: &Value, releases: &[Release]) -> RequiresDef {
    let mut w = wf.clone();
    w["requires"] = json!({"engine": "", "gateway": ""});
    let (e, g) = minimum(&w, releases);
    RequiresDef::at_least(e, &g)
}

/// Every playbook version new on the head declares a `requires` no lower
/// than it needs. Versions already published are left alone.
pub fn check(base: &[PackFile], head: &[PackFile], releases: &[Release]) -> Vec<Finding> {
    let versions = |files: &[PackFile]| -> Vec<(String, String, Value)> {
        files
            .iter()
            .flat_map(|f| {
                f.doc["workflows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|w| {
                        let id = w["workflow_id"].as_str().unwrap_or_default();
                        let v = w["version"].as_str().unwrap_or_default();
                        (f.tag(), format!("{id}@{v}"), w.clone())
                    })
            })
            .collect()
    };
    let published: BTreeSet<String> = versions(base).into_iter().map(|(_, t, _)| t).collect();
    let mut out = Vec::new();
    for (pack, tag, w) in versions(head) {
        if published.contains(&tag) {
            continue;
        }
        let declared = serde_json::from_value::<RequiresDef>(w["requires"].clone()).ok();
        let mut need = declaration(&w, releases);
        // The gateway must have the engine that is declared, not only the one
        // the features need, or a refusal would name a gateway too old.
        if let (Some((e, _)), Some((ne, _))) =
            (declared.as_ref().and_then(RequiresDef::parse), need.parse())
        {
            if e > ne {
                need = RequiresDef::at_least(e, &gateway_for(e, releases));
            }
        }
        let (code, message) = match (declared.as_ref().and_then(RequiresDef::parse), need.parse()) {
            (None, _) => ("requires-missing", "a new version declares requires"),
            (Some((e, g)), Some((ne, ng))) if e < ne || g < ng => (
                "requires-too-low",
                "requires is lower than the features it uses need",
            ),
            _ => continue,
        };
        out.push(Finding {
            code,
            pack,
            workflow: tag.split('@').next().map(String::from),
            message: format!(
                "{message}: {{\"engine\": \"{}\", \"gateway\": \"{}\"}} or higher",
                need.engine, need.gateway
            ),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use tamma_brain_core::sample::{V1_0_0, V1_1_0, V1_1_1};

    use super::*;

    fn releases() -> Vec<Release> {
        [("0.1.0", 1), ("0.2.0", 3), ("0.3.0", 4)]
            .map(|(g, e)| Release::empty(g, e))
            .into()
    }

    fn file(json: &str) -> PackFile {
        PackFile {
            origin: "test".into(),
            doc: serde_json::from_str(json).expect("json"),
        }
    }

    #[test]
    fn every_feature_the_sample_packs_use_is_in_the_catalog() {
        let known: BTreeMap<String, u32> = catalog::engine_features().into_iter().collect();
        let mut kinds = BTreeSet::new();
        for json in [V1_0_0, V1_1_0, V1_1_1] {
            let doc: Value = serde_json::from_str(json).expect("json");
            for w in doc["workflows"].as_array().expect("workflows") {
                for f in features(w) {
                    // 1.0.0's plain git actions are not delivery actions.
                    assert!(known.contains_key(&f), "{f}");
                    kinds.insert(f.split(':').next().unwrap_or_default().to_string());
                }
            }
        }
        // The walk sees every kind of feature a pack can use.
        let all: BTreeSet<String> = known
            .keys()
            .filter_map(|k| k.split(':').next())
            // No reference pack has these.
            .filter(|k| !matches!(*k, "event_field" | "route"))
            .map(String::from)
            .collect();
        assert_eq!(kinds, all);
    }

    #[test]
    fn a_stage_prompt_needs_engine_6() {
        let rel: Vec<Release> = [("0.5.1", 5), ("0.6.0", 6)]
            .map(|(g, e)| Release::empty(g, e))
            .into();
        let wf = |prompt: Value| json!({"stages": [{"stage_id": "a", "kind": "work", "prompt": prompt}]});
        let w = wf(json!({"role": "builder", "action": "patch"}));
        assert!(features(&w).contains("field:StageDef.prompt"));
        assert_eq!(min_engine(&w), 6);
        assert_eq!(minimum(&w, &rel), (6, Version::new(0, 6, 0)));
        let plain = json!({"stages": [{"stage_id": "a", "kind": "work"}]});
        assert!(min_engine(&plain) < 6);
    }

    #[test]
    fn a_deliver_stage_that_revises_needs_engine_7() {
        let rel: Vec<Release> = [("0.6.0", 6), ("0.7.0", 7)]
            .map(|(g, e)| Release::empty(g, e))
            .into();
        let stage = |on_revise: Value| {
            let mut s = json!({"stage_id": "d", "kind": "deliver",
                "exact_calls": [{"type": "git_action", "action_key": "push"}]});
            if !on_revise.is_null() {
                s["on_revise"] = on_revise;
            }
            json!({"stages": [s]})
        };
        let w = stage(json!({"goto": "v"}));
        assert!(features(&w).contains("route:deliver.on_revise"));
        assert_eq!(min_engine(&w), 7);
        assert_eq!(minimum(&w, &rel), (7, Version::new(0, 7, 0)));
        assert!(min_engine(&stage(Value::Null)) < 7);
        // on_revise on another kind needs no new engine.
        let work =
            json!({"stages": [{"stage_id": "a", "kind": "work", "on_revise": {"goto": "a"}}]});
        assert!(!features(&work).contains("route:deliver.on_revise"));
        assert!(min_engine(&work) < 7);
    }

    #[test]
    fn reading_a_later_stage_needs_gateway_0_5_1() {
        let rel: Vec<Release> = [("0.4.0", 4), ("0.5.0", 5), ("0.5.1", 5)]
            .map(|(g, e)| Release::empty(g, e))
            .into();
        let wf = |reads: &str| {
            json!({"stages": [
                {"stage_id": "a", "reads_stages": [reads]},
                {"stage_id": "b", "reads_stages": ["a"]},
            ]})
        };
        assert_eq!(minimum(&wf("b"), &rel).1, Version::new(0, 5, 1));
        assert!(!reads_later_stage(&wf("a")));
        assert!(reads_later_stage(&wf("b")));
    }

    #[test]
    fn the_minimum_follows_the_features_used() {
        let wf = |j: &str| file(j).doc["workflows"][0].clone();
        assert_eq!(min_engine(&wf(V1_1_0)), 1);
        // 1.1.1 has a changelog (engine 2); no gateway was released on 2.
        let w = wf(V1_1_1);
        assert_eq!(minimum(&w, &releases()), (2, Version::new(0, 2, 0)));
        // Declaring requires is itself an engine 3 feature.
        assert_eq!(
            declaration(&w, &releases()),
            RequiresDef {
                engine: ">=3".into(),
                gateway: ">=0.2.0".into()
            }
        );
    }

    #[test]
    fn a_new_version_declares_enough_and_published_ones_are_left_alone() {
        let base = vec![file(V1_1_1)];
        assert!(check(&base, &base, &releases()).is_empty());
        let with = |r: Option<Value>| {
            let mut n = file(V1_1_1);
            n.doc["version"] = json!("1.1.2");
            n.doc["workflows"][0]["version"] = json!("1.1.2");
            if let Some(r) = r {
                n.doc["workflows"][0]["requires"] = r;
            }
            let f = check(&base, &[base[0].clone(), n], &releases());
            f.iter().map(|x| x.code).collect::<Vec<_>>()
        };
        assert_eq!(with(None), ["requires-missing"]);
        let r = |e: &str, g: &str| Some(json!({"engine": e, "gateway": g}));
        assert_eq!(with(r(">=2", ">=0.2.0")), ["requires-too-low"]);
        assert_eq!(with(r(">=3", ">=0.1.0")), ["requires-too-low"]);
        assert!(with(r(">=3", ">=0.2.0")).is_empty());
        assert!(with(r(">=4", ">=0.3.0")).is_empty());
        // Engine 4 came with gateway 0.3.0.
        assert_eq!(with(r(">=4", ">=0.2.0")), ["requires-too-low"]);
    }

    #[test]
    fn new_canonical_roles_require_engine_4() {
        let mut wf = file(V1_1_1).doc["workflows"][0].clone();
        wf["stages"][0]["role"] = json!("product_owner");
        assert_eq!(min_engine(&wf), 4);
        let rels = [("0.1.0", 1), ("0.2.0", 3), ("0.3.0", 3), ("0.4.0", 4)]
            .map(|(g, e)| Release::empty(g, e));
        assert_eq!(
            declaration(&wf, &rels),
            RequiresDef {
                engine: ">=4".into(),
                gateway: ">=0.4.0".into(),
            }
        );
    }
}
