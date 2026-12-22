use super::auth::CurrentUser;
use super::{ensure_agent_exists, require_live_agent, validate_pagination, ApiError, AppState};
use crate::approval_requests::{self, Decision, DecisionError};
use crate::db;
use axum::extract::{rejection::JsonRejection, Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use std::str::FromStr;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/agents/{id}/callbacks", get(get_callbacks))
        .route("/agents/{id}/asked-questions", get(get_asked_questions))
        .route(
            "/agents/{id}/tool-approvals/{callback_id}",
            post(post_tool_approval),
        )
        .route("/callbacks", get(list_callbacks))
        .route("/callbacks/{id}", get(get_callback_by_id))
        .route("/callbacks/pending", get(get_pending_for_user))
        .route("/callbacks/asked", get(get_asked_by_user))
}

/// Default page sizes; `validate_pagination` caps both.
fn default_asked_limit() -> i64 {
    50
}
fn default_list_limit() -> i64 {
    100
}

#[derive(Deserialize)]
struct PaginationQuery {
    #[serde(default = "default_asked_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

#[derive(Deserialize)]
struct CallbacksQuery {
    /// `"asked"` (callbacks I asked) | `"pending"` (callbacks I can answer).
    role: Option<String>,
    /// Filter to a persistent target agent (matches the derived `target_id`).
    agent: Option<String>,
    /// Filter by lifecycle state (`"pending"` | `"fulfilled"` | `"failed"`).
    status: Option<String>,
    #[serde(default = "default_list_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

async fn get_callbacks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    ensure_agent_exists(&state, &id).await?;
    let obligations = db::get_pending_obligations(&state.pool, &id).await?;
    let awaiting = db::get_awaiting_callbacks(&state.pool, &id).await?;
    Ok(Json(serde_json::json!({
        "obligations": obligations,
        "awaiting": awaiting
    })))
}

/// Every question asked OF an agent (all asker kinds), paginated, so the
/// Asked tab rehydrates on refresh. Canvas-shared: no per-user scoping.
async fn get_asked_questions(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<PaginationQuery>,
) -> Result<Response, ApiError> {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return Ok(resp);
    }
    ensure_agent_exists(&state, &id).await?;
    let callbacks = db::get_asked_questions_for_agent(&state.pool, &id, q.limit, q.offset).await?;
    let exchanges = db::ask_exchange_ids(&state.pool, &id).await?;
    let rows: Vec<_> = callbacks
        .into_iter()
        .map(|callback| {
            let exchange_id = exchanges.get(&callback.id).cloned();
            let mut row = serde_json::to_value(callback).expect("serializable callback");
            if let Some(exchange_id) = exchange_id {
                row["exchange_id"] = exchange_id.into();
            }
            row
        })
        .collect();
    Ok(Json(rows).into_response())
}

/// Agent/system callbacks are canvas-shared; a user-asker callback is visible
/// only to its asker or targeted answerer, else 404 so asks don't leak.
async fn get_callback_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    CurrentUser(user): CurrentUser,
) -> Result<impl IntoResponse, ApiError> {
    db::get_callback_visible_to_user(&state.pool, &id, &user.id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("not_found", "Callback not found"))
}

/// User-scoped callback list: `?role=asked|pending` (required) with optional
/// `?agent=` (persistent target) and `?status=` filters; paginated.
async fn list_callbacks(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<CallbacksQuery>,
) -> Result<Response, ApiError> {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return Ok(resp);
    }
    let invalid = |message: &str| ApiError::bad_request("invalid_query_param", message);
    let role = match q.role.as_deref().map(db::CallbackRole::from_str) {
        Some(Ok(r)) => r,
        _ => return Err(invalid("role must be 'asked' or 'pending'")),
    };
    if q.status
        .as_deref()
        .is_some_and(|s| db::CallbackStatus::from_str(s).is_err())
    {
        return Err(invalid(
            "status must be 'pending', 'fulfilled', or 'failed'",
        ));
    }
    let rows = db::list_callbacks_for_user(
        &state.pool,
        &user.id,
        role,
        q.agent.as_deref(),
        q.status.as_deref(),
        q.limit,
        q.offset,
    )
    .await?;
    Ok(Json(rows).into_response())
}

/// Pending user-facing callbacks the user can answer (untargeted + targeted),
/// plus the volatile tool approvals `GET /callbacks` does not include.
async fn get_pending_for_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<impl IntoResponse, ApiError> {
    let mut pending = db::get_pending_user_callbacks(&state.pool, &user.id).await?;
    pending.extend(approval_requests::pending_for(
        &state.pool,
        &state.events,
        &user.id,
    ));
    pending.sort_by_key(|callback| callback.created_at);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(pending)))
}

struct ToolApprovalDecision(Decision);

impl<'de> Deserialize<'de> for ToolApprovalDecision {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, Visitor};

        struct DecisionObject;
        impl<'de> Visitor<'de> for DecisionObject {
            type Value = ToolApprovalDecision;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object containing exactly one string decision")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let decision = match map.next_entry::<String, String>()?.as_ref() {
                    Some((name, value)) if name == "decision" => match value.as_str() {
                        "allow_once" => Decision::AllowOnce,
                        "deny" => Decision::Deny,
                        _ => return Err(A::Error::unknown_variant(value, &["allow_once", "deny"])),
                    },
                    _ => return Err(A::Error::missing_field("decision")),
                };
                if map.next_key::<IgnoredAny>()?.is_some() {
                    return Err(A::Error::custom("expected only one decision field"));
                }
                Ok(ToolApprovalDecision(decision))
            }
        }
        deserializer.deserialize_map(DecisionObject)
    }
}

async fn post_tool_approval(
    State(state): State<AppState>,
    Path((agent_id, callback_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
    body: Result<Json<ToolApprovalDecision>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Err(ApiError::bad_request(
            "invalid_body",
            "expected {decision: \"allow_once\" | \"deny\"}",
        ));
    };
    if let Err(response) = require_live_agent(&state.pool, &agent_id, "Agent is terminated").await {
        return Ok(response);
    }
    if crate::interrupt::terminal_signal_pending(&state.interrupt_map, &agent_id) {
        return Err(ApiError::conflict(
            "approval_cancelled",
            "Agent is stopping",
        ));
    }
    approval_requests::decide(
        &state.pool,
        &state.events,
        &agent_id,
        &user.id,
        &callback_id,
        body.0,
    )
    .map_err(|error| match error {
        DecisionError::Missing => ApiError::not_found("not_found", "Approval not found"),
        DecisionError::Expired => ApiError::conflict("approval_expired", "Approval has expired"),
    })?;
    Ok(Json(serde_json::json!({})).into_response())
}

/// The current user's outbound asks (via `POST /agents/:id/ask`), pending and
/// fulfilled, filtered strictly by user-asker id. Surfaces an answer whose
/// `UserCallbackFulfilled` SSE fired while the user was disconnected.
async fn get_asked_by_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        db::get_user_asked_callbacks(&state.pool, &user.id).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::ToolApprovalDecision;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn approval_decision_rejects_any_extra_or_duplicate_field(
            key in prop_oneof![Just(String::from("decision")), any::<String>()],
            allow in any::<bool>(),
        ) {
            let action = if allow { "allow_once" } else { "deny" };
            let key = serde_json::to_string(&key).unwrap();
            let body = format!(r#"{{"decision":"{action}",{key}:"{action}"}}"#);
            prop_assert!(serde_json::from_str::<ToolApprovalDecision>(&body).is_err());
        }
    }
}
