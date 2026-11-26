//! `delete_http_integration` agent tool.
//!
//! Detaches the caller; if no agents remain attached, also deletes the integration row (matches
//! schedule/watcher semantics). Auth: creator or currently-attached only. Optional
//! `also_delete_credential_if_unreferenced` (off by default) also drops the credential when
//! unreferenced elsewhere (FK or `credential_lookup_name`).

use super::{ToolContext, ToolResult};
use crate::db;
use crate::tools::integration_auth::{delete_integration_generic, DeleteCopy};
use genai::chat::Tool;
use serde_json::{json, Map, Value};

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
    let also_delete_credential = args
        .get("also_delete_credential_if_unreferenced")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let copy = DeleteCopy {
        noun: "HTTP integration",
        noun_lower: "HTTP integration",
        note_detached: "You are no longer attached. The HTTP integration continues to work for other agents still attached.",
        note_deleted_last: "HTTP integration deleted (you were the last agent attached).",
        note_deleted_creator_orphan: "HTTP integration deleted (you were the creator; you weren't attached but no one else was either).",
        // Bare detach keeps the credential — integration row still in use elsewhere.
        detach_extra: credential_payload(CredentialOutcome::NotApplicable),
        reap_credentials: false,
    };
    delete_integration_generic(ctx, args, "http", &copy, |integration| {
        let pool = ctx.pool;
        async move {
            let cred_outcome = maybe_delete_credential(
                pool,
                also_delete_credential,
                integration.credential_id.as_deref(),
                &integration.id,
            )
            .await;
            credential_payload(cred_outcome)
        }
    })
    .await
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

/// Credential-outcome fields merged into the generic delete payload.
fn credential_payload(cred: CredentialOutcome) -> Map<String, Value> {
    let (cred_deleted, cred_reason) = match cred {
        CredentialOutcome::NotApplicable => (Value::Null, Value::Null),
        CredentialOutcome::Deleted => (json!(true), Value::Null),
        CredentialOutcome::KeptStillReferenced => (
            json!(false),
            json!("still referenced by other integrations"),
        ),
    };
    let mut map = Map::new();
    map.insert("credential_deleted".into(), cred_deleted);
    map.insert("credential_kept_reason".into(), cred_reason);
    map
}
