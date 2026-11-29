//! Writes the v1 JSON Schemas to `<out_dir>/v1/*.json` (default `schemas`).

use std::{env, fs, path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    let out = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("schemas"));
    let dir = out.join("v1");
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("failed to create schema directory: {e}");
        return ExitCode::FAILURE;
    }
    for (name, schema) in tamma_brain_protocol::schema::v1_schemas() {
        let path = dir.join(format!("{name}.json"));
        if let Err(e) = fs::write(&path, tamma_brain_protocol::schema::render(&schema)) {
            eprintln!("failed to write {name}: {e}");
            return ExitCode::FAILURE;
        }
        println!("wrote v1/{name}.json");
    }
    ExitCode::SUCCESS
}
