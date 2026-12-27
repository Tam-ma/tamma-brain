//! The flow store of the real-cell contract test (`tests/cell-contract/run.sh`).
//!
//! A cell image built with `BRAIN_FLOWS_TEST_STORE_KEY` trusts one Ed25519 key,
//! under the key id `test-store`, and reads its flows through a relay. This
//! program makes both for one test run:
//!
//! ```text
//! cell_contract_store build --flows <dir> --out <dir> --channel <channel>
//!     [--prompts <dir>] [--max-engine <n>] [--disable <flow-id>]...
//!     [--next-flows <dir> | --next-active <flow-id>@<x.y.z>]...
//! cell_contract_store serve --store <dir> --listen <addr>
//! ```
//!
//! - `build` signs a store of the flows in `<dir>/<id>/<x.y.z>.json` with a key
//!   made for this run. The private key never leaves the process: only the
//!   public key is printed (base64url), for the image's build argument.
//!   `--prompts` adds the prompt files `<dir>/<role>/<action>.md` (and
//!   `<role>/_system.md`), listed under the index's `prompts` (Tamma engine
//!   13). `--max-engine` leaves out the flows that need a newer cell engine,
//!   so a cell under test skips none of the store's flows.
//!   Each `--next-flows` and `--next-active` also signs, with the same key, the
//!   index of one more publish, in the order given (`seq` 2, 3, ...), on top of
//!   the ones before. `--next-flows` adds the flows and versions of a folder,
//!   the newest version of each flow the active one. `--next-active` takes an
//!   older version as a flow's active one, for that publish only: every version
//!   stays listed. The index goes to `next/<seq>/<channel>/index.json`, which no
//!   relay serves; a test publishes it by putting it in the place of
//!   `<channel>/index.json`. The files it lists are in the channel from the
//!   start.
//! - `serve` answers `GET /v1/lite/flow-store/<channel>/<key>` from that folder
//!   with the Lite Worker's own relay code: the same HMAC check
//!   (`FLOW_RELAY_KEYS`, `kid:base64url`) and channels (`BRAIN_FLOW_CHANNELS`).
//!   It reads the folder again for each request, so a publish needs no restart.
//!   It logs the method, path and status of each request, never a header.

use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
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
    packs::{now_or_never, StoreReader, TOO_LARGE},
    LiteResponse,
};

/// The key id a test image expects on the index.
const TEST_KEY_ID: &str = "test-store";
/// The index's target: the store of Brain cells.
const TARGET: &str = "brain";

fn usage() -> ! {
    eprintln!(
        "usage: cell_contract_store build --flows <dir> --out <dir> --channel <channel> [--prompts <dir>] [--max-engine <n>] [--disable <flow-id>]... [--next-flows <dir> | --next-active <flow-id>@<x.y.z>]...\n       cell_contract_store serve --store <dir> --listen <addr>"
    );
    std::process::exit(2)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let Some((command, rest)) = args.split_first() else {
        usage()
    };
    let mut next = Vec::new();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let Some(value) = it.next() else { usage() };
        match flag.as_str() {
            "--next-flows" => next.push(Next::Flows(Path::new(value))),
            "--next-active" => {
                let Some((id, version)) = value.split_once('@') else {
                    usage()
                };
                next.push(Next::Active(id, version));
            }
            "--next-disable" => next.push(Next::Disable(value)),
            "--next-enable" => next.push(Next::Enable(value)),
            _ => {}
        }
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
            let optional = |name: &str| -> Option<&str> {
                match opts.get(name).map(Vec::as_slice) {
                    None => None,
                    Some([v]) => Some(v),
                    _ => usage(),
                }
            };
            let max_engine =
                optional("--max-engine").map(|n| n.parse::<u32>().unwrap_or_else(|_| usage()));
            let key = SigningKey::generate(&mut rand::rngs::OsRng);
            let flows = [Path::new(one("--flows"))];
            let store = Store {
                flows: &flows,
                seq: 1,
                prompts: optional("--prompts").map(Path::new),
                channel: one("--channel"),
                disabled: &disabled,
                max_engine,
                active: None,
            };
            let files = build_stores(&store, &next, &key).unwrap_or_else(|e| {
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

/// What `build` puts in the store.
struct Store<'a> {
    /// The folders with the flows; one flow may have versions in several.
    flows: &'a [&'a Path],
    seq: u64,
    /// `<role>/<action>.md` and `<role>/_system.md`.
    prompts: Option<&'a Path>,
    channel: &'a str,
    /// Listed with `"enabled": false`.
    disabled: &'a [&'a str],
    /// Flows that need a newer engine (`requires.engine` `>=N`) are left out.
    max_engine: Option<u32>,
    /// The flow whose active version is this one, not its newest.
    active: Option<(&'a str, &'a str)>,
}

