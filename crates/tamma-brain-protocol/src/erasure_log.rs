//! The seat-erasure log: a record of every completed `POST /v1/seats/erase`,
//! kept outside the backed-up stores so a restore can repeat each erasure
//! made after the backup (see `docs/BACKUPS.md`).
//!
//! This is an internal contract between its writer, the edge router
//! (`tamma-brain-router`, one Workers KV entry per completed erase), and its
//! reader, the gateway's `tamma-brain-server erase-seats` replay. It is not
//! part of the client wire contract.
//!
//! An entry holds only opaque ids and a time: the key is
//! `erase/<ms>/<tenant_id>/<seat_id>`, `<ms>` being the Unix time in
//! milliseconds, zero-padded to [`MS_DIGITS`] digits so keys sort by time. The
//! value is `1`. Ids are those the erase endpoint accepts (ASCII
//! alphanumerics and `-_.:`, at most [`crate::limits::MAX_ID_CHARS`]), so `/`
//! never appears inside one.

use crate::limits::MAX_ID_CHARS;

/// Every entry's key starts with this.
pub const KEY_PREFIX: &str = "erase/";

/// A GitHub disconnect (`DELETE /v2/github/installations`), otherwise the
/// same form: `github-disconnect/<ms>/<tenant_id>/<seat_id>`.
pub const DISCONNECT_PREFIX: &str = "github-disconnect/";

/// What an entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The whole seat was erased.
    Erase,
    /// Only the seat's GitHub connection was deleted.
    GitHubDisconnect,
}

/// Width of the zero-padded millisecond timestamp in a key.
pub const MS_DIGITS: usize = 13;

/// How long an entry is kept: 30 days, the backups' lifetime (the R2
/// lifecycle rule on `tamma-backups`). A backup older than this is not fully
/// covered by the log; the replay refuses it.
pub const RETENTION_S: u64 = 30 * 24 * 60 * 60;

/// An id the erase endpoint accepts (the gateway's and Lite's rule).
pub fn is_valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// The log key for an erase completed at `erased_at_ms`, or `None` for ids
/// the erase endpoint would refuse, or a time beyond [`MS_DIGITS`] digits.
pub fn key(erased_at_ms: u64, tenant_id: &str, seat_id: &str) -> Option<String> {
    entry_key(Kind::Erase, erased_at_ms, tenant_id, seat_id)
}

/// The log key for an entry of `kind` (see [`key`]).
pub fn entry_key(kind: Kind, erased_at_ms: u64, tenant_id: &str, seat_id: &str) -> Option<String> {
    if !is_valid_id(tenant_id) || !is_valid_id(seat_id) || erased_at_ms >= 10u64.pow(13) {
        return None;
    }
    Some(format!(
        "{}{erased_at_ms:0width$}/{tenant_id}/{seat_id}",
        match kind {
            Kind::Erase => KEY_PREFIX,
            Kind::GitHubDisconnect => DISCONNECT_PREFIX,
        },
        width = MS_DIGITS
    ))
}

/// One parsed log entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub erased_at_ms: u64,
    pub tenant_id: String,
    pub seat_id: String,
}

/// Parse a log key; `None` if it is not exactly the form [`entry_key`] writes.
pub fn parse_key(k: &str) -> Option<Entry> {
    let (kind, rest) = match k.strip_prefix(KEY_PREFIX) {
        Some(rest) => (Kind::Erase, rest),
        None => (Kind::GitHubDisconnect, k.strip_prefix(DISCONNECT_PREFIX)?),
    };
    let mut parts = rest.split('/');
    let (ms, tenant, seat) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || ms.len() != MS_DIGITS || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !is_valid_id(tenant) || !is_valid_id(seat) {
        return None;
    }
    Some(Entry {
        kind,
        erased_at_ms: ms.parse().ok()?,
        tenant_id: tenant.to_owned(),
        seat_id: seat.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disconnect_is_not_an_erase() {
        let k = entry_key(Kind::GitHubDisconnect, 5, "t", "s").expect("key");
        assert_eq!(k, "github-disconnect/0000000000005/t/s");
        assert_eq!(parse_key(&k).expect("parse").kind, Kind::GitHubDisconnect);
        let erase = key(5, "t", "s").expect("key");
        assert_eq!(parse_key(&erase).expect("parse").kind, Kind::Erase);
    }

    #[test]
    fn keys_round_trip_and_sort_by_time() {
        let a = key(1_700_000_000_000, "t-1", "seat:a.b_c").expect("key");
        assert_eq!(a, "erase/1700000000000/t-1/seat:a.b_c");
        let e = parse_key(&a).expect("parse");
        assert_eq!(e.erased_at_ms, 1_700_000_000_000);
        assert_eq!(
            (e.tenant_id.as_str(), e.seat_id.as_str()),
            ("t-1", "seat:a.b_c")
        );
        let early = key(999, "t", "s").expect("padded");
        assert_eq!(early, "erase/0000000000999/t/s");
        assert!(early < a, "keys sort by time");
        // The longest ids still fit a Workers KV key (512 bytes).
        let id = "x".repeat(MAX_ID_CHARS);
        assert!(key(9_999_999_999_999, &id, &id).expect("long").len() <= 512);
    }

    #[test]
    fn bad_ids_and_times_make_no_key() {
        for (t, s) in [
            ("", "s"),
            ("t", ""),
            ("a/b", "s"),
            ("t", "s/x"),
            ("t", "s t"),
        ] {
            assert_eq!(key(1, t, s), None, "{t:?} {s:?}");
        }
        assert_eq!(key(1, &"x".repeat(MAX_ID_CHARS + 1), "s"), None);
        assert_eq!(key(10u64.pow(13), "t", "s"), None);
    }

    #[test]
    fn only_exact_keys_parse() {
        for k in [
            "",
            "erase/",
            "erase/1/t/s",
            "erase/000000000000x/t/s",
            "erase/0000000000001/t",
            "erase/0000000000001/t/s/extra",
            "erase/0000000000001//s",
            "Erase/0000000000001/t/s",
            "other/0000000000001/t/s",
        ] {
            assert_eq!(parse_key(k), None, "{k:?}");
        }
    }
}
