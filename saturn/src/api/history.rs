use super::{db_error, error_response, validate_pagination, AppState};
use crate::db::{self, HistoryOrder};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;

#[derive(serde::Deserialize)]
pub struct HistoryQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    order: Option<HistoryOrder>,
}

fn default_limit() -> i64 {
    200
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/agents/{id}/history", get(get_history))
}

async fn get_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(query.limit, query.offset) {
        return resp;
    }

    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    let order = query.order.unwrap_or_default();
    match db::get_history_entries(&state.pool, &id, query.limit, query.offset, order).await {
        Ok(entries) => Json(entries).into_response(),
        Err(e) => db_error(e),
    }
}
