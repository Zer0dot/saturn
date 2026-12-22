//! BYOK provider-key API under `/api/v1/provider-keys`, session-gated by
//! the `authed` router merge in `api/mod.rs`: POST upserts
//! `{provider, value}`, GET returns a per-provider bool summary, DELETE
//! removes one, POST `{provider}/discover` reruns model discovery.
//! Handlers and the DB layer never log the key `value`; no body-logging
//! middleware exists; any future one must skip this route.

use super::auth::CurrentUser;
use super::{read, write, ApiError, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::provider_keys::ProviderName;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::Json;
use std::future::Future;

static KEY_MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn complete_key_mutation(
    mutation: impl Future<Output = Response> + Send + 'static,
) -> Response {
    // The task owns exclusion through publication even if its request disappears.
    match tokio::spawn(serialized_key_mutation(mutation)).await {
        Ok(response) => response,
        Err(_) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "key_mutation_failed",
            "provider key mutation failed",
        )
        .into_response(),
    }
}

async fn serialized_key_mutation(mutation: impl Future<Output = Response>) -> Response {
    let _mutation = KEY_MUTATION.lock().await;
    mutation.await
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/provider-keys",
            post(post_provider_key).get(get_provider_keys),
        )
        .route("/provider-keys/{provider}", delete(delete_provider_key))
        .route(
            "/provider-keys/{provider}/discover",
            post(discover_provider_models),
        )
}

pub(super) fn parse_provider(raw: &str) -> Result<ProviderName, ApiError> {
    ProviderName::parse(raw).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_provider",
            format!("'{raw}' is not a recognized provider"),
        )
    })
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
) -> Result<Response, ApiError> {
    let Some(provider) = ProviderName::parse(&body.provider) else {
        return Err(ApiError::bad_request(
            "invalid_provider",
            format!(
                "'{}' is not a recognized provider; expected one of: {}",
                body.provider,
                ProviderName::all()
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        ));
    };
    let value = body.value.trim().to_string();
    if value.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_value",
            "value must not be empty",
        ));
    }
    let mutation = async move {
        set_provider_key(state, user.id, provider, value)
            .await
            .into_response()
    };
    Ok(complete_key_mutation(mutation).await)
}

async fn set_provider_key(
    state: AppState,
    user_id: String,
    provider: ProviderName,
    value: String,
) -> Result<StatusCode, ApiError> {
    db::upsert_system_provider_key(&state.pool, &state.credential_key, provider, &value).await?;
    write(&state.provider_keys).set(provider, value.clone());
    publish_key_change(&state, provider, "set", user_id).await;

    // Fire-and-forget discovery; a failed refresh keeps the persisted set.
    if let Some(url) = crate::model_discovery::discovery_url(&state.config, provider) {
        let url = url.to_string();
        tokio::spawn(async move {
            let _ = crate::model_discovery::refresh_provider_models(
                &state.pool,
                provider,
                &url,
                &value,
                &state.discovered_models,
                &state.events,
            )
            .await;
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Emits the key change plus `models.updated` (dispatchability moved), then heals tiers.
async fn publish_key_change(state: &AppState, provider: ProviderName, kind: &str, user_id: String) {
    events::emit(
        &state.events,
        SystemEvent::ProviderKeyUpdated {
            provider: provider.as_str().to_string(),
            kind: kind.to_string(),
            set_by_user_id: user_id,
        },
    );
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: provider.as_str().to_string(),
        },
    );
    super::heal_broken_tiers(state).await;
}

/// Synchronous discovery rerun for one provider; 200 `{"changed": bool}` on
/// success, 502 when the refresh fails (upstream error, empty response over a
/// non-empty slice, or persist). `models.updated` fires only on change.
async fn discover_provider_models(
    State(state): State<AppState>,
    Path(provider): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let parsed = parse_provider(&provider)?;
    let Some(url) = crate::model_discovery::discovery_url(&state.config, parsed) else {
        return Err(ApiError::bad_request(
            "discovery_unsupported",
            format!("'{}' has no model-discovery endpoint", provider),
        ));
    };
    let Some(key) = read(&state.provider_keys).get(parsed).map(str::to_string) else {
        return Err(ApiError::not_found(
            "not_found",
            format!("no provider key set for '{}'", provider),
        ));
    };
    let changed = crate::model_discovery::refresh_provider_models(
        &state.pool,
        parsed,
        url,
        &key,
        &state.discovered_models,
        &state.events,
    )
    .await
    .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "discovery_failed", e))?;
    Ok(Json(serde_json::json!({ "changed": changed })))
}

