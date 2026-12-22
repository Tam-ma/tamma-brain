//! The flow store of the real-cell contract test (`tests/cell-contract/run.sh`).
//!
//! A cell image built with `BRAIN_FLOWS_TEST_STORE_KEY` trusts one Ed25519 key,
//! under the key id `test-store`, and reads its flows through a relay. This
//! program makes both for one test run:
//!
//! ```text
//! cell_contract_store build --flows <dir> --out <dir> --channel <channel> [--disable <flow-id>]...
//! cell_contract_store serve --store <dir> --listen <addr>
//! ```
//!
//! - `build` signs a store of the flows in `<dir>/<id>/<x.y.z>.json` with a key
//!   made for this run. The private key never leaves the process: only the
//!   public key is printed (base64url), for the image's build argument.
//! - `serve` answers `GET /v1/lite/flow-store/<channel>/<key>` from that folder
//!   with the Lite Worker's own relay code: the same HMAC check
//!   (`FLOW_RELAY_KEYS`, `kid:base64url`) and channels (`BRAIN_FLOW_CHANNELS`).
//!   It logs the method, path and status of each request, never a header.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Map, Value};
use tamma_brain_core::{
    flow_relay::{channels, RelayKeys},
    flow_store::{ENVELOPE_SCHEMA, INDEX_FILE, INDEX_SCHEMA, SIGNING_DOMAIN},
    util::{b64e, sha256},
};
use tamma_brain_lite::{
    flow_relay::{relay_flow_store, RelayRequest},
    packs::now_or_never,
    LiteResponse,
};

/// The key id a test image expects on the index.
const TEST_KEY_ID: &str = "test-store";
/// The index's target: the store of Brain cells.
const TARGET: &str = "brain";

fn usage() -> ! {
    eprintln!(
        "usage: cell_contract_store build --flows <dir> --out <dir> --channel <channel> [--disable <flow-id>]...\n       cell_contract_store serve --store <dir> --listen <addr>"
    );
    std::process::exit(2)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let Some((command, rest)) = args.split_first() else {
        usage()
    };
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let Some(value) = it.next() else { usage() };
        opts.entry(flag.as_str()).or_default().push(value.as_str());
    }
    let one = |name: &str| -> &str {
        match opts.get(name).map(Vec::as_slice) {
            Some([v]) => v,
            _ => usage(),
        }
    };
    match command.as_str() {
        "build" => {
            let disabled = opts.get("--disable").cloned().unwrap_or_default();
            let key = SigningKey::generate(&mut rand::rngs::OsRng);
            let files = build_store(Path::new(one("--flows")), one("--channel"), &disabled, &key)
                .unwrap_or_else(|e| {
                    eprintln!("cell_contract_store build: {e}");
                    std::process::exit(1)
                });
            let out = PathBuf::from(one("--out"));
            for (name, bytes) in &files {
                let path = out.join(name);
                std::fs::create_dir_all(path.parent().expect("a file in a folder"))
                    .and_then(|()| std::fs::write(&path, bytes))
                    .unwrap_or_else(|e| {
                        eprintln!("cell_contract_store build: {}: {e}", path.display());
                        std::process::exit(1)
                    });
            }
            println!("{}", b64e(key.verifying_key().as_bytes()));
        }
        "serve" => serve(Path::new(one("--store")), one("--listen")),
        _ => usage(),
    }
}

