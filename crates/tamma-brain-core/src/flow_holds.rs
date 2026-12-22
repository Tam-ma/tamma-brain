//! The signed holds document of a flow store: which flow ids new runs may not
//! start on, per tier, while they are being rewritten.
//!
//! The flows repository's CI signs it with the index's keys and writes
//! `<channel>/holds.json` next to the index. The Lite Worker reads it from
//! its store and relays the file unchanged at `GET /v1/lite/flows/holds`;
//! the Brain gateway fetches it there and checks the signature itself. It
//! carries no definitions, hashes or versions lists: only ids, an optional
//! `until_version` and one neutral reason.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    flow_store::{open_envelope, sign_envelope, Seen, TrustedKeys},
    semver::Version,
    util::{is_valid_id, sha256},
};

pub const HOLDS_FILE: &str = "holds.json";
pub const HOLDS_ENVELOPE_SCHEMA: &str = "tamma.signed-flow-holds.v1";
pub const HOLDS_SCHEMA: &str = "tamma.flow-holds.v1";
pub const HOLDS_SIGNING_DOMAIN: &[u8] = b"tamma-flow-holds.v1\n";
/// The signed file; its payload is smaller.
pub const MAX_HOLDS_FILE_BYTES: usize = 96 * 1024;
pub const MAX_HOLDS_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_HELD_PER_TIER: usize = 256;
/// The reasons a holds document may give. A start route answers with it.
pub const NEUTRAL_REASONS: &[&str] = &["being rewritten", "temporarily unavailable"];

/// Tier of the Brain gateway's (Full) flows.
pub const TIER_BRAIN: &str = "brain";
/// Tier of Lite's flows.
pub const TIER_LITE: &str = "lite";

/// Unknown fields are ignored; a change that would break a reader gets a new
/// `schema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowHolds {
    pub schema: String,
    pub channel: String,
    pub seq: u64,
    pub commit: String,
    pub reason: String,
    /// By tier (`brain`, `lite`), then by the workflow id clients start.
    #[serde(default)]
    pub held: BTreeMap<String, BTreeMap<String, Hold>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// The hold lapses once the version a new run would start on is at or
    /// above this one. Without it, it holds until the entry is dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_version: Option<String>,
}

/// A holds document whose signature was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedHolds {
    pub holds: FlowHolds,
    /// Hex SHA-256 of the signed payload.
    pub sha256: String,
}

impl TrustedHolds {
    pub fn seen(&self) -> Seen {
        Seen {
            seq: self.holds.seq,
            sha256: self.sha256.clone(),
        }
    }

    /// Refuse to go back to an older document, and to a second one with the
    /// same `seq`.
    pub fn check_seen(&self, seen: &Seen) -> Result<(), String> {
        let seq = self.holds.seq;
        if seq < seen.seq {
            return Err(format!("holds seq {seq} is older than {}", seen.seq));
        }
        if seq == seen.seq && self.sha256 != seen.sha256 {
            return Err(format!("other holds with seq {seq} were trusted before"));
        }
        Ok(())
    }

    /// The reason to refuse a new run of `workflow_id` in `tier`, if it is
    /// held. `version` is the version the run would start on, when known: a
    /// hold with `until_version` lapses at or above it.
    pub fn refusal(&self, tier: &str, workflow_id: &str, version: Option<&str>) -> Option<&str> {
        let hold = self.holds.held.get(tier)?.get(workflow_id)?;
        let lapsed = match (&hold.until_version, version) {
            (Some(until), Some(v)) => {
                matches!((Version::parse(v), Version::parse(until)), (Some(v), Some(u)) if v >= u)
            }
            _ => false,
        };
        (!lapsed).then_some(self.holds.reason.as_str())
    }

    /// The held ids of `tier`, for lists.
    pub fn held(&self, tier: &str) -> BTreeMap<String, Hold> {
        self.holds.held.get(tier).cloned().unwrap_or_default()
    }
}

/// Verify a `holds.json` and check that it is the one for `channel`.
pub fn verify_holds(
    file: &[u8],
    trusted: &TrustedKeys,
    channel: &str,
) -> Result<TrustedHolds, String> {
    let payload = open_envelope(
        file,
        MAX_HOLDS_FILE_BYTES,
        HOLDS_ENVELOPE_SCHEMA,
        HOLDS_SIGNING_DOMAIN,
        trusted,
        "holds",
    )?;
    if payload.len() > MAX_HOLDS_PAYLOAD_BYTES {
        return Err("holds: too large".into());
    }
    #[derive(Deserialize)]
    struct Head {
        schema: String,
    }
    let bad = |e: serde_json::Error| format!("holds: {e}");
    let head: Head = serde_json::from_slice(&payload).map_err(bad)?;
    if head.schema != HOLDS_SCHEMA {
        return Err(format!("holds: unknown schema {:?}", head.schema));
    }
    let holds: FlowHolds = serde_json::from_slice(&payload).map_err(bad)?;
    if holds.channel != channel {
        return Err(format!(
            "holds: signed for {}, not {channel}",
            holds.channel
        ));
    }
    // The routes are public: the reason may never say what is wrong with a
    // flow, so it is one of a closed set of neutral phrases.
    if !NEUTRAL_REASONS.contains(&holds.reason.as_str()) {
        return Err("holds: the reason is not one of the neutral phrases".into());
    }
    for (tier, ids) in &holds.held {
        if ids.len() > MAX_HELD_PER_TIER {
            return Err(format!(
                "holds: more than {MAX_HELD_PER_TIER} held in {tier:?}"
            ));
        }
        for (id, hold) in ids {
            if !is_valid_id(id) {
                return Err(format!("holds: {id:?} in {tier:?} is not a flow id"));
            }
            if hold
                .until_version
                .as_deref()
                .is_some_and(|v| Version::parse(v).is_none())
            {
                return Err(format!("holds: {id}'s until_version is not a version"));
            }
        }
    }
    Ok(TrustedHolds {
        sha256: hex::encode(sha256(&[&payload])),
        holds,
    })
}

