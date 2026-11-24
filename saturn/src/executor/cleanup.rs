use crate::context;
use crate::db::{self, Agent};
use crate::events::{self, SystemEvent};
use crate::skills::scout::{self, Review, ScoutKind};
use genai::chat::{ChatMessage, ChatRole};
use tracing::{info, warn};

use super::setup::BatchItem;
use super::streaming::TurnEnd;
use super::{ExecutorContext, ExecutorError};

impl ExecutorContext {
    /// Hand the turn's outcome to the fork-ask settlement: only a model-
    /// authored turn carries an answer. An interrupted turn settles nothing —
    /// the fork keeps its ask and the stop/priority path owns what follows.
    pub(super) async fn settle_fork_ask(
        &self,
        agent: &Agent,
        end: &TurnEnd,
    ) -> Result<(), ExecutorError> {
        if agent.ephemeral_parent_id.is_none() || !settles_this_turn(end) {
            return Ok(());
        }
        let answer = match end {
            // An empty turn is silence, not an answer: deliver nothing and
            // let the asker be told instead.
            TurnEnd::Answered(_) => last_assistant_text(&self.pool, &agent.id).await?,
            // Aborted turns end on executor prose (tool-round cap, compaction
            // bail) or nothing at all — never the model's answer.
            _ => None,
        };
        let ctx = crate::callback_answer::AnswerCtx {
            pool: &self.pool,
            events: &self.events,
            workspace: &self.workspace_config,
            interrupt_map: &self.interrupt_map,
            sync_parked: &self.sync_parked,
        };
        crate::callback_answer::settle_fork_ask(&ctx, agent, answer.as_deref()).await?;
        Ok(())
    }

    /// Step 5: mark batch processed, emit MessageProcessed events, run post-turn compaction.
    pub(super) async fn consume_messages(
        &self,
        agent_id: &str,
        ids: &[String],
    ) -> Result<(), ExecutorError> {
        db::mark_messages_processed(&self.pool, ids).await?;
        for id in ids {
            events::emit(
                &self.events,
                SystemEvent::MessageProcessed {
                    id: id.clone(),
                    agent_id: agent_id.to_string(),
                },
            );
        }
        Ok(())
    }

