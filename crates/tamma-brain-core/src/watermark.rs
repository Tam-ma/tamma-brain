//! Per-seat structural/lexical watermark for compiled briefs.
//!
//! Each brief ends with a "Working agreements" list of eight lines. Every line
//! encodes four bits of a 32-bit HMAC tag derived from `(tenant, seat, step)`:
//!
//! | bit | carrier            | variants                 |
//! |-----|--------------------|--------------------------|
//! | 0   | list marker        | `-` / `*`                |
//! | 1   | emphasis delimiter | `**label**` / `__label__`|
//! | 2-3 | phrasing           | four equivalent sentences|
//!
//! All variants render identically (or equivalently) in markdown, contain no
//! invisible characters and never touch code blocks. Lines are located by
//! label, so the mark survives reordering, re-indentation and reflowing.
//!
//! Attribution is a server-side lookup: the extracted tag selects candidate
//! ledger entries, and each candidate is confirmed by recomputing the HMAC
//! with the server key. Without the key a tag can be neither forged nor
//! linked to a seat.

use std::{collections::HashMap, sync::Mutex};

use hmac::{Hmac, Mac};
use sha2::Sha256;

use uuid::Uuid;

use crate::util::b64e;

type HmacSha256 = Hmac<Sha256>;

/// Label of the child-run-id key: its own purpose, derived from the
/// watermark key, never the watermark key itself.
const CHILD_RUN_ID_KEY_LABEL: &[u8] = b"tamma-brain:child-run-id-key:v1";
/// Domain prefix of every child run id input.
const CHILD_RUN_ID_DOMAIN: &str = "tamma-brain-child-run:v1\n";

/// HMAC keyed with the child-run-id key: HMAC-SHA256 of a fixed label under
/// the watermark key material.
fn child_run_id_mac(material: &[u8]) -> HmacSha256 {
    let mut kdf = HmacSha256::new_from_slice(material)
        .unwrap_or_else(|_| unreachable!("hmac accepts any length"));
    kdf.update(CHILD_RUN_ID_KEY_LABEL);
    let key = kdf.finalize().into_bytes();
    HmacSha256::new_from_slice(&key).unwrap_or_else(|_| unreachable!("hmac accepts any length"))
}

const LINES: [(&str, [&str; 4]); 8] = [
    (
        "Scope",
        [
            "Stay within the scope of this work order.",
            "Keep the work inside this work order's scope.",
            "Limit changes to what this work order asks for.",
            "Do not expand beyond the scope of this work order.",
        ],
    ),
    (
        "Evidence",
        [
            "Back each claim with concrete evidence.",
            "Support every claim with concrete evidence.",
            "Cite concrete evidence for each claim.",
            "Provide concrete evidence for your claims.",
        ],
    ),
    (
        "Tests",
        [
            "Run the relevant tests before reporting.",
            "Execute the relevant tests before you report.",
            "Report only after running the relevant tests.",
            "Make sure the relevant tests ran before reporting.",
        ],
    ),
    (
        "Style",
        [
            "Follow the conventions already used in the codebase.",
            "Match the existing conventions of the codebase.",
            "Keep to the codebase's established conventions.",
            "Use the conventions the codebase already follows.",
        ],
    ),
    (
        "Safety",
        [
            "Avoid destructive operations without confirmation.",
            "Do not run destructive operations unconfirmed.",
            "Ask before any destructive operation.",
            "Confirm before performing destructive operations.",
        ],
    ),
    (
        "Secrets",
        [
            "Never print or commit credentials.",
            "Do not print or commit credentials.",
            "Keep credentials out of output and commits.",
            "Credentials must never be printed or committed.",
        ],
    ),
    (
        "Reporting",
        [
            "Report the outcome in the step receipt.",
            "Summarise the outcome in the step receipt.",
            "Record the outcome in the step receipt.",
            "Put the outcome in the step receipt.",
        ],
    ),
    (
        "Handoff",
        [
            "Leave the workspace in a consistent state.",
            "Hand off with the workspace in a consistent state.",
            "Make sure the workspace is consistent at handoff.",
            "End the step with a consistent workspace.",
        ],
    ),
];

const HEADING: &str = "## Working agreements";

/// Who a brief was issued to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub tenant_id: String,
    pub seat_id: String,
    pub step_id: String,
    pub issued_at_ms: u64,
    pub watermark_id: String,
}

#[derive(Default)]
struct LedgerState {
    ledger: HashMap<u32, Vec<Attribution>>,
    erased: HashMap<(String, String), u64>,
}

pub struct Watermarker {
    mac: HmacSha256,
    /// Keyed with the child-run-id key ([`Watermarker::child_run_id`]).
    child_ids: HmacSha256,
    state: Mutex<LedgerState>,
    ledger_cap_per_tag: usize,
}

