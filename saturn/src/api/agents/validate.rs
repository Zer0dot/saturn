use crate::api::ApiError;

/// 400 `unknown_model`; the detail fragment is shared with config validation.
pub(super) fn unknown_model_error(model: &str) -> ApiError {
    ApiError::bad_request(
        "unknown_model",
        format!(
            "Model `{}` {}. Use a built-in id (e.g. claude-opus-4-8, kimi-k3), \
             a `[models.*]` alias, or an `adapter::model` string.",
            model,
            crate::config::UNKNOWN_MODEL_VALUE_DETAIL,
        ),
    )
}

/// A tier must be a known one, and excludes a concrete `model`.
pub(super) fn validate_tier_binding(tier: &str, has_model: bool) -> Result<(), ApiError> {
    if !matches!(tier, "cheap" | "normal" | "powerful") {
        return Err(ApiError::bad_request(
            "invalid_model_tier",
            "Expected cheap, normal or powerful",
        ));
    }
    if has_model {
        return Err(ApiError::bad_request(
            "conflicting_model_binding",
            "Set model or model_tier, not both",
        ));
    }
    Ok(())
}

/// 400 `invalid_reasoning_effort`; `field` names the offending key.
pub(super) fn invalid_reasoning_effort_error(field: &str) -> ApiError {
    ApiError::bad_request(
        "invalid_reasoning_effort",
        format!("`{field}` must be one of: off, low, medium, high, xhigh, max."),
    )
}

pub(super) fn mutation_error(error: sqlx::Error) -> ApiError {
    if error.as_database_error().is_some_and(|error| {
        error.is_unique_violation() && error.message().contains("agents.title")
    }) {
        return ApiError::conflict("name_collision", "The agent name is already in use");
    }
    error.into()
}
