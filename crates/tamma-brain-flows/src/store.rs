//! Check a flow store folder as the Lite Worker reads it, with the same code.

use std::{cell::RefCell, collections::BTreeMap, fs, io::Read, path::Path, time::SystemTime};

use serde::Serialize;
use tamma_brain_core::flow_store::{
    parse_keys, verify_index, FlowIndex, INDEX_FILE, MAX_INDEX_BYTES,
};
use tamma_brain_lite::{
    packs::{now_or_never, FlowsStatus, Need, StoreReader, TARGET},
    LiteSettings, MemSeatStorage, PackCache,
};

/// The keys the deployed Worker trusts.
const WORKER_CONFIG: &str = include_str!("../../tamma-brain-lite-worker/wrangler.toml");

pub fn worker_keys() -> &'static str {
    let mut lines = WORKER_CONFIG.lines();
    let line = lines.find_map(|l| l.strip_prefix("FLOW_PUBKEYS = \""));
    line.and_then(|l| l.split('"').next()).unwrap_or_default()
}

/// The keys of a `keys.json` as in Tam-ma/flows, as [`parse_keys`] takes them.
pub fn keys_from_file(json: &str) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Key {
        key_id: String,
        public_key: String,
    }
    #[derive(serde::Deserialize)]
    struct File {
        keys: Vec<Key>,
    }
    let f: File = serde_json::from_str(json).map_err(|e| format!("not a keys file: {e}"))?;
    let mut out = Vec::new();
    for k in f.keys {
        if k.key_id.is_empty() || k.key_id.contains([',', ':']) {
            return Err(format!("{:?} is not a key id", k.key_id));
        }
        out.push(format!("{}:{}", k.key_id, k.public_key));
    }
    let keys = out.join(",");
    match parse_keys(&keys)?.len() {
        0 => Err("no keys in the file".into()),
        _ => Ok(keys),
    }
}

struct Folder<'a>(&'a Path);

impl StoreReader for Folder<'_> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        let read = || {
            let mut bytes = Vec::new();
            let file = fs::File::open(self.0.join(key))?;
            file.take(max as u64 + 1).read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        };
        match read() {
            Ok(b) if b.len() > max => Err(format!("{key} is larger than {max} bytes")),
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{key}: {e}")),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Checked {
    /// What `GET /v1/lite/flows` will answer.
    #[serde(flatten)]
    pub status: FlowsStatus,
    /// Versions this build does not run, and why.
    pub notes: Vec<String>,
}

fn index(dir: &Path, channel: &str, keys: &str) -> Result<FlowIndex, String> {
    let path = format!("{channel}/{INDEX_FILE}");
    let read = now_or_never(Folder(dir).get(&path, MAX_INDEX_BYTES));
    let file = read.ok_or("unreadable")??.ok_or(format!("no {path}"))?;
    Ok(verify_index(&file, &parse_keys(keys)?, TARGET, channel)?.index)
}

/// The files that the index lists, under `dir`. Only the index has to be
/// there, and its signature is checked first.
pub fn list(dir: &Path, channel: &str, keys: &str) -> Result<Vec<String>, String> {
    let index = index(dir, channel, keys)?;
    let versions = index.flows.values().flat_map(|f| f.versions.values());
    Ok(versions.map(|v| format!("{channel}/{}", v.path)).collect())
}

