//! Pool-isolated Elsa cell directory, sticky tenant placement and the
//! gateway → cell HMAC service signature.
//!
//! # Isolation invariant
//!
//! Desktop and SaaS cells live in two **separate** [`ArcSwap`] snapshots.
//! Every lookup takes the pool as an argument and reads only that pool's
//! snapshot, so there is no code path by which a Desktop resolution can
//! observe a SaaS cell (or vice versa). A cell id is unique across both pools
//! and a cell can never change pool. Each result is additionally checked
//! against the requested pool before it is returned.
//!
//! # Placement
//!
//! * **New runs** for a tenant go to the tenant's pinned cell if it is
//!   `Active`. Otherwise (first run, or the pinned cell is draining/offline/
//!   removed) the tenant is placed on the least-loaded `Active` cell of its
//!   pool (load = pinned tenants / weight, honouring `max_tenants`), with a
//!   rendezvous hash as a deterministic tie-break, and the pin is updated by
//!   compare-and-set in the [`TenantCellStore`].
//! * **In-flight runs** carry their `cell_id` inside the sealed run token
//!   (pin-on-start) and are routed with [`CellDirectory::route_pinned`]:
//!   `Active` and `Draining` cells serve them until completion; `Offline`
//!   yields `503 CELL.UNAVAILABLE`.
//!
//! Adding a cell therefore never moves an existing tenant: their pin still
//! points at an `Active` cell, so only *new* tenants see the new capacity.
//!
//! # Multi-replica cell lifecycle
//!
//! Without a [`CellRegistryStore`] the cell list and each cell's status are
//! per process. With one ([`CellDirectory::with_registry`]) every
//! register / drain / offline is written through to the shared registry
//! first, then the local snapshots are rebuilt from it. Other replicas pick
//! the change up on their next [`CellDirectory::sync_from_registry`], which is
//! a single version read when nothing changed. The hot path never touches the
//! registry: it keeps reading the lock-free snapshots.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use arc_swap::ArcSwap;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tamma_brain_protocol::{
    admin::{AdminRegisterCellRequest, CellInfo, CellStatus},
    CellPool,
};
#[cfg(feature = "runtime")]
use tokio::sync::watch;

use crate::{
    util::{ct_eq, is_valid_id, sha256},
    CoreError, CoreResult,
};

type HmacSha256 = Hmac<Sha256>;

/// Default `Retry-After` for an offline cell.
pub const DEFAULT_CELL_RETRY_AFTER_MS: u64 = 5_000;
const MAX_BASE_URL_CHARS: usize = 512;
const MAX_REGION_CHARS: usize = 64;

// ---------------------------------------------------------------------------
// Tenant → cell pin store
// ---------------------------------------------------------------------------

/// Outcome of a seat-scoped tenant pin compare-and-set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinCasError {
    /// Current pin did not match `expected`; carries the observed pin.
    Mismatch(Option<String>),
    /// The seat is under erasure; no pin may be created.
    SeatErased,
    /// Underlying store failed; fail closed.
    Unavailable,
}

/// Sticky tenant → cell placement, per pool.
///
/// The bundled [`InMemoryTenantCellStore`] is per process. A multi-replica
/// gateway must inject a shared implementation (e.g. Redis `HSET` + a Lua
/// compare-and-set, or a DB row with optimistic concurrency) so every replica
/// agrees on where a tenant's new runs go. Pins are keyed by `(pool, tenant)`:
/// the same tenant id in the Desktop and SaaS pools is pinned independently.
pub trait TenantCellStore: Send + Sync {
    fn get(&self, pool: CellPool, tenant: &str) -> Option<String>;
    /// Atomically replace the pin iff it currently equals `expected`.
    /// On mismatch returns the current value.
    fn compare_and_set(
        &self,
        pool: CellPool,
        tenant: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), Option<String>>;
    /// Atomically replace the pin iff it currently equals `expected` AND
    /// `(tenant, seat)` is not under erasure.
    fn compare_and_set_for_seat(
        &self,
        pool: CellPool,
        tenant: &str,
        _seat: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), PinCasError> {
        self.compare_and_set(pool, tenant, expected, cell_id)
            .map_err(PinCasError::Mismatch)
    }
    /// Number of tenants currently pinned to `cell_id` in `pool`.
    fn tenant_count(&self, pool: CellPool, cell_id: &str) -> u64;
    /// Delete the tenant's pin in `pool` (account deletion), keeping the
    /// per-cell counts right. Returns whether a pin existed. A store failure
    /// is an error so the erase fails closed. Removing a pin never strands a
    /// run: runs route by the cell in their token, and the tenant's next new
    /// run is placed again.
    fn forget(&self, pool: CellPool, tenant: &str) -> CoreResult<bool>;
}

#[derive(Default)]
struct InMemoryPinState {
    pins: std::collections::HashMap<(CellPool, String), String>,
    counts: std::collections::HashMap<(CellPool, String), u64>,
}

#[derive(Default)]
pub struct InMemoryTenantCellStore {
    state: Mutex<InMemoryPinState>,
    devices: Option<Arc<dyn crate::auth::DeviceRegistry>>,
}

impl InMemoryTenantCellStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_devices(mut self, devices: Arc<dyn crate::auth::DeviceRegistry>) -> Self {
        self.devices = Some(devices);
        self
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, InMemoryPinState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cas_locked(
        st: &mut InMemoryPinState,
        pool: CellPool,
        tenant: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), Option<String>> {
        use std::collections::hash_map::Entry;
        let previous = match st.pins.entry((pool, tenant.to_string())) {
            Entry::Occupied(mut e) => {
                if expected != Some(e.get().as_str()) {
                    return Err(Some(e.get().clone()));
                }
                Some(e.insert(cell_id.to_string()))
            }
            Entry::Vacant(v) => {
                if expected.is_some() {
                    return Err(None);
                }
                v.insert(cell_id.to_string());
                None
            }
        };
        if let Some(prev) = previous {
            if let Some(c) = st.counts.get_mut(&(pool, prev)) {
                *c = c.saturating_sub(1);
            }
        }
        *st.counts.entry((pool, cell_id.to_string())).or_insert(0) += 1;
        Ok(())
    }
}

