//! The signed index of a flow store (`docs/STORE.md` in Tam-ma/flows).
//!
//! A store is a folder: `index.json`, and one file per published version. The
//! flows repository's CI writes it and signs the index; a gateway trusts
//! nothing in it that the index does not vouch for.

use std::collections::BTreeMap;

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{
    semver::Version,
    util::{b64d, sha256},
};

pub const INDEX_FILE: &str = "index.json";
pub const ENVELOPE_SCHEMA: &str = "tamma.signed-flow-index.v1";
pub const INDEX_SCHEMA: &str = "tamma.flow-index.v1";
pub const SIGNING_DOMAIN: &[u8] = b"tamma-flow-index.v1\n";
pub const MAX_INDEX_BYTES: usize = 1024 * 1024;
pub const MAX_VERSION_BYTES: usize = 4 * 1024 * 1024;
/// Largest prompt file, front matter included (engine 6).
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// The folder of prompt files, under the index's.
pub const PROMPTS_DIR: &str = "prompts";

/// Keys an index may be signed with, by key id.
pub type TrustedKeys = [(String, VerifyingKey)];

#[derive(Deserialize)]
struct Envelope {
    schema: String,
    payload: String,
    signatures: Vec<KeySignature>,
}

#[derive(Deserialize)]
struct KeySignature {
    key_id: String,
    sig: String,
}

/// Unknown fields are ignored; a change that would break a reader gets a new
/// `schema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowIndex {
    pub schema: String,
    pub target: String,
    pub channel: String,
    pub seq: u64,
    pub commit: String,
    pub flows: BTreeMap<String, IndexedFlow>,
    /// Prompt texts stages may name (engine 6), by `<role>/<action>`;
    /// `<role>/_system` is the role's own. An index without any is as it
    /// was before.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "prompt_entries"
    )]
    pub prompts: BTreeMap<String, IndexedPrompt>,
}

/// Why an index whose `prompts` cannot be read is refused: fixed words, as
/// a parse error would quote a prompt's name or path.
pub const PROMPT_ENTRY_MALFORMED: &str = "index: a prompt entry is malformed";

/// `prompts`, or an error that quotes nothing of it.
fn prompt_entries<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, IndexedPrompt>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    serde_json::from_value(raw).map_err(|_| serde::de::Error::custom(PROMPT_ENTRY_MALFORMED))
}

/// One prompt file in the index. Its object never changes nor goes once
/// listed: a run pins it by `sha256`. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedPrompt {
    /// Under the index's folder: `prompts/<role>/<action>/<sha256>.md`.
    pub path: String,
    /// Of the file's bytes, front matter included.
    pub sha256: String,
    pub size: u64,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variables: Option<Vec<String>>,
}

impl IndexedPrompt {
    /// Whether `bytes` are the file the index lists.
    pub fn check(&self, bytes: &[u8]) -> Result<(), String> {
        check_prompt(bytes, &self.sha256, Some(self.size))
    }
}

/// Whether `bytes` are the prompt file with hash `sha256` (and `size`, when
/// known). Names no content.
pub fn check_prompt(bytes: &[u8], sha256_hex: &str, size: Option<u64>) -> Result<(), String> {
    let size_ok = size.map_or(true, |n| n == bytes.len() as u64);
    if bytes.len() > MAX_PROMPT_BYTES || !size_ok || hex::encode(sha256(&[bytes])) != sha256_hex {
        return Err("a prompt is not the file the index lists".into());
    }
    Ok(())
}

/// Where the prompt `key` (`<role>/<action>`) with hash `sha256` is, under
/// the index's folder.
pub fn prompt_path(key: &str, sha256_hex: &str) -> String {
    format!("{PROMPTS_DIR}/{key}/{sha256_hex}.md")
}

