//! Core store traits implemented over one seat's [`SeatStorage`].

use std::sync::Arc;

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    auth::{seat_key, DeviceRegistry, ReplayStore, ERASED_SEAT_MARKER},
    store::{
        IdemKey, IdemOutcome, IdempotencyStore, Op, PositionWrite, RunHead, RunMark,
        StoreUnavailable,
    },
    util::ct_eq,
    CoreError, CoreResult,
};

use crate::storage::{Claim, IdemRow, SeatStorage, StorageError};

/// Device registry of one seat. Same rules as the gateway's
/// `InMemoryDeviceRegistry`: idempotent re-registration, conflict on a new key
/// for a known id, permanent tombstones, a per-seat device cap and atomic
/// bootstrap (the storage serialises requests for its seat).
pub struct SeatDevices<S> {
    store: Arc<S>,
    max_per_seat: u32,
}

/// Most revocation tombstones a seat keeps for device ids it never saw.
pub const MAX_TOMBSTONES: u32 = 256;

impl<S: SeatStorage> SeatDevices<S> {
    pub fn new(store: Arc<S>, max_per_seat: u32) -> Self {
        Self {
            store,
            max_per_seat,
        }
    }

    /// The storage only ever serves its bound seat.
    fn owns(&self, tenant: &str, seat: &str) -> bool {
        self.store
            .bound_seat()
            .ok()
            .flatten()
            .is_some_and(|b| b == seat_key(tenant, seat))
    }
}

impl<S: SeatStorage> DeviceRegistry for SeatDevices<S> {
    fn get(&self, tenant: &str, seat: &str, device_id: &str) -> Option<VerifyingKey> {
        if !self.owns(tenant, seat) {
            return None;
        }
        self.store
            .device_key(device_id)
            .and_then(|k| VerifyingKey::from_bytes(&k).ok())
    }

    fn register(
        &self,
        tenant: &str,
        seat: &str,
        device_id: &str,
        key: VerifyingKey,
        bootstrap_only: bool,
    ) -> CoreResult<()> {
        if !self.owns(tenant, seat) {
            return Err(CoreError::Forbidden("seat mismatch"));
        }
        if self.store.device_is_revoked(ERASED_SEAT_MARKER) {
            return Err(CoreError::Forbidden("seat has been erased"));
        }
        if self.store.device_is_revoked(device_id) {
            return Err(CoreError::Forbidden("device has been revoked"));
        }
        if let Some(existing) = self.store.device_key(device_id) {
            return if ct_eq(&existing, key.as_bytes()) {
                Ok(())
            } else {
                Err(CoreError::Conflict(
                    "device already registered with a different key",
                ))
            };
        }
        let (active, revoked) = self.store.device_counts();
        if bootstrap_only && (active > 0 || revoked > 0) {
            return Err(CoreError::Unauthorized(
                "additional devices require authorization from a registered device",
            ));
        }
        if active >= self.max_per_seat {
            return Err(CoreError::Forbidden("device limit reached for seat"));
        }
        self.store.device_insert(device_id, key.to_bytes(), 0);
        Ok(())
    }

    fn revoke(&self, tenant: &str, seat: &str, device_id: &str) -> bool {
        if !self.owns(tenant, seat) {
            return false;
        }
        if self.store.device_revoke(device_id, 0) {
            return true;
        }
        // Unknown here, maybe registered on the full Brain: leave a
        // tombstone so this id can never enrol on Lite afterwards. Bounded,
        // so revokes of made-up ids cannot grow the seat's storage forever.
        if !self.store.device_is_revoked(device_id) && self.store.device_counts().1 < MAX_TOMBSTONES
        {
            self.store.device_insert(device_id, [0u8; 32], 0);
            self.store.device_revoke(device_id, 0);
        }
        false
    }

    fn erase_seat(&self, tenant: &str, seat: &str, now_ms: u64) -> CoreResult<usize> {
        if !self.owns(tenant, seat) {
            return Err(CoreError::Forbidden("seat mismatch"));
        }
        self.store
            .erase(now_ms)
            .map_err(|_| CoreError::CellUnavailable {
                retry_after_ms: 5_000,
            })
    }
}

/// Single-use DPoP proof ids, kept in the seat's storage.
pub struct SeatReplay<S> {
    store: Arc<S>,
}

impl<S> SeatReplay<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

impl<S: SeatStorage> ReplayStore for SeatReplay<S> {
    fn check_and_insert(&self, id: [u8; 32], expires_at_ms: u64, now_ms: u64) -> bool {
        self.store.replay_insert(id, expires_at_ms, now_ms)
    }
    fn purge(&self, _now_ms: u64) -> usize {
        // Purged with everything else by `SeatStorage::purge`.
        0
    }
}

