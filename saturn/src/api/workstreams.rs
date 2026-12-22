use super::{ApiError, AppState};
use crate::db;
use axum::extract::{Path, State};
use axum::routing::get;
use axum::Json;
use serde_json::{json, Value};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/workstreams", get(list_workstreams))
        .route("/workstreams/{id}/agents", get(get_workstream_agents))
}

async fn list_workstreams(State(state): State<AppState>) -> Result<Json<Vec<Value>>, ApiError> {
    let mut result = Vec::new();
    for (id, count) in db::list_workstreams(&state.pool).await? {
        result.push(json!({ "id": id, "agent_count": count }));
    }
    Ok(Json(result))
}

async fn get_workstream_agents(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<db::Agent>>, ApiError> {
    Ok(Json(db::get_workstream_agents(&state.pool, &id).await?))
}
