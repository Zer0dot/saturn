//! Settings API. Covers:
//! - `GET/PUT /settings/system-prompt` (legacy, kv-backed).
//! - `GET/POST /settings/tier-models` + `DELETE /settings/tier-models/{tier}`
//!   — per-tier model aliases.
//! - `GET/POST /settings/models/default` — which tier drives the default
//!   (used when an agent's `model` field is `None`).
//!
//! Tier-model writes persist to the `settings` table and re-load
//! `AppState.tiers` under its `RwLock` so the dispatcher picks up the
//! new resolution on the very next turn.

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
}

/// The passive notice appended to an agent's history when its system prompt
/// changes. Shared by the append and the dedup check so the match isn't a
/// copy-pasted literal.
const SYSTEM_PROMPT_CHANGED_NOTICE: &str =
    "Your instructions were updated — re-read your system prompt and follow it.";

// ---------------------------------------------------------------------------
// Legacy system-prompt setting
// ---------------------------------------------------------------------------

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
    // Read the current value first so we only notify agents when the addendum
    // actually changes. A no-op PUT (same value) posts nothing.
    let previous = match db::get_setting(&state.pool, "system_prompt_addendum").await {
        Ok(v) => v.unwrap_or_default(),
        Err(e) => return db_error(e),
    };

    if let Err(e) = db::set_setting(&state.pool, "system_prompt_addendum", &body.value).await {
        return db_error(e);
    }

    if previous != body.value {
        // The addendum is prepended to every agent's system prompt each turn, so
        // a change affects the whole canvas — notify every persistent, non-terminated
        // agent. Ephemeral forks are skipped: they're one-shot, inherit the parent's
        // prompt, and a notice row would pollute history that's copied verbatim on
        // promotion (mirrors search_agents excluding forks).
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

/// Append a passive `from_label='system'` notice to `agent_id`'s history telling
/// it its instructions changed, mirroring the rename notice. This writes straight
/// to history — no inbox message, so the agent is NOT made dispatch-ready and no
/// turn is burned; it reads the notice (and its now-updated system prompt) on its
/// next real turn. A display-only `AgentHistoryUpdated` SSE keeps the visualizer
/// live without triggering a dispatch.
///
/// Errors are logged, not propagated: the settings write already succeeded, so a
/// failed notice shouldn't fail the request — the agent simply doesn't get the
/// nudge (its next turn still sees the new prompt regardless).
pub(crate) async fn post_system_prompt_changed_notice(state: &AppState, agent_id: &str) {
    // Dedup: two prompt changes before the agent takes a turn would otherwise
    // append two identical notices in a row. If the agent's latest history row
    // is already an unread sysprompt notice (a turn since would have written a
    // newer self/user/tool row on top of it), skip — no row, no SSE. A
    // *different* intervening system row (e.g. the rename notice) is not a match,
    // so a change after a rename still appends.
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
    if let Err(e) =
        db::append_history_message(&state.pool, agent_id, &msg, None, Some("system")).await
    {
        tracing::warn!(agent_id = %agent_id, error = %e, "Failed to append system-prompt-changed notice to history");
        return;
    }
    let mut entry = serde_json::to_value(&msg).unwrap_or_default();
    if let Some(obj) = entry.as_object_mut() {
        obj.insert(
            "created_at".to_string(),
            serde_json::json!(chrono::Utc::now().timestamp()),
        );
        obj.insert("from".to_string(), serde_json::json!("system"));
    }
    events::emit(
        &state.events,
        SystemEvent::AgentHistoryUpdated {
            agent_id: agent_id.to_string(),
            entry,
        },
    );
}

/// Whether a stored history row (serialized `ChatMessage` JSON) is the
/// sysprompt-changed notice. Compares the deserialized text content, not raw
/// JSON bytes, so serialization quirks don't defeat the dedup.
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

// ---------------------------------------------------------------------------
// Tier-model settings
// ---------------------------------------------------------------------------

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
        if !state.config.is_valid_model_value(value) {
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

// ---------------------------------------------------------------------------
// Default-tier selector
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Global default reasoning effort
// ---------------------------------------------------------------------------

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
            "`value` must be one of: off, low, medium, high.",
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

// ---------------------------------------------------------------------------
// Shared helper
// ---------------------------------------------------------------------------

/// Re-load tier overrides from the DB, re-resolve against the operator's
/// current models map, and swap the result into `AppState.tiers` under the
/// write lock. Called from every tier-mutating handler so the dispatcher
/// sees the new resolution on the very next turn.
async fn reload_and_swap_tiers(state: &AppState) -> Result<(), sqlx::Error> {
    let new_tiers = db::get_tier_settings(&state.pool, &state.config).await?;
    let mut guard = state.tiers.write().expect("tiers RwLock poisoned");
    *guard = new_tiers;
    Ok(())
}
