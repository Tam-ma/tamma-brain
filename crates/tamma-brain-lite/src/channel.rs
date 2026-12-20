//! The signed channel file and the packs it names.
//!
//! R2 layout:
//!
//! ```text
//! packs/<pack_id>/<version>/bundle.json   signed wire bundle, immutable
//! channels/<channel>.json                 signed channel file, replaced on publish
//! ```
//!
//! The channel file is signed with a pack key under its own domain string, so
//! write access to the bucket alone cannot point Lite at another pack or roll
//! it back. `seq` only goes up; a host refuses a channel older than the newest
//! one it has seen.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use tamma_brain_core::{
    engine::Engine,
    pack::{verify_wire_bundle, CompiledPack, PlaybookRegistry},
    util::{b64d, b64e, ct_eq, sha256},
    CoreError, CoreResult,
};
use tamma_brain_protocol::admin::PackBundle;

use crate::settings::LiteSettings;

pub const CHANNEL_SIGNING_DOMAIN: &[u8] = b"tamma-brain-pack-channel:v1\n";
/// Upper bound on a channel file and on a bundle read from R2.
pub const MAX_CHANNEL_BYTES: usize = 64 * 1024;
pub const MAX_BUNDLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LISTED: usize = 16;

/// Signed envelope stored at `channels/<channel>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelFile {
    /// base64url of the exact signed JSON bytes of a [`Channel`].
    pub payload: String,
    /// base64url Ed25519 signature over `CHANNEL_SIGNING_DOMAIN || payload bytes`.
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub format: u8,
    pub channel: String,
    pub seq: u64,
    /// `pack_id@version` serving new runs.
    pub active: String,
    /// Versions kept for runs already pinned to them.
    #[serde(default)]
    pub draining: Vec<String>,
    /// Versions whose runs are refused with `WORKFLOW.VERSION_RETIRED`.
    #[serde(default)]
    pub retired: Vec<String>,
    /// Hex SHA-256 of `bundle.json` for every loaded (active and draining)
    /// version, so a bundle cannot be swapped in R2 for another signed build
    /// with the same tag. `tamma-brain-lite-tool channel` fills it in.
    #[serde(default)]
    pub bundles: BTreeMap<String, String>,
}

fn safe_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// R2 key of the bundle for `pack_id@version`.
pub fn bundle_key(version_tag: &str) -> CoreResult<String> {
    let (id, ver) = version_tag
        .split_once('@')
        .filter(|(i, v)| safe_part(i) && safe_part(v))
        .ok_or_else(|| CoreError::Pack(format!("invalid pack version {version_tag:?}")))?;
    Ok(format!("packs/{id}/{ver}/bundle.json"))
}

pub fn channel_key(channel: &str) -> CoreResult<String> {
    if !safe_part(channel) {
        return Err(CoreError::Pack("invalid channel name".into()));
    }
    Ok(format!("channels/{channel}.json"))
}

fn signed_bytes(payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(CHANNEL_SIGNING_DOMAIN.len() + payload.len());
    v.extend_from_slice(CHANNEL_SIGNING_DOMAIN);
    v.extend_from_slice(payload);
    v
}

pub fn sign_channel(signer: &SigningKey, channel: &Channel) -> CoreResult<ChannelFile> {
    let payload = serde_json::to_vec(channel).map_err(|e| CoreError::Internal(e.to_string()))?;
    Ok(ChannelFile {
        signature: b64e(&signer.sign(&signed_bytes(&payload)).to_bytes()),
        payload: b64e(&payload),
    })
}

