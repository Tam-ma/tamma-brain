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

use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tamma_brain_protocol::{
    admin::{AdminRegisterCellRequest, CellInfo, CellStatus},
    CellPool,
};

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
    /// Number of tenants currently pinned to `cell_id` in `pool`.
    fn tenant_count(&self, pool: CellPool, cell_id: &str) -> u64;
}

#[derive(Default)]
pub struct InMemoryTenantCellStore {
    pins: DashMap<(CellPool, String), String>,
    counts: DashMap<(CellPool, String), u64>,
}

impl InMemoryTenantCellStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TenantCellStore for InMemoryTenantCellStore {
    fn get(&self, pool: CellPool, tenant: &str) -> Option<String> {
        self.pins
            .get(&(pool, tenant.to_string()))
            .map(|v| v.clone())
    }

    fn compare_and_set(
        &self,
        pool: CellPool,
        tenant: &str,
        expected: Option<&str>,
        cell_id: &str,
    ) -> Result<(), Option<String>> {
        use dashmap::mapref::entry::Entry;
        let previous = match self.pins.entry((pool, tenant.to_string())) {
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
            if let Some(mut c) = self.counts.get_mut(&(pool, prev)) {
                *c = c.saturating_sub(1);
            }
        }
        *self.counts.entry((pool, cell_id.to_string())).or_insert(0) += 1;
        Ok(())
    }

    fn tenant_count(&self, pool: CellPool, cell_id: &str) -> u64 {
        self.counts
            .get(&(pool, cell_id.to_string()))
            .map(|c| *c)
            .unwrap_or(0)
    }
}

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

/// Thread-safe cell directory with two disjoint pools.
///
/// Reads are lock-free (`ArcSwap` snapshot loads); writes are serialised by a
/// mutex and publish a fresh snapshot, so readers never see a half-applied
/// change.
pub struct CellDirectory {
    desktop_cells: ArcSwap<PoolSnapshot>,
    saas_cells: ArcSwap<PoolSnapshot>,
    pins: Arc<dyn TenantCellStore>,
    write: Mutex<()>,
    retry_after_ms: u64,
}

impl std::fmt::Debug for CellDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellDirectory")
            .field("desktop_cells", &self.desktop_cells.load().cells.len())
            .field("saas_cells", &self.saas_cells.load().cells.len())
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
            write: Mutex::new(()),
            retry_after_ms: DEFAULT_CELL_RETRY_AFTER_MS,
        }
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

    fn unavailable(&self) -> CoreError {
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

    /// Register a new cell (status `Active`) or update an existing one's
    /// address/weight/capacity. Re-registering a draining or offline cell
    /// re-activates it. A cell's pool is immutable.
    pub fn register_cell(&self, req: &AdminRegisterCellRequest) -> CoreResult<CellInfo> {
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
        let info = CellInfo {
            cell_id: req.cell_id.clone(),
            pool: req.pool,
            base_url: normalize_base_url(&req.base_url)?,
            region: req.region.clone(),
            status: CellStatus::Active,
            weight: req.weight,
            max_tenants: req.max_tenants,
        };
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let other = match req.pool {
            CellPool::Desktop => CellPool::Saas,
            CellPool::Saas => CellPool::Desktop,
        };
        if self.pool(other).load().get(&req.cell_id).is_some() {
            return Err(CoreError::Conflict(
                "cell_id is registered in the other pool; a cell cannot change pool",
            ));
        }
        let slot = self.pool(req.pool);
        let mut cells = slot.load().cells.clone();
        match cells.binary_search_by(|c| c.cell_id.cmp(&info.cell_id)) {
            Ok(i) => cells[i] = info.clone(),
            Err(i) => cells.insert(i, info.clone()),
        }
        slot.store(Arc::new(PoolSnapshot { cells }));
        Ok(info)
    }

    fn set_status(&self, cell_id: &str, status: CellStatus) -> CoreResult<CellInfo> {
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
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
            match self
                .pins
                .compare_and_set(pool, tenant, expected.as_deref(), &chosen.cell_id)
            {
                Ok(()) => return Self::checked(pool, chosen),
                Err(current) => expected = current,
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
