//! Native human/API side-Ask admission and reload. Internal execution forks
//! never become persistent conversations except through explicit promotion.
use crate::api::auth::CurrentUser;
use crate::api::{require_live_persistent_agent, ApiError, AppState};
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

impl From<AskExchangeError> for ApiError {
    fn from(error: AskExchangeError) -> Self {
        let (status, code, message) = match error {
            AskExchangeError::Database(error) => return error.into(),
            AskExchangeError::CapReached { .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                "agent_cap_reached",
                error.to_string(),
            ),
            AskExchangeError::NotAsk => (
                StatusCode::NOT_FOUND,
                "not_found",
                "Ask exchange not found".into(),
            ),
            AskExchangeError::Pending => (
                StatusCode::CONFLICT,
                "ask_pending",
                "The latest Ask is still pending".into(),
            ),
            AskExchangeError::Promoted => (
                StatusCode::CONFLICT,
                "ask_promoted",
                "This Ask was already continued in a new agent".into(),
            ),
            AskExchangeError::NameCollision => {
                (StatusCode::CONFLICT, "name_collision", error.to_string())
            }
            AskExchangeError::RequestConflict => (
                StatusCode::CONFLICT,
                "request_conflict",
                "request_id was already used with a different request".into(),
            ),
            AskExchangeError::TargetUnavailable => (
                StatusCode::CONFLICT,
                "target_unavailable",
                "Target is no longer available".into(),
            ),
        };
        ApiError::new(status, code, message)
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
) -> Result<Response, ApiError> {
    if body.question.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_question",
            "Question must not be empty",
        ));
    }
    // Captured before the first await so later receiver output stays out of it.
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
        Err(response) => return Ok(response),
    };
    let asker = MessageSender::User(user.id);
    let ping = state.config.tools.callback_ping_interval_secs;
    let round = db::create_initial_ask(
        &state.pool,
        &target,
        &asker,
        &body.question,
        &body.options,
        body.expected_wait_secs.unwrap_or(ping).max(ping),
        snapshot.as_deref(),
    )
    .await?;
    crate::trigger_fork::emit_question_round(
        &state.events,
        &round,
        &target_id,
        &asker,
        &body.question,
        &body.options,
    );
    Ok(accepted(&state.config.api.api_base(), round))
}

pub(super) async fn get_exchange(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
) -> Result<Json<db::AskExchange>, ApiError> {
    // Canvas-shared like asked-questions; /callbacks/{id} stays per-user.
    Ok(Json(db::get_ask_exchange(&state.pool, &fork_id).await?))
}

pub(super) async fn follow_up(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(fork_id): Path<String>,
    Json(body): Json<FollowUpRequest>,
) -> Result<Response, ApiError> {
    if body.ask.question.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_question",
            "Question must not be empty",
        ));
    }
    if body.request_id.trim().is_empty() || body.request_id.len() > 128 {
        return Err(ApiError::bad_request(
            "invalid_request_id",
            "request_id must contain 1–128 bytes",
        ));
    }
    let asker = MessageSender::User(user.id.clone());
    // Sender is fingerprinted, so another user cannot replay this request_id.
    let fingerprint = serde_json::to_string(&(user.id, &body)).expect("serializable Ask request");
    let ping = state.config.tools.callback_ping_interval_secs;
    let round = db::create_ask_follow_up(
        &state.pool,
        &fork_id,
        &asker,
        &body.ask.question,
        &body.ask.options,
        body.ask.expected_wait_secs.unwrap_or(ping).max(ping),
        &body.request_id,
        &fingerprint,
    )
    .await?;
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
    Ok(accepted(&state.config.api.api_base(), round))
}
