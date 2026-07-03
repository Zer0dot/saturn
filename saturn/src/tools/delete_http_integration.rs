//! `delete_http_integration` agent tool.
//!
//! Detaches the caller; if no agents remain attached, also deletes the integration row (matches
//! schedule/watcher semantics). Auth: creator or currently-attached only. Optional
//! `also_delete_credential_if_unreferenced` (off by default) also drops the credential when
//! unreferenced elsewhere (FK or `credential_lookup_name`).

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, parse_integration_id_arg, require_integration_owner_or_attached,
    require_kind,
};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("delete_http_integration")
        .with_description(
            "Remove yourself from an HTTP integration. If no other agents are attached after \
             you detach, the integration is fully deleted. If other agents are still attached, \
             only your hook is severed and the integration keeps working for them. Auth: you \
             must be the creator OR currently attached. \
             \
             Pass `also_delete_credential_if_unreferenced=true` to also delete the integration's \
             credential when no other integration still references it (the integration could \
             share its credential with a sibling — e.g. the Telegram setup shares a single \
             TELEGRAM_BOT_TOKEN across watcher + HTTP integration). Default false.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "The HTTP integration's ID (from list_http_integrations)."
                },
                "also_delete_credential_if_unreferenced": {
                    "type": "boolean",
                    "description": "If true, after the integration is deleted, also delete its credential row (only if no other integration references it via FK or credential_lookup_name). Default false."
                }
            },
            "required": ["integration_id"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let integration_id = match parse_integration_id_arg(args) {
        Ok(id) => id,
        Err(e) => return e,
    };
    let also_delete_credential = args
        .get("also_delete_credential_if_unreferenced")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(format!("HTTP integration '{}' not found", integration_id))
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if let Err(e) = require_kind(&integration, "http") {
        return e;
    }

    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    let credential_id = integration.credential_id.clone();
    let event_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;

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
                    let cred_outcome = maybe_delete_credential(
                        ctx.pool,
                        also_delete_credential,
                        credential_id.as_deref(),
                        integration_id,
                    )
                    .await;
                    events::emit(
                        ctx.events,
                        SystemEvent::IntegrationDeleted {
                            id: integration_id.to_string(),
                            agent_id: event_agent_id,
                            kind: "http".to_string(),
                            by: actor,
                        },
                    );
                    return ToolResult::Success(success_payload(
                        "deleted",
                        integration_id,
                        "HTTP integration deleted (you were the creator; you weren't attached but no one else was either).",
                        cred_outcome,
                    ));
                }
                Ok(false) => {
                    return ToolResult::Error(format!(
                        "HTTP integration '{}' could not be deleted (already gone?)",
                        integration_id
                    ))
                }
                Err(e) => return ToolResult::Error(format!("DB error during delete: {}", e)),
            }
        }
        return ToolResult::Error(format!(
            "You are not attached to HTTP integration '{}' and not the creator.",
            integration_id
        ));
    }

    match outcome {
        DetachOutcome::Detached => {
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDetached {
                    id: integration_id.to_string(),
                    agent_id: ctx.agent_id.to_string(),
                    kind: "http".to_string(),
                    by: actor,
                },
            );
            // Bare detach keeps the credential — integration row still in use elsewhere.
            ToolResult::Success(success_payload(
                "detached",
                integration_id,
                "You are no longer attached. The HTTP integration continues to work for other agents still attached.",
                CredentialOutcome::NotApplicable,
            ))
        }
        DetachOutcome::DetachedAndDeleted => {
            let cred_outcome = maybe_delete_credential(
                ctx.pool,
                also_delete_credential,
                credential_id.as_deref(),
                integration_id,
            )
            .await;
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDeleted {
                    id: integration_id.to_string(),
                    agent_id: event_agent_id,
                    kind: "http".to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(success_payload(
                "deleted",
                integration_id,
                "HTTP integration deleted (you were the last agent attached).",
                cred_outcome,
            ))
        }
        DetachOutcome::NotAttached => unreachable!("handled above"),
    }
}

/// Outcome of the optional credential-deletion step; `pub` for unit testing
/// without a full ToolContext.
#[derive(Debug, PartialEq, Eq)]
pub enum CredentialOutcome {
    /// Flag was false, integration only detached, or it had no credential.
    NotApplicable,
    /// Credential had no remaining references; row removed.
    Deleted,
    /// Other integrations still reference the credential; kept.
    KeptStillReferenced,
}

/// Decides whether to delete the credential after an HTTP-integration delete
/// (takes `&SqlitePool`, not `&ToolContext`, so it's unit-testable standalone).
/// `excluding_integration_id` skips the just-deleted integration in the check.
pub async fn maybe_delete_credential(
    pool: &sqlx::SqlitePool,
    flag: bool,
    credential_id: Option<&str>,
    excluding_integration_id: &str,
) -> CredentialOutcome {
    if !flag {
        return CredentialOutcome::NotApplicable;
    }
    let cred_id = match credential_id {
        Some(c) => c,
        None => return CredentialOutcome::NotApplicable,
    };
    match db::credential_is_referenced(pool, cred_id, Some(excluding_integration_id)).await {
        Ok(true) => CredentialOutcome::KeptStillReferenced,
        Ok(false) => match db::delete_credential(pool, cred_id).await {
            Ok(_) => CredentialOutcome::Deleted,
            // Delete failure: treated as kept (integration delete already
            // succeeded); logged.
            Err(e) => {
                tracing::warn!(
                    credential_id = %cred_id,
                    error = %e,
                    "delete_http_integration: integration deleted but credential cleanup failed"
                );
                CredentialOutcome::KeptStillReferenced
            }
        },
        Err(e) => {
            tracing::warn!(
                credential_id = %cred_id,
                error = %e,
                "delete_http_integration: credential refcount check failed; credential left in place"
            );
            CredentialOutcome::KeptStillReferenced
        }
    }
}

fn success_payload(
    status: &str,
    integration_id: &str,
    note: &str,
    cred: CredentialOutcome,
) -> Value {
    let (cred_deleted, cred_reason) = match cred {
        CredentialOutcome::NotApplicable => (Value::Null, Value::Null),
        CredentialOutcome::Deleted => (json!(true), Value::Null),
        CredentialOutcome::KeptStillReferenced => (
            json!(false),
            json!("still referenced by other integrations"),
        ),
    };
    json!({
        "status": status,
        "integration_id": integration_id,
        "note": note,
        "credential_deleted": cred_deleted,
        "credential_kept_reason": cred_reason,
    })
}
