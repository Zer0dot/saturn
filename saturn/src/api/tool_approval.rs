//! Auto-mode tool approval settings and the decision audit log.

mod communication_grants;

use super::{read, ApiError, AppState};
use crate::approval::{
    self, instructions, InstructionsUpdate, Mode, Rules, SecondLayer, SecondLayerModel,
    SettingsWriteError,
};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Json;
use serde::{Deserialize, Serialize};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .merge(communication_grants::routes())
        .route(
            "/settings/tool-approval",
            get(get_settings).put(put_settings),
        )
        .route("/tool-approval/decisions", get(get_decisions))
}

#[derive(Serialize)]
struct Settings {
    mode: Mode,
    /// `None` when unreadable, so no client can echo defaults back over them.
    rules: Option<Rules>,
    /// `None` when unreadable; `second_layer_error` says why.
    second_layer: Option<SecondLayer>,
    judge_instructions: Option<instructions::JudgeInstructions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    judge_instructions_error: Option<&'static str>,
    jev_allow_below: f64,
    /// Jev-only block cutoff; ignored with the second layer on.
    jev_block_at: f64,
    /// Why stored rules are unusable; every judged call then fails closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    rules_error: Option<String>,
    /// Why the stored second layer is unusable; judged calls then fail closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    second_layer_error: Option<String>,
    /// Set when the pinned model is no longer registered; judgments that
    /// need the second layer are then denied until another model is chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    second_layer_unroutable: Option<String>,
}

