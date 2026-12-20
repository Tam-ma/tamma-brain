//! `tamma-brain-flows`: Lite playbook tooling.
//!
//! ```text
//! tamma-brain-flows export [--check] [--root <dir>]
//!     Write schemas/flows/v1/lite-pack.schema.json and lite-catalog.json.
//!     --check writes nothing and fails when either is stale.
//! tamma-brain-flows validate [--json] <pack.json>...
//!     Validate packs against the schema and the compiler.
//! tamma-brain-flows validate --packs <dir> [--json]
//!     The same for every pack in a folder `<dir>/<pack id>/<version>.json`,
//!     such as `lite/` in Tam-ma/flows, and that each is where it belongs.
//! tamma-brain-flows versions --packs <dir> --base <git rev> [--first] [--json]
//!     Check such a folder against a revision of the repository it is in:
//!     published versions unchanged, semver, required bumps, changelogs,
//!     spawn ranges and requires. --first: the base has no packs there yet.
//! tamma-brain-flows release [--check [--base <git rev>]] [--root <dir>]
//!     Write deploy/lite/releases/<gateway version>.json: the engine of this
//!     gateway version. --check only compares, and with a base also checks
//!     that the released ones are unchanged.
//! tamma-brain-flows storage --base <git rev> [--root <dir>]
//!     Check the seat storage schema only adds to the base revision's.
//! tamma-brain-flows rollback --packs <dir> --pack <id> --to <version> --note <text> [--write]
//!     Republish an old version's content as a new version: printed, or
//!     written to <dir>/<id>/<new>.json with --write.
//! tamma-brain-flows store <dir> [--channel <name>] [--keys <keys.json>] [--list]
//!     Check a flow store folder (`<dir>/production/index.json` and the files it
//!     lists) exactly as the Lite Worker reads it, with the keys the Worker
//!     trusts. Prints one JSON object: what new runs will start on.
//! tamma-brain-flows run dry-run|sandbox|replay ...
//!     Run a playbook on a local Lite gateway in workerd (docs/FLOW-RUNNER.md).
//! ```

use std::{path::PathBuf, process::ExitCode};

use tamma_brain_flows::{
    export, folder_pack_files, folder_packs, git_files_under, git_folder_pack_files, misplaced,
    release, requires, run, stale_exports, storage, store, validate, versions, PackText,
};

const USAGE: &str = "usage:
  tamma-brain-flows export [--check] [--root <dir>]
  tamma-brain-flows validate [--json] <pack.json>...
  tamma-brain-flows validate [--json] --packs <dir>
  tamma-brain-flows versions --packs <dir> --base <git rev> [--first] [--json]
  tamma-brain-flows rollback --packs <dir> --pack <id> --to <version> --note <text> [--write]
  tamma-brain-flows release [--check [--base <git rev>]] [--root <dir>]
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
    files: Vec<PathBuf>,
    given: Vec<String>,
}

/// The flags each command uses. Any other is a mistake, not ignored.
fn flags(cmd: &str) -> Option<&'static [&'static str]> {
    Some(match cmd {
        "export" => &["--check", "--root"],
        "validate" => &["--json", "--packs"],
        "versions" => &["--packs", "--base", "--first", "--json"],
        "rollback" => &["--packs", "--pack", "--to", "--note", "--write"],
        "release" => &["--check", "--base", "--root"],
        "storage" => &["--base", "--root"],
        "store" => &["--channel", "--keys", "--list"],
        _ => return None,
    })
}

fn parse(mut it: impl Iterator<Item = String>) -> Option<Args> {
    let mut a = Args {
        root: PathBuf::from("."),
        ..Default::default()
    };
    while let Some(x) = it.next() {
        if x.starts_with("--") {
            if a.given.contains(&x) {
                return None;
            }
            a.given.push(x.clone());
        }
        match x.as_str() {
            "--check" => a.check = true,
            "--json" => a.json = true,
            "--write" => a.write = true,
            "--root" => a.root = PathBuf::from(it.next()?),
            "--base" => a.base = Some(it.next()?),
            "--pack" => a.pack = Some(it.next()?),
            "--to" => a.to = Some(it.next()?),
            "--note" => a.note = Some(it.next()?),
            "--channel" => a.channel = Some(it.next()?),
            "--keys" => a.keys = Some(PathBuf::from(it.next()?)),
            "--list" => a.list = true,
            "--packs" => a.packs = Some(PathBuf::from(it.next()?)),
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
    let Some(used) = flags(&cmd) else {
        return usage();
    };
    let files_fit = match cmd.as_str() {
        // Files or a folder of packs, not both.
        "validate" => a.files.is_empty() == a.packs.is_some(),
        "versions" | "rollback" => a.files.is_empty() && a.packs.is_some(),
        "store" => a.files.len() == 1,
        _ => a.files.is_empty(),
    };
    if !files_fit || a.given.iter().any(|f| !used.contains(&f.as_str())) {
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
    let packs = if let Some(dir) = &a.packs {
        match folder_packs(dir) {
            Ok(p) => p,
            Err(e) => return fail(e),
        }
    } else {
        let mut v = Vec::new();
        for f in &a.files {
            match std::fs::read_to_string(f) {
                Ok(text) => v.push(PackText::new(f.display().to_string(), text)),
                Err(e) => return fail(format!("{}: {e}", f.display())),
            }
        }
        v
    };
    let mut failed = false;
    let mut report = Vec::new();
    for p in &packs {
        let mut issues = serde_json::to_value(validate(p)).unwrap_or_default();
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
    let (Some(dir), Some(base)) = (&a.packs, &a.base) else {
        return usage();
    };
    let check = || -> Result<_, String> {
        let old = git_folder_pack_files(dir, base)?;
        // A folder that was renamed would lose its whole history.
        if old.is_empty() != a.first {
            return Err(if a.first {
                format!("--first: {base} already has packs in this folder")
            } else {
                format!("{base} has no packs in this folder; if they are its first, add --first")
            });
        }
        let head = folder_pack_files(dir)?;
        let mut findings = versions::check(&old, &head);
        findings.extend(requires::check(&old, &head, &release::built_in()?));
        Ok((findings, head.len()))
    };
    let (findings, n) = match check() {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    if findings.is_empty() && !a.json {
        println!("version rules hold for {n} pack versions against {base}");
    }
    report_findings(a.json, &findings)
}

fn report_findings(json: bool, findings: &[versions::Finding]) -> ExitCode {
    if json {
        println!("{}", serde_json::to_string(findings).unwrap_or_default());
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
    let (Some(dir), Some(pack), Some(to), Some(note)) = (&a.packs, &a.pack, &a.to, &a.note) else {
        return usage();
    };
    let files = folder_pack_files(dir).and_then(|h| Ok((h, release::built_in()?)));
    let (head, releases) = match files {
        Ok(f) => f,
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
    let path = dir.join(pack).join(format!("{version}.json"));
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
        if a.base.is_some() {
            return usage();
        }
        return match release::write(&a.root) {
            Ok(p) => {
                println!("wrote {p}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        };
    }
    if let Some(base) = &a.base {
        let changes = git_files_under(&a.root, base, release::RELEASES_DIR, ".json")
            .and_then(|b| release::changes(&b, &release::files(&a.root)?));
        match changes {
            Ok(f) if f.is_empty() => {}
            Ok(f) => return report_findings(false, &f),
            Err(e) => return fail(e),
        }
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
