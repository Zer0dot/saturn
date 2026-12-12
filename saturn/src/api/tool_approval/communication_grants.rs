//! Operator-only management of destination consent for a trusted communication operation.

use crate::api::{error_response, AppState};
use crate::tools::http_integration::communication_grants::{self, GrantError};
use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Json, Router};
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/settings/tool-approval/communication-grants/{integration_id}",
        get(get_grant).put(put_grant).delete(delete_grant),
    )
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    allow_any_destination: bool,
}

/// Deserialize only an object, not the positional array Serde also accepts for a struct.
#[derive(Deserialize)]
#[serde(transparent)]
struct GrantUpdate(#[serde(deserialize_with = "grant_object")] Grant);

fn grant_object<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Grant, D::Error> {
    struct GrantObject;

    impl<'de> Visitor<'de> for GrantObject {
        type Value = Grant;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a communication grant object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Grant, A::Error> {
            Grant::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(GrantObject)
}

async fn get_grant(State(state): State<AppState>, Path(integration_id): Path<String>) -> Response {
    match communication_grants::get(&state.pool, &integration_id).await {
        Ok(allow_any_destination) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(Grant {
                allow_any_destination,
            }),
        )
            .into_response(),
        Err(error) => grant_error(error),
    }
}

async fn put_grant(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
    body: Result<Json<GrantUpdate>, JsonRejection>,
) -> Response {
    if !matches!(
        body,
        Ok(Json(GrantUpdate(Grant {
            allow_any_destination: true
        })))
    ) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "expected {\"allow_any_destination\": true}",
        );
    }
    match communication_grants::put(&state.pool, &integration_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => grant_error(error),
    }
}

async fn delete_grant(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
) -> Response {
    match communication_grants::delete(&state.pool, &integration_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => grant_error(error),
    }
}

fn grant_error(error: GrantError) -> Response {
    match error {
        GrantError::InvalidTarget => error_response(
            StatusCode::NOT_FOUND,
            "communication_connector_not_found",
            "Eligible communication operation not found",
        ),
        GrantError::Storage => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Internal database error",
        ),
    }
}
