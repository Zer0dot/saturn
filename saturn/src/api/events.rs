use super::{
    auth::{self, CurrentUser},
    ApiError, AppState,
};
use crate::approval_requests::recipient_is_current;
use crate::events::{Connection, SubscribeError, MAX_SUBSCRIBED_AGENTS};
use axum::body::{Body, Bytes};
use axum::extract::{rejection::JsonRejection, State};
use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::Json;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::time::Duration;

/// Also bounds how long a dead socket keeps its connection registered.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/events", get(stream_events))
        .route("/events/subscriptions", put(set_subscriptions))
}

struct Viewer {
    connection: Connection,
    state: AppState,
    headers: HeaderMap,
    id: String,
}

impl Viewer {
    async fn next(&self) -> Bytes {
        loop {
            let next = tokio::time::timeout(KEEP_ALIVE, self.connection.next());
            let Ok(frame) = next.await else {
                return Bytes::from_static(b":\n\n");
            };
            if !frame.private || self.is_current().await {
                return frame.bytes;
            }
        }
    }

    /// A stream can outlive its viewer's session or canvas membership.
    async fn is_current(&self) -> bool {
        let session = auth::session_user(&self.state, &self.headers).await;
        let canvas = &self.state.config.paths.canvas_id;
        matches!(session, Ok(Some(user)) if user.id == self.id)
            && matches!(
                recipient_is_current(&self.state.pool, canvas, &self.id).await,
                Ok(true)
            )
    }
}

async fn stream_events(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
) -> impl IntoResponse {
    let viewer = Viewer {
        connection: state.events.connect(&user.id),
        state,
        headers,
        id: user.id,
    };
    let frames = futures::stream::unfold(viewer, |viewer| async move {
        Some((Ok::<_, Infallible>(viewer.next().await), viewer))
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(frames),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscriptions {
    connection_id: String,
    revision: u64,
    agent_ids: BTreeSet<String>,
}

async fn set_subscriptions(
    State(state): State<AppState>,
    CurrentUser(viewer): CurrentUser,
    body: Result<Json<Subscriptions>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let invalid = || ApiError::bad_request("invalid_request", "Invalid subscription request");
    let Ok(Json(request)) = body else {
        return Err(invalid());
    };
    let mut ids = request.agent_ids.iter().chain([&request.connection_id]);
    if ids.any(|id| !(1..=128).contains(&id.len())) {
        return Err(invalid());
    }
    if request.agent_ids.len() > MAX_SUBSCRIBED_AGENTS {
        return Err(ApiError::bad_request(
            "too_many_agents",
            format!("Subscribe to at most {MAX_SUBSCRIBED_AGENTS} agents"),
        ));
    }
    let agents = crate::db::existing_agent_ids(&state.pool, &request.agent_ids).await?;
    let body = serde_json::json!({ "agent_ids": agents });
    state
        .events
        .set_agents(&request.connection_id, &viewer.id, request.revision, agents)
        .map_err(|error| match error {
            SubscribeError::UnknownConnection => {
                ApiError::not_found("connection_not_found", "Event connection not found")
            }
            SubscribeError::StaleRevision => ApiError::conflict(
                "stale_revision",
                "A newer subscription revision was already applied",
            ),
        })?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)))
}