/// Verify a channel file against the trusted pack keys and check its shape.
pub fn verify_channel(
    file: &[u8],
    trusted: &[VerifyingKey],
    expected_channel: &str,
) -> CoreResult<Channel> {
    let err = |m: &str| CoreError::Pack(format!("channel: {m}"));
    if file.len() > MAX_CHANNEL_BYTES {
        return Err(err("too large"));
    }
    let f: ChannelFile = serde_json::from_slice(file).map_err(|_| err("invalid envelope"))?;
    let payload = b64d(&f.payload).ok_or_else(|| err("invalid payload encoding"))?;
    let sig: [u8; 64] = b64d(&f.signature)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| err("invalid signature encoding"))?;
    let sig = Signature::from_bytes(&sig);
    let msg = signed_bytes(&payload);
    if !trusted.iter().any(|k| k.verify(&msg, &sig).is_ok()) {
        return Err(err("signature does not verify"));
    }
    let c: Channel = serde_json::from_slice(&payload).map_err(|e| err(&e.to_string()))?;
    if c.format != 1 {
        return Err(err("unsupported format"));
    }
    if c.channel != expected_channel {
        return Err(err("signed for another channel"));
    }
    if c.draining.len() > MAX_LISTED || c.retired.len() > MAX_LISTED {
        return Err(err("too many versions"));
    }
    for v in std::iter::once(&c.active)
        .chain(&c.draining)
        .chain(&c.retired)
    {
        bundle_key(v)?;
    }
    if c.retired.contains(&c.active) || c.draining.contains(&c.active) {
        return Err(err("active version listed twice"));
    }
    // Owner rule: a rollback is published as a new version, so the active
    // version is never older than another listed version of its pack.
    let (id, active) =
        split_tag(&c.active).ok_or_else(|| err("active version is not id@semver"))?;
    for v in c.draining.iter().chain(&c.retired) {
        let (vid, other) = split_tag(v).ok_or_else(|| err(&format!("{v} is not id@semver")))?;
        if vid == id && other > active {
            return Err(err(&format!(
                "active {} is older than {v}; publish the rollback as a new version",
                c.active
            )));
        }
    }
    for v in c.loaded_versions() {
        let pinned = c.bundles.get(&v).map(String::as_str).unwrap_or("");
        if pinned.len() != 64 || hex::decode(pinned).is_err() {
            return Err(err(&format!("missing bundle sha256 for {v}")));
        }
    }
    Ok(c)
}

/// What a host has served from its channel, kept durably beside the
/// channel's `seq` high-water mark: every version it has listed and whether
/// it was retired. A newer channel must not move a pack backward or drop a
/// version that runs may still be pinned to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelHistory {
    /// `pack_id@version` -> `true` once the channel retired it.
    pub listed: BTreeMap<String, bool>,
}

impl ChannelHistory {
    /// Meta key the history is stored under.
    pub const META_KEY: &'static str = "channel_history";

    /// Refuse a channel that moves a pack's active version below a version
    /// already listed, or that stops listing a version that was never
    /// retired (runs pinned to it would lose their pack).
    pub fn check(&self, ch: &Channel) -> CoreResult<()> {
        let err = |m: String| CoreError::Pack(format!("channel history: {m}"));
        let listed: HashSet<&String> = std::iter::once(&ch.active)
            .chain(&ch.draining)
            .chain(&ch.retired)
            .collect();
        let (id, active) =
            split_tag(&ch.active).ok_or_else(|| err(format!("{} is not id@semver", ch.active)))?;
        for (tag, retired) in &self.listed {
            if !retired && !listed.contains(tag) {
                return Err(err(format!(
                    "{tag} was listed and never retired; retire it before dropping it"
                )));
            }
            if let Some((tid, v)) = split_tag(tag) {
                if tid == id && v > active {
                    return Err(err(format!(
                        "active {} is older than {tag}, served before; publish the rollback as a new version",
                        ch.active
                    )));
                }
            }
        }
        Ok(())
    }

    /// The history after serving `ch`.
    pub fn after(&self, ch: &Channel) -> Self {
        let mut listed = self.listed.clone();
        for t in std::iter::once(&ch.active).chain(&ch.draining) {
            listed.entry(t.clone()).or_insert(false);
        }
        for t in &ch.retired {
            listed.insert(t.clone(), true);
        }
        Self { listed }
    }
}

/// `pack_id@version` with a SemVer version.
pub fn split_tag(tag: &str) -> Option<(&str, tamma_brain_core::semver::Version)> {
    let (id, ver) = tag.split_once('@')?;
    Some((id, tamma_brain_core::semver::Version::parse(ver)?))
}

