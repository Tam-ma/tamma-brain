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
    sql_schema::{HELD, SCHEMA},
    storage::{Claim, IdemRow, RunHeadRow, SeatStorage, StorageError},
};
use tamma_brain_protocol::{limits::MAX_RUN_EVENTS, RunEvent};
use worker::{console_error, SqlStorage, SqlStorageValue as V};

#[derive(Deserialize)]
struct HeadSql {
    token: String,
    since: f64,
    began: f64,
    at: f64,
    waits: f64,
    parent: Option<String>,
    ended: Option<String>,
}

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

    fn idem_get(&self, key: &str) -> Result<Option<IdemRow>, StorageError> {
        let Some(r) = self
            .first::<IdemSql>("SELECT fp, body, at FROM idem WHERE k = ?", vec![s(key)])
            .map_err(|()| StorageError)?
        else {
            return Ok(None);
        };
        // A row that does not decode is unreadable, not missing.
        let fingerprint = hex::decode(r.fp)
            .ok()
            .and_then(|f| f.try_into().ok())
            .ok_or(StorageError)?;
        Ok(Some(IdemRow {
            fingerprint,
            body: r.body.into_bytes(),
            stored_at_ms: r.at as u64,
        }))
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
    fn hwm_get(&self, scope: &str) -> Result<Option<u32>, StorageError> {
        self.first::<One<f64>>("SELECT seq AS v FROM hwm WHERE scope = ?", vec![s(scope)])
            .map(|r| r.map(|r| r.v as u32))
            .map_err(|()| StorageError)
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
    ) -> Claim {
        let Ok(body) = String::from_utf8(row.body) else {
            console_error!("idempotent body is not UTF-8; not cached");
            return Claim::Failed;
        };
        let claimed = self.exec(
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
        );
        if claimed {
            return Claim::Claimed;
        }
        // The insert is refused when the mark is already at or past the
        // step, and fails when storage does: a mark there now means the
        // step was taken (marks never go back); anything else is a failure.
        match self.hwm_get(scope) {
            Ok(Some(h)) if h >= step_seq => Claim::Conflict,
            _ => Claim::Failed,
        }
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

    fn run_prompts_get(&self, run_id: &str) -> Result<Option<String>, StorageError> {
        self.first::<One<String>>(
            "SELECT pins AS v FROM run_prompts WHERE run_id = ?",
            vec![s(run_id)],
        )
        .map(|r| r.map(|r| r.v))
        .map_err(|()| StorageError)
    }
    fn run_prompts_put(&self, run_id: &str, pins: &str, now_ms: u64) -> bool {
        self.exec(
            "INSERT OR REPLACE INTO run_prompts (run_id, pins, at) VALUES (?, ?, ?)",
            vec![s(run_id), s(pins), num(now_ms)],
        )
    }

    fn head_get(&self, run_id: &str) -> Result<Option<RunHeadRow>, StorageError> {
        self.first::<HeadSql>(
            "SELECT token, since, began, at, waits, parent, ended FROM run_heads WHERE run_id = ?",
            vec![s(run_id)],
        )
        .map(|r| {
            r.map(|h| RunHeadRow {
                token: h.token,
                since_ms: h.since as u64,
                began_ms: h.began as u64,
                at_ms: h.at as u64,
                waits: h.waits != 0.0,
                parent: h.parent,
                ended: h.ended,
            })
        })
        .map_err(|()| StorageError)
    }
    fn head_put(&self, run_id: &str, h: &RunHeadRow) -> bool {
        let text = |v: &Option<String>| v.as_deref().map_or(V::Null, s);
        self.exec(
            "INSERT OR REPLACE INTO run_heads (run_id, token, since, began, at, waits, parent, ended) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                s(run_id),
                s(&h.token),
                num(h.since_ms),
                num(h.began_ms),
                num(h.at_ms),
                num(h.waits.into()),
                text(&h.parent),
                text(&h.ended),
            ],
        )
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
            && self.exec("DELETE FROM run_prompts", vec![])
            && self.exec("DELETE FROM run_heads", vec![])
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
            // Before what a run that can go on still needs.
            & self.exec(
                &format!(
                    "{HELD} DELETE FROM run_heads \
                     WHERE (at <= ? OR began <= ?) AND run_id NOT IN (SELECT id FROM held)"
                ),
                vec![cut(r.run_idle_ms), cut(r.run_max_age_ms)],
            )
            & self.exec(
                "DELETE FROM run_event_seq WHERE at <= ? \
                 AND run_id NOT IN (SELECT run_id FROM run_heads WHERE ended IS NULL)",
                vec![cut(r.hwm_ms)],
            )
            & self.exec(
                "DELETE FROM run_prompts WHERE at <= ? \
                 AND run_id NOT IN (SELECT run_id FROM run_heads WHERE ended IS NULL)",
                vec![cut(r.run_max_age_ms)],
            )
    }

    fn next_expiry(&self, r: &Retention) -> Result<Option<u64>, StorageError> {
        self.first::<One<Option<f64>>>(
            &format!(
                "{HELD} SELECT MIN(e) AS v FROM ( \
               SELECT MIN(r.at + ?, COALESCE(s.started, r.at) + ?) AS e \
                 FROM runs r LEFT JOIN run_starts s ON s.run_id = r.run_id \
               UNION ALL SELECT at + ? AS e FROM hwm \
               UNION ALL SELECT at + ? AS e FROM run_event_seq \
                 WHERE run_id NOT IN (SELECT run_id FROM run_heads WHERE ended IS NULL) \
               UNION ALL SELECT at + ? AS e FROM idem \
               UNION ALL SELECT at + ? AS e FROM run_prompts \
                 WHERE run_id NOT IN (SELECT run_id FROM run_heads WHERE ended IS NULL) \
               UNION ALL SELECT MIN(at + ?, began + ?) AS e FROM run_heads \
                 WHERE run_id NOT IN (SELECT id FROM held))"
            ),
            vec![
                num(r.run_idle_ms),
                num(r.run_max_age_ms),
                num(r.hwm_ms),
                num(r.hwm_ms),
                num(r.idem_ttl_ms),
                num(r.run_max_age_ms),
                num(r.run_idle_ms),
                num(r.run_max_age_ms),
            ],
        )
        .map(|row| row.and_then(|o| o.v).map(|v| v as u64))
        .map_err(|()| StorageError)
    }
}