/// Sign a holds document, for tests and local stores. The real ones are
/// signed by the flows repository's CI.
pub fn sign_holds(holds: &FlowHolds, key_id: &str, key: &ed25519_dalek::SigningKey) -> Vec<u8> {
    let payload = serde_json::to_vec(holds).unwrap_or_default();
    sign_envelope(
        &payload,
        HOLDS_ENVELOPE_SCHEMA,
        HOLDS_SIGNING_DOMAIN,
        key_id,
        key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn holds(seq: u64, held: serde_json::Value) -> FlowHolds {
        FlowHolds {
            schema: HOLDS_SCHEMA.into(),
            channel: "production".into(),
            seq,
            commit: "0".repeat(40),
            reason: "being rewritten".into(),
            held: serde_json::from_value(held).expect("held"),
        }
    }

    fn keys() -> (SigningKey, Vec<(String, ed25519_dalek::VerifyingKey)>) {
        let k = SigningKey::from_bytes(&[7; 32]);
        let v = vec![("k1".to_string(), k.verifying_key())];
        (k, v)
    }

    #[test]
    fn a_signed_document_says_which_ids_are_held() {
        let (k, trusted) = keys();
        let doc = holds(
            3,
            serde_json::json!({"brain": {"deploy-prod": {}},
                "lite": {"bugfix-old": {"until_version": "2.0.0"}}}),
        );
        let t = verify_holds(&sign_holds(&doc, "k1", &k), &trusted, "production").expect("ok");
        assert_eq!(
            t.refusal(TIER_BRAIN, "deploy-prod", None),
            Some("being rewritten")
        );
        assert_eq!(t.refusal(TIER_LITE, "deploy-prod", None), None);
        assert_eq!(
            t.refusal(TIER_LITE, "bugfix-old", Some("1.9.9")),
            Some("being rewritten")
        );
        assert_eq!(
            t.refusal(TIER_LITE, "bugfix-old", None),
            Some("being rewritten")
        );
        assert_eq!(t.refusal(TIER_LITE, "bugfix-old", Some("2.0.0")), None);
        assert_eq!(t.refusal(TIER_LITE, "bugfix-old", Some("2.1.0")), None);
        assert_eq!(t.refusal("other", "deploy-prod", None), None);
        assert_eq!(t.held(TIER_BRAIN).len(), 1);
        assert!(t.held("none").is_empty());
    }

    #[test]
    fn only_a_trusted_current_document_for_this_channel_is_believed() {
        let (k, trusted) = keys();
        let doc = holds(3, serde_json::json!({}));
        let file = sign_holds(&doc, "k1", &k);
        // Another key, another channel.
        let other = SigningKey::from_bytes(&[8; 32]);
        assert!(verify_holds(&sign_holds(&doc, "k1", &other), &trusted, "production").is_err());
        assert!(verify_holds(&file, &trusted, "staging").is_err());
        // An index signature never passes as a holds signature.
        let payload = serde_json::to_vec(&doc).expect("json");
        let as_index = sign_envelope(
            &payload,
            HOLDS_ENVELOPE_SCHEMA,
            crate::flow_store::SIGNING_DOMAIN,
            "k1",
            &k,
        );
        assert!(verify_holds(&as_index, &trusted, "production").is_err());
        // Seq only goes up.
        let t = verify_holds(&file, &trusted, "production").expect("ok");
        assert!(t.check_seen(&t.seen()).is_ok());
        let older = Seen {
            seq: 4,
            sha256: t.sha256.clone(),
        };
        assert!(t.check_seen(&older).is_err());
        let same_seq = Seen {
            seq: 3,
            sha256: "x".into(),
        };
        assert!(t.check_seen(&same_seq).is_err());
        // Bad content.
        for (reason, held) in [
            ("", serde_json::json!({})),
            ("a\nb", serde_json::json!({})),
            ("ok", serde_json::json!({"lite": {"not an id": {}}})),
            (
                "ok",
                serde_json::json!({"lite": {"x": {"until_version": "soon"}}}),
            ),
        ] {
            let mut d = holds(3, held);
            d.reason = reason.into();
            assert!(
                verify_holds(&sign_holds(&d, "k1", &k), &trusted, "production").is_err(),
                "{reason:?}"
            );
        }
        let many: serde_json::Map<String, serde_json::Value> = (0..=MAX_HELD_PER_TIER)
            .map(|i| (format!("f{i}"), serde_json::json!({})))
            .collect();
        let d = holds(3, serde_json::json!({"lite": many}));
        assert!(verify_holds(&sign_holds(&d, "k1", &k), &trusted, "production").is_err());
    }
}
