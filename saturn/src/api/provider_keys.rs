//! BYOK provider-key API.
//!
//! Three routes, all under `/api/v1/provider-keys` and gated by the standard
//! session middleware via the `authed` router merge in `api/mod.rs`:
//!
//! - `POST /api/v1/provider-keys` `{provider, value}` — upsert.
//! - `GET  /api/v1/provider-keys` — `{anthropic: bool, openai: bool, …}` summary.
//! - `DELETE /api/v1/provider-keys/{provider}` — remove.
//!
//! ## Logging discipline
//!
//! Handlers **do not** log the request body or the `value` field. The DB op
//! layer is also disciplined: `upsert_system_provider_key` only logs the
//! provider name. The `tracing` middleware on this router scope must not
//! log POST bodies — there is no body-logging middleware wired into
//! `api/mod.rs` today, and adding one would need to skip this route.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::provider_keys::ProviderName;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/provider-keys",
            post(post_provider_key).get(get_provider_keys),
        )
        .route("/provider-keys/{provider}", delete(delete_provider_key))
}

#[derive(serde::Deserialize)]
struct PostProviderKeyRequest {
    provider: String,
    value: String,
}

async fn post_provider_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostProviderKeyRequest>,
) -> Response {
    let Some(provider) = ProviderName::parse(&body.provider) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            &format!(
                "'{}' is not a recognized provider; expected one of: {}",
                body.provider,
                ProviderName::all()
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        );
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
        db::upsert_system_provider_key(&state.pool, &state.credential_key, provider, trimmed).await
    {
        return db_error(e);
    }

    // Update the in-memory store so the next LLM dispatch sees the new key.
    // RwLock writes are rare (operator POSTs); resolver reads are uncontended.
    match state.provider_keys.write() {
        Ok(mut guard) => guard.set(provider, trimmed.to_string()),
        Err(poisoned) => {
            // Best-effort recovery: write through the poisoned guard. A
            // panicked writer means we have a bug elsewhere, but losing
            // the new key here would silently regress the agent UX.
            poisoned.into_inner().set(provider, trimmed.to_string());
        }
    }

    events::emit(
        &state.events,
        SystemEvent::ProviderKeyUpdated {
            provider: provider.as_str().to_string(),
            kind: "set".to_string(),
            set_by_user_id: user.id.clone(),
        },
    );
    // Paired event: visualizer's GET /models response may have shifted —
    // dispatchability for any model with `provider == provider.as_str()`
    // just flipped to true.
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: provider.as_str().to_string(),
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

async fn get_provider_keys(State(state): State<AppState>) -> Response {
    let summary = match state.provider_keys.read() {
        Ok(guard) => guard.status_summary(),
        Err(poisoned) => poisoned.into_inner().status_summary(),
    };
    Json(summary).into_response()
}

async fn delete_provider_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(provider): Path<String>,
) -> Response {
    let Some(parsed) = ProviderName::parse(&provider) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            &format!("'{}' is not a recognized provider", provider),
        );
    };

    let removed = match db::delete_system_provider_key(&state.pool, parsed).await {
        Ok(b) => b,
        Err(e) => return db_error(e),
    };
    if !removed {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("no provider key set for '{}'", provider),
        );
    }

    match state.provider_keys.write() {
        Ok(mut guard) => guard.remove(parsed),
        Err(poisoned) => poisoned.into_inner().remove(parsed),
    }

    events::emit(
        &state.events,
        SystemEvent::ProviderKeyUpdated {
            provider: parsed.as_str().to_string(),
            kind: "removed".to_string(),
            set_by_user_id: user.id.clone(),
        },
    );
    // Paired event: visualizer's GET /models response may have shifted —
    // dispatchability for any model with `provider == parsed.as_str()`
    // just flipped to false.
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: parsed.as_str().to_string(),
        },
    );

    StatusCode::NO_CONTENT.into_response()
}