/// Whether `key` and `entry` are a prompt an index may list: a key of two
/// names, a path that is [`prompt_path`] of it, every segment [`safe`], a
/// hash and a size within [`MAX_PROMPT_BYTES`].
fn prompt_entry_ok(key: &str, entry: &IndexedPrompt) -> bool {
    let Some((role, action)) = key.split_once('/') else {
        return false;
    };
    let name_ok = tamma_brain_protocol::prompt_name_ok;
    name_ok(role)
        && name_ok(action)
        && crate::util::is_hex_sha256(&entry.sha256)
        && entry.size <= MAX_PROMPT_BYTES as u64
        && entry.path.split('/').all(safe)
        && entry.path == prompt_path(key, &entry.sha256)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFlow {
    pub active: String,
    pub versions: BTreeMap<String, IndexedVersion>,
    /// Settings per workflow of this pack, by workflow id. A workflow not
    /// listed, or listed without a setting, has the default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflows: BTreeMap<String, IndexedWorkflow>,
}

/// One workflow's settings in the index: a JSON object, nothing else.
/// Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexedWorkflow {
    /// `false`: no new run of it starts, on any version of the pack. Runs
    /// already started go on. Must be a JSON boolean when present.
    pub enabled: bool,
}

impl<'de> Deserialize<'de> for IndexedWorkflow {
    /// Only from a map: a derived reader would also take a sequence
    /// (`[]`, `[false]`), and so turn a workflow back on by default.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = IndexedWorkflow;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of workflow settings")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut enabled = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "enabled" {
                        if enabled.is_some() {
                            return Err(serde::de::Error::duplicate_field("enabled"));
                        }
                        enabled = Some(map.next_value::<bool>()?);
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(IndexedWorkflow {
                    enabled: enabled.unwrap_or(true),
                })
            }
        }
        d.deserialize_map(Entry)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedVersion {
    /// Under the index's folder.
    pub path: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub requires: BTreeMap<String, String>,
}

/// An index whose signature was checked.
#[derive(Debug, Clone)]
pub struct Trusted {
    pub index: FlowIndex,
    /// Hex SHA-256 of the signed payload.
    pub sha256: String,
}

/// The newest index trusted so far, kept durably per target and channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub seq: u64,
    pub sha256: String,
}

impl Trusted {
    pub fn seen(&self) -> Seen {
        Seen {
            seq: self.index.seq,
            sha256: self.sha256.clone(),
        }
    }

    /// Refuse to go back to an older index, and to a second one with the
    /// same `seq`.
    pub fn check_seen(&self, seen: &Seen) -> Result<(), String> {
        let seq = self.index.seq;
        if seq < seen.seq {
            return Err(format!("index seq {seq} is older than {}", seen.seq));
        }
        if seq == seen.seq && self.sha256 != seen.sha256 {
            return Err(format!("another index with seq {seq} was trusted before"));
        }
        Ok(())
    }
}

/// The payload of a signed envelope (`{schema, payload, signatures}`) whose
/// signature over `domain` + payload is by a trusted key. `what` names the
/// document in errors.
pub(crate) fn open_envelope(
    file: &[u8],
    max: usize,
    schema: &str,
    domain: &[u8],
    trusted: &TrustedKeys,
    what: &str,
) -> Result<Vec<u8>, String> {
    if file.len() > max {
        return Err(format!("{what}: too large"));
    }
    let e: Envelope =
        serde_json::from_slice(file).map_err(|_| format!("{what}: not a signed {what}"))?;
    if e.schema != schema {
        return Err(format!("{what}: unknown schema {:?}", e.schema));
    }
    let payload = b64d(&e.payload).ok_or(format!("{what}: the payload is not base64url"))?;
    let message = [domain, &payload].concat();
    let signed = e.signatures.iter().any(|s| {
        let sig = b64d(&s.sig).and_then(|b| <[u8; 64]>::try_from(b).ok());
        let Some(sig) = sig.map(|b| Signature::from_bytes(&b)) else {
            return false;
        };
        trusted
            .iter()
            .any(|(id, k)| *id == s.key_id && k.verify_strict(&message, &sig).is_ok())
    });
    if !signed {
        return Err(format!("{what}: not signed with a trusted key"));
    }
    Ok(payload)
}

