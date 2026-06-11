use super::auth::CurrentUser;
use super::{db_error, error_response, validate_pagination, AppState};
use crate::db;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use serde::Deserialize;
use std::str::FromStr;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        // Agent-scoped views.
        .route("/agents/{id}/callbacks", get(get_callbacks))
        .route("/agents/{id}/asked-questions", get(get_asked_questions))
        // User-scoped: the unified collection + the missing point read.
        .route("/callbacks", get(list_callbacks))
        .route("/callbacks/{id}", get(get_callback_by_id))
        // Back-compat aliases (superseded by `GET /callbacks?role=…`).
        .route("/callbacks/pending", get(get_pending_for_user))
        .route("/callbacks/asked", get(get_asked_by_user))
}

/// Default page sizes (capped at `MAX_PAGINATION_LIMIT` by `validate_pagination`).
/// `asked-questions` defaults to an Asked-tab page; the unified `/callbacks`
/// list defaults larger.
fn default_asked_limit() -> i64 {
    50
}
fn default_list_limit() -> i64 {
    100
}

/// Collapse the common "serializable rows → 200 JSON, else 500" handler tail.
fn json_or_db_error<T: serde::Serialize>(r: Result<T, sqlx::Error>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
struct PaginationQuery {
    #[serde(default = "default_asked_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

#[derive(Deserialize)]
struct CallbacksQuery {
    /// `"asked"` (callbacks I asked) | `"pending"` (callbacks I can answer).
    role: Option<String>,
    /// Filter to a persistent target agent (matches the derived `target_id`).
    agent: Option<String>,
    /// Filter by lifecycle state (`"pending"` | `"fulfilled"` | `"failed"`).
    status: Option<String>,
    #[serde(default = "default_list_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

async fn get_callbacks(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    // Verify agent exists
    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    let obligations = match db::get_pending_obligations(&state.pool, &id).await {
        Ok(o) => o,
        Err(e) => return db_error(e),
    };

    let awaiting = match db::get_awaiting_callbacks(&state.pool, &id).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    Json(serde_json::json!({
        "obligations": obligations,
        "awaiting": awaiting
    }))
    .into_response()
}

/// Every question asked OF an agent (all asker kinds), paginated — lets the
/// visualizer's Asked tab rehydrate on refresh instead of relying on
/// forward-only SSE. Canvas-shared: any authed viewer, no per-user scoping.
async fn get_asked_questions(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<PaginationQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return resp;
    }
    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }
    json_or_db_error(db::get_asked_questions_for_agent(&state.pool, &id, q.limit, q.offset).await)
}

/// A single callback by id. Agent/system callbacks are canvas-shared (any authed
/// viewer, matching `/agents/{id}/callbacks`); a user-asker callback is visible
/// only to its asker or its targeted answerer — otherwise 404 (don't leak the
/// existence of other users' asks).
async fn get_callback_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    CurrentUser(user): CurrentUser,
) -> Response {
    match db::get_callback_visible_to_user(&state.pool, &id, &user.id).await {
        Ok(Some(cb)) => Json(cb).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Callback not found"),
        Err(e) => db_error(e),
    }
}

/// Unified user-scoped callback list. `?role=asked|pending` (required) with
/// optional `?agent=` (persistent target) + `?status=` filters; paginated.
/// Supersedes `/callbacks/asked` + `/callbacks/pending`.
async fn list_callbacks(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<CallbacksQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return resp;
    }
    let role = match q.role.as_deref().map(db::CallbackRole::from_str) {
        Some(Ok(r)) => r,
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_query_param",
                "role must be 'asked' or 'pending'",
            )
        }
    };
    // Validate `status` like `role` — an unknown value should 400, not silently
    // return an empty list.
    if let Some(s) = q.status.as_deref() {
        if db::CallbackStatus::from_str(s).is_err() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_query_param",
                "status must be 'pending', 'fulfilled', or 'failed'",
            );
        }
    }
    json_or_db_error(
        db::list_callbacks_for_user(
            &state.pool,
            &user.id,
            role,
            q.agent.as_deref(),
            q.status.as_deref(),
            q.limit,
            q.offset,
        )
        .await,
    )
}

/// Pending user-facing callbacks the current user can answer (untargeted + targeted at them).
/// Used by the visualizer to prepopulate questions on login. Alias of
/// `GET /callbacks?role=pending`.
async fn get_pending_for_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    json_or_db_error(db::get_pending_user_callbacks(&state.pool, &user.id).await)
}

/// The current user's outbound asks — callbacks created via
/// `POST /agents/:id/ask`. Returns both pending and fulfilled (with
/// `response_payload`). Strictly filtered by user-asker rows matching
/// `current_user.id` so users only see their own asks (multiplayer isolation).
/// Alias of `GET /callbacks?role=asked` (which adds `agent`/`status` filters +
/// pagination).
///
/// Reconnect contract: a `UserCallbackFulfilled` SSE event fires when the
/// fork answers; if the user wasn't connected at that moment, this endpoint
/// surfaces the answer on reconnect.
async fn get_asked_by_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    json_or_db_error(db::get_user_asked_callbacks(&state.pool, &user.id).await)
}
