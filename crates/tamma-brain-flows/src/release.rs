//! Release manifests: what each gateway version runs and ships.
//!
//! One file per gateway version under `deploy/lite/releases/`, generated
//! from the build and never edited once on the base branch: a new engine or
//! pack version ships in a new gateway version.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tamma_brain_core::{
    catalog::ENGINE_VERSION,
    requires::{RequiresDef, GATEWAY_VERSION},
    semver::Version,
};

use crate::{
    requires::minimum,
    versions::{Finding, PackFile},
};

pub const RELEASES_DIR: &str = "deploy/lite/releases";
/// The checked-in manifests, for checking packs kept in another repository.
const BUILT_IN: &[(&str, &str)] = &[
    (
        "deploy/lite/releases/0.1.0.json",
        include_str!("../../../deploy/lite/releases/0.1.0.json"),
    ),
    (
        "deploy/lite/releases/0.2.0.json",
        include_str!("../../../deploy/lite/releases/0.2.0.json"),
    ),
];
pub const RELEASE_SCHEMA: &str = "tamma.lite-release.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub schema: String,
    pub gateway: String,
    pub engine: u32,
    /// Every pack version in the build. Lite serves what the flow store has,
    /// whatever is built in.
    pub packs: Vec<ReleasedPack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedPack {
    pub pack_id: String,
    pub version: String,
    pub playbooks: Vec<ReleasedPlaybook>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasedPlaybook {
    pub flow_id: String,
    pub flow_version: String,
    /// As declared, or worked out for versions from before the field.
    pub requires: RequiresDef,
}

impl Release {
    pub fn empty(gateway: &str, engine: u32) -> Self {
        Self {
            schema: RELEASE_SCHEMA.into(),
            gateway: gateway.into(),
            engine,
            packs: Vec::new(),
            note: None,
        }
    }
}

/// `deploy/lite/releases/<gateway>.json`.
pub fn path(gateway: &str) -> String {
    format!("{RELEASES_DIR}/{gateway}.json")
}

fn parse_all(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<Release>, String> {
    files
        .iter()
        .map(|(p, b)| {
            let r: Release = serde_json::from_slice(b).map_err(|e| format!("{p}: {e}"))?;
            if *p != path(&r.gateway) || r.schema != RELEASE_SCHEMA {
                return Err(format!(
                    "{p}: not a {RELEASE_SCHEMA} for this gateway version"
                ));
            }
            Ok(r)
        })
        .collect()
}

/// Every checked-in manifest, plus this build's engine and gateway.
pub fn releases(root: &Path) -> Result<Vec<Release>, String> {
    let mut out = parse_all(&files(root)?)?;
    if !out.iter().any(|r| r.gateway == GATEWAY_VERSION) {
        out.push(Release::empty(GATEWAY_VERSION, ENGINE_VERSION));
    }
    Ok(out)
}

/// The manifests `requires` is checked against: the base's, which cannot
/// change, and this build. A manifest added by hand counts for nothing.
pub fn trusted(base: &BTreeMap<String, Vec<u8>>) -> Result<Vec<Release>, String> {
    let mut out = parse_all(base)?;
    out.retain(|r| r.gateway != GATEWAY_VERSION);
    out.push(Release::empty(GATEWAY_VERSION, ENGINE_VERSION));
    Ok(out)
}

/// [`trusted`], with the manifests built into this program.
pub fn built_in() -> Result<Vec<Release>, String> {
    let files = BUILT_IN.iter();
    trusted(
        &files
            .map(|(p, b)| (p.to_string(), b.as_bytes().to_vec()))
            .collect(),
    )
}

/// The manifest files in the working tree, by repo-relative path.
pub fn files(root: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    crate::files_under(root, RELEASES_DIR, ".json")
}

/// This build's manifest.
pub fn current(packs: &[PackFile], releases: &[Release]) -> Release {
    let mut out = Release::empty(GATEWAY_VERSION, ENGINE_VERSION);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    for f in packs {
        let playbooks = f.doc["workflows"].as_array().into_iter().flatten();
        out.packs.push(ReleasedPack {
            pack_id: text(&f.doc["pack_id"]),
            version: text(&f.doc["version"]),
            playbooks: playbooks
                .map(|w| ReleasedPlaybook {
                    flow_id: text(&w["workflow_id"]),
                    flow_version: text(&w["version"]),
                    requires: serde_json::from_value(w["requires"].clone()).unwrap_or_else(|_| {
                        let (e, g) = minimum(w, releases);
                        RequiresDef::at_least(e, &g)
                    }),
                })
                .collect(),
        });
    }
    out.packs.sort_by(|a, b| {
        (&a.pack_id, Version::parse(&a.version)).cmp(&(&b.pack_id, Version::parse(&b.version)))
    });
    out
}

fn rendered(root: &Path) -> Result<String, String> {
    let r = current(&crate::source_pack_files(root)?, &releases(root)?);
    let mut s = serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?;
    s.push('\n');
    Ok(s)
}

/// Write this build's manifest; returns its path.
pub fn write(root: &Path) -> Result<String, String> {
    let p = path(GATEWAY_VERSION);
    let text = rendered(root)?;
    fs::create_dir_all(root.join(RELEASES_DIR)).map_err(|e| e.to_string())?;
    fs::write(root.join(&p), text).map_err(|e| format!("{p}: {e}"))?;
    Ok(p)
}

/// Whether the checked-in manifest for this gateway version is this build's.
pub fn is_current(root: &Path) -> Result<bool, String> {
    let text = rendered(root)?;
    Ok(fs::read_to_string(root.join(path(GATEWAY_VERSION))).is_ok_and(|t| t == text))
}

/// A released manifest never changes: what it lists is what that gateway
/// version ships, so anything new needs a new gateway version. The only
/// manifest a change may add is this build's, newer than every released one
/// and with no older engine. (The first manifests, with none on the base, are
/// taken as they are.)
pub fn changes(
    base: &BTreeMap<String, Vec<u8>>,
    head: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<Finding>, String> {
    let finding = |code, path: &str, message: &str| Finding {
        code,
        pack: path.to_string(),
        workflow: None,
        message: message.into(),
    };
    const RELEASED: &str = "this gateway version is released; bump the workspace version, then run `tamma-brain-flows release`";
    let mut out = Vec::new();
    for (p, bytes) in base {
        match head.get(p) {
            None => out.push(finding("release-removed", p, RELEASED)),
            Some(h) if h != bytes => out.push(finding("release-mutated", p, RELEASED)),
            Some(_) => {}
        }
    }
    let released = parse_all(base)?;
    let newest = released
        .iter()
        .filter_map(|r| Version::parse(&r.gateway))
        .max();
    let engine = released.iter().map(|r| r.engine).max();
    for p in head.keys().filter(|p| !base.contains_key(*p)) {
        let ok = match &newest {
            None => true,
            Some(n) => {
                *p == path(GATEWAY_VERSION)
                    && Version::parse(GATEWAY_VERSION).is_some_and(|v| v > *n)
                    && engine <= Some(ENGINE_VERSION)
            }
        };
        if !ok {
            out.push(finding(
                "release-unexpected",
                p,
                "only this build's manifest can be added, with a gateway version newer than every released one and no older engine",
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn the_checked_in_manifest_is_this_builds() {
        assert!(
            is_current(&root()).expect("manifest"),
            "run `tamma-brain-flows release`"
        );
        let all = releases(&root()).expect("releases");
        let mine = all
            .iter()
            .find(|r| r.gateway == GATEWAY_VERSION)
            .expect("current");
        assert_eq!(mine.engine, ENGINE_VERSION);
        assert_eq!(
            mine.packs.len(),
            tamma_brain_core::pack::EMBEDDED_PACKS.len()
        );
    }

    #[test]
    fn every_checked_in_manifest_is_built_in() {
        let here = files(&root()).expect("files");
        let built: BTreeMap<_, _> = BUILT_IN
            .iter()
            .map(|(p, b)| (p.to_string(), b.as_bytes().to_vec()))
            .collect();
        assert!(here == built, "add the new manifest to BUILT_IN");
        let engines = built_in().expect("releases");
        assert!(engines.iter().any(|r| r.gateway == "0.1.0"));
        assert!(engines.iter().any(|r| r.gateway == GATEWAY_VERSION));
    }

    fn codes(
        base: &BTreeMap<String, Vec<u8>>,
        head: &BTreeMap<String, Vec<u8>>,
    ) -> Vec<&'static str> {
        let f = changes(base, head).expect("changes");
        f.iter().map(|x| x.code).collect()
    }

    fn manifest(gateway: &str, engine: u32) -> (String, Vec<u8>) {
        let r = Release::empty(gateway, engine);
        (path(gateway), serde_json::to_vec(&r).expect("json"))
    }

    #[test]
    fn a_released_manifest_cannot_change_or_go() {
        let base: BTreeMap<_, _> = [manifest("0.0.1", 1), manifest("0.0.2", 1)].into();
        assert!(codes(&base, &base).is_empty());
        assert!(codes(&BTreeMap::new(), &base).is_empty(), "the first ones");
        let mut head = base.clone();
        let (p, b) = manifest("0.0.1", 9);
        head.insert(p.clone(), b);
        assert_eq!(codes(&base, &head), ["release-mutated"]);
        head.remove(&p);
        assert_eq!(codes(&base, &head), ["release-removed"]);
    }

    #[test]
    fn only_this_builds_manifest_can_be_added() {
        let base: BTreeMap<_, _> = [manifest("0.0.1", 1)].into();
        let with = |base: &BTreeMap<_, _>, m: (String, Vec<u8>)| {
            let mut head = base.clone();
            head.insert(m.0, m.1);
            codes(base, &head)
        };
        assert!(with(&base, manifest(GATEWAY_VERSION, ENGINE_VERSION)).is_empty());
        // Claiming an old gateway had a newer engine would lower the minimum.
        assert_eq!(with(&base, manifest("0.0.2", 99)), ["release-unexpected"]);
        let t = trusted(&base).expect("trusted");
        assert_eq!(
            t.iter().map(|r| r.engine).collect::<Vec<_>>(),
            [1, ENGINE_VERSION]
        );
        // Not newer than what is released, or with an older engine.
        let newer: BTreeMap<_, _> = [manifest("99.0.0", 1)].into();
        let this = || manifest(GATEWAY_VERSION, ENGINE_VERSION);
        assert_eq!(with(&newer, this()), ["release-unexpected"]);
        let ahead: BTreeMap<_, _> = [manifest("0.0.1", 9999)].into();
        assert_eq!(with(&ahead, this()), ["release-unexpected"]);
    }
}
