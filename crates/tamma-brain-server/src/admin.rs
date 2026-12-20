//! Admin endpoints: the cells and an analytics snapshot (admin bearer only).

use std::sync::atomic::Ordering::Relaxed;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use tamma_brain_protocol::{
    admin::{
        AdminAnalyticsResponse, AdminCellListResponse, AdminDrainCellRequest,
        AdminRegisterCellRequest, CellAnalyticsSummary, CellStatus, PackAnalyticsSummary,
        PackListResponse,
    },
    CellPool,
};

use crate::{
    error::ApiError,
    extract::{Admin, WireJson},
    state::AppState,
};

/// Always empty: the cells have the flows. The admin site still asks.
pub async fn list_packs(_: Admin) -> Json<PackListResponse> {
    Json(PackListResponse { packs: Vec::new() })
}

// ---------------------------------------------------------------------------
// Elsa cell pools
// ---------------------------------------------------------------------------

fn cell_list(st: &AppState) -> Json<AdminCellListResponse> {
    Json(AdminCellListResponse {
        cells: st.cells.list_cells(),
    })
}

/// Always fresh: re-syncs from the shared registry (one `GET` if unchanged)
/// so an admin sees changes made on other replicas immediately.
pub async fn list_cells(
    State(st): State<AppState>,
    _: Admin,
) -> Result<Json<AdminCellListResponse>, ApiError> {
    st.cells.sync_from_registry()?;
    Ok(cell_list(&st))
}

pub async fn register_cell(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<AdminRegisterCellRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let info = st.cells.register_cell(&req)?;
    tracing::info!(cell_id = %info.cell_id, pool = info.pool.as_str(), "cell registered");
    Ok((StatusCode::CREATED, cell_list(&st)))
}

pub async fn drain_cell(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<AdminDrainCellRequest>,
) -> Result<Json<AdminCellListResponse>, ApiError> {
    let info = st.cells.drain_cell(&req.cell_id)?;
    tracing::info!(cell_id = %info.cell_id, pool = info.pool.as_str(), "cell draining");
    Ok(cell_list(&st))
}

pub async fn offline_cell(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<AdminDrainCellRequest>,
) -> Result<Json<AdminCellListResponse>, ApiError> {
    let info = st.cells.set_offline(&req.cell_id)?;
    tracing::warn!(cell_id = %info.cell_id, pool = info.pool.as_str(), "cell offline");
    Ok(cell_list(&st))
}

// ---------------------------------------------------------------------------
// Brainalytics JSON snapshot
// ---------------------------------------------------------------------------

/// Live analytics snapshot for the Brainalytics Admin Console.
/// Re-syncs cells best-effort so a Redis hiccup never blocks observability.
pub async fn analytics(State(st): State<AppState>, _: Admin) -> Json<AdminAnalyticsResponse> {
    if let Err(e) = st.cells.sync_from_registry() {
        tracing::warn!(error = %e, "cell registry sync failed during analytics snapshot");
    }
    let audit_stats = st.audit.stats();
    let (uptime_seconds, totals, routes) = st.metrics.snapshot(
        audit_stats.written.load(Relaxed),
        audit_stats.dropped.load(Relaxed),
    );

    // The cells have the flows. The admin site still reads these counts.
    let packs = PackAnalyticsSummary {
        total: 0,
        active: 0,
        canary: 0,
        draining: 0,
        retired: 0,
        active_version: None,
    };

    let cell_list = st.cells.list_cells();
    let mut cells = CellAnalyticsSummary {
        total: cell_list.len() as u64,
        active: 0,
        draining: 0,
        offline: 0,
        desktop_total: 0,
        desktop_active: 0,
        saas_total: 0,
        saas_active: 0,
    };
    for c in &cell_list {
        match c.status {
            CellStatus::Active => cells.active += 1,
            CellStatus::Draining => cells.draining += 1,
            CellStatus::Offline => cells.offline += 1,
        }
        match c.pool {
            CellPool::Desktop => {
                cells.desktop_total += 1;
                if c.status == CellStatus::Active {
                    cells.desktop_active += 1;
                }
            }
            CellPool::Saas => {
                cells.saas_total += 1;
                if c.status == CellStatus::Active {
                    cells.saas_active += 1;
                }
            }
        }
    }

    Json(AdminAnalyticsResponse {
        generated_at_ms: st.now(),
        uptime_seconds,
        backend: "elsa_cells".into(),
        audit_healthy: st.audit.is_healthy(),
        totals,
        routes,
        packs,
        cells,
    })
}