impl Channel {
    /// Versions whose bundles must be loaded (active first).
    pub fn loaded_versions(&self) -> Vec<String> {
        let mut v = vec![self.active.clone()];
        for d in &self.draining {
            if !v.contains(d) && !self.retired.contains(d) {
                v.push(d.clone());
            }
        }
        v
    }
}

/// Refuse a channel older than the deploy-time floor or than the newest one
/// this seat has seen (rollback through bucket write access).
pub fn check_seq(ch: &Channel, min_seq: u64, seen: u64) -> CoreResult<()> {
    let floor = min_seq.max(seen);
    if ch.seq < floor {
        return Err(CoreError::Pack(format!(
            "channel seq {} is older than {floor}; refusing rollback",
            ch.seq
        )));
    }
    Ok(())
}

/// Hex SHA-256 of a bundle file, as pinned in [`Channel::bundles`].
pub fn bundle_digest(bytes: &[u8]) -> String {
    hex::encode(sha256(&[bytes]))
}

/// Verify one bundle: the digest the channel pins, the signature, and that
/// it is the version it was loaded as.
pub fn load_bundle(
    channel: &Channel,
    version_tag: &str,
    bytes: &[u8],
    trusted: &[VerifyingKey],
) -> CoreResult<CompiledPack> {
    if bytes.len() > MAX_BUNDLE_BYTES {
        return Err(CoreError::Pack("bundle too large".into()));
    }
    let pinned = channel
        .bundles
        .get(version_tag)
        .ok_or_else(|| CoreError::Pack(format!("{version_tag} is not pinned")))?;
    if !ct_eq(
        bundle_digest(bytes).as_bytes(),
        pinned.to_ascii_lowercase().as_bytes(),
    ) {
        return Err(CoreError::Pack(format!(
            "bundle at {version_tag} does not match the channel's digest"
        )));
    }
    let bundle: PackBundle =
        serde_json::from_slice(bytes).map_err(|e| CoreError::Pack(format!("bundle: {e}")))?;
    let pack = verify_wire_bundle(&bundle, trusted)?;
    if pack.version_tag != version_tag {
        return Err(CoreError::Pack(format!(
            "bundle at {version_tag} contains {}",
            pack.version_tag
        )));
    }
    Ok(pack)
}

/// Lite is protocol v2 only: a v1 client must get "update required", never a
/// run on an older pack. Every pack Lite loads must pass this.
pub fn check_lite_pack(p: &CompiledPack) -> CoreResult<()> {
    if let Some(w) = p.workflows.values().find(|w| w.supports_protocol(1)) {
        return Err(CoreError::Pack(format!(
            "{} serves {} to protocol v1; Lite packs must be v2 only",
            p.version_tag, w.workflow_id
        )));
    }
    Ok(())
}

/// A channel's versions, by what this gateway can do with them.
pub struct Classified {
    /// The version new runs start on: the channel's active one, or the newest
    /// runnable version of its pack. `None` when there is none.
    pub active: Option<CompiledPack>,
    pub draining: Vec<CompiledPack>,
    /// Versions that need a newer gateway, with the one each needs.
    pub unrunnable: BTreeMap<String, String>,
}

