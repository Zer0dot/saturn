use crate::api::error_response;
use axum::http::StatusCode;
use axum::response::Response;

/// 400 `unknown_model` rejection shared by agent create + update. The
/// guidance wording is part of the wire contract; the detail fragment is
/// shared with the tier-models endpoint via
/// `config::UNKNOWN_MODEL_VALUE_DETAIL`.
pub(super) fn unknown_model_error(model: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "unknown_model",
        &format!(
            "Model `{}` {}. Use a built-in (haiku/sonnet/opus/kimi), \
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
        "`reasoning_effort` must be one of: off, low, medium, high.",
    )
}
