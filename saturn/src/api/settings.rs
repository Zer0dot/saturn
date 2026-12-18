//! Settings API: system-prompt addendum, per-tier model aliases, default
//! tier, reasoning effort. Tier writes persist to `settings` and re-load
//! `AppState.tiers` under its `RwLock` so the dispatcher sees the new
//! resolution on the very next turn.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::scout;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::Json;
use genai::chat::ChatMessage;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/settings/system-prompt",
            get(get_system_prompt).put(put_system_prompt),
        )
        .route(
            "/settings/tier-models",
            get(get_tier_models).post(post_tier_models),
        )
        .route("/settings/tier-models/{tier}", delete(delete_tier_model))
        .route(
            "/settings/models/default",
            get(get_default_tier).post(post_default_tier),
        )
        .route(
            "/settings/reasoning-effort",
            get(get_reasoning_effort).post(post_reasoning_effort),
        )
        .route("/settings/scouts", get(get_scout_settings))
        .route(
            "/settings/scouts/{kind}",
            axum::routing::put(put_scout_interval),
        )
        .route(
            "/settings/scouts/{kind}/model",
            axum::routing::put(put_scout_model),
        )
        .route(
            "/settings/dispatcher-cap",
            get(get_dispatcher_cap)
                .post(post_dispatcher_cap)
                .delete(delete_dispatcher_cap),
        )
        .route(
            "/settings/model-context",
            get(get_model_context).post(post_model_context),
        )
        .route(
            "/settings/model-context/{model}",
            delete(delete_model_context),
        )
}

#[derive(serde::Serialize)]
struct ScoutSettings {
    #[serde(flatten)]
    intervals: scout::Intervals,
    skill_scout_model: Option<String>,
    tool_scout_model: Option<String>,
    approval_scout_model: Option<String>,
}

async fn get_scout_settings(State(state): State<AppState>) -> Response {
    match tokio::try_join!(
        scout::intervals(&state.pool, &state.config.skills, &state.config.tools),
        db::get_setting(&state.pool, "skill_scout_model"),
        db::get_setting(&state.pool, "tool_scout_model"),
        db::approval_scout_model(&state.pool),
    ) {
        Ok((intervals, skill_scout_model, tool_scout_model, approval_scout_model)) => {
            Json(ScoutSettings {
                intervals,
                skill_scout_model,
                tool_scout_model,
                approval_scout_model,
            })
            .into_response()
        }
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct ScoutModelRequest {
    // Required but nullable: a missing field must not silently clear an override.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    model: Option<String>,
}

async fn put_scout_model(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    Json(body): Json<ScoutModelRequest>,
) -> Response {
    let key = match kind.as_str() {
        "skill" => "skill_scout_model",
        "tool" => "tool_scout_model",
        "approval" => db::APPROVAL_SCOUT_MODEL_KEY,
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_scout",
                "Expected skill, tool or approval.",
            )
        }
    };
    let result = match body.model.as_deref() {
        Some("cheap") if key == db::APPROVAL_SCOUT_MODEL_KEY => {
            db::delete_setting(&state.pool, key).await
        }
        None if key == db::APPROVAL_SCOUT_MODEL_KEY => {
            db::set_setting(&state.pool, key, "@chat").await
        }
        Some(model) if state.is_valid_scout_model(model) => {
            db::set_setting(&state.pool, key, model).await
        }
        Some(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "unknown_model",
                "Expected a model, tier or null.",
            )
        }
        None => db::delete_setting(&state.pool, key).await,
    };
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct ScoutInterval {
    turns: u32,
}

async fn put_scout_interval(
    State(state): State<AppState>,
    Path(kind): Path<scout::ScoutKind>,
    Json(interval): Json<ScoutInterval>,
) -> Response {
    match scout::set_interval(&state.pool, kind, interval.turns).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => db_error(e),
    }
}

