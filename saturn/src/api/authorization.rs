use super::{auth::CurrentUser, db_error, error_response, AppState};
use crate::authorization::{store, Edit, View};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/settings/authorization", get(view).put(edit))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    conversation: Option<String>,
}

async fn validate(state: &AppState, id: Option<&str>) -> Option<Response> {
    let id = id?;
    match crate::db::get_agent(&state.pool, id).await {
        Ok(Some(agent)) if agent.ephemeral_parent_id.is_none() && !agent.is_skill_scout => None,
        Ok(_) => Some(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Conversation not found",
        )),
        Err(e) => Some(db_error(e)),
    }
}

fn result(view: Result<View, String>) -> Response {
    match view {
        Ok(data) => ([(header::CACHE_CONTROL, "private, no-store")], Json(data)).into_response(),
        Err(e) if e == "stale" => error_response(
            StatusCode::CONFLICT,
            "stale",
            "Authorization changed. Refresh before editing.",
        ),
        Err(e)
            if matches!(
                e.as_str(),
                "authorization context exceeds 500 tokens"
                    | "empty authorization entry"
                    | "authorization contains credentials"
            ) =>
        {
            error_response(StatusCode::BAD_REQUEST, "invalid_edit", &e)
        }
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authorization_unavailable",
            "Authorization unavailable",
        ),
    }
}

async fn view(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(selection): Query<Selection>,
) -> Response {
    let conversation = selection.conversation.as_deref();
    if let Some(error) = validate(&state, conversation).await {
        return error;
    }
    result(store::view(&state.pool, &user.id, conversation).await)
}

async fn edit(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(edit): Json<Edit>,
) -> Response {
    if edit.active.is_some() && edit.conversation.is_none()
        || edit.global.is_none() && edit.active.is_none() && edit.prefilter.is_none()
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_edit",
            "Select a scope and supply an edit",
        );
    }
    if let Some(error) = validate(&state, edit.conversation.as_deref()).await {
        return error;
    }
    result(store::edit_settings(&state.pool, &user.id, edit, &state.interrupt_map).await)
}
