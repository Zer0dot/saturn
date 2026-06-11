use super::{db_error, AppState};
use crate::db;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/workstreams", get(list_workstreams))
        .route("/workstreams/{id}/agents", get(get_workstream_agents))
}

async fn list_workstreams(State(state): State<AppState>) -> Response {
    match db::list_workstreams(&state.pool).await {
        Ok(workstreams) => {
            let result: Vec<serde_json::Value> = workstreams
                .into_iter()
                .map(|(id, count)| {
                    serde_json::json!({
                        "id": id,
                        "agent_count": count
                    })
                })
                .collect();
            Json(result).into_response()
        }
        Err(e) => db_error(e),
    }
}

async fn get_workstream_agents(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match db::get_workstream_agents(&state.pool, &id).await {
        Ok(agents) => Json(agents).into_response(),
        Err(e) => db_error(e),
    }
}
