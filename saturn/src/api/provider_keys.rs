//! BYOK provider-key API — routes under `/api/v1/provider-keys`,
//! session-gated via `api/mod.rs`'s `authed` router merge: POST upserts
//! `{provider, value}`, GET returns a per-provider bool summary, DELETE
//! removes one, POST `{provider}/discover` reruns model discovery.
//! Handlers and the DB layer never log the key `value`; no body-logging
//! middleware exists; any future one must skip this route.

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
use std::future::Future;

static KEY_MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn complete_key_mutation(
    mutation: impl Future<Output = Response> + Send + 'static,
) -> Response {
    // The task owns exclusion through publication even if its request disappears.
    match tokio::spawn(serialized_key_mutation(mutation)).await {
        Ok(response) => response,
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "key_mutation_failed",
            "provider key mutation failed",
        ),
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

    let value = trimmed.to_string();
    complete_key_mutation(async move { set_provider_key(state, user.id, provider, value).await })
        .await
}

async fn set_provider_key(
    state: AppState,
    user_id: String,
    provider: ProviderName,
    value: String,
) -> Response {
    if let Err(e) =
        db::upsert_system_provider_key(&state.pool, &state.credential_key, provider, &value).await
    {
        return db_error(e);
    }

    // Update in-memory store so the next LLM dispatch sees the new key (rare writes).
    match state.provider_keys.write() {
        Ok(mut guard) => guard.set(provider, value.clone()),
        Err(poisoned) => {
            // Write through the poisoned guard so a panic elsewhere doesn't drop this key.
            poisoned.into_inner().set(provider, value.clone());
        }
    }

    events::emit(
        &state.events,
        SystemEvent::ProviderKeyUpdated {
            provider: provider.as_str().to_string(),
            kind: "set".to_string(),
            set_by_user_id: user_id,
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
        let key = value.clone();
        let st = state.clone();
        tokio::spawn(async move {
            let Some(url) = crate::model_discovery::discovery_url(&st.config, provider) else {
                return;
            };
            let _ = crate::model_discovery::refresh_provider_models(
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

/// Synchronous discovery rerun for one provider; 200 `{"changed": bool}` on
/// success, 502 when the refresh fails (upstream error, empty response over a
/// non-empty slice, or persist). `models.updated` fires only on change.
async fn discover_provider_models(
    State(state): State<AppState>,
    Path(provider): Path<String>,
) -> Response {
    let Some(parsed) = ProviderName::parse(&provider) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            &format!("'{}' is not a recognized provider", provider),
        );
    };
    if !crate::model_discovery::supports_discovery(parsed) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "discovery_unsupported",
            &format!("'{}' has no model-discovery endpoint", provider),
        );
    }
    let key = match state.provider_keys.read() {
        Ok(guard) => guard.get(parsed).map(str::to_string),
        Err(poisoned) => poisoned.into_inner().get(parsed).map(str::to_string),
    };
    let Some(key) = key else {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("no provider key set for '{}'", provider),
        );
    };
    // supports_discovery gates entry, so the URL is always present here.
    let Some(url) = crate::model_discovery::discovery_url(&state.config, parsed) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "discovery_unsupported",
            &format!("'{}' has no model-discovery endpoint", provider),
        );
    };
    match crate::model_discovery::refresh_provider_models(
        &state.pool,
        parsed,
        url,
        &key,
        &state.discovered_models,
        &state.events,
    )
    .await
    {
        Ok(changed) => Json(serde_json::json!({ "changed": changed })).into_response(),
        Err(e) => error_response(StatusCode::BAD_GATEWAY, "discovery_failed", &e),
    }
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

    complete_key_mutation(async move { remove_provider_key(state, user.id, parsed).await }).await
}

async fn remove_provider_key(state: AppState, user_id: String, parsed: ProviderName) -> Response {
    let removed = match db::delete_system_provider_key(&state.pool, parsed).await {
        Ok(b) => b,
        Err(e) => return db_error(e),
    };
    if !removed {
        return error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("no provider key set for '{}'", parsed.as_str()),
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
            set_by_user_id: user_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::CredentialKey;
    use crate::provider_keys::ProviderKeys;
    use std::sync::{Arc, RwLock};
    use tokio::sync::oneshot;

    async fn cancellation_interleaving(delete: bool) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        db::ensure_system_user(&pool).await.unwrap();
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
    async fn cancelled_post_cannot_publish_after_a_later_post() {
        cancellation_interleaving(false).await;
    }

    #[tokio::test]
    async fn cancelled_post_cannot_resurrect_a_deleted_key() {
        cancellation_interleaving(true).await;
    }
}
