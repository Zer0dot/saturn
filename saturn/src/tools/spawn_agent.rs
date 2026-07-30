//! spawn_agent tool - create new agents.

use super::{ToolContext, ToolResult};
use crate::db::{self, Callback, Message, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tracing::debug;

/// Agent-facing spawn-cap refusal: unlike `AgentCapError`'s user-facing
/// Display, points at paths an agent can take (it has no terminate tool).
pub(super) fn agent_cap_message(current: usize, max: usize) -> String {
    format!(
        "Agent cap reached: {current}/{max} persistent agents. You can't terminate agents to make \
         room (only the user can). Instead: do the task yourself, delegate to an existing agent, or \
         use an ephemeral `ask_agent` fork (doesn't count against the cap). Ask the user to free a \
         slot or raise the cap only if the work needs a new persistent agent."
    )
}

/// Resolves (request_callback, auto_terminate_after_callback); forces both
/// true for ephemeral callers so the child cascade-terminates with it,
/// otherwise passes the requested values through unchanged.
pub(super) fn resolve_cascade_flags(
    is_ephemeral: bool,
    requested_callback: bool,
    requested_auto_terminate: bool,
) -> (bool, bool) {
    if is_ephemeral {
        (true, true)
    } else {
        (requested_callback, requested_auto_terminate)
    }
}

/// Normalizes the optional `system_prompt` arg: trims, treats blank/absent as
/// `None` so a blank field never stores an empty addendum.
pub(super) fn parse_system_prompt(args: &Value) -> Option<&str> {
    args.get("system_prompt")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn tool() -> Tool {
    Tool::new("spawn_agent")
        .with_description("Create a new child agent. Use this aggressively for parallel work. Most moderate-to-complex tasks should be split across multiple agents. Use request_callback=true if you need the child to report back.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Name for the new agent"
                },
                "role": {
                    "type": "string",
                    "description": "Optional role (for discovery)"
                },
                "message": {
                    "type": "string",
                    "description": "Initial instructions for the agent"
                },
                "request_callback": {
                    "type": "boolean",
                    "description": "If true, child MUST respond back when done"
                },
                "expected_wait_secs": {
                    "type": "integer",
                    "description": "Estimated time in seconds for the child to respond. Used for reminder timing."
                },
                "idle_timeout_secs": {
                    "type": "integer",
                    "description": "Idle timeout in seconds before auto-termination. 0 = never auto-terminate (immortal). Omit for global default."
                },
                "auto_terminate_after_callback": {
                    "type": "boolean",
                    "description": "If true, the child terminates automatically after it fulfills the spawn callback. Use for one-shot workers (reviewer, test-runner, single research query) so they don't linger idle. Requires request_callback=true."
                },
                "model_tier": {
                    "type": "string",
                    "enum": ["cheap", "normal", "powerful"],
                    "description": "Model tier for the new agent. Omit for system default."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Persistent custom instructions appended to the child's system prompt on every turn (after the global addendum). Use for a durable role/persona or standing constraints the child should always follow — not for one-off task details, which belong in `message`."
                }
            },
            "required": ["title", "message"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(title) = args.get("title").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'title'".into());
    };
    // Titles are the addressable identity for ask_agent/send_message: must be
    // unique across active agents and not collide with a user display_name.
    if let Err(msg) = db::validate_agent_title(title) {
        return ToolResult::Error(msg);
    }
    if let Err(msg) = db::check_agent_name_available(ctx.pool, title).await {
        return ToolResult::Error(msg);
    }
    let Some(message) = args.get("message").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'message'".into());
    };
    let role = args.get("role").and_then(|v| v.as_str());
    let system_prompt = parse_system_prompt(args);
    let request_callback = args
        .get("request_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auto_terminate_after_callback = args
        .get("auto_terminate_after_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Ephemeral cascade: force both flags true so the child cascade-terminates
    // with its parent; must run before the validation check below.
    let (request_callback, auto_terminate_after_callback) = resolve_cascade_flags(
        ctx.ephemeral_parent_id.is_some(),
        request_callback,
        auto_terminate_after_callback,
    );
    if ctx.ephemeral_parent_id.is_some() {
        debug!(
            parent_id = %ctx.agent_id,
            "spawn_agent: ephemeral context — forcing request_callback=true + auto_terminate_after_callback=true on child"
        );
    }

    // auto_terminate is keyed off fulfilling the spawn callback; without one
    // there's nothing to fulfill, so it would silently no-op.
    if auto_terminate_after_callback && !request_callback {
        return ToolResult::Error(
            "auto_terminate_after_callback=true requires request_callback=true".into(),
        );
    }

    let sender_workstream = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.workstream,
        Ok(None) => None,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    debug!(
        parent_id = %ctx.agent_id,
        child_title = %title,
        parent_workstream = ?sender_workstream,
        "spawn_agent: inheriting workstream from parent"
    );

    let model_tier = args.get("model_tier").and_then(|v| v.as_str());
    let model = match ctx.resolved_tiers.resolve(model_tier) {
        Ok(m) => m,
        Err(e) => return ToolResult::Error(e),
    };

    let idle_timeout_secs = args.get("idle_timeout_secs").and_then(|v| v.as_i64());

    // Cap gate, same rail as POST /agents. Skipped when limits disabled or
    // caller is itself an ephemeral fork (the cap is on persistent agents).
    if ctx.limits.enabled {
        match db::check_persistent_agent_cap(ctx.pool, ctx.limits.max_persistent_agents).await {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => {
                return ToolResult::Error(format!("DB error: {}", e));
            }
            Err(db::AgentCapError::Reached { current, max }) => {
                return ToolResult::Error(agent_cap_message(current, max));
            }
        }
    }

    let agent = match db::create_agent(
        ctx.pool,
        title,
        role,
        Some(ctx.agent_id),
        idle_timeout_secs,
        system_prompt,
        Some(&model),
        // Global default reasoning effort; overridable later via config UI.
        None,
        auto_terminate_after_callback,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    // Workspace dir chowned to bash.user (isolation enabled) for sudo-free git/npm.
    if let Some(shared_dir) = ctx.shared_dir {
        let agent_dir = shared_dir
            .parent()
            .unwrap_or(std::path::Path::new("/workspace"))
            .join("agents")
            .join(&agent.id);
        if let Err(e) =
            crate::workspace::ensure_agent_owned_dir(&agent_dir, ctx.config.bash.user.as_deref())
        {
            tracing::warn!(
                "Failed to create workspace for spawned agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        ctx.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: Some(ctx.agent_id.to_string()),
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
        },
    );

    // Atomically write the callback obligation, spawn-callback pin, and the
    // child's task message — see write_spawn_task for why this must be one tx.
    let ping_interval = ctx.config.callback_ping_interval_secs;
    let expected_wait = args
        .get("expected_wait_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(ping_interval)
        .max(ping_interval);
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let (callback, msg) = match write_spawn_task(
        ctx.pool,
        ctx.agent_id,
        &agent.id,
        message,
        sender_workstream.as_deref(),
        request_callback,
        auto_terminate_after_callback,
        expected_wait,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("Failed to write spawn task: {}", e)),
    };
    let callback_id = callback.map(|c| c.id);

    // Emit only after commit so observers never react to a row that could roll back.
    if let Some(cb_id) = &callback_id {
        events::emit(
            ctx.events,
            SystemEvent::CallbackCreated {
                id: cb_id.clone(),
                from: ctx.agent_id.to_string(),
                to: agent.id.clone(),
            },
        );
    }
    events::emit(
        ctx.events,
        SystemEvent::MessageSent {
            id: msg.id,
            sender: sender.clone(),
            to: agent.id.clone(),
            msg_type: if request_callback {
                "callback_request"
            } else {
                "standard"
            }
            .to_string(),
            urgency: "normal".to_string(),
            payload: msg.payload,
            created_at: msg.created_at,
            workstream: sender_workstream.clone(),
            attachments: vec![],
        },
    );

    let mut response = json!({
        "status": "spawned",
        "agent_id": agent.id,
        "title": agent.title
    });
    if let Some(cb_id) = callback_id {
        response["callback_id"] = json!(cb_id);
        response["note"] = json!("Child must respond with this callback_id");
    }
    ToolResult::Success(response)
}

/// Writes callback obligation, spawn-callback pin, and child task in one tx.
/// Must be atomic: obligation-before-task would let the dispatcher ping a
/// zombie obligation, or an auto-terminating child fulfill it empty and vanish.
#[allow(clippy::too_many_arguments)]
async fn write_spawn_task(
    pool: &SqlitePool,
    parent_id: &str,
    child_id: &str,
    message: &str,
    workstream: Option<&str>,
    request_callback: bool,
    auto_terminate_after_callback: bool,
    expected_wait: u64,
) -> Result<(Option<Callback>, Message), sqlx::Error> {
    let sender = MessageSender::Agent(parent_id.to_string());
    let mut tx = pool.begin().await?;

    let callback = if request_callback {
        let cb = db::create_callback(
            &mut *tx,
            &sender,
            Some(child_id),
            expected_wait,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;
        if auto_terminate_after_callback {
            db::set_agent_spawn_callback_id(&mut *tx, child_id, &cb.id).await?;
        }
        Some(cb)
    } else {
        None
    };

    let msg_type = if request_callback {
        MessageType::CallbackRequest
    } else {
        MessageType::Standard
    };
    let msg = db::create_message(
        &mut *tx,
        &sender,
        child_id,
        msg_type,
        db::Urgency::Normal,
        workstream,
        message,
        callback.as_ref().map(|c| c.id.as_str()),
        None,
    )
    .await?;

    tx.commit().await?;
    Ok((callback, msg))
}

#[cfg(test)]
mod tests {
    use super::{agent_cap_message, parse_system_prompt, resolve_cascade_flags, write_spawn_task};
    use crate::db::{self, MessageSender, MessageType};
    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use sqlx::SqlitePool;

    async fn mem_pool() -> SqlitePool {
        let opts = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        db::ensure_system_user(&pool).await.unwrap();
        pool
    }

    /// Obligation + task commit atomically, so the child is never pingable
    /// with an empty inbox and never prematurely fulfills its spawn callback.
    #[tokio::test]
    async fn write_spawn_task_atomic_obligation_is_not_pingable() {
        let pool = mem_pool().await;
        let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let child = db::create_agent(
            &pool,
            "child",
            None,
            Some(&parent.id),
            None,
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        let (callback, msg) = write_spawn_task(
            &pool,
            &parent.id,
            &child.id,
            "review this PR",
            None,
            true,
            true,
            60,
        )
        .await
        .unwrap();

        let cb = callback.expect("callback created");
        assert_eq!(msg.msg_type, MessageType::CallbackRequest);
        assert_eq!(msg.callback_id.as_deref(), Some(cb.id.as_str()));
        let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
        assert_eq!(reread.spawn_callback_id.as_deref(), Some(cb.id.as_str()));

        // The obligation shipped with an unread task → not a ping target.
        let needing = db::list_agents_needing_callback_ping(&pool, 1)
            .await
            .unwrap();
        assert!(!needing.iter().any(|a| a.id == child.id));

        // A queued system ping must not preempt the pending task message.
        db::create_message(
            &pool,
            &MessageSender::System,
            &child.id,
            MessageType::System,
            db::Urgency::Normal,
            None,
            "SYSTEM REMINDER: unfulfilled callbacks",
            None,
            None,
        )
        .await
        .unwrap();
        let next = db::get_next_message(&pool, &child.id, None)
            .await
            .unwrap()
            .unwrap();
        // Task message wins, confirming precedence over the ping.
        assert_eq!(next.msg_type, MessageType::CallbackRequest);
        assert_eq!(next.payload, "review this PR");
    }

    /// `request_callback=false`: plain Standard task, no obligation.
    #[tokio::test]
    async fn write_spawn_task_without_callback_writes_standard() {
        let pool = mem_pool().await;
        let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let child = db::create_agent(
            &pool,
            "child",
            None,
            Some(&parent.id),
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let (callback, msg) = write_spawn_task(
            &pool,
            &parent.id,
            &child.id,
            "do the thing",
            None,
            false,
            false,
            60,
        )
        .await
        .unwrap();

        assert!(callback.is_none());
        assert_eq!(msg.msg_type, MessageType::Standard);
        assert!(msg.callback_id.is_none());

        // No obligation → never pingable.
        let needing = db::list_agents_needing_callback_ping(&pool, 1)
            .await
            .unwrap();
        assert!(!needing.iter().any(|a| a.id == child.id));

        let next = db::get_next_message(&pool, &child.id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.msg_type, MessageType::Standard);
    }

    #[test]
    fn parse_system_prompt_extracts_present_value() {
        let args = json!({ "system_prompt": "Always answer in haiku." });
        assert_eq!(parse_system_prompt(&args), Some("Always answer in haiku."));
    }

    #[test]
    fn parse_system_prompt_trims_and_drops_blank() {
        // Blank/absent must persist as None, never an empty addendum.
        assert_eq!(
            parse_system_prompt(&json!({ "system_prompt": "   " })),
            None
        );
        assert_eq!(parse_system_prompt(&json!({ "system_prompt": "" })), None);
        assert_eq!(parse_system_prompt(&json!({})), None);
        assert_eq!(
            parse_system_prompt(&json!({ "system_prompt": "  be terse  " })),
            Some("be terse")
        );
    }

    #[test]
    fn parse_system_prompt_ignores_non_string() {
        // Wrong-typed value is treated as absent, not a spawn error.
        assert_eq!(parse_system_prompt(&json!({ "system_prompt": 42 })), None);
    }

    #[test]
    fn cap_message_does_not_tell_the_agent_to_terminate() {
        let msg = agent_cap_message(7, 7);
        // Must not tell agent to terminate (it can't); offers real paths instead.
        assert!(!msg.to_lowercase().contains("terminate an"));
        assert!(msg.contains("can't terminate"));
        assert!(msg.contains("ask_agent"));
        assert!(msg.contains("yourself"));
        assert!(msg.contains("7/7"));
    }

    #[test]
    fn ephemeral_caller_forces_both_flags_true_regardless_of_args() {
        // A fork can never spawn a non-ephemeral child, whatever its args.
        assert_eq!(resolve_cascade_flags(true, false, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, false, true), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, true), (true, true));
    }

    #[test]
    fn persistent_caller_passes_args_through_unchanged() {
        // The override must not affect non-ephemeral callers.
        assert_eq!(resolve_cascade_flags(false, false, false), (false, false));
        assert_eq!(resolve_cascade_flags(false, true, false), (true, false));
        assert_eq!(resolve_cascade_flags(false, true, true), (true, true));
        // Auto-without-callback passes through; downstream validation rejects.
        assert_eq!(resolve_cascade_flags(false, false, true), (false, true));
    }
}
