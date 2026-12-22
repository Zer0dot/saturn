use super::{parse_config, IntegrationConfig, IntegrationEnvelope, IntegrationHeader, UserRef};
use crate::api::{ApiError, AppState};
use crate::db;
use axum::http::StatusCode;

pub(in crate::api) fn not_found() -> ApiError {
    ApiError::not_found("not_found", "Integration not found")
}

pub(in crate::api) async fn find(state: &AppState, id: &str) -> Result<db::Integration, ApiError> {
    db::get_integration(&state.pool, id)
        .await?
        .ok_or_else(not_found)
}

/// 404 unless the path agent can reach the row; otherwise the path agent
/// would pick whose SSRF host grants apply to someone else's integration.
pub(super) async fn ensure_integration_belongs_to_agent(
    state: &AppState,
    agent_id: &str,
    int_id: &str,
) -> Result<(), ApiError> {
    if !db::agent_can_reach_integration(&state.pool, agent_id, int_id).await? {
        return Err(not_found());
    }
    Ok(())
}

/// `display_name` comes pre-resolved so list pages avoid N+1 user reads.
pub(super) fn header(
    row: &db::Integration,
    agent_id: &str,
    display_name: Option<String>,
) -> Result<IntegrationHeader, ApiError> {
    let (created_by, created_by_agent) = match row.created_by_kind.as_str() {
        "user" => {
            let display_name = display_name.unwrap_or_else(|| "(deleted user)".to_string());
            let id = row.created_by_id.clone();
            (Some(UserRef { id, display_name }), None)
        }
        "agent" => (None, Some(row.created_by_id.clone())),
        _ => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_creator_kind",
                "Stored created_by_kind is not 'user' or 'agent'",
            ))
        }
    };
    Ok(IntegrationHeader {
        id: row.id.clone(),
        agent_id: agent_id.to_string(),
        kind: row.kind.clone(),
        name: row.title.clone(),
        scope: row.scope.clone(),
        created_by,
        created_by_agent,
        created_at: row.created_at,
    })
}

pub(super) async fn build_envelope(
    state: &AppState,
    agent_id: &str,
    row: &db::Integration,
) -> Result<IntegrationEnvelope, ApiError> {
    let display_name = match row.created_by_kind.as_str() {
        "user" => db::get_user(&state.pool, &row.created_by_id)
            .await?
            .map(|u| u.display_name),
        _ => None,
    };
    let header = header(row, agent_id, display_name)?;
    let mut config = parse_config(&row.id, &row.kind, &row.config);
    // Stored webhook paths are unprefixed; emit the routed public path.
    if let IntegrationConfig::Webhook(webhook) = &mut config {
        webhook.url = format!("{}{}", state.config.api.path_prefix, webhook.url);
    }
    Ok(IntegrationEnvelope { header, config })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn header_projects_the_row_and_resolves_each_creator_kind() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "owner").await;
        let new = db::NewAttachedIntegration::by_agent("http", "hook", "{}", &agent.id);
        let mut row = db::create_attached_integration(&pool, &new).await.unwrap();
        let project = |row: &db::Integration, name: Option<&str>| {
            header(row, "path-agent", name.map(str::to_owned))
                .map(|header| serde_json::to_value(header).unwrap())
        };
        let expected = |by: serde_json::Value, by_agent: serde_json::Value| {
            json!({
                "id": row.id,
                "agent_id": "path-agent",
                "kind": "http",
                "name": "hook",
                "scope": row.scope,
                "created_by": by,
                "created_by_agent": by_agent,
                "created_at": row.created_at,
            })
        };
        let user = |name: &str| json!({"id": agent.id, "display_name": name});
        let by_agent = expected(json!(null), json!(agent.id));
        let by_user = expected(user("Ada"), json!(null));
        let by_deleted_user = expected(user("(deleted user)"), json!(null));

        assert_eq!(project(&row, None).unwrap(), by_agent);
        row.created_by_kind = "user".into();
        assert_eq!(project(&row, Some("Ada")).unwrap(), by_user);
        assert_eq!(project(&row, None).unwrap(), by_deleted_user);
        row.created_by_kind = "system".into();
        let error = project(&row, None).unwrap_err();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.code, "invalid_creator_kind");
    }
}
