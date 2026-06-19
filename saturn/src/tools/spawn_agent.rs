//! spawn_agent tool - create new agents.

use super::{ToolContext, ToolResult};
use crate::db::{self, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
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

    // Determine message type and create callback if needed
    let (msg_type, callback_id) = if request_callback {
        let ping_interval = ctx.config.callback_ping_interval_secs;
        let expected_wait = args
            .get("expected_wait_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(ping_interval)
            .max(ping_interval);
        let callback = match db::create_callback(
            ctx.pool,
            &MessageSender::Agent(ctx.agent_id.to_string()),
            Some(&agent.id),
            expected_wait,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        {
            Ok(cb) => cb,
            Err(e) => return ToolResult::Error(format!("Failed to create callback: {}", e)),
        };
        if auto_terminate_after_callback {
            if let Err(e) = db::set_agent_spawn_callback_id(ctx.pool, &agent.id, &callback.id).await
            {
                return ToolResult::Error(format!("Failed to pin spawn callback: {}", e));
            }
        }
        events::emit(
            ctx.events,
            SystemEvent::CallbackCreated {
                id: callback.id.clone(),
                from: ctx.agent_id.to_string(),
                to: agent.id.clone(),
            },
        );
        (MessageType::CallbackRequest, Some(callback.id))
    } else {
        (MessageType::Standard, None)
    };

    // Send init message from parent to child (auto-tagged with sender's workstream)
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    match db::create_message(
        ctx.pool,
        &sender,
        &agent.id,
        msg_type,
        sender_workstream.as_deref(),
        message,
        callback_id.as_deref(),
        None,
    )
    .await
    {
        Ok(msg) => {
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
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::{agent_cap_message, parse_system_prompt, resolve_cascade_flags};
    use serde_json::json;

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
