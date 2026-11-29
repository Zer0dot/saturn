//! Auto-mode tool approval settings and the decision audit log.

use super::{db_error, error_response, AppState};
use crate::approval::{self, Mode, Rules, SecondLayer, SecondLayerModel};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use serde::{Deserialize, Serialize};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/settings/tool-approval",
            get(get_settings).put(put_settings),
        )
        .route("/tool-approval/decisions", get(get_decisions))
}

#[derive(Serialize)]
struct Settings {
    mode: Mode,
    rules: Rules,
    second_layer: SecondLayer,
    jev_allow_below: f64,
    /// Why stored rules are unusable; `rules` then shows the defaults while
    /// every judged call fails closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    rules_error: Option<String>,
}

/// Optional fields keep their stored value when omitted.
#[derive(Deserialize)]
struct SettingsUpdate {
    mode: Mode,
    rules: Rules,
    #[serde(default)]
    second_layer: Option<SecondLayerUpdate>,
    #[serde(default)]
    jev_allow_below: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecondLayerUpdate {
    enabled: bool,
    model: String,
}

async fn current(state: &AppState) -> Settings {
    let (rules, rules_error) = match approval::load_rules(&state.pool).await {
        Ok(rules) => (rules, None),
        Err(e) => (Rules::default(), Some(e)),
    };
    Settings {
        mode: approval::effective_mode(&state.pool, &state.config).await,
        rules,
        second_layer: approval::load_second_layer(&state.pool).await,
        jev_allow_below: approval::load_jev_allow_below(&state.pool).await,
        rules_error,
    }
}

/// A pinned model must be one the registry knows, like a tier model.
fn second_layer(state: &AppState, update: SecondLayerUpdate) -> Result<SecondLayer, String> {
    let model = SecondLayerModel::parse(&update.model)?;
    if let SecondLayerModel::Model(id) = &model {
        if !state.is_valid_model_value(id) {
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

async fn get_settings(State(state): State<AppState>) -> Response {
    Json(current(&state).await).into_response()
}

async fn put_settings(
    State(state): State<AppState>,
    body: Result<Json<SettingsUpdate>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "expected {mode: \"off\"|\"auto\", rules: {allow: [..], deny: [..]}, \
             second_layer?: {enabled: bool, model: \"cheap\"|\"<model id>\"}, \
             jev_allow_below?: number}",
        );
    };
    if let Err(message) = body.rules.validate() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_rules", &message);
    }
    let native = state.config.selfhost.native;
    if let Some(message) =
        crate::tools::agent_ns::native_off_refusal(native, &state.config, body.mode)
    {
        return error_response(StatusCode::CONFLICT, "native_requires_approval", &message);
    }
    let layer = match body
        .second_layer
        .map(|u| second_layer(&state, u))
        .transpose()
    {
        Ok(layer) => layer,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_second_layer", &message)
        }
    };
    if let Some(Err(message)) = body.jev_allow_below.map(approval::validate_jev_allow_below) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_jev_threshold", &message);
    }
    if let Err(message) = approval::save_all_settings(
        &state.pool,
        body.mode,
        &body.rules,
        layer.as_ref(),
        body.jev_allow_below,
    )
    .await
    {
        tracing::error!(error = %message, "tool approval settings write failed");
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Internal database error",
        );
    }
    Json(current(&state).await).into_response()
}

#[derive(Deserialize)]
struct DecisionsQuery {
    limit: Option<i64>,
}

async fn get_decisions(
    State(state): State<AppState>,
    Query(query): Query<DecisionsQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    match approval::recent_decisions(&state.pool, limit).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => db_error(e),
    }
}
