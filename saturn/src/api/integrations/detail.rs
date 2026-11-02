//! Curated read-only detail; config and credential-purpose values never serialize.
mod sanitize;
use super::{derive_status, inventory::diagnostics};
use crate::{
    api::{db_error, error_response, AppState},
    db,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
struct Detail {
    id: String,
    kind: String,
    status: String,
    fields: Vec<(String, Value)>,
    content_withheld: bool,
}

pub(super) async fn get_detail(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let row = match db::get_integration(&state.pool, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(error) => return db_error(error),
    };
    let secrets = sanitize::referenced_secrets(&state, &row).await;
    let mut fields = diagnostics(&row)
        .into_iter()
        .map(|(key, value)| (key, json!(value)))
        .collect::<Vec<_>>();
    let config = &row.config;
    // No URL, environment map, credential refs, headers, or arbitrary config.
    let allowed: &[&str] = match row.kind.as_str() {
        "http" => &[
            "method",
            "tool_name",
            "tool_description",
            "auth_kind",
            "credential_status",
        ],
        "mcp" => &[
            "server_kind",
            "command",
            "args",
            "available_tools",
            "status",
        ],
        "schedule" => &[
            "cron",
            "fire_at",
            "timezone",
            "message",
            "enabled",
            "ephemeral",
            "oneshot",
        ],
        "watcher" => &[
            "poll_command",
            "on_fire_message",
            "description",
            "enabled",
            "persistent",
            "priority",
        ],
        "webhook" => &["context_prefix", "last_received_at"],
        _ => &[],
    };
    if let Ok(secrets) = &secrets {
        for key in allowed {
            if let Some(value) = config.get(*key) {
                fields.push((key.to_string(), sanitize::value(value, secrets, 0)));
            }
        }
        if row.kind == "watcher" {
            fields.push((
                "mode".into(),
                json!(if config.get("http_poll").is_some_and(|v| !v.is_null()) {
                    "http_poll"
                } else {
                    "shell"
                }),
            ));
            // Older persisted diagnostics predate credential scrubbing.
            if config
                .get("last_errors_version")
                .and_then(Value::as_u64)
                .is_some_and(|v| v >= 1)
            {
                if let Some(errors) = config.get("last_errors") {
                    fields.push(("last_errors".into(), sanitize::value(errors, secrets, 0)));
                }
                if let Some(output) = config.get("last_poll_output") {
                    fields.push((
                        "last_poll_output".into(),
                        sanitize::value(output, secrets, 0),
                    ));
                }
            }
        }
    }
    Json(Detail {
        id: row.id,
        kind: row.kind.clone(),
        status: derive_status(&row.kind, config),
        fields,
        content_withheld: secrets.is_err(),
    })
    .into_response()
}