impl TenantCellStore for InMemoryTenantCellStore {
    fn get(&self, pool: CellPool, tenant: &str) -> Option<String> {
        self.lock_state()
            .pins
            .get(&(pool, tenant.to_string()))
            .cloned()
    }

    fn compare_and_set(
        &self,
        pool: CellPool,
        tenant: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), Option<String>> {
        let mut st = self.lock_state();
        Self::cas_locked(&mut st, pool, tenant, expected, cell_id)
    }

    fn compare_and_set_for_seat(
        &self,
        pool: CellPool,
        tenant: &str,
        seat: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), PinCasError> {
        let mut st = self.lock_state();
        if self
            .devices
            .as_ref()
            .is_some_and(|d| d.seat_erased(tenant, seat))
        {
            return Err(PinCasError::SeatErased);
        }
        Self::cas_locked(&mut st, pool, tenant, expected, cell_id).map_err(PinCasError::Mismatch)
    }

    fn tenant_count(&self, pool: CellPool, cell_id: &str) -> u64 {
        self.lock_state()
            .counts
            .get(&(pool, cell_id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    fn forget(&self, pool: CellPool, tenant: &str) -> CoreResult<bool> {
        let mut st = self.lock_state();
        let Some(prev) = st.pins.remove(&(pool, tenant.to_string())) else {
            return Ok(false);
        };
        if let std::collections::hash_map::Entry::Occupied(mut c) = st.counts.entry((pool, prev)) {
            if *c.get() > 1 {
                *c.get_mut() -= 1;
            } else {
                c.remove();
            }
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Shared cell registry
// ---------------------------------------------------------------------------

/// Shared cell list + lifecycle status, so a register / drain / offline on one
/// gateway replica reaches every replica.
///
/// Every write bumps a monotonic version, so replicas poll [`version`] cheaply
/// and only [`load_all`] when it changed. A cell id is unique across both
/// pools and a cell can never change pool; implementations enforce that
/// atomically with the write.
///
/// [`version`]: CellRegistryStore::version
/// [`load_all`]: CellRegistryStore::load_all
pub trait CellRegistryStore: Send + Sync {
    /// Atomically register or update a cell. Rejects a pool change with
    /// [`CoreError::Conflict`]. Returns the new registry version.
    fn upsert(&self, info: &CellInfo) -> CoreResult<u64>;
    /// Atomically insert a cell only if its id is not registered yet, so a
    /// booting replica never re-activates a draining or offline cell.
    /// Returns `Some(version)` if inserted, `None` if it already existed (in
    /// the same pool). A different pool is a [`CoreError::Conflict`].
    fn seed_if_absent(&self, info: &CellInfo) -> CoreResult<Option<u64>>;
    /// Atomically update an existing cell's status. [`CoreError::NotFound`]
    /// if the cell is not registered. Returns the updated cell and version.
    fn set_status(&self, cell_id: &str, status: CellStatus) -> CoreResult<(CellInfo, u64)>;
    /// Current registry version (`0` for an empty registry).
    fn version(&self) -> CoreResult<u64>;
    /// Every registered cell plus a version no newer than the returned list.
    fn load_all(&self) -> CoreResult<(Vec<CellInfo>, u64)>;
}

/// Process-local [`CellRegistryStore`] with the same semantics as the shared
/// implementations. Several [`CellDirectory`] instances sharing one value
/// behave like replicas sharing Redis (tests, single-process embedding).
#[derive(Default)]
pub struct InMemoryCellRegistryStore {
    state: Mutex<(std::collections::BTreeMap<String, CellInfo>, u64)>,
}

impl InMemoryCellRegistryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, (std::collections::BTreeMap<String, CellInfo>, u64)> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

const POOL_CHANGE: CoreError =
    CoreError::Conflict("cell_id is registered in the other pool; a cell cannot change pool");

impl CellRegistryStore for InMemoryCellRegistryStore {
    fn upsert(&self, info: &CellInfo) -> CoreResult<u64> {
        let mut st = self.lock();
        if st.0.get(&info.cell_id).is_some_and(|c| c.pool != info.pool) {
            return Err(POOL_CHANGE);
        }
        st.0.insert(info.cell_id.clone(), info.clone());
        st.1 += 1;
        Ok(st.1)
    }

    fn seed_if_absent(&self, info: &CellInfo) -> CoreResult<Option<u64>> {
        let mut st = self.lock();
        match st.0.get(&info.cell_id) {
            Some(c) if c.pool != info.pool => Err(POOL_CHANGE),
            Some(_) => Ok(None),
            None => {
                st.0.insert(info.cell_id.clone(), info.clone());
                st.1 += 1;
                Ok(Some(st.1))
            }
        }
    }

    fn set_status(&self, cell_id: &str, status: CellStatus) -> CoreResult<(CellInfo, u64)> {
        let mut st = self.lock();
        let cell =
            st.0.get_mut(cell_id)
                .ok_or_else(|| CoreError::NotFound("cell".into()))?;
        cell.status = status;
        let out = cell.clone();
        st.1 += 1;
        Ok((out, st.1))
    }

    fn version(&self) -> CoreResult<u64> {
        Ok(self.lock().1)
    }

    fn load_all(&self) -> CoreResult<(Vec<CellInfo>, u64)> {
        let st = self.lock();
        Ok((st.0.values().cloned().collect(), st.1))
    }
}

/// Sentinel for "never synced": forces the first [`CellDirectory::sync_from_registry`]
/// to load.
const NEVER_SYNCED: u64 = u64::MAX;

// ---------------------------------------------------------------------------
// Directory
// ---------------------------------------------------------------------------

/// Immutable snapshot of one pool.
#[derive(Default)]
struct PoolSnapshot {
    /// Sorted by `cell_id`.
    cells: Vec<CellInfo>,
}

impl PoolSnapshot {
    fn get(&self, cell_id: &str) -> Option<&CellInfo> {
        self.cells
            .binary_search_by(|c| c.cell_id.as_str().cmp(cell_id))
            .ok()
            .map(|i| &self.cells[i])
    }
}

/// What kind of cell a request needs from a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolNeed<'a> {
    /// A new run (`start`): needs at least one `Active` cell.
    Active,
    /// A pool-wide listing or open cancel (`/active`, `/open`, `/open/cancel`):
    /// any non-`Offline` (`Active` or `Draining`) cell can serve it.
    Reachable,
    /// An in-flight run pinned to a specific cell (`next-step`, `respond`,
    /// `continue`, `cancel`): waits whenever its own pinned cell is
    /// deliberately set `Offline` (regardless of other cells in the pool) until
    /// that cell is usable (`Active` or `Draining`) or the wait budget expires.
    Pinned(&'a str),
}

/// Thread-safe cell directory with two disjoint pools.
///
/// Reads are lock-free (`ArcSwap` snapshot loads); writes are serialised by a
/// mutex and publish a fresh snapshot, so readers never see a half-applied
/// change.
pub struct CellDirectory {
    desktop_cells: ArcSwap<PoolSnapshot>,
    saas_cells: ArcSwap<PoolSnapshot>,
    pins: Arc<dyn TenantCellStore>,
    /// Shared registry (multi-replica); `None` keeps cells per process.
    registry: Option<Arc<dyn CellRegistryStore>>,
    /// Registry version the snapshots were last built from.
    synced_version: AtomicU64,
    /// Serialises writers and registry syncs (never taken by readers).
    write: Mutex<()>,
    retry_after_ms: u64,
    #[cfg(feature = "runtime")]
    desktop_changed: watch::Sender<u64>,
    #[cfg(feature = "runtime")]
    saas_changed: watch::Sender<u64>,
}

impl std::fmt::Debug for CellDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellDirectory")
            .field("desktop_cells", &self.desktop_cells.load().cells.len())
            .field("saas_cells", &self.saas_cells.load().cells.len())
            .field("shared_registry", &self.registry.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for CellDirectory {
    fn default() -> Self {
        Self::new(Arc::new(InMemoryTenantCellStore::new()))
    }
}

/// Validate and normalise a cell base URL (no credentials, query or fragment).
pub fn normalize_base_url(raw: &str) -> CoreResult<String> {
    let bad =
        || CoreError::BadRequest("base_url must be an http(s) URL without credentials".into());
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() || url.len() > MAX_BASE_URL_CHARS {
        return Err(bad());
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(bad)?;
    if rest.is_empty()
        || rest
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '?' | '#' | '\\'))
    {
        return Err(bad());
    }
    Ok(url.to_string())
}

/// Rendezvous (highest-random-weight) score; deterministic tie-break only.
fn hrw(tenant: &str, cell_id: &str) -> u64 {
    let d = sha256(&[tenant.as_bytes(), b"\0", cell_id.as_bytes()]);
    u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]])
}

impl CellDirectory {
    pub fn new(pins: Arc<dyn TenantCellStore>) -> Self {
        Self {
            desktop_cells: ArcSwap::from_pointee(PoolSnapshot::default()),
            saas_cells: ArcSwap::from_pointee(PoolSnapshot::default()),
            pins,
            registry: None,
            synced_version: AtomicU64::new(NEVER_SYNCED),
            write: Mutex::new(()),
            retry_after_ms: DEFAULT_CELL_RETRY_AFTER_MS,
            #[cfg(feature = "runtime")]
            desktop_changed: watch::channel(0u64).0,
            #[cfg(feature = "runtime")]
            saas_changed: watch::channel(0u64).0,
        }
    }

    /// A directory whose cell list and statuses live in a shared
    /// [`CellRegistryStore`]. Call [`Self::sync_from_registry`] at startup
    /// and periodically to pick up changes made by other replicas.
    pub fn with_registry(
        pins: Arc<dyn TenantCellStore>,
        registry: Arc<dyn CellRegistryStore>,
    ) -> Self {
        let mut d = Self::new(pins);
        d.registry = Some(registry);
        d
    }

    /// Whether cells are shared through a [`CellRegistryStore`].
    pub fn has_registry(&self) -> bool {
        self.registry.is_some()
    }

    /// Registry version the local snapshots reflect (`None` before the first
    /// successful sync, or without a registry).
    pub fn synced_version(&self) -> Option<u64> {
        match self.synced_version.load(Ordering::Acquire) {
            NEVER_SYNCED => None,
            v => Some(v),
        }
    }

    /// Refresh the local snapshots from the shared registry if its version
    /// changed. Returns `true` when the snapshots were rebuilt. Without a
    /// registry this is a no-op returning `false`.
    ///
    /// On error the previous snapshots stay in place (routing continues on the
    /// last known state; new placements still fail closed through the pin
    /// store).
    pub fn sync_from_registry(&self) -> CoreResult<bool> {
        let Some(registry) = &self.registry else {
            return Ok(false);
        };
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        self.sync_locked(registry.as_ref())
    }

    /// Caller holds `self.write`. Holding it across the load keeps
    /// concurrent syncs from publishing an older list over a newer one.
    fn sync_locked(&self, registry: &dyn CellRegistryStore) -> CoreResult<bool> {
        let current = registry.version()?;
        if current == self.synced_version.load(Ordering::Acquire) {
            return Ok(false);
        }
        let (cells, version) = registry.load_all()?;
        let (desktop, saas) = Self::partition(cells)?;
        let desktop_changed = self.desktop_cells.load().cells != desktop;
        let saas_changed = self.saas_cells.load().cells != saas;
        self.desktop_cells
            .store(Arc::new(PoolSnapshot { cells: desktop }));
        self.saas_cells
            .store(Arc::new(PoolSnapshot { cells: saas }));
        self.synced_version.store(version, Ordering::Release);
        if desktop_changed {
            self.notify_pool(CellPool::Desktop);
        }
        if saas_changed {
            self.notify_pool(CellPool::Saas);
        }
        Ok(true)
    }

    /// Split a registry listing into the two sorted, disjoint pool snapshots.
    fn partition(cells: Vec<CellInfo>) -> CoreResult<(Vec<CellInfo>, Vec<CellInfo>)> {
        let (mut desktop, mut saas): (Vec<_>, Vec<_>) =
            cells.into_iter().partition(|c| c.pool == CellPool::Desktop);
        desktop.sort_by(|a, b| a.cell_id.cmp(&b.cell_id));
        saas.sort_by(|a, b| a.cell_id.cmp(&b.cell_id));
        let corrupt = || CoreError::Internal("cell registry holds an invalid entry".into());
        for pool in [&desktop, &saas] {
            if pool.iter().any(|c| !Self::is_well_formed(c))
                || pool.windows(2).any(|w| w[0].cell_id == w[1].cell_id)
            {
                return Err(corrupt());
            }
        }
        // A cell id is unique across both pools.
        if desktop
            .iter()
            .any(|d| saas.binary_search_by(|s| s.cell_id.cmp(&d.cell_id)).is_ok())
        {
            return Err(corrupt());
        }
        Ok((desktop, saas))
    }

    /// Override the `Retry-After` hint returned for unavailable cells.
    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = ms.max(1);
        self
    }

    fn pool(&self, pool: CellPool) -> &ArcSwap<PoolSnapshot> {
        match pool {
            CellPool::Desktop => &self.desktop_cells,
            CellPool::Saas => &self.saas_cells,
        }
    }

    #[cfg(feature = "runtime")]
    fn notify_pool(&self, pool: CellPool) {
        let tx = match pool {
            CellPool::Desktop => &self.desktop_changed,
            CellPool::Saas => &self.saas_changed,
        };
        tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    #[cfg(not(feature = "runtime"))]
    fn notify_pool(&self, _pool: CellPool) {}

    /// Subscribe to changes of `pool`'s cell list or statuses.
    #[cfg(feature = "runtime")]
    pub fn subscribe_pool(&self, pool: CellPool) -> watch::Receiver<u64> {
        match pool {
            CellPool::Desktop => self.desktop_changed.subscribe(),
            CellPool::Saas => self.saas_changed.subscribe(),
        }
    }

    /// `true` when `need` should wait because the target cell(s) were taken
    /// out of service on purpose:
    /// - [`PoolNeed::Active`]: non-empty pool with no `Active` cell (all
    ///   `Draining` or `Offline`).
    /// - [`PoolNeed::Reachable`]: non-empty pool with every cell `Offline`.
    /// - [`PoolNeed::Pinned`]: the pinned cell is registered in `pool` and
    ///   currently `Offline`, whatever the other cells in `pool` are doing.
    ///
    /// Returns `false` for an empty/unconfigured pool, an unregistered cell id,
    /// and whenever the target cell(s) are `Active` (even if unhealthy/crashed)
    /// or `Draining` (for reachable/pinned requests).
    pub fn is_pool_closed(&self, pool: CellPool, need: PoolNeed<'_>) -> bool {
        let snap = self.pool(pool).load();
        if snap.cells.is_empty() {
            return false;
        }
        match need {
            PoolNeed::Active => !snap.cells.iter().any(|c| c.status == CellStatus::Active),
            PoolNeed::Reachable => !snap.cells.iter().any(|c| c.status != CellStatus::Offline),
            PoolNeed::Pinned(cell_id) => snap
                .get(cell_id)
                .is_some_and(|c| c.status == CellStatus::Offline),
        }
    }

    /// `true` when `pool` currently has a cell that can serve `need`.
    /// For [`PoolNeed::Pinned`], only the run's own pinned cell counts.
    pub fn has_usable_cell(&self, pool: CellPool, need: PoolNeed<'_>) -> bool {
        let snap = self.pool(pool).load();
        match need {
            PoolNeed::Active => snap.cells.iter().any(|c| c.status == CellStatus::Active),
            PoolNeed::Reachable => snap.cells.iter().any(|c| c.status != CellStatus::Offline),
            PoolNeed::Pinned(cell_id) => snap
                .get(cell_id)
                .is_some_and(|c| c.status != CellStatus::Offline),
        }
    }

    pub fn unavailable(&self) -> CoreError {
        CoreError::CellUnavailable {
            retry_after_ms: self.retry_after_ms,
        }
    }

    /// Every cell, Desktop pool first, each sorted by id.
    pub fn list_cells(&self) -> Vec<CellInfo> {
        let mut out = self.desktop_cells.load().cells.clone();
        out.extend(self.saas_cells.load().cells.iter().cloned());
        out
    }

    /// Cells of a single pool.
    pub fn list_pool(&self, pool: CellPool) -> Vec<CellInfo> {
        self.pool(pool).load().cells.clone()
    }

    pub fn get(&self, cell_id: &str) -> Option<CellInfo> {
        self.desktop_cells
            .load()
            .get(cell_id)
            .or(self.saas_cells.load().get(cell_id))
            .cloned()
    }

    /// Registry entries cross a trust boundary (anyone with Redis write
    /// access could plant one), so they get the same checks as admin input
    /// before their `base_url` is ever used for an outbound request.
    fn is_well_formed(c: &CellInfo) -> bool {
        is_valid_id(&c.cell_id)
            && c.weight > 0
            && c.region.chars().count() <= MAX_REGION_CHARS
            && !c.region.chars().any(|ch| ch.is_control())
            && normalize_base_url(&c.base_url).is_ok_and(|u| u == c.base_url)
    }

    /// Validate a registration request into an `Active` [`CellInfo`].
    fn validated(req: &AdminRegisterCellRequest) -> CoreResult<CellInfo> {
        if !is_valid_id(&req.cell_id) {
            return Err(CoreError::BadRequest("invalid cell_id".into()));
        }
        if req.weight == 0 {
            return Err(CoreError::BadRequest("weight must be >= 1".into()));
        }
        if req.region.chars().count() > MAX_REGION_CHARS
            || req.region.chars().any(|c| c.is_control())
        {
            return Err(CoreError::BadRequest("invalid region".into()));
        }
        Ok(CellInfo {
            cell_id: req.cell_id.clone(),
            pool: req.pool,
            base_url: normalize_base_url(&req.base_url)?,
            region: req.region.clone(),
            status: CellStatus::Active,
            weight: req.weight,
            max_tenants: req.max_tenants,
        })
    }

    /// Register a new cell (status `Active`) or update an existing one's
    /// address/weight/capacity. Re-registering a draining or offline cell
    /// re-activates it. A cell's pool is immutable.
    ///
    /// With a shared registry the write goes to the registry first (atomic
    /// pool check), then the local snapshots are re-synced.
    pub fn register_cell(&self, req: &AdminRegisterCellRequest) -> CoreResult<CellInfo> {
        let info = Self::validated(req)?;
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(registry) = &self.registry {
            registry.upsert(&info)?;
            self.sync_locked(registry.as_ref())?;
            return Ok(info);
        }
        self.upsert_local(&info, true)?;
        Ok(info)
    }

    /// Seed a cell from static configuration (`TAMMA_BRAIN_CELLS_*`) only if
    /// it is not registered yet. An existing cell, including a `Draining` or
    /// `Offline` one, is left untouched, so a newly started replica never
    /// re-activates it. Returns `true` if the cell was inserted.
    pub fn seed_cell(&self, req: &AdminRegisterCellRequest) -> CoreResult<bool> {
        let info = Self::validated(req)?;
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(registry) = &self.registry {
            let inserted = registry.seed_if_absent(&info)?.is_some();
            self.sync_locked(registry.as_ref())?;
            return Ok(inserted);
        }
        self.upsert_local(&info, false)
    }

    /// Caller holds `self.write`. Inserts, or replaces when `replace` is set.
    /// Returns `true` if the snapshot changed.
    fn upsert_local(&self, info: &CellInfo, replace: bool) -> CoreResult<bool> {
        let other = match info.pool {
            CellPool::Desktop => CellPool::Saas,
            CellPool::Saas => CellPool::Desktop,
        };
        if self.pool(other).load().get(&info.cell_id).is_some() {
            return Err(CoreError::Conflict(
                "cell_id is registered in the other pool; a cell cannot change pool",
            ));
        }
        let slot = self.pool(info.pool);
        let mut cells = slot.load().cells.clone();
        match cells.binary_search_by(|c| c.cell_id.cmp(&info.cell_id)) {
            Ok(_) if !replace => return Ok(false),
            Ok(i) => cells[i] = info.clone(),
            Err(i) => cells.insert(i, info.clone()),
        }
        slot.store(Arc::new(PoolSnapshot { cells }));
        self.notify_pool(info.pool);
        Ok(true)
    }

    fn set_status(&self, cell_id: &str, status: CellStatus) -> CoreResult<CellInfo> {
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(registry) = &self.registry {
            if !is_valid_id(cell_id) {
                return Err(CoreError::NotFound("cell".into()));
            }
            let (info, _) = registry.set_status(cell_id, status)?;
            self.sync_locked(registry.as_ref())?;
            return Ok(info);
        }
        for pool in [CellPool::Desktop, CellPool::Saas] {
            let slot = self.pool(pool);
            let snap = slot.load();
            if let Ok(i) = snap
                .cells
                .binary_search_by(|c| c.cell_id.as_str().cmp(cell_id))
            {
                let mut cells = snap.cells.clone();
                cells[i].status = status;
                let out = cells[i].clone();
                slot.store(Arc::new(PoolSnapshot { cells }));
                self.notify_pool(pool);
                return Ok(out);
            }
        }
        Err(CoreError::NotFound("cell".into()))
    }

    /// Stop placing new runs on a cell; pinned in-flight runs continue.
    pub fn drain_cell(&self, cell_id: &str) -> CoreResult<CellInfo> {
        self.set_status(cell_id, CellStatus::Draining)
    }

    /// Mark a cell unreachable; pinned runs get `503 CELL.UNAVAILABLE`.
    pub fn set_offline(&self, cell_id: &str) -> CoreResult<CellInfo> {
        self.set_status(cell_id, CellStatus::Offline)
    }

    /// Pick the cell for a **new** run of `tenant` in `pool`, pinning the
    /// tenant if needed. Only ever returns a cell of `pool`.
    pub fn assign_tenant(&self, pool: CellPool, tenant: &str) -> CoreResult<CellInfo> {
        self.assign_tenant_inner(pool, tenant, None)
    }

    /// Like [`Self::assign_tenant`], but atomically refuses to create a pin if
    /// `(tenant, seat)` is under erasure.
    pub fn assign_tenant_for_seat(
        &self,
        pool: CellPool,
        tenant: &str,
        seat: &str,
    ) -> CoreResult<CellInfo> {
        self.assign_tenant_inner(pool, tenant, Some(seat))
    }

    fn assign_tenant_inner(
        &self,
        pool: CellPool,
        tenant: &str,
        seat: Option<&str>,
    ) -> CoreResult<CellInfo> {
        let snap = self.pool(pool).load();
        let mut expected = self.pins.get(pool, tenant);
        // Bounded CAS loop; contention is limited to concurrent first runs of
        // one tenant.
        for _ in 0..4 {
            if let Some(pinned) = expected.as_deref().and_then(|id| snap.get(id)) {
                if pinned.status == CellStatus::Active {
                    return Self::checked(pool, pinned.clone());
                }
            }
            let chosen = self.least_loaded(&snap, pool, tenant)?;
            let res = match seat {
                Some(s) => self.pins.compare_and_set_for_seat(
                    pool,
                    tenant,
                    s,
                    expected.as_deref(),
                    &chosen.cell_id,
                ),
                None => self
                    .pins
                    .compare_and_set(pool, tenant, expected.as_deref(), &chosen.cell_id)
                    .map_err(PinCasError::Mismatch),
            };
            match res {
                Ok(()) => return Self::checked(pool, chosen),
                Err(PinCasError::Mismatch(current)) => expected = current,
                Err(PinCasError::SeatErased) => {
                    return Err(CoreError::Unauthorized("device has been revoked"))
                }
                Err(PinCasError::Unavailable) => return Err(self.unavailable()),
            }
        }
        Err(CoreError::Conflict("concurrent tenant placement"))
    }

    fn least_loaded(
        &self,
        snap: &PoolSnapshot,
        pool: CellPool,
        tenant: &str,
    ) -> CoreResult<CellInfo> {
        snap.cells
            .iter()
            .filter(|c| c.status == CellStatus::Active)
            .map(|c| (c, self.pins.tenant_count(pool, &c.cell_id)))
            .filter(|(c, n)| c.max_tenants == 0 || *n < u64::from(c.max_tenants))
            // Minimise load/weight without floats: compare n_a*w_b vs n_b*w_a.
            .min_by(|(a, na), (b, nb)| {
                let lhs = u128::from(*na) * u128::from(b.weight);
                let rhs = u128::from(*nb) * u128::from(a.weight);
                lhs.cmp(&rhs)
                    .then_with(|| hrw(tenant, &b.cell_id).cmp(&hrw(tenant, &a.cell_id)))
            })
            .map(|(c, _)| c.clone())
            .ok_or_else(|| self.unavailable())
    }

    /// The tenant's pin in `pool`, if any (tests and diagnostics).
    pub fn pinned_cell(&self, pool: CellPool, tenant: &str) -> Option<String> {
        self.pins.get(pool, tenant)
    }

    /// Delete the tenant's pins in both pools (account deletion). Fails closed
    /// on a store error.
    pub fn forget_tenant(&self, tenant: &str) -> CoreResult<usize> {
        let mut removed = 0;
        for pool in [CellPool::Desktop, CellPool::Saas] {
            removed += usize::from(self.pins.forget(pool, tenant)?);
        }
        Ok(removed)
    }

    /// Route an **in-flight** run to the cell sealed in its token.
    pub fn route_pinned(&self, pool: CellPool, cell_id: &str) -> CoreResult<CellInfo> {
        match self.pool(pool).load().get(cell_id) {
            Some(c) => match c.status {
                CellStatus::Active | CellStatus::Draining => Self::checked(pool, c.clone()),
                CellStatus::Offline => Err(self.unavailable()),
            },
            // Removed (or never existed in this pool). Never fall through to
            // the other pool.
            None => Err(self.unavailable()),
        }
    }

    /// Defence in depth: a result must belong to the requested pool.
    fn checked(pool: CellPool, cell: CellInfo) -> CoreResult<CellInfo> {
        if cell.pool == pool {
            Ok(cell)
        } else {
            Err(CoreError::PoolMismatch)
        }
    }
}

// ---------------------------------------------------------------------------
// Gateway → cell service signature
// ---------------------------------------------------------------------------

/// Headers a signed internal request carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSignature {
    pub ts_ms: u64,
    /// Lowercase hex HMAC-SHA256.
    pub sig: String,
}

/// Per-pool HMAC-SHA256 service key. Desktop and SaaS pools use different
/// keys, so a credential leaked from one pool cannot drive the other.
///
/// Canonical signing string (UTF-8, `\n`-separated):
///
/// ```text
/// tamma-brain-cell:v1
/// <METHOD>
/// <path>
/// <ts_ms>
/// <pool>
/// <cell_id>
/// <tenant_id>
/// <hex sha256(body)>
/// ```
pub struct CellServiceKey {
    mac: HmacSha256,
}

impl std::fmt::Debug for CellServiceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CellServiceKey(..)")
    }
}