/// System-prompt-change notice; shared so append + dedup checks can't drift.
const SYSTEM_PROMPT_CHANGED_NOTICE: &str =
    "Your instructions were updated — re-read your system prompt and follow it.";

async fn get_system_prompt(State(state): State<AppState>) -> Response {
    match db::get_setting(&state.pool, "system_prompt_addendum").await {
        Ok(value) => Json(serde_json::json!({ "value": value })).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct SetSystemPrompt {
    value: String,
}

async fn put_system_prompt(
    State(state): State<AppState>,
    Json(body): Json<SetSystemPrompt>,
) -> Response {
    // Only notify agents on an actual change; a no-op PUT posts nothing.
    let previous = match db::get_setting(&state.pool, "system_prompt_addendum").await {
        Ok(v) => v.unwrap_or_default(),
        Err(e) => return db_error(e),
    };

    if let Err(e) = db::set_setting(&state.pool, "system_prompt_addendum", &body.value).await {
        return db_error(e);
    }

    if previous != body.value {
        // Notify persistent non-terminated agents (canvas-wide addendum); forks
        // skipped — one-shot; a notice row would pollute history on promotion.
        let agents = match db::list_agents(&state.pool, None, false).await {
            Ok(a) => a,
            Err(e) => return db_error(e),
        };
        for agent in &agents {
            if agent.ephemeral_parent_id.is_some() {
                continue;
            }
            post_system_prompt_changed_notice(&state, &agent.id).await;
        }
    }

    Json(serde_json::json!({ "ok": true })).into_response()
}

/// Appends a passive `from_label='system'` notice to history — no inbox
/// message (agent not made dispatch-ready); `AgentHistoryUpdated` SSE keeps
/// the visualizer live without a dispatch. Errors logged, not propagated.
pub(crate) async fn post_system_prompt_changed_notice(state: &AppState, agent_id: &str) {
    // Dedup: skip only if the latest row is an unread sysprompt notice; other
    // system rows (e.g. rename) still get a fresh append.
    match db::latest_history_entry(&state.pool, agent_id).await {
        Ok(Some((message_json, from_label))) if from_label.as_deref() == Some("system") => {
            if history_message_is_sysprompt_notice(&message_json) {
                return;
            }
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "Failed to read latest history for sysprompt-notice dedup; appending anyway");
        }
    }

    let msg = ChatMessage::user(SYSTEM_PROMPT_CHANGED_NOTICE);
    let row = match db::append_history_message(&state.pool, agent_id, &msg, None, Some("system"))
        .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "Failed to append system-prompt-changed notice to history");
            return;
        }
    };
    if let Some(entry) = events::history_entry_json(&msg, "system", &row) {
        events::emit(
            &state.events,
            SystemEvent::AgentHistoryUpdated {
                agent_id: agent_id.to_string(),
                entry,
            },
        );
    }
}

/// True if a stored row is the sysprompt-changed notice; compares
/// deserialized text (not raw JSON) so serialization quirks can't break dedup.
fn history_message_is_sysprompt_notice(message_json: &str) -> bool {
    use genai::chat::ContentPart;
    let Ok(msg) = serde_json::from_str::<ChatMessage>(message_json) else {
        return false;
    };
    msg.content
        .parts()
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .any(|t| t == SYSTEM_PROMPT_CHANGED_NOTICE)
}

async fn get_tier_models(State(state): State<AppState>) -> Response {
    let snap = state.tiers.read().expect("tiers RwLock poisoned").clone();
    Json(serde_json::json!({
        "cheap": snap.cheap_alias,
        "normal": snap.normal_alias,
        "powerful": snap.powerful_alias,
        "default_tier": snap.default_tier,
        "efforts": snap.efforts,
    }))
    .into_response()
}

/// Distinguishes an absent key (`None`) from an explicit `null` (`Some(None)`).
fn explicit<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    serde::Deserialize::deserialize(d).map(Some)
}

