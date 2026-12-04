//! [`SeatStorage`] over a Durable Object's SQLite storage.
//!
//! A Durable Object runs one request's synchronous code at a time and the
//! seat service never awaits while it uses storage, so each request's reads
//! and writes are atomic for the seat. Storage errors fail closed on the
//! security paths: a proof id that cannot be recorded is treated as replayed,
//! a high-water mark that cannot be read as "already answered", an answer that
//! cannot be cached as a conflict, and an unreadable seat binding, start count
//! or channel seq as unavailable. Device counts read as "full" on error.

use serde::Deserialize;
use tamma_brain_core::auth::ERASED_SEAT_MARKER;
use tamma_brain_lite::{
    retention::{Retention, ERASE_AT_KEY},
    storage::{IdemRow, SeatStorage, StorageError},
};
use tamma_brain_protocol::{limits::MAX_RUN_EVENTS, RunEvent};
use worker::{console_error, SqlStorage, SqlStorageValue as V};

const SCHEMA: &[&str] = &[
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
];

pub struct SqlSeatStorage {
    sql: SqlStorage,
}

fn num(v: u64) -> V {
    // Every value stored here (ms timestamps, counters) is far below 2^53.
    V::Float(v as f64)
}

fn s(v: &str) -> V {
    V::String(v.to_string())
}

#[derive(Deserialize)]
struct One<T> {
    v: T,
}

#[derive(Deserialize)]
struct Counts {
    active: f64,
    revoked: f64,
}

#[derive(Deserialize)]
struct IdemSql {
    fp: String,
    body: String,
    at: f64,
}

impl SqlSeatStorage {
    pub fn new(sql: SqlStorage) -> worker::Result<Self> {
        for stmt in SCHEMA {
            sql.exec(stmt, None)?;
        }
        Ok(Self { sql })
    }

    fn exec(&self, q: &str, b: Vec<V>) -> bool {
        match self.sql.exec(q, b) {
            Ok(_) => true,
            Err(e) => {
                console_error!("seat storage write failed: {e}");
                false
            }
        }
    }

    fn first<T: serde::de::DeserializeOwned>(&self, q: &str, b: Vec<V>) -> Result<Option<T>, ()> {
        match self.sql.exec(q, b).and_then(|c| c.to_array::<T>()) {
            Ok(mut rows) => Ok(if rows.is_empty() {
                None
            } else {
                Some(rows.swap_remove(0))
            }),
            Err(e) => {
                console_error!("seat storage read failed: {e}");
                Err(())
            }
        }
    }
}

impl SeatStorage for SqlSeatStorage {
    fn bound_seat(&self) -> Result<Option<String>, StorageError> {
        self.meta_get("seat")
    }
    fn bind_seat(&self, seat_key: &str) -> bool {
        // First writer wins; anyone else finds a different seat and fails.
        self.exec(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('seat', ?)",
            vec![s(seat_key)],
        ) && matches!(self.meta_get("seat"), Ok(Some(ref v)) if v == seat_key)
    }

