//! Private-host grant audit surface: canvas-wide list + per-agent revoke.
//!
//! Grants are minted only by the user approving a `request_private_host`
//! callback; these routes are the read and retire halves. Revocation takes
//! effect on the next request with no invalidation step — every outbound path
//! loads grants per request (`ssrf_guard::agent_host_grants`), so there is no
//! cache to clear. Don't add one without adding invalidation here.

use super::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/host-grants", get(list_host_grants))
        .route("/agents/{id}/host-grants", delete(revoke_host_grant))
}

/// Every live agent's private-host reach, for the Settings audit view.
async fn list_host_grants(State(state): State<AppState>) -> Response {
    match db::list_all_host_grants(&state.pool).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct RevokeQuery {
    host: String,
}

/// Host rides a query param, not a path segment: IPv6 grants are stored
/// bracketed (`[fd00::1]`) and dots/brackets make path encoding unpleasant.
async fn revoke_host_grant(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Query(q): Query<RevokeQuery>,
) -> Response {
    // Canonicalize the way the guard does, or an IPv6 or Unicode host silently
    // fails to match the stored row and the revoke reports success having done
    // nothing.
    let host = match crate::tools::ssrf_guard::canonical_host(q.host.trim()) {
        Ok(h) => h,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_host",
                &format!("Invalid host: {e}"),
            )
        }
    };

    match db::delete_agent_host_grant(&state.pool, &agent_id, &host).await {
        Ok(0) => error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "No grant for that agent and host",
        ),
        Ok(_) => {
            events::emit(
                &state.events,
                SystemEvent::HostGrantRevoked {
                    agent_id: agent_id.clone(),
                    host: host.clone(),
                },
            );
            tracing::info!(agent_id = %agent_id, host = %host, "private-host grant revoked");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => db_error(e),
    }
}
