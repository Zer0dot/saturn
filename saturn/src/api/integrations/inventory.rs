//! Canvas inventory is metadata, not a config/credential/test-output dump.
use super::derive_status;
use crate::api::{ApiError, AppState};
use crate::db;
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct InventoryEntry {
    id: String,
    kind: String,
    name: String,
    scope: String,
    created_by_kind: String,
    created_by_id: String,
    created_at: i64,
    agents: Vec<String>,
    status: String,
    /// Only explicitly allowlisted runtime facts; no free-form output or URL.
    diagnostics: Vec<(String, String)>,
    editable: bool,
    attach_supported: bool,
    artifact_owner_id: Option<String>,
}

#[derive(Serialize)]
struct EmbedEntry {
    id: String,
    name: String,
    kind: String,
    status: String,
    can_authorize: bool,
}

pub(super) async fn list_embeds(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let agent = db::get_agent(&state.pool, &agent_id)
        .await?
        .ok_or_else(ApiError::agent_not_found)?;
    let auth_supported = agent.status != db::AgentStatus::Terminated
        && agent.ephemeral_parent_id.is_none()
        && !crate::tools::ssrf_guard::running_on_fly()
        && crate::api::operator::has_callback_authority(&state, &headers);
    let rows = db::get_integrations_for_agent(&state.pool, &agent_id).await?;
    let entries = rows
        .into_iter()
        .map(|row| EmbedEntry {
            can_authorize: auth_supported && crate::mcp::remote::needs_authorization(&row),
            status: derive_status(&row.kind, &row.config),
            id: row.id,
            name: if row.config["common_install"]["slug"] == "bubbles" {
                match crate::tools::mcp_catalog::bubbles::validated_url(
                    row.config["server_target"].as_str().unwrap_or_default(),
                ) {
                    Ok(url) => format!("{} · {url}", row.title),
                    Err(_) => row.title,
                }
            } else {
                row.title
            },
            kind: row.kind,
        })
        .collect::<Vec<_>>();
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(entries)).into_response())
}

pub(super) async fn list_inventory(
    State(state): State<AppState>,
) -> Result<Json<Vec<InventoryEntry>>, ApiError> {
    let rows = db::list_integrations(&state.pool).await?;
    let ids = rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
    let mut associations = db::list_agents_for_integrations(&state.pool, &ids).await?;
    let entries = rows
        .into_iter()
        .map(|row| {
            let diagnostics = diagnostics(&row);
            let artifact_owner_id = row.config["artifact_owner_id"]
                .as_str()
                .filter(|_| row.config["response_mode"] == "private_artifact")
                .map(str::to_owned);
            InventoryEntry {
                agents: associations.remove(&row.id).unwrap_or_default(),
                status: derive_status(&row.kind, &row.config),
                editable: row.kind == "http",
                attach_supported: matches!(
                    row.kind.as_str(),
                    "http" | "mcp" | "schedule" | "webhook"
                ),
                artifact_owner_id,
                id: row.id,
                kind: row.kind,
                name: row.title,
                scope: row.scope,
                created_by_kind: row.created_by_kind,
                created_by_id: row.created_by_id,
                created_at: row.created_at,
                diagnostics,
            }
        })
        .collect::<Vec<_>>();
    Ok(Json(entries))
}

pub(super) fn diagnostics(row: &db::Integration) -> Vec<(String, String)> {
    let mut facts = Vec::new();
    let config = &row.config;
    if row.kind == "watcher"
        && row.created_by_kind == "agent"
        && super::slack_pair::supports_pairing(config)
        && config.get("slack_routes").is_none()
        && config["credential_refs"]
            .as_array()
            .is_some_and(|refs| refs.len() == 2)
    {
        facts.push(("slack_pairable".into(), "true".into()));
    }
    for field in ["enabled", "persistent", "priority", "ephemeral", "oneshot"] {
        if let Some(value) = config.get(field).and_then(|v| v.as_bool()) {
            facts.push((field.to_owned(), value.to_string()));
        }
    }
    for field in [
        "last_polled_at",
        "last_received_at",
        "last_triggered_at",
        "last_poll_duration_ms",
        "consecutive_errors",
        "interval_seconds",
        "timeout_seconds",
        "max_response_bytes",
    ] {
        if let Some(value) = config.get(field).and_then(|v| v.as_i64()) {
            facts.push((field.to_owned(), value.to_string()));
        }
    }
    if let Some(next) = row.next_fire_at {
        facts.push(("next_fire_at".into(), next.to_string()));
    }
    if let Some(tools) = config.get("available_tools").and_then(|v| v.as_array()) {
        facts.push(("available_tool_count".into(), tools.len().to_string()));
    }
    // Status/outcome strings must be known enum values, not arbitrary provider error text.
    if let Some(value) = config
        .get("last_poll_outcome")
        .and_then(|v| v.as_str())
        .filter(|v| {
            matches!(
                *v,
                "fired"
                    | "no_fire"
                    | "error"
                    | "timeout"
                    | "credential_error"
                    | "skipped_no_target"
                    | "skipped_no_workspace"
            )
        })
    {
        facts.push(("last_poll_outcome".into(), value.to_owned()));
    }
    if let Some(value) = config
        .get("response_mode")
        .and_then(|v| v.as_str())
        .filter(|v| matches!(*v, "inline" | "private_artifact"))
    {
        facts.push(("response_mode".into(), value.to_owned()));
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inventory_exposes_owner_only_for_private_artifact_rows() {
        let state = crate::api::demos::app_state().await;
        let agent = crate::test_support::agent(&state.pool, "owner").await;
        for mode in ["private_artifact", "inline"] {
            let config = serde_json::json!({"response_mode": mode, "artifact_owner_id": agent.id});
            let config = config.to_string();
            let new = db::NewAttachedIntegration::by_agent("http", mode, &config, &agent.id);
            db::create_attached_integration(&state.pool, &new)
                .await
                .unwrap();
        }
        let Json(entries) = list_inventory(State(state)).await.unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let expected = (entry.name == "private_artifact").then_some(agent.id.as_str());
            assert_eq!(
                entry.artifact_owner_id.as_deref(),
                expected,
                "{}",
                entry.name
            );
        }
    }
}