/// Optional fields keep their stored value when omitted or null.
#[derive(Deserialize)]
struct SettingsUpdate {
    mode: Option<Mode>,
    rules: Option<Rules>,
    second_layer: Option<SecondLayerUpdate>,
    jev_allow_below: Option<f64>,
    jev_block_at: Option<f64>,
    judge_instructions: Option<String>,
    /// Required to replace a setting that cannot be read.
    #[serde(default)]
    replace_unreadable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecondLayerUpdate {
    enabled: bool,
    model: String,
}

async fn current(state: &AppState) -> Settings {
    let (rules, rules_error) = match approval::load_rules(&state.pool).await {
        Ok(rules) => (Some(rules), None),
        Err(e) => (None, Some(e)),
    };
    let (second_layer, second_layer_error) = match approval::load_second_layer(&state.pool).await {
        Ok(layer) => (Some(layer), None),
        Err(e) => (None, Some(e)),
    };
    let second_layer_unroutable = match second_layer.as_ref().map(|l| &l.model) {
        Some(SecondLayerModel::Model(id)) if !usable_pin(state, id) => Some(format!(
            "the pinned model `{id}` is no longer registered, so judgments that need \
             the second layer are denied; choose another model"
        )),
        _ => None,
    };
    let jev_block_at = approval::load_jev_block_at(&state.pool).await;
    let (judge_instructions, judge_instructions_error) = match instructions::load(&state.pool).await
    {
        Ok(text) => (Some(text), None),
        Err(error) => (None, Some(error)),
    };
    Settings {
        judge_instructions,
        judge_instructions_error,
        mode: approval::effective_mode(&state.pool, &state.config).await,
        rules,
        second_layer,
        jev_allow_below: approval::load_jev_allow_below(&state.pool).await,
        jev_block_at,
        rules_error,
        second_layer_error,
        second_layer_unroutable,
    }
}

/// Whether `id` names a model the registry has an entry for right now:
/// unlike a tier pin, a bare `<adapter>::<name>` is never accepted on its own.
fn registered_model(state: &AppState, id: &str) -> bool {
    if crate::config::BUILTIN_MODELS
        .iter()
        .any(|m| m.id == id || m.genai_name == id)
    {
        return true;
    }
    if state
        .config
        .merged_models()
        .iter()
        .any(|(key, mc)| key == id || format!("{}::{}", mc.adapter, mc.model_name) == id)
    {
        return true;
    }
    read(&state.models_overrides).contains_key(id)
        || crate::model_discovery::find_discovered(&read(&state.discovered_models), id).is_some()
}

/// Registered now and routed to that entry the way the gate routes it.
fn usable_pin(state: &AppState, id: &str) -> bool {
    // Cloned: this guard and the models_overrides one are never held together.
    let discovered = read(&state.discovered_models).clone();
    registered_model(state, id)
        && state
            .config
            .pin_routable(&read(&state.models_overrides), &discovered, id)
}

/// A pinned model must be one the registry knows.
fn second_layer(state: &AppState, update: &SecondLayerUpdate) -> Result<SecondLayer, String> {
    let model = SecondLayerModel::parse(&update.model)?;
    if let SecondLayerModel::Model(id) = &model {
        if !usable_pin(state, id) {
            return Err(format!(
                "second_layer.model `{id}` {}",
                crate::config::UNKNOWN_MODEL_VALUE_DETAIL
            ));
        }
    }
    Ok(SecondLayer {
        enabled: update.enabled,
        model,
    })
}

/// Refuses to overwrite a stored value nobody could read unless asked to.
async fn unseen_replacement(state: &AppState, body: &SettingsUpdate) -> Option<String> {
    if body.replace_unreadable {
        return None;
    }
    if body.rules.is_some() {
        if let Err(e) = approval::load_rules(&state.pool).await {
            return Some(format!(
                "{e}; resend with replace_unreadable: true to overwrite them"
            ));
        }
    }
    if body.second_layer.is_some() {
        if let Err(e) = approval::load_second_layer(&state.pool).await {
            return Some(format!(
                "{e}; resend with replace_unreadable: true to overwrite it"
            ));
        }
    }
    None
}

async fn get_settings(State(state): State<AppState>) -> Json<Settings> {
    Json(current(&state).await)
}

async fn put_settings(
    State(state): State<AppState>,
    body: Result<Json<SettingsUpdate>, JsonRejection>,
) -> Result<Json<Settings>, ApiError> {
    let Ok(Json(body)) = body else {
        return Err(ApiError::bad_request(
            "invalid_body",
            "expected {mode?: \"off\"|\"auto\", rules?: {allow: [..], deny: [..]}, \
             second_layer?: {enabled: bool, model: \"cheap\"|\"<model id>\"}, \
             jev_allow_below?: number, jev_block_at?: number, judge_instructions?: string, \
             replace_unreadable?: bool}",
        ));
    };
    if let Some(Err(message)) = body.rules.as_ref().map(Rules::validate) {
        return Err(ApiError::bad_request("invalid_rules", message));
    }
    if body.mode.is_none()
        && body.rules.is_none()
        && body.second_layer.is_none()
        && body.jev_allow_below.is_none()
        && body.jev_block_at.is_none()
        && body.judge_instructions.is_none()
    {
        return Err(ApiError::bad_request(
            "invalid_body",
            "send at least one tool approval setting",
        ));
    }
    let native = state.config.selfhost.native;
    if let Some(message) = body
        .mode
        .and_then(|mode| crate::tools::agent_ns::native_off_refusal(native, &state.config, mode))
    {
        return Err(ApiError::conflict("native_requires_approval", message));
    }
    let layer = body
        .second_layer
        .as_ref()
        .map(|u| second_layer(&state, u))
        .transpose()
        .map_err(|message| ApiError::bad_request("invalid_second_layer", message))?;
    let instructions = body
        .judge_instructions
        .as_deref()
        .map(instructions::JudgeInstructions::parse)
        .transpose()
        .map_err(|message| ApiError::bad_request("invalid_judge_instructions", message))?
        .map(|text| InstructionsUpdate {
            text,
            replace_unreadable: body.replace_unreadable,
        });
    let cutoffs = approval::JevCutoffs {
        allow_below: body.jev_allow_below,
        block_at: body.jev_block_at,
    };
    approval::check_jev_cutoffs(cutoffs)
        .map_err(|message| ApiError::bad_request("invalid_jev_threshold", message))?;
    if let Some(message) = unseen_replacement(&state, &body).await {
        return Err(ApiError::conflict("unreadable_setting", message));
    }
    match approval::save_all_settings(
        &state.pool,
        body.mode,
        body.rules.as_ref(),
        layer.as_ref(),
        cutoffs,
        instructions,
    )
    .await
    {
        Ok(()) => Ok(Json(current(&state).await)),
        Err(SettingsWriteError::InstructionsUnreadable(message)) => Err(ApiError::conflict(
            "unreadable_setting",
            format!("{message}; resend with replace_unreadable: true to overwrite them"),
        )),
        Err(error) => {
            tracing::error!(%error, "tool approval settings write failed");
            Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Internal database error",
            ))
        }
    }
}

#[derive(Deserialize)]
struct DecisionsQuery {
    limit: Option<i64>,
}

async fn get_decisions(
    State(state): State<AppState>,
    Query(query): Query<DecisionsQuery>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    Ok(Json(approval::recent_decisions(&state.pool, limit).await?))
}
