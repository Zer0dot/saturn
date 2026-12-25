//! Settings API: system-prompt addendum, per-tier model aliases, default
//! tier, reasoning effort. Tier writes persist to `settings` and re-load
//! `AppState.tiers` so the dispatcher sees the new resolution next turn.

use super::auth::CurrentUser;
use super::{read, write, ApiError, AppState};
use crate::config::{ModelContextOverride, ResolvedTiers};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::scout;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, put};
use axum::Json;
use genai::chat::ChatMessage;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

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
        .route("/settings/scouts/{kind}", put(put_scout_interval))
        .route("/settings/scouts/{kind}/model", put(put_scout_model))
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

async fn get_scout_settings(
    State(state): State<AppState>,
) -> Result<Json<ScoutSettings>, ApiError> {
    let (intervals, skill_scout_model, tool_scout_model, approval_scout_model) = tokio::try_join!(
        scout::intervals(&state.pool, &state.config.skills, &state.config.tools),
        db::get_setting(&state.pool, "skill_scout_model"),
        db::get_setting(&state.pool, "tool_scout_model"),
        db::approval_scout_model(&state.pool),
    )?;
    Ok(Json(ScoutSettings {
        intervals,
        skill_scout_model,
        tool_scout_model,
        approval_scout_model,
    }))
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
) -> Result<StatusCode, ApiError> {
    let key = match kind.as_str() {
        "skill" => "skill_scout_model",
        "tool" => "tool_scout_model",
        "approval" => db::APPROVAL_SCOUT_MODEL_KEY,
        _ => {
            return Err(ApiError::bad_request(
                "invalid_scout",
                "Expected skill, tool or approval.",
            ))
        }
    };
    let approval = key == db::APPROVAL_SCOUT_MODEL_KEY;
    match body.model.as_deref() {
        Some("cheap") if approval => db::delete_setting(&state.pool, key).await?,
        None if approval => db::set_setting(&state.pool, key, "@chat").await?,
        Some(model) if state.is_valid_scout_model(model) => {
            db::set_setting(&state.pool, key, model).await?
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "unknown_model",
                "Expected a model, tier or null.",
            ))
        }
        None => db::delete_setting(&state.pool, key).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct ScoutInterval {
    turns: u32,
}

async fn put_scout_interval(
    State(state): State<AppState>,
    Path(kind): Path<scout::ScoutKind>,
    Json(interval): Json<ScoutInterval>,
) -> Result<StatusCode, ApiError> {
    scout::set_interval(&state.pool, kind, interval.turns).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Shared so the append and the dedup check cannot drift.
const SYSTEM_PROMPT_CHANGED_NOTICE: &str =
    "Your instructions were updated — re-read your system prompt and follow it.";

async fn get_system_prompt(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let value = db::get_setting(&state.pool, "system_prompt_addendum").await?;
    Ok(Json(json!({ "value": value })))
}

#[derive(serde::Deserialize)]
struct SetSystemPrompt {
    value: String,
}

async fn put_system_prompt(
    State(state): State<AppState>,
    Json(body): Json<SetSystemPrompt>,
) -> Result<Json<Value>, ApiError> {
    let previous = db::get_setting(&state.pool, "system_prompt_addendum")
        .await?
        .unwrap_or_default();
    db::set_setting(&state.pool, "system_prompt_addendum", &body.value).await?;
    if previous != body.value {
        // Forks are one-shot; a notice row would pollute history on promotion.
        for agent in db::list_agents(&state.pool, None, false).await? {
            if agent.ephemeral_parent_id.is_none() {
                post_system_prompt_changed_notice(&state, &agent.id).await;
            }
        }
    }
    Ok(Json(json!({ "ok": true })))
}

/// Appends a passive `system` history notice (no inbox message, so the agent
/// is not made dispatch-ready). Errors are logged, not propagated.
pub(crate) async fn post_system_prompt_changed_notice(state: &AppState, agent_id: &str) {
    // Skip only when the latest row is this notice; other system rows still append.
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
    state.events.emit_history(agent_id, &msg, "system", &row);
}

/// Compares deserialized text, not raw JSON, so serialization quirks can't
/// break dedup.
fn history_message_is_sysprompt_notice(message_json: &str) -> bool {
    use genai::chat::ContentPart;
    let Ok(msg) = serde_json::from_str::<ChatMessage>(message_json) else {
        return false;
    };
    msg.content
        .parts()
        .iter()
        .any(|part| matches!(part, ContentPart::Text(t) if t == SYSTEM_PROMPT_CHANGED_NOTICE))
}

/// The `db::TIER_KEYS` row of a tier name.
pub(super) fn tier_keys(tier: &str) -> Option<(&'static str, &'static str, &'static str)> {
    db::TIER_KEYS.into_iter().find(|(name, _, _)| *name == tier)
}

/// The user-facing alias a tier names; unknown tiers read as `powerful`.
pub(super) fn tier_alias<'a>(tiers: &'a ResolvedTiers, tier: &str) -> &'a str {
    match tier {
        "cheap" => &tiers.cheap_alias,
        "normal" => &tiers.normal_alias,
        _ => &tiers.powerful_alias,
    }
}

