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
    pack::{verify_bundle_contents, CompiledPack, PackManifest},
    util::b64d,
};
use tamma_brain_lite::packs::check_lite_pack;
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
        (storage::STORAGE_SCHEMA_PATH, storage::export()),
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
    /// Set for a signed Lite bundle: checked as the Lite loader checks it.
    pub bundle: Option<BundleParts>,
}

/// The parts of a signed bundle the loader checks after the signature.
#[derive(Debug, Clone)]
pub struct BundleParts {
    pub manifest: Vec<u8>,
    pub files: BTreeMap<String, Vec<u8>>,
}

impl ShippedPack {
    /// A pack file given by path, outside any bundle.
    pub fn source(origin: impl Into<String>, json: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            json: json.into(),
            bundle: None,
        }
    }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut entries = Vec::new();
    for e in rd {
        entries.push(e.map_err(|e| format!("{}: {e}", dir.display()))?.path());
    }
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

/// Every pack the repository ships: the source packs and the pack inside
/// every Lite bundle.
pub fn shipped_packs(root: &Path) -> Result<Vec<ShippedPack>, String> {
    let mut out = Vec::new();
    let mut files = Vec::new();
    walk(&root.join(SOURCE_PACKS_DIR), &mut files)?;
    for p in files.iter().filter(|p| is_json(p)) {
        let json = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        out.push(ShippedPack::source(rel(root, p), json));
    }
    if out.is_empty() {
        return Err(format!("no pack files under {SOURCE_PACKS_DIR}"));
    }
    let mut bundles = Vec::new();
    walk(&root.join(LITE_BUNDLES_DIR), &mut bundles)?;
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

/// The pack JSON inside a signed bundle file (its signature is not checked).
fn bundle_pack(root: &Path, p: &Path) -> Result<ShippedPack, String> {
    let origin = rel(root, p);
    let bytes = fs::read(p).map_err(|e| format!("{origin}: {e}"))?;
    bundle_pack_bytes(&origin, &bytes)
}

/// The pack JSON inside signed bundle bytes (no signature check).
pub fn bundle_pack_bytes(origin: &str, bytes: &[u8]) -> Result<ShippedPack, String> {
    let err = |m: &str| format!("{origin}: {m}");
    let bundle: PackBundle = serde_json::from_slice(bytes).map_err(|e| err(&e.to_string()))?;
    let manifest_bytes = b64d(&bundle.manifest).ok_or_else(|| err("manifest is not base64url"))?;
    let manifest: PackManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| err(&format!("manifest: {e}")))?;
    let mut files = BTreeMap::new();
    for (path, body) in &bundle.files {
        let raw = b64d(body).ok_or_else(|| err(&format!("{path} is not base64url")))?;
        files.insert(path.clone(), raw);
    }
    let json = files
        .get(&manifest.entry)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .ok_or_else(|| err(&format!("entry {} missing", manifest.entry)))?;
    Ok(ShippedPack {
        origin: format!("{origin}#{}", manifest.entry),
        json,
        bundle: Some(BundleParts {
            manifest: manifest_bytes,
            files,
        }),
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
    let compiled = match &pack.bundle {
        // As the Lite loader checks it (all but the signature), and Lite's
        // own rule that every workflow is protocol v2 only.
        Some(b) => verify_bundle_contents(&b.manifest, &b.files)
            .and_then(|p| check_lite_pack(&p).map(|()| p)),
        None => CompiledPack::compile(&pack.json, &|_| None),
    };
    if let Err(e) = compiled {
        issues.push(Issue {
            code: "compile",
            pointer: String::new(),
            message: e.to_string(),
        });
    }
    issues
}

/// Every source pack file in the working tree, parsed.
pub fn source_pack_files(root: &Path) -> Result<Vec<versions::PackFile>, String> {
    let mut out = Vec::new();
    for p in shipped_packs(root)?
        .into_iter()
        .filter(|p| p.bundle.is_none())
    {
        let doc = serde_json::from_str(&p.json).map_err(|e| format!("{}: {e}", p.origin))?;
        out.push(versions::PackFile {
            origin: p.origin,
            doc,
        });
    }
    Ok(out)
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// Files under `dir` ending in `suffix` at git revision `rev`, by
/// repo-relative path.
pub fn git_files_under(
    root: &Path,
    rev: &str,
    dir: &str,
    suffix: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    // `-z`: without it git quotes unusual names.
    let list = git(root, &["ls-tree", "-rz", "--name-only", rev, "--", dir])?;
    let list = String::from_utf8(list).map_err(|_| format!("{rev}: a name is not UTF-8"))?;
    let mut out = BTreeMap::new();
    for path in list.split_terminator('\0') {
        if path.ends_with(suffix) {
            out.insert(
                path.to_string(),
                // `./`: `root` may be a folder inside the repository.
                git(root, &["show", &format!("{rev}:./{path}")])?,
            );
        }
    }
    Ok(out)
}

/// [`git_files_under`] for the working tree.
pub fn files_under(
    root: &Path,
    dir: &str,
    suffix: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut out = BTreeMap::new();
    let full = root.join(dir);
    if !full.exists() {
        return Ok(out);
    }
    let mut files = Vec::new();
    walk(&full, &mut files)?;
    for p in files {
        let path = rel(root, &p);
        if path.ends_with(suffix) {
            let bytes = fs::read(&p).map_err(|e| format!("{path}: {e}"))?;
            out.insert(path, bytes);
        }
    }
    Ok(out)
}

/// Every pack in a plain folder, `<dir>/<pack id>/<version>.json`, as in
/// Tam-ma/flows' `lite/`. Origins are relative to `dir`. Files next to the
/// pack folders are ignored; anything unexpected inside one is an error, so
/// that a pack cannot be missed. So is a link, which git stores as a link.
pub fn folder_packs(dir: &Path) -> Result<Vec<ShippedPack>, String> {
    let mut out = Vec::new();
    for (id, path, kind) in entries(dir)? {
        if kind.is_symlink() {
            return Err(format!("{id}: is a link"));
        }
        if !kind.is_dir() {
            if id.to_ascii_lowercase().ends_with(".json") {
                return Err(format!("{id}: a pack belongs in <pack id>/<version>.json"));
            }
            continue;
        }
        if id.starts_with('.') {
            continue;
        }
        for (name, path, kind) in entries(&path)? {
            let origin = format!("{id}/{name}");
            if !kind.is_file() || !name.ends_with(".json") {
                return Err(format!("{origin}: not a <version>.json file"));
            }
            let json = fs::read_to_string(&path).map_err(|e| format!("{origin}: {e}"))?;
            out.push(ShippedPack::source(origin, json));
        }
    }
    if out.is_empty() {
        return Err(format!("{}: no pack files", dir.display()));
    }
    Ok(out)
}

/// What is in a real folder, by name.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf, fs::FileType)>, String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    if fs::symlink_metadata(dir).map_err(err)?.is_symlink() {
        return Err(format!("{}: is a link", dir.display()));
    }
    let mut out = Vec::new();
    for e in fs::read_dir(dir).map_err(err)? {
        let e = e.map_err(err)?;
        let name = e.file_name().into_string();
        let name = name.map_err(|n| format!("{n:?}: not a name a pack can have"))?;
        out.push((name, e.path(), e.file_type().map_err(err)?));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// What is wrong with where a pack of such a folder is: a reader finds a
/// version by its path.
pub fn misplaced(origin: &str, doc: &Value) -> Option<String> {
    let text = |k: &str| doc[k].as_str().unwrap_or_default();
    let place = format!("{}/{}.json", text("pack_id"), text("version"));
    (origin != place).then(|| format!("this pack belongs in {place}"))
}

/// The packs of [`folder_packs`], parsed, each where it belongs.
pub fn folder_pack_files(dir: &Path) -> Result<Vec<versions::PackFile>, String> {
    let packs = folder_packs(dir)?.into_iter();
    packs
        .map(|p| {
            let f = parsed(p.origin, p.json.as_bytes())?;
            match misplaced(&f.origin, &f.doc) {
                Some(m) => Err(format!("{}: {m}", f.origin)),
                None => Ok(f),
            }
        })
        .collect()
}

/// The packs of such a folder at git revision `rev` of the repository it is
/// in; none when it had no packs there.
pub fn git_folder_pack_files(dir: &Path, rev: &str) -> Result<Vec<versions::PackFile>, String> {
    let files = git_files_under(dir, rev, ".", ".json")?.into_iter();
    files
        .map(|(path, b)| parsed(format!("{rev}:{path}"), &b))
        .collect()
}

fn parsed(origin: String, bytes: &[u8]) -> Result<versions::PackFile, String> {
    let doc = serde_json::from_slice(bytes).map_err(|e| format!("{origin}: {e}"))?;
    Ok(versions::PackFile { origin, doc })
}

/// Every Lite bundle file at git revision `rev`, by repo-relative path.
pub fn git_bundle_files(root: &Path, rev: &str) -> Result<BTreeMap<String, Vec<u8>>, String> {
    git_files_under(root, rev, LITE_BUNDLES_DIR, "/bundle.json")
}

/// Every Lite bundle file in the working tree, by repo-relative path.
pub fn bundle_files(root: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    files_under(root, LITE_BUNDLES_DIR, "/bundle.json")
}

/// The record of what shipped: the pack inside each bundle of the base
/// revision, by `pack_id@version`. Bundles new on the head are not a record
/// (they are checked against the source like any new version).
pub fn shipped_record(
    base_bundles: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Value>, String> {
    let mut out = BTreeMap::new();
    for (path, bytes) in base_bundles {
        let p = bundle_pack_bytes(path, bytes)?;
        let v: Value = serde_json::from_str(&p.json).map_err(|e| format!("{path}: {e}"))?;
        let tag = format!(
            "{}@{}",
            v["pack_id"].as_str().unwrap_or_default(),
            v["version"].as_str().unwrap_or_default()
        );
        out.insert(tag, v);
    }
    Ok(out)
}

/// A shipped bundle is immutable: every bundle of the base must be on the
/// head byte for byte.
pub fn bundle_changes(
    base: &BTreeMap<String, Vec<u8>>,
    head: &BTreeMap<String, Vec<u8>>,
) -> Vec<versions::Finding> {
    let mut out = Vec::new();
    for (path, bytes) in base {
        let (code, message) = match head.get(path) {
            None => ("bundle-removed", "a shipped bundle was removed"),
            Some(h) if h != bytes => ("bundle-mutated", "a shipped bundle was changed"),
            Some(_) => continue,
        };
        out.push(versions::Finding {
            code,
            pack: path.clone(),
            workflow: None,
            message: format!("{message}; publish a change as a new version"),
        });
    }
    out
}

/// Every source pack file at git revision `rev` of the repository at `root`.
pub fn git_pack_files(root: &Path, rev: &str) -> Result<Vec<versions::PackFile>, String> {
    let list = git(
        root,
        &["ls-tree", "-r", "--name-only", rev, "--", SOURCE_PACKS_DIR],
    )?;
    let mut out = Vec::new();
    for path in String::from_utf8_lossy(&list).lines() {
        if !path.ends_with(".json") {
            continue;
        }
        let body = git(root, &["show", &format!("{rev}:{path}")])?;
        let doc = serde_json::from_slice(&body).map_err(|e| format!("{rev}:{path}: {e}"))?;
        out.push(versions::PackFile {
            origin: format!("{rev}:{path}"),
            doc,
        });
    }
    Ok(out)
}

/// Bundles whose pack is not byte-for-byte a source pack of the same
/// version: a shipped version must have exactly one content.
pub fn bundle_source_mismatches(packs: &[ShippedPack]) -> Vec<(String, String)> {
    let tag = |json: &str| -> Option<String> {
        let v: Value = serde_json::from_str(json).ok()?;
        Some(format!(
            "{}@{}",
            v["pack_id"].as_str()?,
            v["version"].as_str()?
        ))
    };
    let sources: Vec<(Option<String>, &str)> = packs
        .iter()
        .filter(|p| p.bundle.is_none())
        .map(|p| (tag(&p.json), p.json.as_str()))
        .collect();
    packs
        .iter()
        .filter(|p| p.bundle.is_some())
        .filter_map(|b| {
            let t = tag(&b.json)?;
            let same = sources
                .iter()
                .any(|(st, json)| st.as_deref() == Some(t.as_str()) && *json == b.json);
            (!same).then(|| {
                (
                    b.origin.clone(),
                    format!("no source pack under {SOURCE_PACKS_DIR} is byte-for-byte {t}"),
                )
            })
        })
        .collect()
}

pub mod release;
pub mod requires;
pub mod run;
pub mod storage;
pub mod store;
pub mod versions;

#[cfg(test)]
mod tests;