/// Every file of the store, by its object key (`<channel>/index.json`,
/// `<channel>/flows/<id>/<x.y.z>.json`), with the index signed by `key`.
/// A flow named in `disabled` is listed with `"enabled": false`.
fn build_store(
    flows: &Path,
    channel: &str,
    disabled: &[&str],
    key: &SigningKey,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    let mut index_flows = Map::new();
    // Each folder is a flow; other files (the script that wrote them) are not.
    let mut ids: Vec<_> = read_dir(flows)?
        .into_iter()
        .filter(|id| flows.join(id).is_dir())
        .collect();
    ids.sort();
    for id in ids {
        let mut versions = Map::new();
        let mut names = read_dir(&flows.join(&id))?;
        names.sort();
        let mut active = None;
        for name in names {
            let Some(version) = name.strip_suffix(".json") else {
                continue;
            };
            let bytes = std::fs::read(flows.join(&id).join(&name)).map_err(|e| e.to_string())?;
            let def: Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("{id}/{name}: not JSON ({e})"))?;
            let engine = def["requires"]["engine"]
                .as_str()
                .ok_or(format!("{id}/{name}: no requires.engine"))?;
            // The index lists only the engine under `requires`; the flows a
            // version starts are its `calls`, each at one exact version.
            let mut entry = json!({
                "path": format!("flows/{id}/{name}"),
                "sha256": hex::encode(sha256(&[&bytes])),
                "size": bytes.len(),
                "requires": {"engine": engine},
            });
            if let Some(calls) = def["requires"]["flows"].as_object() {
                entry["calls"] = Value::Object(calls.clone());
            }
            files.insert(format!("{channel}/flows/{id}/{name}"), bytes);
            versions.insert(version.to_string(), entry);
            active = Some(version.to_string());
        }
        let mut flow =
            json!({"active": active.ok_or(format!("{id}: no version"))?, "versions": versions});
        if disabled.contains(&id.as_str()) {
            flow["enabled"] = json!(false);
        }
        index_flows.insert(id, flow);
    }
    for id in disabled {
        if !index_flows.contains_key(*id) {
            return Err(format!("--disable {id}: no such flow"));
        }
    }
    let payload = serde_json::to_vec(&json!({
        "schema": INDEX_SCHEMA,
        "target": TARGET,
        "channel": channel,
        "seq": 1,
        "commit": "0".repeat(40),
        "flows": index_flows,
    }))
    .map_err(|e| e.to_string())?;
    let sig = key.sign(&[SIGNING_DOMAIN, &payload].concat());
    let envelope = json!({
        "schema": ENVELOPE_SCHEMA,
        "payload": b64e(&payload),
        "signatures": [{"key_id": TEST_KEY_ID, "sig": b64e(&sig.to_bytes())}],
    });
    files.insert(
        format!("{channel}/{INDEX_FILE}"),
        envelope.to_string().into_bytes(),
    );
    Ok(files)
}

fn read_dir(dir: &Path) -> Result<Vec<String>, String> {
    std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .map(|e| {
            e.map_err(|e| e.to_string())
                .map(|e| e.file_name().to_string_lossy().into_owned())
        })
        .collect()
}

/// Every file under `dir`, by its path relative to `dir` (`/`-separated).
fn load_store(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).expect("store folder").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).expect("under the store");
                let key = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(key, std::fs::read(&path).expect("store file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

struct Relay {
    store: BTreeMap<String, Vec<u8>>,
    keys: RelayKeys,
    channels: Vec<String>,
}

impl Relay {
    /// One request, answered by the Lite Worker's relay. A folder never
    /// waits, so the answer is ready at once.
    fn answer(
        &self,
        method: &str,
        path: &str,
        has_query: bool,
        headers: &[(String, String)],
    ) -> LiteResponse {
        let req = RelayRequest {
            method,
            path,
            has_query,
            headers,
        };
        now_or_never(relay_flow_store(
            &self.store,
            Some(&self.keys),
            &self.channels,
            &req,
            tamma_brain_core::now_ms(),
            &|m| eprintln!("{m}"),
        ))
        .expect("a folder answers at once")
    }
}

fn serve(store: &Path, listen: &str) {
    let keys = std::env::var("FLOW_RELAY_KEYS")
        .map_err(|_| "FLOW_RELAY_KEYS is not set".to_string())
        .and_then(|k| RelayKeys::parse(&k))
        .unwrap_or_else(|e| {
            eprintln!("cell_contract_store serve: {e}");
            std::process::exit(1)
        });
    let relay = std::sync::Arc::new(Relay {
        store: load_store(store),
        keys,
        channels: channels(std::env::var("BRAIN_FLOW_CHANNELS").ok().as_deref()),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let relay = relay.clone();
            async move {
                let headers: Vec<(String, String)> = req
                    .headers()
                    .iter()
                    .filter_map(|(k, v)| {
                        Some((k.as_str().to_string(), v.to_str().ok()?.to_string()))
                    })
                    .collect();
                let path = req.uri().path().to_string();
                let r = relay.answer(
                    req.method().as_str(),
                    &path,
                    req.uri().query().is_some(),
                    &headers,
                );
                eprintln!("flow relay: {} {path} {}", req.method(), r.status);
                let mut out = axum::response::Response::builder().status(r.status);
                for (k, v) in &r.headers {
                    out = out.header(k, v);
                }
                out.body(axum::body::Body::from(r.body)).expect("response")
            }
        });
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .unwrap_or_else(|e| {
                eprintln!("cell_contract_store serve: {listen}: {e}");
                std::process::exit(1)
            });
        eprintln!("flow relay: listening on {listen}");
        axum::serve(listener, app).await.expect("serve");
    });
}

#[cfg(test)]
mod tests {
    use tamma_brain_core::flow_relay::{RelayKey, FLOW_RELAY_PREFIX};
    use tamma_brain_core::flow_store::verify_index;
    use tamma_brain_core::util::b64d;

    use super::*;

