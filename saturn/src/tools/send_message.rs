//! send_message tool - queue messages to other agents.

use super::{ToolContext, ToolResult};
use crate::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::{debug, info, warn};

pub fn tool() -> Tool {
    Tool::new("send_message")
        .with_description(
            "Send a stateful message. Queues in target's inbox, processed one-per-turn \
             (N parallel calls serialize, not parallelize), lands in target's permanent \
             history. **For read-only queries use `ask_agent` instead** — forks the target, \
             parallel-safe, target's history untouched. Reserve `send_message` for state the \
             target must retain. For callback responses, only `callback_id` and `payload` are \
             needed (recipient derived). For new messages, provide `to_agent` (ID or title). \
             `request_callback=true` requires a response (you'll get a reply or a failure). \
             `priority=true` interrupts a mid-turn recipient and jumps their queue; \
             add `request_callback` for an urgent ask. \
             Forward files via `attachments` (paths under uploads dir); `[File: <name> \
             (<type>)]` markers in payload control inline placement.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "to_agent": {
                    "type": "string",
                    "description": "The recipient agent's ID or exact title. Not needed when responding to a callback (derived from callback_id)."
                },
                "payload": {
                    "type": "string",
                    "description": "The message content"
                },
                "workstream": {
                    "type": "string",
                    "description": "Optional workstream tag (for filtering)"
                },
                "request_callback": {
                    "type": "boolean",
                    "description": "If true, recipient MUST respond (creates an obligation)"
                },
                "priority": {
                    "type": "boolean",
                    "description": "Deliver urgently: jumps the queue, bypasses workstream filtering, interrupts the recipient mid-turn. Reserve for info that changes their current work. Combines with request_callback (urgent ask); not callback_id (answers are already urgent)."
                },
                "expected_wait_secs": {
                    "type": "integer",
                    "description": "Estimated time in seconds for the recipient to respond. Used for reminder timing."
                },
                "callback_id": {
                    "type": "string",
                    "description": "When responding to a CallbackRequest, include the callback_id from that request. The recipient is derived automatically."
                },
                "attachments": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional file paths (must be inside the uploads directory) to attach to this message. The recipient can re-open them via read_upload."
                }
            },
            "required": ["payload"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let to_agent = args.get("to_agent").and_then(|v| v.as_str());
    let Some(payload) = args.get("payload").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'payload'".into());
    };
    let explicit_workstream = args.get("workstream").and_then(|v| v.as_str());
    let request_callback = args
        .get("request_callback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let callback_id = args.get("callback_id").and_then(|v| v.as_str());
    let priority = args
        .get("priority")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Redundant on answers: callback responses already outrank standard
    // messages and always signal the asker's interrupt.
    if priority && callback_id.is_some() {
        return ToolResult::Error(
            "'priority' cannot be combined with 'callback_id' — callback responses \
             always get urgent treatment"
                .into(),
        );
    }

    let attachments: Vec<String> = match args.get("attachments") {
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                match v.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return ToolResult::Error("attachments entries must be strings".into()),
                }
            }
            out
        }
        Some(Value::Null) | None => Vec::new(),
        Some(_) => {
            return ToolResult::Error("attachments must be an array of file-path strings".into())
        }
    };
    if !attachments.is_empty() {
        if let Err(e) =
            crate::api::validate_attachments_in_uploads_dir(&attachments, ctx.uploads_dir)
        {
            return ToolResult::Error(e);
        }
    }

    let sender_workstream = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.workstream,
        Ok(None) => None,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    debug!(
        sender_id = %ctx.agent_id,
        sender_workstream = ?sender_workstream,
        explicit_workstream = ?explicit_workstream,
        "send_message: workstream resolution"
    );

    // Explicit workstream overrides the sender's auto-tag.
    let workstream = explicit_workstream.map(String::from).or(sender_workstream);

    let (to_id, msg_type, urgency, cb_id) = if let Some(cb_id) = callback_id {
        // Callback response — recipient derived from the callback record.
        let callback = match db::get_callback(ctx.pool, cb_id).await {
            Ok(Some(cb)) => cb,
            Ok(None) => return ToolResult::Error(format!("Callback {} not found", cb_id)),
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

        if callback.to_agent.as_deref() != Some(ctx.agent_id) {
            return ToolResult::Error("You are not responsible for this callback".into());
        }
        if callback.status != CallbackStatus::Pending {
            return ToolResult::Error(format!("Callback already {:?}", callback.status));
        }

        // User/system askers have no inbox (SSE-only); agent-askers get inbox delivery.
        let asker_agent = match &callback.asker {
            MessageSender::User(asker_user_id) => {
                if let Err(err) = fulfill_callback_with_payload(
                    ctx,
                    cb_id,
                    payload,
                    callback.options.clone().unwrap_or_default(),
                    Some(SystemEvent::UserCallbackFulfilled {
                        callback_id: cb_id.to_string(),
                        user_id: asker_user_id.clone(),
                        response: payload.to_string(),
                        options: callback.options.clone().unwrap_or_default(),
                    }),
                    Some("auto-terminate hook failed after user-callback fulfill"),
                )
                .await
                {
                    return err;
                }
                return ToolResult::Success(serde_json::json!({
                    "status": "responded",
                    "callback_id": cb_id,
                    "note": "Response delivered to the asking user via SSE; no inbox message (users don't have one)."
                }));
            }
            MessageSender::System => {
                // No inbox: the fulfill is the signal; auto-terminate reaps the fork.
                if let Err(err) = fulfill_callback_with_payload(
                    ctx,
                    cb_id,
                    payload,
                    callback.options.clone().unwrap_or_default(),
                    None,
                    Some("auto-terminate hook failed after system-callback fulfill"),
                )
                .await
                {
                    return err;
                }
                return ToolResult::Success(serde_json::json!({
                    "status": "responded",
                    "callback_id": cb_id,
                    "note": "System callback resolved; no inbox delivery (system asker)."
                }));
            }
            MessageSender::Agent(id) => id.as_str(),
        };

        // to_agent is ignored for callback responses; the asker wins.
        if let Some(explicit_to) = to_agent {
            if explicit_to != asker_agent {
                debug!(
                    callback_id = %cb_id,
                    explicit_to = %explicit_to,
                    callback_from = %asker_agent,
                    "send_message: to_agent ignored for callback response, using callback asker"
                );
            }
        }

        let to = asker_agent.to_string();

        // Persists the answer; auto-terminate is deferred — sync_parked handles
        // parked skill callbacks, others wait until the inbox response is durable.
        if let Err(err) = fulfill_callback_with_payload(
            ctx,
            cb_id,
            payload,
            callback.options.clone().unwrap_or_default(),
            None,
            None,
        )
        .await
        {
            return err;
        }

        // A sync use_skill caller reads response_payload directly, so suppress
        // inbox delivery here (keyed per-callback; unrelated replies still deliver).
        if crate::skills::sync_wait::is_awaited(ctx.sync_parked, cb_id) {
            debug!(
                callback_id = %cb_id,
                fork_id = %ctx.agent_id,
                "send_message: suppressing inbox delivery for synchronous skill callback"
            );
            if let Err(e) = crate::lifecycle::maybe_auto_terminate_after_callback(
                ctx.pool,
                ctx.events,
                ctx.workspace,
                ctx.interrupt_map,
                ctx.agent_id,
                cb_id,
            )
            .await
            {
                tracing::warn!(
                    callback_id = %cb_id,
                    error = %e,
                    "auto-terminate hook failed after sync-skill fulfill"
                );
            }
            return ToolResult::Success(serde_json::json!({
                "status": "responded",
                "callback_id": cb_id,
                "note": "Result delivered synchronously to the waiting caller; no inbox message."
            }));
        }
        (
            to,
            MessageType::CallbackResponse,
            db::Urgency::Normal,
            Some(cb_id.to_string()),
        )
    } else {
        // Non-callback message — to_agent is required.
        let Some(to_agent) = to_agent else {
            return ToolResult::Error(
                "Missing 'to_agent'. Only callback responses can omit it.".into(),
            );
        };

        // Titles are unique among active persistent agents — lookup is deterministic.
        let resolved = match db::get_agent_by_title(ctx.pool, to_agent).await {
            Ok(Some(agent)) => agent,
            Ok(None) => {
                return ToolResult::Error(format!(
                    "No active agent named '{}'. Use `search_agents` to see who's available.",
                    to_agent
                ));
            }
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

        if resolved.status == AgentStatus::Terminated {
            return ToolResult::Error(format!("Agent '{}' is terminated", to_agent));
        }

        let to = resolved.id;

        if priority && to == ctx.agent_id {
            return ToolResult::Error(
                "Cannot send a priority message to yourself — it would interrupt this \
                 very turn. Use a standard send_message to queue work for your next turn."
                    .into(),
            );
        }

        let urgency = if priority {
            db::Urgency::Priority
        } else {
            db::Urgency::Normal
        };

        if request_callback {
            let ping_interval = ctx.config.callback_ping_interval_secs;
            let expected_wait = args
                .get("expected_wait_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(ping_interval)
                .max(ping_interval);
            let callback = match db::create_callback(
                ctx.pool,
                &MessageSender::Agent(ctx.agent_id.to_string()),
                Some(&to),
                expected_wait,
                None,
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
            events::emit(
                ctx.events,
                SystemEvent::CallbackCreated {
                    id: callback.id.clone(),
                    from: ctx.agent_id.to_string(),
                    to: to.clone(),
                },
            );
            (to, MessageType::CallbackRequest, urgency, Some(callback.id))
        } else {
            (to, MessageType::Standard, urgency, None)
        }
    };

    info!(
        sender_id = %ctx.agent_id,
        to_agent = %to_id,
        final_workstream = ?workstream,
        "send_message: sending"
    );

    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let attachments_opt: Option<Vec<String>> = if attachments.is_empty() {
        None
    } else {
        Some(attachments.clone())
    };
    // Signal BEFORE creating the message — create-first lets the dispatcher
    // install the turn's channel before the signal fires, aborting that turn.
    // Urgent sends wake the recipient; callback answers always wake the asker
    // (mirrors the user-answer and failure-notice paths).
    if urgency.is_priority() || msg_type == MessageType::CallbackResponse {
        crate::interrupt::signal(
            ctx.interrupt_map,
            &to_id,
            crate::interrupt::InterruptCause::PriorityMessage,
        );
    }
    // CallbackResponse delivery is liveness-conditional: the asker can be
    // terminated after the fulfill CAS, and the fail sweep skips fulfilled rows.
    let workstream_ref = workstream.as_deref();
    let cb_id_ref = cb_id.as_deref();
    let attachments_ref = attachments_opt.as_deref();
    let created = if msg_type == MessageType::CallbackResponse {
        db::create_message_if_recipient_active(
            ctx.pool,
            &sender,
            &to_id,
            msg_type.clone(),
            urgency,
            workstream_ref,
            payload,
            cb_id_ref,
            attachments_ref,
        )
        .await
    } else {
        db::create_message(
            ctx.pool,
            &sender,
            &to_id,
            msg_type.clone(),
            urgency,
            workstream_ref,
            payload,
            cb_id_ref,
            attachments_ref,
        )
        .await
        .map(Some)
    };
    match created {
        Ok(Some(msg)) => {
            events::emit(
                ctx.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender: sender.clone(),
                    to: to_id.clone(),
                    msg_type: msg_type.as_str().to_string(),
                    urgency: urgency.as_str().to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: workstream.clone(),
                    attachments: attachments.clone(),
                },
            );

            // Terminate now — response is durable, so the parent will see it.
            if msg_type == MessageType::CallbackResponse {
                if let Some(ref fulfilled_cb) = cb_id {
                    if let Err(e) = crate::lifecycle::maybe_auto_terminate_after_callback(
                        ctx.pool,
                        ctx.events,
                        ctx.workspace,
                        ctx.interrupt_map,
                        ctx.agent_id,
                        fulfilled_cb,
                    )
                    .await
                    {
                        warn!(
                            agent_id = %ctx.agent_id,
                            error = %e,
                            "auto-terminate after spawn callback failed"
                        );
                    }
                }
            }

            let mut response = json!({"status": "sent", "message_id": msg.id});
            if let Some(ref cb) = cb_id {
                response["callback_id"] = json!(cb);
            }
            if msg_type == MessageType::CallbackRequest {
                response["note"] = json!("Recipient must respond with this callback_id");
            }
            ToolResult::Success(response)
        }
        Ok(None) => {
            // The hook still runs so a fork that won the CAS race reaps itself.
            if let Some(ref fulfilled_cb) = cb_id {
                if let Err(e) = crate::lifecycle::maybe_auto_terminate_after_callback(
                    ctx.pool,
                    ctx.events,
                    ctx.workspace,
                    ctx.interrupt_map,
                    ctx.agent_id,
                    fulfilled_cb,
                )
                .await
                {
                    warn!(
                        agent_id = %ctx.agent_id,
                        error = %e,
                        "auto-terminate after undeliverable callback response failed"
                    );
                }
            }
            ToolResult::Error(format!(
                "Agent '{}' was terminated; response recorded on the callback but not delivered",
                to_id
            ))
        }
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

/// Persists payload, flips to fulfilled, emits `CallbackFulfilled` before
/// `follow_up_event` (SSE order-dependent); `auto_terminate_warn` failure just warns.
async fn fulfill_callback_with_payload(
    ctx: &ToolContext<'_>,
    cb_id: &str,
    payload: &str,
    options: Vec<String>,
    follow_up_event: Option<SystemEvent>,
    auto_terminate_warn: Option<&'static str>,
) -> Result<(), ToolResult> {
    // CAS-claim on `pending` backstops races — a lost claim means another path
    // already owns delivery; bail without persisting or emitting.
    match db::fulfill_callback(ctx.pool, cb_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(ToolResult::Error("Callback already resolved".to_string()));
        }
        Err(e) => {
            return Err(ToolResult::Error(format!(
                "Failed to fulfill callback: {}",
                e
            )));
        }
    }
    if let Err(e) = db::set_callback_response_payload(ctx.pool, cb_id, payload).await {
        // Nothing delivered yet — revert claim to pending; a retry re-claims
        // cleanly and single-delivery still holds.
        let _ = db::reopen_callback(ctx.pool, cb_id).await;
        return Err(ToolResult::Error(format!(
            "Failed to store response: {}",
            e
        )));
    }
    events::emit(
        ctx.events,
        SystemEvent::CallbackFulfilled {
            id: cb_id.to_string(),
            response: payload.to_string(),
            options,
        },
    );
    if let Some(event) = follow_up_event {
        events::emit(ctx.events, event);
    }
    if let Some(warn_context) = auto_terminate_warn {
        if let Err(e) = crate::lifecycle::maybe_auto_terminate_after_callback(
            ctx.pool,
            ctx.events,
            ctx.workspace,
            ctx.interrupt_map,
            ctx.agent_id,
            cb_id,
        )
        .await
        {
            warn!(callback_id = %cb_id, error = %e, "{}", warn_context);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locks the description's lead-with-cost framing + ask_agent redirect.
    #[test]
    fn description_leads_with_cost_and_redirects_to_ask_agent() {
        let desc = tool().description.unwrap_or_default();
        assert!(
            desc.contains("one-per-turn"),
            "send_message description must surface the inbox serialization cost"
        );
        assert!(
            desc.contains("serialize"),
            "send_message description must name the parallel-send_message serialization"
        );
        assert!(
            desc.contains("ask_agent"),
            "send_message description must redirect to ask_agent for read-only queries"
        );
        assert!(
            desc.contains("permanent history"),
            "send_message description must surface the target-history cost"
        );
        assert!(
            desc.contains("priority=true") && desc.contains("interrupts"),
            "send_message description must explain the priority flag's interrupt semantics"
        );
        assert!(
            desc.contains("urgent ask"),
            "send_message description must surface the priority+request_callback combo"
        );
    }

    /// Source-level check mirroring `post_message_impl`'s: the race isn't
    /// behaviorally exercisable (idle → no-op; executing → receives either
    /// way), but `interrupt::signal` MUST precede `db::create_message` in
    /// `exec` — creating first lets the dispatcher install the turn's channel
    /// before the signal fires, aborting the turn dispatched for the message.
    #[test]
    fn priority_signal_precedes_message_create() {
        let src = include_str!("send_message.rs");
        let body = src
            .split("pub async fn exec")
            .nth(1)
            .and_then(|s| s.split("\nasync fn ").next())
            .expect("exec present in source");
        // Uniqueness keeps first-match anchoring honest: a second signal or
        // create call site in exec must consciously update this test.
        assert_eq!(
            body.matches("interrupt::signal(").count(),
            1,
            "exec must contain exactly one interrupt::signal call site"
        );
        assert_eq!(
            body.matches("db::create_message(").count(),
            1,
            "exec must contain exactly one db::create_message call site"
        );
        let signal_at = body
            .find("interrupt::signal(")
            .expect("exec must signal the priority interrupt");
        let create_at = body
            .find("db::create_message(")
            .expect("exec must create the message");
        assert!(
            signal_at < create_at,
            "interrupt::signal must precede db::create_message in exec \
             (signal@{signal_at} vs create@{create_at})"
        );
    }
}
