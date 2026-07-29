//! Web-search settings API under `/api/v1/web-search`: encrypted per-provider
//! keys (Tavily/Exa) + the active-provider selector. Mirrors /provider-keys'
//! no-echo contract: handlers and the DB layer never log or return key values.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::tools::web_search::resolve::{self, WebSearchState};
use crate::tools::web_search::types::SearchProvider;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/web-search", get(get_web_search))
        .route("/web-search/keys", post(post_web_search_key))
        .route("/web-search/keys/{provider}", delete(delete_web_search_key))
        .route("/web-search/provider", post(post_web_search_provider))
}

async fn resolve_state(state: &AppState) -> Result<WebSearchState, sqlx::Error> {
    resolve::resolve(
        &state.pool,
        &state.credential_key,
        &state.config.tools.web_search,
    )
    .await
}

/// `{providers: {name: {set, removable}}, selected}` — booleans only, never values.
fn status_json(ws: &WebSearchState) -> serde_json::Value {
    let providers: serde_json::Map<String, serde_json::Value> = ws
        .providers
        .iter()
        .map(|p| {
            (
                p.provider.as_str().to_string(),
                serde_json::json!({ "set": p.key.is_some(), "removable": p.removable }),
            )
        })
        .collect();
    serde_json::json!({
        "providers": providers,
        "selected": ws.selected.map(|p| p.as_str()),
    })
}

fn invalid_provider(name: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_provider",
        &format!(
            "'{}' is not a recognized search provider; expected one of: {}",
            name,
            SearchProvider::all()
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
    )
}

/// Re-resolve (so the event's `selected` reflects the write) and emit. The
/// mutation is already committed — a failed re-read must not turn the
/// response into an error; it only costs this SSE ping.
async fn emit_after_write(state: &AppState, provider: SearchProvider, kind: &str, user_id: &str) {
    let selected = match resolve_state(state).await {
        Ok(ws) => ws.selected.map(|p| p.as_str().to_string()),
        Err(e) => {
            tracing::warn!(error = %e, "web-search: post-write resolve failed; skipping event");
            return;
        }
    };
    events::emit(
        &state.events,
        SystemEvent::WebSearchUpdated {
            provider: provider.as_str().to_string(),
            kind: kind.to_string(),
            selected,
            set_by_user_id: user_id.to_string(),
        },
    );
}

async fn get_web_search(State(state): State<AppState>) -> Response {
    match resolve_state(&state).await {
        Ok(ws) => Json(status_json(&ws)).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct PostWebSearchKeyRequest {
    provider: String,
    value: String,
}

async fn post_web_search_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostWebSearchKeyRequest>,
) -> Response {
    let Ok(provider) = body.provider.parse::<SearchProvider>() else {
        return invalid_provider(&body.provider);
    };
    let trimmed = body.value.trim();
    if trimmed.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_value",
            "value must not be empty",
        );
    }

    if let Err(e) =
        db::upsert_system_web_search_key(&state.pool, &state.credential_key, provider, trimmed)
            .await
    {
        return db_error(e);
    }

    emit_after_write(&state, provider, "key_set", &user.id).await;

    StatusCode::NO_CONTENT.into_response()
}

async fn delete_web_search_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(provider): Path<String>,
) -> Response {
    let Ok(parsed) = provider.parse::<SearchProvider>() else {
        return invalid_provider(&provider);
    };

    let removed = match db::delete_system_web_search_key(&state.pool, parsed).await {
        Ok(b) => b,
        Err(e) => return db_error(e),
    };
    if !removed {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!(
                "no web-search key stored for '{}' (config/env keys can't be removed via the API)",
                provider
            ),
        );
    }

    emit_after_write(&state, parsed, "key_removed", &user.id).await;

    StatusCode::NO_CONTENT.into_response()
}

#[derive(serde::Deserialize)]
struct PostWebSearchProviderRequest {
    provider: String,
}

async fn post_web_search_provider(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostWebSearchProviderRequest>,
) -> Response {
    let Ok(provider) = body.provider.parse::<SearchProvider>() else {
        return invalid_provider(&body.provider);
    };

    let ws = match resolve_state(&state).await {
        Ok(ws) => ws,
        Err(e) => return db_error(e),
    };
    if !ws.has_key(provider) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "provider_not_configured",
            &format!("set an API key for '{}' before selecting it", body.provider),
        );
    }

    if let Err(e) =
        db::set_setting(&state.pool, db::WEB_SEARCH_PROVIDER_KEY, provider.as_str()).await
    {
        return db_error(e);
    }

    emit_after_write(&state, provider, "provider_selected", &user.id).await;

    StatusCode::NO_CONTENT.into_response()
}