    pub(super) async fn post_turn_cleanup(
        &self,
        agent: &Agent,
        batch: &[BatchItem],
        end: &mut TurnEnd,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<(), ExecutorError> {
        if matches!(end, TurnEnd::Interrupted(cause) if cause.retries_batch()) {
            info!(agent_id = %agent.id, "Model change left batch queued for re-dispatch");
            return Ok(());
        }

        // All-or-nothing: a crash mid-batch must not re-deliver already-landed siblings.
        let ids: Vec<String> = batch.iter().map(|i| i.message.id.clone()).collect();
        self.consume_messages(&agent.id, &ids).await?;
        end.release_finalization();

        let batch_len = ids.len();
        if end.is_interrupted() {
            info!(agent_id = %agent.id, count = batch_len, "Interrupted batch marked processed");
            return Ok(());
        }

        info!(
            "Agent {} finished {} batched message(s)",
            agent.id, batch_len
        );

        // Forks usually terminate on the answer this turn just delivered, so
        // compacting now can burn an LLM call on a dead agent; the rare
        // multi-turn fork is covered by pre-turn compaction.
        if agent.ephemeral_parent_id.is_some() {
            return Ok(());
        }

        match self.compact_after_turn(agent, interrupt_rx, retry).await {
            // The outer interrupt handler consumes the batch; it is already ACKed.
            Err(ExecutorError::Interrupted { cause }) => {
                self.emit_interrupt_notice(&agent.id, cause).await
            }
            Err(error) => Err(error),
            Ok(()) => {
                if super::llm_retry::latched_interrupt(interrupt_rx).is_none() {
                    self.maybe_fire_scouts(agent).await;
                }
                Ok(())
            }
        }
    }

    async fn compact_after_turn(
        &self,
        agent: &Agent,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<(), ExecutorError> {
        // Compact now so the next message doesn't wait.
        let mut history = self
            .retry_read(&agent.id, retry, interrupt_rx, || {
                db::get_history_messages(&self.pool, &agent.id)
            })
            .await?;
        history = crate::context::reference_history_with_retry(
            &self.pool,
            &self.events,
            &agent.id,
            &history,
            Some(self.archive()),
            retry,
            interrupt_rx,
            super::llm_retry::RetryScope::Turn,
        )
        .await?;
        self.normalize_history_for_provider(&agent.id, &mut history);
        self.bound_context(&mut history)?;
        let token_count = context::count_history_tokens(&history);
        if token_count >= self.compaction_trigger() {
            info!(agent_id = %agent.id, tokens = token_count, "Post-turn compaction triggered");
            match self
                .compact_with_retry(&agent.id, token_count, Some(interrupt_rx), retry)
                .await
            {
                Ok(_) => {
                    info!(agent_id = %agent.id, "Post-turn compaction successful");
                    // Prefix rewritten — refresh the frozen SKILLS section next turn.
                    crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, &agent.id);
                }
                Err(context::CompactionError::Interrupted { .. }) => {}
                // The answer and input are already committed/consumed. Surface
                // exhaustion without restarting the turn or an uncertain commit.
                Err(error) => return Err(ExecutorError::Compaction(error)),
            }
        }

        Ok(())
    }

    async fn maybe_fire_scouts(&self, agent: &Agent) {
        let intervals =
            match scout::intervals(&self.pool, &self.skills_config, &self.tools_config).await {
                Ok(intervals) => intervals,
                Err(e) => {
                    warn!(agent_id = %agent.id, error = %e, "reading scout intervals failed");
                    return;
                }
            };
        for kind in scout::tick(&self.scout_tracker, &agent.id, &intervals) {
            if let Err(e) = self.fire_scout(agent, kind).await {
                warn!(agent_id = %agent.id, ?kind, error = %e, "scout spawn failed");
            }
        }
    }

    async fn fire_scout(&self, agent: &Agent, kind: ScoutKind) -> Result<(), String> {
        let (review, model, effort) = match kind {
            ScoutKind::Skill => {
                if db::has_live_skill_scout(&self.pool, &agent.id)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Ok(());
                }
                let (model, effort) = scout::resolve_scout_overrides(
                    &self.pool,
                    agent,
                    &self.skills_config.scout.default_model,
                    &self.resolved_tiers,
                )
                .await;
                (Review::Skill, model, effort)
            }
            ScoutKind::Tool => {
                if db::has_live_tool_scout(&self.pool, &agent.id)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Ok(());
                }
                let pins =
                    crate::tool_catalog::pins(&self.pool, &self.skills_config.canvas_id, &agent.id)
                        .await?
                        .into_iter()
                        .map(|pin| (pin.name, pin.description))
                        .collect();
                (
                    Review::Tool { pins },
                    self.resolved_tiers.cheap.clone(),
                    agent.reasoning_effort.clone(),
                )
            }
        };
        let scout_id = scout::spawn_scout_fork(
            review,
            &self.pool,
            &self.events,
            &self.interrupt_map,
            &self.workspace_config,
            agent,
            Some(&model),
            effort.as_deref(),
            self.tools_config.callback_ping_interval_secs,
        )
        .await?;
        info!(agent_id = %agent.id, %scout_id, ?kind, "scout dispatched");
        Ok(())
    }

    /// Flush any buffered stream + reasoning content and emit AgentStreamEnd.
    pub(super) fn flush_and_end_stream(
        &self,
        agent_id: &str,
        chunk_buffer: &mut String,
        reasoning_buffer: &mut String,
    ) {
        if !chunk_buffer.is_empty() {
            events::emit(
                &self.events,
                SystemEvent::AgentStreamChunk {
                    agent_id: agent_id.to_string(),
                    content: std::mem::take(chunk_buffer),
                },
            );
        }
        if !reasoning_buffer.is_empty() {
            events::emit(
                &self.events,
                SystemEvent::AgentReasoningChunk {
                    agent_id: agent_id.to_string(),
                    content: std::mem::take(reasoning_buffer),
                },
            );
        }
        events::emit(
            &self.events,
            SystemEvent::AgentStreamEnd {
                agent_id: agent_id.to_string(),
            },
        );
    }
}

/// Whether this turn ends the fork's chance to answer. Priority and model
/// changes resume on another turn, so their ask stays open; every other ending
/// is terminal for the fork, and leaving the ask unsettled strands the asker.
fn settles_this_turn(end: &TurnEnd) -> bool {
    match end {
        TurnEnd::Interrupted(cause) => !cause.is_resumable(),
        TurnEnd::Answered(_) | TurnEnd::Aborted(_) => true,
    }
}

