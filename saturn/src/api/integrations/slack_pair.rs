use super::AppState;
use crate::{
    api::{auth::CurrentUser, db_error, error_response},
    db,
};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) async fn issue(
    State(state): State<AppState>,
    Path((agent, watcher)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Response {
    let response = issue_for_owner(&state.pool, &agent, &watcher, &user.id)
        .await
        .unwrap_or_else(db_error);
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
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
) -> Result<Response, sqlx::Error> {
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
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Active watcher not found",
        ));
    };
    if !supports_pairing(&config)
        || db::watcher_has_unaccepted_credentials(&mut *tx, watcher).await?
    {
        return Ok(error_response(
            StatusCode::CONFLICT,
            "slack_not_ready",
            "Enable Slack and complete both token prompts. Reinstall legacy watchers.",
        ));
    }
    let refs = config["credential_refs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let denied = || {
        error_response(
            StatusCode::FORBIDDEN,
            "slack_owner_required",
            "Only the owner of both Slack tokens can pair this watcher",
        )
    };
    if user == db::SYSTEM_USER_ID || refs.len() != 2 {
        return Ok(denied());
    }
    for name in ["SLACK_APP_TOKEN", "SLACK_BOT_TOKEN"] {
        let lookup = format!("watcher:{watcher}:{name}");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, owner_user_id FROM credentials WHERE name = ? LIMIT 2")
                .bind(&lookup)
                .fetch_all(&mut *tx)
                .await?;
        let [(id, owner)] = rows.as_slice() else {
            return Ok(denied());
        };
        if owner != user
            || !refs.contains(
                &json!({"name":name,"source_credential_id":id,"source_credential_name":lookup}),
            )
        {
            return Ok(denied());
        }
    }
    if config.get("slack_routes").is_some() {
        return Ok(error_response(
            StatusCode::CONFLICT,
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
    Ok(Json(json!({"code":code,"expires":expires})).into_response())
}
