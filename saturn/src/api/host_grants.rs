//! Private-host grant audit surface: canvas-wide list + per-agent revoke.
//! Minted only by user approval of `request_private_host`. Outbound paths load
//! grants per request; a grant cache would need invalidation on revoke here.

use super::{ApiError, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/host-grants", get(list_host_grants))
        .route("/agents/{id}/host-grants", delete(revoke_host_grant))
}

async fn list_host_grants(
    State(state): State<AppState>,
) -> Result<Json<Vec<db::HostGrantEntry>>, ApiError> {
    Ok(Json(db::list_all_host_grants(&state.pool).await?))
}

#[derive(serde::Deserialize)]
struct RevokeQuery {
    host: String,
}

/// The host rides a query param: IPv6 grants are stored bracketed.
async fn revoke_host_grant(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Query(q): Query<RevokeQuery>,
) -> Result<StatusCode, ApiError> {
    // Canonicalize like the guard, or a revoke silently matches no row.
    let host = crate::tools::ssrf_guard::canonical_host(q.host.trim())
        .map_err(|e| ApiError::bad_request("invalid_host", format!("Invalid host: {e}")))?;
    if db::delete_agent_host_grant(&state.pool, &agent_id, &host).await? == 0 {
        return Err(ApiError::not_found(
            "not_found",
            "No grant for that agent and host",
        ));
    }
    events::emit(
        &state.events,
        SystemEvent::HostGrantRevoked {
            agent_id: agent_id.clone(),
            host: host.clone(),
        },
    );
    tracing::info!(agent_id = %agent_id, host = %host, "private-host grant revoked");
    Ok(StatusCode::NO_CONTENT)
}
