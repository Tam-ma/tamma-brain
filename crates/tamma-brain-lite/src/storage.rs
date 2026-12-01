//! Per-seat durable state.
//!
//! One [`SeatStorage`] holds everything one seat needs between requests:
//! devices and revocation tombstones, used DPoP proof ids, idempotent
//! responses, per-run high-water marks and run events. On Cloudflare it is the
//! seat's Durable Object (SQLite); in tests it is [`MemSeatStorage`].
//!
//! Callers run each request to completion without yielding, so a sequence of
//! calls on one storage is atomic for that seat (a Durable Object runs one
//! request's synchronous code at a time).

use std::{collections::HashMap, sync::Mutex};

use tamma_brain_protocol::{limits::MAX_RUN_EVENTS, RunEvent};

/// A storage read failed. Callers fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageError;

/// A cached idempotent response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdemRow {
    pub fingerprint: [u8; 32],
    pub body: Vec<u8>,
    pub stored_at_ms: u64,
}

pub trait SeatStorage: Send + Sync + 'static {
    // Seat binding: the first verified seat this storage serves.
    fn bound_seat(&self) -> Result<Option<String>, StorageError>;
    /// `false` if the binding could not be written.
    fn bind_seat(&self, seat_key: &str) -> bool;

    // Devices.
    fn device_key(&self, device_id: &str) -> Option<[u8; 32]>;
    /// `(active, revoked)` device counts.
    fn device_counts(&self) -> (u32, u32);
    fn device_is_revoked(&self, device_id: &str) -> bool;
    fn device_insert(&self, device_id: &str, key: [u8; 32], now_ms: u64);
    /// Move an active device to the tombstones. `false` if it was not active.
    fn device_revoke(&self, device_id: &str, now_ms: u64) -> bool;

    /// Record a DPoP proof id. `false` if it is already recorded and unexpired.
    fn replay_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool;

    // Idempotency and high-water marks.
    fn idem_get(&self, key: &str) -> Option<IdemRow>;
    /// `false` if the row could not be written.
    fn idem_put(&self, key: &str, row: IdemRow) -> bool;
    fn hwm_get(&self, scope: &str) -> Option<u32>;
    /// `false` if the mark could not be written.
    fn hwm_put(&self, scope: &str, step_seq: u32, now_ms: u64) -> bool;

    /// Append a run event, assigning the next `seq` (1-based). Events past
    /// `MAX_RUN_EVENTS` for a run are dropped (`None`).
    fn event_append(&self, run_id: &str, event: &RunEvent, now_ms: u64) -> Option<u32>;
    /// Events of a run with `seq > after_seq`, in order.
    fn events_after(&self, run_id: &str, after_seq: u32) -> Vec<RunEvent>;

    /// Small named values (channel sequence, daily counters).
    fn meta_get(&self, key: &str) -> Result<Option<String>, StorageError>;
    /// `false` if the value could not be written.
    fn meta_put(&self, key: &str, value: &str) -> bool;

    /// Erase the seat (account deletion): delete every idempotent response,
    /// high-water mark, run, run event, used proof id and named value except
    /// the seat binding, and turn every device into a revoked tombstone with
    /// its key cleared. Also add the erased-seat marker tombstone
    /// ([`ERASED_SEAT_MARKER`](tamma_brain_core::auth::ERASED_SEAT_MARKER)),
    /// so first-device enrolment stays closed. The tombstones and the binding
    /// remain until the whole storage is deleted (the Durable Object's alarm).
    /// Returns the number of active devices removed.
    fn erase(&self, now_ms: u64) -> Result<usize, StorageError>;

    /// Drop expired rows: idempotent responses older than `idem_ttl_ms`,
    /// replay ids past expiry, high-water marks and run events untouched for
    /// `retention_ms`.
    fn purge(&self, now_ms: u64, idem_ttl_ms: u64, retention_ms: u64);
}

/// In-memory [`SeatStorage`] (tests and the in-process contract harness).
#[derive(Default)]
pub struct MemSeatStorage {
    inner: Mutex<MemInner>,
}

#[derive(Default)]
struct MemInner {
    seat: Option<String>,
    devices: HashMap<String, [u8; 32]>,
    revoked: HashMap<String, u64>,
    replay: HashMap<[u8; 32], u64>,
    idem: HashMap<String, IdemRow>,
    hwm: HashMap<String, (u32, u64)>,
    events: HashMap<String, (u64, Vec<RunEvent>)>,
    meta: HashMap<String, String>,
}

