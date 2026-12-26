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
            TurnEnd::Answered(_) => last_assistant_text(&self.pool, &agent.id).await?,
            // Aborted turns end on executor prose, never the model's answer.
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

    /// Marks the batch processed, then emits `MessageProcessed` per id.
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
        let (history, _) = self
            .load_provider_history(&agent.id, false, retry, interrupt_rx)
            .await?;
        let due = self.due_for_compaction(&agent.id, history, retry, interrupt_rx);
        if let (_, Some(token_count)) = due.await? {
            info!(agent_id = %agent.id, tokens = token_count, "Post-turn compaction triggered");
            match self
                .compact_with_retry(&agent.id, token_count, Some(interrupt_rx), retry)
                .await
            {
                Ok(_) => info!(agent_id = %agent.id, "Post-turn compaction successful"),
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
        let live = match kind {
            ScoutKind::Skill => db::has_live_skill_scout(&self.pool, &agent.id).await,
            ScoutKind::Tool => db::has_live_tool_scout(&self.pool, &agent.id).await,
        };
        if live.map_err(|e| e.to_string())? {
            return Ok(());
        }
        let review = match kind {
            ScoutKind::Skill => Review::Skill,
            ScoutKind::Tool => {
                let pins =
                    crate::tool_catalog::pins(&self.pool, &self.skills_config.canvas_id, &agent.id)
                        .await?
                        .into_iter()
                        .map(|pin| (pin.name, pin.description))
                        .collect();
                Review::Tool { pins }
            }
        };
        let scout_id = scout::spawn_scout_fork(
            review,
            &self.pool,
            &self.events,
            &self.interrupt_map,
            &self.workspace_config,
            agent,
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

/// The text of the agent's own last turn — what it "said" this round, joined
/// across output-limit continuations. `None` when the turn said nothing (tool
/// row, inbound message, reasoning-only completion).
async fn last_assistant_text(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
) -> Result<Option<String>, ExecutorError> {
    let rows = db::latest_history_entries(pool, agent_id, 8).await?;
    Ok(turn_answer(&rows))
}

/// Appended to an answer whose reply still ended at the output limit.
const CUT_SHORT_MARKER: &str = "[Reply cut off at the output limit.]";
/// Appended to an answer that a content filter ended.
const FILTERED_MARKER: &str = "[Reply cut off by the provider's content filter.]";

/// Joins the newest `rows` (newest first) back through truncation notices and
/// cut-off tool results into one answer.
fn turn_answer(rows: &[(String, Option<String>)]) -> Option<String> {
    let rows: Vec<(Option<ChatMessage>, Option<&str>)> = rows
        .iter()
        .map(|(json, label)| (serde_json::from_str(json).ok(), label.as_deref()))
        .filter(|(msg, _)| !msg.as_ref().is_some_and(is_notice))
        .collect();
    let mut rows = rows.iter().peekable();
    let mut marker = None;
    while let Some((notice, _)) = rows.next_if(|row| is_truncation_notice(row)) {
        let text = notice.as_ref().and_then(|msg| msg.content.first_text());
        let filtered = text == Some(super::utilities::FILTERED_TURN_NOTICE);
        marker.get_or_insert(if filtered {
            FILTERED_MARKER
        } else {
            CUT_SHORT_MARKER
        });
    }
    let mut via_cut_call = rows.next_if(|row| is_cut_off_result(row)).is_some();
    let mut segments = Vec::new();
    while let Some((Some(msg), Some("self"))) = rows.next() {
        let has_calls = !msg.content.tool_calls().is_empty();
        if msg.role != ChatRole::Assistant || (has_calls && !via_cut_call) {
            break;
        }
        let text: Vec<&str> = msg.content.iter().filter_map(|p| p.as_text()).collect();
        let text = text.join("\n").trim().to_string();
        if !text.is_empty() {
            segments.push(text);
        }
        via_cut_call = false;
        if rows.next_if(|row| is_truncation_notice(row)).is_none() {
            via_cut_call = rows.next_if(|row| is_cut_off_result(row)).is_some();
            if !via_cut_call {
                break;
            }
        }
    }
    if segments.is_empty() {
        return None;
    }
    segments.reverse();
    segments.extend(marker.map(str::to_string));
    Some(segments.join("\n"))
}

/// A runtime notice or provider error, which no reply contains.
fn is_notice(msg: &ChatMessage) -> bool {
    msg.role == ChatRole::System
}

fn is_truncation_notice((msg, label): &&(Option<ChatMessage>, Option<&str>)) -> bool {
    *label == Some("system")
        && msg
            .as_ref()
            .is_some_and(super::utilities::is_truncation_notice)
}

fn is_cut_off_result((msg, label): &&(Option<ChatMessage>, Option<&str>)) -> bool {
    *label == Some("self")
        && msg.as_ref().is_some_and(|m| {
            m.content
                .tool_responses()
                .iter()
                .any(|r| r.content.contains(super::utilities::CUT_OFF_TOOL_ERROR))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, ToolResponse};

    async fn append(pool: &sqlx::SqlitePool, id: &str, msg: &ChatMessage, from: &str) {
        db::append_history_message(pool, id, msg, None, Some(from))
            .await
            .unwrap();
    }

    /// Only an interrupt that schedules a follow-up turn may leave an ask open.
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

    #[tokio::test]
    async fn a_live_scout_blocks_only_another_of_its_own_kind() {
        let pool = crate::test_support::pool().await;
        let parent = crate::test_support::agent(&pool, "Parent").await;
        let ctx = ExecutorContext::for_tests(pool.clone(), Default::default());
        for (kind, live) in [
            (ScoutKind::Skill, 1),
            (ScoutKind::Skill, 1),
            (ScoutKind::Tool, 2),
            (ScoutKind::Tool, 2),
        ] {
            ctx.fire_scout(&parent, kind).await.unwrap();
            let forks: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id = ?")
                    .bind(&parent.id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(forks, live, "{kind:?}");
        }
    }

    /// Both the normal turn and the answered re-dispatch settle the fork's
    /// ask before cleanup, or a crash window drops the answer.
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

    /// The answer harvested after the asker's question and then `rows`.
    async fn answer_for(rows: &[(ChatMessage, &str)]) -> Option<String> {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "Scribe").await.id;
        append(&pool, &id, &ChatMessage::user("explain"), "user:u1:t").await;
        for (msg, from) in rows {
            append(&pool, &id, msg, from).await;
        }
        last_assistant_text(&pool, &id).await.unwrap()
    }

    fn notice() -> (ChatMessage, &'static str) {
        (crate::executor::utilities::truncation_notice(), "system")
    }

    fn said(text: &str) -> (ChatMessage, &'static str) {
        (ChatMessage::assistant(text), "self")
    }

    /// `text` then a tool call whose arguments the limit cut off, and its error.
    fn cut_call(text: &str) -> [(ChatMessage, &'static str); 2] {
        let call = genai::chat::ToolCall {
            call_id: "cut".into(),
            fn_name: "write_file".into(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        };
        let error = serde_json::json!({"error": crate::executor::utilities::CUT_OFF_TOOL_ERROR});
        [
            (
                ChatMessage::assistant(MessageContent::from_parts(vec![
                    genai::chat::ContentPart::Text(text.into()),
                    genai::chat::ContentPart::ToolCall(call),
                ])),
                "self",
            ),
            (
                ChatMessage::tool(MessageContent::from_tool_responses(vec![
                    ToolResponse::new("cut", error.to_string()),
                ])),
                "self",
            ),
        ]
    }

    fn tool_row() -> (ChatMessage, &'static str) {
        let result = ToolResponse::new("call-1", "{}");
        let msg = ChatMessage::tool(MessageContent::from_tool_responses(vec![result]));
        (msg, "self")
    }

    #[tokio::test]
    async fn the_answer_is_the_agents_own_last_reply_and_its_continuations() {
        let cut = CUT_SHORT_MARKER;
        let [call, error] = cut_call("before the call");
        let filtered = super::super::utilities::FILTERED_TURN_NOTICE;
        let filtered = (ChatMessage::user(filtered), "system");
        let renamed = (ChatMessage::system("renamed"), "system");
        let cases = [
            (
                vec![said("  blue  ")],
                Some("blue".to_string()),
                "trimmed reply",
            ),
            (
                vec![said("A"), notice(), said("B")],
                Some("A\nB".into()),
                "continued",
            ),
            (
                vec![said("A"), notice()],
                Some(format!("A\n{cut}")),
                "still cut",
            ),
            (
                vec![said("A"), filtered],
                Some(format!("A\n{FILTERED_MARKER}")),
                "filtered",
            ),
            (
                vec![call.clone(), error.clone(), renamed, said("after it")],
                Some("before the call\nafter it".into()),
                "a notice between a cut call and its continuation",
            ),
            (
                vec![said("A"), notice(), said("B"), notice()],
                Some(format!("A\nB\n{cut}")),
                "continued then cut",
            ),
            (
                vec![call.clone(), error.clone(), said("B")],
                Some("before the call\nB".into()),
                "via a cut-off call",
            ),
            (
                vec![call.clone(), error.clone(), said("B"), notice()],
                Some(format!("before the call\nB\n{cut}")),
                "via a cut-off call then cut",
            ),
            (
                vec![said("A"), notice(), call, error, notice()],
                Some(format!("A\nbefore the call\n{cut}")),
                "cut-off call ends the turn",
            ),
            (
                vec![said("earlier turn"), tool_row(), said("final")],
                Some("final".into()),
                "only continuations join earlier replies",
            ),
            (
                vec![said("working"), tool_row()],
                None,
                "a tool row is not something the agent said",
            ),
            (vec![], None, "the inbound question is never the answer"),
        ];
        for (rows, expected, why) in cases {
            assert_eq!(answer_for(&rows).await, expected, "{why}");
        }
    }
}
