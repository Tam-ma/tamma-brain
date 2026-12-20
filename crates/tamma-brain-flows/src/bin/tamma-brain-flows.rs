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
//! tamma-brain-flows validate --packs <dir> [--json]
//!     The same for every pack in a folder `<dir>/<pack id>/<version>.json`,
//!     such as `lite/` in Tam-ma/flows, and that each is where it belongs.
//! tamma-brain-flows versions --base <git rev> [--json] [--root <dir>]
//!     Check the version rules against a base revision: published versions
//!     unchanged, semver, required bumps, changelogs, spawn ranges, requires,
//!     and released gateway manifests unchanged.
//! tamma-brain-flows versions --packs <dir> --base <git rev> [--first] [--json]
//!     The version rules for such a folder, against a revision of the
//!     repository it is in. The gateway releases are those built in.
//!     --first: the base has no packs there yet.
//! tamma-brain-flows release [--check] [--root <dir>]
//!     Write deploy/lite/releases/<gateway version>.json: the engine, packs
//!     and playbooks this gateway version ships. --check only compares.
//! tamma-brain-flows storage --base <git rev> [--root <dir>]
//!     Check the seat storage schema only adds to the base revision's.
//! tamma-brain-flows rollback --pack <id> --to <version> --note <text> [--write] [--root <dir> | --packs <dir>]
//!     Republish an old version's content as a new version (printed, or
//!     written to packs/<id>/pack-<new>.json, or <dir>/<id>/<new>.json,
//!     with --write).
//! tamma-brain-flows store <dir> [--channel <name>] [--keys <keys.json>] [--list]
//!     Check a flow store folder (`<dir>/production/index.json` and the files it
//!     lists) exactly as the Lite Worker reads it, with the keys the Worker
//!     trusts. Prints one JSON object: what new runs will start on.
//! tamma-brain-flows run dry-run|sandbox|replay ...
//!     Run a playbook on a local Lite gateway in workerd (docs/FLOW-RUNNER.md).
//! ```

use std::{path::PathBuf, process::ExitCode};

use tamma_brain_flows::{
    bundle_changes, bundle_files, bundle_source_mismatches, export, folder_pack_files,
    folder_packs, git_bundle_files, git_files_under, git_folder_pack_files, git_pack_files,
    misplaced, release, requires, run, shipped_packs, shipped_record, source_pack_files,
    stale_exports, storage, store, validate, versions, ShippedPack, SOURCE_PACKS_DIR,
};

const USAGE: &str = "usage:
  tamma-brain-flows export [--check] [--root <dir>]
  tamma-brain-flows validate [--json] [--root <dir>] [<pack.json>...]
  tamma-brain-flows validate --packs <dir> [--json]
  tamma-brain-flows versions --base <git rev> [--json] [--root <dir> | --packs <dir> [--first]]
  tamma-brain-flows rollback --pack <id> --to <version> --note <text> [--write] [--root <dir> | --packs <dir>]
  tamma-brain-flows release [--check] [--root <dir>]
  tamma-brain-flows storage --base <git rev> [--root <dir>]
  tamma-brain-flows store <dir> [--channel <name>] [--keys <keys.json>] [--list]
  tamma-brain-flows run dry-run|sandbox|replay ... (see `tamma-brain-flows run`)";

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
    channel: Option<String>,
    keys: Option<PathBuf>,
    list: bool,
    packs: Option<PathBuf>,
    first: bool,
    root_given: bool,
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
            "--root" => {
                a.root = PathBuf::from(it.next()?);
                a.root_given = true;
            }
            "--base" => a.base = Some(it.next()?),
            "--pack" => a.pack = Some(it.next()?),
            "--to" => a.to = Some(it.next()?),
            "--note" => a.note = Some(it.next()?),
            "--channel" => a.channel = Some(it.next()?),
            "--keys" => a.keys = Some(PathBuf::from(it.next()?)),
            "--list" => a.list = true,
            "--packs" if a.packs.is_none() => a.packs = Some(PathBuf::from(it.next()?)),
            "--first" => a.first = true,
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
    if cmd == "run" {
        return ExitCode::from(run::cli::main(&args.collect::<Vec<_>>()));
    }
    let Some(a) = parse(args) else {
        return usage();
    };
    let takes_packs = matches!(cmd.as_str(), "validate" | "versions" | "rollback");
    if a.packs.is_some() && (!takes_packs || a.root_given || !a.files.is_empty()) {
        return usage();
    }
    if a.first && (cmd != "versions" || a.packs.is_none()) {
        return usage();
    }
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
        "release" => release_cmd(&a),
        "storage" => storage_cmd(&a),
        "store" => store_cmd(&a),
        _ => usage(),
    }
}

