//! Navigation reads for the production shell: the user's Recent list and the
//! canvas-wide wait graph of open agent→agent callbacks.

use super::auth::CurrentUser;
use super::{ApiError, AppState};
use crate::db;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const RECENT_DEFAULT_LIMIT: i64 = 20;
const RECENT_MAX_LIMIT: i64 = 100;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/me/recent", get(get_recent))
        .route("/work", get(get_work))
}

/// Unix seconds → RFC 3339 UTC (second precision).
pub(crate) fn rfc3339(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Deserialize)]
struct RecentQuery {
    limit: Option<i64>,
}

#[derive(Serialize)]
struct RecentEntry {
    agent_id: String,
    last_sent_at: String,
}

async fn get_recent(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Query(q): Query<RecentQuery>,
) -> Result<Json<Vec<RecentEntry>>, ApiError> {
    let limit = q.limit.unwrap_or(RECENT_DEFAULT_LIMIT);
    if !(1..=RECENT_MAX_LIMIT).contains(&limit) {
        return Err(ApiError::bad_request(
            "invalid_query_param",
            format!("limit must be between 1 and {RECENT_MAX_LIMIT}"),
        ));
    }
    let rows = db::list_recent_user_sends(&state.pool, &user.id, limit).await?;
    let mut recent = Vec::with_capacity(rows.len());
    for (agent_id, sent) in rows {
        recent.push(RecentEntry {
            agent_id,
            last_sent_at: rfc3339(sent),
        });
    }
    Ok(Json(recent))
}

#[derive(Serialize)]
struct WorkAgent {
    id: String,
    name: String,
    status: String,
}

#[derive(Serialize)]
struct WorkEdge {
    callback_id: String,
    from: String,
    to: String,
    created_at: String,
}

#[derive(Serialize)]
struct WorkGraph {
    agents: Vec<WorkAgent>,
    edges: Vec<WorkEdge>,
}

async fn get_work(State(state): State<AppState>) -> Result<Json<WorkGraph>, ApiError> {
    let waits = db::list_open_agent_waits(&state.pool).await?;
    let mut agents: Vec<WorkAgent> = Vec::new();
    let mut seen = HashSet::new();
    let mut edges = Vec::with_capacity(waits.len());
    for wait in waits {
        for end in [&wait.from, &wait.to] {
            if seen.insert(end.id.clone()) {
                agents.push(WorkAgent {
                    id: end.id.clone(),
                    name: end.title.clone(),
                    status: end.status.clone(),
                });
            }
        }
        edges.push(WorkEdge {
            callback_id: wait.callback_id,
            from: wait.from.id,
            to: wait.to.id,
            created_at: rfc3339(wait.created_at),
        });
    }
    Ok(Json(WorkGraph { agents, edges }))
}
