//! Tooling for Lite playbooks: export the pack JSON Schema and the flow
//! catalog, and check packs, which live in Tam-ma/flows, against the schema, the
//! compiler and the version rules.
//!
//! The flow editor (Tam-ma/flow-editor) reads the exported files from a
//! checkout; CI runs `tamma-brain-flows export --check` so that they cannot go
//! stale.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::Value;
use tamma_brain_core::{
    catalog::{self, CATALOG_PATH, PACK_SCHEMA_PATH},
    pack::CompiledPack,
};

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

/// The text of one pack, and where it came from.
#[derive(Debug, Clone)]
pub struct PackText {
    pub origin: String,
    pub json: String,
}

impl PackText {
    pub fn new(origin: impl Into<String>, json: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            json: json.into(),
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
pub fn validate(pack: &PackText) -> Vec<Issue> {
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
    if let Err(e) = CompiledPack::compile(&pack.json, &|_| None) {
        issues.push(Issue {
            code: "compile",
            pointer: String::new(),
            message: e.to_string(),
        });
    }
    issues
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
pub fn folder_packs(dir: &Path) -> Result<Vec<PackText>, String> {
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
            if kind.is_file() && from_file_manager(&name) {
                continue;
            }
            let origin = format!("{id}/{name}");
            if !kind.is_file() || !name.ends_with(".json") {
                return Err(format!("{origin}: not a <version>.json file"));
            }
            let json = fs::read_to_string(&path).map_err(|e| format!("{origin}: {e}"))?;
            out.push(PackText::new(origin, json));
        }
    }
    if out.is_empty() {
        return Err(format!("{}: no pack files", dir.display()));
    }
    Ok(out)
}

/// What Finder and Explorer leave in any folder that was opened.
fn from_file_manager(name: &str) -> bool {
    name.starts_with("._")
        || [".DS_Store", "Thumbs.db", "desktop.ini"]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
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
    let name = |p: &str| p.rsplit('/').next().unwrap_or_default().to_string();
    files
        .filter(|(path, _)| !from_file_manager(&name(path)))
        .map(|(path, b)| parsed(format!("{rev}:{path}"), &b))
        .collect()
}

fn parsed(origin: String, bytes: &[u8]) -> Result<versions::PackFile, String> {
    let doc = serde_json::from_slice(bytes).map_err(|e| format!("{origin}: {e}"))?;
    Ok(versions::PackFile { origin, doc })
}

pub mod release;
pub mod requires;
pub mod run;
pub mod storage;
pub mod store;
pub mod versions;

#[cfg(test)]
mod tests;
