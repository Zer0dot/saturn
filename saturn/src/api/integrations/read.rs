use super::helpers::{build_envelope, ensure_agent_exists, resolve_creator_with_name};
use super::{derive_status, IntegrationSummary, ScheduleSummary};
use crate::api::{db_error, error_response, AppState};
use crate::db;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

pub(super) async fn list_integrations(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let rows = match db::get_integrations_with_creators_for_agent(&state.pool, &agent_id).await {
        Ok(r) => r,
        Err(e) => return db_error(e),
    };

    let mut out: Vec<IntegrationSummary> = Vec::with_capacity(rows.len());
    for (row, creator_display_name) in rows {
        let (created_by, created_by_agent) = match resolve_creator_with_name(
            &row.created_by_kind,
            &row.created_by_id,
            creator_display_name,
        ) {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };
        let status = derive_status(&row.kind, &row.config);
        out.push(IntegrationSummary {
            id: row.id.clone(),
            agent_id: agent_id.clone(),
            kind: row.kind.clone(),
            name: row.title.clone(),
            scope: row.scope.clone(),
            created_by,
            created_by_agent,
            created_at: row.created_at,
            status,
            schedule: ScheduleSummary::from_row(&row),
        });
    }
    Json(out).into_response()
}

pub(super) async fn get_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let row = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    match build_envelope(&state, &agent_id, &row).await {
        Ok(env) => Json(env).into_response(),
        Err(resp) => resp,
    }
}
