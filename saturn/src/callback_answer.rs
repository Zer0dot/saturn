//! One path for resolving a callback with an answer.
//!
//! Two callers: the `send_message` tool, when a persistent agent answers an
//! ask it holds, and the executor's end-of-turn harvest, when an ephemeral
//! fork answers with its normal output. Delivery differs only by asker kind —
//! agents have an inbox, users get SSE, system askers get neither.

use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::config::WorkspaceConfig;
use crate::db::{self, CallbackStatus, MessageSender, MessageType, SqlitePool};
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

#[derive(Debug)]
pub enum AnswerError {
    NotFound,
    NotResponsible,
    AlreadyResolved(CallbackStatus),
    Db(String),
}

impl std::fmt::Display for AnswerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "Callback not found"),
            Self::NotResponsible => write!(f, "You are not responsible for this callback"),
            Self::AlreadyResolved(status) => write!(f, "Callback already {:?}", status),
            Self::Db(e) => write!(f, "DB error: {}", e),
        }
    }
}

/// Close out an ephemeral fork's ask at the end of its turn: deliver `answer`
/// as the reply, or — when the turn produced none (`None`) or delivery fails —
/// reap the fork so `terminate` fails the ask and the asker stops waiting.
/// Nothing pings a fork, so an unsettled turn strands its asker forever.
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
    // Still waiting on help it delegated: that reply wakes the fork and its
    // next turn answers. Strictly-pending only — an answered-but-unread reply
    // is this very turn's input, and counting it would defer forever.
    if db::has_pending_outbound_ask(ctx.pool, &agent.id).await? {
        debug!(agent_id = %agent.id, "Fork still awaiting delegated work; answer deferred");
        return Ok(());
    }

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

/// Resolve `callback_id` on `responder`'s behalf with `answer`, deliver it to
/// the asker, then run the auto-terminate hook. The fulfill is a CAS claim, so
/// concurrent callers can't double-deliver.
pub async fn answer_callback(
    ctx: &AnswerCtx<'_>,
    responder_id: &str,
    callback_id: &str,
    answer: &str,
    attachments: Option<&[String]>,
    workstream: Option<&str>,
) -> Result<Delivered, AnswerError> {
    let callback = match db::get_callback(ctx.pool, callback_id).await {
        Ok(Some(cb)) => cb,
        Ok(None) => return Err(AnswerError::NotFound),
        Err(e) => return Err(AnswerError::Db(e.to_string())),
    };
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
            // Skill scout: its closing summary is the parent's one consolidated
            // notice of what was curated (System askers have no inbox).
            if callback.purpose.as_deref() == Some("skill_scout") {
                notify_scout_summary(ctx, responder_id, answer).await;
            }
            auto_terminate(ctx, responder_id, callback_id, "system-callback fulfill").await;
            Ok(Delivered::System)
        }
        MessageSender::Agent(asker_id) => {
            let asker_id = asker_id.clone();
            claim_and_store(ctx, callback_id, answer, options, None).await?;

            // A sync use_skill caller reads response_payload directly, so
            // inbox delivery is suppressed (keyed per-callback).
            if crate::skills::sync_wait::is_awaited(ctx.sync_parked, callback_id) {
                debug!(
                    callback_id = %callback_id,
                    responder = %responder_id,
                    "answer suppressed from inbox for synchronous skill callback"
                );
                auto_terminate(ctx, responder_id, callback_id, "sync-skill fulfill").await;
                return Ok(Delivered::SyncSkill);
            }
            deliver_to_asker(
                ctx,
                responder_id,
                &asker_id,
                callback_id,
                answer,
                attachments,
                workstream,
            )
            .await
        }
    }
}