async fn get_provider_keys(State(state): State<AppState>) -> Response {
    Json(read(&state.provider_keys).status_summary()).into_response()
}

async fn delete_provider_key(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(provider): Path<String>,
) -> Result<Response, ApiError> {
    let parsed = parse_provider(&provider)?;
    let mutation = async move {
        remove_provider_key(state, user.id, parsed)
            .await
            .into_response()
    };
    Ok(complete_key_mutation(mutation).await)
}

async fn remove_provider_key(
    state: AppState,
    user_id: String,
    parsed: ProviderName,
) -> Result<StatusCode, ApiError> {
    if !db::delete_system_provider_key(&state.pool, parsed).await? {
        return Err(ApiError::not_found(
            "not_found",
            format!("no provider key set for '{}'", parsed.as_str()),
        ));
    }
    write(&state.provider_keys).remove(parsed);
    publish_key_change(&state, parsed, "removed", user_id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::CredentialKey;
    use crate::provider_keys::ProviderKeys;
    use std::sync::{Arc, RwLock};
    use tokio::sync::oneshot;

    async fn cancellation_interleaving(delete: bool) {
        let pool = crate::test_support::pool().await;
        let credential_key = Arc::new(CredentialKey::from_secret("fixture-credential-key"));
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        let (committed, committed_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let first = {
            let pool = pool.clone();
            let credential_key = credential_key.clone();
            let keys = keys.clone();
            tokio::spawn(complete_key_mutation(async move {
                db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Groq, "first")
                    .await
                    .unwrap();
                committed.send(()).unwrap();
                release_rx.await.unwrap();
                keys.write()
                    .unwrap()
                    .set(ProviderName::Groq, "first".into());
                StatusCode::NO_CONTENT.into_response()
            }))
        };
        committed_rx.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let (second_entered, mut second_entered_rx) = oneshot::channel();
        let mut second = Box::pin(serialized_key_mutation({
            let pool = pool.clone();
            let credential_key = credential_key.clone();
            let keys = keys.clone();
            async move {
                second_entered.send(()).unwrap();
                if delete {
                    assert!(db::delete_system_provider_key(&pool, ProviderName::Groq)
                        .await
                        .unwrap());
                    keys.write().unwrap().remove(ProviderName::Groq);
                } else {
                    db::upsert_system_provider_key(
                        &pool,
                        &credential_key,
                        ProviderName::Groq,
                        "second",
                    )
                    .await
                    .unwrap();
                    keys.write()
                        .unwrap()
                        .set(ProviderName::Groq, "second".into());
                }
                StatusCode::NO_CONTENT.into_response()
            }
        }));
        assert!(futures::poll!(&mut second).is_pending());
        assert!(matches!(
            second_entered_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        assert_eq!(second.await.status(), StatusCode::NO_CONTENT);
        second_entered_rx.await.unwrap();
        let persisted = db::get_system_provider_keys(&pool, &credential_key)
            .await
            .unwrap();
        let expected = if delete { None } else { Some("second") };
        assert_eq!(persisted.get(ProviderName::Groq), expected);
        assert_eq!(keys.read().unwrap().get(ProviderName::Groq), expected);
    }

    #[tokio::test]
    async fn cancelled_mutation_cannot_publish_after_a_later_post_or_delete() {
        cancellation_interleaving(false).await;
        cancellation_interleaving(true).await;
    }
}
