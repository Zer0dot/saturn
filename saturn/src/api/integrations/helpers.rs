use super::{parse_config, IntegrationConfig, IntegrationEnvelope, UserRef};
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

/// Rejects an `/agents/{agent_id}/integrations/{int_id}` path where the row
/// isn't the agent's. Without it the path agent only selects *whose* SSRF host
/// grants apply, while the write lands on someone else's integration.
pub(super) async fn ensure_integration_belongs_to_agent(
    state: &AppState,
    agent_id: &str,
    int_id: &str,
) -> Result<(), Response> {
    match db::agent_can_reach_integration(&state.pool, agent_id, int_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Integration not found",
        )),
        Err(e) => Err(db_error(e)),
    }
}

/// Sync variant: display_name pre-resolved via JOIN, avoids N+1 `get_user` calls.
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
    let display_name = if row.created_by_kind == "user" {
        db::get_user(&state.pool, &row.created_by_id)
            .await
            .map_err(db_error)?
            .map(|u| u.display_name)
    } else {
        None
    };
    let (created_by, created_by_agent) =
        resolve_creator_with_name(&row.created_by_kind, &row.created_by_id, display_name)?;
    let mut config = parse_config(&row.id, &row.kind, &row.config);
    // Stored webhook paths are unprefixed; emit the routed public path.
    if let IntegrationConfig::Webhook(webhook) = &mut config {
        webhook.url = format!("{}{}", state.config.api.path_prefix, webhook.url);
    }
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