async fn get_tier_models(State(state): State<AppState>) -> Json<Value> {
    let snap = read(&state.tiers).clone();
    Json(json!({
        "cheap": snap.cheap_alias,
        "normal": snap.normal_alias,
        "powerful": snap.powerful_alias,
        "default_tier": snap.default_tier,
        "efforts": snap.efforts,
    }))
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
    cheap: Option<String>,
    normal: Option<String>,
    powerful: Option<String>,
    default_tier: Option<String>,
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

fn unsupported_effort(tier: &str, model: &str, effort: Option<&str>, levels: &[&str]) -> ApiError {
    let offered = if levels.is_empty() {
        "none (not adjustable; send null)".to_string()
    } else {
        levels.join(", ")
    };
    ApiError::bad_request(
        "unsupported_effort",
        format!(
            "Tier `{}` effort `{}` is not supported by model `{}`; supported: {}.",
            tier,
            effort.unwrap_or("null"),
            model,
            offered,
        ),
    )
}

fn validate_tier_update(
    state: &AppState,
    body: &PostTierModelsRequest,
    efforts: &PostTierEfforts,
) -> Result<(), ApiError> {
    for (tier, _, _) in db::TIER_KEYS {
        if let Some(value) = body.model(tier).filter(|v| !state.is_valid_model_value(v)) {
            return Err(ApiError::bad_request(
                "unknown_model",
                format!(
                    "Tier `{}` value `{}` {}. Configure it under `[models.*]` first or pick a built-in.",
                    tier,
                    value,
                    crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
                ),
            ));
        }
    }
    if matches!(&body.default_tier, Some(t) if tier_keys(t).is_none()) {
        return Err(ApiError::bad_request(
            "invalid_tier",
            "`default_tier` must be one of: cheap, normal, powerful.",
        ));
    }
    for (tier, _, _) in db::TIER_KEYS {
        if matches!(efforts.get(tier), Some(Some(e)) if !crate::config::is_valid_reasoning_effort(e))
        {
            return Err(ApiError::bad_request(
                "invalid_reasoning_effort",
                format!(
                    "`efforts.{}` must be one of: off, low, medium, high, xhigh, max, or null.",
                    tier
                ),
            ));
        }
    }
    Ok(())
}

/// Sparse, atomic tier update: every field is validated before anything is
/// written, then models, efforts and default tier persist in one transaction.
async fn post_tier_models(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(mut body): Json<PostTierModelsRequest>,
) -> Result<StatusCode, ApiError> {
    let efforts = body.efforts.take().unwrap_or_default();
    let posted = |tier: &str| body.model(tier).is_some() || efforts.get(tier).is_some();
    if !db::TIER_KEYS.iter().any(|(tier, _, _)| posted(tier)) && body.default_tier.is_none() {
        return Err(ApiError::bad_request(
            "empty_body",
            "Provide at least one of `cheap`, `normal`, `powerful`, `default_tier`, `efforts`.",
        ));
    }
    // A heal could persist a pick made before this write.
    let _no_heal = state.last_heal.lock().await;
    validate_tier_update(&state, &body, &efforts)?;

    let before = read(&state.tiers).clone();
    let mut writes: Vec<(&str, String)> = Vec::new();
    {
        let discovered = read(&state.discovered_models);
        for (tier, model_key, effort_key) in db::TIER_KEYS {
            let alias = body.model(tier).unwrap_or(tier_alias(&before, tier));
            let levels = crate::config::model_reasoning_efforts(
                &state.config.resolve_model(alias),
                &discovered,
            );
            let effort = match efforts.get(tier) {
                Some(requested) => {
                    let ok = match requested.as_deref() {
                        Some(e) => levels.contains(&e),
                        None => levels.is_empty(),
                    };
                    if !ok {
                        return Err(unsupported_effort(
                            tier,
                            alias,
                            requested.as_deref(),
                            levels,
                        ));
                    }
                    Some(requested.clone())
                }
                // A model change keeps the stored effort only where the new model
                // supports it; otherwise the middle rule picks one.
                None if body.model(tier).is_some() => Some(crate::config::normalize_tier_effort(
                    levels,
                    before.efforts.get(tier).cloned().flatten().as_deref(),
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
    }
    if let Some(t) = body.default_tier.as_deref() {
        writes.push((db::TIER_KEY_DEFAULT, t.to_string()));
    }

    let pairs: Vec<(&str, &str)> = writes.iter().map(|(k, v)| (*k, v.as_str())).collect();
    db::set_settings_atomic(&state.pool, &pairs).await?;
    reload_and_swap_tiers(&state).await?;

    let after = read(&state.tiers).clone();
    for (tier, _, _) in db::TIER_KEYS {
        let effort = after.efforts.get(tier).cloned().flatten();
        let changed = tier_alias(&before, tier) != tier_alias(&after, tier)
            || before.efforts.get(tier).cloned().flatten() != effort;
        // Explicitly posted tiers always emit.
        if posted(tier) || changed {
            events::emit(
                &state.events,
                SystemEvent::SettingsTierModelsUpdated {
                    tier: tier.to_string(),
                    model: Some(tier_alias(&after, tier).to_string()),
                    effort,
                    provider_name: None,
                    from_sign_in: false,
                    set_by_user_id: user.id.clone(),
                },
            );
        }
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
    Ok(StatusCode::NO_CONTENT)
}

/// Effort displays refresh on `settings.reasoning_effort_updated`; emit it
/// whenever another route moves the default-tier effort.
pub(super) fn emit_legacy_effort_if_changed(state: &AppState, before: &str, user_id: &str) {
    let after = read(&state.tiers).reasoning_effort.clone();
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
) -> Result<StatusCode, ApiError> {
    let Some((_, key, _)) = tier_keys(&tier) else {
        return Err(ApiError::not_found(
            "unknown_tier",
            "Tier must be one of: cheap, normal, powerful.",
        ));
    };
    let _no_heal = state.last_heal.lock().await;
    let before_effort = read(&state.tiers).reasoning_effort.clone();
    db::delete_setting(&state.pool, key).await?;
    reload_and_swap_tiers(&state).await?;

    let effort = read(&state.tiers).efforts.get(&tier).cloned().flatten();
    events::emit(
        &state.events,
        SystemEvent::SettingsTierModelsUpdated {
            tier,
            model: None,
            effort,
            provider_name: None,
            from_sign_in: false,
            set_by_user_id: user.id.clone(),
        },
    );
    emit_legacy_effort_if_changed(&state, &before_effort, &user.id);
    Ok(StatusCode::NO_CONTENT)
}

async fn get_default_tier(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "tier": read(&state.tiers).default_tier }))
}

#[derive(serde::Deserialize)]
struct PostDefaultTierRequest {
    tier: String,
}

async fn post_default_tier(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostDefaultTierRequest>,
) -> Result<StatusCode, ApiError> {
    if tier_keys(&body.tier).is_none() {
        return Err(ApiError::bad_request(
            "invalid_tier",
            "`tier` must be one of: cheap, normal, powerful.",
        ));
    }
    let _no_heal = state.last_heal.lock().await;
    let before_effort = read(&state.tiers).reasoning_effort.clone();
    db::set_setting(&state.pool, db::TIER_KEY_DEFAULT, &body.tier).await?;
    reload_and_swap_tiers(&state).await?;
    events::emit(
        &state.events,
        SystemEvent::SettingsDefaultTierUpdated {
            tier: body.tier,
            set_by_user_id: user.id.clone(),
        },
    );
    emit_legacy_effort_if_changed(&state, &before_effort, &user.id);
    Ok(StatusCode::NO_CONTENT)
}

/// The default tier's effort; a non-adjustable default tier model reads as
/// `"off"` so the value is always a string.
async fn get_reasoning_effort(State(state): State<AppState>) -> Json<Value> {
    let effort = read(&state.tiers).reasoning_effort.clone();
    let value = if effort.is_empty() {
        "off".to_string()
    } else {
        effort
    };
    Json(json!({ "value": value }))
}

#[derive(serde::Deserialize)]
struct PostReasoningEffortRequest {
    value: String,
}

/// Writes the default tier's effort, validated against the default tier's
/// model like `POST /settings/tier-models`.
async fn post_reasoning_effort(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostReasoningEffortRequest>,
) -> Result<StatusCode, ApiError> {
    if !crate::config::is_valid_reasoning_effort(&body.value) {
        return Err(ApiError::bad_request(
            "invalid_reasoning_effort",
            "`value` must be one of: off, low, medium, high, xhigh, max.",
        ));
    }
    let _no_heal = state.last_heal.lock().await;
    let snap = read(&state.tiers).clone();
    let levels = crate::config::model_reasoning_efforts(
        &snap.default_model,
        &read(&state.discovered_models),
    );
    if !levels.contains(&body.value.as_str()) {
        return Err(unsupported_effort(
            &snap.default_tier,
            &snap.default_model,
            Some(&body.value),
            levels,
        ));
    }
    let Some((_, _, effort_key)) = tier_keys(&snap.default_tier) else {
        return Err(sqlx::Error::Protocol("invalid default tier".into()).into());
    };
    db::set_settings_atomic(&state.pool, &[(effort_key, &body.value)]).await?;
    reload_and_swap_tiers(&state).await?;

    if snap.reasoning_effort != body.value {
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: snap.default_tier.clone(),
                model: Some(tier_alias(&snap, &snap.default_tier).to_string()),
                effort: Some(body.value.clone()),
                provider_name: None,
                from_sign_in: false,
                set_by_user_id: user.id.clone(),
            },
        );
    }
    events::emit(
        &state.events,
        SystemEvent::SettingsReasoningEffortUpdated {
            value: body.value,
            set_by_user_id: user.id,
        },
    );
    Ok(StatusCode::NO_CONTENT)
}

async fn get_dispatcher_cap(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "value": state.dispatcher_cap.load(Ordering::Relaxed),
        "config_default": state.config.dispatcher.max_concurrent,
    }))
}