/// Inputs bound by the service signature.
#[derive(Debug, Clone, Copy)]
pub struct SignedRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub pool: CellPool,
    pub cell_id: &'a str,
    pub tenant_id: &'a str,
    pub body: &'a [u8],
}

impl CellServiceKey {
    /// `material` must be at least 32 bytes.
    pub fn new(material: &[u8]) -> Option<Self> {
        if material.len() < 32 {
            return None;
        }
        Some(Self {
            mac: HmacSha256::new_from_slice(material).ok()?,
        })
    }

    /// Random key (tests).
    pub fn generate() -> (Self, Vec<u8>) {
        let material: [u8; 32] = rand::random();
        let k = Self {
            mac: HmacSha256::new_from_slice(&material)
                .unwrap_or_else(|_| unreachable!("hmac accepts any length")),
        };
        (k, material.to_vec())
    }

    fn mac_for(&self, r: &SignedRequest<'_>, ts_ms: u64) -> [u8; 32] {
        let body_hash = hex::encode(sha256(&[r.body]));
        let ts = ts_ms.to_string();
        let mut m = self.mac.clone();
        for part in [
            "tamma-brain-cell:v1",
            r.method,
            r.path,
            &ts,
            r.pool.as_str(),
            r.cell_id,
            r.tenant_id,
            &body_hash,
        ] {
            m.update(part.as_bytes());
            m.update(b"\n");
        }
        m.finalize().into_bytes().into()
    }

