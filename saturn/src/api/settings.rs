//! Settings API: system-prompt addendum, per-tier model aliases, default
//! tier, reasoning effort. Tier writes persist to `settings` and re-load
//! `AppState.tiers` under its `RwLock` so the dispatcher sees the new
//! resolution on the very next turn.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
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
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct PostTierModelsRequest {
    #[serde(default)]
    cheap: Option<String>,
    #[serde(default)]
    normal: Option<String>,
    #[serde(default)]
    powerful: Option<String>,
}

async fn post_tier_models(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<PostTierModelsRequest>,
) -> Response {
    let updates: Vec<(&str, &str, &str)> = [
        (db::TIER_KEY_CHEAP, "cheap", body.cheap.as_deref()),
        (db::TIER_KEY_NORMAL, "normal", body.normal.as_deref()),
        (db::TIER_KEY_POWERFUL, "powerful", body.powerful.as_deref()),
    ]
    .into_iter()
    .filter_map(|(key, tier, v)| v.map(|val| (key, tier, val)))
    .collect();

    if updates.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_body",
            "Provide at least one of `cheap`, `normal`, `powerful`.",
        );
    }

    for (_, tier, value) in &updates {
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

    for (key, _, value) in &updates {
        if let Err(e) = db::set_setting(&state.pool, key, value).await {
            return db_error(e);
        }
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    for (_, tier, value) in &updates {
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: (*tier).to_string(),
                model: Some((*value).to_string()),
                set_by_user_id: user.id.clone(),
            },
        );
    }

    StatusCode::NO_CONTENT.into_response()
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

    if let Err(e) = db::delete_setting(&state.pool, key).await {
        return db_error(e);
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
    }

    events::emit(
        &state.events,
        SystemEvent::SettingsTierModelsUpdated {
            tier,
            model: None,
            set_by_user_id: user.id.clone(),
        },
    );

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

    StatusCode::NO_CONTENT.into_response()
}

async fn get_reasoning_effort(State(state): State<AppState>) -> Response {
    let snap = state.tiers.read().expect("tiers RwLock poisoned").clone();
    Json(serde_json::json!({ "value": snap.reasoning_effort })).into_response()
}

#[derive(serde::Deserialize)]
struct PostReasoningEffortRequest {
    value: String,
}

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

    if let Err(e) = db::set_setting(&state.pool, db::REASONING_EFFORT_KEY, &body.value).await {
        return db_error(e);
    }

    if let Err(e) = reload_and_swap_tiers(&state).await {
        return db_error(e);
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
    // Per-model defaults seeded from provider discovery — what applies when a
    // model has no override; the UI shows these as placeholders.
    let discovered: serde_json::Map<String, serde_json::Value> = {
        let guard = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let seeded = |max: usize| {
            serde_json::json!({
                "max_tokens": max,
                "compact_threshold": crate::config::discovered_threshold(max),
            })
        };
        let mut map: serde_json::Map<String, serde_json::Value> = guard
            .iter()
            .filter_map(|m| m.max_input_tokens.map(|max| (m.id.clone(), seeded(max))))
            .collect();
        // Builtins seed under their undated genai name even when the live id
        // is a dated snapshot — clients look defaults up by the canonical key.
        for b in crate::config::BUILTIN_MODELS {
            if map.contains_key(b.genai_name) {
                continue;
            }
            if let Some(max) =
                crate::model_discovery::find_discovered_for_model(&guard, b.genai_name)
                    .and_then(|m| m.max_input_tokens)
            {
                map.insert(b.genai_name.to_string(), seeded(max));
            }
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
    let ovr = crate::config::ModelContextOverride {
        max_tokens: body.max_tokens,
        compact_threshold: body.compact_threshold,
        retain_percent,
    };
    if ovr.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "empty_override",
            "Provide at least one of `max_tokens`, `compact_threshold`, `retain_percent` (DELETE removes an override).",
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

    // POST replaces the override, so a threshold-only body must pair with the
    // same max dispatch resolves: override, else the model's discovered
    // window, else global — or the stored value is silently clamped at
    // dispatch while GET reports it verbatim.
    if let Some(threshold) = ovr.compact_threshold {
        let discovered_max = {
            let guard = state
                .discovered_models
                .read()
                .unwrap_or_else(|p| p.into_inner());
            crate::model_discovery::find_discovered_for_model(&guard, &canonical)
                .and_then(|m| m.max_input_tokens)
        };
        let effective_max = ovr
            .max_tokens
            .or(discovered_max)
            .unwrap_or(state.config.context.max_tokens);
        if threshold >= effective_max {
            return error_response(
                StatusCode::BAD_REQUEST,
                "contradictory_override",
                "`compact_threshold` must be less than `max_tokens` (the override's, else the discovered window, else the global default).",
            );
        }
    }

    let _write_guard = state.model_context_write.lock().await;
    let mut overrides = match db::get_model_context_overrides_strict(&state.pool).await {
        Ok(map) => map,
        Err(e) => return db_error(e),
    };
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
