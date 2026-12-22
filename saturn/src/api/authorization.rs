use super::{auth::CurrentUser, ApiError, AppState};
use crate::authorization::{store, Edit, View};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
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

async fn validate(state: &AppState, id: Option<&str>) -> Result<(), ApiError> {
    let Some(id) = id else { return Ok(()) };
    match crate::db::get_agent(&state.pool, id).await? {
        Some(agent) if agent.ephemeral_parent_id.is_none() && !agent.is_skill_scout => Ok(()),
        _ => Err(ApiError::not_found("not_found", "Conversation not found")),
    }
}

fn result(view: Result<View, String>) -> Result<impl IntoResponse, ApiError> {
    match view {
        Ok(data) => Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(data))),
        Err(e) if e == "stale" => Err(ApiError::conflict(
            "stale",
            "Authorization changed. Refresh before editing.",
        )),
        Err(e)
            if matches!(
                e.as_str(),
                "authorization context exceeds 500 tokens"
                    | "empty authorization entry"
                    | "authorization contains credentials"
            ) =>
        {
            Err(ApiError::bad_request("invalid_edit", e))
        }
        Err(_) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "authorization_unavailable",
            "Authorization unavailable",
        )),
    }
}

async fn view(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(selection): Query<Selection>,
) -> Result<impl IntoResponse, ApiError> {
    let conversation = selection.conversation.as_deref();
    validate(&state, conversation).await?;
    result(store::view(&state.pool, &user.id, conversation).await)
}

async fn edit(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(edit): Json<Edit>,
) -> Result<impl IntoResponse, ApiError> {
    if edit.active.is_some() && edit.conversation.is_none()
        || edit.global.is_none() && edit.active.is_none() && edit.prefilter.is_none()
    {
        return Err(ApiError::bad_request(
            "invalid_edit",
            "Select a scope and supply an edit",
        ));
    }
    validate(&state, edit.conversation.as_deref()).await?;
    result(store::edit_settings(&state.pool, &user.id, edit, &state.interrupt_map).await)
}