#[derive(serde::Deserialize)]
struct PostDispatcherCapRequest {
    value: usize,
}

async fn post_dispatcher_cap(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostDispatcherCapRequest>,
) -> Result<StatusCode, ApiError> {
    if body.value == 0 {
        return Err(ApiError::bad_request(
            "invalid_cap",
            "`value` must be at least 1 (use /dispatcher/pause to halt dispatch).",
        ));
    }
    db::set_setting(&state.pool, db::DISPATCHER_CAP_KEY, &body.value.to_string()).await?;
    Ok(publish_dispatcher_cap(&state, body.value, user.id))
}

/// Reverts to the `saturn.toml [dispatcher]` value; idempotent. A boot-flag
/// override is not restored — the flag lives only in the launch args.
async fn delete_dispatcher_cap(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<StatusCode, ApiError> {
    db::delete_setting(&state.pool, db::DISPATCHER_CAP_KEY).await?;
    let value = state.config.dispatcher.max_concurrent;
    Ok(publish_dispatcher_cap(&state, value, user.id))
}

fn publish_dispatcher_cap(state: &AppState, value: usize, set_by_user_id: String) -> StatusCode {
    state.dispatcher_cap.store(value, Ordering::Relaxed);
    events::emit(
        &state.events,
        SystemEvent::SettingsDispatcherCapUpdated {
            value,
            set_by_user_id,
        },
    );
    StatusCode::NO_CONTENT
}

async fn get_model_context(State(state): State<AppState>) -> Json<Value> {
    let overrides = read(&state.model_context).clone();
    // Per-model blank-field defaults: what dispatch applies to each field left
    // blank given the key's other saved fields. UI placeholders.
    let discovered = {
        // Cloned: this guard and the models_overrides one are never held together.
        let known = read(&state.discovered_models).clone();
        let models = read(&state.models_overrides);
        // Builtins key under their undated genai name even when the live id
        // is a dated snapshot — clients look defaults up by the canonical key.
        let names = known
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
            let seeded = crate::model_discovery::seeded_context_window(&known, name);
            let reported = crate::model_discovery::seeded_max_output_tokens(&known, name);
            if inherited.is_none() && seeded.is_none() && reported.is_none() {
                continue;
            }
            let own = own.cloned().unwrap_or_default();
            let inherited = inherited.cloned().unwrap_or_default();
            let blank = |clear: fn(&mut ModelContextOverride)| {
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
                json!({
                    "max_tokens": blank(|o| o.max_tokens = None).max_tokens,
                    "compact_threshold": blank(|o| o.compact_threshold = None).compact_threshold,
                    "compact_tail_tokens": blank(|o| o.retain_percent = None).compact_tail_tokens,
                    "max_output_tokens": blank_output,
                }),
            );
        }
        map
    };
    Json(json!({
        "overrides": overrides,
        "global": {
            "max_tokens": state.config.context.max_tokens,
            "compact_threshold": state.config.context.compact_threshold,
            "compact_tail_tokens": state.config.context.compact_tail_tokens,
        },
        "discovered": discovered,
    }))
}

