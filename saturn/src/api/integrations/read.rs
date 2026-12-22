use super::helpers::{build_envelope, find, header};
use super::{derive_status, IntegrationEnvelope, IntegrationSummary, ScheduleSummary};
use crate::api::{ensure_agent_exists, ApiError, AppState};
use crate::db;
use axum::extract::{Path, State};
use axum::Json;

pub(super) async fn list_integrations(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
) -> Result<Json<Vec<IntegrationSummary>>, ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    let rows = db::get_integrations_with_creators_for_agent(&state.pool, &agent_id).await?;
    let mut out = Vec::with_capacity(rows.len());
    for (row, creator_display_name) in rows {
        out.push(IntegrationSummary {
            header: header(&row, &agent_id, creator_display_name)?,
            status: derive_status(&row.kind, &row.config),
            schedule: ScheduleSummary::from_row(&row),
        });
    }
    Ok(Json(out))
}

pub(super) async fn get_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
) -> Result<Json<IntegrationEnvelope>, ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    let row = find(&state, &int_id).await?;
    Ok(Json(build_envelope(&state, &agent_id, &row).await?))
}
