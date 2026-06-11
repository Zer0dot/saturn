//! Shared auth + event-target helpers for integration-mutating tools.
//!
//! Kind-agnostic — used by schedule, watcher, and HTTP-integration CRUD.
//! Takes primitives (not `ToolContext`) so the auth rule can be unit-tested
//! without building the full executor context.

use crate::db;

/// Authorize an integration mutation: caller must be the creator OR currently
/// attached. Returns the error message string when denied so callers wrap it
/// into the appropriate `ToolResult::Error` variant.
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

/// Reap every credential a now-deleted integration referenced that no longer
/// has any *other* referencer. Takes `(pool, &Integration)` (no `ToolContext`)
/// so it stays unit-testable. Call it AFTER the integration row is removed:
/// [`db::credential_is_referenced`] excludes this integration's id, so a
/// just-orphaned credential is deleted while one still held by a sibling
/// (http `credential_lookup_name`, another watcher's ref, or the owning MCP
/// integration) is kept. Without this, deleting a watcher/http left its
/// `watcher:<id>:…` credential stranded forever — the confirmed orphan leak.
/// Best-effort: a lookup miss just skips that id (a kept credential is benign,
/// never corruption). Returns the count actually deleted.
pub async fn reap_unreferenced_credentials_for_integration(
    pool: &sqlx::SqlitePool,
    integration: &db::Integration,
) -> usize {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = integration.credential_id.clone() {
        ids.push(id);
    }
    // http single-credential link, resolved name → id.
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

/// Pick a representative `agent_id` for the IntegrationUpdated/Deleted event.
/// Prefer the caller (most relevant subscriber); fall back to the first
/// attached agent so the visualizer can still locate which card to refresh.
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
