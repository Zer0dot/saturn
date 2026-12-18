use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
use crate::models::{
    DefaultTierResponse, ModelContextResponse, ModelEntry, ModelsResponse, ReasoningEffortResponse,
    TierModels, TierName, ToolApprovalDecision, ToolApprovalSettings, ToolApprovalUpdate,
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

/// Sparse update: each tier sent only when `Some`. All-`None` errors locally
/// (Saturn would 400 `empty_body`).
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

/// Atomic tier-ladder apply: any of `cheap|normal|powerful`,
/// `efforts {tier: level|null}` and `default_tier` in one request; the server
/// validates all fields before persisting any. Errors carry the response body
/// (e.g. `unsupported_effort`).
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn apply_tier_settings(body: &serde_json::Value) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/settings/tier-models")),
        Some(body),
        "apply_tier_settings",
        true,
    )
    .await
}

/// Built-in model catalog. `dispatchable` is a snapshot against current BYOK
/// state — refresh on `models.updated` SSE events.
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

/// Revert a tier's alias to the compile default. Idempotent; pairs with the
/// `tier_models_updated { model: null }` SSE event.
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

#[cfg(feature = "ui-production")]
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct ScoutIntervals {
    pub skill_turns: u32,
    pub tool_turns: u32,
    pub skill_enabled: bool,
}

#[cfg(feature = "ui-production")]
#[derive(Deserialize)]
pub struct ScoutSettings {
    #[serde(flatten)]
    pub intervals: ScoutIntervals,
    pub skill_scout_model: Option<String>,
    pub tool_scout_model: Option<String>,
    #[serde(default = "default_approval_model")]
    pub approval_scout_model: Option<String>,
}

#[cfg(feature = "ui-production")]
fn default_approval_model() -> Option<String> {
    Some("cheap".into())
}

#[cfg(feature = "ui-production")]
pub async fn fetch_scout_settings() -> Result<ScoutSettings, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/scouts")),
        None,
        "fetch_scout_settings",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn set_scout_model(kind: &str, model: Option<&str>) -> Result<(), String> {
    api_call_unit(
        put(&format!("{BASE_URL}/settings/scouts/{kind}/model")),
        Some(&serde_json::json!({"model":model})),
        "set_scout_model",
        true,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn set_scout_interval(kind: &str, turns: u32) -> Result<(), String> {
    api_call_unit(
        put(&format!("{BASE_URL}/settings/scouts/{kind}")),
        Some(&serde_json::json!({"turns":turns})),
        "set_scout_interval",
        true,
    )
    .await
}

/// Response for `GET /settings/dispatcher-cap`. `value` is the live cap
/// (may be a boot-flag override); `config_default` the saturn.toml value.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DispatcherCapResponse {
    pub value: u32,
    pub config_default: u32,
}

pub async fn fetch_dispatcher_cap() -> Result<DispatcherCapResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/dispatcher-cap")),
        None,
        "fetch_dispatcher_cap",
        false,
    )
    .await
}

/// Persists + applies on the dispatcher's next tick. Saturn rejects 0.
pub async fn set_dispatcher_cap(value: u32) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/settings/dispatcher-cap")),
        Some(&body),
        "set_dispatcher_cap",
        true,
    )
    .await
}

/// Reverts to the saturn.toml value. Idempotent.
pub async fn clear_dispatcher_cap() -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/settings/dispatcher-cap")),
        None,
        "clear_dispatcher_cap",
        false,
    )
    .await
}

pub async fn fetch_model_context() -> Result<ModelContextResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/model-context")),
        None,
        "fetch_model_context",
        false,
    )
    .await
}

/// Replaces `model`'s override with exactly the provided fields; all-`None`
/// errors locally (Saturn would 400 `empty_override`).
pub async fn set_model_context(
    model: &str,
    max_tokens: Option<u64>,
    compact_threshold: Option<u64>,
    retain_percent: Option<u8>,
    max_output_tokens: Option<u64>,
) -> Result<(), String> {
    if max_tokens.is_none()
        && compact_threshold.is_none()
        && retain_percent.is_none()
        && max_output_tokens.is_none()
    {
        return Err("set_model_context called with no fields".into());
    }
    let mut body = serde_json::json!({ "model": model });
    if let Some(v) = max_tokens {
        body["max_tokens"] = serde_json::json!(v);
    }
    if let Some(v) = compact_threshold {
        body["compact_threshold"] = serde_json::json!(v);
    }
    if let Some(v) = retain_percent {
        body["retain_percent"] = serde_json::json!(v);
    }
    if let Some(v) = max_output_tokens {
        body["max_output_tokens"] = serde_json::json!(v);
    }
    api_call_unit(
        post(&format!("{BASE_URL}/settings/model-context")),
        Some(&body),
        "set_model_context",
        true,
    )
    .await
}

pub(super) use saturn_app_client::canvas::encode_path_segment;

pub async fn delete_model_context(model: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!(
            "{BASE_URL}/settings/model-context/{}",
            encode_path_segment(model)
        )),
        None,
        "delete_model_context",
        false,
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