#[derive(serde::Deserialize, Default)]
struct PostTierEfforts {
    #[serde(default, deserialize_with = "explicit")]
    cheap: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit")]
    normal: Option<Option<String>>,
    #[serde(default, deserialize_with = "explicit")]
    powerful: Option<Option<String>>,
}

impl PostTierEfforts {
    fn get(&self, tier: &str) -> Option<&Option<String>> {
        match tier {
            "cheap" => self.cheap.as_ref(),
            "normal" => self.normal.as_ref(),
            _ => self.powerful.as_ref(),
        }
    }
}

#[derive(serde::Deserialize)]
struct PostTierModelsRequest {
    #[serde(default)]
    cheap: Option<String>,
    #[serde(default)]
    normal: Option<String>,
    #[serde(default)]
    powerful: Option<String>,
    #[serde(default)]
    default_tier: Option<String>,
    #[serde(default)]
    efforts: Option<PostTierEfforts>,
}

impl PostTierModelsRequest {
    fn model(&self, tier: &str) -> Option<&str> {
        match tier {
            "cheap" => self.cheap.as_deref(),
            "normal" => self.normal.as_deref(),
            _ => self.powerful.as_deref(),
        }
    }
}

fn unsupported_effort(tier: &str, model: &str, effort: Option<&str>, levels: &[&str]) -> Response {
    let offered = if levels.is_empty() {
        "none (not adjustable; send null)".to_string()
    } else {
        levels.join(", ")
    };
    error_response(
        StatusCode::BAD_REQUEST,
        "unsupported_effort",
        &format!(
            "Tier `{}` effort `{}` is not supported by model `{}`; supported: {}.",
            tier,
            effort.unwrap_or("null"),
            model,
            offered,
        ),
    )
}