/// Sort what [`load_bundle`] returned for each of
/// [`Channel::loaded_versions`], in that order. The Worker and the deploy's
/// check share it.
///
/// A version that needs a newer gateway is kept as unrunnable: runs pinned to
/// it get `WORKFLOW.NEEDS_GATEWAY` and stay as they are until an upgrade. Any
/// other load error fails the channel. `engine_cap` makes this build act as an
/// older engine; it never raises the engine.
pub fn classify(
    channel: &Channel,
    loaded: Vec<CoreResult<CompiledPack>>,
    engine_cap: Option<u32>,
) -> CoreResult<Classified> {
    let listed = channel.loaded_versions();
    if loaded.len() != listed.len() {
        return Err(CoreError::Pack("a listed pack is missing".into()));
    }
    let mut packs = Vec::new();
    let mut unrunnable = BTreeMap::new();
    for (tag, l) in listed.iter().zip(loaded) {
        match l {
            Ok(p) if p.version_tag == *tag => {
                check_lite_pack(&p)?;
                match p.needs_above(engine_cap) {
                    Some(gateway) => {
                        unrunnable.insert(tag.clone(), gateway);
                    }
                    None => packs.push(p),
                }
            }
            Err(CoreError::NeedsGateway {
                version_tag,
                gateway,
            }) if version_tag == *tag => {
                unrunnable.insert(version_tag, gateway);
            }
            Ok(_) | Err(CoreError::NeedsGateway { .. }) => {
                return Err(CoreError::Pack(format!("{tag}: bundle is another version")));
            }
            Err(e) => return Err(e),
        }
    }
    let (pack_id, _) =
        split_tag(&channel.active).ok_or_else(|| CoreError::Pack("bad active tag".into()))?;
    // The channel check keeps `active` the newest of its pack, so this is the
    // active version unless it is unrunnable.
    let newest = packs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.pack_id == pack_id)
        .max_by_key(|(_, p)| tamma_brain_core::semver::Version::parse(&p.version))
        .map(|(i, _)| i);
    Ok(Classified {
        active: newest.map(|i| packs.remove(i)),
        draining: packs,
        unrunnable,
    })
}

/// The engine for one channel state.
pub struct LitePacks {
    pub seq: u64,
    pub active: String,
    pub retired: HashSet<String>,
    /// Listed versions this gateway is too old to run, with the gateway each
    /// needs (`>=X.Y.Z`).
    pub unrunnable: BTreeMap<String, String>,
    pub engine: Engine,
}

impl LitePacks {
    /// Build from a verified channel and what [`load_bundle`] returned for
    /// each of [`Channel::loaded_versions`], in that order ([`classify`]).
    pub fn build(
        channel: &Channel,
        loaded: Vec<CoreResult<CompiledPack>>,
        settings: &LiteSettings,
        now_ms: u64,
    ) -> CoreResult<Self> {
        let c = classify(channel, loaded, settings.engine_cap)?;
        let active = c.active.ok_or_else(|| channel.active.clone());
        let registry =
            PlaybookRegistry::with_unrunnable(active, c.draining, c.unrunnable.clone(), now_ms);
        let engine = Engine::new(
            Arc::new(registry),
            settings.token_codec().map_err(CoreError::Internal)?,
            settings.watermarker().map_err(CoreError::Internal)?,
        );
        Ok(Self {
            seq: channel.seq,
            active: channel.active.clone(),
            retired: channel.retired.iter().cloned().collect(),
            unrunnable: c.unrunnable,
            engine,
        })
    }