#[derive(serde::Deserialize)]
struct PostModelContextRequest {
    model: String,
    max_tokens: Option<usize>,
    compact_threshold: Option<usize>,
    // u64 (not u8) so 91–255+ get the documented 400, not a serde reject.
    retain_percent: Option<u64>,
    max_output_tokens: Option<u64>,
}

impl PostModelContextRequest {
    /// The posted override, checked for everything that needs no model lookup.
    fn context_override(&self) -> Result<ModelContextOverride, ApiError> {
        let retain_percent = match self.retain_percent.map(u8::try_from) {
            None => None,
            Some(Ok(p)) if crate::config::RETAIN_PERCENT_RANGE.contains(&p) => Some(p),
            Some(_) => {
                return Err(ApiError::bad_request(
                    "invalid_retain_percent",
                    "`retain_percent` must be between 1 and 90.",
                ))
            }
        };
        let max_output_tokens = match self.max_output_tokens.map(u32::try_from) {
            None => None,
            Some(Ok(n)) if (1..=crate::config::MAX_OUTPUT_TOKENS_OVERRIDE).contains(&n) => Some(n),
            Some(_) => {
                return Err(ApiError::bad_request(
                    "invalid_max_output_tokens",
                    "`max_output_tokens` must be between 1 and 1000000.",
                ))
            }
        };
        let ovr = ModelContextOverride {
            max_tokens: self.max_tokens,
            compact_threshold: self.compact_threshold,
            retain_percent,
            max_output_tokens,
        };
        if ovr.is_empty() {
            return Err(ApiError::bad_request(
                "empty_override",
                "Provide at least one of `max_tokens`, `compact_threshold`, `retain_percent`, `max_output_tokens` (DELETE removes an override).",
            ));
        }
        if matches!(ovr.max_tokens, Some(v) if v < crate::config::MIN_CONTEXT_TOKENS) {
            return Err(ApiError::bad_request(
                "invalid_max_tokens",
                "`max_tokens` must be at least 1000.",
            ));
        }
        if matches!(ovr.compact_threshold, Some(v) if v < crate::config::MIN_CONTEXT_TOKENS) {
            return Err(ApiError::bad_request(
                "invalid_compact_threshold",
                "`compact_threshold` must be at least 1000.",
            ));
        }
        Ok(ovr)
    }
}

