//! The SQLite schema of a seat's storage, run in order on every start.
//!
//! Storage changes are additive, so a rolled-back gateway still reads what a
//! newer one wrote: statements are only added, never edited or removed.
//! `tamma-brain-flows storage --base <rev>` checks this against the exported
//! `schemas/storage/v1/lite-sqlite.json`.

pub const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS devices (id TEXT PRIMARY KEY, key TEXT NOT NULL, revoked_at REAL)",
    "CREATE TABLE IF NOT EXISTS dpop (id TEXT PRIMARY KEY, exp REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS idem (k TEXT PRIMARY KEY, fp TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS hwm (scope TEXT PRIMARY KEY, seq REAL NOT NULL, at REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS runs (run_id TEXT PRIMARY KEY, n REAL NOT NULL, at REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS run_events (run_id TEXT NOT NULL, seq REAL NOT NULL, ev TEXT NOT NULL, PRIMARY KEY (run_id, seq))",
    // A run's start time, for the max-age cap. A separate table so objects
    // created before it need no migration; a run without a row here (one
    // started before this table existed) falls back to its last activity.
    "CREATE TABLE IF NOT EXISTS run_starts (run_id TEXT PRIMARY KEY, started REAL NOT NULL)",
    // Monotonic last assigned event sequence per run (no event payload). Kept
    // until HWM retention (`hwm_ms`, 48h > 47h event payload purge) so a later
    // event (such as `run.finished`) never restarts at 1 and existing client
    // `after_seq` cursors still observe it, while dead runs are pruned by alarm.
    "CREATE TABLE IF NOT EXISTS run_event_seq (run_id TEXT PRIMARY KEY, seq REAL NOT NULL, at REAL NOT NULL)",
    // Backfill existing runs on upgrade before any alarm purge can drop `runs`.
    "INSERT OR IGNORE INTO run_event_seq (run_id, seq, at) SELECT run_id, n, at FROM runs",
    // Single-statement atomic `(hwm, idem)` claim view + trigger: SQLite runs
    // the entire `INSTEAD OF INSERT` trigger inside one implicit statement
    // transaction, rolling back both `hwm` and `idem` on any conflict or error.
    "CREATE VIEW IF NOT EXISTS idem_claim AS \
     SELECT '' AS k, '' AS fp, '' AS body, 0.0 AS at, '' AS scope, 0.0 AS step_seq, 0.0 AS target_hwm WHERE 0",
    "CREATE TRIGGER IF NOT EXISTS idem_claim_insert \
     INSTEAD OF INSERT ON idem_claim \
     BEGIN \
       SELECT RAISE(ABORT, 'hwm_conflict') \
       WHERE EXISTS (SELECT 1 FROM hwm WHERE scope = NEW.scope AND seq >= NEW.step_seq); \
       INSERT INTO hwm (scope, seq, at) VALUES (NEW.scope, NEW.target_hwm, NEW.at) \
       ON CONFLICT(scope) DO UPDATE SET seq = MAX(seq, excluded.seq), at = excluded.at; \
       INSERT OR REPLACE INTO idem (k, fp, body, at) VALUES (NEW.k, NEW.fp, NEW.body, NEW.at); \
     END",
    // The stage prompts a run pinned at its start (engine 6), by hash;
    // kept until the run's maximum age from `at`.
    "CREATE TABLE IF NOT EXISTS run_prompts (run_id TEXT PRIMARY KEY, pins TEXT NOT NULL, at REAL NOT NULL)",
    // What a run goes on with after its client lost the last answer
    // (`storage::RunHeadRow`).
    "CREATE TABLE IF NOT EXISTS run_heads (run_id TEXT PRIMARY KEY, token TEXT NOT NULL, since REAL NOT NULL, began REAL NOT NULL, at REAL NOT NULL, waits REAL NOT NULL, parent TEXT, ended TEXT)",
];

/// Before a statement: `held`, the runs a purge leaves alone: one that waits
/// for a person, every run above it, and every run below those, since the run
/// above needs the result of each, and an ended one's proof. A run below one
/// that is over is not among them.
pub const HELD: &str = "WITH RECURSIVE \
     live(id) AS (SELECT run_id FROM run_heads WHERE parent IS NULL AND ended IS NULL \
       UNION SELECT h.run_id FROM run_heads h JOIN live ON h.parent = live.id WHERE h.ended IS NULL), \
     above(id) AS (SELECT run_id FROM run_heads WHERE waits = 1 AND run_id IN (SELECT id FROM live) \
       UNION SELECT h.parent FROM run_heads h JOIN above ON h.run_id = above.id WHERE h.parent IS NOT NULL), \
     held(id) AS (SELECT id FROM above \
       UNION SELECT h.run_id FROM run_heads h JOIN held ON h.parent = held.id \
       JOIN run_heads p ON p.run_id = held.id WHERE p.ended IS NULL)";