/// What one more publish changes.
enum Next<'a> {
    /// The flows and versions of a folder are there too.
    Flows(&'a Path),
    /// This version of a flow is its active one.
    Active(&'a str, &'a str),
    /// Switch this flow off (`enabled: false`) in this publish and later ones.
    Disable(&'a str),
    /// Switch this flow back on (`enabled: true`) in this publish and later ones.
    Enable(&'a str),
}

/// The `N` of a flow's `requires.engine` (`>=N`).
fn engine_of(requires: &str) -> Option<u32> {
    requires.strip_prefix(">=")?.parse().ok()
}

/// The store, and beside it the index of each publish in `next`
/// (`next/<seq>/<channel>/index.json`), with the files only those list.
fn build_stores(
    store: &Store<'_>,
    next: &[Next<'_>],
    key: &SigningKey,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = build_store(store, key)?;
    let mut flows = store.flows.to_vec();
    let mut disabled = store.disabled.to_vec();
    let index = format!("{}/{INDEX_FILE}", store.channel);
    for (seq, next) in (store.seq + 1..).zip(next) {
        let active = match *next {
            Next::Flows(dir) => {
                flows.push(dir);
                None
            }
            Next::Active(id, version) => Some((id, version)),
            Next::Disable(id) => {
                if !disabled.contains(&id) {
                    disabled.push(id);
                }
                None
            }
            Next::Enable(id) => {
                disabled.retain(|&x| x != id);
                None
            }
        };
        let published = Store {
            flows: &flows,
            seq,
            disabled: &disabled,
            active,
            ..*store
        };
        for (name, bytes) in build_store(&published, key)? {
            if name == index {
                files.insert(format!("next/{seq}/{name}"), bytes);
            } else {
                files.insert(name, bytes);
            }
        }
    }
    Ok(files)
}

/// `x.y.z` as numbers, to order versions.
fn version_of(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.split('.').map(|n| n.parse().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

/// Every file of the store, by its object key (`<channel>/index.json`,
/// `<channel>/flows/<id>/<x.y.z>.json`, `<channel>/prompts/<role>/<action>/<sha256>.md`),
/// with the index signed by `key`.
fn build_store(store: &Store<'_>, key: &SigningKey) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let (flows, channel, disabled) = (store.flows, store.channel, store.disabled);
    let mut files = BTreeMap::new();
    let mut index_flows = Map::new();
    // Each folder is a flow; other files (the script that wrote them) are not.
    let mut ids = BTreeMap::<String, Vec<(String, PathBuf)>>::new();
    for dir in flows {
        for id in read_dir(dir)? {
            if dir.join(&id).is_dir() {
                let versions = ids.entry(id.clone()).or_default();
                for name in read_dir(&dir.join(&id))? {
                    let path = dir.join(&id).join(&name);
                    versions.push((name, path));
                }
            }
        }
    }
    for (id, names) in ids {
        let mut versions = Map::new();
        let mut active = None;
        for (name, path) in names {
            let Some(version) = name.strip_suffix(".json") else {
                continue;
            };
            let number = version_of(version).ok_or(format!("{id}/{name}: not x.y.z.json"))?;
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            let def: Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("{id}/{name}: not JSON ({e})"))?;
            let engine = def["requires"]["engine"]
                .as_str()
                .ok_or(format!("{id}/{name}: no requires.engine"))?;
            let needs = engine_of(engine).ok_or(format!("{id}/{name}: engine is not >=N"))?;
            if store.max_engine.is_some_and(|max| needs > max) {
                continue;
            }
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
            if versions.insert(version.to_string(), entry).is_some() {
                return Err(format!("{id}/{name}: in two folders"));
            }
            active = active.max(Some((number, version.to_string())));
        }
        // Every version needs a newer engine than the cell's.
        if versions.is_empty() && store.max_engine.is_some() {
            continue;
        }
        let mut flow =
            json!({"active": active.ok_or(format!("{id}: no version"))?.1, "versions": versions});
        if disabled.contains(&id.as_str()) {
            flow["enabled"] = json!(false);
        }
        index_flows.insert(id, flow);
    }
    if let Some((id, version)) = store.active {
        let flow = index_flows
            .get_mut(id)
            .filter(|f| f["versions"].get(version).is_some())
            .ok_or(format!("--next-active {id}@{version}: no such version"))?;
        flow["active"] = json!(version);
    }
    for id in disabled {
        if !index_flows.contains_key(*id) {
            return Err(format!("--disable {id}: no such flow"));
        }
    }
    let mut index = json!({
        "schema": INDEX_SCHEMA,
        "target": TARGET,
        "channel": channel,
        "seq": store.seq,
        "commit": "0".repeat(40),
        "flows": index_flows,
    });
    if let Some(dir) = store.prompts {
        index["prompts"] = Value::Object(add_prompts(dir, channel, &mut files)?);
    }
    let payload = serde_json::to_vec(&index).map_err(|e| e.to_string())?;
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

/// The index's `prompts`: each file `<dir>/<role>/<action>.md` as
/// `"<role>/<action>": {path, sha256, size, version, variables?}`, its path
/// relative to the channel, and the file itself, byte for byte, under that
/// path. `version` (and `variables`, a comma-separated list) come from the
/// file's front matter.
fn add_prompts(
    dir: &Path,
    channel: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<Map<String, Value>, String> {
    let mut prompts = Map::new();
    let mut roles = read_dir(dir)?;
    roles.sort();
    for role in roles {
        let mut names = read_dir(&dir.join(&role))?;
        names.sort();
        for name in names {
            let action = name
                .strip_suffix(".md")
                .ok_or(format!("prompts/{role}/{name}: not a .md file"))?;
            let bytes = std::fs::read(dir.join(&role).join(&name)).map_err(|e| e.to_string())?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("prompts/{role}/{name}: not UTF-8"))?;
            let (version, variables) = front_matter(text).ok_or(format!(
                "prompts/{role}/{name}: no front matter with version: N"
            ))?;
            let sha = hex::encode(sha256(&[&bytes]));
            let path = format!("prompts/{role}/{action}/{sha}.md");
            let mut entry =
                json!({"path": path, "sha256": sha, "size": bytes.len(), "version": version});
            if let Some(variables) = variables {
                entry["variables"] = json!(variables);
            }
            files.insert(format!("{channel}/{path}"), bytes);
            prompts.insert(format!("{role}/{action}"), entry);
        }
    }
    Ok(prompts)
}

/// `version: N` and `variables: a, b` of a file's `---` front matter.
fn front_matter(text: &str) -> Option<(u64, Option<Vec<String>>)> {
    let rest = text.strip_prefix("---\n")?;
    let (head, _) = rest.split_once("\n---\n")?;
    let mut version = None;
    let mut variables = None;
    for line in head.lines() {
        if let Some(v) = line.strip_prefix("version:") {
            version = Some(v.trim().parse().ok()?);
        } else if let Some(v) = line.strip_prefix("variables:") {
            // A comma-separated list, as the flows publisher writes it.
            variables = Some(
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            );
        }
    }
    Some((version?, variables))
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
/// Reads one object at a time from a store directory, so large stores
/// (hundreds of flows and prompts) do not walk the whole tree on each request.
struct DirStore<'a>(&'a Path);

impl StoreReader for DirStore<'_> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        let rel = Path::new(key);
        if rel.as_os_str().is_empty()
            || !rel.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return Ok(None);
        }
        let path = self.0.join(rel);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {key}: {e}")),
        };
        if !meta.is_file() {
            return Ok(None);
        }
        if meta.len() > max as u64 {
            return Err(format!("{TOO_LARGE}: {key}"));
        }
        match std::fs::read(&path) {
            Ok(bytes) if bytes.len() > max => Err(format!("{TOO_LARGE}: {key}")),
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read {key}: {e}")),
        }
    }
}

struct Relay {
    keys: RelayKeys,
    channels: Vec<String>,
}

impl Relay {
    /// One request, answered by the Lite Worker's relay. A folder never
    /// waits, so the answer is ready at once.
    fn answer<R: StoreReader>(
        &self,
        store: &R,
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
            store,
            Some(&self.keys),
            &self.channels,
            &req,
            tamma_brain_core::now_ms(),
            &|m| eprintln!("{m}"),
        ))
        .expect("a folder answers at once")
    }
}

