use saturn_app_client::canvas::encode_path_segment;
use serde::Deserialize;
use serde_json::json;

use super::{delete, get, post, put};
use crate::models::{
    DefaultTierResponse, ModelContextResponse, ModelEntry, ModelsResponse, ReasoningEffortResponse,
    TierModels, TierName, ToolApprovalDecision, ToolApprovalSettings, ToolApprovalUpdate,
};

#[derive(Debug, Deserialize)]
pub struct SystemPromptResponse {
    pub value: Option<String>,
}

pub async fn fetch_system_prompt() -> Result<Option<String>, String> {
    get("settings/system-prompt")
        .json("fetch_system_prompt")
        .await
        .map(|data: SystemPromptResponse| data.value)
}

pub async fn fetch_tier_models() -> Result<TierModels, String> {
    get("settings/tier-models").json("fetch_tier_models").await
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
    let mut body = json!({});
    for (tier, model) in [("cheap", cheap), ("normal", normal), ("powerful", powerful)] {
        if let Some(model) = model {
            body[tier] = json!(model);
        }
    }
    post("settings/tier-models")
        .body(body)
        .verbose()
        .unit("set_tier_models")
        .await
}

/// Atomic tier-ladder apply: any of `cheap|normal|powerful`,
/// `efforts {tier: level|null}` and `default_tier` in one request; the server
/// validates all fields before persisting any. Errors carry the response body
/// (e.g. `unsupported_effort`).
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn apply_tier_settings(body: &serde_json::Value) -> Result<(), String> {
    post("settings/tier-models")
        .body(body.clone())
        .verbose()
        .unit("apply_tier_settings")
        .await
}

/// Built-in model catalog. `dispatchable` is a snapshot against current BYOK
/// state — refresh on `models.updated` SSE events.
pub async fn fetch_models() -> Result<Vec<ModelEntry>, String> {
    get("models")
        .json("fetch_models")
        .await
        .map(|resp: ModelsResponse| resp.models)
}

/// Revert a tier's alias to the compile default. Idempotent; pairs with the
/// `tier_models_updated { model: null }` SSE event.
pub async fn delete_tier_model(tier: TierName) -> Result<(), String> {
    delete(format!("settings/tier-models/{}", tier.as_str()))
        .unit("delete_tier_model")
        .await
}

pub async fn fetch_default_tier() -> Result<TierName, String> {
    get("settings/models/default")
        .json("fetch_default_tier")
        .await
        .map(|resp: DefaultTierResponse| resp.tier)
}

pub async fn set_default_tier(tier: TierName) -> Result<(), String> {
    post("settings/models/default")
        .body(json!({ "tier": tier.as_str() }))
        .verbose()
        .unit("set_default_tier")
        .await
}

pub async fn fetch_default_reasoning_effort() -> Result<String, String> {
    get("settings/reasoning-effort")
        .json("fetch_default_reasoning_effort")
        .await
        .map(|resp: ReasoningEffortResponse| resp.value)
}

pub async fn set_default_reasoning_effort(value: &str) -> Result<(), String> {
    post("settings/reasoning-effort")
        .body(json!({ "value": value }))
        .verbose()
        .unit("set_default_reasoning_effort")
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
    get("settings/scouts").json("fetch_scout_settings").await
}

#[cfg(feature = "ui-production")]
pub async fn set_scout_model(kind: &str, model: Option<&str>) -> Result<(), String> {
    put(format!("settings/scouts/{kind}/model"))
        .body(json!({"model":model}))
        .verbose()
        .unit("set_scout_model")
        .await
}

#[cfg(feature = "ui-production")]
pub async fn set_scout_interval(kind: &str, turns: u32) -> Result<(), String> {
    put(format!("settings/scouts/{kind}"))
        .body(json!({"turns":turns}))
        .verbose()
        .unit("set_scout_interval")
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
    get("settings/dispatcher-cap")
        .json("fetch_dispatcher_cap")
        .await
}

