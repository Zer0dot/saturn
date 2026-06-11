use super::{db_error, AppState};
use crate::db;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/graph", get(get_graph))
}

async fn get_graph(State(state): State<AppState>) -> Response {
    match db::get_graph_data(&state.pool).await {
        Ok((nodes, edges)) => Json(serde_json::json!({
            "nodes": nodes,
            "edges": edges
        }))
        .into_response(),
        Err(e) => db_error(e),
    }
}
