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
    // Extract args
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

    // Attachments (optional): array of file paths under the uploads dir.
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

    // Get sender's current workstream for auto-tagging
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

    // Auto-tag with sender's workstream if in one (can be overridden by explicit workstream)
    let workstream = explicit_workstream.map(String::from).or(sender_workstream);

    // Determine message type, resolve recipient, and handle callbacks
    let (to_id, msg_type, cb_id) = if let Some(cb_id) = callback_id {
        // Responding to a callback — recipient is derived from callback record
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

        // Branch on the callback's asker: user/system askers have no inbox,
        // so the response is signal-only (CallbackFulfilled SSE + a kind-
        // specific event for users). Only agent-askers receive an inbox
        // message via the messages table.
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
                // System-asker (ephemeral-schedule fork spawn callback): no
                // inbox to deliver to. Fulfilling the callback is the signal —
                // `auto_terminate_after_callback` reaps the fork. Persist the
                // summary on the callback row for visualizer backfill.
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

        // If to_agent was also provided, warn if it doesn't match (but use the callback's value)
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

        // Persist on the callback row so a future backfill endpoint
        // (visualizer's "asked" tab v2) can recover the answer without
        // joining through messages. Mirrors the user-asker + system-asker
        // paths above. Auto-terminate is NOT run here: the sync_parked
        // branch below handles it for parked skill callbacks, and the
        // ordinary agent-asker path defers it until after the inbox
        // CallbackResponse message is durable.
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

        // If a synchronous `use_skill` caller is parked on this exact callback,
        // it reads `response_payload` directly — suppress the redundant inbox
        // CallbackResponse so the result isn't also delivered as a message a
        // turn later. Keyed on the specific callback id, so an unrelated
        // ask_agent reply arriving while the caller is parked still delivers
        // normally. The fork still reaps via the auto-terminate hook (same as
        // the User/System no-inbox branches above).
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
        (to, MessageType::CallbackResponse, Some(cb_id.to_string()))
    } else {
        // Non-callback message — to_agent is required
        let Some(to_agent) = to_agent else {
            return ToolResult::Error(
                "Missing 'to_agent'. Only callback responses can omit it.".into(),
            );
        };

        // Resolve recipient by name. Names are globally unique across active
        // persistent agents (partial index `idx_agents_title_active`), so the
        // lookup is deterministic.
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
            (to, MessageType::CallbackRequest, Some(callback.id))
        } else {
            (to, MessageType::Standard, None)
        }
    };

    info!(
        sender_id = %ctx.agent_id,
        to_agent = %to_id,
        final_workstream = ?workstream,
        "send_message: sending"
    );

    // Create the message
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let attachments_opt: Option<Vec<String>> = if attachments.is_empty() {
        None
    } else {
        Some(attachments.clone())
    };
    match db::create_message(
        ctx.pool,
        &sender,
        &to_id,
        msg_type.clone(),
        workstream.as_deref(),
        payload,
        cb_id.as_deref(),
        attachments_opt.as_deref(),
    )
    .await
    {
        Ok(msg) => {
            events::emit(
                ctx.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender: sender.clone(),
                    to: to_id.clone(),
                    msg_type: msg_type.as_str().to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: workstream.clone(),
                    attachments: attachments.clone(),
                },
            );

            // Auto-terminate ephemeral agents: if this was a response to the
            // spawn callback of an agent flagged auto_terminate_after_callback,
            // terminate now. The response message is already durable above, so
            // the parent is guaranteed to see it.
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
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

/// Shared callback-fulfillment path: persist the response payload on the
/// callback row, flip the callback to fulfilled, and emit `CallbackFulfilled`
/// (followed by `follow_up_event` when given — order matters, SSE consumers
/// see `CallbackFulfilled` first). When `auto_terminate_warn` is set, the
/// ephemeral auto-terminate hook runs last; its failure is downgraded to a
/// warn with that context string because the response is already durable
/// and must not surface as a tool failure. Returns the error `ToolResult`
/// on persistence failure so call sites can return it directly.
async fn fulfill_callback_with_payload(
    ctx: &ToolContext<'_>,
    cb_id: &str,
    payload: &str,
    options: Vec<String>,
    follow_up_event: Option<SystemEvent>,
    auto_terminate_warn: Option<&'static str>,
) -> Result<(), ToolResult> {
    // Atomically claim the callback first (compare-and-swap on `pending`). The
    // status guard at the call sites rejects the sequential re-fulfill; this CAS
    // is the race backstop, so a lost claim means another path already resolved
    // this callback and owns delivery — bail without persisting or emitting.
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
        // This write runs immediately after the CAS claim, before any event emit
        // or inbox delivery. Revert the claim to pending so the lost response is
        // retryable — a retry re-claims cleanly instead of hitting the CAS reject.
        // Single-delivery still holds: nothing was delivered before this revert.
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

    /// Locks the lead-with-cost framing on `send_message`'s description.
    /// The 2026-05-20 routing pass moved the inbox-queue / one-per-turn /
    /// permanent-history cost statement to the lead, plus an explicit
    /// redirect-to-`ask_agent` for read-only queries. The Tester transcript
    /// that prompted this pass showed `send_message` × 4 fired in parallel
    /// against one target — the cost wasn't visible at decision time.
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
    }
}