async fn post_model_context(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostModelContextRequest>,
) -> Result<StatusCode, ApiError> {
    // Looser than a pin: a context override is inert metadata keyed by model
    // string, never itself a dispatch, so it may be set ahead of the model.
    if !state.is_valid_model_value(&body.model) && !body.model.contains("::") {
        return Err(ApiError::bad_request(
            "unknown_model",
            format!(
                "Model `{}` {}. Configure it under `[models.*]` first or pick a built-in.",
                body.model,
                crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
            ),
        ));
    }
    let ovr = body.context_override()?;
    // Canonical key: an alias and its concrete target share one override.
    let canonical = state.config.resolve_model(&body.model);

    let _write_guard = state.model_context_write.lock().await;
    let mut overrides = db::get_model_context_overrides_strict(&state.pool).await?;

    // POST replaces the override, so a threshold-only body must pair with the
    // max dispatch resolves, or dispatch silently clamps what GET reports.
    let (seeded_max, reported_output) = {
        let guard = read(&state.discovered_models);
        (
            crate::model_discovery::seeded_context_window(&guard, &canonical),
            crate::model_discovery::seeded_max_output_tokens(&guard, &canonical),
        )
    };
    let inherited = crate::config::both_spellings(&overrides, &canonical)
        .1
        .cloned()
        .unwrap_or_default();
    let effective_max = ovr
        .max_tokens
        .or(inherited.max_tokens)
        .or(seeded_max)
        .unwrap_or(state.config.context.max_tokens);
    if matches!(ovr.compact_threshold, Some(threshold) if threshold >= effective_max) {
        return Err(ApiError::bad_request(
            "contradictory_override",
            "`compact_threshold` must be less than `max_tokens` (the override's, else the model's other spelling's, else the discovered window, else the global default).",
        ));
    }
    if let (Some(out), Some(reported)) = (ovr.max_output_tokens, reported_output) {
        if out > reported {
            return Err(ApiError::bad_request(
                "invalid_max_output_tokens",
                format!(
                    "`max_output_tokens` exceeds the model's reported output limit ({reported})."
                ),
            ));
        }
    }
    // Dispatch clamps output to threshold headroom; reject, don't clamp.
    let context = crate::config::effective_context_config(
        &canonical,
        &state.config.context,
        Some(&ovr.or(&inherited)),
        seeded_max,
    );
    // Dispatch never sends less than the floor, so the floor always fits.
    let headroom = context
        .max_tokens
        .saturating_sub(context.compact_threshold)
        .max(crate::executor::MIN_OUTPUT_TOKENS as usize);
    if matches!(ovr.max_output_tokens, Some(out) if out as usize > headroom) {
        return Err(ApiError::bad_request(
            "contradictory_override",
            format!("`max_output_tokens` must be at most the window above the compaction threshold ({headroom}; `max_tokens` − `compact_threshold`, resolved as for dispatch)."),
        ));
    }

    overrides.insert(canonical.clone(), ovr.clone());
    store_model_context(&state, overrides, canonical, Some(ovr), user.id).await
}