    /// Convenience for tests and tools: everything from in-memory bytes.
    pub fn from_bytes(
        channel_file: &[u8],
        channel_name: &str,
        bundle: &dyn Fn(&str) -> Option<Vec<u8>>,
        settings: &LiteSettings,
        now_ms: u64,
    ) -> CoreResult<Self> {
        let ch = verify_channel(channel_file, &settings.pack_keys, channel_name)?;
        check_seq(&ch, settings.min_channel_seq, 0)?;
        let mut packs = Vec::new();
        for v in ch.loaded_versions() {
            let bytes = bundle(&bundle_key(&v)?)
                .ok_or_else(|| CoreError::Pack(format!("bundle for {v} not found")))?;
            packs.push(load_bundle(&ch, &v, &bytes, &settings.pack_keys));
        }
        Self::build(&ch, packs, settings, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn ch() -> Channel {
        Channel {
            format: 1,
            channel: "lite".into(),
            seq: 3,
            active: "reference@1.1.0".into(),
            draining: vec![],
            retired: vec!["reference@1.0.0".into()],
            bundles: [("reference@1.1.0".to_string(), "ab".repeat(32))].into(),
        }
    }

    #[test]
    fn channel_history_keeps_versions_moving_forward() {
        let mut c = ch();
        c.active = "reference@2.0.0".into();
        c.draining = vec!["reference@1.1.0".into()];
        c.retired = vec![];
        let h = ChannelHistory::default();
        h.check(&c).expect("first channel");
        let h = h.after(&c);
        // A later channel that rolls back to 1.1.0 and drops 2.0.0 is refused
        // on both counts.
        let mut back = c.clone();
        back.active = "reference@1.1.0".into();
        back.draining = vec![];
        let e = h.check(&back).expect_err("backward").to_string();
        assert!(e.contains("never retired") || e.contains("older"), "{e}");
        back.retired = vec!["reference@2.0.0".into()];
        let e = h.check(&back).expect_err("still older").to_string();
        assert!(e.contains("older than reference@2.0.0"), "{e}");
        // Dropping a draining version without retiring it is refused...
        let mut next = c.clone();
        next.active = "reference@2.0.1".into();
        next.draining = vec!["reference@2.0.0".into()];
        let e = h.check(&next).expect_err("dropped").to_string();
        assert!(e.contains("reference@1.1.0 was listed"), "{e}");
        // ...retiring it first, then dropping it, is fine.
        next.retired = vec!["reference@1.1.0".into()];
        h.check(&next).expect("retired");
        let h = h.after(&next);
        assert_eq!(h.listed.get("reference@1.1.0"), Some(&true));
        next.retired = vec![];
        h.check(&next).expect("dropping a retired version");
    }

    #[test]
    fn channel_round_trips_and_rejects_tampering() {
        let k = key();
        let f = sign_channel(&k, &ch()).expect("sign");
        let bytes = serde_json::to_vec(&f).expect("json");
        let got = verify_channel(&bytes, &[k.verifying_key()], "lite").expect("verify");
        assert_eq!(got, ch());

        // Another channel name.
        assert!(verify_channel(&bytes, &[k.verifying_key()], "beta").is_err());
        // Untrusted key.
        let other = SigningKey::from_bytes(&[9u8; 32]);
        assert!(verify_channel(&bytes, &[other.verifying_key()], "lite").is_err());
        // Payload swapped under the old signature.
        let mut c2 = ch();
        c2.active = "reference@1.0.0".into();
        c2.retired.clear();
        let forged = ChannelFile {
            payload: b64e(&serde_json::to_vec(&c2).expect("json")),
            signature: f.signature.clone(),
        };
        let forged = serde_json::to_vec(&forged).expect("json");
        assert!(verify_channel(&forged, &[k.verifying_key()], "lite").is_err());
    }

    #[test]
    fn the_active_version_is_never_older_than_another_listed_one() {
        let k = key();
        let mut c = ch();
        c.retired = vec!["reference@1.2.0".into()];
        let f = serde_json::to_vec(&sign_channel(&k, &c).expect("sign")).expect("json");
        let e = verify_channel(&f, &[k.verifying_key()], "lite").expect_err("older active");
        assert!(e.to_string().contains("new version"), "{e}");
        // Another pack's versions do not count.
        c.retired = vec!["other@9.0.0".into()];
        let f = serde_json::to_vec(&sign_channel(&k, &c).expect("sign")).expect("json");
        assert!(verify_channel(&f, &[k.verifying_key()], "lite").is_ok());
    }

    #[test]
    fn every_loaded_version_must_be_pinned() {
        let k = key();
        let mut c = ch();
        c.bundles.clear();
        let f = serde_json::to_vec(&sign_channel(&k, &c).expect("sign")).expect("json");
        assert!(verify_channel(&f, &[k.verifying_key()], "lite").is_err());
    }

    #[test]
    fn old_channels_are_refused_even_by_a_new_seat() {
        let c = ch(); // seq 3
        assert!(check_seq(&c, 1, 0).is_ok());
        assert!(check_seq(&c, 3, 3).is_ok());
        assert!(check_seq(&c, 4, 0).is_err(), "deploy floor");
        assert!(check_seq(&c, 1, 5).is_err(), "seen by this seat");
    }

    #[test]
    fn bundle_keys_reject_path_tricks() {
        assert_eq!(
            bundle_key("reference@1.1.0").expect("key"),
            "packs/reference/1.1.0/bundle.json"
        );
        for bad in ["../x@1", "x@../1", "x", "x@", "@1", "a/b@1", "x@1/2"] {
            assert!(bundle_key(bad).is_err(), "{bad}");
        }
    }
}