/// CAS-claim `pending`, persist the payload, then emit. A lost claim means
/// another path owns delivery; a failed store reverts so a retry re-claims.
async fn claim_and_store(
    ctx: &AnswerCtx<'_>,
    callback_id: &str,
    answer: &str,
    options: Vec<String>,
    follow_up: Option<SystemEvent>,
) -> Result<(), AnswerError> {
    match db::fulfill_callback(ctx.pool, callback_id).await {
        Ok(true) => {}
        Ok(false) => return Err(AnswerError::AlreadyResolved(CallbackStatus::Fulfilled)),
        Err(e) => return Err(AnswerError::Db(e.to_string())),
    }
    if let Err(e) = db::set_callback_response_payload(ctx.pool, callback_id, answer).await {
        // Nothing was emitted yet, so reverting the claim is enough for a
        // retry — but a failed revert leaves an ask nobody can resolve.
        match db::reopen_callback(ctx.pool, callback_id).await {
            Ok(true) => {}
            other => warn!(
                callback_id = %callback_id,
                reopen = ?other,
                store_error = %e,
                "answer claim not reverted after a failed store — ask is stuck fulfilled"
            ),
        }
        return Err(AnswerError::Db(e.to_string()));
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

/// Queue the answer in an agent asker's inbox and wake them. Creation is
/// liveness-conditional: the asker can terminate after the fulfill CAS.
async fn deliver_to_asker(
    ctx: &AnswerCtx<'_>,
    responder_id: &str,
    asker_id: &str,
    callback_id: &str,
    answer: &str,
    attachments: Option<&[String]>,
    workstream: Option<&str>,
) -> Result<Delivered, AnswerError> {
    // Signal BEFORE creating the message — create-first lets the dispatcher
    // install the turn's channel before the signal fires, aborting that turn.
    crate::interrupt::signal(
        ctx.interrupt_map,
        asker_id,
        crate::interrupt::InterruptCause::PriorityMessage,
    );
    let sender = MessageSender::Agent(responder_id.to_string());
    let created = db::create_message_if_recipient_active(
        ctx.pool,
        &sender,
        asker_id,
        MessageType::CallbackResponse,
        db::Urgency::Normal,
        workstream,
        answer,
        Some(callback_id),
        attachments,
    )
    .await;

    match created {
        Ok(Some(msg)) => {
            events::emit(
                ctx.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender,
                    to: asker_id.to_string(),
                    msg_type: MessageType::CallbackResponse.as_str().to_string(),
                    urgency: db::Urgency::Normal.as_str().to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: workstream.map(str::to_string),
                    attachments: attachments.map(<[String]>::to_vec).unwrap_or_default(),
                },
            );
            // Terminate now — the response is durable, so the asker will see it.
            auto_terminate(ctx, responder_id, callback_id, "answer delivery").await;
            Ok(Delivered::Inbox { message_id: msg.id })
        }
        Ok(None) => {
            // The hook still runs so a fork that won the CAS reaps itself.
            auto_terminate(ctx, responder_id, callback_id, "undelivered answer").await;
            Ok(Delivered::RecipientGone {
                asker_title: asker_id.to_string(),
            })
        }
        // Claimed but undeliverable: reopen so the ask can still be failed,
        // or the asker waits on a callback marked answered that never came.
        // A failed reopen is the one path that strands an asker silently.
        Err(e) => {
            match db::reopen_callback(ctx.pool, callback_id).await {
                Ok(true) => {}
                other => warn!(
                    callback_id = %callback_id,
                    responder = %responder_id,
                    reopen = ?other,
                    delivery_error = %e,
                    "answer claimed but undeliverable AND not reopened — asker is stranded"
                ),
            }
            Err(AnswerError::Db(e.to_string()))
        }
    }
}

/// Append the scout's summary to its parent's history as a system row.
/// Best-effort — the curation already happened; a lost notice only delays
/// awareness until the next compaction re-renders the SKILLS section.
async fn notify_scout_summary(ctx: &AnswerCtx<'_>, scout_id: &str, summary: &str) {
    let parent = match db::get_agent(ctx.pool, scout_id).await {
        Ok(Some(a)) => a.ephemeral_parent_id,
        _ => None,
    };
    let Some(parent) = parent else { return };
    let note = format!("[Skill scout] {}", summary.trim());
    let msg = genai::chat::ChatMessage {
        role: genai::chat::ChatRole::System,
        content: genai::chat::MessageContent::from_text(note),
        options: None,
    };
    if let Err(e) = db::append_history_message(ctx.pool, &parent, &msg, None, Some("system")).await
    {
        warn!(parent = %parent, scout = %scout_id, error = %e, "scout summary notice failed");
    }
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
