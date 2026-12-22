//! The one path that resolves a callback with an answer, used by the
//! `send_message` tool and by a fork's end-of-turn harvest. Delivery differs
//! by asker kind: agents have an inbox, users get SSE, system askers neither.

use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::config::WorkspaceConfig;
use crate::db::{self, CallbackStatus, MessageSender, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::skills::sync_wait::SyncParked;
use crate::InterruptMap;

/// Everything the delivery needs; the tool and the executor each hold these.
pub struct AnswerCtx<'a> {
    pub pool: &'a SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub workspace: &'a WorkspaceConfig,
    pub interrupt_map: &'a InterruptMap,
    pub sync_parked: &'a SyncParked,
}

/// How the answer reached its asker — callers turn this into their own result.
pub enum Delivered {
    /// Agent asker; the answer is queued in their inbox.
    Inbox { message_id: String },
    /// Agent asker that terminated after the claim; answer stored, undelivered.
    RecipientGone { asker_title: String },
    /// User asker: SSE plus the callback's `response_payload`.
    User,
    /// System asker: the fulfillment itself is the signal.
    System,
    /// A synchronous `use_skill` caller reads `response_payload` directly.
    SyncSkill,
}

#[derive(Debug, thiserror::Error)]
pub enum AnswerError {
    #[error("Callback not found")]
    NotFound,
    #[error("You are not responsible for this callback")]
    NotResponsible,
    #[error("Callback already {0:?}")]
    AlreadyResolved(CallbackStatus),
    #[error("DB error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Delivers a fork's `answer` to its ask, or reaps the fork so the ask fails:
/// nothing pings a fork, so an unsettled turn strands its asker forever.
pub async fn settle_fork_ask(
    ctx: &AnswerCtx<'_>,
    agent: &db::Agent,
    answer: Option<&str>,
) -> Result<(), sqlx::Error> {
    let Some(callback_id) = agent.spawn_callback_id.as_deref() else {
        return Ok(());
    };
    if agent.ephemeral_parent_id.is_none() {
        return Ok(());
    }
    // Strictly pending: an answered-but-unread reply is this turn's input.
    if db::has_pending_outbound_ask(ctx.pool, &agent.id).await? {
        debug!(agent_id = %agent.id, "Fork still awaiting delegated work; answer deferred");
        return Ok(());
    }

    let recovery;
    let answer = if db::skill_step_blocked(ctx.pool, callback_id).await? {
        recovery = crate::skills::invoke::blocked_step_result(answer).to_string();
        Some(recovery.as_str())
    } else {
        answer
    };
    let Some(answer) = answer else {
        warn!(agent_id = %agent.id, "Fork turn produced no answer; failing its ask");
        return reap_unanswered(ctx, &agent.id).await;
    };
    match answer_callback(
        ctx,
        &agent.id,
        callback_id,
        answer,
        None,
        agent.workstream.as_deref(),
    )
    .await
    {
        Ok(_) => {
            info!(agent_id = %agent.id, callback_id = %callback_id, "Fork answered its ask");
            Ok(())
        }
        // Benign: the asker terminated and failed the callback mid-turn.
        Err(AnswerError::AlreadyResolved(_)) => Ok(()),
        // Anything else leaves the ask open with nobody to retry it.
        Err(e) => {
            warn!(
                agent_id = %agent.id,
                callback_id = %callback_id,
                error = %e,
                "Fork answer not delivered; failing its ask"
            );
            reap_unanswered(ctx, &agent.id).await
        }
    }
}

async fn reap_unanswered(ctx: &AnswerCtx<'_>, fork_id: &str) -> Result<(), sqlx::Error> {
    crate::lifecycle::terminate(
        ctx.pool,
        ctx.events,
        ctx.workspace,
        ctx.interrupt_map,
        fork_id,
        "ephemeral_no_answer",
    )
    .await?;
    Ok(())
}

/// Resolves `callback_id` for `responder_id` and delivers `answer`; the
/// fulfill is a CAS claim, so concurrent callers can't double-deliver.
pub async fn answer_callback(
    ctx: &AnswerCtx<'_>,
    responder_id: &str,
    callback_id: &str,
    answer: &str,
    attachments: Option<&[String]>,
    workstream: Option<&str>,
) -> Result<Delivered, AnswerError> {
    let callback = db::get_callback(ctx.pool, callback_id)
        .await?
        .ok_or(AnswerError::NotFound)?;
    if callback.to_agent.as_deref() != Some(responder_id) {
        return Err(AnswerError::NotResponsible);
    }
    if callback.status != CallbackStatus::Pending {
        return Err(AnswerError::AlreadyResolved(callback.status));
    }
    let options = callback.options.clone().unwrap_or_default();

    match &callback.asker {
        MessageSender::User(asker_user_id) => {
            let follow_up = SystemEvent::UserCallbackFulfilled {
                callback_id: callback_id.to_string(),
                user_id: asker_user_id.clone(),
                response: answer.to_string(),
                options: options.clone(),
            };
            claim_and_store(ctx, callback_id, answer, options, Some(follow_up)).await?;
            auto_terminate(ctx, responder_id, callback_id, "user-callback fulfill").await;
            Ok(Delivered::User)
        }
        MessageSender::System => {
            claim_and_store(ctx, callback_id, answer, options, None).await?;
            auto_terminate(ctx, responder_id, callback_id, "system-callback fulfill").await;
            Ok(Delivered::System)
        }
        MessageSender::Agent(asker_id) => {
            let asker_id = asker_id.clone();
            let sender = MessageSender::Agent(responder_id.to_string());
            let delivery = Some(db::CallbackInboxDelivery {
                sender: &sender,
                recipient: &asker_id,
                payload: answer,
                workstream,
                attachments,
            });
            let published = db::publish_callback_answer(
                ctx.pool,
                callback_id,
                answer,
                delivery,
                ctx.interrupt_map,
                Some(ctx.sync_parked),
            )
            .await?
            .ok_or(AnswerError::AlreadyResolved(CallbackStatus::Fulfilled))?;
            events::emit(
                ctx.events,
                SystemEvent::CallbackFulfilled {
                    id: callback_id.to_string(),
                    response: answer.to_string(),
                    options,
                },
            );
            let delivered = match published {
                db::CallbackAnswerPublication::Direct => Delivered::SyncSkill,
                db::CallbackAnswerPublication::Inbox(message, _) => {
                    events::emit_message_sent(ctx.events, &message);
                    Delivered::Inbox {
                        message_id: message.id,
                    }
                }
                db::CallbackAnswerPublication::RecipientGone => Delivered::RecipientGone {
                    asker_title: asker_id,
                },
            };
            auto_terminate(ctx, responder_id, callback_id, "answer delivery").await;
            Ok(delivered)
        }
    }
}

/// CAS-claims `pending`, stores the payload, then emits; a failed store
/// reverts the claim so a retry re-claims.
async fn claim_and_store(
    ctx: &AnswerCtx<'_>,
    callback_id: &str,
    answer: &str,
    options: Vec<String>,
    follow_up: Option<SystemEvent>,
) -> Result<(), AnswerError> {
    if !db::fulfill_callback(ctx.pool, callback_id).await? {
        return Err(AnswerError::AlreadyResolved(CallbackStatus::Fulfilled));
    }
    if let Err(e) = db::set_callback_response_payload(ctx.pool, callback_id, answer).await {
        match db::reopen_callback(ctx.pool, callback_id).await {
            Ok(true) => {}
            other => warn!(
                callback_id = %callback_id,
                reopen = ?other,
                store_error = %e,
                "answer claim not reverted after a failed store — ask is stuck fulfilled"
            ),
        }
        return Err(e.into());
    }
    events::emit(
        ctx.events,
        SystemEvent::CallbackFulfilled {
            id: callback_id.to_string(),
            response: answer.to_string(),
            options,
        },
    );
    if let Some(event) = follow_up {
        events::emit(ctx.events, event);
    }
    Ok(())
}

async fn auto_terminate(ctx: &AnswerCtx<'_>, responder_id: &str, callback_id: &str, at: &str) {
    if let Err(e) = crate::lifecycle::maybe_auto_terminate_after_callback(
        ctx.pool,
        ctx.events,
        ctx.workspace,
        ctx.interrupt_map,
        responder_id,
        callback_id,
    )
    .await
    {
        warn!(callback_id = %callback_id, error = %e, "auto-terminate hook failed after {}", at);
    }
}