/// Sign `payload` into an envelope, for tests and local stores.
pub(crate) fn sign_envelope(
    payload: &[u8],
    schema: &str,
    domain: &[u8],
    key_id: &str,
    key: &ed25519_dalek::SigningKey,
) -> Vec<u8> {
    use ed25519_dalek::Signer;
    let sig = key.sign(&[domain, payload].concat());
    let b64e = crate::util::b64e;
    serde_json::json!({
        "schema": schema,
        "payload": b64e(payload),
        "signatures": [{"key_id": key_id, "sig": b64e(&sig.to_bytes())}],
    })
    .to_string()
    .into_bytes()
}

/// One path segment that cannot leave its folder.
fn safe(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Verify an `index.json` and check that it is the one for `target` and
/// `channel`.
pub fn verify_index(
    file: &[u8],
    trusted: &TrustedKeys,
    target: &str,
    channel: &str,
) -> Result<Trusted, String> {
    let payload = open_envelope(
        file,
        MAX_INDEX_BYTES,
        ENVELOPE_SCHEMA,
        SIGNING_DOMAIN,
        trusted,
        "index",
    )?;
    // Read `schema` first: a later one may have another shape.
    #[derive(Deserialize)]
    struct Head {
        schema: String,
    }
    let bad = |e: serde_json::Error| format!("index: {e}");
    let head: Head = serde_json::from_slice(&payload).map_err(bad)?;
    if head.schema != INDEX_SCHEMA {
        return Err(format!("index: unknown schema {:?}", head.schema));
    }
    let index: FlowIndex = serde_json::from_slice(&payload).map_err(|e| {
        // Its own words alone: the position could still point into it.
        if e.to_string().starts_with(PROMPT_ENTRY_MALFORMED) {
            PROMPT_ENTRY_MALFORMED.to_string()
        } else {
            bad(e)
        }
    })?;
    if index.target != target || index.channel != channel {
        return Err(format!(
            "index: signed for {}/{}, not {target}/{channel}",
            index.target, index.channel
        ));
    }
    for (id, f) in &index.flows {
        if !safe(id) || !f.versions.contains_key(&f.active) {
            return Err(format!("index: {id:?} has no active version it lists"));
        }
        for (v, x) in &f.versions {
            let path_ok = x.path.split('/').all(safe);
            if Version::parse(v).is_none() || !path_ok || x.size > MAX_VERSION_BYTES as u64 {
                return Err(format!("index: {id}@{v} is not a version it may list"));
            }
        }
    }
    // Names no prompt: an index is refused as a whole.
    if !index.prompts.iter().all(|(k, p)| prompt_entry_ok(k, p)) {
        return Err(PROMPT_ENTRY_MALFORMED.into());
    }
    Ok(Trusted {
        sha256: hex::encode(sha256(&[&payload])),
        index,
    })
}

impl FlowIndex {
    /// The entry for `id@version`.
    pub fn find(&self, tag: &str) -> Option<&IndexedVersion> {
        let (id, version) = tag.split_once('@')?;
        self.flows.get(id)?.versions.get(version)
    }
}

impl IndexedFlow {
    /// The workflow ids this pack's entry turns off for new runs.
    pub fn disabled_workflows(&self) -> impl Iterator<Item = &str> {
        self.workflows
            .iter()
            .filter(|(_, w)| !w.enabled)
            .map(|(id, _)| id.as_str())
    }

    /// Versions a new run may start on as far as the index says, best first:
    /// none newer than the active one, and each meeting `engine` and
    /// `gateway`. The caller takes the first that it can load.
    pub fn candidates(&self, engine: u32, gateway: &str) -> Vec<&str> {
        let parsed = |v: &str| Version::parse(v);
        let active = parsed(&self.active);
        let mut all: Vec<_> = self
            .versions
            .iter()
            .filter(|(_, x)| met(&x.requires, engine, gateway))
            .filter_map(|(v, _)| Some((parsed(v)?, v.as_str())))
            .filter(|(v, _)| Some(v) <= active.as_ref())
            .collect();
        all.sort_by(|a, b| b.0.cmp(&a.0));
        all.into_iter().map(|(_, v)| v).collect()
    }
}

impl IndexedVersion {
    /// Whether `bytes` are the version the index lists.
    pub fn check(&self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() as u64 != self.size || hex::encode(sha256(&[bytes])) != self.sha256 {
            return Err(format!("{} is not the file the index lists", self.path));
        }
        Ok(())
    }
}

/// Whether every requirement is met. One this build does not know is not.
fn met(requires: &BTreeMap<String, String>, engine: u32, gateway: &str) -> bool {
    requires.iter().all(|(name, range)| {
        let have = match name.as_str() {
            "engine" => engine.to_string(),
            "gateway" => gateway.to_string(),
            _ => return false,
        };
        at_least(&have, range)
    })
}

/// `have` meets `>=a.b.c`: the numbers compare one by one, a missing one is 0.
fn at_least(have: &str, range: &str) -> bool {
    let numbers = |s: &str| -> Option<Vec<u64>> { s.split('.').map(|n| n.parse().ok()).collect() };
    let want = range.strip_prefix(">=").and_then(numbers);
    let (Some(mut have), Some(mut want)) = (numbers(have), want) else {
        return false;
    };
    let len = have.len().max(want.len());
    have.resize(len, 0);
    want.resize(len, 0);
    have >= want
}

/// `key_id:base64url,...` Ed25519 public keys.
pub fn parse_keys(list: &str) -> Result<Vec<(String, VerifyingKey)>, String> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let (id, key) = s.split_once(':').ok_or("expected key_id:base64url")?;
            let raw = b64d(key).and_then(|b| <[u8; 32]>::try_from(b).ok());
            let key = raw.and_then(|b| VerifyingKey::from_bytes(&b).ok());
            Ok((id.to_string(), key.ok_or("not an Ed25519 public key")?))
        })
        .collect()
}

