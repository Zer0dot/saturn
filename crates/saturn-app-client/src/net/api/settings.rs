use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
use crate::models::{
    DefaultTierResponse, ModelEntry, ModelsResponse, ReasoningEffortResponse, TierModels, TierName,
};

#[derive(Debug, Deserialize)]
pub struct SystemPromptResponse {
    pub value: Option<String>,
}

pub async fn fetch_system_prompt() -> Result<Option<String>, String> {
    let data: SystemPromptResponse = api_call(
        get(&format!("{BASE_URL}/settings/system-prompt")),
        None,
        "fetch_system_prompt",
        false,
    )
    .await?;
    Ok(data.value)
}

pub async fn fetch_tier_models() -> Result<TierModels, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/tier-models")),
        None,
        "fetch_tier_models",
        false,
    )
    .await
}

/// Sparse update: each of `cheap` / `normal` / `powerful` is sent only when
/// `Some`. All-`None` is short-circuited locally — Saturn would 400 with
/// `empty_body`; surfacing that as a wire error rather than a no-op invites
/// caller bugs ("why didn't my POST work? oh, I forgot to pass anything").
pub async fn set_tier_models(
    cheap: Option<&str>,
    normal: Option<&str>,
    powerful: Option<&str>,
) -> Result<(), String> {
    if cheap.is_none() && normal.is_none() && powerful.is_none() {
        return Err("set_tier_models called with no fields".into());
    }
    let mut body = serde_json::json!({});
    if let Some(v) = cheap {
        body["cheap"] = serde_json::json!(v);
    }
    if let Some(v) = normal {
        body["normal"] = serde_json::json!(v);
    }
    if let Some(v) = powerful {
        body["powerful"] = serde_json::json!(v);
    }
    api_call_unit(
        post(&format!("{BASE_URL}/settings/tier-models")),
        Some(&body),
        "set_tier_models",
        true,
    )
    .await
}

/// Built-in model catalog. Returns `[{id, genai_name, provider, label,
/// dispatchable}]`. `dispatchable` is a server-computed snapshot against the
/// current BYOK state — refresh on `models.updated` SSE events.
pub async fn fetch_models() -> Result<Vec<ModelEntry>, String> {
    let resp: ModelsResponse = api_call(
        get(&format!("{BASE_URL}/models")),
        None,
        "fetch_models",
        false,
    )
    .await?;
    Ok(resp.models)
}

/// Revert a single tier's alias to the compile default. Idempotent on Saturn
/// side. Pairs with the `tier_models_updated { model: null }` SSE event.
pub async fn delete_tier_model(tier: TierName) -> Result<(), String> {
    api_call_unit(
        delete(&format!(
            "{BASE_URL}/settings/tier-models/{}",
            tier.as_str()
        )),
        None,
        "delete_tier_model",
        false,
    )
    .await
}

pub async fn fetch_default_tier() -> Result<TierName, String> {
    let resp: DefaultTierResponse = api_call(
        get(&format!("{BASE_URL}/settings/models/default")),
        None,
        "fetch_default_tier",
        false,
    )
    .await?;
    Ok(resp.tier)
}

pub async fn set_default_tier(tier: TierName) -> Result<(), String> {
    let body = serde_json::json!({ "tier": tier.as_str() });
    api_call_unit(
        post(&format!("{BASE_URL}/settings/models/default")),
        Some(&body),
        "set_default_tier",
        true,
    )
    .await
}

pub async fn fetch_default_reasoning_effort() -> Result<String, String> {
    let resp: ReasoningEffortResponse = api_call(
        get(&format!("{BASE_URL}/settings/reasoning-effort")),
        None,
        "fetch_default_reasoning_effort",
        false,
    )
    .await?;
    Ok(resp.value)
}

pub async fn set_default_reasoning_effort(value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/settings/reasoning-effort")),
        Some(&body),
        "set_default_reasoning_effort",
        true,
    )
    .await
}

pub async fn set_system_prompt(value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    api_call_unit(
        put(&format!("{BASE_URL}/settings/system-prompt")),
        Some(&body),
        "set_system_prompt",
        false,
    )
    .await
}
