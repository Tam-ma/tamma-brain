//! The brain flow-store relay (`GET /v1/lite/flow-store/{key}`): an
//! authenticated, read-only way for Elsa cells to read the brain flow store
//! through the Lite Worker's R2 binding, with no store credential of their
//! own.
//!
//! A request is signed, never carrying the secret:
//!
//! ```text
//! x-tamma-flow-relay-kid  [a-z0-9-]{1,32}
//! x-tamma-flow-relay-ts   unix milliseconds
//! x-tamma-flow-relay-sig  hex HMAC-SHA256(key, "tamma-flow-relay:v1\nGET\n" + path + "\n" + ts + "\n" + kid + "\n")
//! ```
//!
//! `path` is the request path as sent, without a query. The Worker holds up to
//! two keys (`FLOW_RELAY_KEYS`, `kid:base64url[,kid:base64url]`) so a rotation
//! never refuses a cell; a cell holds one.
//!
//! A second, separate list (`FLOW_RELAY_API_KEYS`, same format and limits) is
//! the SaaS API's: its ids all start with `api-`, no cell key id does, and no
//! id is in both. It reads exactly what a cell reads.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use sha2::Sha256;
pub use tamma_brain_protocol::{
    FLOW_RELAY_KID_HEADER, FLOW_RELAY_PREFIX, FLOW_RELAY_SIG_HEADER, FLOW_RELAY_TS_HEADER,
};

use crate::util::ct_eq;

type HmacSha256 = Hmac<Sha256>;

/// Domain separation for the signature.
const DOMAIN: &str = "tamma-flow-relay:v1";
/// Clock skew allowed between a cell and the Worker.
pub const MAX_SKEW_MS: u64 = 120_000;
/// Longest object key, after the prefix.
pub const MAX_KEY_BYTES: usize = 512;
/// Largest object the relay passes on.
pub const MAX_OBJECT_BYTES: usize = 8 * 1024 * 1024;
/// Most keys the Worker accepts at once (current and next), per list.
pub const MAX_KEYS: usize = 2;
/// Every API reader key id starts with this; no cell key id does.
pub const API_KID_PREFIX: &str = "api-";
/// The secret holding the cells' keys.
pub const CELL_KEYS_SECRET: &str = "FLOW_RELAY_KEYS";
/// The secret holding the SaaS API's keys.
pub const API_KEYS_SECRET: &str = "FLOW_RELAY_API_KEYS";
const KEY_BYTES: usize = 32;

/// One relay key.
#[derive(Clone)]
pub struct RelayKey {
    pub kid: String,
    material: [u8; KEY_BYTES],
}

impl std::fmt::Debug for RelayKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayKey({}, ..)", self.kid)
    }
}

