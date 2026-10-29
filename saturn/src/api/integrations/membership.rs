//! Human canvas-management authority (the enclosing API's auth/origin gate).
//! Membership removal is distinct from global definition deletion.
use crate::{
    api::{auth::CurrentUser, db_error, error_response, require_live_persistent_agent, AppState},
    db,
    events::{self, IntegrationActor, SystemEvent},
    tools::{self, ToolResult},
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

pub(super) async fn attach(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(response) = live_target(&state, &agent_id).await {
        return response;
    }
    let row = match find(&state, &int_id).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    // Private captures are usable only by their bound persistent owner. Do not
    // imply that adding another association grants execution/read permission.
    if row.config.get("response_mode").and_then(|v| v.as_str()) == Some("private_artifact")
        && row.config.get("artifact_owner_id").and_then(|v| v.as_str()) != Some(agent_id.as_str())
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "private_artifact_owner",
            "Private-artifact integrations can only attach to their bound owner",
        );
    }
    match tools::attach_integration::attach(
        &state.pool,
        &agent_id,
        &int_id,
        &state.events,
        IntegrationActor::User(user.id),
    )
    .await
    {
        ToolResult::Success(value) => Json(value).into_response(),
        ToolResult::Error(message) => {
            error_response(StatusCode::BAD_REQUEST, "cannot_attach", &message)
        }
        ToolResult::SuccessWithBinary(_, _) => unreachable!("attach returns metadata only"),
    }
}

pub(super) async fn detach(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(response) = live_target(&state, &agent_id).await {
        return response;
    }
    let row = match find(&state, &int_id).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    match db::detach_or_delete_integration(&state.pool, &agent_id, &int_id).await {
        Ok(db::DetachOutcome::Detached) => {
            events::emit(
                &state.events,
                SystemEvent::IntegrationDetached {
                    id: int_id.clone(),
                    agent_id,
                    kind: row.kind,
                    by: IntegrationActor::User(user.id),
                },
            );
            Json(json!({"status":"detached", "integration_id":int_id})).into_response()
        }
        Ok(db::DetachOutcome::DetachedAndDeleted) => {
            finish_delete(&state, &row, agent_id, IntegrationActor::User(user.id)).await;
            Json(json!({"status":"deleted", "integration_id":int_id})).into_response()
        }
        Ok(db::DetachOutcome::NotAttached) => error_response(
            StatusCode::NOT_FOUND,
            "not_attached",
            "Integration is not attached to this agent",
        ),
        Err(error) => db_error(error),
    }
}

pub(super) async fn delete_definition(
    State(state): State<AppState>,
    Path(int_id): Path<String>,
    CurrentUser(user): CurrentUser,
) -> Response {
    let row = match find(&state, &int_id).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    let target = match db::get_agents_for_integration(&state.pool, &int_id).await {
        Ok(agents) => agents.first().map(|a| a.id.clone()).unwrap_or_default(),
        Err(error) => return db_error(error),
    };
    match db::delete_integration(&state.pool, &int_id).await {
        Ok(true) => {
            finish_delete(&state, &row, target, IntegrationActor::User(user.id)).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found"),
        Err(error) => db_error(error),
    }
}

pub(super) async fn finish_delete(
    state: &AppState,
    row: &db::Integration,
    agent_id: String,
    by: IntegrationActor,
) {
    tools::integration_auth::reap_unreferenced_credentials_for_integration(&state.pool, row).await;
    if row.kind == "watcher" {
        state.watcher.cancel(&row.id);
    }
    if matches!(row.kind.as_str(), "watcher" | "schedule" | "webhook") {
        tools::integration_auth::purge_pending_trigger_messages(&state.pool, &row.kind, &row.id)
            .await;
    }
    events::emit(
        &state.events,
        SystemEvent::IntegrationDeleted {
            id: row.id.clone(),
            agent_id,
            kind: row.kind.clone(),
            by,
        },
    );
}

async fn find(state: &AppState, id: &str) -> Result<db::Integration, Response> {
    db::get_integration(&state.pool, id)
        .await
        .map_err(db_error)?
        .ok_or_else(|| error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found"))
}

async fn live_target(state: &AppState, id: &str) -> Result<(), Response> {
    require_live_persistent_agent(
        &state.pool,
        id,
        "agent",
        "Agent not found",
        "Cannot change integrations on a terminated agent",
        "Cannot change integrations on an ephemeral fork",
    )
    .await
    .map(|_| ())
}
