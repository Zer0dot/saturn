use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, BASE_URL};
use crate::models::{CustomProvider, ListProvidersResponse, ProviderKeysSummary, TestResult};

// ============================================================================
// BYOK provider-keys + tier-model settings — see docs/api/http.md → Provider
// keys (BYOK) and the 2026-05-25 contract for tier-models endpoints.
// ============================================================================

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

// ============================================================================
// Custom LLM providers — user-registered OpenAI-compatible endpoints + their
// models. See docs/api/http.md → Custom providers. Distinct from BYOK keys
// above: a separate store, never surfaced in `/provider-keys`. The create/add/
// test calls pass `verbose_error: true` so Saturn's structured 400/409 bodies
// (`invalid_base_url`, `ssrf_blocked`, `duplicate_model`, …) reach the user.
// ============================================================================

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

/// Validate a base_url + key and discover models in one call. Reaches Saturn,
/// which proxies `GET {base}models`. Never fatal on a bad `/models` response —
/// `TestResult.ok = false` with `error` set still lets the user add models by
/// hand.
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
