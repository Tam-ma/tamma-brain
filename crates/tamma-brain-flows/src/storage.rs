//! Storage changes stay additive, so a rolled-back gateway can read what a
//! newer one wrote.

use std::collections::BTreeSet;

use serde_json::json;
use tamma_brain_lite::sql_schema::SCHEMA;

/// The exported seat storage schema, compared across revisions.
pub const STORAGE_SCHEMA_PATH: &str = "schemas/storage/v1/lite-sqlite.json";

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

/// What in `head` is not an addition to `base`: the base's statements stay
/// first, in order, and what follows creates tables or indexes under new
/// names, or fills a table that is itself new.
///
/// Anything else (a trigger, say) can change what an older gateway reads, so
/// it needs a decision and a change here. `scripts/check-storage-upgrade.py`
/// runs the statements on a real SQLite.
pub fn not_additive(base: &[String], head: &[String]) -> Vec<String> {
    if !head.starts_with(base) {
        return vec![
            "the existing statements changed, moved or went; only add new ones at the end".into(),
        ];
    }
    let mut names: BTreeSet<String> = base.iter().filter_map(|s| created(s)).collect();
    let mut new_tables = BTreeSet::new();
    let mut out = Vec::new();
    for s in &head[base.len()..] {
        let w = words(s);
        let one = !s.contains(';') && !s.contains("--") && !s.contains("/*");
        let create =
            |kind: &str| w.starts_with(&["CREATE", kind, "IF", "NOT", "EXISTS"].map(String::from));
        let ok = if create("TABLE") || create("INDEX") {
            let fresh = created(s).is_some_and(|n| names.insert(n));
            if create("TABLE") {
                new_tables.extend(created(s));
            }
            fresh
        } else if w.starts_with(&["INSERT", "OR", "IGNORE", "INTO"].map(String::from)) {
            w.get(4).is_some_and(|t| new_tables.contains(t))
        } else {
            false
        };
        if !ok || !one {
            out.push(format!("not an additive statement: {s}"));
        }
    }
    out
}

/// Upper-case words, split at anything that is not part of a name.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect()
}

/// The name a `CREATE <kind> IF NOT EXISTS <name>` statement creates.
fn created(s: &str) -> Option<String> {
    let w = words(s);
    (w.first()? == "CREATE" && w.get(2)? == "IF")
        .then(|| w.get(5).cloned())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_additions_at_the_end_pass() {
        let base = statements(export().as_bytes()).expect("export");
        let table = "CREATE TABLE IF NOT EXISTS extra (k TEXT PRIMARY KEY)";
        let with = |add: &[&str]| {
            let mut h = base.clone();
            h.extend(add.iter().map(|s| s.to_string()));
            not_additive(&base, &h).len()
        };
        assert_eq!(with(&[]), 0);
        assert_eq!(with(&[table]), 0);
        assert_eq!(
            with(&["CREATE INDEX IF NOT EXISTS runs_at ON runs (at)"]),
            0
        );
        assert_eq!(
            with(&[
                table,
                "INSERT OR IGNORE INTO extra (k) SELECT run_id FROM runs"
            ]),
            0
        );
        for bad in [
            "DROP TABLE runs",
            "ALTER TABLE runs RENAME TO r",
            "DELETE FROM runs",
            // An upsert and a backfill into a table that already has rows.
            "INSERT OR IGNORE INTO runs (run_id, n, at) VALUES ('a', 1, 1) ON CONFLICT (run_id) DO UPDATE SET n = 0",
            "INSERT OR IGNORE INTO runs (run_id, n, at) VALUES ('a', 1, 1)",
            "CREATE TRIGGER IF NOT EXISTS t AFTER INSERT ON runs BEGIN DELETE FROM meta; END",
            "CREATE UNIQUE INDEX IF NOT EXISTS u ON runs (n)",
            "CREATE TABLE IF NOT EXISTS extra (k TEXT); DROP TABLE runs",
            // Silently does nothing: the table exists with other columns.
            "CREATE TABLE IF NOT EXISTS runs (run_id TEXT, other TEXT)",
        ] {
            assert_eq!(with(&[bad]), 1, "{bad}");
        }
        let mut moved = base.clone();
        moved.swap(0, base.len() - 1);
        let mut edited = base.clone();
        edited[0] = edited[0].replace("TEXT NOT NULL", "BLOB");
        for h in [&moved[..], &edited[..], &base[1..]] {
            assert_eq!(not_additive(&base, h).len(), 1);
        }
    }
}
