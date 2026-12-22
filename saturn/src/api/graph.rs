use super::{ApiError, AppState};
use crate::db;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/graph", get(get_graph))
}

#[derive(serde::Deserialize)]
struct GraphQuery {
    #[serde(default)]
    nodes_only: bool,
}

#[derive(serde::Serialize)]
struct GraphResponse {
    nodes: Vec<db::GraphNode>,
    edges: Vec<db::GraphEdge>,
}

async fn get_graph(
    State(state): State<AppState>,
    Query(query): Query<GraphQuery>,
) -> Result<Json<GraphResponse>, ApiError> {
    let (nodes, edges) = if query.nodes_only {
        (db::get_graph_nodes(&state.pool).await?, Vec::new())
    } else {
        db::get_graph_data(&state.pool).await?
    };
    Ok(Json(GraphResponse { nodes, edges }))
}