    fn device_key(&self, device_id: &str) -> Option<[u8; 32]> {
        self.first::<One<String>>(
            "SELECT key AS v FROM devices WHERE id = ? AND revoked_at IS NULL",
            vec![s(device_id)],
        )
        .ok()
        .flatten()
        .and_then(|r| hex::decode(r.v).ok())
        .and_then(|b| b.try_into().ok())
    }
    fn device_counts(&self) -> (u32, u32) {
        match self.first::<Counts>(
            "SELECT COALESCE(SUM(revoked_at IS NULL), 0) AS active, COALESCE(SUM(revoked_at IS NOT NULL), 0) AS revoked FROM devices",
            vec![],
        ) {
            Ok(Some(c)) => (c.active as u32, c.revoked as u32),
            Ok(None) => (0, 0),
            // Unknown: report "full" so no device is added on a read failure.
            Err(()) => (u32::MAX, u32::MAX),
        }
    }
    fn device_is_revoked(&self, device_id: &str) -> bool {
        !matches!(
            self.first::<One<String>>(
                "SELECT id AS v FROM devices WHERE id = ? AND revoked_at IS NOT NULL",
                vec![s(device_id)],
            ),
            Ok(None)
        )
    }
    fn seat_erased(&self) -> Result<bool, StorageError> {
        self.first::<One<String>>(
            "SELECT id AS v FROM devices WHERE id = ? AND revoked_at IS NOT NULL",
            vec![s(ERASED_SEAT_MARKER)],
        )
        .map(|r| r.is_some())
        .map_err(|()| StorageError)
    }
    fn device_insert(&self, device_id: &str, key: [u8; 32], _now_ms: u64) {
        self.exec(
            "INSERT OR IGNORE INTO devices (id, key, revoked_at) VALUES (?, ?, NULL)",
            vec![s(device_id), s(&hex::encode(key))],
        );
    }
    fn device_revoke(&self, device_id: &str, now_ms: u64) -> bool {
        if self.device_key(device_id).is_none() {
            return false;
        }
        self.exec(
            "UPDATE devices SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
            vec![num(now_ms.max(1)), s(device_id)],
        )
    }

