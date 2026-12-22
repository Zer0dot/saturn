//! User-approved MCP command allowlist: list and remove. Entries are added
//! only by the user approving an `mcp_command_approval` callback.

use super::{ApiError, AppState};
use crate::mcp::command_allowlist;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/settings/mcp-commands",
        get(list_commands).delete(remove_command),
    )
}

async fn list_commands(
    State(state): State<AppState>,
) -> Result<Json<Vec<command_allowlist::ApprovedCommand>>, ApiError> {
    Ok(Json(command_allowlist::load(&state.pool).await?))
}

#[derive(serde::Deserialize)]
struct RemoveQuery {
    path: String,
}

async fn remove_command(
    State(state): State<AppState>,
    Query(q): Query<RemoveQuery>,
) -> Result<StatusCode, ApiError> {
    if !command_allowlist::remove(&state.pool, &q.path).await? {
        return Err(ApiError::not_found(
            "not_found",
            "That path is not on the approved MCP command list",
        ));
    }
    tracing::info!(path = %q.path, "mcp command removed from allowlist");
    Ok(StatusCode::NO_CONTENT)
}
