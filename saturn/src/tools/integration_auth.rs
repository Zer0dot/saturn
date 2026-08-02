//! Shared auth + event-target helpers for integration-mutating tools.
//!
//! Takes primitives, not `ToolContext`, so auth logic stays unit-testable.

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use serde_json::{json, Map, Value};
use std::future::Future;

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

/// Authorizes the mutation and picks the event target in one attached-agents
/// fetch (the delete path needs both; separate fns would query twice).
/// `Ok(target)` = authorized, `Err(msg)` = denied with the caller-facing reason.
async fn authorize_and_target(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> Result<String, String> {
    let is_creator =
        integration.created_by_kind == "agent" && integration.created_by_id == caller_agent_id;
    let agents = match db::get_agents_for_integration(pool, &integration.id).await {
        Ok(a) => a,
        Err(e) if is_creator => {
            tracing::warn!(error = %e, "authorize_and_target: agent fetch failed; creator target falls back to caller");
            return Ok(caller_agent_id.to_string());
        }
        Err(e) => return Err(format!("DB error checking integration auth: {}", e)),
    };
    let is_attached = agents.iter().any(|a| a.id == caller_agent_id);
    if !is_creator && !is_attached {
        return Err(format!(
            "You are not authorized to mutate integration '{}': you are not the creator and not currently attached.",
            integration.id
        ));
    }
    let target = if is_attached {
        caller_agent_id.to_string()
    } else if let Some(first) = agents.first() {
        first.id.clone()
    } else {
        caller_agent_id.to_string()
    };
    Ok(target)
}

/// Per-kind copy for [`delete_integration_generic`]; every string that differs
/// between schedule/watcher/http lives here so shared control flow is verbatim.
pub struct DeleteCopy {
    /// Capitalized noun for error prose (`Schedule`/`Watcher`/`HTTP integration`).
    pub noun: &'static str,
    /// Lowercase noun for the not-attached error (`schedule`/`watcher`/`HTTP integration`).
    pub noun_lower: &'static str,
    /// Note on a bare detach (other agents remain attached).
    pub note_detached: &'static str,
    /// Note when the caller was the last agent attached.
    pub note_deleted_last: &'static str,
    /// Note when the caller was the creator but not attached (and alone).
    pub note_deleted_creator_orphan: &'static str,
    /// Extra payload fields on the bare-detach reply (http reports its
    /// credential outcome as null here; schedule/watcher leave it empty).
    pub detach_extra: Map<String, Value>,
}

/// Shared detach-or-delete state machine for schedule/watcher/http tools:
/// parse id → fetch row → kind check → authorize (single attached-agents
/// fetch, also yields the event target) → detach-or-delete → emit + reply.
/// `on_delete` runs after a successful row delete (both delete paths) for
/// per-kind cleanup; its returned entries extend the success payload (the
/// http credential-outcome fields).
pub async fn delete_integration_generic<F, Fut>(
    ctx: &ToolContext<'_>,
    args: &Value,
    kind: &str,
    copy: &DeleteCopy,
    on_delete: F,
) -> ToolResult
where
    F: Fn(db::Integration) -> Fut,
    Fut: Future<Output = Map<String, Value>>,
{
    let integration_id = match parse_integration_id_arg(args) {
        Ok(id) => id,
        Err(e) => return e,
    };

    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(format!("{} '{}' not found", copy.noun, integration_id))
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if let Err(e) = require_kind(&integration, kind) {
        return e;
    }

    // Single attached-agents fetch: authorization verdict + event target.
    // Computed BEFORE detach — the row may be gone after.
    let event_agent_id = match authorize_and_target(ctx.pool, ctx.agent_id, &integration).await {
        Ok(t) => t,
        Err(msg) => return ToolResult::Error(msg),
    };

    let outcome =
        match db::detach_or_delete_integration(ctx.pool, ctx.agent_id, integration_id).await {
            Ok(o) => o,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

    let actor = IntegrationActor::Agent(ctx.agent_id.to_string());

    // Creator-but-not-attached: still runs full delete for owner cleanup.
    if outcome == DetachOutcome::NotAttached {
        if integration.created_by_kind == "agent" && integration.created_by_id == ctx.agent_id {
            match db::delete_integration(ctx.pool, integration_id).await {
                Ok(true) => {
                    let extra = on_delete(integration).await;
                    events::emit(
                        ctx.events,
                        SystemEvent::IntegrationDeleted {
                            id: integration_id.to_string(),
                            agent_id: event_agent_id,
                            kind: kind.to_string(),
                            by: actor,
                        },
                    );
                    return ToolResult::Success(delete_payload(
                        "deleted",
                        integration_id,
                        copy.note_deleted_creator_orphan,
                        extra,
                    ));
                }
                Ok(false) => {
                    return ToolResult::Error(format!(
                        "{} '{}' could not be deleted (already gone?)",
                        copy.noun, integration_id
                    ))
                }
                Err(e) => return ToolResult::Error(format!("DB error during delete: {}", e)),
            }
        }
        return ToolResult::Error(format!(
            "You are not attached to {} '{}' and not the creator.",
            copy.noun_lower, integration_id
        ));
    }

    match outcome {
        DetachOutcome::Detached => {
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDetached {
                    id: integration_id.to_string(),
                    agent_id: ctx.agent_id.to_string(),
                    kind: kind.to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(delete_payload(
                "detached",
                integration_id,
                copy.note_detached,
                copy.detach_extra.clone(),
            ))
        }
        DetachOutcome::DetachedAndDeleted => {
            let extra = on_delete(integration).await;
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDeleted {
                    id: integration_id.to_string(),
                    agent_id: event_agent_id,
                    kind: kind.to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(delete_payload(
                "deleted",
                integration_id,
                copy.note_deleted_last,
                extra,
            ))
        }
        DetachOutcome::NotAttached => unreachable!("handled above"),
    }
}

/// Builds the tool-result JSON, merging any per-kind `extra` fields last.
fn delete_payload(
    status: &str,
    integration_id: &str,
    note: &str,
    extra: Map<String, Value>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("status".into(), json!(status));
    obj.insert("integration_id".into(), json!(integration_id));
    obj.insert("note".into(), json!(note));
    obj.extend(extra);
    Value::Object(obj)
}