pub async fn fetch_tool_approval() -> Result<ToolApprovalSettings, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/tool-approval")),
        None,
        "fetch_tool_approval",
        false,
    )
    .await
}

/// Errors carry the response body (e.g. an invalid deny regex message).
pub async fn save_tool_approval(
    settings: &ToolApprovalUpdate,
) -> Result<ToolApprovalSettings, String> {
    let body = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    api_call(
        put(&format!("{BASE_URL}/settings/tool-approval")),
        Some(&body),
        "save_tool_approval",
        true,
    )
    .await
}

#[cfg(feature = "ui-production")]
fn communication_grant_url(id: &str) -> String {
    format!(
        "{BASE_URL}/settings/tool-approval/communication-grants/{}",
        encode_path_segment(id)
    )
}

#[cfg(feature = "ui-production")]
#[derive(Deserialize, serde::Serialize)]
struct CommunicationGrant {
    allow_any_destination: bool,
}

#[cfg(feature = "ui-production")]
pub async fn fetch_communication_grant(id: &str) -> Option<bool> {
    let response = get(&communication_grant_url(id))
        .cache(web_sys::RequestCache::NoStore)
        .send()
        .await
        .ok()?;
    if !response.ok() {
        return None;
    }
    Some(
        response
            .json::<CommunicationGrant>()
            .await
            .ok()?
            .allow_any_destination,
    )
}

#[cfg(feature = "ui-production")]
pub async fn save_communication_grant(id: &str, allow: bool) -> Result<(), String> {
    let url = communication_grant_url(id);
    if allow {
        api_call_unit(
            put(&url),
            Some(&serde_json::json!(CommunicationGrant {
                allow_any_destination: true,
            })),
            "grant_communication_destination",
            false,
        )
        .await
    } else {
        api_call_unit(
            delete(&url),
            None,
            "revoke_communication_destination",
            false,
        )
        .await
    }
}

pub async fn fetch_tool_approval_decisions(
    limit: u32,
) -> Result<Vec<ToolApprovalDecision>, String> {
    api_call(
        get(&format!("{BASE_URL}/tool-approval/decisions?limit={limit}")),
        None,
        "fetch_tool_approval_decisions",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::encode_path_segment;

    #[cfg(feature = "ui-production")]
    #[test]
    fn missing_approval_model_defaults_to_cheap_but_null_follows_chat() {
        let mut data = serde_json::json!({"skill_turns":10, "tool_turns":10, "skill_enabled":true});
        let initial: super::ScoutSettings = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(initial.approval_scout_model.as_deref(), Some("cheap"));
        assert_eq!(initial.tool_scout_model, None);
        assert_eq!(initial.skill_scout_model, None);
        data["approval_scout_model"] = serde_json::Value::Null;
        let changed: super::ScoutSettings = serde_json::from_value(data).unwrap();
        assert_eq!(changed.approval_scout_model, None);
    }

    #[cfg(feature = "ui-production")]
    #[test]
    fn communication_grant_uses_destination_wire_shape() {
        use super::CommunicationGrant;
        let denied = serde_json::from_value::<CommunicationGrant>(serde_json::json!({
            "allow_any_destination": false,
        }))
        .unwrap();
        assert!(!denied.allow_any_destination);
        assert_eq!(
            serde_json::to_value(CommunicationGrant {
                allow_any_destination: true,
            })
            .unwrap(),
            serde_json::json!({ "allow_any_destination": true }),
        );
        assert!(serde_json::from_value::<CommunicationGrant>(serde_json::json!({})).is_err());
    }

    #[test]
    fn encode_path_segment_escapes_slash_and_colon() {
        assert_eq!(
            encode_path_segment("openai::moonshotai/kimi-k2"),
            "openai%3A%3Amoonshotai%2Fkimi-k2"
        );
    }

    #[test]
    fn encode_path_segment_passes_unreserved_through() {
        assert_eq!(
            encode_path_segment("claude-opus-4.8_x~"),
            "claude-opus-4.8_x~"
        );
    }
}

#[derive(Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct AuthorizationContext {
    pub grants: Vec<String>,
    pub restrictions: Vec<String>,
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct AuthorizationHistory {
    pub source: String,
    pub text: String,
    pub global: bool,
    pub kind: String,
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct AuthorizationView {
    pub owner: String,
    pub revision: i64,
    pub global: AuthorizationContext,
    pub active: AuthorizationContext,
    pub prefilter: bool,
    pub history: Vec<AuthorizationHistory>,
    pub blocked: bool,
    pub pending: bool,
}

pub async fn fetch_authorization(conversation: Option<&str>) -> Result<AuthorizationView, String> {
    let mut request = get(&format!("{BASE_URL}/settings/authorization"));
    if let Some(id) = conversation {
        request = request.query([("conversation", id)]);
    }
    api_call(request, None, "fetch_authorization", false).await
}

pub async fn save_authorization(body: &serde_json::Value) -> Result<AuthorizationView, String> {
    api_call(
        put(&format!("{BASE_URL}/settings/authorization")),
        Some(body),
        "save_authorization",
        false,
    )
    .await
}