fn validate_cmd(a: &Args) -> ExitCode {
    let all = a.files.is_empty() && a.packs.is_none();
    let packs = if let Some(dir) = &a.packs {
        match folder_packs(dir) {
            Ok(p) => p,
            Err(e) => return fail(e),
        }
    } else if all {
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
        if let (Some(_), Ok(doc)) = (&a.packs, serde_json::from_str(&p.json)) {
            if let (Some(msg), Some(arr)) = (misplaced(&p.origin, &doc), issues.as_array_mut()) {
                arr.push(serde_json::json!({"code": "path", "message": msg}));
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
    if let Some(dir) = &a.packs {
        let check = || -> Result<_, String> {
            let old = git_folder_pack_files(dir, base)?;
            // A folder that was renamed would lose its whole history.
            if old.is_empty() != a.first {
                return Err(if a.first {
                    format!("--first: {base} already has packs in this folder")
                } else {
                    format!(
                        "{base} has no packs in this folder; if they are its first, add --first"
                    )
                });
            }
            let head = folder_pack_files(dir)?;
            let mut findings = versions::check(&old, &head, &Default::default());
            findings.extend(requires::check(&old, &head, &release::built_in()?));
            Ok((findings, head.len()))
        };
        return match check() {
            Ok((findings, n)) => report_findings(a, base, &findings, n),
            Err(e) => fail(e),
        };
    }
    let base_files = match git_pack_files(&a.root, base) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let head = match source_pack_files(&a.root) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    // The pack inside each bundle the base shipped is the record of what was
    // published; those bundles stay byte for byte.
    let (base_bundles, head_bundles) =
        match (git_bundle_files(&a.root, base), bundle_files(&a.root)) {
            (Ok(b), Ok(h)) => (b, h),
            (Err(e), _) | (_, Err(e)) => return fail(e),
        };
    let shipped = match shipped_record(&base_bundles) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let mut findings = bundle_changes(&base_bundles, &head_bundles);
    findings.extend(versions::check(&base_files, &head, &shipped));
    let released = git_files_under(&a.root, base, release::RELEASES_DIR, ".json").and_then(|b| {
        let changes = release::changes(&b, &release::files(&a.root)?)?;
        Ok((changes, release::trusted(&b)?))
    });
    match released {
        Ok((changes, trusted)) => {
            findings.extend(changes);
            findings.extend(requires::check(&base_files, &head, &trusted));
        }
        Err(e) => return fail(e),
    }
    report_findings(a, base, &findings, head.len())
}

fn report_findings(a: &Args, base: &str, findings: &[versions::Finding], packs: usize) -> ExitCode {
    if a.json {
        println!("{}", serde_json::to_string(findings).unwrap_or_default());
    } else if findings.is_empty() {
        println!("version rules hold for {packs} pack versions against {base}");
    } else {
        for f in findings {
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
    let (head, releases) = match &a.packs {
        Some(dir) => (folder_pack_files(dir), release::built_in()),
        None => (source_pack_files(&a.root), release::releases(&a.root)),
    };
    let head = match head {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let releases = match releases {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let doc = match versions::rollback(&head, pack, to, note, &releases) {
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
    let path = match &a.packs {
        Some(dir) => dir.join(pack).join(format!("{version}.json")),
        None => a
            .root
            .join(SOURCE_PACKS_DIR)
            .join(pack)
            .join(format!("pack-{version}.json")),
    };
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

fn release_cmd(a: &Args) -> ExitCode {
    if !a.check {
        return match release::write(&a.root) {
            Ok(p) => {
                println!("wrote {p}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        };
    }
    match release::is_current(&a.root) {
        Ok(true) => {
            println!("the release manifest is up to date");
            ExitCode::SUCCESS
        }
        Ok(false) => fail(
            "the manifest for this gateway version is stale: run `cargo run -p tamma-brain-flows -- release` (and bump the workspace version first if this one is already on main)",
        ),
        Err(e) => fail(e),
    }
}

fn store_cmd(a: &Args) -> ExitCode {
    let [dir] = &a.files[..] else {
        return usage();
    };
    let channel = a.channel.as_deref().unwrap_or("production");
    let keys = match &a.keys {
        None => Ok(store::worker_keys().to_string()),
        Some(f) => std::fs::read_to_string(f)
            .map_err(|e| e.to_string())
            .and_then(|s| store::keys_from_file(&s))
            .map_err(|e| format!("{}: {e}", f.display())),
    };
    let keys = match keys {
        Ok(k) => k,
        Err(e) => return fail(e),
    };
    if a.list {
        return match store::list(dir, channel, &keys) {
            Ok(paths) => {
                paths.iter().for_each(|p| println!("{p}"));
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        };
    }
    match store::check(dir, channel, &keys) {
        Ok(c) => {
            println!("{}", serde_json::to_string(&c).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn storage_cmd(a: &Args) -> ExitCode {
    let Some(base) = &a.base else {
        return usage();
    };
    let path = storage::STORAGE_SCHEMA_PATH;
    let check = || -> Result<Vec<String>, String> {
        let old = git_files_under(&a.root, base, path, "")?;
        let new = storage::statements(storage::export().as_bytes())?;
        // A base from before the schema was exported has nothing to compare.
        match old.get(path) {
            Some(b) => Ok(storage::not_additive(&storage::statements(b)?, &new)),
            None => Ok(Vec::new()),
        }
    };
    match check() {
        Ok(bad) if bad.is_empty() => {
            println!("storage only adds to {base}");
            ExitCode::SUCCESS
        }
        Ok(bad) => {
            for b in bad {
                println!("FAIL  {b}");
            }
            ExitCode::FAILURE
        }
        Err(e) => fail(e),
    }
}
