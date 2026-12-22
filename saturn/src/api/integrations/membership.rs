//! Human canvas-management authority (the enclosing API's auth/origin gate).
//! Membership removal is distinct from global definition deletion.
use super::helpers::{find, not_found};
use crate::{
    api::{auth::CurrentUser, require_live_persistent_agent, ApiError, AppState},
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
) -> Result<Response, ApiError> {
    if let Err(response) = live_target(&state, &agent_id).await {
        return Ok(response);
    }
    let row = find(&state, &int_id).await?;
    // Another association must not grant execution or read of a private capture.
    if row.config.get("response_mode").and_then(|v| v.as_str()) == Some("private_artifact")
        && row.config.get("artifact_owner_id").and_then(|v| v.as_str()) != Some(agent_id.as_str())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "private_artifact_owner",
            "Private-artifact integrations can only attach to their bound owner",
        ));
    }
    match tools::attach_integration::attach(
        &state.pool,
        &agent_id,
        &int_id,
        &state.events,
        &state.mcp,
        IntegrationActor::User(user.id),
    )
    .await
    {
        ToolResult::Success(value) => Ok(Json(value).into_response()),
        ToolResult::Error(message) => Err(ApiError::bad_request("cannot_attach", message)),
        ToolResult::SuccessWithBinary(_, _) => unreachable!("attach returns metadata only"),
    }
}

pub(super) async fn detach(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Result<Response, ApiError> {
    if let Err(response) = live_target(&state, &agent_id).await {
        return Ok(response);
    }
    let row = find(&state, &int_id).await?;
    let by = IntegrationActor::User(user.id);
    let status = match db::detach_or_delete_integration(&state.pool, &agent_id, &int_id).await? {
        db::DetachOutcome::Detached => {
            events::emit(
                &state.events,
                SystemEvent::IntegrationDetached {
                    id: int_id.clone(),
                    agent_id,
                    kind: row.kind,
                    by,
                },
            );
            "detached"
        }
        db::DetachOutcome::DetachedAndDeleted => {
            finish_delete(&state, &row, agent_id, by).await;
            "deleted"
        }
        db::DetachOutcome::NotAttached => {
            return Err(ApiError::not_found(
                "not_attached",
                "Integration is not attached to this agent",
            ))
        }
    };
    Ok(Json(json!({"status": status, "integration_id": int_id})).into_response())
}

pub(super) async fn delete_definition(
    State(state): State<AppState>,
    Path(int_id): Path<String>,
    CurrentUser(user): CurrentUser,
) -> Result<StatusCode, ApiError> {
    let row = find(&state, &int_id).await?;
    let agents = db::get_agents_for_integration(&state.pool, &int_id).await?;
    let target = agents.first().map(|a| a.id.clone()).unwrap_or_default();
    if !db::delete_integration(&state.pool, &int_id).await? {
        return Err(not_found());
    }
    finish_delete(&state, &row, target, IntegrationActor::User(user.id)).await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn finish_delete(
    state: &AppState,
    row: &db::Integration,
    agent_id: String,
    by: IntegrationActor,
) {
    let handles = tools::integration_auth::TeardownHandles {
        pool: &state.pool,
        events: &state.events,
        watcher: &state.watcher,
        mcp: &state.mcp,
        credential_key: &state.credential_key,
    };
    tools::integration_auth::teardown_deleted_integration(&handles, row, agent_id, by, true).await;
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
