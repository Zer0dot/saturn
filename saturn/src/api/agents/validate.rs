use crate::api::error_response;
use axum::http::StatusCode;
use axum::response::Response;

/// 400 `unknown_model` rejection shared by create + update; wording is part
/// of the wire contract (detail fragment shared via `config::UNKNOWN_MODEL_VALUE_DETAIL`).
pub(super) fn unknown_model_error(model: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "unknown_model",
        &format!(
            "Model `{}` {}. Use a built-in id (e.g. claude-opus-4-8, kimi-k3), \
             a `[models.*]` alias, or an `adapter::model` string.",
            model,
            crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
        ),
    )
}

/// 400 `invalid_reasoning_effort` rejection shared by agent create + update.
pub(super) fn invalid_reasoning_effort_error() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_reasoning_effort",
        "`reasoning_effort` must be one of: off, low, medium, high, xhigh, max.",
    )
}