/// Whether `kid` is a well-formed key id: `[a-z0-9-]{1,32}`.
pub fn kid_ok(kid: &str) -> bool {
    !kid.is_empty()
        && kid.len() <= 32
        && kid
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl RelayKey {
    pub fn new(kid: &str, material: [u8; KEY_BYTES]) -> Option<Self> {
        kid_ok(kid).then(|| Self {
            kid: kid.to_string(),
            material,
        })
    }

    fn mac(&self, path: &str, ts_ms: u64) -> [u8; 32] {
        let mut m = HmacSha256::new_from_slice(&self.material)
            .unwrap_or_else(|_| unreachable!("hmac accepts any length"));
        for part in [DOMAIN, "GET", path, &ts_ms.to_string(), &self.kid] {
            m.update(part.as_bytes());
            m.update(b"\n");
        }
        m.finalize().into_bytes().into()
    }

    /// The `x-tamma-flow-relay-sig` value for `path` at `ts_ms`.
    pub fn sign(&self, path: &str, ts_ms: u64) -> String {
        hex::encode(self.mac(path, ts_ms))
    }
}

/// The keys the Worker accepts.
#[derive(Debug, Clone)]
pub struct RelayKeys(Vec<RelayKey>);

impl RelayKeys {
    /// The cells' list (`FLOW_RELAY_KEYS`): `kid:base64url[,kid:base64url]`,
    /// one or two keys, distinct ids, each 32 bytes, no id starting with
    /// `api-`. The error never repeats key material.
    pub fn parse(s: &str) -> Result<Self, String> {
        parse_list(CELL_KEYS_SECRET, s, false).map(Self)
    }

    /// The SaaS API's list (`FLOW_RELAY_API_KEYS`): the same format and
    /// limits, every id starting with `api-`.
    pub fn parse_api(s: &str) -> Result<Self, String> {
        parse_list(API_KEYS_SECRET, s, true).map(Self)
    }

    /// The keys the Worker accepts, from its two secrets, and why the API's
    /// list was refused (`None`: served, or not set).
    ///
    /// * An id in both lists (read from the raw entries, before either
    ///   list's own rules) fails the whole: the relay serves nothing.
    /// * A bad cells' list fails the whole, as it always has.
    /// * A bad API list (format, `api-` prefix, limits) is refused alone: no
    ///   API reader, the cells' keys still served, the reason returned.
    /// * `api` unset or blank: the cells' keys alone.
    ///
    /// No error or reason carries key material.
    pub fn from_secrets(cells: &str, api: Option<&str>) -> Result<(Self, Option<String>), String> {
        let api = api.filter(|a| !a.trim().is_empty());
        if let Some(api) = api {
            let cell_ids = raw_ids(cells);
            if let Some(kid) = raw_ids(api).into_iter().find(|k| cell_ids.contains(k)) {
                return Err(format!(
                    "{API_KEYS_SECRET}: key id {kid} is also in {CELL_KEYS_SECRET}"
                ));
            }
        }
        let mut keys = parse_list(CELL_KEYS_SECRET, cells, false)?;
        let Some(api) = api else {
            return Ok((Self(keys), None));
        };
        match parse_list(API_KEYS_SECRET, api, true) {
            Ok(api_keys) => {
                keys.extend(api_keys);
                Ok((Self(keys), None))
            }
            Err(e) => Ok((Self(keys), Some(e))),
        }
    }

    pub fn kids(&self) -> Vec<&str> {
        self.0.iter().map(|k| k.kid.as_str()).collect()
    }

    /// Whether the signed headers are good for `path` at `now_ms`.
    pub fn verify(&self, path: &str, kid: &str, ts: &str, sig: &str, now_ms: u64) -> bool {
        let Some(key) = self.0.iter().find(|k| k.kid == kid) else {
            return false;
        };
        if ts.is_empty() || ts.len() > 16 || !ts.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(ts_ms) = ts.parse::<u64>() else {
            return false;
        };
        if now_ms.abs_diff(ts_ms) > MAX_SKEW_MS
            || sig.len() != 64
            || !sig.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return false;
        }
        let Ok(presented) = hex::decode(sig) else {
            return false;
        };
        ct_eq(&presented, &key.mac(path, ts_ms))
    }
}

/// The well-formed ids a list names, however broken the rest of it is. Only
/// `[a-z0-9-]{1,32}` ids: never anything that could be key material.
fn raw_ids(s: &str) -> Vec<&str> {
    s.split(',')
        .filter_map(|p| p.trim().split_once(':'))
        .map(|(kid, _)| kid)
        .filter(|kid| kid_ok(kid))
        .collect()
}

/// One secret's list. `api`: every id must start with `api-`; otherwise
/// none may. Errors name the secret and, at most, a well-formed id.
fn parse_list(name: &str, s: &str, api: bool) -> Result<Vec<RelayKey>, String> {
    let mut keys: Vec<RelayKey> = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (kid, b64) = part
            .split_once(':')
            .ok_or_else(|| format!("{name}: each entry is kid:base64url"))?;
        // Checked first, so no error below echoes anything but a valid id.
        if !kid_ok(kid) {
            return Err(format!("{name}: a key id is not [a-z0-9-]{{1,32}}"));
        }
        if api && !kid.starts_with(API_KID_PREFIX) {
            return Err(format!(
                "{name}: key id {kid} does not start with {API_KID_PREFIX}"
            ));
        }
        if !api && kid.starts_with(API_KID_PREFIX) {
            return Err(format!(
                "{name}: key id {kid} starts with {API_KID_PREFIX}, which only {API_KEYS_SECRET} may use"
            ));
        }
        let raw = URL_SAFE_NO_PAD
            .decode(b64.trim_end_matches('='))
            .map_err(|_| format!("{name}: key {kid} is not base64url"))?;
        let material: [u8; KEY_BYTES] = raw
            .try_into()
            .map_err(|_| format!("{name}: key {kid} is not {KEY_BYTES} bytes"))?;
        if keys.iter().any(|k| k.kid == kid) {
            return Err(format!("{name}: key id {kid} is listed twice"));
        }
        keys.push(RelayKey {
            kid: kid.to_string(),
            material,
        });
    }
    if keys.is_empty() || keys.len() > MAX_KEYS {
        return Err(format!("{name}: between 1 and {MAX_KEYS} keys"));
    }
    Ok(keys)
}

