//! Admin pack lifecycle endpoints (admin bearer only).
//!
//! Every publish is fully verified — Ed25519 manifest signature, per-file
//! SHA-256, and complete graph compilation — *before* the registry is touched.
//! The registry then swaps in a new state atomically, so a rejected update
//! never disturbs live traffic.

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use tamma_brain_core::{
    pack::{load_signed_pack_dir, verify_wire_bundle},
    CoreError,
};
use tamma_brain_protocol::{
    admin::{
        AdminCellListResponse, AdminDrainCellRequest, AdminRegisterCellRequest, PackListResponse,
        PackVersionRequest, PublishPackRequest,
    },
    ErrorCode,
};

use crate::{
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

pub async fn list(State(st): State<AppState>, _: Admin) -> Json<PackListResponse> {
    Json(st.engine.registry().list())
}

pub async fn publish(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<PublishPackRequest>,
) -> Result<impl IntoResponse, ApiError> {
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
    st.engine.registry().activate(&req.pack_version)?;
    tracing::info!(pack_version = %req.pack_version, "pack activated");
    Ok(Json(st.engine.registry().list()))
}

pub async fn retire(
    State(st): State<AppState>,
    _: Admin,
    WireJson(req): WireJson<PackVersionRequest>,
) -> Result<Json<PackListResponse>, ApiError> {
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
