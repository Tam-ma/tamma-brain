//! Check a flow store folder as the Lite Worker reads it, with the same code.

use std::{cell::RefCell, collections::BTreeMap, fs, path::Path, time::SystemTime};

use serde::Serialize;
use tamma_brain_core::flow_store::{parse_keys, verify_index, INDEX_FILE, MAX_INDEX_BYTES};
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

struct Folder<'a>(&'a Path);

impl StoreReader for Folder<'_> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        match fs::read(self.0.join(key)) {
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

/// Check the store with `<channel>/index.json` under `dir`: its signature,
/// every file it lists, and that each pack's new runs can start. `Err` says
/// everything that is wrong.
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
    let index = now_or_never(reader.get(&format!("{channel}/{INDEX_FILE}"), MAX_INDEX_BYTES));
    let index = index
        .ok_or("unreadable")??
        .ok_or(format!("no {channel}/{INDEX_FILE}"))?;
    let index = verify_index(&index, &parse_keys(keys)?, TARGET, channel)?.index;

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
    let status = cache.status().filter(|_| ok);
    let started = |s: &FlowsStatus| index.flows.keys().all(|id| s.packs.contains_key(id));
    match status {
        Some(status) if started(&status) => Ok(Checked {
            status,
            notes: notes.take(),
        }),
        _ => Err(notes.take().join("\n")),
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
