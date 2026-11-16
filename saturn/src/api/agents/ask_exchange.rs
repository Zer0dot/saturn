//! Native human/API side-Ask admission and reload. Internal execution forks
//! never become persistent conversations except through explicit promotion.
use crate::api::auth::CurrentUser;
use crate::api::{db_error, error_response, require_live_persistent_agent, AppState};
use crate::db::{self, AskExchangeError, CreatedAskRound, MessageSender};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct AskRequest {
    question: String,
    #[serde(default)]
    options: Vec<String>,
    expected_wait_secs: Option<u64>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct FollowUpRequest {
    #[serde(flatten)]
    ask: AskRequest,
    request_id: String,
}

pub(super) fn exchange_error(error: AskExchangeError) -> Response {
    match error {
        AskExchangeError::Database(error) => db_error(error),
        error @ AskExchangeError::CapReached { .. } => error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "agent_cap_reached",
            &error.to_string(),
        ),
        AskExchangeError::NotAsk => {
            error_response(StatusCode::NOT_FOUND, "not_found", "Ask exchange not found")
        }
        AskExchangeError::Pending => error_response(
            StatusCode::CONFLICT,
            "ask_pending",
            "The latest Ask is still pending",
        ),
        AskExchangeError::Promoted => error_response(
            StatusCode::CONFLICT,
            "ask_promoted",
            "This Ask was already continued in a new agent",
        ),
        error @ AskExchangeError::NameCollision => {
            error_response(StatusCode::CONFLICT, "name_collision", &error.to_string())
        }
        AskExchangeError::RequestConflict => error_response(
            StatusCode::CONFLICT,
            "request_conflict",
            "request_id was already used with a different request",
        ),
        AskExchangeError::TargetUnavailable => error_response(
            StatusCode::CONFLICT,
            "target_unavailable",
            "Target is no longer available",
        ),
    }
}

fn accepted(api_base: &str, round: CreatedAskRound) -> Response {
    (
        StatusCode::ACCEPTED,
        [(
            axum::http::header::LOCATION,
            format!("{api_base}/callbacks/{}", round.callback.id),
        )],
        Json(serde_json::json!({
            "fork_id": round.fork.id, "callback_id": round.callback.id,
            "exchange_id": round.exchange_id,
        })),
    )
        .into_response()
}

pub(super) async fn ask_agent_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(target_id): Path<String>,
    Json(body): Json<AskRequest>,
) -> Response {
    if body.question.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_question",
            "Question must not be empty",
        );
    }
    // Capture before the first await; later receiver output cannot slip into
    // the frozen active view while fork setup is waiting on SQLite.
    let snapshot = crate::ask_snapshot::capture(&state.interrupt_map, &target_id);
    let target = match require_live_persistent_agent(
        &state.pool,
        &target_id,
        "target",
        "Target agent not found",
        "Target agent is terminated and cannot be asked",
        "Cannot ask an ephemeral fork; ask its persistent target instead",
    )
    .await
    {
        Ok(target) => target,
        Err(response) => return response,
    };
    let asker = MessageSender::User(user.id);
    match db::create_initial_ask(
        &state.pool,
        &target,
        &asker,
        &body.question,
        &body.options,
        body.expected_wait_secs
            .unwrap_or(state.config.tools.callback_ping_interval_secs)
            .max(state.config.tools.callback_ping_interval_secs),
        snapshot.as_deref(),
    )
    .await
    {
        Ok(round) => {
            crate::trigger_fork::emit_question_round(
                &state.events,
                &round,
                &target_id,
                &asker,
                &body.question,
                &body.options,
            );
            accepted(&state.config.api.api_base(), round)
        }
        Err(error) => exchange_error(error),
    }
}

pub(super) async fn get_exchange(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
) -> Response {
    // Same canvas-shared visibility as GET /agents/{target}/asked-questions;
    // generic private /callbacks endpoints retain their existing scoping.
    match db::get_ask_exchange(&state.pool, &fork_id).await {
        Ok(exchange) => Json(exchange).into_response(),
        Err(error) => exchange_error(error),
    }
}

pub(super) async fn follow_up(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(fork_id): Path<String>,
    Json(body): Json<FollowUpRequest>,
) -> Response {
    if body.ask.question.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_question",
            "Question must not be empty",
        );
    }
    if body.request_id.trim().is_empty() || body.request_id.len() > 128 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_id",
            "request_id must contain 1–128 bytes",
        );
    }
    let asker = MessageSender::User(user.id.clone());
    // Include the authenticated sender in replay identity: another canvas user
    // cannot take over an accepted request by reusing its client key.
    let fingerprint = serde_json::to_string(&(user.id, &body)).expect("serializable Ask request");
    match db::create_ask_follow_up(
        &state.pool,
        &fork_id,
        &asker,
        &body.ask.question,
        &body.ask.options,
        body.ask
            .expected_wait_secs
            .unwrap_or(state.config.tools.callback_ping_interval_secs)
            .max(state.config.tools.callback_ping_interval_secs),
        &body.request_id,
        &fingerprint,
    )
    .await
    {
        Ok(round) => {
            let target_id = round
                .fork
                .ephemeral_parent_id
                .as_deref()
                .expect("Ask round has original target");
            crate::trigger_fork::emit_question_round(
                &state.events,
                &round,
                target_id,
                &asker,
                &body.ask.question,
                &body.ask.options,
            );
            accepted(&state.config.api.api_base(), round)
        }
        Err(error) => exchange_error(error),
    }
}