fn is_blocked(block_file: Option<&Path>) -> bool {
    block_file.is_some_and(Path::is_file)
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
        keys,
        channels: channels(std::env::var("BRAIN_FLOW_CHANNELS").ok().as_deref()),
    });
    let block_file: std::sync::Arc<Option<PathBuf>> = std::sync::Arc::new(
        std::env::var("FLOW_RELAY_BLOCK_FILE")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
    );
    let dir: std::sync::Arc<Path> = store.into();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async { (axum::http::StatusCode::OK, "ok\n") }),
            )
            .fallback(move |req: axum::extract::Request| {
                let (relay, dir, block_file) = (relay.clone(), dir.clone(), block_file.clone());
                async move {
                    let path = req.uri().path().to_string();
                    if is_blocked(block_file.as_deref()) {
                        eprintln!("flow relay: {} {path} 503 (blocked)", req.method());
                        return axum::response::Response::builder()
                            .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(r#"{"error":"store_unavailable"}"#))
                            .expect("response");
                    }
                    let headers: Vec<(String, String)> = req
                        .headers()
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_string(), v.to_str().ok()?.to_string()))
                        })
                        .collect();
                    let r = relay.answer(
                        &DirStore(&dir),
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

    /// The flows of `dir` on `staging`, without prompts or an engine cap.
    fn plain<'a>(dir: &'a [&'a Path], disabled: &'a [&'a str]) -> Store<'a> {
        Store {
            flows: dir,
            seq: 1,
            prompts: None,
            channel: "staging",
            disabled,
            max_engine: None,
            active: None,
        }
    }

    fn payload(files: &BTreeMap<String, Vec<u8>>) -> Value {
        payload_of(&files["staging/index.json"])
    }

    fn payload_of(index: &[u8]) -> Value {
        let envelope: Value = serde_json::from_slice(index).expect("env");
        serde_json::from_slice(&b64d(envelope["payload"].as_str().expect("payload")).expect("b64"))
            .expect("payload json")
    }

    /// Signed as the cell checks it (and as the gateway's own reader does):
    /// the test key id, the domain, the target and channel.
    #[test]
    fn the_index_is_signed_with_the_test_key_for_brain_cells() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let dir = flows();
        let files = build_store(&plain(&[dir.path()], &["off"]), &key).expect("store");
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
        let dir = flows();
        let files = build_store(&plain(&[dir.path()], &["off"]), &key).expect("store");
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
        assert!(build_store(&plain(&[dir.path()], &["nope"]), &key).is_err());
    }

    /// `--max-engine` leaves out the flows that need a newer engine, and
    /// `--prompts` lists each prompt file under `prompts`, by
    /// `<role>/<action>`, at `prompts/<role>/<action>/<sha256>.md`, with its
    /// front matter's version (and variables), the file kept byte for byte.
    #[test]
    fn prompts_are_listed_and_newer_flows_left_out() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let dir = flows();
        let prompts = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(prompts.path().join("made_up")).expect("dir");
        let system = "---\nversion: 2\n---\nRole text {{role}}.\n";
        let action = "---\nversion: 3\nvariables: conventions, plan\n---\nDo it.\n";
        std::fs::write(prompts.path().join("made_up/_system.md"), system).expect("write");
        std::fs::write(prompts.path().join("made_up/probe.md"), action).expect("write");
        let roots = [dir.path()];
        let store = Store {
            prompts: Some(prompts.path()),
            max_engine: Some(10),
            ..plain(&roots, &["off"])
        };
        let files = build_store(&store, &key).expect("store");
        let p = payload(&files);
        assert!(p["flows"].get("parent").is_none(), "needs engine 11");
        assert!(p["flows"].get("child").is_some());
        let sha = hex::encode(sha256(&[system.as_bytes()]));
        assert_eq!(
            p["prompts"]["made_up/_system"],
            json!({"path": format!("prompts/made_up/_system/{sha}.md"), "sha256": sha,
                   "size": system.len(), "version": 2})
        );
        assert_eq!(
            files[&format!("staging/prompts/made_up/_system/{sha}.md")],
            system.as_bytes()
        );
        let entry = &p["prompts"]["made_up/probe"];
        assert_eq!(entry["version"], 3);
        assert_eq!(entry["variables"], json!(["conventions", "plan"]));
        std::fs::write(prompts.path().join("made_up/bare.md"), "no front matter").expect("write");
        assert!(build_store(&store, &key).is_err());
    }

    /// `--next-flows`: the first index is as without it; the next one, signed
    /// with the same key at `seq` 2, also lists the other folder's versions,
    /// each flow's newest (by number) active, and every file it lists is in
    /// the channel.
    #[test]
    fn the_next_index_adds_versions_and_leaves_the_first_as_it_was() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let dir = flows();
        let next = tempfile::tempdir().expect("tmp");
        for (id, version) in [("child", "1.10.0"), ("child", "1.9.0"), ("added", "1.0.0")] {
            std::fs::create_dir_all(next.path().join(id)).expect("dir");
            std::fs::write(
                next.path().join(id).join(format!("{version}.json")),
                json!({"definitionId": id, "requires": {"engine": ">=22"}}).to_string(),
            )
            .expect("write");
        }
        let roots = [dir.path()];
        let store = plain(&roots, &["off"]);
        let alone = build_store(&store, &key).expect("store");
        let files = build_stores(&store, &[Next::Flows(next.path())], &key).expect("stores");
        assert_eq!(payload(&files), payload(&alone));
        for (name, bytes) in &alone {
            assert_eq!(&files[name], bytes, "{name}");
        }
        let trusted = [(TEST_KEY_ID.to_string(), key.verifying_key())];
        let index = &files["next/2/staging/index.json"];
        let t = verify_index(index, &trusted, TARGET, "staging").expect("verifies");
        assert_eq!(t.index.seq, 2);
        let p = payload_of(index);
        assert_eq!(p["flows"]["child"]["active"], "1.10.0");
        assert_eq!(p["flows"]["added"]["active"], "1.0.0");
        assert_eq!(p["flows"]["parent"], payload(&files)["flows"]["parent"]);
        assert_eq!(p["flows"]["off"]["enabled"], false);
        for flow in p["flows"].as_object().expect("flows").values() {
            for v in flow["versions"].as_object().expect("versions").values() {
                let path = format!("staging/{}", v["path"].as_str().expect("path"));
                assert_eq!(v["sha256"], hex::encode(sha256(&[&files[&path]])), "{path}");
            }
        }
        // The same version in both folders is a mistake.
        assert!(build_stores(&store, &[Next::Flows(dir.path())], &key).is_err());
    }

    /// `--next-active` takes a version back for one publish: the index still
    /// lists it, and the publish after it has the newest one active again.
    #[test]
    fn a_later_index_takes_a_version_back() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let dir = flows();
        let folder = |version: &str| {
            let d = tempfile::tempdir().expect("tmp");
            std::fs::create_dir_all(d.path().join("child")).expect("dir");
            std::fs::write(
                d.path().join("child").join(format!("{version}.json")),
                json!({"definitionId": "child", "requires": {"engine": ">=2"}}).to_string(),
            )
            .expect("write");
            d
        };
        let (added, copy) = (folder("1.1.0"), folder("1.1.1"));
        let roots = [dir.path()];
        let store = plain(&roots, &[]);
        let next = [
            Next::Flows(added.path()),
            Next::Active("child", "1.0.0"),
            Next::Flows(copy.path()),
        ];
        let files = build_stores(&store, &next, &key).expect("stores");
        let trusted = [(TEST_KEY_ID.to_string(), key.verifying_key())];
        for (seq, active, versions) in [(2, "1.1.0", 2), (3, "1.0.0", 2), (4, "1.1.1", 3)] {
            let index = &files[&format!("next/{seq}/staging/index.json")];
            let t = verify_index(index, &trusted, TARGET, "staging").expect("verifies");
            assert_eq!(t.index.seq, seq);
            let child = &payload_of(index)["flows"]["child"];
            assert_eq!(child["active"], active, "{seq}");
            let listed = child["versions"].as_object().expect("versions").len();
            assert_eq!(listed, versions, "{seq}");
        }
        for (id, version) in [("child", "1.2.0"), ("nope", "1.0.0")] {
            assert!(build_stores(&store, &[Next::Active(id, version)], &key).is_err());
        }
    }

    /// The relay answers a request signed with its key, as the cell signs
    /// it, and refuses one that is not.
    #[test]
    fn the_relay_serves_signed_requests_only() {
        let material = [9u8; 32];
        let store = BTreeMap::from([("production/index.json".to_string(), b"idx".to_vec())]);
        let relay = Relay {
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
        let ok = relay.answer(&store, "GET", &path, false, &signed(&sig));
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"idx");
        let bad = relay.answer(&store, "GET", &path, false, &signed(&"0".repeat(64)));
        assert_eq!(bad.status, 401);
        let missing = relay.answer(
            &store,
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

        let dir = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(dir.path().join("production")).expect("dir");
        std::fs::write(dir.path().join("production/index.json"), b"idx").expect("write");
        let from_dir = relay.answer(&DirStore(dir.path()), "GET", &path, false, &signed(&sig));
        assert_eq!(from_dir.status, 200);
        assert_eq!(from_dir.body, b"idx");
        let missing_dir = relay.answer(
            &DirStore(dir.path()),
            "GET",
            &format!("{FLOW_RELAY_PREFIX}production/nope.json"),
            false,
            &signed(
                &RelayKey::new("contract-desktop", material)
                    .expect("key")
                    .sign(&format!("{FLOW_RELAY_PREFIX}production/nope.json"), ts),
            ),
        );
        assert_eq!(missing_dir.status, 404);
    }

    #[test]
    fn block_switch_file_toggles_without_restart() {
        let dir = tempfile::tempdir().expect("tmp");
        let switch = dir.path().join(".block-desktop");
        assert!(!is_blocked(None));
        assert!(!is_blocked(Some(&switch)));
        std::fs::write(&switch, b"1").expect("write");
        assert!(is_blocked(Some(&switch)));
        std::fs::remove_file(&switch).expect("remove");
        assert!(!is_blocked(Some(&switch)));
    }
}
