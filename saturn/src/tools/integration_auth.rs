//! Shared auth + event-target helpers for integration-mutating tools.
//!
//! Takes primitives, not `ToolContext`, so auth logic stays unit-testable.

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use serde_json::{json, Map, Value};
use std::future::Future;
use tokio::sync::broadcast;

pub(super) async fn request_integration_credential(
    pool: &sqlx::SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    agent_title: &str,
    integration_id: &str,
    purpose: db::CredentialPurpose,
    question: String,
) -> Result<String, sqlx::Error> {
    let purpose = purpose.as_str();
    let callback = db::create_callback(
        pool,
        &db::MessageSender::Agent(agent_id.to_string()),
        None,
        3600,
        None,
        Some(&question),
        None,
        None,
        Some(purpose),
        Some(integration_id),
    )
    .await?;
    let callback_id = callback.id;

    // The UI needs the callback row before it receives the credential prompt.
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback_id.clone(),
            from: agent_id.to_string(),
            to: "user".into(),
        },
    );
    events::emit(
        events,
        SystemEvent::AgentAskUser {
            agent_id: agent_id.to_string(),
            agent_title: agent_title.to_string(),
            callback_id: callback_id.clone(),
            question,
            options: Vec::new(),
            sub_questions: Vec::new(),
            target_user: None,
            purpose: Some(purpose.to_string()),
        },
    );
    Ok(callback_id)
}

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

/// Creates an integration attached to `new.agent_id`, then announces it.
pub async fn create_attached_integration(
    pool: &sqlx::SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    new: db::NewAttachedIntegration<'_>,
    by: IntegrationActor,
) -> Result<db::Integration, sqlx::Error> {
    let row = db::create_attached_integration(pool, &new).await?;
    events::emit(
        events,
        SystemEvent::IntegrationCreated {
            id: row.id.clone(),
            agent_id: new.agent_id.to_string(),
            kind: row.kind.clone(),
            by,
        },
    );
    Ok(row)
}

/// Runtime handles every integration delete path needs for teardown.
pub struct TeardownHandles<'a> {
    pub pool: &'a sqlx::SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub watcher: &'a crate::watcher::WatcherRuntime,
    pub mcp: &'a crate::mcp::McpSupervisor,
    pub credential_key: &'a crate::credentials::CredentialKey,
}

impl<'a> TeardownHandles<'a> {
    pub fn from_tool(ctx: &'a ToolContext<'_>) -> Self {
        Self {
            pool: ctx.pool,
            events: ctx.events,
            watcher: ctx.watcher_runtime,
            mcp: ctx.mcp,
            credential_key: ctx.credential_key,
        }
    }
}

/// Cleanup after an integration row is deleted: optional credential reap,
/// stop its poll / MCP child, drop queued trigger fires, emit the event.
pub async fn teardown_deleted_integration(
    handles: &TeardownHandles<'_>,
    row: &db::Integration,
    agent_id: String,
    by: IntegrationActor,
    reap_credentials: bool,
) {
    if reap_credentials {
        reap_unreferenced_credentials_for_integration(handles.pool, row).await;
    }
    match row.kind.as_str() {
        "watcher" => handles.watcher.cancel(&row.id),
        "mcp" => {
            handles.mcp.deregister(&row.id).await;
            crate::mcp::remote::oauth::forget(handles.pool, handles.credential_key, &row.id).await;
        }
        _ => {}
    }
    if matches!(row.kind.as_str(), "watcher" | "schedule" | "webhook") {
        purge_pending_trigger_messages(handles.pool, &row.kind, &row.id).await;
    }
    events::emit(
        handles.events,
        SystemEvent::IntegrationDeleted {
            id: row.id.clone(),
            agent_id,
            kind: row.kind.clone(),
            by,
        },
    );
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
    /// Reap credentials left unreferenced once the row is deleted.
    pub reap_credentials: bool,
}