    fn flows() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tmp");
        let write = |id: &str, def: Value| {
            std::fs::create_dir_all(dir.path().join(id)).expect("dir");
            std::fs::write(
                dir.path().join(id).join("1.0.0.json"),
                serde_json::to_vec_pretty(&def).expect("json"),
            )
            .expect("write");
        };
        write(
            "parent",
            json!({"definitionId": "parent", "requires": {"engine": ">=11", "flows": {"child": "1.0.0"}}}),
        );
        write(
            "child",
            json!({"definitionId": "child", "requires": {"engine": ">=2"}}),
        );
        write(
            "off",
            json!({"definitionId": "off", "requires": {"engine": ">=2"}}),
        );
        // The real folder also holds the script that wrote it.
        std::fs::write(dir.path().join("generate.py"), "# not a flow\n").expect("write");
        dir
    }

    fn payload(files: &BTreeMap<String, Vec<u8>>) -> Value {
        let envelope: Value = serde_json::from_slice(&files["staging/index.json"]).expect("env");
        serde_json::from_slice(&b64d(envelope["payload"].as_str().expect("payload")).expect("b64"))
            .expect("payload json")
    }

    /// Signed as the cell checks it (and as the gateway's own reader does):
    /// the test key id, the domain, the target and channel.
    #[test]
    fn the_index_is_signed_with_the_test_key_for_brain_cells() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let files = build_store(flows().path(), "staging", &["off"], &key).expect("store");
        let trusted = [(TEST_KEY_ID.to_string(), key.verifying_key())];
        let t = verify_index(&files["staging/index.json"], &trusted, TARGET, "staging")
            .expect("verifies");
        assert_eq!(t.index.seq, 1);
        let other = [(
            TEST_KEY_ID.to_string(),
            SigningKey::from_bytes(&[8; 32]).verifying_key(),
        )];
        assert!(verify_index(&files["staging/index.json"], &other, TARGET, "staging").is_err());
        assert!(
            verify_index(&files["staging/index.json"], &trusted, TARGET, "production").is_err()
        );
    }

    /// Each version: its file's hash and size, only the engine under
    /// `requires`, the flows it starts as `calls`, and `enabled: false` on
    /// a switched-off flow only.
    #[test]
    fn the_index_lists_each_file_as_the_cell_reads_it() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let files = build_store(flows().path(), "staging", &["off"], &key).expect("store");
        let p = payload(&files);
        assert_eq!(p["target"], "brain");
        let parent = &p["flows"]["parent"];
        assert_eq!(parent["active"], "1.0.0");
        let v = &parent["versions"]["1.0.0"];
        let bytes = &files["staging/flows/parent/1.0.0.json"];
        assert_eq!(v["path"], "flows/parent/1.0.0.json");
        assert_eq!(v["sha256"], hex::encode(sha256(&[bytes])));
        assert_eq!(v["size"], bytes.len());
        assert_eq!(v["requires"], json!({"engine": ">=11"}));
        assert_eq!(v["calls"], json!({"child": "1.0.0"}));
        assert!(p["flows"]["child"]["versions"]["1.0.0"]
            .get("calls")
            .is_none());
        assert_eq!(p["flows"]["off"]["enabled"], false);
        assert!(parent.get("enabled").is_none());
        assert!(build_store(flows().path(), "staging", &["nope"], &key).is_err());
    }

    /// The relay answers a request signed with its key, as the cell signs
    /// it, and refuses one that is not.
    #[test]
    fn the_relay_serves_signed_requests_only() {
        let material = [9u8; 32];
        let relay = Relay {
            store: BTreeMap::from([("production/index.json".to_string(), b"idx".to_vec())]),
            keys: RelayKeys::parse(&format!("contract-desktop:{}", b64e(&material))).expect("keys"),
            channels: channels(None),
        };
        let path = format!("{FLOW_RELAY_PREFIX}production/index.json");
        let ts = tamma_brain_core::now_ms();
        let sig = RelayKey::new("contract-desktop", material)
            .expect("key")
            .sign(&path, ts);
        let signed = |sig: &str| {
            vec![
                (
                    "x-tamma-flow-relay-kid".to_string(),
                    "contract-desktop".to_string(),
                ),
                ("x-tamma-flow-relay-ts".to_string(), ts.to_string()),
                ("x-tamma-flow-relay-sig".to_string(), sig.to_string()),
            ]
        };
        let ok = relay.answer("GET", &path, false, &signed(&sig));
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"idx");
        let bad = relay.answer("GET", &path, false, &signed(&"0".repeat(64)));
        assert_eq!(bad.status, 401);
        let missing = relay.answer(
            "GET",
            &format!("{FLOW_RELAY_PREFIX}production/nope.json"),
            false,
            &signed(
                &RelayKey::new("contract-desktop", material)
                    .expect("key")
                    .sign(&format!("{FLOW_RELAY_PREFIX}production/nope.json"), ts),
            ),
        );
        assert_eq!(missing.status, 404);
    }
}