/// Persists + applies on the dispatcher's next tick. Saturn rejects 0.
pub async fn set_dispatcher_cap(value: u32) -> Result<(), String> {
    post("settings/dispatcher-cap")
        .body(json!({ "value": value }))
        .verbose()
        .unit("set_dispatcher_cap")
        .await
}

/// Reverts to the saturn.toml value. Idempotent.
pub async fn clear_dispatcher_cap() -> Result<(), String> {
    delete("settings/dispatcher-cap")
        .unit("clear_dispatcher_cap")
        .await
}

pub async fn fetch_model_context() -> Result<ModelContextResponse, String> {
    get("settings/model-context")
        .json("fetch_model_context")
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
    let fields = [
        ("max_tokens", max_tokens),
        ("compact_threshold", compact_threshold),
        ("retain_percent", retain_percent.map(u64::from)),
        ("max_output_tokens", max_output_tokens),
    ];
    if fields.iter().all(|(_, value)| value.is_none()) {
        return Err("set_model_context called with no fields".into());
    }
    let mut body = json!({ "model": model });
    for (key, value) in fields {
        if let Some(value) = value {
            body[key] = json!(value);
        }
    }
    post("settings/model-context")
        .body(body)
        .verbose()
        .unit("set_model_context")
        .await
}

pub async fn delete_model_context(model: &str) -> Result<(), String> {
    delete(format!(
        "settings/model-context/{}",
        encode_path_segment(model)
    ))
    .unit("delete_model_context")
    .await
}

pub async fn set_system_prompt(value: &str) -> Result<(), String> {
    put("settings/system-prompt")
        .body(json!({ "value": value }))
        .unit("set_system_prompt")
        .await
}

pub async fn fetch_tool_approval() -> Result<ToolApprovalSettings, String> {
    get("settings/tool-approval")
        .json("fetch_tool_approval")
        .await
}

/// Errors carry the response body (e.g. an invalid deny regex message).
pub async fn save_tool_approval(
    settings: &ToolApprovalUpdate,
) -> Result<ToolApprovalSettings, String> {
    let body = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    put("settings/tool-approval")
        .body(body)
        .verbose()
        .json("save_tool_approval")
        .await
}

#[cfg(feature = "ui-production")]
fn communication_grant_path(id: &str) -> String {
    format!(
        "settings/tool-approval/communication-grants/{}",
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
    get(communication_grant_path(id))
        .map(|req| req.cache(web_sys::RequestCache::NoStore))
        .json::<CommunicationGrant, String>("fetch_communication_grant")
        .await
        .ok()
        .map(|grant| grant.allow_any_destination)
}

#[cfg(feature = "ui-production")]
pub async fn save_communication_grant(id: &str, allow: bool) -> Result<(), String> {
    let path = communication_grant_path(id);
    if allow {
        put(path)
            .body(json!(CommunicationGrant {
                allow_any_destination: true,
            }))
            .unit("grant_communication_destination")
            .await
    } else {
        delete(path).unit("revoke_communication_destination").await
    }
}

pub async fn fetch_tool_approval_decisions(
    limit: u32,
) -> Result<Vec<ToolApprovalDecision>, String> {
    get(format!("tool-approval/decisions?limit={limit}"))
        .json("fetch_tool_approval_decisions")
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
    fn encode_path_segment_escapes_all_but_unreserved_bytes() {
        for (raw, encoded) in [
            (
                "openai::moonshotai/kimi-k2",
                "openai%3A%3Amoonshotai%2Fkimi-k2",
            ),
            ("claude-opus-4.8_x~", "claude-opus-4.8_x~"),
            ("résumé /?#", "r%C3%A9sum%C3%A9%20%2F%3F%23"),
        ] {
            assert_eq!(encode_path_segment(raw), encoded);
        }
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
    let mut call = get("settings/authorization");
    if let Some(id) = conversation {
        call = call.map(|req| req.query([("conversation", id)]));
    }
    call.json("fetch_authorization").await
}

pub async fn save_authorization(body: &serde_json::Value) -> Result<AuthorizationView, String> {
    put("settings/authorization")
        .body(body.clone())
        .json("save_authorization")
        .await
}
