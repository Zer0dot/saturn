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
use std::time::Duration;
use tokio::task::JoinHandle;

/// Bridges a brief outage or a runtime that starts before its network.
const LISTING_RETRY: Duration = Duration::from_secs(30);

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
    // A store reload may have dropped the key from memory meanwhile.
    list_in_background(&state, provider, value, LISTING_RETRY);
    Ok(StatusCode::NO_CONTENT)
}

/// Lists the models of every provider with a key again, in the background.
pub fn refresh_model_listings(state: &AppState) {
    for &provider in crate::model_discovery::DISCOVERY_PROVIDERS {
        refresh_model_listing(state, provider);
    }
}

/// Lists `provider`'s models again in the background, if it has a key.
pub(crate) fn refresh_model_listing(state: &AppState, provider: ProviderName) {
    if let Some(key) = saved_key(state, provider) {
        list_in_background(state, provider, key, LISTING_RETRY);
    }
}

/// Runs `refresh_listing`, once more after `retry` if it failed while none of
/// the provider's models are listed: nothing else would ask again.
fn list_in_background(state: &AppState, provider: ProviderName, key: String, retry: Duration) {
    let Some(first) = refresh_listing(state, provider, key.clone()) else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        if matches!(first.await, Ok(Ok(_))) {
            return;
        }
        tokio::time::sleep(retry).await;
        let listed = read(&state.discovered_models)
            .iter()
            .any(|model| model.provider == provider);
        if !listed && saved_key(&state, provider).as_ref() == Some(&key) {
            refresh_listing(&state, provider, key);
        }
    });
}

fn saved_key(state: &AppState, provider: ProviderName) -> Option<String> {
    let keys = read(&state.provider_keys);
    keys.get(provider).map(String::from)
}

/// Lists `provider`'s models with `key`, then heals tiers; a failed listing
/// keeps the last set. `None` without an endpoint. The task outlives its
/// caller: a dropped request must not skip the heal.
fn refresh_listing(
    state: &AppState,
    provider: ProviderName,
    key: String,
) -> Option<JoinHandle<Result<bool, String>>> {
    let url = crate::model_discovery::discovery_url(&state.config, provider)?.to_string();
    let state = state.clone();
    Some(tokio::spawn(async move {
        let refreshed = crate::model_discovery::refresh_provider_models(
            &state.pool,
            provider,
            &url,
            &key,
            &state.discovered_models,
            &state.events,
        )
        .await;
        super::heal_broken_tiers(&state).await;
        refreshed
    }))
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
    if !crate::model_discovery::supports_discovery(parsed) {
        return Err(ApiError::bad_request(
            "discovery_unsupported",
            format!("'{}' has no model-discovery endpoint", provider),
        ));
    }
    let key = saved_key(&state, parsed);
    let Some(refresh) = key.and_then(|key| refresh_listing(&state, parsed, key)) else {
        return Err(ApiError::not_found(
            "not_found",
            format!("no provider key set for '{}'", provider),
        ));
    };
    let changed = refresh
        .await
        .unwrap_or_else(|e| Err(format!("discovery failed: {e}")))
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
    use crate::model_discovery::DiscoveredModel;
    use crate::provider_keys::ProviderKeys;
    use std::sync::{Arc, RwLock};
    use tokio::sync::oneshot;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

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
    async fn a_failed_first_listing_is_retried_once_while_its_key_is_saved() {
        const OPENAI: ProviderName = ProviderName::OpenAI;
        let retry = Duration::from_millis(100);
        for (failures, seeded, key_kept, requests, listed) in [
            (0, false, true, 1, true),
            (1, false, true, 2, true),
            (9, false, true, 2, false),
            (1, false, false, 1, false),
            (9, true, true, 1, true),
        ] {
            let server = MockServer::start().await;
            if failures > 0 {
                let outage = Mock::given(method("GET")).respond_with(ResponseTemplate::new(503));
                outage.up_to_n_times(failures).mount(&server).await;
            }
            let models = serde_json::json!({ "data": [{ "id": "gpt-6.2-sol" }] });
            let listing = ResponseTemplate::new(200).set_body_json(models);
            Mock::given(method("GET"))
                .respond_with(listing)
                .mount(&server)
                .await;
            let mut state = crate::api::demos::app_state().await;
            let mut config = (*state.config).clone();
            config.discovery.openai_models_url = server.uri();
            state.config = Arc::new(config);

            if seeded {
                write(&state.discovered_models).push(DiscoveredModel {
                    id: "gpt-6-luna".into(),
                    provider: OPENAI,
                    display_name: String::new(),
                    max_input_tokens: None,
                    max_output_tokens: None,
                    supports_thinking: None,
                });
            }
            write(&state.provider_keys).set(OPENAI, "sk-new".into());
            list_in_background(&state, OPENAI, "sk-new".into(), retry);
            if !key_kept {
                write(&state.provider_keys).set(OPENAI, "sk-newer".into());
            }
            tokio::time::sleep(retry * 10).await;
            let received = server.received_requests().await.unwrap().len();
            let case = format!("{failures} failures, seeded: {seeded}, kept: {key_kept}");
            assert_eq!(received, requests, "{case}");
            assert_eq!(!read(&state.discovered_models).is_empty(), listed);
        }
    }

    #[tokio::test]
    async fn cancelled_mutation_cannot_publish_after_a_later_post_or_delete() {
        cancellation_interleaving(false).await;
        cancellation_interleaving(true).await;
    }
}
