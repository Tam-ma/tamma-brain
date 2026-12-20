//! `tamma-brain-flows`: Lite playbook tooling.
//!
//! ```text
//! tamma-brain-flows export [--check] [--root <dir>]
//!     Write schemas/flows/v1/lite-pack.schema.json and lite-catalog.json.
//!     --check writes nothing and fails when either is stale.
//! tamma-brain-flows validate [--json] [--root <dir>] [<pack.json>...]
//!     Validate packs against the schema and the compiler. With no files,
//!     every shipped pack (source packs and Lite bundles).
//! ```

use std::{path::PathBuf, process::ExitCode};

use tamma_brain_flows::{export, shipped_packs, stale_exports, validate, ShippedPack};

fn usage() -> ExitCode {
    eprintln!(
        "usage: tamma-brain-flows export [--check] [--root <dir>]\n       tamma-brain-flows validate [--json] [--root <dir>] [<pack.json>...]"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        return usage();
    };
    let mut root = PathBuf::from(".");
    let mut check = false;
    let mut json = false;
    let mut files = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--check" => check = true,
            "--json" => json = true,
            "--root" => match args.next() {
                Some(r) => root = PathBuf::from(r),
                None => return usage(),
            },
            s if s.starts_with("--") => return usage(),
            _ => files.push(PathBuf::from(a)),
        }
    }
    match cmd.as_str() {
        "export" if check => {
            let stale = stale_exports(&root);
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
        "export" => match export(&root) {
            Ok(paths) => {
                for p in paths {
                    println!("wrote {}", p.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        "validate" => {
            let packs = if files.is_empty() {
                match shipped_packs(&root) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                let mut v = Vec::new();
                for f in files {
                    match std::fs::read_to_string(&f) {
                        Ok(text) => v.push(ShippedPack {
                            origin: f.display().to_string(),
                            json: text,
                            files: Default::default(),
                        }),
                        Err(e) => {
                            eprintln!("{}: {e}", f.display());
                            return ExitCode::FAILURE;
                        }
                    }
                }
                v
            };
            let mut failed = false;
            let mut report = Vec::new();
            for p in &packs {
                let issues = validate(p);
                failed |= !issues.is_empty();
                if json {
                    report.push(serde_json::json!({"origin": p.origin, "issues": issues}));
                } else if issues.is_empty() {
                    println!("ok    {}", p.origin);
                } else {
                    for i in issues {
                        println!(
                            "FAIL  {} [{}] {} {}",
                            p.origin, i.code, i.pointer, i.message
                        );
                    }
                }
            }
            if json {
                println!("{}", serde_json::Value::Array(report));
            }
            if failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        _ => usage(),
    }
}