    pub fn sign(&self, r: &SignedRequest<'_>, ts_ms: u64) -> ServiceSignature {
        ServiceSignature {
            ts_ms,
            sig: hex::encode(self.mac_for(r, ts_ms)),
        }
    }

    /// Verify a presented signature (cell side). Constant-time compare and a
    /// `±max_skew_ms` freshness window.
    pub fn verify(
        &self,
        r: &SignedRequest<'_>,
        ts_ms: u64,
        presented_hex: &str,
        now_ms: u64,
        max_skew_ms: u64,
    ) -> bool {
        if now_ms.abs_diff(ts_ms) > max_skew_ms {
            return false;
        }
        let Ok(presented) = hex::decode(presented_hex) else {
            return false;
        };
        ct_eq(&presented, &self.mac_for(r, ts_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(id: &str, pool: CellPool) -> AdminRegisterCellRequest {
        AdminRegisterCellRequest {
            cell_id: id.into(),
            pool,
            base_url: format!("http://{id}.cells.internal:8080/"),
            region: "eu-1".into(),
            weight: 100,
            max_tenants: 0,
        }
    }

    fn dir() -> CellDirectory {
        let d = CellDirectory::default();
        d.register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("d1");
        d.register_cell(&reg("saas-cell-1", CellPool::Saas))
            .expect("s1");
        d
    }

    #[test]
    fn pools_are_strictly_disjoint() {
        let d = dir();
        for i in 0..200 {
            let t = format!("tenant-{i}");
            assert_eq!(
                d.assign_tenant(CellPool::Desktop, &t).expect("d").pool,
                CellPool::Desktop
            );
            assert_eq!(
                d.assign_tenant(CellPool::Saas, &t).expect("s").cell_id,
                "saas-cell-1"
            );
        }
        // Pinned routing never crosses pools, even with a valid foreign id.
        assert!(matches!(
            d.route_pinned(CellPool::Desktop, "saas-cell-1"),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert!(d.route_pinned(CellPool::Saas, "desktop-cell-1").is_err());
        // An empty pool never borrows from the other pool.
        let only_desktop = CellDirectory::default();
        only_desktop
            .register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("d1");
        assert!(matches!(
            only_desktop.assign_tenant(CellPool::Saas, "t"),
            Err(CoreError::CellUnavailable { .. })
        ));
    }

    #[test]
    fn cell_id_cannot_move_between_pools() {
        let d = dir();
        let r = d.register_cell(&reg("desktop-cell-1", CellPool::Saas));
        assert!(matches!(r, Err(CoreError::Conflict(_))));
        assert_eq!(
            d.get("desktop-cell-1").expect("cell").pool,
            CellPool::Desktop
        );
    }

    #[test]
    fn scale_out_keeps_existing_tenants_and_fills_new_cell() {
        let d = dir();
        let first = d.assign_tenant(CellPool::Desktop, "tenant-a").expect("a");
        assert_eq!(first.cell_id, "desktop-cell-1");
        d.register_cell(&reg("desktop-cell-2", CellPool::Desktop))
            .expect("d2");
        // Existing tenant stays put.
        for _ in 0..10 {
            assert_eq!(
                d.assign_tenant(CellPool::Desktop, "tenant-a")
                    .expect("a")
                    .cell_id,
                "desktop-cell-1"
            );
        }
        // The next new tenant fills the empty cell.
        assert_eq!(
            d.assign_tenant(CellPool::Desktop, "tenant-b")
                .expect("b")
                .cell_id,
            "desktop-cell-2"
        );
        // Load then balances across both.
        let mut on_two = 0;
        for i in 0..100 {
            if d.assign_tenant(CellPool::Desktop, &format!("n-{i}"))
                .expect("n")
                .cell_id
                == "desktop-cell-2"
            {
                on_two += 1;
            }
        }
        assert!((45..=55).contains(&on_two), "balanced: {on_two}");
    }

    #[test]
    fn drain_moves_new_runs_but_pinned_runs_continue() {
        let d = dir();
        d.assign_tenant(CellPool::Desktop, "tenant-a").expect("a");
        d.register_cell(&reg("desktop-cell-2", CellPool::Desktop))
            .expect("d2");
        d.drain_cell("desktop-cell-1").expect("drain");
        // In-flight run pinned to the draining cell keeps routing there.
        assert_eq!(
            d.route_pinned(CellPool::Desktop, "desktop-cell-1")
                .expect("pinned")
                .status,
            CellStatus::Draining
        );
        // New runs for the same tenant migrate.
        assert_eq!(
            d.assign_tenant(CellPool::Desktop, "tenant-a")
                .expect("a")
                .cell_id,
            "desktop-cell-2"
        );
        d.set_offline("desktop-cell-1").expect("offline");
        assert!(matches!(
            d.route_pinned(CellPool::Desktop, "desktop-cell-1"),
            Err(CoreError::CellUnavailable { retry_after_ms }) if retry_after_ms > 0
        ));
        d.set_offline("desktop-cell-2").expect("offline");
        assert!(d.assign_tenant(CellPool::Desktop, "tenant-z").is_err());
        assert!(d.drain_cell("nope").is_err());
    }

    fn replicas() -> (CellDirectory, CellDirectory, Arc<InMemoryCellRegistryStore>) {
        let registry = Arc::new(InMemoryCellRegistryStore::new());
        let pins: Arc<dyn TenantCellStore> = Arc::new(InMemoryTenantCellStore::new());
        let a = CellDirectory::with_registry(pins.clone(), registry.clone());
        let b = CellDirectory::with_registry(pins, registry.clone());
        (a, b, registry)
    }

    #[test]
    fn registry_propagates_lifecycle_between_replicas() {
        let (a, b, _) = replicas();
        assert!(a.has_registry());
        assert_eq!(b.synced_version(), None);
        assert!(b.sync_from_registry().expect("first sync loads"));
        assert_eq!(b.synced_version(), Some(0));

        a.register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("register");
        // The writer sees its own write synchronously.
        assert_eq!(a.list_cells().len(), 1);
        assert!(b.get("desktop-cell-1").is_none(), "not yet synced");
        assert!(b.sync_from_registry().expect("sync"));
        assert!(
            !b.sync_from_registry().expect("unchanged"),
            "version unchanged"
        );
        assert_eq!(b.synced_version(), a.synced_version());
        assert_eq!(
            b.assign_tenant(CellPool::Desktop, "t1")
                .expect("place")
                .cell_id,
            "desktop-cell-1"
        );

        a.drain_cell("desktop-cell-1").expect("drain");
        b.sync_from_registry().expect("sync");
        assert!(matches!(
            b.assign_tenant(CellPool::Desktop, "t2"),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert_eq!(
            b.route_pinned(CellPool::Desktop, "desktop-cell-1")
                .expect("pinned")
                .status,
            CellStatus::Draining
        );

        b.set_offline("desktop-cell-1").expect("offline");
        a.sync_from_registry().expect("sync");
        assert!(matches!(
            a.route_pinned(CellPool::Desktop, "desktop-cell-1"),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert!(matches!(a.drain_cell("nope"), Err(CoreError::NotFound(_))));
    }

    #[test]
    fn registry_rejects_pool_change_and_seed_never_reactivates() {
        let (a, b, _) = replicas();
        a.register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("register");
        // B has not synced yet, but the registry still rejects the move.
        assert!(matches!(
            b.register_cell(&reg("desktop-cell-1", CellPool::Saas)),
            Err(CoreError::Conflict(_))
        ));
        assert!(matches!(
            b.seed_cell(&reg("desktop-cell-1", CellPool::Saas)),
            Err(CoreError::Conflict(_))
        ));
        a.drain_cell("desktop-cell-1").expect("drain");
        // A new replica seeding its static list leaves the draining cell alone.
        assert!(!b
            .seed_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("seed"));
        assert_eq!(
            b.get("desktop-cell-1").expect("synced by seed").status,
            CellStatus::Draining
        );
        assert!(b
            .seed_cell(&reg("desktop-cell-2", CellPool::Desktop))
            .expect("seed"));
        a.sync_from_registry().expect("sync");
        assert_eq!(a.list_pool(CellPool::Desktop).len(), 2);
        // Explicit re-registration does re-activate.
        a.register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("reactivate");
        assert_eq!(
            a.get("desktop-cell-1").expect("cell").status,
            CellStatus::Active
        );
    }

    #[test]
    fn registry_entries_are_revalidated_on_sync() {
        let (a, _, registry) = replicas();
        a.register_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("register");
        let good = a.list_cells();
        for bad_url in [
            "http://user:pw@evil",
            "ftp://x",
            "http://h?x=1",
            "http://h/",
        ] {
            let mut planted = good[0].clone();
            planted.cell_id = "planted".into();
            planted.base_url = bad_url.into();
            registry.upsert(&planted).expect("raw write");
            assert!(matches!(
                a.sync_from_registry(),
                Err(CoreError::Internal(_))
            ));
            assert_eq!(a.list_cells(), good, "last good snapshot kept");
        }
    }

    #[test]
    fn local_seed_is_insert_only() {
        let d = dir();
        d.drain_cell("desktop-cell-1").expect("drain");
        assert!(!d
            .seed_cell(&reg("desktop-cell-1", CellPool::Desktop))
            .expect("seed"));
        assert_eq!(
            d.get("desktop-cell-1").expect("cell").status,
            CellStatus::Draining
        );
        assert!(d.seed_cell(&reg("saas-cell-1", CellPool::Desktop)).is_err());
        assert!(!d.sync_from_registry().expect("no registry"));
    }

    #[test]
    fn capacity_and_weight_are_honoured() {
        let d = CellDirectory::default();
        let mut small = reg("desktop-small", CellPool::Desktop);
        small.max_tenants = 2;
        d.register_cell(&small).expect("small");
        let mut big = reg("desktop-big", CellPool::Desktop);
        big.weight = 300;
        d.register_cell(&big).expect("big");
        let mut counts = std::collections::HashMap::new();
        for i in 0..40 {
            let c = d
                .assign_tenant(CellPool::Desktop, &format!("t{i}"))
                .expect("cell");
            *counts.entry(c.cell_id).or_insert(0) += 1;
        }
        assert_eq!(counts.get("desktop-small"), Some(&2));
        assert_eq!(counts.get("desktop-big"), Some(&38));
    }

    #[test]
    fn base_url_validation() {
        assert_eq!(
            normalize_base_url("https://cell.internal:8443/").expect("ok"),
            "https://cell.internal:8443"
        );
        for bad in [
            "ftp://x",
            "https://user:pw@host",
            "http://host?x=1",
            "http://",
            "host:80",
            "http://a b",
        ] {
            assert!(normalize_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn service_signature_binds_every_field() {
        let (k, _) = CellServiceKey::generate();
        let body = br#"{"a":1}"#;
        let r = SignedRequest {
            method: "POST",
            path: "/internal/brain/v1/workflows/start",
            pool: CellPool::Desktop,
            cell_id: "desktop-cell-1",
            tenant_id: "tenant-a",
            body,
        };
        let s = k.sign(&r, 1_000);
        assert!(k.verify(&r, s.ts_ms, &s.sig, 1_500, 30_000));
        assert!(!k.verify(&r, s.ts_ms, &s.sig, 100_000, 30_000), "stale");
        let variants = [
            SignedRequest {
                pool: CellPool::Saas,
                ..r
            },
            SignedRequest {
                cell_id: "desktop-cell-2",
                ..r
            },
            SignedRequest {
                tenant_id: "tenant-b",
                ..r
            },
            SignedRequest {
                path: "/internal/brain/v1/orc/decide",
                ..r
            },
            SignedRequest { method: "PUT", ..r },
            SignedRequest { body: b"{}", ..r },
        ];
        for v in variants {
            assert!(!k.verify(&v, s.ts_ms, &s.sig, 1_500, 30_000));
        }
        assert!(!k.verify(&r, s.ts_ms + 1, &s.sig, 1_500, 30_000));
        let (other, _) = CellServiceKey::generate();
        assert!(!other.verify(&r, s.ts_ms, &s.sig, 1_500, 30_000));
        assert!(!k.verify(&r, s.ts_ms, "zz", 1_500, 30_000));
        assert!(CellServiceKey::new(&rand::random::<[u8; 16]>()).is_none());
    }
}