    fn replay_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        let id = hex::encode(id);
        match self.first::<One<f64>>("SELECT exp AS v FROM dpop WHERE id = ?", vec![s(&id)]) {
            Ok(Some(r)) if r.v as u64 > now_ms => false,
            Ok(_) => self.exec(
                "INSERT OR REPLACE INTO dpop (id, exp) VALUES (?, ?)",
                vec![s(&id), num(expires_at_ms)],
            ),
            Err(()) => false,
        }
    }

    fn idem_get(&self, key: &str) -> Option<IdemRow> {
        let r = self
            .first::<IdemSql>("SELECT fp, body, at FROM idem WHERE k = ?", vec![s(key)])
            .ok()
            .flatten()?;
        Some(IdemRow {
            fingerprint: hex::decode(r.fp).ok()?.try_into().ok()?,
            body: r.body.into_bytes(),
            stored_at_ms: r.at as u64,
        })
    }
    fn idem_put(&self, key: &str, row: IdemRow) -> bool {
        let Ok(body) = String::from_utf8(row.body) else {
            console_error!("idempotent body is not UTF-8; not cached");
            return false;
        };
        self.exec(
            "INSERT OR REPLACE INTO idem (k, fp, body, at) VALUES (?, ?, ?, ?)",
            vec![
                s(key),
                s(&hex::encode(row.fingerprint)),
                V::String(body),
                num(row.stored_at_ms),
            ],
        )
    }
    fn hwm_get(&self, scope: &str) -> Option<u32> {
        match self.first::<One<f64>>("SELECT seq AS v FROM hwm WHERE scope = ?", vec![s(scope)]) {
            Ok(r) => r.map(|r| r.v as u32),
            Err(()) => Some(u32::MAX),
        }
    }
    fn hwm_put(&self, scope: &str, step_seq: u32, now_ms: u64) -> bool {
        self.exec(
            "INSERT INTO hwm (scope, seq, at) VALUES (?, ?, ?) \
             ON CONFLICT(scope) DO UPDATE SET seq = MAX(seq, excluded.seq), at = excluded.at",
            vec![s(scope), num(step_seq.into()), num(now_ms)],
        )
    }
    fn idem_claim_step(
        &self,
        key: &str,
        row: IdemRow,
        scope: &str,
        step_seq: u32,
        target_hwm: u32,
    ) -> bool {
        let Ok(body) = String::from_utf8(row.body) else {
            console_error!("idempotent body is not UTF-8; not cached");
            return false;
        };
        self.exec(
            "INSERT INTO idem_claim (k, fp, body, at, scope, step_seq, target_hwm) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                s(key),
                s(&hex::encode(row.fingerprint)),
                V::String(body),
                num(row.stored_at_ms),
                s(scope),
                num(step_seq.into()),
                num(target_hwm.into()),
            ],
        )
    }

    fn event_append(&self, run_id: &str, event: &RunEvent, now_ms: u64) -> Option<u32> {
        let n = match self.first::<One<Option<f64>>>(
            "SELECT MAX(v) AS v FROM ( \
               SELECT n AS v FROM runs WHERE run_id = ? \
               UNION ALL SELECT seq AS v FROM run_event_seq WHERE run_id = ?)",
            vec![s(run_id), s(run_id)],
        ) {
            Ok(r) => r.and_then(|o| o.v).map_or(0, |v| v as u32),
            Err(()) => return None,
        };
        let seq = n.checked_add(1)?;
        let mut ev = event.clone();
        ev.seq = seq;
        let json = serde_json::to_string(&ev).ok()?;
        // Count first: if the event write then fails, the next append skips a
        // seq instead of overwriting one a reader may already have seen.
        let mut ok = self.exec(
            "INSERT OR REPLACE INTO run_event_seq (run_id, seq, at) VALUES (?, ?, ?)",
            vec![s(run_id), num(seq.into()), num(now_ms)],
        ) && self.exec(
            "INSERT OR REPLACE INTO runs (run_id, n, at) VALUES (?, ?, ?)",
            vec![s(run_id), num(seq.into()), num(now_ms)],
        ) && self.exec(
            "INSERT OR IGNORE INTO run_starts (run_id, started) VALUES (?, ?)",
            vec![s(run_id), num(now_ms)],
        ) && self.exec(
            "INSERT INTO run_events (run_id, seq, ev) VALUES (?, ?, ?)",
            vec![s(run_id), num(seq.into()), V::String(json)],
        );
        // Bound stored rows to `MAX_RUN_EVENTS` while preserving `seq = 1`
        // (`run.started`) and the latest events (including waits and `run.finished`).
        if ok && seq > MAX_RUN_EVENTS as u32 {
            let prune_through = seq - (MAX_RUN_EVENTS as u32 - 1);
            ok = self.exec(
                "DELETE FROM run_events WHERE run_id = ? AND seq > 1 AND seq <= ?",
                vec![s(run_id), num(prune_through.into())],
            );
        }
        ok.then_some(seq)
    }
    fn events_after(&self, run_id: &str, after_seq: u32) -> Vec<RunEvent> {
        match self
            .sql
            .exec(
                "SELECT ev AS v FROM run_events WHERE run_id = ? AND seq > ? ORDER BY seq",
                vec![s(run_id), num(after_seq.into())],
            )
            .and_then(|c| c.to_array::<One<String>>())
        {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| serde_json::from_str(&r.v).ok())
                .collect(),
            Err(e) => {
                console_error!("seat storage read failed: {e}");
                Vec::new()
            }
        }
    }

    fn meta_get(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.first::<One<String>>("SELECT v FROM meta WHERE k = ?", vec![s(key)])
            .map(|r| r.map(|r| r.v))
            .map_err(|()| StorageError)
    }
    fn meta_put(&self, key: &str, value: &str) -> bool {
        self.exec(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)",
            vec![s(key), s(value)],
        )
    }

    fn erase(&self, now_ms: u64) -> Result<usize, StorageError> {
        let active = match self.first::<Counts>(
            "SELECT COALESCE(SUM(revoked_at IS NULL), 0) AS active, 0.0 AS revoked FROM devices",
            vec![],
        ) {
            Ok(c) => c.map_or(0, |c| c.active as usize),
            Err(()) => return Err(StorageError),
        };
        let at = num(now_ms.max(1));
        // Every statement must succeed; on any failure the caller answers
        // 5xx and the erase is retried (each statement is idempotent).
        let ok = self.exec(
            "UPDATE devices SET key = '', revoked_at = COALESCE(revoked_at, ?)",
            vec![at.clone()],
        ) && self.exec(
            "INSERT OR REPLACE INTO devices (id, key, revoked_at) VALUES (?, '', ?)",
            vec![s(ERASED_SEAT_MARKER), at],
        ) && self.exec("DELETE FROM idem", vec![])
            && self.exec("DELETE FROM hwm", vec![])
            && self.exec("DELETE FROM run_events", vec![])
            && self.exec("DELETE FROM runs", vec![])
            && self.exec("DELETE FROM run_starts", vec![])
            && self.exec("DELETE FROM run_event_seq", vec![])
            && self.exec("DELETE FROM dpop", vec![])
            && self.exec(
                // Keep the seat binding and a readable erase time; a corrupt
                // erase time (not all digits) is replaced below.
                "DELETE FROM meta WHERE k <> 'seat' \
                 AND NOT (k = ? AND v <> '' AND v NOT GLOB '*[^0-9]*')",
                vec![s(ERASE_AT_KEY)],
            )
            // Last, so a pending erase is marked only once the rows are gone.
            // OR IGNORE: a repeated erase keeps the first time, never later.
            && self.exec(
                "INSERT OR IGNORE INTO meta (k, v) VALUES (?, ?)",
                vec![
                    s(ERASE_AT_KEY),
                    s(&now_ms
                        .saturating_add(tamma_brain_core::auth::SEAT_ERASE_GRACE_MS)
                        .to_string()),
                ],
            );
        if ok {
            Ok(active)
        } else {
            Err(StorageError)
        }
    }

    fn purge(&self, now_ms: u64, r: &Retention) -> bool {
        let now = num(now_ms);
        // A row expires at its time + its lifetime; delete it once that is
        // at or before `now`.
        let cut = |ms: u64| num(now_ms.saturating_sub(ms));
        self.exec("DELETE FROM dpop WHERE exp <= ?", vec![now])
            & self.exec("DELETE FROM idem WHERE at <= ?", vec![cut(r.idem_ttl_ms)])
            & self.exec("DELETE FROM hwm WHERE at <= ?", vec![cut(r.hwm_ms)])
            & self.exec(
                "DELETE FROM runs WHERE at <= ? OR run_id IN \
                 (SELECT run_id FROM run_starts WHERE started <= ?)",
                vec![cut(r.run_idle_ms), cut(r.run_max_age_ms)],
            )
            // Events and start times of runs gone above (or orphaned by an
            // earlier failed purge).
            & self.exec(
                "DELETE FROM run_events WHERE run_id NOT IN (SELECT run_id FROM runs)",
                vec![],
            )
            & self.exec(
                "DELETE FROM run_starts WHERE run_id NOT IN (SELECT run_id FROM runs)",
                vec![],
            )
            & self.exec("DELETE FROM run_event_seq WHERE at <= ?", vec![cut(r.hwm_ms)])
    }

    fn next_expiry(&self, r: &Retention) -> Result<Option<u64>, StorageError> {
        self.first::<One<Option<f64>>>(
            "SELECT MIN(e) AS v FROM ( \
               SELECT MIN(r.at + ?, COALESCE(s.started, r.at) + ?) AS e \
                 FROM runs r LEFT JOIN run_starts s ON s.run_id = r.run_id \
               UNION ALL SELECT at + ? AS e FROM hwm \
               UNION ALL SELECT at + ? AS e FROM run_event_seq \
               UNION ALL SELECT at + ? AS e FROM idem)",
            vec![
                num(r.run_idle_ms),
                num(r.run_max_age_ms),
                num(r.hwm_ms),
                num(r.hwm_ms),
                num(r.idem_ttl_ms),
            ],
        )
        .map(|row| row.and_then(|o| o.v).map(|v| v as u64))
        .map_err(|()| StorageError)
    }
}
