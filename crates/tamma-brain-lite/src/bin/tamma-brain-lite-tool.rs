//! Lite publishing tool.
//!
//! ```text
//! tamma-brain-lite-tool bundle  <signed-pack-dir> <pack-pubkeys>   > bundle.json
//! tamma-brain-lite-tool channel <key-file> <channel.json> <bundle-dir> > lite.json
//! tamma-brain-lite-tool check   <channel-file> <bundle-dir> <pack-pubkeys> [channel]
//! ```
//!
//! * `bundle` turns a directory signed with `tamma-brain-packtool sign` into
//!   the wire bundle stored at `packs/<pack_id>/<version>/bundle.json`, and
//!   verifies it first.
//! * `channel` signs a plain channel document (`{format, channel, seq, active,
//!   draining, retired}`) with a pack key, for `channels/<channel>.json`. It
//!   pins the SHA-256 of every loaded bundle, read from `<bundle-dir>` laid out
//!   as in R2, and checks each one first.
//! * `check` verifies a signed channel and every bundle it names, laid out as
//!   in R2 under `<bundle-dir>`, exactly as the Worker will. Its last line,
//!   `runs: <pack_id@version>`, is the version new runs start on.
//!
//! Publishing: upload new bundles first (`wrangler r2 object put`), then the
//! channel file with a higher `seq`.

use std::{collections::BTreeMap, env, fs, path::Path, process::ExitCode};

use ed25519_dalek::SigningKey;
use tamma_brain_core::{
    pack::{parse_pubkeys, verify_wire_bundle, PackManifest, MANIFEST_FILE, SIGNATURE_FILE},
    util::{b64d, b64e},
};
use tamma_brain_lite::channel::{
    bundle_digest, bundle_key, classify, load_bundle, sign_channel, verify_channel, Channel,
};
use tamma_brain_protocol::admin::PackBundle;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        Some("bundle") if args.len() == 3 => bundle(Path::new(&args[1]), &args[2]),
        Some("channel") if args.len() == 4 => channel(
            Path::new(&args[1]),
            Path::new(&args[2]),
            Path::new(&args[3]),
        ),
        Some("check") if (4..=5).contains(&args.len()) => check(
            Path::new(&args[1]),
            Path::new(&args[2]),
            &args[3],
            args.get(4).map_or("lite", String::as_str),
        ),
        _ => Err("usage: tamma-brain-lite-tool bundle|channel|check ... (see source docs)".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn read(p: &Path) -> Result<Vec<u8>, String> {
    fs::read(p).map_err(|e| format!("{}: {e}", p.display()))
}

fn bundle(dir: &Path, pubkeys: &str) -> Result<(), String> {
    let keys = parse_pubkeys(pubkeys).map_err(|e| e.to_string())?;
    let manifest_bytes = read(&dir.join(MANIFEST_FILE))?;
    let manifest: PackManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| format!("manifest: {e}"))?;
    let mut files = BTreeMap::new();
    for f in &manifest.files {
        if f.path.contains("..") || f.path.starts_with('/') {
            return Err(format!("unsafe path {}", f.path));
        }
        files.insert(f.path.clone(), b64e(&read(&dir.join(&f.path))?));
    }
    let signature =
        String::from_utf8(read(&dir.join(SIGNATURE_FILE))?).map_err(|_| "signature is not text")?;
    let b = PackBundle {
        manifest: b64e(&manifest_bytes),
        signature: signature.trim().to_string(),
        files,
    };
    let pack = verify_wire_bundle(&b, &keys).map_err(|e| e.to_string())?;
    eprintln!(
        "ok: {} → {}",
        pack.version_tag,
        bundle_key(&pack.version_tag).map_err(|e| e.to_string())?
    );
    println!("{}", serde_json::to_string(&b).map_err(|e| e.to_string())?);
    Ok(())
}

fn channel(key_file: &Path, doc: &Path, root: &Path) -> Result<(), String> {
    let raw = String::from_utf8(read(key_file)?).map_err(|_| "invalid key file")?;
    let seed: [u8; 32] = b64d(raw.trim())
        .and_then(|b| b.try_into().ok())
        .ok_or("invalid private key file")?;
    let signer = SigningKey::from_bytes(&seed);
    let mut ch: Channel =
        serde_json::from_slice(&read(doc)?).map_err(|e| format!("channel: {e}"))?;
    ch.bundles.clear();
    for v in ch.loaded_versions() {
        let b = read(&root.join(bundle_key(&v).map_err(|e| e.to_string())?))?;
        ch.bundles.insert(v.clone(), bundle_digest(&b));
        load_bundle(&ch, &v, &b, &[signer.verifying_key()]).map_err(|e| format!("{v}: {e}"))?;
    }
    let file = sign_channel(&signer, &ch).map_err(|e| e.to_string())?;
    // Round-trip through the verifier so a bad document never gets uploaded.
    let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
    verify_channel(&bytes, &[signer.verifying_key()], &ch.channel).map_err(|e| e.to_string())?;
    eprintln!(
        "ok: channel {} seq {} active {}",
        ch.channel, ch.seq, ch.active
    );
    println!("{}", String::from_utf8(bytes).map_err(|e| e.to_string())?);
    Ok(())
}

fn check(channel_file: &Path, root: &Path, pubkeys: &str, name: &str) -> Result<(), String> {
    let keys = parse_pubkeys(pubkeys).map_err(|e| e.to_string())?;
    let ch = verify_channel(&read(channel_file)?, &keys, name).map_err(|e| e.to_string())?;
    let mut loaded = Vec::new();
    for v in ch.loaded_versions() {
        let key = bundle_key(&v).map_err(|e| e.to_string())?;
        loaded.push(load_bundle(&ch, &v, &read(&root.join(&key))?, &keys));
    }
    let c = classify(&ch, loaded, None).map_err(|e| e.to_string())?;
    let active = c
        .active
        .ok_or_else(|| format!("no version of {}'s pack can run on this build", ch.active))?;
    for v in ch.loaded_versions() {
        match c.unrunnable.get(&v) {
            // A rolled-back gateway still deploys; these runs wait.
            Some(g) => println!("waits: {v} needs gateway {g}"),
            None => println!("ok: {v}"),
        }
    }
    println!("ok: channel {name} seq {} active {}", ch.seq, ch.active);
    // The deploy's live contract expects new runs on this version.
    println!("runs: {}", active.version_tag);
    Ok(())
}