impl MemSeatStorage {
    fn with<T>(&self, f: impl FnOnce(&mut MemInner) -> T) -> T {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        f(&mut g)
    }
}

impl SeatStorage for MemSeatStorage {
    fn bound_seat(&self) -> Result<Option<String>, StorageError> {
        Ok(self.with(|m| m.seat.clone()))
    }
    fn bind_seat(&self, seat_key: &str) -> bool {
        self.with(|m| m.seat.get_or_insert_with(|| seat_key.to_string()) == seat_key)
    }
    fn device_key(&self, device_id: &str) -> Option<[u8; 32]> {
        self.with(|m| m.devices.get(device_id).copied())
    }
    fn device_counts(&self) -> (u32, u32) {
        self.with(|m| (m.devices.len() as u32, m.revoked.len() as u32))
    }
    fn device_is_revoked(&self, device_id: &str) -> bool {
        self.with(|m| m.revoked.contains_key(device_id))
    }
    fn device_insert(&self, device_id: &str, key: [u8; 32], _now_ms: u64) {
        self.with(|m| {
            m.devices.insert(device_id.to_string(), key);
        });
    }
    fn device_revoke(&self, device_id: &str, now_ms: u64) -> bool {
        self.with(|m| {
            if m.devices.remove(device_id).is_some() {
                m.revoked.insert(device_id.to_string(), now_ms);
                true
            } else {
                false
            }
        })
    }
    fn replay_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        self.with(|m| match m.replay.get(&id) {
            Some(exp) if *exp > now_ms => false,
            _ => {
                m.replay.insert(id, expires_at_ms);
                true
            }
        })
    }
    fn idem_get(&self, key: &str) -> Option<IdemRow> {
        self.with(|m| m.idem.get(key).cloned())
    }
    fn idem_put(&self, key: &str, row: IdemRow) -> bool {
        self.with(|m| {
            m.idem.insert(key.to_string(), row);
        });
        true
    }
    fn hwm_get(&self, scope: &str) -> Option<u32> {
        self.with(|m| m.hwm.get(scope).map(|h| h.0))
    }
    fn hwm_put(&self, scope: &str, step_seq: u32, now_ms: u64) -> bool {
        self.with(|m| {
            let h = m.hwm.entry(scope.to_string()).or_insert((step_seq, now_ms));
            h.0 = h.0.max(step_seq);
            h.1 = now_ms;
        });
        true
    }
    fn event_append(&self, run_id: &str, event: &RunEvent, now_ms: u64) -> Option<u32> {
        self.with(|m| {
            let (updated, list) = m
                .events
                .entry(run_id.to_string())
                .or_insert_with(|| (now_ms, Vec::new()));
            *updated = now_ms;
            if list.len() >= MAX_RUN_EVENTS {
                return None;
            }
            let mut ev = event.clone();
            ev.seq = list.len() as u32 + 1;
            list.push(ev);
            Some(list.len() as u32)
        })
    }
    fn events_after(&self, run_id: &str, after_seq: u32) -> Vec<RunEvent> {
        self.with(|m| {
            m.events
                .get(run_id)
                .map(|(_, l)| l.iter().filter(|e| e.seq > after_seq).cloned().collect())
                .unwrap_or_default()
        })
    }
    fn meta_get(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self.with(|m| m.meta.get(key).cloned()))
    }
    fn meta_put(&self, key: &str, value: &str) -> bool {
        self.with(|m| {
            m.meta.insert(key.to_string(), value.to_string());
        });
        true
    }
    fn erase(&self, now_ms: u64) -> Result<usize, StorageError> {
        Ok(self.with(|m| {
            let n = m.devices.len();
            for (id, _) in m.devices.drain() {
                m.revoked.insert(id, now_ms);
            }
            m.revoked
                .insert(tamma_brain_core::auth::ERASED_SEAT_MARKER.into(), now_ms);
            m.replay.clear();
            m.idem.clear();
            m.hwm.clear();
            m.events.clear();
            m.meta.clear();
            n
        }))
    }
    fn purge(&self, now_ms: u64, idem_ttl_ms: u64, retention_ms: u64) {
        self.with(|m| {
            m.replay.retain(|_, exp| *exp > now_ms);
            m.idem
                .retain(|_, r| now_ms.saturating_sub(r.stored_at_ms) < idem_ttl_ms);
            m.hwm
                .retain(|_, h| now_ms.saturating_sub(h.1) < retention_ms);
            m.events
                .retain(|_, e| now_ms.saturating_sub(e.0) < retention_ms);
        });
    }
}
