//! Admin pack lifecycle endpoints (admin bearer only).
//!
//! Every publish is fully verified — Ed25519 manifest signature, per-file
//! SHA-256, and complete graph compilation — *before* the registry is touched.
//! The registry then swaps in a new state atomically, so a rejected update
//! never disturbs live traffic.

use std::sync::atomic::Ordering::Relaxed;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use tamma_brain_core::{
    pack::{load_signed_pack_dir, verify_wire_bundle},
    CoreError,
};
use tamma_brain_protocol::{
    admin::{
        AdminAnalyticsResponse, AdminCellListResponse, AdminDrainCellRequest,
        AdminRegisterCellRequest, CellAnalyticsSummary, CellStatus, PackAnalyticsSummary,
        PackListResponse, PackState, PackVersionRequest, PublishPackRequest,
    },
    CellPool, ErrorCode,
};

use crate::{
    backend::BackendKind,
    error::ApiError,
    extract::{Admin, WireJson},
    state::AppState,
};

fn validation_failed(e: CoreError) -> ApiError {
    match e {
        // Admin callers get the precise validation reason.
        CoreError::Pack(msg) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::BadRequest,
            format!("pack validation failed: {msg}"),
        ),
        other => other.into(),
    }
}

/// Only the pack engine runs packs. With Elsa cells a change here would
/// look done and have no effect.
fn runs_packs(st: &AppState) -> Result<(), ApiError> {
    match st.backend.kind() {
        BackendKind::Pack => Ok(()),
        BackendKind::ElsaCells => Err(CoreError::Conflict(
            "the Elsa cells have the flows; this gateway has no packs",
        )
        .into()),
    }
}

pub async fn list(State(st): State<AppState>, _: Admin) -> Json<PackListResponse> {
    Json(st.engine.registry().list())
}

pub async fn publish(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<PublishPackRequest>,
) -> Result<impl IntoResponse, ApiError> {
    runs_packs(&st)?;
    let pack = match &req.bundle {
        Some(bundle) => verify_wire_bundle(bundle, &st.pack_keys),
        None => match &st.pack_dir {
            Some(dir) => load_signed_pack_dir(dir, &st.pack_keys),
            None => Err(CoreError::BadRequest(
                "no bundle supplied and no pack directory configured".into(),
            )),
        },
    }
    .map_err(validation_failed)?;
    let version = pack.version_tag.clone();
    let state =
        st.engine
            .registry()
            .publish(pack, req.keep_canary, req.canary_tenants, st.now())?;
    tracing::info!(pack_version = %version, state = ?state, "pack published");
    Ok((StatusCode::CREATED, Json(st.engine.registry().list())))
}

pub async fn activate(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<PackVersionRequest>,
) -> Result<Json<PackListResponse>, ApiError> {
    runs_packs(&st)?;
    st.engine.registry().activate(&req.pack_version)?;
    tracing::info!(pack_version = %req.pack_version, "pack activated");
    Ok(Json(st.engine.registry().list()))
}

pub async fn retire(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<PackVersionRequest>,
) -> Result<Json<PackListResponse>, ApiError> {
    runs_packs(&st)?;
    st.engine.registry().retire(&req.pack_version)?;
    tracing::info!(pack_version = %req.pack_version, "pack retired");
    Ok(Json(st.engine.registry().list()))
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

    let pack_list = st.engine.registry().list();
    let mut packs = PackAnalyticsSummary {
        total: pack_list.packs.len() as u64,
        active: 0,
        canary: 0,
        draining: 0,
        retired: 0,
        active_version: None,
    };
    for p in &pack_list.packs {
        match p.state {
            PackState::Active => {
                packs.active += 1;
                packs.active_version = Some(p.pack_version.clone());
            }
            PackState::Canary => packs.canary += 1,
            PackState::Draining => packs.draining += 1,
            PackState::Retired => packs.retired += 1,
        }
    }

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

    let backend = match st.backend.kind() {
        BackendKind::Pack => "pack",
        BackendKind::ElsaCells => "elsa_cells",
    };

    Json(AdminAnalyticsResponse {
        generated_at_ms: st.now(),
        uptime_seconds,
        backend: backend.to_string(),
        audit_healthy: st.audit.is_healthy(),
        totals,
        routes,
        packs,
        cells,
    })
}
