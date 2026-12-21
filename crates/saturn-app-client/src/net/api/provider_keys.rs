use serde::Deserialize;
use serde_json::json;

use super::{delete, get, post, put};
#[cfg(feature = "ui-production")]
use crate::models::ProviderCatalog;
use crate::models::{CustomProvider, ListProvidersResponse, ProviderKeysSummary, TestResult};

pub async fn fetch_provider_keys() -> Result<ProviderKeysSummary, String> {
    get("provider-keys").json("fetch_provider_keys").await
}

pub async fn set_provider_key(provider: &str, value: &str) -> Result<(), String> {
    post("provider-keys")
        .body(json!({ "provider": provider, "value": value }))
        .verbose()
        .unit("set_provider_key")
        .await
}

pub async fn delete_provider_key(provider: &str) -> Result<(), String> {
    delete(format!("provider-keys/{provider}"))
        .unit("delete_provider_key")
        .await
}

#[derive(Deserialize)]
struct DiscoverResponse {
    changed: bool,
}

/// Synchronous discovery rerun; `Ok(true)` when the model set changed (a
/// `models.updated` SSE refresh follows), `Ok(false)` when already current.
pub async fn discover_provider_models(provider: &str) -> Result<bool, String> {
    post(format!("provider-keys/{provider}/discover"))
        .verbose()
        .json("discover_provider_models")
        .await
        .map(|resp: DiscoverResponse| resp.changed)
}

// Separate key store from provider-keys; verbose errors surface 400/409 detail.

#[derive(Deserialize)]
struct IdResponse {
    id: String,
}

pub async fn fetch_custom_providers() -> Result<Vec<CustomProvider>, String> {
    get("custom-providers")
        .json("fetch_custom_providers")
        .await
        .map(|resp: ListProvidersResponse| resp.providers)
}

fn custom_provider_body(
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
) -> serde_json::Value {
    json!({
        "display_name": display_name,
        "base_url": base_url,
        "wire_protocol": wire_protocol,
        "api_key": api_key,
    })
}

pub async fn create_custom_provider(
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
) -> Result<String, String> {
    post("custom-providers")
        .body(custom_provider_body(
            display_name,
            base_url,
            wire_protocol,
            api_key,
        ))
        .verbose()
        .json("create_custom_provider")
        .await
        .map(|resp: IdResponse| resp.id)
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
    put(format!("custom-providers/{id}"))
        .body(custom_provider_body(
            display_name,
            base_url,
            wire_protocol,
            api_key,
        ))
        .verbose()
        .unit("update_custom_provider_key")
        .await
}

pub async fn delete_custom_provider(id: &str) -> Result<(), String> {
    delete(format!("custom-providers/{id}"))
        .unit("delete_custom_provider")
        .await
}

pub async fn add_custom_model(
    provider_id: &str,
    model_id: &str,
    display_label: &str,
) -> Result<String, String> {
    post(format!("custom-providers/{provider_id}/models"))
        .body(json!({ "model_id": model_id, "display_label": display_label }))
        .verbose()
        .json("add_custom_model")
        .await
        .map(|resp: IdResponse| resp.id)
}

pub async fn delete_custom_model(model_id: &str) -> Result<(), String> {
    delete(format!("custom-models/{model_id}"))
        .unit("delete_custom_model")
        .await
}

/// Validate base_url + key and discover models (Saturn proxies `GET {base}models`).
/// Bad `/models` response is non-fatal: `ok=false` still lets manual model add.
pub async fn test_custom_provider(base_url: &str, api_key: &str) -> Result<TestResult, String> {
    post("custom-providers/test")
        .body(json!({ "base_url": base_url, "api_key": api_key }))
        .verbose()
        .json("test_custom_provider")
        .await
}

/// A built-in provider's checklist; 404 (older Saturn) reads as `None`.
#[cfg(feature = "ui-production")]
pub async fn fetch_provider_catalog(provider: &str) -> Result<Option<ProviderCatalog>, String> {
    get(format!("provider-keys/{provider}/models"))
        .optional("fetch_provider_catalog")
        .await
}

#[cfg(feature = "ui-production")]
pub async fn update_provider_catalog(
    provider: &str,
    hide: &[String],
    show: &[String],
) -> Result<(), String> {
    put(format!("provider-keys/{provider}/models"))
        .body(json!({ "hide": hide, "show": show }))
        .verbose()
        .unit("update_provider_catalog")
        .await
}

/// Rerun a custom provider's discovery with its stored key; `Ok(changed)`.
#[cfg(feature = "ui-production")]
pub async fn discover_custom_provider(provider_id: &str) -> Result<bool, String> {
    post(format!("custom-providers/{provider_id}/discover"))
        .verbose()
        .json("discover_custom_provider")
        .await
        .map(|resp: DiscoverResponse| resp.changed)
}

#[cfg(feature = "ui-production")]
pub async fn batch_custom_models(
    provider_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<(), String> {
    post(format!("custom-providers/{provider_id}/models/batch"))
        .body(json!({ "add": add, "remove": remove }))
        .verbose()
        .unit("batch_custom_models")
        .await
}

/// `PUT /models/input-modalities` body; `None` serializes as `null` (auto).
#[cfg(feature = "ui-production")]
fn model_modalities_body(model: &str, value: [Option<bool>; 3]) -> serde_json::Value {
    let [image, pdf, audio] = value;
    json!({ "model": model, "image": image, "pdf": pdf, "audio": audio })
}

/// Replace one model's input overrides; `None` = automatic.
#[cfg(feature = "ui-production")]
pub async fn put_model_modalities(model: &str, value: [Option<bool>; 3]) -> Result<(), String> {
    put("models/input-modalities")
        .body(model_modalities_body(model, value))
        .verbose()
        .unit("put_model_modalities")
        .await
}

#[cfg(all(test, feature = "ui-production"))]
mod modality_tests {
    use super::*;

    #[test]
    fn modality_body_sends_every_switch_with_null_for_automatic() {
        assert_eq!(
            model_modalities_body("openai::subq-savant-1.4", [Some(true), None, Some(false)]),
            json!({
                "model": "openai::subq-savant-1.4",
                "image": true, "pdf": null, "audio": false
            })
        );
    }
}
