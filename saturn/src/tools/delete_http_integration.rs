//! `delete_http_integration` agent tool.
//!
//! Detaches the caller from an HTTP integration. If no other agents remain
//! attached, the integration row is also removed (matching the schedule /
//! watcher CRUD detach-vs-delete semantics). Auth: caller must be the
//! creator OR currently attached.
//!
//! Optional `also_delete_credential_if_unreferenced` arg cleans up the
//! credential row when no other integration still references it (FK or
//! `credential_lookup_name`). Off by default — caller-agent has the context
//! to know whether the credential was integration-specific.

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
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
    let integration_id = match args.get("integration_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'integration_id'".into()),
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
    if integration.kind != "http" {
        return ToolResult::Error(format!(
            "Integration '{}' is kind '{}', not 'http'",
            integration_id, integration.kind
        ));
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

    // Caller wasn't attached but is the creator — go through the full delete
    // path so creators can clean up integrations they targeted at someone else.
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
            // No credential cleanup on bare detach — the integration row
            // (and thus the credential) is still in use by other agents.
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

/// Outcome of the optional credential-deletion step. Shaped so the success
/// payload can express all three states without ambiguity. `pub` so tests
/// can assert on the decision without reconstructing a full `ToolContext`.
#[derive(Debug, PartialEq, Eq)]
pub enum CredentialOutcome {
    /// `also_delete_credential_if_unreferenced` was false, OR the integration
    /// was only detached (not fully deleted), OR the integration had no
    /// `credential_id`. The credential (if any) was not touched.
    NotApplicable,
    /// Flag was true, integration was deleted, and the credential had no
    /// remaining references. Credential row removed.
    Deleted,
    /// Flag was true, integration was deleted, but other integrations still
    /// reference the credential (FK or `credential_lookup_name`). Kept.
    KeptStillReferenced,
}

/// Decide whether to delete the credential after an HTTP-integration delete,
/// and (if yes) actually delete it. Pulled out as a `pub` helper taking
/// `&SqlitePool` (not `&ToolContext`) so the load-bearing branch — keep on
/// still-referenced, delete on truly orphan — is unit-testable without a
/// full executor context.
///
/// `excluding_integration_id` is the integration that was just removed from
/// the DB; passed through to `credential_is_referenced` so the helper
/// doesn't see its own about-to-vanish row (defense-in-depth — the caller
/// has already deleted it, but the explicit exclusion makes the contract
/// independent of caller ordering).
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
            // Treat a delete-failure as kept-but-still-there. Surfacing the
            // raw error here would be confusing — the integration delete
            // already succeeded; the credential is just stuck. Logged for
            // ops visibility.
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
