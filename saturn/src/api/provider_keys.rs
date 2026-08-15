//! BYOK provider-key API — three routes under `/api/v1/provider-keys`,
//! session-gated via `api/mod.rs`'s `authed` router merge: POST upserts
//! `{provider, value}`, GET returns a per-provider bool summary, DELETE
//! removes one. Handlers and the DB layer never log the key `value`;
//! no body-logging middleware exists; any future one must skip this route.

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

    // Update in-memory store so the next LLM dispatch sees the new key (rare writes).
    match state.provider_keys.write() {
        Ok(mut guard) => guard.set(provider, trimmed.to_string()),
        Err(poisoned) => {
            // Write through the poisoned guard so a panic elsewhere doesn't drop this key.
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
    // Paired: GET /models may shift — this provider's models are now dispatchable.
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: provider.as_str().to_string(),
        },
    );
    super::heal_broken_tiers(&state).await;

    // Fire-and-forget model discovery with the fresh key; never blocks the
    // response, and a failed refresh keeps the previously persisted set.
    if crate::model_discovery::supports_discovery(provider) {
        let key = trimmed.to_string();
        let st = state.clone();
        tokio::spawn(async move {
            let Some(url) = crate::model_discovery::discovery_url(&st.config, provider) else {
                return;
            };
            crate::model_discovery::refresh_provider_models(
                &st.pool,
                provider,
                url,
                &key,
                &st.discovered_models,
                &st.events,
            )
            .await;
        });
    }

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
    // Paired: GET /models may shift — this provider's models are now non-dispatchable.
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: parsed.as_str().to_string(),
        },
    );
    super::heal_broken_tiers(&state).await;

    StatusCode::NO_CONTENT.into_response()
}