/// Why an authenticated request names no object the relay serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRefusal {
    /// Not a well-formed key (`400`).
    Malformed,
    /// A channel the relay does not serve (`404`).
    OtherChannel,
}

/// The R2 object key a relay path names: `{channel}/{rest}` with a served
/// channel and `rest` of `[A-Za-z0-9._/-]`, no `..`, no empty segment.
pub fn object_key<'a>(path: &'a str, channels: &[String]) -> Result<&'a str, KeyRefusal> {
    let key = path
        .strip_prefix(FLOW_RELAY_PREFIX)
        .ok_or(KeyRefusal::Malformed)?;
    let well_formed = !key.is_empty()
        && key.len() <= MAX_KEY_BYTES
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && key
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && !key.contains("..");
    if !well_formed {
        return Err(KeyRefusal::Malformed);
    }
    let (channel, rest) = key.split_once('/').ok_or(KeyRefusal::Malformed)?;
    if rest.is_empty() {
        return Err(KeyRefusal::Malformed);
    }
    if !channels.iter().any(|c| c == channel) {
        return Err(KeyRefusal::OtherChannel);
    }
    Ok(key)
}

/// The channels the relay serves: `BRAIN_FLOW_CHANNELS`, comma-separated,
/// default `production`.
pub fn channels(var: Option<&str>) -> Vec<String> {
    let list: Vec<String> = var
        .unwrap_or("production")
        .split(',')
        .map(str::trim)
        .filter(|c| kid_ok(c))
        .map(String::from)
        .collect();
    if list.is_empty() {
        vec!["production".into()]
    } else {
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> RelayKey {
        let mut m = [0u8; 32];
        for (i, b) in m.iter_mut().enumerate() {
            *b = i as u8;
        }
        RelayKey::new("r-test", m).expect("key")
    }

    /// The vector both sides build against.
    #[test]
    fn signature_matches_the_shared_test_vector() {
        assert_eq!(
            test_key().sign(
                "/v1/lite/flow-store/production/index.json",
                1_800_000_000_000
            ),
            "bc6de0133c46585a88b0ecdbb2075bf75669d864c09a787344005ed8afc7d9a8"
        );
        let keys =
            RelayKeys::parse("r-test:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8").expect("keys");
        assert!(keys.verify(
            "/v1/lite/flow-store/production/index.json",
            "r-test",
            "1800000000000",
            "bc6de0133c46585a88b0ecdbb2075bf75669d864c09a787344005ed8afc7d9a8",
            1_800_000_000_000 + MAX_SKEW_MS,
        ));
    }

    #[test]
    fn verify_refuses_every_wrong_input() {
        let k = test_key();
        let keys =
            RelayKeys::parse("r-test:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8").expect("keys");
        let path = "/v1/lite/flow-store/production/index.json";
        let now = 1_800_000_000_000;
        let sig = k.sign(path, now);
        assert!(keys.verify(path, "r-test", &now.to_string(), &sig, now));
        // Other path, kid, time, stale, signature, case, junk.
        assert!(!keys.verify(
            "/v1/lite/flow-store/production/x",
            "r-test",
            &now.to_string(),
            &sig,
            now
        ));
        assert!(!keys.verify(path, "r-other", &now.to_string(), &sig, now));
        assert!(!keys.verify(path, "r-test", &(now + 1).to_string(), &sig, now));
        assert!(!keys.verify(
            path,
            "r-test",
            &now.to_string(),
            &sig,
            now + MAX_SKEW_MS + 1
        ));
        assert!(!keys.verify(path, "r-test", &now.to_string(), &"0".repeat(64), now));
        assert!(!keys.verify(path, "r-test", &now.to_string(), &sig.to_uppercase(), now));
        assert!(!keys.verify(path, "r-test", "", &sig, now));
        assert!(!keys.verify(path, "r-test", "+1800000000000", &sig, now));
        assert!(!keys.verify(path, "r-test", &now.to_string(), &sig[..63], now));
    }

    #[test]
    fn two_keys_are_both_accepted_during_a_rollover() {
        let keys = RelayKeys::parse(&format!(
            "r-old:{},r-new:{}",
            URL_SAFE_NO_PAD.encode([1u8; 32]),
            URL_SAFE_NO_PAD.encode([2u8; 32])
        ))
        .expect("keys");
        let path = "/v1/lite/flow-store/production/index.json";
        for (kid, m) in [("r-old", [1u8; 32]), ("r-new", [2u8; 32])] {
            let k = RelayKey::new(kid, m).expect("key");
            assert!(keys.verify(path, kid, "5", &k.sign(path, 5), 5));
        }
        // A key's signature under the other id is refused.
        let old = RelayKey::new("r-old", [1u8; 32]).expect("key");
        assert!(!keys.verify(path, "r-new", "5", &old.sign(path, 5), 5));
    }

    #[test]
    fn key_lists_are_checked_without_echoing_material() {
        let good = URL_SAFE_NO_PAD.encode([7u8; 32]);
        for bad in [
            String::new(),
            "r-a".into(),
            format!("R-A:{good}"),
            // Material where the id belongs is not echoed either.
            format!("{good}:r-a"),
            "r-a:AAAA".into(),
            "r-a:not base64!".into(),
            format!("r-a:{good},r-a:{good}"),
            format!("a:{good},b:{good},c:{good}"),
        ] {
            let err = RelayKeys::parse(&bad).expect_err(&bad);
            assert!(!err.contains(&good), "{err}");
        }
        assert_eq!(
            RelayKeys::parse(&format!(" r-a:{good} , r-b:{good}= "))
                .expect("ok")
                .kids(),
            ["r-a", "r-b"]
        );
    }

    fn b64(b: u8) -> String {
        URL_SAFE_NO_PAD.encode([b; 32])
    }

    /// The keys `from_secrets` serves, or why the relay serves nothing.
    fn served(cells: &str, api: Option<&str>) -> Result<(Vec<String>, Option<String>), String> {
        RelayKeys::from_secrets(cells, api)
            .map(|(k, refused)| (k.kids().into_iter().map(String::from).collect(), refused))
    }

    #[test]
    fn api_ids_are_kept_to_the_api_list() {
        // A cell list may not hold an api- id, alone or beside a cell key:
        // a bad cells' list serves nothing, as before.
        for cells in [
            format!("api-a:{}", b64(1)),
            format!("r-a:{},api-a:{}", b64(1), b64(2)),
        ] {
            let err = RelayKeys::parse(&cells).expect_err(&cells);
            assert!(
                err.starts_with("FLOW_RELAY_KEYS: key id api-a starts with api-"),
                "{err}"
            );
            let err = served(&cells, None).expect_err(&cells);
            assert!(err.contains("api-"), "{err}");
        }
        // Every API id starts with api-; a list that breaks it is refused
        // whole, and the cells keep working.
        for api in [
            format!("r-b:{}", b64(1)),
            format!("api-a:{},apix:{}", b64(1), b64(2)),
            format!("api:{}", b64(1)),
        ] {
            let err = RelayKeys::parse_api(&api).expect_err(&api);
            assert!(err.starts_with("FLOW_RELAY_API_KEYS: key id "), "{err}");
            assert!(err.ends_with("does not start with api-"), "{err}");
            let (kids, refused) = served(&format!("r-c:{}", b64(9)), Some(&api)).expect(&api);
            assert_eq!(kids, ["r-c"], "{api}");
            assert!(refused
                .expect("refused")
                .ends_with("does not start with api-"));
        }
        assert_eq!(
            RelayKeys::parse_api(&format!("api-new:{},api-old:{}", b64(1), b64(2)))
                .expect("ok")
                .kids(),
            ["api-new", "api-old"]
        );
    }

    #[test]
    fn a_bad_api_list_is_dropped_alone_and_never_echoes_material() {
        let good = b64(7);
        for bad in [
            ",".to_string(),
            "api-a".into(),
            format!("API-A:{good}"),
            format!("{good}:api-a"),
            "api-a:AAAA".into(),
            "api-a:not base64!".into(),
            format!("api-a:{good},api-a:{good}"),
            format!("api-a:{good},api-b:{good},api-c:{good}"),
        ] {
            let err = RelayKeys::parse_api(&bad).expect_err(&bad);
            assert!(err.starts_with("FLOW_RELAY_API_KEYS: "), "{err}");
            assert!(!err.contains(&good), "{err}");
            // No API reader, the cells' keys still served, a clean reason.
            let (kids, refused) = served(&format!("r-c:{good}"), Some(&bad)).expect(&bad);
            assert_eq!(kids, ["r-c"], "{bad}");
            let refused = refused.expect("refused");
            assert!(refused.starts_with("FLOW_RELAY_API_KEYS: "), "{refused}");
            assert!(!refused.contains(&good), "{refused}");
        }
    }

    #[test]
    fn an_id_in_both_lists_serves_nothing() {
        // Checked before the API list's own rules: a cell's id in the API
        // list is a shared id, not just a bad API list, and the whole relay
        // fails closed. (Without that check these lists would be dropped
        // for their prefix and the cells served.)
        let cells = format!("r-a:{},r-b:{}", b64(1), b64(2));
        for api in [
            format!("r-a:{}", b64(3)),
            format!("api-x:{},r-b:{}", b64(3), b64(4)),
            // Shared even when the API entry is otherwise malformed.
            "r-a:AAAA".to_string(),
        ] {
            let err = served(&cells, Some(&api)).expect_err(&api);
            assert!(err.starts_with("FLOW_RELAY_API_KEYS: key id r-"), "{err}");
            assert!(err.contains("is also in FLOW_RELAY_KEYS"), "{err}");
            assert!(!err.contains(&b64(3)) && !err.contains(&b64(4)), "{err}");
        }
        // An api- id in both: the cells' list is bad, so nothing either.
        let cells = format!("r-a:{},api-x:{}", b64(1), b64(2));
        assert!(served(&cells, Some(&format!("api-x:{}", b64(3)))).is_err());
    }

    #[test]
    fn without_the_api_secret_the_cells_keep_working() {
        let cells = format!("r-a:{}", b64(1));
        for api in [None, Some(""), Some("  ")] {
            assert_eq!(
                served(&cells, api).expect("ok"),
                (vec!["r-a".to_string()], None),
                "{api:?}"
            );
        }
        // The cells' list is still required and still checked.
        assert!(served("", Some(&format!("api-a:{}", b64(2)))).is_err());
        assert!(served("r-a:AAAA", Some(&format!("api-a:{}", b64(2)))).is_err());
    }

    #[test]
    fn an_api_key_reads_what_a_cell_key_reads() {
        let (keys, refused) = RelayKeys::from_secrets(
            &format!("r-new:{},r-old:{}", b64(1), b64(2)),
            Some(&format!("api-new:{},api-old:{}", b64(3), b64(4))),
        )
        .expect("keys");
        assert_eq!(refused, None);
        assert_eq!(keys.kids(), ["r-new", "r-old", "api-new", "api-old"]);
        let path = "/v1/lite/flow-store/production/index.json";
        for (kid, m) in [("r-new", 1), ("r-old", 2), ("api-new", 3), ("api-old", 4)] {
            let k = RelayKey::new(kid, [m; 32]).expect("key");
            assert!(keys.verify(path, kid, "5", &k.sign(path, 5), 5), "{kid}");
        }
        // An API key under a cell's id, or the other way round, is refused.
        let api = RelayKey::new("api-new", [3; 32]).expect("key");
        assert!(!keys.verify(path, "r-new", "5", &api.sign(path, 5), 5));
        let cell = RelayKey::new("r-new", [1; 32]).expect("key");
        assert!(!keys.verify(path, "api-new", "5", &cell.sign(path, 5), 5));
    }

    #[test]
    fn object_keys_are_one_served_channel_and_plain_paths() {
        let ch = channels(None);
        let p = |k: &str| format!("{FLOW_RELAY_PREFIX}{k}");
        assert_eq!(
            object_key(&p("production/index.json"), &ch),
            Ok("production/index.json")
        );
        assert_eq!(
            object_key(&p("production/packs/a/a-1.0.0.json"), &ch),
            Ok("production/packs/a/a-1.0.0.json")
        );
        assert_eq!(
            object_key(&p("staging/index.json"), &ch),
            Err(KeyRefusal::OtherChannel)
        );
        for bad in [
            "",
            "production",
            "production/",
            "/production/index.json",
            "production//index.json",
            "production/../lite/index.json",
            "production/./index.json",
            "production/a..b",
            "production/index.json/",
            "production/in dex.json",
            "production/%2e%2e/x",
            "production/index.json?x=1",
        ] {
            assert_eq!(
                object_key(&p(bad), &ch),
                Err(KeyRefusal::Malformed),
                "{bad:?}"
            );
        }
        assert_eq!(
            object_key(
                &p(&format!("production/{}", "a".repeat(MAX_KEY_BYTES))),
                &ch
            ),
            Err(KeyRefusal::Malformed)
        );
        assert_eq!(
            object_key("/v1/lite/flows", &ch),
            Err(KeyRefusal::Malformed)
        );
    }

    #[test]
    fn channels_default_to_production() {
        assert_eq!(channels(None), ["production"]);
        assert_eq!(channels(Some("")), ["production"]);
        assert_eq!(
            channels(Some("production, staging")),
            ["production", "staging"]
        );
        assert_eq!(channels(Some("Bad/Channel")), ["production"]);
    }
}