/// Idempotent responses and high-water marks, kept in the seat's storage.
pub struct SeatIdempotency<S> {
    store: Arc<S>,
    ttl_ms: u64,
}

impl<S> SeatIdempotency<S> {
    pub fn new(store: Arc<S>, ttl_ms: u64) -> Self {
        Self { store, ttl_ms }
    }
}

pub(crate) fn idem_key_string(key: &IdemKey) -> String {
    let op = match key.op {
        Op::Start => "start",
        Op::NextStep => "next",
        Op::Respond => "respond",
        Op::Cancel => "cancel",
    };
    format!("{}:{op}:{}", hex::encode(key.scope), key.step_seq)
}

impl<S: SeatStorage> IdempotencyStore for SeatIdempotency<S> {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome {
        match self.store.idem_get(&idem_key_string(key)) {
            Err(StorageError) => IdemOutcome::Unavailable,
            Ok(Some(r)) if now_ms.saturating_sub(r.stored_at_ms) < self.ttl_ms => {
                if ct_eq(&r.fingerprint, fingerprint) {
                    IdemOutcome::Hit(Arc::from(r.body))
                } else {
                    IdemOutcome::Conflict
                }
            }
            _ => IdemOutcome::Miss,
        }
    }

    /// Lite runs no cell spawns, so no re-ask mints a child's token here:
    /// no position is kept, and [`Self::run_mark`] gives the mark alone (a
    /// mint from it would answer `503`, never a token in the wrong place).
    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        _position: PositionWrite<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        let k = idem_key_string(&key);
        let cached = match self.store.idem_get(&k) {
            Ok(r) => r,
            Err(StorageError) => return IdemOutcome::Unavailable,
        };
        if let Some(r) = cached {
            if now_ms.saturating_sub(r.stored_at_ms) < self.ttl_ms {
                return if ct_eq(&r.fingerprint, &fingerprint) {
                    IdemOutcome::Hit(Arc::from(r.body))
                } else {
                    IdemOutcome::Conflict
                };
            }
        }
        let row = IdemRow {
            fingerprint,
            body: body.to_vec(),
            stored_at_ms: now_ms,
        };
        let step_advancing =
            matches!(key.op, Op::NextStep | Op::Respond | Op::Cancel) && key.step_seq > 0;
        let claim = if step_advancing {
            let scope = hex::encode(key.scope);
            let target_hwm = if key.op == Op::Cancel {
                u32::MAX
            } else {
                key.step_seq
            };
            // Atomically check `hwm < step_seq`, advance `hwm`, and store the
            // cached answer in one transaction so a cached response is never
            // exposed unless the high-water claim persisted too.
            self.store
                .idem_claim_step(&k, row, &scope, key.step_seq, target_hwm)
        } else if self.store.idem_put(&k, row) {
            Claim::Claimed
        } else {
            Claim::Failed
        };
        // Either way the answer is not sent unless it was recorded, so its
        // token can never be replayed into a second branch.
        match claim {
            Claim::Claimed => IdemOutcome::Miss,
            Claim::Conflict => IdemOutcome::Conflict,
            Claim::Failed => IdemOutcome::Unavailable,
        }
    }

    fn high_water(&self, scope: &[u8; 16], _now_ms: u64) -> Result<Option<u32>, StoreUnavailable> {
        self.store
            .hwm_get(&hex::encode(scope))
            .map_err(|StorageError| StoreUnavailable)
    }

    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable> {
        Ok(RunMark {
            high_water: self.high_water(scope, now_ms)?,
            position: None,
        })
    }

    fn clear_positions(&self, _scopes: &[[u8; 16]]) -> Result<(), StoreUnavailable> {
        Ok(())
    }

    // The seat service keeps a run's head itself, with more than these say
    // (`SeatStorage::head_put`). Refused, so nothing here can seem kept.
    fn head(&self, _: &[u8; 16]) -> Result<Option<RunHead>, StoreUnavailable> {
        Err(StoreUnavailable)
    }
    fn head_note(&self, _: &[u8; 16], _: &str, _: u64) -> Result<bool, StoreUnavailable> {
        Err(StoreUnavailable)
    }
    fn head_renew(&self, _: &[u8; 16], _: &str, _: u64) -> Result<bool, StoreUnavailable> {
        Err(StoreUnavailable)
    }
    fn head_raise(&self, _: &[u8; 16], _: u64) -> Result<(), StoreUnavailable> {
        Err(StoreUnavailable)
    }
    fn head_drop(&self, _: &[u8; 16]) -> Result<(), StoreUnavailable> {
        Err(StoreUnavailable)
    }

    fn purge_expired(&self, _now_ms: u64) -> usize {
        0
    }
}
