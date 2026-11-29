//! Pack authoring tool.
//!
//! ```text
//! tamma-brain-packtool keygen <private-key-out>      # also writes <out>.pub
//! tamma-brain-packtool sign <pack-dir> <private-key-file> [entry=pack.json]
//! tamma-brain-packtool verify <pack-dir> <pubkey[,pubkey...]>
//! tamma-brain-packtool bundle <pack-dir> [--canary tenant,...]   # admin publish body
//! ```
//!
//! Private keys are written with mode 0600 and never printed.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use ed25519_dalek::SigningKey;
use tamma_brain_core::{
    pack::{
        build_manifest, load_signed_pack_dir, parse_pubkeys, sign_manifest, MANIFEST_FILE,
        SIGNATURE_FILE,
    },
    util::{b64d, b64e},
};
use tamma_brain_protocol::admin::{PackBundle, PublishPackRequest};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("keygen") if args.len() == 2 => keygen(Path::new(&args[1])),
        Some("sign") if (3..=4).contains(&args.len()) => sign(
            Path::new(&args[1]),
            Path::new(&args[2]),
            args.get(3).map_or("pack.json", String::as_str),
        ),
        Some("verify") if args.len() == 3 => verify(Path::new(&args[1]), &args[2]),
        Some("bundle") if args.len() == 2 || (args.len() == 4 && args[2] == "--canary") => {
            bundle(Path::new(&args[1]), args.get(3).map(String::as_str))
        }
        _ => Err(
            "usage: tamma-brain-packtool keygen|sign|verify|bundle ... (see source docs)".into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(out: &Path) -> Result<(), String> {
    let signer = SigningKey::generate(&mut rand::rngs::OsRng);
    write_private(out, b64e(signer.as_bytes()).as_bytes())?;
    let mut public_path = out.as_os_str().to_owned();
    public_path.push(".pub");
    fs::write(&public_path, b64e(signer.verifying_key().as_bytes())).map_err(|e| e.to_string())?;
    println!(
        "wrote signing material and {}",
        Path::new(&public_path).display()
    );
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot create key file: {e}"))?;
    f.write_all(bytes).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|e| e.to_string())
}

fn collect_files(root: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for p in entries {
            let meta = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            if meta.is_dir() {
                walk(root, &p, out)?;
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel == MANIFEST_FILE || rel == SIGNATURE_FILE || rel.starts_with('.') {
                    continue;
                }
                out.push((rel, fs::read(&p).map_err(|e| e.to_string())?));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

fn sign(dir: &Path, key_file: &Path, entry: &str) -> Result<(), String> {
    let raw = fs::read_to_string(key_file).map_err(|e| format!("cannot read key file: {e}"))?;
    let bytes: [u8; 32] = b64d(raw.trim())
        .and_then(|b| b.try_into().ok())
        .ok_or("invalid private key file")?;
    let signer = SigningKey::from_bytes(&bytes);
    let files = collect_files(dir)?;
    let entry_bytes = files
        .iter()
        .find(|(p, _)| p == entry)
        .ok_or("entry file not found")?;
    let doc: serde_json::Value =
        serde_json::from_slice(&entry_bytes.1).map_err(|e| e.to_string())?;
    let pack_id = doc["pack_id"].as_str().ok_or("pack_id missing")?;
    let version = doc["version"].as_str().ok_or("version missing")?;
    let manifest = build_manifest(pack_id, version, entry, &files);
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(dir.join(MANIFEST_FILE), &manifest_bytes).map_err(|e| e.to_string())?;
    fs::write(
        dir.join(SIGNATURE_FILE),
        sign_manifest(&signer, &manifest_bytes),
    )
    .map_err(|e| e.to_string())?;
    println!("signed {pack_id}@{version} ({} files)", files.len());
    Ok(())
}

fn verify(dir: &Path, pubkeys: &str) -> Result<(), String> {
    let keys = parse_pubkeys(pubkeys).map_err(|e| e.to_string())?;
    let pack = load_signed_pack_dir(dir, &keys).map_err(|e| e.to_string())?;
    let mut ids: Vec<_> = pack
        .workflows
        .values()
        .map(|w| format!("{}@{}", w.workflow_id, w.version))
        .collect();
    ids.sort();
    println!("ok: {} [{}]", pack.version_tag, ids.join(", "));
    Ok(())
}

fn bundle(dir: &Path, canary: Option<&str>) -> Result<(), String> {
    let manifest = fs::read(dir.join(MANIFEST_FILE)).map_err(|e| e.to_string())?;
    let signature = fs::read_to_string(dir.join(SIGNATURE_FILE)).map_err(|e| e.to_string())?;
    let files: BTreeMap<String, String> = collect_files(dir)?
        .into_iter()
        .map(|(p, b)| (p, b64e(&b)))
        .collect();
    let canary_tenants: Vec<String> = canary
        .map(|c| {
            c.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let req = PublishPackRequest {
        bundle: Some(PackBundle {
            manifest: b64e(&manifest),
            signature: signature.trim().to_string(),
            files,
        }),
        keep_canary: !canary_tenants.is_empty(),
        canary_tenants,
    };
    println!(
        "{}",
        serde_json::to_string(&req).map_err(|e| e.to_string())?
    );
    Ok(())
}