async fn delete_model_context(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(model): Path<String>,
) -> Result<StatusCode, ApiError> {
    let canonical = state.config.resolve_model(&model);
    let _write_guard = state.model_context_write.lock().await;
    let mut overrides = db::get_model_context_overrides_strict(&state.pool).await?;
    if overrides.remove(&canonical).is_none() {
        return Err(ApiError::not_found(
            "no_override",
            "No context override stored for this model.",
        ));
    }
    store_model_context(&state, overrides, canonical, None, user.id).await
}

/// Persists the override map, swaps it live for the next turn, and emits.
/// Callers hold `model_context_write`.
async fn store_model_context(
    state: &AppState,
    overrides: crate::config::ModelContextOverrides,
    model: String,
    override_config: Option<ModelContextOverride>,
    set_by_user_id: String,
) -> Result<StatusCode, ApiError> {
    db::set_model_context_overrides(&state.pool, &overrides).await?;
    *write(&state.model_context) = overrides;
    events::emit(
        &state.events,
        SystemEvent::SettingsModelContextUpdated {
            model,
            override_config,
            set_by_user_id,
        },
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Reloads tiers from the DB into `AppState.tiers`.
pub(super) async fn reload_and_swap_tiers(state: &AppState) -> Result<(), sqlx::Error> {
    // Snapshots: get_tier_settings awaits, so no guard may be held across it.
    let discovered = read(&state.discovered_models).clone();
    let custom = read(&state.models_overrides).clone();
    let new_tiers = db::get_tier_settings(&state.pool, &state.config, &discovered, &custom).await?;
    *write(&state.tiers) = new_tiers;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ScoutModelRequest;

    #[test]
    fn scout_model_request_requires_a_nullable_model() {
        let parse = |v| serde_json::from_value::<ScoutModelRequest>(v).map(|r| r.model);
        assert!(
            parse(serde_json::json!({})).is_err(),
            "missing must not clear"
        );
        assert_eq!(parse(serde_json::json!({"model": null})).unwrap(), None);
        let model = parse(serde_json::json!({"model": "cheap"})).unwrap();
        assert_eq!(model.as_deref(), Some("cheap"));
    }
}
