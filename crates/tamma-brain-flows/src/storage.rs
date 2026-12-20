//! Storage changes stay additive, so a rolled-back gateway can read what a
//! newer one wrote.

use serde_json::json;
use tamma_brain_lite::sql_schema::SCHEMA;

/// The exported seat storage schema, compared across revisions.
pub const STORAGE_SCHEMA_PATH: &str = "schemas/storage/v1/lite-sqlite.json";

/// Statements that only ever add and are safe to run on every start.
const ADDITIVE: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS ",
    "CREATE INDEX IF NOT EXISTS ",
    "CREATE VIEW IF NOT EXISTS ",
    "CREATE TRIGGER IF NOT EXISTS ",
    "INSERT OR IGNORE INTO ",
];

pub fn export() -> String {
    let v = json!({
        "generated_by": "cargo run -p tamma-brain-flows -- export",
        "statements": SCHEMA,
    });
    let mut s = serde_json::to_string_pretty(&v).unwrap_or_default();
    s.push('\n');
    s
}

/// The statements of an exported schema file.
pub fn statements(text: &[u8]) -> Result<Vec<String>, String> {
    let v: serde_json::Value =
        serde_json::from_slice(text).map_err(|e| format!("{STORAGE_SCHEMA_PATH}: {e}"))?;
    serde_json::from_value(v["statements"].clone())
        .map_err(|e| format!("{STORAGE_SCHEMA_PATH}: {e}"))
}

/// What in `head` is not an addition to `base`.
pub fn not_additive(base: &[String], head: &[String]) -> Vec<String> {
    let gone = base
        .iter()
        .filter(|s| !head.contains(s))
        .map(|s| format!("changed or removed: {s}"));
    let unsafe_new = head
        .iter()
        .filter(|s| !base.contains(s))
        .filter(|s| !ADDITIVE.iter().any(|p| s.starts_with(p)))
        .map(|s| format!("not an additive statement: {s}"));
    gone.chain(unsafe_new).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_additions_pass() {
        let base = statements(export().as_bytes()).expect("export");
        assert!(!base.is_empty());
        assert!(
            not_additive(&[], &base).is_empty(),
            "today's schema is additive"
        );
        let mut more = base.clone();
        more.push("CREATE TABLE IF NOT EXISTS extra (k TEXT PRIMARY KEY)".into());
        assert!(not_additive(&base, &more).is_empty());
        let mut edited = base.clone();
        edited[0] = edited[0].replace("TEXT NOT NULL", "BLOB");
        assert_eq!(not_additive(&base, &edited).len(), 1);
        assert_eq!(not_additive(&base, &base[1..]).len(), 1);
        for bad in [
            "DROP TABLE runs",
            "ALTER TABLE runs RENAME TO r",
            "DELETE FROM runs",
        ] {
            let mut h = base.clone();
            h.push(bad.into());
            assert_eq!(not_additive(&base, &h).len(), 1, "{bad}");
        }
    }
}
