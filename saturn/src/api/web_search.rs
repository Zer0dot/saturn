//! Web-search settings API under `/api/v1/web-search`: encrypted per-provider
//! keys (Tavily/Exa) + the active-provider selector. Handlers and the DB
//! layer never log or return key values.

use super::auth::CurrentUser;
use super::{ApiError, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::tools::web_search::resolve::{self, WebSearchState};
use crate::tools::web_search::types::SearchProvider;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::Json;
use serde_json::{json, Value};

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
fn status_json(ws: &WebSearchState) -> Value {
    let providers: serde_json::Map<String, Value> = ws
        .providers
        .iter()
        .map(|p| {
            (
                p.provider.as_str().to_string(),
                json!({ "set": p.key.is_some(), "removable": p.removable }),
            )
        })
        .collect();
    json!({
        "providers": providers,
        "selected": ws.selected.map(|p| p.as_str()),
    })
}

fn parse_provider(name: &str) -> Result<SearchProvider, ApiError> {
    name.parse().map_err(|_| {
        ApiError::bad_request(
            "invalid_provider",
            format!(
                "'{}' is not a recognized search provider; expected one of: {}",
                name,
                SearchProvider::all()
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        )
    })
}

/// Re-resolve (so the event's `selected` reflects the write) and emit. The
/// write is committed, so a failed re-read only costs this SSE ping.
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

async fn get_web_search(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(status_json(&resolve_state(&state).await?)))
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
) -> Result<StatusCode, ApiError> {
    let provider = parse_provider(&body.provider)?;
    let trimmed = body.value.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_value",
            "value must not be empty",
        ));
    }
    db::upsert_system_web_search_key(&state.pool, &state.credential_key, provider, trimmed).await?;
    emit_after_write(&state, provider, "key_set", &user.id).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_web_search_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(provider): Path<String>,
) -> Result<StatusCode, ApiError> {
    let parsed = parse_provider(&provider)?;
    if !db::delete_system_web_search_key(&state.pool, parsed).await? {
        return Err(ApiError::not_found(
            "not_found",
            format!(
                "no web-search key stored for '{}' (config/env keys can't be removed via the API)",
                provider
            ),
        ));
    }
    emit_after_write(&state, parsed, "key_removed", &user.id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct PostWebSearchProviderRequest {
    provider: String,
}

async fn post_web_search_provider(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostWebSearchProviderRequest>,
) -> Result<StatusCode, ApiError> {
    let provider = parse_provider(&body.provider)?;
    if !resolve_state(&state).await?.has_key(provider) {
        return Err(ApiError::bad_request(
            "provider_not_configured",
            format!("set an API key for '{}' before selecting it", body.provider),
        ));
    }
    db::set_setting(&state.pool, db::WEB_SEARCH_PROVIDER_KEY, provider.as_str()).await?;
    emit_after_write(&state, provider, "provider_selected", &user.id).await;
    Ok(StatusCode::NO_CONTENT)
}
