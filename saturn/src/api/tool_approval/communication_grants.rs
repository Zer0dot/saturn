//! Operator-only management of destination consent for a trusted communication operation.

use crate::api::{ApiError, AppState};
use crate::tools::http_integration::communication_grants::{self, GrantError};
use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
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

async fn get_grant(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let allow_any_destination = communication_grants::get(&state.pool, &integration_id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(Grant {
            allow_any_destination,
        }),
    ))
}

async fn put_grant(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
    body: Result<Json<GrantUpdate>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    if !matches!(
        body,
        Ok(Json(GrantUpdate(Grant {
            allow_any_destination: true
        })))
    ) {
        return Err(ApiError::bad_request(
            "invalid_body",
            "expected {\"allow_any_destination\": true}",
        ));
    }
    communication_grants::put(&state.pool, &integration_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_grant(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    communication_grants::delete(&state.pool, &integration_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

impl From<GrantError> for ApiError {
    fn from(error: GrantError) -> Self {
        match error {
            GrantError::InvalidTarget => ApiError::not_found(
                "communication_connector_not_found",
                "Eligible communication operation not found",
            ),
            GrantError::Storage => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Internal database error",
            ),
        }
    }
}
