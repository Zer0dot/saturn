//! User-approved MCP command allowlist: list and remove. Entries are added
//! only by the user approving an `mcp_command_approval` callback.

use super::{db_error, error_response, AppState};
use crate::mcp::command_allowlist;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/settings/mcp-commands",
        get(list_commands).delete(remove_command),
    )
}

async fn list_commands(State(state): State<AppState>) -> Response {
    match command_allowlist::load(&state.pool).await {
        Ok(entries) => Json(entries).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct RemoveQuery {
    path: String,
}

async fn remove_command(State(state): State<AppState>, Query(q): Query<RemoveQuery>) -> Response {
    match command_allowlist::remove(&state.pool, &q.path).await {
        Ok(true) => {
            tracing::info!(path = %q.path, "mcp command removed from allowlist");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "That path is not on the approved MCP command list",
        ),
        Err(e) => db_error(e),
    }
}