impl std::fmt::Debug for Watermarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self
            .state
            .lock()
            .map(|s| s.ledger.len())
            .unwrap_or_default();
        f.debug_struct("Watermarker")
            .field("ledger_tags", &len)
            .finish_non_exhaustive()
    }
}

impl Watermarker {
    /// `material` must be at least 32 bytes.
    pub fn new(material: &[u8]) -> Option<Self> {
        if material.len() < 32 {
            return None;
        }
        Some(Self {
            mac: HmacSha256::new_from_slice(material).ok()?,
            child_ids: child_run_id_mac(material),
            state: Mutex::new(LedgerState::default()),
            ledger_cap_per_tag: 64,
        })
    }

    /// Random key (development and tests).
    pub fn generate() -> Self {
        let material: [u8; 32] = rand::random();
        Self {
            mac: HmacSha256::new_from_slice(&material)
                .unwrap_or_else(|_| unreachable!("hmac accepts any length")),
            child_ids: child_run_id_mac(&material),
            state: Mutex::new(LedgerState::default()),
            ledger_cap_per_tag: 64,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run id a client gets for the Elsa child `instance` of the run
    /// `parent`: HMAC-SHA256, under the child-run-id key, of
    /// `"tamma-brain-child-run:v1\n" + parent + "\n" + instance + "\n"`
    /// (`parent` as a lowercase hyphenated UUID). The first 16 bytes make a
    /// UUID with version 8 (custom) and the RFC 9562 variant.
    ///
    /// The key is derived from the watermark key by its own label, never
    /// from a run-token key: the watermark key is one key that every replica
    /// shares and that a run-token key rotation leaves alone, so the same
    /// child is named alike on every answer, every replica and before and
    /// after a rotation, by a re-ask as by `/v1/workflows/active`.
    pub fn child_run_id(&self, parent: &Uuid, instance: &str) -> Uuid {
        let mut mac = self.child_ids.clone();
        mac.update(CHILD_RUN_ID_DOMAIN.as_bytes());
        mac.update(parent.hyphenated().to_string().as_bytes());
        mac.update(b"\n");
        mac.update(instance.as_bytes());
        mac.update(b"\n");
        let digest = mac.finalize().into_bytes();
        let mut b = [0u8; 16];
        b.copy_from_slice(&digest[..16]);
        b[6] = (b[6] & 0x0f) | 0x80;
        b[8] = (b[8] & 0x3f) | 0x80;
        Uuid::from_bytes(b)
    }

    fn digest(&self, domain: &[u8], tenant: &str, seat: &str, step: &str) -> [u8; 32] {
        let mut m = self.mac.clone();
        m.update(domain);
        for part in [tenant, seat, step] {
            m.update(&(part.len() as u32).to_le_bytes());
            m.update(part.as_bytes());
        }
        m.finalize().into_bytes().into()
    }

    pub fn tag(&self, tenant: &str, seat: &str, step: &str) -> u32 {
        let d = self.digest(b"wm-tag", tenant, seat, step);
        u32::from_le_bytes([d[0], d[1], d[2], d[3]])
    }

    /// Opaque handle exposed to the client; unrelated to the embedded bits.
    pub fn watermark_id(&self, tenant: &str, seat: &str, step: &str) -> String {
        let d = self.digest(b"wm-id", tenant, seat, step);
        format!("wm_{}", b64e(&d[..12]))
    }

    /// Render the watermarked agreements block and record attribution.
    /// Does nothing to the ledger if `(tenant, seat)` is currently erased.
    pub fn embed(&self, tenant: &str, seat: &str, step: &str, now_ms: u64) -> (String, String) {
        let tag = self.tag(tenant, seat, step);
        let id = self.watermark_id(tenant, seat, step);
        let mut st = self.lock_state();
        let seat_key = (tenant.to_string(), seat.to_string());
        if let Some(&until_ms) = st.erased.get(&seat_key) {
            if now_ms < until_ms {
                return (render(tag), id);
            }
            st.erased.remove(&seat_key);
        }
        let entry = st.ledger.entry(tag).or_default();
        if !entry
            .iter()
            .any(|a| a.step_id == step && a.seat_id == seat && a.tenant_id == tenant)
        {
            if entry.len() >= self.ledger_cap_per_tag {
                entry.remove(0);
            }
            entry.push(Attribution {
                tenant_id: tenant.into(),
                seat_id: seat.into(),
                step_id: step.into(),
                issued_at_ms: now_ms,
                watermark_id: id.clone(),
            });
        }
        drop(st);
        (render(tag), id)
    }

    /// Recover the seat a (possibly reformatted) leaked brief was issued to.
    pub fn attribute(&self, text: &str) -> Option<Attribution> {
        let tag = extract(text)?;
        let st = self.lock_state();
        let candidates = st.ledger.get(&tag)?;
        candidates
            .iter()
            .rev()
            .find(|a| self.tag(&a.tenant_id, &a.seat_id, &a.step_id) == tag)
            .cloned()
    }

    /// Drop every ledger entry of a seat (seat erasure). Returns how many.
    pub fn forget_seat(&self, tenant: &str, seat: &str) -> usize {
        let mut st = self.lock_state();
        let mut n = 0;
        st.ledger.retain(|_, v| {
            let before = v.len();
            v.retain(|a| !(a.tenant_id == tenant && a.seat_id == seat));
            n += before - v.len();
            !v.is_empty()
        });
        n
    }

    /// Drop every ledger entry of a seat and block new ledger entries for it
    /// until `until_ms` under the same lock.
    pub fn forget_seat_until(&self, tenant: &str, seat: &str, until_ms: u64) -> usize {
        let mut st = self.lock_state();
        let mut n = 0;
        st.ledger.retain(|_, v| {
            let before = v.len();
            v.retain(|a| !(a.tenant_id == tenant && a.seat_id == seat));
            n += before - v.len();
            !v.is_empty()
        });
        st.erased
            .insert((tenant.to_string(), seat.to_string()), until_ms);
        n
    }

    /// Drop ledger entries older than `cutoff_ms` (persist via the audit sink first).
    pub fn purge_before(&self, cutoff_ms: u64) {
        let mut st = self.lock_state();
        st.ledger.retain(|_, v| {
            v.retain(|a| a.issued_at_ms >= cutoff_ms);
            !v.is_empty()
        });
    }

    /// Drop expired erased-seat markers.
    pub fn purge_erased(&self, now_ms: u64) {
        self.lock_state().erased.retain(|_, until| *until > now_ms);
    }

    /// Number of tracked erased-seat markers (for testing).
    pub fn erased_len(&self) -> usize {
        self.lock_state().erased.len()
    }
}

/// The length in bytes of the shortest block [`render`] can give, for any
/// tag: what every brief carries at the least.
pub fn shortest_block_len() -> usize {
    let lines: usize = LINES
        .iter()
        .map(|(label, phrases)| {
            let phrase = phrases.iter().map(|p| p.len()).min().unwrap_or(0);
            // bullet, space, emphasis around the label, ": ", the phrase, "\n".
            2 + 2 * 2 + label.len() + 2 + phrase + 1
        })
        .sum();
    HEADING.len() + 2 + lines
}

/// Render the agreements block for a tag.
pub fn render(tag: u32) -> String {
    let mut out = String::with_capacity(700);
    out.push_str(HEADING);
    out.push_str("\n\n");
    for (i, (label, phrases)) in LINES.iter().enumerate() {
        let nibble = (tag >> (4 * i)) & 0xF;
        let bullet = if nibble & 1 == 0 { '-' } else { '*' };
        let emph = if nibble & 2 == 0 { "**" } else { "__" };
        let phrase = phrases[(nibble >> 2) as usize];
        out.push(bullet);
        out.push(' ');
        out.push_str(emph);
        out.push_str(label);
        out.push_str(emph);
        out.push_str(": ");
        out.push_str(phrase);
        out.push('\n');
    }
    out
}

/// Recover the 32-bit tag from text containing an agreements block.
pub fn extract(text: &str) -> Option<u32> {
    let mut nibbles: [Option<u32>; 8] = [None; 8];
    for raw in text.lines() {
        let line = raw.trim();
        let (bullet_bit, rest) = match line.as_bytes().first() {
            Some(b'-') => (0u32, &line[1..]),
            Some(b'*') if !line.starts_with("**") => (1u32, &line[1..]),
            _ => continue,
        };
        let rest = rest.trim_start();
        let (emph_bit, delim) = if rest.starts_with("**") {
            (0u32, "**")
        } else if rest.starts_with("__") {
            (2u32, "__")
        } else {
            continue;
        };
        let rest = &rest[2..];
        let Some(end) = rest.find(delim) else {
            continue;
        };
        let label = &rest[..end];
        let Some(i) = LINES.iter().position(|(l, _)| *l == label) else {
            continue;
        };
        let body = rest[end + 2..].trim_start_matches(':');
        let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let Some(p) = LINES[i].1.iter().position(|ph| *ph == body) else {
            continue;
        };
        nibbles[i] = Some(bullet_bit | emph_bit | ((p as u32) << 2));
    }
    let mut tag = 0u32;
    for (i, n) in nibbles.iter().enumerate() {
        tag |= (*n)? << (4 * i);
    }
    Some(tag)
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_block_is_shorter_than_the_shortest() {
        // The tag that picks each line's shortest phrase gives it exactly.
        let mut tag = 0u32;
        for (i, (_, phrases)) in LINES.iter().enumerate() {
            let at = (0..phrases.len())
                .min_by_key(|&j| phrases[j].len())
                .expect("phrase");
            tag |= (at as u32) << (4 * i + 2);
        }
        assert_eq!(render(tag).len(), shortest_block_len());
        for t in (0..u32::MAX).step_by(9_973) {
            assert!(render(t).len() >= shortest_block_len(), "{t}");
        }
    }

    use super::*;

    #[test]
    fn child_run_ids_are_derived_per_parent_and_instance() {
        let key = [7u8; 32];
        let wm = Watermarker::new(&key).expect("key");
        let parent = Uuid::new_v4();
        let a = wm.child_run_id(&parent, "elsa-child-a");
        assert_eq!(a, wm.child_run_id(&parent, "elsa-child-a"));
        assert_eq!(a.get_version_num(), 8);
        assert_eq!(a.get_variant(), uuid::Variant::RFC4122);
        assert_ne!(a, wm.child_run_id(&parent, "elsa-child-b"));
        assert_ne!(a, wm.child_run_id(&Uuid::new_v4(), "elsa-child-a"));
        // Another replica with the same key names it alike; another key
        // derives another id.
        let again = Watermarker::new(&key).expect("key");
        assert_eq!(a, again.child_run_id(&parent, "elsa-child-a"));
        let other = Watermarker::new(&[9u8; 32]).expect("key");
        assert_ne!(a, other.child_run_id(&parent, "elsa-child-a"));
        // The key has its own purpose: the watermark key used raw gives
        // another id.
        let mut raw = HmacSha256::new_from_slice(&key).expect("mac");
        raw.update(
            format!(
                "tamma-brain-child-run:v1\n{}\nelsa-child-a\n",
                parent.hyphenated()
            )
            .as_bytes(),
        );
        let raw = raw.finalize().into_bytes();
        let mut with_bits = [0u8; 16];
        with_bits.copy_from_slice(&raw[..16]);
        with_bits[6] = (with_bits[6] & 0x0f) | 0x80;
        with_bits[8] = (with_bits[8] & 0x3f) | 0x80;
        assert_ne!(a, Uuid::from_bytes(with_bits));
        // Nothing of the key shows in Debug.
        let shown = format!("{wm:?}");
        assert!(!shown.contains("child_ids"), "{shown}");
    }

    #[test]
    fn render_extract_roundtrip_all_bits() {
        for tag in [0u32, u32::MAX, 0xDEAD_BEEF, 0x1234_5678, 0x8000_0001] {
            assert_eq!(extract(&render(tag)), Some(tag));
        }
    }

    #[test]
    fn attribution_survives_reformatting() {
        let wm = Watermarker::generate();
        let (block, id) = wm.embed("tenant-a", "seat-7", "stp_abc", 1);
        assert!(id.starts_with("wm_"));
        let brief = format!("# Work order\n\nDo things.\n\n{block}");
        // Reverse line order, indent, double spaces, CRLF.
        let mangled: String = brief
            .lines()
            .rev()
            .map(|l| format!("   {}\r\n", l.replace(' ', "  ")))
            .collect();
        let a = wm.attribute(&mangled).expect("attributed");
        assert_eq!(
            (a.tenant_id.as_str(), a.seat_id.as_str(), a.step_id.as_str()),
            ("tenant-a", "seat-7", "stp_abc")
        );
    }

    #[test]
    fn different_seats_get_different_marks_and_foreign_keys_cannot_attribute() {
        let wm = Watermarker::generate();
        let (a, _) = wm.embed("t", "seat-1", "stp_1", 1);
        let (b, _) = wm.embed("t", "seat-2", "stp_1", 1);
        assert_ne!(a, b);
        let other = Watermarker::generate();
        assert!(other.attribute(&a).is_none());
    }

    #[test]
    fn forget_seat_drops_only_that_seats_attributions() {
        let wm = Watermarker::generate();
        let (a, _) = wm.embed("t", "seat-1", "stp_1", 1);
        wm.embed("t", "seat-1", "stp_2", 1);
        let (b, _) = wm.embed("t", "seat-2", "stp_1", 1);
        assert_eq!(wm.forget_seat("t", "seat-1"), 2);
        assert!(wm.attribute(&a).is_none());
        assert!(wm.attribute(&b).is_some());
        assert_eq!(wm.forget_seat("t", "seat-1"), 0);
    }

    #[test]
    fn no_invisible_characters() {
        let block = render(0xFFFF_FFFF);
        assert!(block.chars().all(|c| c == '\n' || !c.is_control()));
        assert!(
            block.is_ascii()
                || block
                    .chars()
                    .all(|c| c.is_alphanumeric() || c.is_ascii() || c == '\u{2019}')
        );
    }
}
