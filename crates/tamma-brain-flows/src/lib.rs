//! Tooling for Lite playbooks: export the pack JSON Schema and the flow
//! catalog, find every shipped pack, and validate packs against both the
//! schema and the compiler.
//!
//! The flow editor (Tam-ma/flow-editor) reads the exported files from a
//! checkout; CI runs `tamma-brain-flows export --check` and
//! `tamma-brain-flows validate` so neither can go stale.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::Value;
use tamma_brain_core::{
    catalog::{self, CATALOG_PATH, PACK_SCHEMA_PATH},
    pack::{CompiledPack, PackManifest},
    util::b64d,
};
use tamma_brain_protocol::admin::PackBundle;

/// Source packs, one file per published `pack_id@version`.
pub const SOURCE_PACKS_DIR: &str = "crates/tamma-brain-core/packs";
/// Signed bundles the Lite channel serves.
pub const LITE_BUNDLES_DIR: &str = "deploy/lite/r2/packs";

/// The generated files, as `(repo-relative path, contents)`.
pub fn exported_files() -> Vec<(&'static str, String)> {
    vec![
        (PACK_SCHEMA_PATH, catalog::render(&catalog::pack_schema())),
        (CATALOG_PATH, catalog::render(&catalog::catalog())),
    ]
}

/// Write the generated files under `root`.
pub fn export(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::new();
    for (rel, body) in exported_files() {
        let p = root.join(rel);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        fs::write(&p, body).map_err(|e| format!("{}: {e}", p.display()))?;
        written.push(p);
    }
    Ok(written)
}

/// Paths of generated files that are missing or differ from what this build
/// would write.
pub fn stale_exports(root: &Path) -> Vec<&'static str> {
    exported_files()
        .into_iter()
        .filter(|(rel, body)| fs::read_to_string(root.join(rel)).ok().as_deref() != Some(body))
        .map(|(rel, _)| rel)
        .collect()
}

/// One pack document found in the repository.
#[derive(Debug, Clone)]
pub struct ShippedPack {
    /// Repo-relative path (for a bundle: `<bundle path>#<entry file>`).
    pub origin: String,
    /// The pack JSON text.
    pub json: String,
    /// Other files of a bundle (`template_file` targets), by path.
    pub files: BTreeMap<String, String>,
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Every pack the repository ships: the source packs and the pack inside
/// every Lite bundle.
pub fn shipped_packs(root: &Path) -> Result<Vec<ShippedPack>, String> {
    let mut out = Vec::new();
    let mut files = Vec::new();
    walk(&root.join(SOURCE_PACKS_DIR), &mut files);
    for p in files.iter().filter(|p| is_json(p)) {
        let json = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        out.push(ShippedPack {
            origin: rel(root, p),
            json,
            files: BTreeMap::new(),
        });
    }
    let mut bundles = Vec::new();
    walk(&root.join(LITE_BUNDLES_DIR), &mut bundles);
    for p in bundles
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "bundle.json"))
    {
        out.push(bundle_pack(root, p)?);
    }
    Ok(out)
}

fn is_json(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "json")
}

/// The pack JSON inside a signed bundle file (signature is checked by
/// `tamma-brain-lite-tool check`, not here).
fn bundle_pack(root: &Path, p: &Path) -> Result<ShippedPack, String> {
    let origin = rel(root, p);
    let err = |m: &str| format!("{origin}: {m}");
    let bytes = fs::read(p).map_err(|e| err(&e.to_string()))?;
    let bundle: PackBundle = serde_json::from_slice(&bytes).map_err(|e| err(&e.to_string()))?;
    let manifest = b64d(&bundle.manifest).ok_or_else(|| err("manifest is not base64url"))?;
    let manifest: PackManifest =
        serde_json::from_slice(&manifest).map_err(|e| err(&format!("manifest: {e}")))?;
    let mut files = BTreeMap::new();
    for (path, body) in &bundle.files {
        let raw = b64d(body).ok_or_else(|| err(&format!("{path} is not base64url")))?;
        let text = String::from_utf8(raw).map_err(|_| err(&format!("{path} is not UTF-8")))?;
        files.insert(path.clone(), text);
    }
    let json = files
        .remove(&manifest.entry)
        .ok_or_else(|| err(&format!("entry {} missing", manifest.entry)))?;
    Ok(ShippedPack {
        origin: format!("{origin}#{}", manifest.entry),
        json,
        files,
    })
}

/// One problem with a pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    /// `parse`, `schema` or `compile`.
    pub code: &'static str,
    /// JSON pointer into the pack, when known.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pointer: String,
    pub message: String,
}

/// Validate one pack against the exported schema and the compiler.
pub fn validate(pack: &ShippedPack) -> Vec<Issue> {
    let mut issues = Vec::new();
    let value: Value = match serde_json::from_str(&pack.json) {
        Ok(v) => v,
        Err(e) => {
            return vec![Issue {
                code: "parse",
                pointer: String::new(),
                message: e.to_string(),
            }]
        }
    };
    let schema = serde_json::to_value(catalog::pack_schema()).unwrap_or(Value::Null);
    match jsonschema::validator_for(&schema) {
        Ok(v) => {
            for e in v.iter_errors(&value) {
                issues.push(Issue {
                    code: "schema",
                    pointer: e.instance_path.to_string(),
                    message: e.to_string(),
                });
            }
        }
        Err(e) => issues.push(Issue {
            code: "schema",
            pointer: String::new(),
            message: format!("the pack schema does not compile: {e}"),
        }),
    }
    if let Err(e) = CompiledPack::compile(&pack.json, &|f| pack.files.get(f).cloned()) {
        issues.push(Issue {
            code: "compile",
            pointer: String::new(),
            message: e.to_string(),
        });
    }
    issues
}

#[cfg(test)]
mod tests;
