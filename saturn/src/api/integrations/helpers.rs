// =============================================================================
// Helpers
// =============================================================================

use super::{parse_config, IntegrationEnvelope, UserRef};
use crate::api::{db_error, error_response, AppState};
use crate::db;
use axum::http::StatusCode;
use axum::response::Response;

pub(super) async fn ensure_agent_exists(state: &AppState, agent_id: &str) -> Result<(), Response> {
    match db::get_agent(&state.pool, agent_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Agent not found",
        )),
        Err(e) => Err(db_error(e)),
    }
}

async fn resolve_creator(
    state: &AppState,
    kind: &str,
    id: &str,
) -> Result<(Option<UserRef>, Option<String>), Response> {
    match kind {
        "user" => match db::get_user(&state.pool, id).await {
            Ok(Some(u)) => Ok((
                Some(UserRef {
                    id: u.id,
                    display_name: u.display_name,
                }),
                None,
            )),
            // Orphaned reference (user deleted). Surface the raw id so the
            // visualizer can fall back gracefully without 500ing the request.
            Ok(None) => Ok((
                Some(UserRef {
                    id: id.to_string(),
                    display_name: "(deleted user)".to_string(),
                }),
                None,
            )),
            Err(e) => Err(db_error(e)),
        },
        "agent" => Ok((None, Some(id.to_string()))),
        _ => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_creator_kind",
            "Stored created_by_kind is not 'user' or 'agent'",
        )),
    }
}

/// Synchronous variant for the list path where the creator's display_name was
/// already resolved via the SQL JOIN in `get_integrations_with_creators_for_agent`.
/// Avoids the N+1 `get_user` per row that `resolve_creator` otherwise does.
#[allow(clippy::result_large_err)]
pub(super) fn resolve_creator_with_name(
    kind: &str,
    id: &str,
    display_name: Option<String>,
) -> Result<(Option<UserRef>, Option<String>), Response> {
    match kind {
        "user" => Ok((
            Some(UserRef {
                id: id.to_string(),
                display_name: display_name.unwrap_or_else(|| "(deleted user)".to_string()),
            }),
            None,
        )),
        "agent" => Ok((None, Some(id.to_string()))),
        _ => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_creator_kind",
            "Stored created_by_kind is not 'user' or 'agent'",
        )),
    }
}

pub(super) async fn build_envelope(
    state: &AppState,
    agent_id: &str,
    row: &db::Integration,
) -> Result<IntegrationEnvelope, Response> {
    let (created_by, created_by_agent) =
        resolve_creator(state, &row.created_by_kind, &row.created_by_id).await?;
    let config = parse_config(&row.id, &row.kind, &row.config);
    Ok(IntegrationEnvelope {
        id: row.id.clone(),
        agent_id: agent_id.to_string(),
        kind: row.kind.clone(),
        name: row.title.clone(),
        scope: row.scope.clone(),
        created_by,
        created_by_agent,
        created_at: row.created_at,
        config,
    })
}