/// Sparse, atomic tier update: every field is validated before anything is
/// written, then models, efforts and default tier persist in one transaction.
async fn post_tier_models(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(mut body): Json<PostTierModelsRequest>,
) -> Response {
    let efforts = body.efforts.take().unwrap_or_default();
    let any_effort = db::TIER_KEYS
        .iter()
        .any(|(tier, _, _)| efforts.get(tier).is_some());
    let any_model = db::TIER_KEYS
        .iter()
        .any(|(tier, _, _)| body.model(tier).is_some());
    if !any_model && !any_effort && body.default_tier.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_body",
            "Provide at least one of `cheap`, `normal`, `powerful`, `default_tier`, `efforts`.",
        );
    }

    for (tier, _, _) in db::TIER_KEYS {
        if let Some(value) = body.model(tier) {
            if !state.is_valid_model_value(value) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "unknown_model",
                    &format!(
                        "Tier `{}` value `{}` {}. Configure it under `[models.*]` first or pick a built-in.",
                        tier,
                        value,
                        crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
                    ),
                );
            }
        }
    }
    if let Some(t) = body.default_tier.as_deref() {
        if !matches!(t, "cheap" | "normal" | "powerful") {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_tier",
                "`default_tier` must be one of: cheap, normal, powerful.",
            );
        }
    }
    for (tier, _, _) in db::TIER_KEYS {
        if let Some(Some(e)) = efforts.get(tier) {
            if !crate::config::is_valid_reasoning_effort(e) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_reasoning_effort",
                    &format!(
                        "`efforts.{}` must be one of: off, low, medium, high, xhigh, max, or null.",
                        tier
                    ),
                );
            }
        }
    }

    let before = state.tiers.read().expect("tiers RwLock poisoned").clone();
    let discovered = state
        .discovered_models
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();

    let mut writes: Vec<(&str, String)> = Vec::new();
    for (tier, model_key, effort_key) in db::TIER_KEYS {
        let current_alias = match tier {
            "cheap" => &before.cheap_alias,
            "normal" => &before.normal_alias,
            _ => &before.powerful_alias,
        };
        let alias = body.model(tier).unwrap_or(current_alias);
        let resolved = state.config.resolve_model(alias);
        let levels = crate::config::model_reasoning_efforts(&resolved, &discovered);
        let current_effort = before.efforts.get(tier).cloned().flatten();
        let effort = match efforts.get(tier) {
            Some(requested) => {
                let ok = match requested.as_deref() {
                    Some(e) => levels.contains(&e),
                    None => levels.is_empty(),
                };
                if !ok {
                    return unsupported_effort(tier, alias, requested.as_deref(), levels);
                }
                Some(requested.clone())
            }
            // A model change keeps the stored effort only where the new model
            // supports it; otherwise the middle rule picks one.
            None if body.model(tier).is_some() => Some(crate::config::normalize_tier_effort(
                levels,
                current_effort.as_deref(),
            )),
            None => None,
        };
        if let Some(value) = body.model(tier) {
            writes.push((model_key, value.to_string()));
        }
        if let Some(effort) = effort {
            writes.push((effort_key, effort.unwrap_or_default()));
        }
    }
    if let Some(t) = body.default_tier.as_deref() {
        writes.push((db::TIER_KEY_DEFAULT, t.to_string()));
    }

    let pairs: Vec<(&str, &str)> = writes.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if let Err(e) = db::set_settings_atomic(&state.pool, &pairs).await {
        return db_error(e);
    }
    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    let after = state.tiers.read().expect("tiers RwLock poisoned").clone();
    for (tier, _, _) in db::TIER_KEYS {
        let alias = |t: &crate::config::ResolvedTiers| match tier {
            "cheap" => t.cheap_alias.clone(),
            "normal" => t.normal_alias.clone(),
            _ => t.powerful_alias.clone(),
        };
        let effort = after.efforts.get(tier).cloned().flatten();
        // Explicitly posted tiers always emit.
        let posted = body.model(tier).is_some() || efforts.get(tier).is_some();
        let changed = alias(&before) != alias(&after)
            || before.efforts.get(tier).cloned().flatten() != effort;
        if !posted && !changed {
            continue;
        }
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: tier.to_string(),
                model: Some(alias(&after)),
                effort,
                set_by_user_id: user.id.clone(),
            },
        );
    }
    if before.default_tier != after.default_tier {
        events::emit(
            &state.events,
            SystemEvent::SettingsDefaultTierUpdated {
                tier: after.default_tier,
                set_by_user_id: user.id.clone(),
            },
        );
    }
    emit_legacy_effort_if_changed(&state, &before.reasoning_effort, &user.id);

    StatusCode::NO_CONTENT.into_response()
}

/// Effort displays refresh on `settings.reasoning_effort_updated`; emit it
/// whenever another route moves the default-tier effort
/// (`GET /settings/reasoning-effort`).
pub(super) fn emit_legacy_effort_if_changed(state: &AppState, before: &str, user_id: &str) {
    let after = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .reasoning_effort
        .clone();
    if after == before {
        return;
    }
    events::emit(
        &state.events,
        SystemEvent::SettingsReasoningEffortUpdated {
            value: if after.is_empty() {
                "off".into()
            } else {
                after
            },
            set_by_user_id: user_id.to_string(),
        },
    );
}

