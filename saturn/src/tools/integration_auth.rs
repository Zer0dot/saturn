//! Shared auth + event-target helpers for integration-mutating tools.

use super::{Args, ToolContext, ToolOut, ToolResult};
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
        db::NewCallback {
            question: Some(&question),
            purpose: Some(purpose),
            purpose_ref: Some(integration_id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent_id.to_string()), None, 3600)
        },
    )
    .await?;
    // The UI needs the callback row before it receives the credential prompt.
    events::emit(events, SystemEvent::callback_created(&callback));
    events::emit(
        events,
        SystemEvent::ask_user(agent_id, agent_title, &callback),
    );
    Ok(callback.id)
}

pub fn parse_integration_id_arg(args: &Value) -> Result<&str, ToolResult> {
    args.nonempty_str("integration_id")
        .map_err(|error| ToolResult::Error(error.0))
}

/// Checks integration kind matches expected (kinds share one id namespace).
pub fn require_kind(integration: &db::Integration, expected: &str) -> Result<(), ToolResult> {
    if integration.kind != expected {
        return Err(ToolResult::Error(kind_mismatch(integration, expected)));
    }
    Ok(())
}

fn kind_mismatch(integration: &db::Integration, expected: &str) -> String {
    format!(
        "Integration '{}' is kind '{}', not '{}'",
        integration.id, integration.kind, expected
    )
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

fn is_creator(integration: &db::Integration, agent_id: &str) -> bool {
    integration.created_by_kind == "agent" && integration.created_by_id == agent_id
}

/// Authorizes a mutation: caller must be the creator or currently attached.
pub async fn require_integration_owner_or_attached(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> Result<(), String> {
    if is_creator(integration, caller_agent_id) {
        return Ok(());
    }
    authorize_and_target(pool, caller_agent_id, integration)
        .await
        .map(drop)
}

/// Rows of `kind` the caller created or is attached to, with whether the
/// caller created each; `creator_only` keeps only the created ones.
pub(super) async fn visible_integrations(
    ctx: &ToolContext<'_>,
    kind: &str,
    args: &Value,
) -> Result<Vec<(db::Integration, bool)>, super::ToolError> {
    let creator_only = args.bool_or("creator_only", false);
    let rows = db::list_integrations_of_kind_visible_to_agent(ctx.pool, kind, ctx.agent_id).await?;
    let rows = rows.into_iter().map(|row| {
        let created = is_creator(&row, ctx.agent_id);
        (row, created)
    });
    Ok(rows
        .filter(|(_, created)| *created || !creator_only)
        .collect())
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

/// The caller when attached, else the first attached agent, else the caller.
fn event_target(agents: &[db::Agent], caller_agent_id: &str) -> String {
    let attached = agents.iter().find(|a| a.id == caller_agent_id);
    attached
        .or(agents.first())
        .map_or(caller_agent_id, |agent| &agent.id)
        .to_string()
}

/// Representative `agent_id` for the Updated/Deleted event.
pub async fn integration_target_for_event(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> String {
    match db::get_agents_for_integration(pool, &integration.id).await {
        Ok(agents) => event_target(&agents, caller_agent_id),
        Err(_) => caller_agent_id.to_string(),
    }
}

/// Authorizes the mutation and picks the event target in one attached-agents
/// fetch. `Err` carries the caller-facing denial.
async fn authorize_and_target(
    pool: &sqlx::SqlitePool,
    caller_agent_id: &str,
    integration: &db::Integration,
) -> Result<String, String> {
    let is_creator = is_creator(integration, caller_agent_id);
    let agents = match db::get_agents_for_integration(pool, &integration.id).await {
        Ok(a) => a,
        Err(e) if is_creator => {
            tracing::warn!(error = %e, "authorize_and_target: agent fetch failed; creator target falls back to caller");
            return Ok(caller_agent_id.to_string());
        }
        Err(e) => return Err(format!("DB error checking integration auth: {}", e)),
    };
    if !is_creator && !agents.iter().any(|a| a.id == caller_agent_id) {
        return Err(format!(
            "You are not authorized to mutate integration '{}': you are not the creator and not currently attached.",
            integration.id
        ));
    }
    Ok(event_target(&agents, caller_agent_id))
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

/// Shared detach-or-delete state machine for schedule/watcher/http tools.
/// `on_delete` runs after a successful row delete, before the shared
/// teardown; its entries extend the success payload.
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
    detach_or_delete(ctx, args, kind, copy, on_delete)
        .await
        .into()
}

async fn detach_or_delete<F, Fut>(
    ctx: &ToolContext<'_>,
    args: &Value,
    kind: &str,
    copy: &DeleteCopy,
    on_delete: F,
) -> ToolOut
where
    F: Fn(db::Integration) -> Fut,
    Fut: Future<Output = Map<String, Value>>,
{
    let integration_id = args.nonempty_str("integration_id")?;
    let integration = db::get_integration(ctx.pool, integration_id)
        .await?
        .ok_or_else(|| format!("{} '{}' not found", copy.noun, integration_id))?;
    if integration.kind != kind {
        return Err(kind_mismatch(&integration, kind).into());
    }
    // Pick the event target before detaching: the row may be gone after.
    let event_agent_id = authorize_and_target(ctx.pool, ctx.agent_id, &integration).await?;
    let outcome = db::detach_or_delete_integration(ctx.pool, ctx.agent_id, integration_id).await?;
    let actor = IntegrationActor::Agent(ctx.agent_id.to_string());
    let note = match outcome {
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
            let extra = copy.detach_extra.clone();
            return Ok(delete_payload(
                "detached",
                integration_id,
                copy.note_detached,
                extra,
            ));
        }
        DetachOutcome::DetachedAndDeleted => copy.note_deleted_last,
        // A creator who is not attached still runs the full delete.
        DetachOutcome::NotAttached if is_creator(&integration, ctx.agent_id) => {
            match db::delete_integration(ctx.pool, integration_id).await {
                Ok(true) => copy.note_deleted_creator_orphan,
                Ok(false) => {
                    return Err(format!(
                        "{} '{}' could not be deleted (already gone?)",
                        copy.noun, integration_id
                    )
                    .into())
                }
                Err(e) => return Err(format!("DB error during delete: {}", e).into()),
            }
        }
        DetachOutcome::NotAttached => {
            return Err(format!(
                "You are not attached to {} '{}' and not the creator.",
                copy.noun_lower, integration_id
            )
            .into())
        }
    };
    let extra = on_delete(integration.clone()).await;
    let handles = TeardownHandles::from_tool(ctx);
    teardown_deleted_integration(
        &handles,
        &integration,
        event_agent_id,
        actor,
        copy.reap_credentials,
    )
    .await;
    Ok(delete_payload("deleted", integration_id, note, extra))
}

fn delete_payload(
    status: &str,
    integration_id: &str,
    note: &str,
    extra: Map<String, Value>,
) -> Value {
    let mut payload = json!({"status": status, "integration_id": integration_id, "note": note});
    payload
        .as_object_mut()
        .expect("object literal")
        .extend(extra);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::pool;
    use crate::tools::dispatch::fixture::Fixture;
    use tokio::sync::broadcast::error::TryRecvError;

    #[tokio::test]
    async fn credential_callback_row_and_ordered_events_share_identity() {
        let pool = pool().await;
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
        let pool = pool().await;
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

    impl Fixture {
        async fn create(&self, kind: &str, creator: &str, config: Value) -> String {
            let config = config.to_string();
            let title = uuid::Uuid::new_v4().to_string();
            let new = db::NewAttachedIntegration::by_agent(kind, &title, &config, creator);
            db::create_attached_integration(&self.pool, &new)
                .await
                .unwrap()
                .id
        }

        async fn delete(&self, agent_id: &str, tool: &str, id: &str) -> ToolOut {
            self.run(agent_id, tool, json!({ "integration_id": id }))
                .await
        }

        /// Deletes as `delete` and returns the one event it emitted.
        async fn delete_event(&self, agent_id: &str, tool: &str, id: &str) -> (ToolOut, Value) {
            let mut events = self.events.subscribe();
            let result = self.delete(agent_id, tool, id).await;
            let event = json!(events.try_recv().unwrap());
            assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
            (result, event)
        }

        async fn exists(&self, id: &str) -> bool {
            db::get_integration(&self.pool, id).await.unwrap().is_some()
        }
    }

    struct DeleteCase {
        kind: &'static str,
        tool: &'static str,
        noun: &'static str,
        detached: &'static str,
        last: &'static str,
        orphan: &'static str,
    }

    const DELETES: [DeleteCase; 3] = [
        DeleteCase {
            kind: "watcher",
            tool: "delete_watcher",
            noun: "Watcher",
            detached: "You are no longer attached. The watcher continues for other agents still attached.",
            last: "Watcher deleted (you were the last agent attached).",
            orphan: "Watcher deleted (you were the creator; you weren't attached but no one else was either).",
        },
        DeleteCase {
            kind: "schedule",
            tool: "delete_schedule",
            noun: "Schedule",
            detached: "You are no longer attached. The schedule continues to fire for other agents still attached.",
            last: "Schedule deleted (you were the last agent attached).",
            orphan: "Schedule deleted (you were the creator; you weren't attached but no one else was either).",
        },
        DeleteCase {
            kind: "http",
            tool: "delete_http_integration",
            noun: "HTTP integration",
            detached: "You are no longer attached. The HTTP integration continues to work for other agents still attached.",
            last: "HTTP integration deleted (you were the last agent attached).",
            orphan: "HTTP integration deleted (you were the creator; you weren't attached but no one else was either).",
        },
    ];

    fn payload(case: &DeleteCase, status: &str, id: &str, note: &str) -> Value {
        let mut payload = json!({"status": status, "integration_id": id, "note": note});
        if case.kind == "http" {
            payload["credential_deleted"] = Value::Null;
            payload["credential_kept_reason"] = Value::Null;
        }
        payload
    }

    fn deleted_event(case: &DeleteCase, id: &str, target: &str, by: &str) -> Value {
        json!(SystemEvent::IntegrationDeleted {
            id: id.into(),
            agent_id: target.into(),
            kind: case.kind.into(),
            by: IntegrationActor::Agent(by.into()),
        })
    }

    #[tokio::test]
    async fn delete_tools_detach_delete_or_deny_by_attachment_and_creator() {
        let f = Fixture::new().await;
        let creator = crate::test_support::agent(&f.pool, "creator").await.id;
        let peer = crate::test_support::agent(&f.pool, "peer").await.id;
        let stranger = crate::test_support::agent(&f.pool, "stranger").await.id;
        let owner = db::create_user(&f.pool, "owner").await.unwrap().id;
        for (i, case) in DELETES.iter().enumerate() {
            let missing = f.run(&creator, case.tool, json!({})).await;
            assert_eq!(missing, Err("Missing or empty 'integration_id'".into()));
            let unknown = f.delete(&creator, case.tool, "nope").await;
            assert_eq!(
                unknown,
                Err(format!("{} 'nope' not found", case.noun).into())
            );

            let other_kind = DELETES[(i + 1) % 3].kind;
            let id = f.create(other_kind, &creator, json!({})).await;
            let expected = format!(
                "Integration '{id}' is kind '{other_kind}', not '{}'",
                case.kind
            );
            assert_eq!(
                f.delete(&creator, case.tool, &id).await,
                Err(expected.into())
            );
            assert!(f.exists(&id).await);

            let id = f.create(case.kind, &creator, json!({})).await;
            let expected = format!(
                "You are not authorized to mutate integration '{id}': you are not the creator and not currently attached."
            );
            assert_eq!(
                f.delete(&stranger, case.tool, &id).await,
                Err(expected.into())
            );
            assert!(f.exists(&id).await);

            db::create_agent_integration(&f.pool, &peer, &id)
                .await
                .unwrap();
            let detached = payload(case, "detached", &id, case.detached);
            let event = json!(SystemEvent::IntegrationDetached {
                id: id.clone(),
                agent_id: peer.clone(),
                kind: case.kind.into(),
                by: IntegrationActor::Agent(peer.clone()),
            });
            assert_eq!(
                f.delete_event(&peer, case.tool, &id).await,
                (Ok(detached), event),
                "{}",
                case.tool
            );
            let attached = db::get_agents_for_integration(&f.pool, &id).await.unwrap();
            assert_eq!(
                attached.iter().map(|a| &a.id).collect::<Vec<_>>(),
                [&creator]
            );

            let name = format!("cred-{}", case.kind);
            let credential = db::create_credential(&f.pool, &owner, &name, vec![0; 16]);
            let credential = credential.await.unwrap().id;
            let refs = json!({"credential_refs": [{"source_credential_id": credential}]});
            let id = f.create(case.kind, &creator, refs).await;
            let last = payload(case, "deleted", &id, case.last);
            let event = deleted_event(case, &id, &creator, &creator);
            assert_eq!(
                f.delete_event(&creator, case.tool, &id).await,
                (Ok(last), event),
                "{}",
                case.tool
            );
            assert!(!f.exists(&id).await);
            let kept = db::get_credential(&f.pool, &credential).await.unwrap();
            assert_eq!(kept.is_none(), case.kind == "watcher", "{}", case.tool);

            // An unattached creator's delete is announced to an attached peer.
            for target in [&creator, &peer] {
                let orphan = db::create_integration(
                    &f.pool,
                    case.kind,
                    case.kind,
                    "orphan",
                    "{}",
                    false,
                    "self_only",
                    "agent",
                    &creator,
                );
                let id = orphan.await.unwrap().id;
                if target == &peer {
                    db::create_agent_integration(&f.pool, &peer, &id)
                        .await
                        .unwrap();
                }
                let deleted = payload(case, "deleted", &id, case.orphan);
                let event = deleted_event(case, &id, target, &creator);
                assert_eq!(
                    f.delete_event(&creator, case.tool, &id).await,
                    (Ok(deleted), event),
                    "{}",
                    case.tool
                );
                assert!(!f.exists(&id).await);
            }
        }
    }

    #[tokio::test]
    async fn list_tools_report_config_mark_created_rows_and_filter_on_creator_only() {
        let f = Fixture::new().await;
        let me = crate::test_support::agent(&f.pool, "me").await.id;
        let other = crate::test_support::agent(&f.pool, "other").await.id;
        let watcher = json!({
            "poll_command": "poll", "interval_seconds": 7, "on_fire_message": "fired",
            "timeout_seconds": 35, "description": "watches",
        });
        let schedule = json!({"cron": "0 0 9 * * *", "message": "morning"});
        let http = json!({
            "url": "https://u.example.invalid", "method": "PUT", "tool_name": "put_it",
            "tool_description": "puts", "auth_kind": "bearer", "credential_status": "set",
        });
        for (kind, tool, key, config, fields) in [
            (
                "watcher",
                "list_watchers",
                "watchers",
                &watcher,
                json!({
                    "poll_command": "poll", "interval_seconds": 7, "on_fire_message": "fired",
                    "timeout_seconds": 35, "description": "watches", "mode": "shell",
                    "attached_agents": [{"id": me, "name": "me", "status": "idle"}],
                }),
            ),
            (
                "schedule",
                "list_schedules",
                "schedules",
                &schedule,
                json!({
                    "cron": "0 0 9 * * *", "message": "morning", "target_agent_ids": [me],
                }),
            ),
            ("http", "list_http_integrations", "integrations", &http, {
                let mut row = http.clone();
                row["target_agent_ids"] = json!([me]);
                row["response_mode"] = json!("inline");
                row["max_response_bytes"] = json!(2097152);
                row["artifact_owner_id"] = Value::Null;
                row
            }),
        ] {
            let created = f.create(kind, &me, config.clone()).await;
            let attached = f.create(kind, &other, json!({})).await;
            db::create_agent_integration(&f.pool, &me, &attached)
                .await
                .unwrap();
            f.create(kind, &other, json!({})).await;

            let all = f.run(&me, tool, json!({})).await.unwrap();
            let mine = f
                .run(&me, tool, json!({"creator_only": true}))
                .await
                .unwrap();
            assert_eq!(
                (&all["count"], &mine["count"]),
                (&json!(2), &json!(1)),
                "{tool}"
            );
            let row = &mine[key][0];
            assert_eq!(row["integration_id"], created, "{tool}");
            assert_eq!(row["is_creator"], true, "{tool}");
            for (name, value) in fields.as_object().unwrap() {
                assert_eq!(&row[name], value, "{tool} {name}");
            }
            let rows = all[key].as_array().unwrap();
            assert!(rows.contains(row), "{tool}");
            let shared = rows.iter().find(|r| r["integration_id"] == attached);
            let shared = shared.unwrap();
            assert_eq!(shared["is_creator"], false, "{tool}");
            // An unreadable watcher or schedule config is reported, not hidden.
            assert_eq!(shared["error"].is_string(), kind != "http", "{tool}");
        }
    }
}
