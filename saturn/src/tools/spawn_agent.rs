//! spawn_agent tool - create new agents.

use super::{ToolContext, ToolResult};
use crate::db::{self, Callback, Message, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tracing::debug;

/// Agent-facing message when a spawn is refused at the persistent-agent cap.
/// Deliberately distinct from `AgentCapError`'s Display (which is shown to the
/// *user* via REST, where "terminate an agent" is correct advice): an agent has
/// no terminate tool, so telling it to "terminate an existing agent" sends it
/// into a dead-end loop asking other agents to exit. Point it at the paths it
/// can actually take — do the work itself, delegate to a live agent, or fork
/// ephemerally (forks don't count against the cap) — and reserve user
/// escalation for work that genuinely needs a new persistent agent.
pub(super) fn agent_cap_message(current: usize, max: usize) -> String {
    format!(
        "Agent cap reached: {current}/{max} persistent agents. You can't terminate agents to make \
         room (only the user can). Instead: do the task yourself, delegate to an existing agent, or \
         use an ephemeral `ask_agent` fork (doesn't count against the cap). Ask the user to free a \
         slot or raise the cap only if the work needs a new persistent agent."
    )
}

/// Resolve the (request_callback, auto_terminate_after_callback) pair,
/// applying the ephemeral-cascade override: when the caller is an ephemeral
/// fork, both flags are forced true so any agent it spawns is itself
/// ephemeral and cascade-terminates with its parent. Persistent callers'
/// args pass through unchanged. Extracted as a pure function so the
/// invariant is unit-testable in isolation.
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

/// Normalize the optional `system_prompt` spawn arg into the value persisted on
/// the child agent: trimmed, with empty/whitespace-only treated as absent so a
/// blank field never stores an empty addendum. Persisted into the same per-agent
/// `system_prompt` column the REST agent endpoints and config UI use, so a child
/// seeded here can be viewed/edited there afterward.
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
    // Title shape + namespace check. Names are the addressable identity for
    // `ask_agent` / `send_message`, so they must be unique across active
    // persistent agents AND not collide with any user display_name.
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

    // Ephemeral cascade: when an ephemeral fork spawns a child, force both
    // flags true regardless of caller args so the child is itself ephemeral
    // and cascade-terminates with its parent (no orphan persistence). MUST
    // run before the validation check below — a fork passing
    // `auto_terminate=true, request_callback=false` would otherwise short-
    // circuit on validation before the override applies.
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

    // Auto-termination is keyed off fulfilling the spawn callback (see
    // `lifecycle::maybe_auto_terminate_after_callback`); without a callback
    // there's nothing to fulfill, so the flag would silently no-op.
    if auto_terminate_after_callback && !request_callback {
        return ToolResult::Error(
            "auto_terminate_after_callback=true requires request_callback=true".into(),
        );
    }

    // Get sender's current workstream for auto-tagging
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

    // Resolve model tier to a model string
    let model_tier = args.get("model_tier").and_then(|v| v.as_str());
    let model = match ctx.resolved_tiers.resolve(model_tier) {
        Ok(m) => m,
        Err(e) => return ToolResult::Error(e),
    };

    // Create the agent with calling agent as parent
    let idle_timeout_secs = args.get("idle_timeout_secs").and_then(|v| v.as_i64());

    // Cap gate — same rail as POST /agents. Skipped when limits.enabled=false
    // or when this caller is itself an ephemeral fork (forks cascading-spawn
    // child agents already pay through spawn_agent's force-override path; the
    // cap is on persistent agents, which the child being created here IS).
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
        // Spawned children use the global default reasoning effort; overridable
        // per-agent via the config UI afterward.
        None,
        auto_terminate_after_callback,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    // Create per-agent workspace directory if workspace isolation is enabled.
    // chown to bash.user so the agent can git worktree / npm install / etc.
    // in their private dir without needing sudo.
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

    // Atomically write the callback obligation (if any), the spawn-callback
    // pin, and the child's task message. See `write_spawn_task` for why this
    // must be a single transaction.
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

    // Emit events only after the commit, so observers never react to a callback
    // or task message that could still roll back.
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

/// Write the spawn obligation (when `request_callback`), the spawn-callback pin
/// (when `auto_terminate_after_callback`), and the child's task message in ONE
/// transaction.
///
/// Atomicity is load-bearing, not a nicety: the obligation and the task message
/// must become visible together. A pending callback observed while the child's
/// inbox is still empty is exactly the state the dispatcher's callback-ping
/// treats as a zombie obligation — it pings immediately. An auto-terminating
/// child then answers that ping with an empty payload, fulfills its spawn
/// callback, and terminates before ever reading its task. Committing both
/// writes at once means an external reader sees either neither row or both.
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

    /// The real production write path (`exec` calls this) commits the obligation
    /// and the task message atomically, so the child is never pingable with an
    /// empty inbox — and even if a `system` ping coexists, the child's next
    /// message is its task, not the reminder, so it never prematurely fulfills
    /// its spawn callback and terminates.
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

        // Obligation created, pinned, and the task is a callback_request.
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

        // Even if a system ping somehow lands, the task outranks it...
        db::create_message(
            &pool,
            &MessageSender::System,
            &child.id,
            MessageType::System,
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
        // ...so the child works its task instead of answering the ping, and
        // never reaches the premature-fulfill → auto-terminate path. (The kill
        // chain itself is reproduced end-to-end in ephemeral_spawn.rs.)
        assert_eq!(next.msg_type, MessageType::CallbackRequest);
        assert_eq!(next.payload, "review this PR");
    }

    /// `request_callback=false` still routes through the transaction: a plain
    /// Standard task, no obligation, nothing pingable.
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
        // Whitespace-only or absent must persist as None, never an empty
        // addendum; surrounding whitespace is trimmed off real values.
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
        // A non-string value (wrong type from the model) is treated as absent
        // rather than erroring the whole spawn.
        assert_eq!(parse_system_prompt(&json!({ "system_prompt": 42 })), None);
    }

    #[test]
    fn cap_message_does_not_tell_the_agent_to_terminate() {
        let msg = agent_cap_message(7, 7);
        // The bug this fixes: the user-facing Display says "terminate an
        // existing agent", which sent agents into a dead-end loop. The
        // agent-facing message must NOT instruct termination and MUST point at
        // paths the agent can actually take.
        assert!(!msg.to_lowercase().contains("terminate an"));
        assert!(msg.contains("can't terminate"));
        assert!(msg.contains("ask_agent"));
        assert!(msg.contains("yourself"));
        assert!(msg.contains("7/7"));
    }

    // Lock the override contract: ephemeral forks ALWAYS produce ephemeral
    // children regardless of caller args, and persistent callers see no
    // behavior change.

    #[test]
    fn ephemeral_caller_forces_both_flags_true_regardless_of_args() {
        // The whole point of the override: a fork can't accidentally (or
        // intentionally) spawn a non-ephemeral child.
        assert_eq!(resolve_cascade_flags(true, false, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, false), (true, true));
        assert_eq!(resolve_cascade_flags(true, false, true), (true, true));
        assert_eq!(resolve_cascade_flags(true, true, true), (true, true));
    }

    #[test]
    fn persistent_caller_passes_args_through_unchanged() {
        // Regression guard: the override must NOT affect non-ephemeral
        // callers. Existing spawn_agent semantics (including the
        // "auto_terminate=true requires request_callback=true" validation
        // downstream) must keep working exactly as before.
        assert_eq!(resolve_cascade_flags(false, false, false), (false, false));
        assert_eq!(resolve_cascade_flags(false, true, false), (true, false));
        assert_eq!(resolve_cascade_flags(false, true, true), (true, true));
        // (false, false, true) — auto without callback — is left for the
        // existing downstream validation to reject; resolve_cascade_flags
        // doesn't second-guess invalid combinations from non-ephemeral
        // callers, just passes them through.
        assert_eq!(resolve_cascade_flags(false, false, true), (false, true));
    }
}
