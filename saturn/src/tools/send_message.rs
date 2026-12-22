//! send_message tool - queue messages to other agents.

use super::target_ref::{self, Resolved};
use super::{Args, ToolContext, ToolError, ToolOut};
use crate::db::{self, AgentStatus, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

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
                    "description": target_ref::CALLBACK_ID_HELP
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let payload = args.req_str("payload")?;
    let request_callback = args.bool_or("request_callback", false);
    let callback_id = args.opt_str("callback_id");
    let priority = args.bool_or("priority", false);

    // Redundant on answers: callback responses already outrank standard
    // messages and always signal the asker's interrupt.
    if priority && callback_id.is_some() {
        return Err(
            "'priority' cannot be combined with 'callback_id' — callback responses \
             always get urgent treatment"
                .into(),
        );
    }

    let attachments: Vec<String> = match args.get("attachments") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(String::from)
                    .ok_or_else(|| ToolError::from("attachments entries must be strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(Value::Null) | None => Vec::new(),
        Some(_) => return Err("attachments must be an array of file-path strings".into()),
    };
    if !attachments.is_empty() {
        let paths = attachments.clone();
        let uploads = ctx.uploads_dir.to_string();
        super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
            crate::api::validate_attachments_in_uploads_dir(&paths, &uploads)
        })
        .await??;
    }

    let sender = db::get_agent(ctx.pool, ctx.agent_id).await?;
    // Explicit workstream overrides the sender's auto-tag.
    let workstream = match args.opt_str("workstream") {
        Some(explicit) => Some(explicit.to_string()),
        None => sender.as_ref().and_then(|agent| agent.workstream.clone()),
    };

    // An answer always goes to the recorded asker, irrespective of `to_agent`.
    if let Some(cb_id) = callback_id {
        let cb_id = target_ref::resolve_callback_id(ctx.pool, ctx.agent_id, cb_id).await?;
        let spawn_callback = sender.and_then(|agent| agent.spawn_callback_id);
        reject_fork_answer(ctx.ephemeral_parent_id, spawn_callback.as_deref(), &cb_id)?;
        return answer_ask(ctx, &cb_id, payload, &attachments, workstream.as_deref()).await;
    }

    let to_agent = args
        .opt_str("to_agent")
        .ok_or("Missing 'to_agent'. Only callback responses can omit it.")?;
    let to_id = match resolve_recipient(ctx.pool, to_agent).await? {
        Resolved::Found(agent) if agent.status == AgentStatus::Terminated => {
            return Err(format!("Agent '{to_agent}' is terminated").into());
        }
        Resolved::Found(agent) => agent.id,
        Resolved::NotFound => {
            return Err(format!(
                "No active agent matches '{}' (full ID, unique 4+ char ID prefix, or exact title).{} \
                 Use `search_agents` to find IDs.",
                to_agent,
                target_ref::not_found_hint(to_agent)
            )
            .into());
        }
        Resolved::Ambiguous(msg) => return Err(msg.into()),
    };
    if priority && to_id == ctx.agent_id {
        return Err(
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

    info!(
        sender_id = %ctx.agent_id,
        to_agent = %to_id,
        final_workstream = ?workstream,
        "send_message: sending"
    );
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let attachments = (!attachments.is_empty()).then_some(attachments.as_slice());
    // Signal BEFORE creating the message — create-first lets the dispatcher
    // install the turn's channel before the signal fires, aborting that turn.
    if priority {
        crate::interrupt::signal(
            ctx.interrupt_map,
            &to_id,
            crate::interrupt::InterruptCause::PriorityMessage,
        );
    }
    let created = if request_callback {
        let ping_interval = ctx.config.callback_ping_interval_secs;
        let expected_wait = args
            .opt_u64("expected_wait_secs")
            .unwrap_or(ping_interval)
            .max(ping_interval);
        db::create_callback_request_message(
            ctx.pool,
            &sender,
            &to_id,
            expected_wait,
            workstream.as_deref(),
            urgency,
            payload,
            attachments,
        )
        .await
        .map(|(callback, message)| (Some(callback), message))
    } else {
        db::create_message_if_recipient_active(
            ctx.pool,
            &sender,
            &to_id,
            MessageType::Standard,
            urgency,
            workstream.as_deref(),
            payload,
            None,
            attachments,
        )
        .await
        .and_then(|message| message.ok_or(sqlx::Error::RowNotFound))
        .map(|message| (None, message))
    };
    let (callback, msg) = match created {
        Ok(created) => created,
        Err(sqlx::Error::RowNotFound) => {
            return Err(
                "Sender or recipient is no longer active; no message or callback was queued."
                    .into(),
            )
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(callback) = callback {
        events::emit(ctx.events, SystemEvent::callback_created(&callback));
    }
    events::emit_message_sent(ctx.events, &msg);
    let mut response = json!({"status": "sent", "message_id": msg.id});
    if let Some(callback_id) = msg.callback_id.as_ref() {
        response["callback_id"] = json!(callback_id);
        response["note"] = json!("Recipient must respond with this callback_id");
    }
    Ok(response)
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
) -> Result<(), ToolError> {
    if ephemeral_parent_id.is_none() || spawn_callback_id != Some(callback_id) {
        return Ok(());
    }
    Err(
        "That is the ask you were forked to answer, and your reply text answers it. \
         Write the answer as your response and end your turn."
            .into(),
    )
}

/// Answer an ask this agent owes, via the shared delivery path.
async fn answer_ask(
    ctx: &ToolContext<'_>,
    cb_id: &str,
    payload: &str,
    attachments: &[String],
    workstream: Option<&str>,
) -> ToolOut {
    use crate::callback_answer::{answer_callback, AnswerCtx, Delivered};

    let actx = AnswerCtx {
        pool: ctx.pool,
        events: ctx.events,
        workspace: ctx.workspace,
        interrupt_map: ctx.interrupt_map,
        sync_parked: ctx.sync_parked,
    };
    let attachments = (!attachments.is_empty()).then_some(attachments);
    let note = match answer_callback(&actx, ctx.agent_id, cb_id, payload, attachments, workstream)
        .await
    {
        Ok(Delivered::Inbox { message_id }) => {
            return Ok(
                json!({"status": "responded", "callback_id": cb_id, "message_id": message_id}),
            )
        }
        Ok(Delivered::User) => "Response delivered to the asking user via SSE; no inbox message (users don't have one).",
        Ok(Delivered::System) => "System callback resolved; no inbox delivery (system asker).",
        Ok(Delivered::SyncSkill) => {
            "Result delivered synchronously to the waiting caller; no inbox message."
        }
        Ok(Delivered::RecipientGone { asker_title }) => {
            return Err(format!(
                "Agent '{asker_title}' was terminated; response recorded on the callback but not delivered"
            )
            .into())
        }
        Err(e) => return Err(e.to_string().into()),
    };
    Ok(json!({"status": "responded", "callback_id": cb_id, "note": note}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locks the description's lead-with-cost framing + ask_agent redirect.
    #[test]
    fn description_leads_with_cost_and_redirects_to_ask_agent() {
        let desc = tool().description.unwrap_or_default();
        for needle in [
            "one-per-turn",
            "serialize",
            "ask_agent",
            "permanent history",
            "priority=true",
            "interrupts",
            "urgent ask",
            "IDs match first",
        ] {
            assert!(desc.contains(needle), "description lost {needle:?}");
        }
    }

    #[tokio::test]
    async fn recipient_resolution_accepts_exact_ids_and_unique_titles() {
        let pool = crate::test_support::pool().await;
        let recipient = crate::test_support::agent(&pool, "recipient").await;
        let duplicate = db::create_agent(&pool, db::NewAgent::new("recipient"))
            .await
            .expect_err("active persistent titles must remain unique");
        let duplicate = duplicate.to_string().to_lowercase();
        assert!(
            duplicate.contains("unique") || duplicate.contains("constraint"),
            "title uniqueness makes title resolution deterministic"
        );
        for recipient_ref in [recipient.title.as_str(), recipient.id.as_str()] {
            let Resolved::Found(agent) = resolve_recipient(&pool, recipient_ref).await.unwrap()
            else {
                panic!("recipient must resolve");
            };
            assert_eq!(agent.id, recipient.id, "{recipient_ref}");
        }
    }

    #[tokio::test]
    async fn request_callback_announces_the_ask_and_clamps_its_expected_wait() {
        let pool = crate::test_support::pool().await;
        let sender = crate::test_support::agent(&pool, "asker").await;
        let recipient = crate::test_support::agent(&pool, "answerer").await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        let mut events = rig.events.subscribe();
        let args = json!({"to_agent": recipient.id, "payload": "hi", "request_callback": true});
        let out = exec(&rig.ctx(&sender.id), &args).await.unwrap();
        assert_eq!(
            serde_json::to_value(events.try_recv().unwrap()).unwrap(),
            json!({
                "type": "callback_created",
                "id": out["callback_id"],
                "from": sender.id,
                "to": recipient.id
            })
        );
        assert_eq!(
            serde_json::to_value(events.try_recv().unwrap()).unwrap()["type"],
            "message_sent"
        );

        let ping = rig.config.tools.callback_ping_interval_secs;
        for (requested, stored) in [
            (None, ping),
            (Some(ping - 1), ping),
            (Some(ping + 1), ping + 1),
        ] {
            let mut args = args.clone();
            args["expected_wait_secs"] = json!(requested);
            let out = exec(&rig.ctx(&sender.id), &args).await.unwrap();
            let id = out["callback_id"].as_str().unwrap();
            let callback = db::get_callback(&pool, id).await.unwrap().unwrap();
            assert_eq!(callback.expected_wait_secs, stored as i64, "{requested:?}");
        }
    }

    #[tokio::test]
    async fn an_explicit_workstream_overrides_the_senders_tag() {
        let pool = crate::test_support::pool().await;
        let sender = crate::test_support::agent(&pool, "sender").await;
        db::set_agent_workstream(&pool, &sender.id, Some("own"))
            .await
            .unwrap();
        let recipient = crate::test_support::agent(&pool, "recipient").await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        for (workstream, stored) in [(None, "own"), (Some("other"), "other")] {
            let args = json!({"to_agent": recipient.id, "payload": "hi", "workstream": workstream});
            let out = exec(&rig.ctx(&sender.id), &args).await.unwrap();
            let id = out["message_id"].as_str().unwrap();
            let message = db::get_message(&pool, id).await.unwrap().unwrap();
            assert_eq!(message.workstream.as_deref(), Some(stored));
        }
    }

    #[tokio::test]
    async fn malformed_attachments_are_refused() {
        let pool = crate::test_support::pool().await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        for (attachments, expected) in [
            (json!([1]), "attachments entries must be strings"),
            (
                json!("x"),
                "attachments must be an array of file-path strings",
            ),
        ] {
            let args = json!({"to_agent": "a", "payload": "hi", "attachments": attachments});
            let Err(ToolError(error)) = exec(&rig.ctx("sender"), &args).await else {
                panic!("{attachments} must be refused");
            };
            assert_eq!(error, expected);
        }
    }

    /// A fork answering its OWN ask by tool would resolve it twice — the
    /// executor delivers its turn output too. The refusal states the rule.
    #[test]
    fn a_fork_is_refused_only_for_the_ask_it_was_forked_to_answer() {
        let Err(ToolError(msg)) = reject_fork_answer(Some("parent"), Some("cb-spawn"), "cb-spawn")
        else {
            panic!("a fork must not resolve its own spawn callback by tool");
        };
        assert!(msg.contains("your reply text answers it"), "{msg}");
        assert!(
            reject_fork_answer(Some("parent"), Some("cb-spawn"), "cb-from-my-child").is_ok(),
            "a fork still owes callbacks it took on from its own children"
        );
        assert!(
            reject_fork_answer(None, None, "cb-any").is_ok(),
            "persistent agents keep answering their asks via send_message"
        );
    }
}
