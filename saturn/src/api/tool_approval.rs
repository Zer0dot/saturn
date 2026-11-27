//! Auto-mode tool approval settings and the decision audit log.

use super::{db_error, error_response, AppState};
use crate::approval::{self, Mode, Rules};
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

#[derive(Serialize, Deserialize)]
struct Settings {
    mode: Mode,
    rules: Rules,
}

async fn current(state: &AppState) -> Settings {
    Settings {
        mode: approval::effective_mode(&state.pool, &state.config).await,
        rules: approval::load_rules(&state.pool).await,
    }
}

async fn get_settings(State(state): State<AppState>) -> Response {
    Json(current(&state).await).into_response()
}

async fn put_settings(
    State(state): State<AppState>,
    body: Result<Json<Settings>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "expected {mode: \"off\"|\"auto\", rules: {allow: [..], deny: [..]}}",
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
    if let Err(message) = approval::save_settings(&state.pool, body.mode, &body.rules).await {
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