async fn delete_tier_model(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(tier): Path<String>,
) -> Response {
    let key = match tier.as_str() {
        "cheap" => db::TIER_KEY_CHEAP,
        "normal" => db::TIER_KEY_NORMAL,
        "powerful" => db::TIER_KEY_POWERFUL,
        _ => {
            return error_response(
                StatusCode::NOT_FOUND,
                "unknown_tier",
                "Tier must be one of: cheap, normal, powerful.",
            )
        }
    };

    let before_effort = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .reasoning_effort
        .clone();
    if let Err(e) = db::delete_setting(&state.pool, key).await {
        return db_error(e);
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    let effort = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .efforts
        .get(&tier)
        .cloned()
        .flatten();
    events::emit(
        &state.events,
        SystemEvent::SettingsTierModelsUpdated {
            tier,
            model: None,
            effort,
            set_by_user_id: user.id.clone(),
        },
    );
    emit_legacy_effort_if_changed(&state, &before_effort, &user.id);

    StatusCode::NO_CONTENT.into_response()
}

async fn get_default_tier(State(state): State<AppState>) -> Response {
    let snap = state.tiers.read().expect("tiers RwLock poisoned").clone();
    Json(serde_json::json!({ "tier": snap.default_tier })).into_response()
}

#[derive(serde::Deserialize)]
struct PostDefaultTierRequest {
    tier: String,
}

async fn post_default_tier(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostDefaultTierRequest>,
) -> Response {
    if !matches!(body.tier.as_str(), "cheap" | "normal" | "powerful") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_tier",
            "`tier` must be one of: cheap, normal, powerful.",
        );
    }

    let before_effort = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .reasoning_effort
        .clone();
    if let Err(e) = db::set_setting(&state.pool, db::TIER_KEY_DEFAULT, &body.tier).await {
        return db_error(e);
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    events::emit(
        &state.events,
        SystemEvent::SettingsDefaultTierUpdated {
            tier: body.tier,
            set_by_user_id: user.id.clone(),
        },
    );
    emit_legacy_effort_if_changed(&state, &before_effort, &user.id);

    StatusCode::NO_CONTENT.into_response()
}

/// The default tier's effort; a non-adjustable default tier model reads as
/// `"off"` so the value is always a string.
async fn get_reasoning_effort(State(state): State<AppState>) -> Response {
    let snap = state.tiers.read().expect("tiers RwLock poisoned").clone();
    let value = if snap.reasoning_effort.is_empty() {
        "off".to_string()
    } else {
        snap.reasoning_effort
    };
    Json(serde_json::json!({ "value": value })).into_response()
}

#[derive(serde::Deserialize)]
struct PostReasoningEffortRequest {
    value: String,
}