/// The text of the agent's own last turn — what it "said" this round. `None`
/// when the turn said nothing (tool row, inbound message, reasoning-only
/// completion): silence is not an answer anyone can use.
async fn last_assistant_text(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
) -> Result<Option<String>, ExecutorError> {
    let Some((json, from_label)) = db::latest_history_entry(pool, agent_id).await? else {
        return Ok(None);
    };
    if from_label.as_deref() != Some("self") {
        return Ok(None);
    }
    let Ok(msg) = serde_json::from_str::<ChatMessage>(&json) else {
        return Ok(None);
    };
    if msg.role != ChatRole::Assistant {
        return Ok(None);
    }
    let text: Vec<&str> = msg.content.iter().filter_map(|p| p.as_text()).collect();
    let text = text.join("\n").trim().to_string();
    Ok((!text.is_empty()).then_some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, ToolResponse};

    async fn mem_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        pool
    }

    async fn agent(pool: &sqlx::SqlitePool) -> String {
        db::create_agent(pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap()
            .id
    }

    async fn append(pool: &sqlx::SqlitePool, id: &str, msg: &ChatMessage, from: &str) {
        db::append_history_message(pool, id, msg, None, Some(from))
            .await
            .unwrap();
    }

    /// Nothing pings a fork any more, so only an interrupt that schedules a
    /// follow-up turn may leave its ask open.
    #[test]
    fn only_resumable_interrupts_leave_the_ask_open() {
        use crate::interrupt::InterruptCause;

        assert!(!settles_this_turn(&TurnEnd::Interrupted(
            InterruptCause::PriorityMessage
        )));
        for end in [
            TurnEnd::Answered(None),
            TurnEnd::Aborted(None),
            TurnEnd::Interrupted(InterruptCause::OperatorStop),
            TurnEnd::Interrupted(InterruptCause::Terminated),
        ] {
            assert!(
                settles_this_turn(&end),
                "{end:?} ends the fork — its ask must not be left open"
            );
        }
    }

    /// The executor is the only thing that settles a fork's ask now: both the
    /// normal turn and the already-answered re-dispatch must call it, and the
    /// normal one before cleanup, or a crash window drops the answer.
    #[test]
    fn every_turn_path_settles_the_fork_ask() {
        let src = include_str!("mod.rs");
        let fast_path = src
            .find("Batch already persisted and answered by a prior attempt")
            .expect("re-dispatch fast path must exist");
        let fast_settle = src[fast_path..]
            .find("settle_fork_ask")
            .expect("the re-dispatch fast path must settle the fork's ask");
        assert!(
            !src[fast_path..fast_path + fast_settle].contains("post_turn_cleanup"),
            "the fast path must settle before it returns through cleanup"
        );
        let loop_at = src
            .find(".run_tool_loop(")
            .expect("the tool loop call must exist");
        let settle_at = src[loop_at..]
            .find("settle_fork_ask")
            .expect("a normal turn must settle the fork's ask");
        let cleanup_at = src[loop_at..]
            .find("post_turn_cleanup(")
            .expect("post_turn_cleanup must follow the tool loop");
        assert!(
            settle_at < cleanup_at,
            "settle must precede post_turn_cleanup so a crash can't drop the answer"
        );
    }

    #[tokio::test]
    async fn harvests_the_agents_own_last_text() {
        let pool = mem_pool().await;
        let id = agent(&pool).await;
        append(&pool, &id, &ChatMessage::user("what color?"), "user:u1:t").await;
        append(&pool, &id, &ChatMessage::assistant("  blue  "), "self").await;

        let answer = last_assistant_text(&pool, &id).await.unwrap();
        assert_eq!(
            answer.as_deref(),
            Some("blue"),
            "the reply is the answer, trimmed"
        );
    }

    /// A truncated turn ends on the notice row, not the model's fragment —
    /// delivering half an answer as if complete is worse than delivering none.
    #[tokio::test]
    async fn a_truncated_turn_yields_no_answer() {
        use crate::executor::utilities::TRUNCATED_TURN_NOTICE;

        let pool = mem_pool().await;
        let id = agent(&pool).await;
        append(&pool, &id, &ChatMessage::assistant("half an ans"), "self").await;
        let notice = ChatMessage {
            role: ChatRole::System,
            content: MessageContent::from_text(TRUNCATED_TURN_NOTICE),
            options: None,
        };
        append(&pool, &id, &notice, "system").await;

        let answer = last_assistant_text(&pool, &id).await.unwrap();
        assert!(
            answer.is_none(),
            "a cut-off fragment must not settle the ask as a real answer"
        );
    }

    #[tokio::test]
    async fn a_turn_ending_on_a_tool_row_yields_no_answer() {
        let pool = mem_pool().await;
        let id = agent(&pool).await;
        append(&pool, &id, &ChatMessage::assistant("working"), "self").await;
        let tool = ChatMessage::tool(MessageContent::from_tool_responses(vec![
            ToolResponse::new("call-1", "{}"),
        ]));
        append(&pool, &id, &tool, "self").await;

        let answer = last_assistant_text(&pool, &id).await.unwrap();
        assert!(
            answer.is_none(),
            "a tool row is not something the agent said"
        );
    }

    /// An inbound message is the last row when a turn produced no output at
    /// all; it is the asker's own words and must never echo back as an answer.
    #[tokio::test]
    async fn an_inbound_message_is_never_harvested() {
        let pool = mem_pool().await;
        let id = agent(&pool).await;
        append(&pool, &id, &ChatMessage::user("what color?"), "user:u1:t").await;

        let answer = last_assistant_text(&pool, &id).await.unwrap();
        assert!(answer.is_none(), "the question is not the answer");
    }
}