/// Check the store with `<channel>/index.json` under `dir`: its signature,
/// every file it lists, that this build can load each version (or that it
/// waits for a newer gateway), that each pack's new runs can start, and that no two packs start the
/// same workflow. `Err` says everything that is wrong.
pub fn check(dir: &Path, channel: &str, keys: &str) -> Result<Checked, String> {
    // The Worker's settings; only the store's part matters here.
    let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let vars: BTreeMap<&str, String> = [
        ("SEAT_PUBKEYS", String::new()),
        ("TOKEN_KEYS", format!("200:{key}")),
        ("TOKEN_ACTIVE_KID", "200".into()),
        ("WATERMARK_KEY", key.into()),
        ("ADMIN_TOKEN_SHA256", "0".repeat(64)),
        ("FLOW_PUBKEYS", keys.into()),
        ("FLOW_CHANNEL", channel.into()),
    ]
    .into();
    let vars = |k: &str| vars.get(k).filter(|v| !v.is_empty()).cloned();
    let seat = |k: &str| vars(k).or_else(|| (k == "SEAT_PUBKEYS").then(|| ",".into()));
    let settings = LiteSettings::from_env(&seat)?;

    let reader = Folder(dir);
    let index = index(dir, channel, keys)?;

    let cache = PackCache::default();
    let seen = MemSeatStorage::default();
    let notes = RefCell::new(Vec::new());
    let log = |l: &str| notes.borrow_mut().push(l.to_string());
    let now = SystemTime::UNIX_EPOCH
        .elapsed()
        .map_or(1, |d| d.as_millis() as u64);
    let get = |need: &Need| {
        let got = cache.get(&reader, &settings, &seen, need, now, &log);
        now_or_never(got).is_some_and(|r| r.is_ok())
    };
    let mut ok = get(&Need::NewRun);
    for (id, f) in &index.flows {
        for v in f.versions.keys() {
            ok &= get(&Need::Run(format!("{id}@{v}")));
        }
    }
    let problems = cache.problems();
    let status = cache.status().filter(|_| ok && problems.is_empty());
    let started = |s: &FlowsStatus| index.flows.keys().all(|id| s.packs.contains_key(id));
    match status {
        Some(status) if started(&status) => Ok(Checked {
            status,
            notes: notes.take(),
        }),
        _ => Err([notes.take(), problems].concat().join("\n")),
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use tamma_brain_core::{
        flow_store::build_store,
        pack::{REFERENCE_PACK_1_0_JSON, REFERENCE_PACK_1_1_JSON},
        util::b64e,
    };

    use super::*;

    #[test]
    fn the_workers_own_keys_are_the_default() {
        let keys = parse_keys(worker_keys()).expect("keys");
        assert_eq!(keys.len(), 2, "current and next");
    }

    #[test]
    fn a_keys_file_is_read_as_the_flows_repository_writes_it() {
        let [a, b] = [5, 6].map(|n| {
            let key = SigningKey::from_bytes(&[n; 32]).verifying_key();
            b64e(key.as_bytes())
        });
        let file = serde_json::json!({"keys": [
            {"key_id": "now", "public_key": a, "use": "current"},
            {"key_id": "later", "public_key": b, "use": "next"},
        ]});
        let keys = keys_from_file(&file.to_string()).expect("keys");
        assert_eq!(keys, format!("now:{a},later:{b}"));
        let one = |id: &str, key: &str| {
            let k = serde_json::json!({"keys": [{"key_id": id, "public_key": key}]});
            keys_from_file(&k.to_string())
        };
        one("x", &a).expect("good");
        one("x,y", &a).expect_err("id");
        one("", &a).expect_err("no id");
        one("x", "AAAA").expect_err("key");
        for bad in [r#"{"keys": []}"#, "{}", &keys] {
            keys_from_file(bad).expect_err(bad);
        }
    }

    /// A store folder with these versions, signed for this test.
    fn folder(versions: &[(&str, &str, String)]) -> (tempfile::TempDir, String) {
        let key = SigningKey::from_bytes(&[5; 32]);
        let flows: Vec<_> = versions
            .iter()
            .map(|(id, v, json)| (*id, *v, json.as_bytes(), BTreeMap::new()))
            .collect();
        let tmp = tempfile::tempdir().expect("dir");
        for (path, bytes) in build_store(TARGET, "staging", 4, &flows, "k", &key) {
            let p = tmp.path().join("staging").join(path);
            fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            fs::write(p, bytes).expect("write");
        }
        let keys = format!("k:{}", b64e(key.verifying_key().as_bytes()));
        (tmp, keys)
    }

    fn renamed(id: &str, version: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_1_1_JSON).expect("json");
        v["pack_id"] = id.into();
        v["version"] = version.into();
        v.to_string()
    }

    /// Runs may be pinned to an older version, so one that this build does
    /// not load stops the deploy although the newest one works.
    #[test]
    fn an_older_version_that_stopped_loading_fails() {
        let old = r#"{"pack_id": "private-text"}"#.to_string();
        let new = renamed("reference", "1.2.0");
        let (tmp, keys) = folder(&[("reference", "1.1.0", old), ("reference", "1.2.0", new)]);
        let e = check(tmp.path(), "staging", &keys).expect_err("1.1.0 is broken");
        assert!(
            e.contains("reference@1.1.0: this build cannot load it"),
            "{e}"
        );
        assert!(!e.contains("private-text"), "{e}");
    }

    #[test]
    fn two_packs_that_start_one_workflow_fail() {
        let (a, b) = (renamed("alpha", "1.0.0"), renamed("beta", "1.0.0"));
        let (tmp, keys) = folder(&[("alpha", "1.0.0", a), ("beta", "1.0.0", b)]);
        let e = check(tmp.path(), "staging", &keys).expect_err("ambiguous");
        assert!(
            e.contains("is started by alpha@1.0.0 and beta@1.0.0"),
            "{e}"
        );
    }

    #[test]
    fn the_list_comes_from_a_verified_index_alone() {
        let v = renamed("alpha", "1.0.0");
        let (tmp, keys) = folder(&[("alpha", "1.0.0", v)]);
        fs::remove_dir_all(tmp.path().join("staging/flows")).expect("only the index");
        assert_eq!(
            list(tmp.path(), "staging", &keys).expect("list"),
            ["staging/flows/alpha/1.0.0.json"]
        );
        list(tmp.path(), "staging", worker_keys()).expect_err("another key");
    }

    #[test]
    fn a_store_passes_as_the_worker_would_take_it() {
        let key = SigningKey::from_bytes(&[5; 32]);
        let keys = format!("k:{}", b64e(key.verifying_key().as_bytes()));
        let flows = [
            (
                "reference",
                "1.0.0",
                REFERENCE_PACK_1_0_JSON.as_bytes(),
                BTreeMap::new(),
            ),
            (
                "reference",
                "1.1.0",
                REFERENCE_PACK_1_1_JSON.as_bytes(),
                BTreeMap::new(),
            ),
        ];
        let tmp = tempfile::tempdir().expect("dir");
        let put = |path: &str, bytes: &[u8]| {
            let p = tmp.path().join("staging").join(path);
            fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            fs::write(p, bytes).expect("write");
        };
        for (path, bytes) in build_store(TARGET, "staging", 4, &flows, "k", &key) {
            put(&path, &bytes);
        }
        let c = check(tmp.path(), "staging", &keys).expect("good");
        assert_eq!(
            (c.status.seq, c.status.packs["reference"].as_str()),
            (4, "1.1.0")
        );
        assert!(c
            .notes
            .iter()
            .any(|n| n.contains("reference@1.0.0 skipped")));

        check(tmp.path(), "production", &keys).expect_err("no such channel");
        check(tmp.path(), "staging", worker_keys()).expect_err("another key");
        // Any listed file counts, also one no new run starts on.
        put("flows/reference/1.0.0.json", b"{}");
        let e = check(tmp.path(), "staging", &keys).expect_err("changed");
        assert!(e.contains("reference@1.0.0"), "{e}");
    }
}