/// Sign an index, for tests and for stores made on this computer. The real
/// stores are signed by the flows repository's CI.
pub fn sign_index(index: &FlowIndex, key_id: &str, key: &ed25519_dalek::SigningKey) -> Vec<u8> {
    let payload = serde_json::to_vec(index).unwrap_or_default();
    sign_envelope(&payload, ENVELOPE_SCHEMA, SIGNING_DOMAIN, key_id, key)
}

/// `(id, version, bytes, requires)` of a version to put in a store.
pub type StoreVersion<'a> = (&'a str, &'a str, &'a [u8], BTreeMap<String, String>);

/// A store's files. Each id's newest version is active. For tests and local stores, as [`sign_index`].
pub fn build_store(
    target: &str,
    channel: &str,
    seq: u64,
    flows: &[StoreVersion<'_>],
    key_id: &str,
    key: &ed25519_dalek::SigningKey,
) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut index = FlowIndex {
        schema: INDEX_SCHEMA.into(),
        target: target.into(),
        channel: channel.into(),
        seq,
        commit: "0".repeat(40),
        flows: BTreeMap::new(),
        prompts: BTreeMap::new(),
    };
    for (id, version, bytes, requires) in flows {
        let path = format!("flows/{id}/{version}.json");
        let entry = IndexedVersion {
            path: path.clone(),
            sha256: hex::encode(sha256(&[bytes])),
            size: bytes.len() as u64,
            requires: requires.clone(),
        };
        files.insert(path, bytes.to_vec());
        let f = index
            .flows
            .entry(id.to_string())
            .or_insert_with(|| IndexedFlow {
                active: version.to_string(),
                versions: BTreeMap::new(),
                workflows: BTreeMap::new(),
            });
        if Version::parse(version) > Version::parse(&f.active) {
            f.active = version.to_string();
        }
        f.versions.insert(version.to_string(), entry);
    }
    files.insert(INDEX_FILE.into(), sign_index(&index, key_id, key));
    files
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    fn keys() -> Vec<(String, VerifyingKey)> {
        vec![
            ("now".into(), key(1).verifying_key()),
            ("next".into(), key(2).verifying_key()),
        ]
    }

    fn requires(engine: &str) -> BTreeMap<String, String> {
        [("engine".to_string(), engine.to_string())].into()
    }

    fn index(seq: u64) -> FlowIndex {
        let flows: Vec<StoreVersion<'_>> = vec![
            ("a", "1.9.0", b"old", requires(">=1")),
            ("a", "1.10.0", b"new", requires(">=3")),
        ];
        let files = build_store("lite", "staging", seq, &flows, "now", &key(1));
        verify_index(&files[INDEX_FILE], &keys(), "lite", "staging")
            .expect("index")
            .index
    }

    /// The flows repository's own sample (`examples/store`), so that both
    /// sides mean the same bytes.
    #[test]
    fn the_flows_repositorys_sample_verifies() {
        let file = include_bytes!("../tests/flow-store/production/index.json");
        let keys = parse_keys(include_str!("../tests/flow-store/keys.txt").trim()).expect("keys");
        let t = verify_index(file, &keys, "desktop", "production").expect("sample");
        assert_eq!(t.index.seq, 3);
        let greet = &t.index.flows["sample.greet"];
        assert_eq!(greet.active, "1.1.0");
        // 1.1.0 needs engine 99.
        assert_eq!(greet.candidates(3, "0.2.0"), ["1.0.0"]);
        let body = include_bytes!("../tests/flow-store/production/flows/sample.greet/1.0.0.json");
        greet.versions["1.0.0"].check(body).expect("the same file");
        greet.versions["1.1.0"].check(body).expect_err("another");
    }

    #[test]
    fn only_a_trusted_signature_for_this_store_counts() {
        let i = index(3);
        let check = |file: &[u8]| verify_index(file, &keys(), "lite", "staging").map(|_| ());
        assert_eq!(check(&sign_index(&i, "now", &key(1))), Ok(()));
        assert_eq!(check(&sign_index(&i, "next", &key(2))), Ok(()));
        // An unknown key, and a known id with another key.
        check(&sign_index(&i, "other", &key(3))).expect_err("unknown");
        check(&sign_index(&i, "now", &key(3))).expect_err("wrong key");
        // One trusted signature is enough.
        let mut both: serde_json::Value =
            serde_json::from_slice(&sign_index(&i, "other", &key(3))).expect("json");
        let good: serde_json::Value =
            serde_json::from_slice(&sign_index(&i, "now", &key(1))).expect("json");
        let sigs = both["signatures"].as_array_mut().expect("array");
        sigs.push(good["signatures"][0].clone());
        assert_eq!(check(both.to_string().as_bytes()), Ok(()));
        // The same signature over another payload.
        both["payload"] = {
            let other = sign_index(&index(4), "now", &key(1));
            let v: serde_json::Value = serde_json::from_slice(&other).expect("json");
            v["payload"].clone()
        };
        check(both.to_string().as_bytes()).expect_err("swapped payload");

        for (target, channel) in [("brain", "staging"), ("lite", "production")] {
            let file = sign_index(&i, "now", &key(1));
            verify_index(&file, &keys(), target, channel).expect_err("another store");
        }
        for f in [
            |i: &mut FlowIndex| i.schema = "tamma.flow-index.v2".into(),
            |i: &mut FlowIndex| i.flows.get_mut("a").expect("a").active = "9.9.9".into(),
            |i: &mut FlowIndex| {
                let a = i.flows.get_mut("a").expect("a");
                a.versions.get_mut("1.9.0").expect("v").path = "../../secret".into();
            },
            |i: &mut FlowIndex| {
                let a = i.flows.get_mut("a").expect("a");
                a.versions.get_mut("1.9.0").expect("v").size = u64::MAX;
            },
        ] {
            let mut bad = i.clone();
            f(&mut bad);
            check(&sign_index(&bad, "now", &key(1))).expect_err("refused");
        }
    }

    #[test]
    fn an_index_never_goes_back_or_changes_under_its_seq() {
        let t = |seq, commit: &str| {
            let mut i = index(seq);
            i.commit = commit.into();
            let file = sign_index(&i, "now", &key(1));
            verify_index(&file, &keys(), "lite", "staging").expect("index")
        };
        let seen = t(5, "x").seen();
        t(5, "x").check_seen(&seen).expect("the same one");
        t(8, "y").check_seen(&seen).expect("newer; seq can skip");
        t(4, "x").check_seen(&seen).expect_err("older");
        t(5, "y")
            .check_seen(&seen)
            .expect_err("another with that seq");
    }

    #[test]
    fn a_new_run_gets_the_newest_version_it_can() {
        let mut f = index(1).flows.remove("a").expect("a");
        assert_eq!(f.candidates(3, "0.2.0"), ["1.10.0", "1.9.0"]);
        assert_eq!(f.candidates(2, "0.2.0"), ["1.9.0"]);
        // A listed version newer than the active one is not for new runs.
        f.active = "1.9.0".into();
        assert_eq!(f.candidates(3, "0.2.0"), ["1.9.0"]);
        let old = f.versions.get_mut("1.9.0").expect("v");
        old.requires = [("moon".to_string(), ">=1".to_string())].into();
        assert_eq!(f.candidates(3, "0.2.0"), [""; 0], "unknown requirement");
    }

    #[test]
    fn a_workflow_is_enabled_unless_the_index_says_false() {
        let entry = |extra: &str| -> Result<IndexedFlow, serde_json::Error> {
            serde_json::from_str(&format!(
                r#"{{"active": "1.0.0", "versions": {{}}{extra}}}"#
            ))
        };
        let disabled =
            |f: &IndexedFlow| -> Vec<String> { f.disabled_workflows().map(String::from).collect() };
        let none: Vec<String> = Vec::new();
        // No map, an empty entry, an explicit true: enabled.
        let f = entry("").expect("no map");
        assert_eq!(disabled(&f), none);
        assert!(f.workflows.is_empty());
        let f = entry(r#", "workflows": {"w": {}}"#).expect("no flag");
        assert_eq!(disabled(&f), none);
        let f = entry(r#", "workflows": {"w": {"enabled": true, "later": 1}}"#).expect("true");
        assert_eq!(disabled(&f), none, "unknown fields are ignored");
        let f = entry(r#", "workflows": {"w": {"enabled": false}, "v": {}}"#).expect("false");
        assert_eq!(disabled(&f), ["w"]);
        // Anything but a boolean refuses the whole index.
        for bad in [r#""false""#, "0", "null", "[]"] {
            entry(&format!(r#", "workflows": {{"w": {{"enabled": {bad}}}}}"#)).expect_err(bad);
        }
        entry(r#", "workflows": {"w": false}"#).expect_err("not an object");
        // Each entry must be an object: a sequence must not stand in for
        // one, and so turn a flag back on by default.
        for bad in ["[]", "[false]", "null", r#""off""#, "0"] {
            entry(&format!(r#", "workflows": {{"w": {bad}}}"#)).expect_err(bad);
        }
        // And the map itself must be an object.
        for bad in ["[]", r#"[{"enabled": false}]"#, "null", r#""w""#, "1"] {
            entry(&format!(r#", "workflows": {bad}"#)).expect_err(bad);
        }
        // An entry without the map serialises as before, so index hashes
        // and fixtures do not change.
        let f = entry("").expect("no map");
        let back = serde_json::to_string(&f).expect("json");
        assert!(!back.contains("workflows"), "{back}");
    }

    #[test]
    fn a_disabled_workflow_in_a_signed_index_verifies_and_a_bad_flag_does_not() {
        let mut i = index(1);
        let a = i.flows.get_mut("a").expect("a");
        a.workflows
            .insert("w".into(), IndexedWorkflow { enabled: false });
        let file = sign_index(&i, "now", &key(1));
        let t = verify_index(&file, &keys(), "lite", "staging").expect("index");
        let got: Vec<_> = t.index.flows["a"].disabled_workflows().collect();
        assert_eq!(got, ["w"]);

        let mut v = serde_json::to_value(&i).expect("json");
        v["flows"]["a"]["workflows"]["w"]["enabled"] = serde_json::json!("no");
        let payload = serde_json::to_vec(&v).expect("json");
        let file = sign_envelope(&payload, ENVELOPE_SCHEMA, SIGNING_DOMAIN, "now", &key(1));
        verify_index(&file, &keys(), "lite", "staging").expect_err("not a boolean");
    }

    fn signed_value(v: &serde_json::Value) -> Vec<u8> {
        let payload = serde_json::to_vec(v).expect("json");
        sign_envelope(&payload, ENVELOPE_SCHEMA, SIGNING_DOMAIN, "now", &key(1))
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn with_prompts(prompts: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::to_value(index(1)).expect("json");
        v["prompts"] = prompts;
        v
    }

    fn prompt(key: &str) -> serde_json::Value {
        serde_json::json!({
            "path": format!("prompts/{key}/{SHA}.md"), "sha256": SHA, "size": 10, "version": 2,
        })
    }

    #[test]
    fn an_index_lists_prompts_and_without_them_is_as_before() {
        let check =
            |v: &serde_json::Value| verify_index(&signed_value(v), &keys(), "lite", "staging");
        // Without `prompts`, and with an unknown top-level key: it verifies,
        // and serialises without the key.
        let mut v = serde_json::to_value(index(1)).expect("json");
        assert!(v.get("prompts").is_none());
        v["later"] = serde_json::json!({"anything": [1, 2]});
        let t = check(&v).expect("unknown top-level key");
        assert!(t.index.prompts.is_empty());
        // Prompts with and without variables, and an unknown field in one.
        let mut sys = prompt("reviewer/_system");
        sys["variables"] = serde_json::json!(["role", "conventions"]);
        let mut act = prompt("reviewer/threat-model");
        act["later"] = serde_json::json!(true);
        let t = check(&with_prompts(serde_json::json!({
            "reviewer/_system": sys, "reviewer/threat-model": act,
        })))
        .expect("prompts");
        let p = &t.index.prompts["reviewer/_system"];
        assert_eq!((p.size, p.version), (10, 2));
        assert_eq!(
            p.variables.as_deref(),
            Some(&["role".to_string(), "conventions".to_string()][..])
        );
        assert_eq!(t.index.prompts["reviewer/threat-model"].variables, None);
        // At the size cap.
        let mut big = prompt("a/b");
        big["size"] = serde_json::json!(MAX_PROMPT_BYTES);
        check(&with_prompts(serde_json::json!({"a/b": big}))).expect("64 KiB");
    }

    #[test]
    fn a_prompt_entry_it_may_not_list_refuses_the_index() {
        let check =
            |v: &serde_json::Value| verify_index(&signed_value(v), &keys(), "lite", "staging");
        let other = "f".repeat(64);
        let cases: Vec<(&str, serde_json::Value)> = vec![
            ("too large", {
                let mut p = prompt("a/b");
                p["size"] = serde_json::json!(MAX_PROMPT_BYTES + 1);
                serde_json::json!({"a/b": p})
            }),
            ("key without action", serde_json::json!({"a": prompt("a")})),
            (
                "key of three names",
                serde_json::json!({"a/b/c": prompt("a/b/c")}),
            ),
            ("upper case name", serde_json::json!({"A/b": prompt("A/b")})),
            (
                "dot in a name",
                serde_json::json!({"a/b.c": prompt("a/b.c")}),
            ),
            (
                "key and path differ",
                serde_json::json!({"a/b": prompt("a/c")}),
            ),
            (
                "role and path differ",
                serde_json::json!({"x/b": prompt("a/b")}),
            ),
            (
                "name is not the hash",
                serde_json::json!({"a/b": {
                    "path": format!("prompts/a/b/{other}.md"), "sha256": SHA, "size": 1, "version": 1,
                }}),
            ),
            (
                "not .md",
                serde_json::json!({"a/b": {
                    "path": format!("prompts/a/b/{SHA}.txt"), "sha256": SHA, "size": 1, "version": 1,
                }}),
            ),
            (
                "outside its folder",
                serde_json::json!({"a/b": {
                    "path": format!("../a/b/{SHA}.md"), "sha256": SHA, "size": 1, "version": 1,
                }}),
            ),
            (
                "not under prompts",
                serde_json::json!({"a/b": {
                    "path": format!("flows/a/b/{SHA}.md"), "sha256": SHA, "size": 1, "version": 1,
                }}),
            ),
            (
                "upper-case hash",
                serde_json::json!({"a/b": {
                    "path": format!("prompts/a/b/{}.md", SHA.to_uppercase()),
                    "sha256": SHA.to_uppercase(), "size": 1, "version": 1,
                }}),
            ),
            (
                "short hash",
                serde_json::json!({"a/b": {
                    "path": "prompts/a/b/abc.md", "sha256": "abc", "size": 1, "version": 1,
                }}),
            ),
            (
                "no version",
                serde_json::json!({"a/b": {
                    "path": format!("prompts/a/b/{SHA}.md"), "sha256": SHA, "size": 1,
                }}),
            ),
            (
                "variables not strings",
                serde_json::json!({"a/b": {
                    "path": format!("prompts/a/b/{SHA}.md"), "sha256": SHA, "size": 1, "version": 1,
                    "variables": [1],
                }}),
            ),
            ("not an object", serde_json::json!([prompt("a/b")])),
            ("entry not an object", serde_json::json!({"a/b": "x"})),
        ];
        for (what, prompts) in cases {
            let err = check(&with_prompts(prompts.clone())).expect_err(what);
            // Fixed words: nothing of the entry, its key or its path.
            assert_eq!(err, PROMPT_ENTRY_MALFORMED, "{what}");
        }
        // A secret-looking name in a malformed entry is not echoed either.
        let secret = serde_json::json!({"secret-role/secret-action": {"path": 7}});
        let err = check(&with_prompts(secret)).expect_err("malformed");
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn a_prompt_file_is_checked_by_size_and_hash() {
        let bytes = b"---\nversion: 1\n---\nText\n";
        let sha = hex::encode(sha256(&[bytes]));
        let entry = IndexedPrompt {
            path: prompt_path("a/b", &sha),
            sha256: sha.clone(),
            size: bytes.len() as u64,
            version: 1,
            variables: None,
        };
        entry.check(bytes).expect("the file");
        entry
            .check(b"---\nversion: 1\n---\nText \n")
            .expect_err("other bytes");
        let mut wrong_size = entry.clone();
        wrong_size.size += 1;
        wrong_size.check(bytes).expect_err("other size");
        check_prompt(bytes, &sha, None).expect("by hash alone");
        let big = vec![b'x'; MAX_PROMPT_BYTES + 1];
        let big_sha = hex::encode(sha256(&[&big]));
        check_prompt(&big, &big_sha, None).expect_err("over the cap");
    }

    #[test]
    fn requirements_compare_number_by_number() {
        for (have, range, ok) in [
            ("3", ">=3.0", true),
            ("0.10.0", ">=0.9", true),
            ("0.2.0", ">=0.2.1", false),
            ("3", ">=4", false),
            ("3", "3", false),
            ("3", "^3", false),
            ("3", ">=", false),
            ("3", ">=x", false),
        ] {
            assert_eq!(at_least(have, range), ok, "{have} {range}");
        }
    }
}
