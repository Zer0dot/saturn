use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
#[cfg(feature = "ui-production")]
use crate::models::ProviderCatalog;
use crate::models::{CustomProvider, ListProvidersResponse, ProviderKeysSummary, TestResult};

pub async fn fetch_provider_keys() -> Result<ProviderKeysSummary, String> {
    api_call(
        get(&format!("{BASE_URL}/provider-keys")),
        None,
        "fetch_provider_keys",
        false,
    )
    .await
}

pub async fn set_provider_key(provider: &str, value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "provider": provider, "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/provider-keys")),
        Some(&body),
        "set_provider_key",
        true,
    )
    .await
}

pub async fn delete_provider_key(provider: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/provider-keys/{provider}")),
        None,
        "delete_provider_key",
        false,
    )
    .await
}

#[derive(Deserialize)]
struct DiscoverResponse {
    changed: bool,
}

/// Synchronous discovery rerun; `Ok(true)` when the model set changed (a
/// `models.updated` SSE refresh follows), `Ok(false)` when already current.
pub async fn discover_provider_models(provider: &str) -> Result<bool, String> {
    let resp: DiscoverResponse = api_call(
        post(&format!("{BASE_URL}/provider-keys/{provider}/discover")),
        None,
        "discover_provider_models",
        true,
    )
    .await?;
    Ok(resp.changed)
}

// Separate key store from provider-keys; verbose_error surfaces 400/409 detail.

#[derive(Deserialize)]
struct IdResponse {
    id: String,
}

pub async fn fetch_custom_providers() -> Result<Vec<CustomProvider>, String> {
    let resp: ListProvidersResponse = api_call(
        get(&format!("{BASE_URL}/custom-providers")),
        None,
        "fetch_custom_providers",
        false,
    )
    .await?;
    Ok(resp.providers)
}

pub async fn create_custom_provider(
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "display_name": display_name,
        "base_url": base_url,
        "wire_protocol": wire_protocol,
        "api_key": api_key,
    });
    let resp: IdResponse = api_call(
        post(&format!("{BASE_URL}/custom-providers")),
        Some(&body),
        "create_custom_provider",
        true,
    )
    .await?;
    Ok(resp.id)
}

/// Rotate a custom provider's key in place (PUT re-encrypts `api_key` when
/// present); display_name/base_url/wire_protocol are re-sent unchanged so the
/// attached model list survives.
pub async fn update_custom_provider_key(
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
) -> Result<(), String> {
    let body = serde_json::json!({
        "display_name": display_name,
        "base_url": base_url,
        "wire_protocol": wire_protocol,
        "api_key": api_key,
    });
    api_call_unit(
        put(&format!("{BASE_URL}/custom-providers/{id}")),
        Some(&body),
        "update_custom_provider_key",
        true,
    )
    .await
}

pub async fn delete_custom_provider(id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/custom-providers/{id}")),
        None,
        "delete_custom_provider",
        false,
    )
    .await
}

pub async fn add_custom_model(
    provider_id: &str,
    model_id: &str,
    display_label: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model_id": model_id,
        "display_label": display_label,
    });
    let resp: IdResponse = api_call(
        post(&format!("{BASE_URL}/custom-providers/{provider_id}/models")),
        Some(&body),
        "add_custom_model",
        true,
    )
    .await?;
    Ok(resp.id)
}

pub async fn delete_custom_model(model_id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/custom-models/{model_id}")),
        None,
        "delete_custom_model",
        false,
    )
    .await
}

/// Validate base_url + key and discover models (Saturn proxies `GET {base}models`).
/// Bad `/models` response is non-fatal: `ok=false` still lets manual model add.
pub async fn test_custom_provider(base_url: &str, api_key: &str) -> Result<TestResult, String> {
    let body = serde_json::json!({ "base_url": base_url, "api_key": api_key });
    api_call(
        post(&format!("{BASE_URL}/custom-providers/test")),
        Some(&body),
        "test_custom_provider",
        true,
    )
    .await
}

/// A built-in provider's checklist; 404 (older Saturn) reads as `None`.
#[cfg(feature = "ui-production")]
pub async fn fetch_provider_catalog(provider: &str) -> Result<Option<ProviderCatalog>, String> {
    let resp = get(&format!("{BASE_URL}/provider-keys/{provider}/models"))
        .send()
        .await
        .map_err(|e| format!("fetch_provider_catalog request failed: {e}"))?;
    if resp.status() == 404 {
        return Ok(None);
    }
    if !resp.ok() {
        return Err(format!("fetch_provider_catalog returned {}", resp.status()));
    }
    resp.json::<ProviderCatalog>()
        .await
        .map(Some)
        .map_err(|e| format!("fetch_provider_catalog parse failed: {e}"))
}

#[cfg(feature = "ui-production")]
pub async fn update_provider_catalog(
    provider: &str,
    hide: &[String],
    show: &[String],
) -> Result<(), String> {
    let body = serde_json::json!({ "hide": hide, "show": show });
    api_call_unit(
        put(&format!("{BASE_URL}/provider-keys/{provider}/models")),
        Some(&body),
        "update_provider_catalog",
        true,
    )
    .await
}

/// Rerun a custom provider's discovery with its stored key; `Ok(changed)`.
#[cfg(feature = "ui-production")]
pub async fn discover_custom_provider(provider_id: &str) -> Result<bool, String> {
    let resp: DiscoverResponse = api_call(
        post(&format!(
            "{BASE_URL}/custom-providers/{provider_id}/discover"
        )),
        None,
        "discover_custom_provider",
        true,
    )
    .await?;
    Ok(resp.changed)
}

#[cfg(feature = "ui-production")]
pub async fn batch_custom_models(
    provider_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    let body = serde_json::json!({ "add": add, "remove": remove });
    api_call_unit(
        post(&format!(
            "{BASE_URL}/custom-providers/{provider_id}/models/batch"
        )),
        Some(&body),
        "batch_custom_models",
        true,
    )
    .await
}

#[cfg(feature = "ui-production")]
/// `PUT /models/input-modalities` body; `None` serializes as `null` (auto).
pub fn model_modalities_body(model: &str, value: [Option<bool>; 3]) -> serde_json::Value {
    let [image, pdf, audio] = value;
    serde_json::json!({ "model": model, "image": image, "pdf": pdf, "audio": audio })
}

/// Replace one model's input overrides; `None` = automatic.
#[cfg(feature = "ui-production")]
pub async fn put_model_modalities(model: &str, value: [Option<bool>; 3]) -> Result<(), String> {
    api_call_unit(
        put(&format!("{BASE_URL}/models/input-modalities")),
        Some(&model_modalities_body(model, value)),
        "put_model_modalities",
        true,
    )
    .await
}

#[cfg(all(test, feature = "ui-production"))]
mod modality_tests {
    use super::*;

    #[test]
    fn modality_body_sends_every_switch_with_null_for_automatic() {
        assert_eq!(
            model_modalities_body("openai::subq-savant-1.4", [Some(true), None, Some(false)]),
            serde_json::json!({
                "model": "openai::subq-savant-1.4",
                "image": true, "pdf": null, "audio": false
            })
        );
    }
}
