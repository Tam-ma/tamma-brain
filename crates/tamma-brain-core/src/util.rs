//! Small shared helpers: encoding, hashing, constant-time comparison and
//! bounded text sanitisation.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn b64e(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn b64d(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.as_bytes()).ok()
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// Constant-time equality for byte strings (length is not secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Strip control characters (except newline/tab), neutralise template braces
/// and truncate to `max_chars` characters.
pub fn sanitize_text(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars * 4));
    for (n, c) in input.chars().enumerate() {
        if n >= max_chars {
            break;
        }
        match c {
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            // Zero-width / bidi controls could smuggle hidden content.
            '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FEFF}' => {}
            c => out.push(c),
        }
    }
    while out.contains("{{") || out.contains("}}") {
        out = out.replace("{{", "{ {").replace("}}", "} }");
    }
    out
}

/// Single-line variant of [`sanitize_text`].
pub fn sanitize_line(input: &str, max_chars: usize) -> String {
    sanitize_text(input, max_chars)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn is_valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= tamma_brain_protocol::limits::MAX_ID_CHARS
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

pub fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_neutralises_template_syntax_and_controls() {
        let s = sanitize_text("a{{{issue.title}}}b\u{0007}\u{200B}c", 100);
        assert!(!s.contains("{{") && !s.contains("}}"));
        assert!(!s.contains('\u{0007}') && !s.contains('\u{200B}'));
    }

    #[test]
    fn sanitize_truncates_by_chars() {
        assert_eq!(sanitize_text("héllo", 2), "hé");
    }

    #[test]
    fn ids() {
        assert!(is_valid_id("issue-to-pr"));
        assert!(!is_valid_id("../etc"));
        assert!(!is_valid_id(""));
    }

    #[test]
    fn ids_match_the_erasure_log_rule() {
        let long = "x".repeat(tamma_brain_protocol::limits::MAX_ID_CHARS + 1);
        for s in [
            "a",
            "t-1",
            "s:a.b_c",
            "",
            "a/b",
            "a b",
            "é",
            "../x",
            long.as_str(),
        ] {
            assert_eq!(
                is_valid_id(s),
                tamma_brain_protocol::erasure_log::is_valid_id(s),
                "{s:?}"
            );
        }
    }
}
