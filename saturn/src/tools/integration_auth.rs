//! Shared auth + event-target helpers for integration-mutating tools.
//!
//! Takes primitives, not `ToolContext`, so auth logic stays unit-testable.

use super::ToolResult;
use crate::db;
use serde_json::Value;

/// Parses `integration_id`, erroring via `ToolResult` if missing/empty.
pub fn parse_integration_id_arg(args: &Value) -> Result<&str, ToolResult> {
    match args.get("integration_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(ToolResult::Error(
            "Missing or empty 'integration_id'".into(),
        )),
    }
}

/// Checks integration kind matches expected (kinds share one id namespace).
pub fn require_kind(integration: &db::Integration, expected: &str) -> Result<(), ToolResult> {
    if integration.kind != expected {
        return Err(ToolResult::Error(format!(
            "Integration '{}' is kind '{}', not '{}'",
            integration.id, integration.kind, expected
        )));
    }
    Ok(())
}

/// Best-effort purge of unprocessed `[trigger:<kind>:<id>]` inbox messages
/// after deletion; queued fires must not land post-delete. Failures just log.
pub async fn purge_pending_trigger_messages(
    pool: &sqlx::SqlitePool,
    trigger_kind: &str,
    integration_id: &str,
) {
    match db::delete_pending_trigger_messages(pool, trigger_kind, integration_id).await {
        Ok(n) if n > 0 => tracing::info!(
            integration_id = %integration_id,
            purged = n,
            "delete_{}: purged pending inbox messages",
            trigger_kind
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            integration_id = %integration_id,
            error = %e,
            "delete_{}: failed to purge pending inbox messages (best effort)",
            trigger_kind
        ),
    }
}

/// Authorizes a mutation: caller must be the creator or currently attached.
pub async fn require_integration_owner_or_attached(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> Result<(), String> {
    let is_creator =
        integration.created_by_kind == "agent" && integration.created_by_id == caller_agent_id;
    if is_creator {
        return Ok(());
    }
    match db::get_agents_for_integration(pool, &integration.id).await {
        Ok(agents) => {
            if agents.iter().any(|a| a.id == caller_agent_id) {
                Ok(())
            } else {
                Err(format!(
                    "You are not authorized to mutate integration '{}': you are not the creator and not currently attached.",
                    integration.id
                ))
            }
        }
        Err(e) => Err(format!("DB error checking integration auth: {}", e)),
    }
}

/// Deletes credentials orphaned by a just-deleted integration. Call AFTER
/// the row is removed so [`db::credential_is_referenced`] excludes it and
/// shared credentials survive; a lookup miss just skips that id.
pub async fn reap_unreferenced_credentials_for_integration(
    pool: &sqlx::SqlitePool,
    integration: &db::Integration,
) -> usize {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = integration.credential_id.clone() {
        ids.push(id);
    }
    // http single-credential link: resolve name → id.
    if let Some(name) = integration
        .config
        .get("credential_lookup_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(Some(id)) = db::get_credential_id_by_name(pool, name).await {
            ids.push(id);
        }
    }
    // watcher N-credential links: prefer the id, fall back to name → id.
    if let Some(refs) = integration
        .config
        .get("credential_refs")
        .and_then(|v| v.as_array())
    {
        for r in refs {
            if let Some(id) = r.get("source_credential_id").and_then(|v| v.as_str()) {
                ids.push(id.to_string());
            } else if let Some(name) = r.get("source_credential_name").and_then(|v| v.as_str()) {
                if let Ok(Some(id)) = db::get_credential_id_by_name(pool, name).await {
                    ids.push(id);
                }
            }
        }
    }
    ids.sort();
    ids.dedup();

    let mut reaped = 0usize;
    for id in &ids {
        if matches!(
            crate::tools::delete_http_integration::maybe_delete_credential(
                pool,
                true,
                Some(id),
                &integration.id,
            )
            .await,
            crate::tools::delete_http_integration::CredentialOutcome::Deleted
        ) {
            reaped += 1;
        }
    }
    tracing::debug!(integration_id = %integration.id, reaped, "reaped unreferenced credentials after integration delete");
    reaped
}

/// Representative `agent_id` for the Updated/Deleted event: prefers the
/// caller, else the first attached agent.
pub async fn integration_target_for_event(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> String {
    if let Ok(agents) = db::get_agents_for_integration(pool, &integration.id).await {
        if agents.iter().any(|a| a.id == caller_agent_id) {
            return caller_agent_id.to_string();
        }
        if let Some(first) = agents.first() {
            return first.id.clone();
        }
    }
    caller_agent_id.to_string()
}
