use super::AppState;
use crate::{
    api::{auth::CurrentUser, ApiError},
    db,
};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) async fn issue(
    State(state): State<AppState>,
    Path((agent, watcher)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> impl IntoResponse {
    let response = issue_for_owner(&state.pool, &agent, &watcher, &user.id).await;
    ([(header::CACHE_CONTROL, "no-store")], response)
}

pub(super) fn supports_pairing(config: &Value) -> bool {
    let install = &config["common_install"];
    let revision = install["revision"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    install["slug"] == "slack"
        && revision.is_some_and(|id| !id.is_nil())
        && config["enabled"] == true
        && config["persistent"] == true
}

async fn issue_for_owner(
    pool: &db::SqlitePool,
    agent: &str,
    watcher: &str,
    user: &str,
) -> Result<Json<Value>, ApiError> {
    // Serialize owner checks and code rotation with redemption.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(sqlx::types::Json(config)) = sqlx::query_scalar::<_, sqlx::types::Json<Value>>(
        "SELECT w.config FROM integrations w
         JOIN agent_integrations ai ON ai.integration_id = w.id AND ai.agent_id = w.created_by_id
         JOIN agents a ON a.id = ai.agent_id AND a.status != 'terminated'
         WHERE w.id = ? AND w.kind = 'watcher' AND w.created_by_kind = 'agent'
           AND w.created_by_id = ? AND w.credential_id IS NULL",
    )
    .bind(watcher)
    .bind(agent)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(ApiError::not_found("not_found", "Active watcher not found"));
    };
    if !supports_pairing(&config)
        || db::watcher_has_unaccepted_credentials(&mut *tx, watcher).await?
    {
        return Err(ApiError::conflict(
            "slack_not_ready",
            "Enable Slack and complete both token prompts. Reinstall legacy watchers.",
        ));
    }
    let refs = config["credential_refs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let denied = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "slack_owner_required",
            "Only the owner of both Slack tokens can pair this watcher",
        )
    };
    if user == db::SYSTEM_USER_ID || refs.len() != 2 {
        return Err(denied());
    }
    for name in ["SLACK_APP_TOKEN", "SLACK_BOT_TOKEN"] {
        let lookup = format!("watcher:{watcher}:{name}");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, owner_user_id FROM credentials WHERE name = ? LIMIT 2")
                .bind(&lookup)
                .fetch_all(&mut *tx)
                .await?;
        let [(id, owner)] = rows.as_slice() else {
            return Err(denied());
        };
        if owner != user
            || !refs.contains(
                &json!({"name":name,"source_credential_id":id,"source_credential_name":lookup}),
            )
        {
            return Err(denied());
        }
    }
    if config.get("slack_routes").is_some() {
        return Err(ApiError::conflict(
            "slack_already_paired",
            "Slack is already paired",
        ));
    }
    let code = format!("saturn-{}", hex::encode(rand::random::<[u8; 16]>()));
    let digest = hex::encode(Sha256::digest(code.as_bytes()));
    let issued = chrono::Utc::now().timestamp();
    let expires = issued + 600;
    let pair = json!({"digest":digest,"issued":issued,"expires":expires});
    sqlx::query("UPDATE integrations SET config = json_set(config, '$.slack_pair', json(?)), updated_at = ? WHERE id = ?")
        .bind(pair.to_string()).bind(issued).bind(watcher).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"code":code,"expires":expires})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn error_replies_are_no_store_too() {
        let state = crate::api::demos::app_state().await;
        let user = db::User {
            id: "owner".into(),
            display_name: "Owner".into(),
            timezone: None,
            created_at: 0,
        };
        let path = Path(("agent".to_string(), "watcher".to_string()));
        let response = issue(State(state), path, CurrentUser(user))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}
