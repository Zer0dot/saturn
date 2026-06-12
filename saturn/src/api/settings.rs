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
    match db::set_setting(&state.pool, "system_prompt_addendum", &body.value).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => db_error(e),
    }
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