/// Writes the default tier's effort, validated against the
/// default tier's model like `POST /settings/tier-models`.
async fn post_reasoning_effort(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostReasoningEffortRequest>,
) -> Response {
    if !crate::config::is_valid_reasoning_effort(&body.value) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_reasoning_effort",
            "`value` must be one of: off, low, medium, high, xhigh, max.",
        );
    }

    let snap = state.tiers.read().expect("tiers RwLock poisoned").clone();
    let levels = {
        let discovered = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        crate::config::model_reasoning_efforts(&snap.default_model, &discovered)
    };
    if !levels.contains(&body.value.as_str()) {
        return unsupported_effort(
            &snap.default_tier,
            &snap.default_model,
            Some(&body.value),
            levels,
        );
    }
    let Some(effort_key) = db::TIER_KEYS
        .iter()
        .find(|(tier, _, _)| *tier == snap.default_tier)
        .map(|(_, _, key)| *key)
    else {
        return db_error(sqlx::Error::Protocol("invalid default tier".into()));
    };

    if let Err(e) = db::set_settings_atomic(&state.pool, &[(effort_key, &body.value)]).await {
        return db_error(e);
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    if snap.reasoning_effort != body.value {
        let alias = match snap.default_tier.as_str() {
            "cheap" => snap.cheap_alias.clone(),
            "normal" => snap.normal_alias.clone(),
            _ => snap.powerful_alias.clone(),
        };
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: snap.default_tier.clone(),
                model: Some(alias),
                effort: Some(body.value.clone()),
                set_by_user_id: user.id.clone(),
            },
        );
    }
    events::emit(
        &state.events,
        SystemEvent::SettingsReasoningEffortUpdated {
            value: body.value,
            set_by_user_id: user.id.clone(),
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

async fn get_dispatcher_cap(State(state): State<AppState>) -> Response {
    Json(serde_json::json!({
        "value": state.dispatcher_cap.load(std::sync::atomic::Ordering::Relaxed),
        "config_default": state.config.dispatcher.max_concurrent,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct PostDispatcherCapRequest {
    value: usize,
}

async fn post_dispatcher_cap(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostDispatcherCapRequest>,
) -> Response {
    if body.value == 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_cap",
            "`value` must be at least 1 (use /dispatcher/pause to halt dispatch).",
        );
    }

    if let Err(e) =
        db::set_setting(&state.pool, db::DISPATCHER_CAP_KEY, &body.value.to_string()).await
    {
        return db_error(e);
    }
    state
        .dispatcher_cap
        .store(body.value, std::sync::atomic::Ordering::Relaxed);

    events::emit(
        &state.events,
        SystemEvent::SettingsDispatcherCapUpdated {
            value: body.value,
            set_by_user_id: user.id,
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

/// Reverts to the `saturn.toml [dispatcher]` value; idempotent. A boot-flag
/// override is not restored — the flag lives only in the launch args.
async fn delete_dispatcher_cap(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(e) = db::delete_setting(&state.pool, db::DISPATCHER_CAP_KEY).await {
        return db_error(e);
    }
    let value = state.config.dispatcher.max_concurrent;
    state
        .dispatcher_cap
        .store(value, std::sync::atomic::Ordering::Relaxed);

    events::emit(
        &state.events,
        SystemEvent::SettingsDispatcherCapUpdated {
            value,
            set_by_user_id: user.id,
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

async fn get_model_context(State(state): State<AppState>) -> Response {
    let overrides = state
        .model_context
        .read()
        .expect("model_context RwLock poisoned")
        .clone();
    // Per-model blank-field defaults: what dispatch applies to each field left
    // blank, given the key's other saved fields — its own override, per field
    // over the other spelling's, over the seeded window. UI placeholders.
    let discovered: serde_json::Map<String, serde_json::Value> = {
        let guard = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let models = state
            .models_overrides
            .read()
            .unwrap_or_else(|p| p.into_inner());
        // Builtins key under their undated genai name even when the live id
        // is a dated snapshot — clients look defaults up by the canonical key.
        let names = guard
            .iter()
            .map(|m| m.id.as_str())
            .chain(crate::config::BUILTIN_MODELS.iter().map(|b| b.genai_name))
            .chain(
                models
                    .iter()
                    .filter(|(_, entry)| !entry.retired)
                    .map(|(name, _)| name.as_str()),
            );
        let mut map = serde_json::Map::new();
        for name in names {
            if map.contains_key(name) {
                continue;
            }
            let (own, inherited) = crate::config::both_spellings(&overrides, name);
            let seeded = crate::model_discovery::seeded_context_window(&guard, name);
            let reported = crate::model_discovery::seeded_max_output_tokens(&guard, name);
            if inherited.is_none() && seeded.is_none() && reported.is_none() {
                continue;
            }
            let own = own.cloned().unwrap_or_default();
            let inherited = inherited.cloned().unwrap_or_default();
            let blank = |clear: fn(&mut crate::config::ModelContextOverride)| {
                let mut ovr = own.clone();
                clear(&mut ovr);
                crate::config::effective_context_config(
                    name,
                    &state.config.context,
                    Some(&ovr.or(&inherited)),
                    seeded,
                )
            };
            let output_context = blank(|o| o.max_output_tokens = None);
            let blank_output = crate::executor::output_reservation(
                &crate::executor::OutputLimits {
                    model: name,
                    context: &output_context,
                    reported,
                    user: inherited.max_output_tokens,
                    effort: "off",
                    codex: crate::executor::routes_to_codex(&models, name),
                },
                crate::executor::OutputPurpose::Turn,
                crate::executor::TURN_MAX_OUTPUT_TOKENS,
            );
            map.insert(
                name.to_string(),
                serde_json::json!({
                    "max_tokens": blank(|o| o.max_tokens = None).max_tokens,
                    "compact_threshold": blank(|o| o.compact_threshold = None).compact_threshold,
                    "compact_tail_tokens": blank(|o| o.retain_percent = None).compact_tail_tokens,
                    "max_output_tokens": blank_output,
                }),
            );
        }
        map
    };
    Json(serde_json::json!({
        "overrides": overrides,
        "global": {
            "max_tokens": state.config.context.max_tokens,
            "compact_threshold": state.config.context.compact_threshold,
            "compact_tail_tokens": state.config.context.compact_tail_tokens,
        },
        "discovered": discovered,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct PostModelContextRequest {
    model: String,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    compact_threshold: Option<usize>,
    // u64 (not u8) so 91–255+ get the documented 400, not a serde reject.
    #[serde(default)]
    retain_percent: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
}

async fn post_model_context(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostModelContextRequest>,
) -> Response {
    // Looser than a pin: a context override is inert metadata keyed by model
    // string, never itself a dispatch, so it may be set ahead of the model.
    if !state.is_valid_model_value(&body.model) && !body.model.contains("::") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unknown_model",
            &format!(
                "Model `{}` {}. Configure it under `[models.*]` first or pick a built-in.",
                body.model,
                crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
            ),
        );
    }

    let retain_percent = match body.retain_percent {
        Some(p) => match u8::try_from(p) {
            Ok(p) if crate::config::RETAIN_PERCENT_RANGE.contains(&p) => Some(p),
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_retain_percent",
                    "`retain_percent` must be between 1 and 90.",
                );
            }
        },
        None => None,
    };
    let max_output_tokens = match body.max_output_tokens {
        Some(n) => match u32::try_from(n) {
            Ok(n) if (1..=crate::config::MAX_OUTPUT_TOKENS_OVERRIDE).contains(&n) => Some(n),
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_max_output_tokens",
                    "`max_output_tokens` must be between 1 and 1000000.",
                );
            }
        },
        None => None,
    };
    let ovr = crate::config::ModelContextOverride {
        max_tokens: body.max_tokens,
        compact_threshold: body.compact_threshold,
        retain_percent,
        max_output_tokens,
    };
    if ovr.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_override",
            "Provide at least one of `max_tokens`, `compact_threshold`, `retain_percent`, `max_output_tokens` (DELETE removes an override).",
        );
    }
    if matches!(ovr.max_tokens, Some(v) if v < crate::config::MIN_CONTEXT_TOKENS) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_max_tokens",
            "`max_tokens` must be at least 1000.",
        );
    }
    if matches!(ovr.compact_threshold, Some(v) if v < crate::config::MIN_CONTEXT_TOKENS) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_compact_threshold",
            "`compact_threshold` must be at least 1000.",
        );
    }
    // Canonical key: an alias and its concrete target share one override.
    let canonical = state.config.resolve_model(&body.model);

    let _write_guard = state.model_context_write.lock().await;
    let mut overrides = match db::get_model_context_overrides_strict(&state.pool).await {
        Ok(map) => map,
        Err(e) => return db_error(e),
    };

    // POST replaces the override, so a threshold-only body must pair with the
    // same max dispatch resolves: the body's, else the other spelling's
    // override, else the model's seeded window, else global — or the stored
    // value is silently clamped at dispatch while GET reports it verbatim.
    let (seeded_max, reported_output) = {
        let guard = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        (
            crate::model_discovery::seeded_context_window(&guard, &canonical),
            crate::model_discovery::seeded_max_output_tokens(&guard, &canonical),
        )
    };
    let effective_max = {
        let inherited_max = crate::config::both_spellings(&overrides, &canonical)
            .1
            .and_then(|o| o.max_tokens);
        ovr.max_tokens
            .or(inherited_max)
            .or(seeded_max)
            .unwrap_or(state.config.context.max_tokens)
    };
    if matches!(ovr.compact_threshold, Some(threshold) if threshold >= effective_max) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "contradictory_override",
            "`compact_threshold` must be less than `max_tokens` (the override's, else the model's other spelling's, else the discovered window, else the global default).",
        );
    }
    if let (Some(out), Some(reported)) = (ovr.max_output_tokens, reported_output) {
        if out > reported {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_max_output_tokens",
                &format!(
                    "`max_output_tokens` exceeds the model's reported output limit ({reported})."
                ),
            );
        }
    }
    // Dispatch clamps output to threshold headroom; reject, don't clamp.
    let headroom = {
        let inherited = crate::config::both_spellings(&overrides, &canonical)
            .1
            .cloned();
        let context = crate::config::effective_context_config(
            &canonical,
            &state.config.context,
            Some(&ovr.or(&inherited.unwrap_or_default())),
            seeded_max,
        );
        // Dispatch never sends less than the floor, so the floor always fits.
        context
            .max_tokens
            .saturating_sub(context.compact_threshold)
            .max(crate::executor::MIN_OUTPUT_TOKENS as usize)
    };
    if matches!(ovr.max_output_tokens, Some(out) if out as usize > headroom) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "contradictory_override",
            &format!("`max_output_tokens` must be at most the window above the compaction threshold ({headroom}; `max_tokens` − `compact_threshold`, resolved as for dispatch)."),
        );
    }

    overrides.insert(canonical.clone(), ovr.clone());
    if let Err(e) = db::set_model_context_overrides(&state.pool, &overrides).await {
        return db_error(e);
    }
    swap_model_context(&state, overrides);

    events::emit(
        &state.events,
        SystemEvent::SettingsModelContextUpdated {
            model: canonical,
            override_config: Some(ovr),
            set_by_user_id: user.id.clone(),
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

async fn delete_model_context(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(model): Path<String>,
) -> Response {
    let canonical = state.config.resolve_model(&model);

    let _write_guard = state.model_context_write.lock().await;
    let mut overrides = match db::get_model_context_overrides_strict(&state.pool).await {
        Ok(map) => map,
        Err(e) => return db_error(e),
    };
    if overrides.remove(&canonical).is_none() {
        return error_response(
            StatusCode::NOT_FOUND,
            "no_override",
            "No context override stored for this model.",
        );
    }
    if let Err(e) = db::set_model_context_overrides(&state.pool, &overrides).await {
        return db_error(e);
    }
    swap_model_context(&state, overrides);

    events::emit(
        &state.events,
        SystemEvent::SettingsModelContextUpdated {
            model: canonical,
            override_config: None,
            set_by_user_id: user.id.clone(),
        },
    );

    StatusCode::NO_CONTENT.into_response()
}

/// Swaps the freshly-persisted override map into `AppState.model_context`
/// so the dispatcher sees it on the very next turn.
fn swap_model_context(state: &AppState, overrides: crate::config::ModelContextOverrides) {
    let mut guard = state
        .model_context
        .write()
        .expect("model_context RwLock poisoned");
    *guard = overrides;
}

/// Reloads tiers from DB and swaps into `AppState.tiers` under the write lock.
async fn reload_and_swap_tiers(state: &AppState) -> Result<(), sqlx::Error> {
    // Snapshot: get_tier_settings awaits, so the guard can't be held across it.
    let discovered = state
        .discovered_models
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let custom = state
        .models_overrides
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let new_tiers = db::get_tier_settings(&state.pool, &state.config, &discovered, &custom).await?;
    let mut guard = state.tiers.write().expect("tiers RwLock poisoned");
    *guard = new_tiers;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ScoutModelRequest;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn scout_model_request_preserves_explicit_null_or_model(model in any::<Option<String>>()) {
            let request: ScoutModelRequest = serde_json::from_value(serde_json::json!({"model": model})).unwrap();
            prop_assert_eq!(request.model, model);
        }
    }
}
