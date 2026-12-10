use super::auth::CurrentUser;
use super::{db_error, error_response, require_live_agent, validate_pagination, AppState};
use crate::approval_requests::{self, Decision, DecisionError};
use crate::db;
use axum::extract::{rejection::JsonRejection, Path, Query, State};
use axum::http::{header, StatusCode};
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
        // User-scoped: the unified collection + the missing point read.
        .route("/callbacks", get(list_callbacks))
        .route("/callbacks/{id}", get(get_callback_by_id))
        // Back-compat aliases (superseded by `GET /callbacks?role=…`).
        .route("/callbacks/pending", get(get_pending_for_user))
        .route("/callbacks/asked", get(get_asked_by_user))
}

/// Default page sizes, capped by validate_pagination's MAX_PAGINATION_LIMIT:
/// asked-questions gets an Asked-tab page; unified /callbacks defaults larger.
fn default_asked_limit() -> i64 {
    50
}
fn default_list_limit() -> i64 {
    100
}

/// Collapse the common "serializable rows → 200 JSON, else 500" handler tail.
fn json_or_db_error<T: serde::Serialize>(r: Result<T, sqlx::Error>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e),
    }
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

async fn get_callbacks(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    let obligations = match db::get_pending_obligations(&state.pool, &id).await {
        Ok(o) => o,
        Err(e) => return db_error(e),
    };

    let awaiting = match db::get_awaiting_callbacks(&state.pool, &id).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    Json(serde_json::json!({
        "obligations": obligations,
        "awaiting": awaiting
    }))
    .into_response()
}

/// Every question asked OF an agent (all asker kinds), paginated — lets the
/// visualizer's Asked tab rehydrate on refresh instead of relying on
/// forward-only SSE. Canvas-shared: any authed viewer, no per-user scoping.
async fn get_asked_questions(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<PaginationQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return resp;
    }
    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }
    let callbacks =
        match db::get_asked_questions_for_agent(&state.pool, &id, q.limit, q.offset).await {
            Ok(callbacks) => callbacks,
            Err(error) => return db_error(error),
        };
    let exchanges = match db::ask_exchange_ids(&state.pool, &id).await {
        Ok(exchanges) => exchanges,
        Err(error) => return db_error(error),
    };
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
    Json(rows).into_response()
}

/// A single callback by id. Agent/system callbacks are canvas-shared (any
/// authed viewer); a user-asker callback is visible only to its asker or
/// targeted answerer — otherwise 404, to avoid leaking other users' asks.
async fn get_callback_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    CurrentUser(user): CurrentUser,
) -> Response {
    match db::get_callback_visible_to_user(&state.pool, &id, &user.id).await {
        Ok(Some(cb)) => Json(cb).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Callback not found"),
        Err(e) => db_error(e),
    }
}

/// Unified user-scoped callback list. `?role=asked|pending` (required) with
/// optional `?agent=` (persistent target) + `?status=` filters; paginated.
/// Supersedes `/callbacks/asked` + `/callbacks/pending`.
async fn list_callbacks(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<CallbacksQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(q.limit, q.offset) {
        return resp;
    }
    let role = match q.role.as_deref().map(db::CallbackRole::from_str) {
        Some(Ok(r)) => r,
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_query_param",
                "role must be 'asked' or 'pending'",
            )
        }
    };
    // Validate `status` like `role` — an unknown value should 400, not silently
    // return an empty list.
    if let Some(s) = q.status.as_deref() {
        if db::CallbackStatus::from_str(s).is_err() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_query_param",
                "status must be 'pending', 'fulfilled', or 'failed'",
            );
        }
    }
    json_or_db_error(
        db::list_callbacks_for_user(
            &state.pool,
            &user.id,
            role,
            q.agent.as_deref(),
            q.status.as_deref(),
            q.limit,
            q.offset,
        )
        .await,
    )
}

/// Pending user-facing callbacks the user can answer (untargeted + targeted).
/// Also restores volatile tool approvals for this authenticated viewer.
async fn get_pending_for_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    let mut pending = match db::get_pending_user_callbacks(&state.pool, &user.id).await {
        Ok(rows) => rows,
        Err(error) => return db_error(error),
    };
    pending.extend(approval_requests::pending_for(
        &state.pool,
        &state.events,
        &user.id,
    ));
    pending.sort_by_key(|callback| callback.created_at);
    ([(header::CACHE_CONTROL, "no-store")], Json(pending)).into_response()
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
) -> Response {
    let Ok(Json(body)) = body else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "expected {decision: \"allow_once\" | \"deny\"}",
        );
    };
    if let Err(response) = require_live_agent(&state.pool, &agent_id, "Agent is terminated").await {
        return response;
    }
    if crate::interrupt::terminal_signal_pending(&state.interrupt_map, &agent_id) {
        return error_response(
            StatusCode::CONFLICT,
            "approval_cancelled",
            "Agent is stopping",
        );
    }
    match approval_requests::decide(
        &state.pool,
        &state.events,
        &agent_id,
        &user.id,
        &callback_id,
        body.0,
    ) {
        Ok(()) => Json(serde_json::json!({})).into_response(),
        Err(DecisionError::Missing) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "Approval not found")
        }
        Err(DecisionError::Expired) => error_response(
            StatusCode::CONFLICT,
            "approval_expired",
            "Approval has expired",
        ),
    }
}

/// The current user's outbound asks (via POST /agents/:id/ask), pending and
/// fulfilled; filtered strictly by user-asker id (multiplayer isolation).
/// Alias of GET /callbacks?role=asked, with agent/status filters + pagination.
///
/// Reconnect contract: UserCallbackFulfilled SSE fires when the fork
/// answers; if the user was disconnected, this endpoint surfaces it later.
async fn get_asked_by_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    json_or_db_error(db::get_user_asked_callbacks(&state.pool, &user.id).await)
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
