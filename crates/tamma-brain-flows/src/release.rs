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
pub const RELEASE_SCHEMA: &str = "tamma.lite-release.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub schema: String,
    pub gateway: String,
    pub engine: u32,
    /// Every pack version in the build. What Lite serves of them is the
    /// signed channel (`channels/lite.json`).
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
/// version ships, so anything new needs a new gateway version.
pub fn changes(base: &BTreeMap<String, Vec<u8>>, head: &BTreeMap<String, Vec<u8>>) -> Vec<Finding> {
    base.iter()
        .filter_map(|(path, bytes)| {
            let code = match head.get(path) {
                None => "release-removed",
                Some(h) if h != bytes => "release-mutated",
                Some(_) => return None,
            };
            Some(Finding {
                code,
                pack: path.clone(),
                workflow: None,
                message: "this gateway version is released; bump the workspace version, then run `tamma-brain-flows release`".into(),
            })
        })
        .collect()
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
    fn a_released_manifest_cannot_change_or_go() {
        let base = files(&root()).expect("files");
        assert!(!base.is_empty());
        assert!(changes(&base, &base).is_empty());
        let mut head = base.clone();
        head.insert(path("99.0.0"), b"{}".to_vec());
        assert!(changes(&base, &head).is_empty(), "a new release is fine");
        let (p, b) = base.iter().next().expect("one");
        head.insert(p.clone(), [b.as_slice(), b" "].concat());
        assert_eq!(changes(&base, &head)[0].code, "release-mutated");
        head.remove(p);
        assert_eq!(changes(&base, &head)[0].code, "release-removed");
    }
}
