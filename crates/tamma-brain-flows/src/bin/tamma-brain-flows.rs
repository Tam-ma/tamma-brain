//! `tamma-brain-flows`: Lite playbook tooling.
//!
//! ```text
//! tamma-brain-flows export [--check] [--root <dir>]
//!     Write schemas/flows/v1/lite-pack.schema.json and lite-catalog.json.
//!     --check writes nothing and fails when either is stale.
//! tamma-brain-flows validate [--json] [--root <dir>] [<pack.json>...]
//!     Validate packs against the schema and the compiler. With no files,
//!     every shipped pack (source packs and Lite bundles), and checks each
//!     bundle is byte-for-byte a source pack.
//! tamma-brain-flows versions --base <git rev> [--json] [--root <dir>]
//!     Check the version rules against a base revision: published versions
//!     unchanged, semver, required bumps, changelogs, spawn ranges.
//! tamma-brain-flows rollback --pack <id> --to <version> --note <text> [--write] [--root <dir>]
//!     Republish an old version's content as a new version (printed, or
//!     written to packs/<id>/pack-<new>.json with --write).
//! ```

use std::{path::PathBuf, process::ExitCode};

use tamma_brain_flows::{
    bundle_source_mismatches, export, git_pack_files, shipped_packs, source_pack_files,
    stale_exports, validate, versions, ShippedPack, SOURCE_PACKS_DIR,
};

const USAGE: &str = "usage:
  tamma-brain-flows export [--check] [--root <dir>]
  tamma-brain-flows validate [--json] [--root <dir>] [<pack.json>...]
  tamma-brain-flows versions --base <git rev> [--json] [--root <dir>]
  tamma-brain-flows rollback --pack <id> --to <version> --note <text> [--write] [--root <dir>]";

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

#[derive(Default)]
struct Args {
    root: PathBuf,
    check: bool,
    json: bool,
    write: bool,
    base: Option<String>,
    pack: Option<String>,
    to: Option<String>,
    note: Option<String>,
    files: Vec<PathBuf>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Option<Args> {
    let mut a = Args {
        root: PathBuf::from("."),
        ..Default::default()
    };
    while let Some(x) = it.next() {
        match x.as_str() {
            "--check" => a.check = true,
            "--json" => a.json = true,
            "--write" => a.write = true,
            "--root" => a.root = PathBuf::from(it.next()?),
            "--base" => a.base = Some(it.next()?),
            "--pack" => a.pack = Some(it.next()?),
            "--to" => a.to = Some(it.next()?),
            "--note" => a.note = Some(it.next()?),
            s if s.starts_with("--") => return None,
            _ => a.files.push(PathBuf::from(x)),
        }
    }
    Some(a)
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("{e}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        return usage();
    };
    let Some(a) = parse(args) else {
        return usage();
    };
    match cmd.as_str() {
        "export" if a.check => {
            let stale = stale_exports(&a.root);
            if stale.is_empty() {
                println!("flow schema and catalog are up to date");
                ExitCode::SUCCESS
            } else {
                for s in stale {
                    eprintln!("stale: {s} (run `cargo run -p tamma-brain-flows -- export`)");
                }
                ExitCode::FAILURE
            }
        }
        "export" => match export(&a.root) {
            Ok(paths) => {
                for p in paths {
                    println!("wrote {}", p.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "validate" => validate_cmd(&a),
        "versions" => versions_cmd(&a),
        "rollback" => rollback_cmd(&a),
        _ => usage(),
    }
}

fn validate_cmd(a: &Args) -> ExitCode {
    let all = a.files.is_empty();
    let packs = if all {
        match shipped_packs(&a.root) {
            Ok(p) => p,
            Err(e) => return fail(e),
        }
    } else {
        let mut v = Vec::new();
        for f in &a.files {
            match std::fs::read_to_string(f) {
                Ok(text) => v.push(ShippedPack::source(f.display().to_string(), text)),
                Err(e) => return fail(format!("{}: {e}", f.display())),
            }
        }
        v
    };
    let mismatches = if all {
        bundle_source_mismatches(&packs)
    } else {
        Vec::new()
    };
    let mut failed = !mismatches.is_empty();
    let mut report = Vec::new();
    for p in &packs {
        let mut issues = serde_json::to_value(validate(p)).unwrap_or_default();
        for (_, msg) in mismatches.iter().filter(|(o, _)| *o == p.origin) {
            if let Some(arr) = issues.as_array_mut() {
                arr.push(serde_json::json!({"code": "bundle-source", "message": msg}));
            }
        }
        let list = issues.as_array().cloned().unwrap_or_default();
        failed |= !list.is_empty();
        if a.json {
            report.push(serde_json::json!({"origin": p.origin, "issues": list}));
        } else if list.is_empty() {
            println!("ok    {}", p.origin);
        } else {
            for i in list {
                println!(
                    "FAIL  {} [{}] {} {}",
                    p.origin,
                    i["code"].as_str().unwrap_or(""),
                    i["pointer"].as_str().unwrap_or(""),
                    i["message"].as_str().unwrap_or("")
                );
            }
        }
    }
    if a.json {
        println!("{}", serde_json::Value::Array(report));
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn versions_cmd(a: &Args) -> ExitCode {
    let Some(base) = &a.base else {
        return usage();
    };
    let base_files = match git_pack_files(&a.root, base) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let head = match source_pack_files(&a.root) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    // The pack inside each signed bundle is the record of what shipped.
    let mut shipped = std::collections::BTreeMap::new();
    match shipped_packs(&a.root) {
        Ok(packs) => {
            for p in packs.iter().filter(|p| p.bundle.is_some()) {
                match serde_json::from_str::<serde_json::Value>(&p.json) {
                    Ok(v) => {
                        let tag = format!(
                            "{}@{}",
                            v["pack_id"].as_str().unwrap_or_default(),
                            v["version"].as_str().unwrap_or_default()
                        );
                        shipped.insert(tag, v);
                    }
                    Err(e) => return fail(format!("{}: {e}", p.origin)),
                }
            }
        }
        Err(e) => return fail(e),
    }
    let findings = versions::check(&base_files, &head, &shipped);
    if a.json {
        println!("{}", serde_json::to_string(&findings).unwrap_or_default());
    } else if findings.is_empty() {
        println!(
            "version rules hold for {} pack versions against {base}",
            head.len()
        );
    } else {
        for f in &findings {
            println!(
                "FAIL  {}{} [{}] {}",
                f.pack,
                f.workflow
                    .as_deref()
                    .map(|w| format!(" {w}"))
                    .unwrap_or_default(),
                f.code,
                f.message
            );
        }
    }
    if findings.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn rollback_cmd(a: &Args) -> ExitCode {
    let (Some(pack), Some(to), Some(note)) = (&a.pack, &a.to, &a.note) else {
        return usage();
    };
    let head = match source_pack_files(&a.root) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let doc = match versions::rollback(&head, pack, to, note) {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&doc).unwrap_or_default()
    );
    if !a.write {
        print!("{text}");
        return ExitCode::SUCCESS;
    }
    let version = doc["version"].as_str().unwrap_or_default();
    let path = a
        .root
        .join(SOURCE_PACKS_DIR)
        .join(pack)
        .join(format!("pack-{version}.json"));
    if path.exists() {
        return fail(format!("{} already exists", path.display()));
    }
    match std::fs::write(&path, text) {
        Ok(()) => {
            println!("wrote {} ({pack}@{version})", path.display());
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("{}: {e}", path.display())),
    }
}
