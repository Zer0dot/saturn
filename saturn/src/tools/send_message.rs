//! send_message tool - queue messages to other agents.

use super::target_ref::{self, Resolved};
use super::{ToolContext, ToolResult};
use crate::db::{self, AgentStatus, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::{debug, info};

pub fn tool() -> Tool {
    Tool::new("send_message")
        .with_description(
            "Send a stateful message. Queues in target's inbox, processed one-per-turn \
             (N parallel calls serialize, not parallelize), lands in target's permanent \
             history. **For read-only queries use `ask_agent` instead** — forks the target, \
             parallel-safe, target's history untouched. Reserve `send_message` for state the \
             target must retain. For callback responses, only `callback_id` and `payload` are \
             needed (recipient derived). For new messages, provide `to_agent` (ID, 4+ char \
             ID prefix, or exact title; IDs match first). `request_callback=true` requires a response (you'll get a reply or a failure). \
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
                    "description": "Recipient agent ID or unique 4+ char ID prefix; exact title as fallback. IDs match first. Not needed when responding to a callback (derived from callback_id)."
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
                    "description": "Deliver urgently: jumps the queue, bypasses workstream filtering, interrupts the recipient mid-turn. Always set true when plans change (redirect, cancellation, corrected instructions) — a normal message waits in queue while the recipient keeps executing the stale plan. Otherwise omit. Combines with request_callback (urgent ask); not callback_id (answers are already urgent)."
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
        let paths = attachments.clone();
        let uploads = ctx.uploads_dir.to_string();
        match super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
            crate::api::validate_attachments_in_uploads_dir(&paths, &uploads)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => return ToolResult::Error(e),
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

    // Answering an ask: the callback record names the asker, so `to_agent` is
    // ignored. Ephemeral forks never take this path — their turn's output IS
    // the answer, harvested by the executor.
    if let Some(cb_id) = callback_id {
        let spawn_callback = match db::get_agent(ctx.pool, ctx.agent_id).await {
            Ok(Some(a)) => a.spawn_callback_id,
            Ok(None) => None,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };
        if let Some(rejection) =
            reject_fork_answer(ctx.ephemeral_parent_id, spawn_callback.as_deref(), cb_id)
        {
            return rejection;
        }
        return answer_ask(ctx, cb_id, payload, &attachments, workstream.as_deref()).await;
    }

    let (to_id, msg_type, urgency, expected_wait) = {
        // Non-callback message — to_agent is required.
        let Some(to_agent) = to_agent else {
            return ToolResult::Error(
                "Missing 'to_agent'. Only callback responses can omit it.".into(),
            );
        };

        let resolved = match resolve_recipient(ctx.pool, to_agent).await {
            Ok(Resolved::Found(agent)) => agent,
            Ok(Resolved::NotFound) => {
                return ToolResult::Error(format!(
                    "No active agent matches '{}' (full ID, unique 4+ char ID prefix, or exact title).{} \
                     Use `search_agents` to find IDs.",
                    to_agent,
                    target_ref::not_found_hint(to_agent)
                ));
            }
            Ok(Resolved::Ambiguous(msg)) => return ToolResult::Error(msg),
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

        let expected_wait = if request_callback {
            let ping_interval = ctx.config.callback_ping_interval_secs;
            Some(
                args.get("expected_wait_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(ping_interval)
                    .max(ping_interval),
            )
        } else {
            None
        };
        (
            to,
            if request_callback {
                MessageType::CallbackRequest
            } else {
                MessageType::Standard
            },
            urgency,
            expected_wait,
        )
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
    if urgency.is_priority() {
        crate::interrupt::signal(
            ctx.interrupt_map,
            &to_id,
            crate::interrupt::InterruptCause::PriorityMessage,
        );
    }
    let created = if let Some(expected_wait) = expected_wait {
        db::create_callback_request_message(
            ctx.pool,
            &sender,
            &to_id,
            expected_wait,
            workstream.as_deref(),
            urgency,
            payload,
            attachments_opt.as_deref(),
        )
        .await
        .map(|(callback, message)| (Some(callback), message))
    } else {
        db::create_message_if_recipient_active(
            ctx.pool,
            &sender,
            &to_id,
            msg_type.clone(),
            urgency,
            workstream.as_deref(),
            payload,
            None,
            attachments_opt.as_deref(),
        )
        .await
        .and_then(|message| message.ok_or(sqlx::Error::RowNotFound))
        .map(|message| (None, message))
    };

    match created {
        Ok((callback, msg)) => {
            if let Some(callback) = callback {
                events::emit(
                    ctx.events,
                    SystemEvent::CallbackCreated {
                        id: callback.id,
                        from: ctx.agent_id.to_string(),
                        to: to_id.clone(),
                    },
                );
            }
            events::emit(
                ctx.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender,
                    to: to_id.clone(),
                    msg_type: msg_type.as_str().to_string(),
                    urgency: urgency.as_str().to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: workstream.clone(),
                    attachments: attachments.clone(),
                },
            );
            let mut response = json!({"status": "sent", "message_id": msg.id});
            if let Some(callback_id) = msg.callback_id.as_ref() {
                response["callback_id"] = json!(callback_id);
                response["note"] = json!("Recipient must respond with this callback_id");
            }
            ToolResult::Success(response)
        }
        Err(sqlx::Error::RowNotFound) => ToolResult::Error(
            "Sender or recipient is no longer active; no message or callback was queued.".into(),
        ),
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

/// Shared ID/prefix/title resolution; forks are never message recipients.
async fn resolve_recipient(
    pool: &sqlx::SqlitePool,
    recipient: &str,
) -> Result<Resolved<crate::db::Agent>, sqlx::Error> {
    Ok(match target_ref::resolve_agent(pool, recipient).await? {
        Resolved::Found(agent) if agent.ephemeral_parent_id.is_some() => Resolved::NotFound,
        other => other,
    })
}

/// A fork's own ask is answered by its turn output, delivered by the executor;
/// honoring a `callback_id` for it would resolve the same ask twice. Callbacks
/// it owes anyone else (a child's `request_callback`) still go through here.
fn reject_fork_answer(
    ephemeral_parent_id: Option<&str>,
    spawn_callback_id: Option<&str>,
    callback_id: &str,
) -> Option<ToolResult> {
    if ephemeral_parent_id.is_none() || spawn_callback_id != Some(callback_id) {
        return None;
    }
    Some(ToolResult::Error(
        "That is the ask you were forked to answer, and your reply text answers it. \
         Write the answer as your response and end your turn."
            .into(),
    ))
}

/// Answer an ask this agent owes, via the shared delivery path.
async fn answer_ask(
    ctx: &ToolContext<'_>,
    cb_id: &str,
    payload: &str,
    attachments: &[String],
    workstream: Option<&str>,
) -> ToolResult {
    use crate::callback_answer::{answer_callback, AnswerCtx, Delivered};

    let actx = AnswerCtx {
        pool: ctx.pool,
        events: ctx.events,
        workspace: ctx.workspace,
        interrupt_map: ctx.interrupt_map,
        sync_parked: ctx.sync_parked,
    };
    let attachments = (!attachments.is_empty()).then_some(attachments);
    match answer_callback(&actx, ctx.agent_id, cb_id, payload, attachments, workstream).await {
        Ok(Delivered::Inbox { message_id }) => ToolResult::Success(
            json!({"status": "responded", "callback_id": cb_id, "message_id": message_id}),
        ),
        Ok(Delivered::User) => ToolResult::Success(json!({
            "status": "responded",
            "callback_id": cb_id,
            "note": "Response delivered to the asking user via SSE; no inbox message (users don't have one)."
        })),
        Ok(Delivered::System) => ToolResult::Success(json!({
            "status": "responded",
            "callback_id": cb_id,
            "note": "System callback resolved; no inbox delivery (system asker)."
        })),
        Ok(Delivered::SyncSkill) => ToolResult::Success(json!({
            "status": "responded",
            "callback_id": cb_id,
            "note": "Result delivered synchronously to the waiting caller; no inbox message."
        })),
        Ok(Delivered::RecipientGone { asker_title }) => ToolResult::Error(format!(
            "Agent '{}' was terminated; response recorded on the callback but not delivered",
            asker_title
        )),
        Err(e) => ToolResult::Error(e.to_string()),
    }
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
        assert!(
            desc.contains("IDs match first"),
            "send_message description must state ID-first recipient resolution"
        );
    }

    #[tokio::test]
    async fn recipient_resolution_accepts_exact_ids_and_unique_titles() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .expect("in-memory database");
        db::run_migrations(&pool).await.expect("migrations");
        let recipient = db::create_agent(
            &pool,
            "recipient",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .expect("recipient");

        let duplicate = db::create_agent(
            &pool,
            "recipient",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .expect_err("active persistent titles must remain unique");
        assert!(
            format!("{duplicate}").to_lowercase().contains("unique")
                || format!("{duplicate}").to_lowercase().contains("constraint"),
            "title uniqueness makes title resolution deterministic"
        );

        for recipient_ref in [recipient.title.as_str(), recipient.id.as_str()] {
            let resolved = resolve_recipient(&pool, recipient_ref)
                .await
                .expect("recipient lookup");
            let Resolved::Found(agent) = resolved else {
                panic!("recipient must resolve");
            };
            assert_eq!(
                agent.id, recipient.id,
                "exact title and UUID must resolve the recipient"
            );
        }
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
            body.matches("db::create_callback_request_message(").count(),
            1,
            "exec must contain exactly one atomic callback-request call site"
        );
        let signal_at = body
            .find("interrupt::signal(")
            .expect("exec must signal the priority interrupt");
        let create_at = body
            .find("let created = if")
            .expect("exec must create the message");
        assert!(
            signal_at < create_at,
            "interrupt::signal must precede message publication in exec \
             (signal@{signal_at} vs create@{create_at})"
        );
    }

    /// A fork answering its OWN ask by tool would resolve it twice — the
    /// executor delivers its turn output too. The refusal states the rule.
    #[test]
    fn a_fork_is_refused_only_for_the_ask_it_was_forked_to_answer() {
        match reject_fork_answer(Some("parent"), Some("cb-spawn"), "cb-spawn") {
            Some(ToolResult::Error(msg)) => assert!(
                msg.contains("your reply text answers it"),
                "the refusal must teach the replacement, got: {msg}"
            ),
            _ => panic!("a fork must not resolve its own spawn callback by tool"),
        }
        assert!(
            reject_fork_answer(Some("parent"), Some("cb-spawn"), "cb-from-my-child").is_none(),
            "a fork still owes callbacks it took on from its own children"
        );
        assert!(
            reject_fork_answer(None, None, "cb-any").is_none(),
            "persistent agents keep answering their asks via send_message"
        );
    }
}