/// Shared detach-or-delete state machine for schedule/watcher/http tools:
/// parse id → fetch row → kind check → authorize (single attached-agents
/// fetch, also yields the event target) → detach-or-delete → emit + reply.
/// `on_delete` runs after a successful row delete (both delete paths) for
/// per-kind cleanup before the shared teardown; its returned entries extend
/// the success payload (the http credential-outcome fields).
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
                    let extra = on_delete(integration.clone()).await;
                    teardown_deleted_integration(
                        &TeardownHandles::from_tool(ctx),
                        &integration,
                        event_agent_id,
                        actor,
                        copy.reap_credentials,
                    )
                    .await;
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
            let extra = on_delete(integration.clone()).await;
            teardown_deleted_integration(
                &TeardownHandles::from_tool(ctx),
                &integration,
                event_agent_id,
                actor,
                copy.reap_credentials,
            )
            .await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;
    use tokio::sync::broadcast::error::TryRecvError;

    async fn callback_pool() -> sqlx::SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn credential_callback_row_and_ordered_events_share_identity() {
        let pool = callback_pool().await;
        let (events, mut received) = broadcast::channel(4);
        let question = "Provide the credential";
        for purpose in [
            db::CredentialPurpose::Integration,
            db::CredentialPurpose::Mcp,
            db::CredentialPurpose::Watcher,
        ] {
            let callback_id = request_integration_credential(
                &pool,
                &events,
                "agent-1",
                "Agent One",
                "integration-1",
                purpose,
                question.into(),
            )
            .await
            .unwrap();
            let SystemEvent::CallbackCreated { id, from, to } = received.try_recv().unwrap() else {
                panic!("expected callback-created event first");
            };
            assert_eq!(id, callback_id);
            assert_eq!(from, "agent-1");
            assert_eq!(to, "user");
            let row = db::get_callback(&pool, &id).await.unwrap().unwrap();
            assert_eq!(row.kind, db::CallbackKind::Credential);
            assert_eq!(row.asker.id(), Some("agent-1"));
            assert_eq!(row.status, db::CallbackStatus::Pending);
            assert_eq!(row.expected_wait_secs, 3600);
            assert_eq!(row.purpose.as_deref(), Some(purpose.as_str()));
            assert_eq!(row.purpose_ref.as_deref(), Some("integration-1"));
            assert!(row.to_agent.is_none() && row.target_user_id.is_none());
            assert!(row.options.is_none() && row.sub_questions.is_none());
            let SystemEvent::AgentAskUser {
                callback_id: prompted_id,
                agent_id,
                agent_title,
                question: prompted_question,
                purpose: prompted_purpose,
                options,
                sub_questions,
                target_user,
            } = received.try_recv().unwrap()
            else {
                panic!("expected credential prompt second");
            };
            assert_eq!(prompted_id, id);
            assert_eq!(agent_id, from);
            assert_eq!(agent_title, "Agent One");
            assert_eq!(prompted_question, question);
            assert_eq!(row.question.as_deref(), Some(prompted_question.as_str()));
            assert_eq!(prompted_purpose, row.purpose);
            assert!(options.is_empty() && sub_questions.is_empty() && target_user.is_none());
            assert!(matches!(received.try_recv(), Err(TryRecvError::Empty)));
        }
    }

    #[tokio::test]
    async fn rejected_credential_callback_insert_emits_neither_event() {
        let pool = callback_pool().await;
        sqlx::query(
            "CREATE TRIGGER reject_credential_prompt BEFORE INSERT ON callbacks \
             BEGIN SELECT RAISE(ABORT, 'prompt insert rejected'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (events, mut received) = broadcast::channel(4);
        let result = request_integration_credential(
            &pool,
            &events,
            "agent-1",
            "Agent One",
            "integration-1",
            db::CredentialPurpose::Mcp,
            "Provide the credential".into(),
        )
        .await;
        assert!(matches!(result, Err(sqlx::Error::Database(_))));
        assert!(matches!(received.try_recv(), Err(TryRecvError::Empty)));
    }
}
