use crate::context;
use crate::db::{self, Agent};
use crate::events::{self, SystemEvent};
use tracing::{debug, info, warn};

use super::setup::BatchItem;
use super::{ExecutorContext, ExecutorError};

impl ExecutorContext {
    /// Step 5: Mark every batched message processed (atomically), emit a
    /// `MessageProcessed` event per message, and run post-turn compaction.
    pub(super) async fn post_turn_cleanup(
        &self,
        agent: &Agent,
        batch: &[BatchItem],
        interrupted: bool,
    ) -> Result<(), ExecutorError> {
        // All-or-nothing: a crash mid-batch must not leave some siblings
        // re-deliverable while their content already landed in this turn.
        let ids: Vec<String> = batch.iter().map(|i| i.message.id.clone()).collect();
        db::mark_messages_processed(&self.pool, &ids).await?;
        for id in &ids {
            events::emit(
                &self.events,
                SystemEvent::MessageProcessed {
                    id: id.clone(),
                    agent_id: agent.id.clone(),
                },
            );
        }

        let batch_len = ids.len();
        if interrupted {
            info!(agent_id = %agent.id, count = batch_len, "Interrupted batch marked processed");
            return Ok(());
        }

        info!(
            "Agent {} finished {} batched message(s)",
            agent.id, batch_len
        );

        // Post-turn compaction — compact now so the NEXT message doesn't wait
        let (history, token_count) =
            context::get_history_with_token_count(&self.pool, &agent.id).await?;
        if token_count >= self.context_config.compact_threshold {
            info!(agent_id = %agent.id, tokens = token_count, "Post-turn compaction triggered");
            events::emit(
                &self.events,
                SystemEvent::CompactionStarted {
                    agent_id: agent.id.clone(),
                    token_count,
                },
            );
            match context::compact_history(
                &self.pool,
                &agent.id,
                self.model.as_str(),
                &self.client,
                &self.events,
                self.context_config.compact_tail_tokens,
                Some((&history, token_count)),
            )
            .await
            {
                Ok(_) => {
                    info!(agent_id = %agent.id, "Post-turn compaction successful");
                    // Prefix rewritten — refresh the frozen SKILLS section next turn.
                    crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, &agent.id);
                }
                Err(e) => {
                    warn!(agent_id = %agent.id, error = %e, "Post-turn compaction failed");
                }
            }
        }

        // Skill scout: opportunistically review recent work and maybe author a
        // skill. Runs AFTER compaction so the scout's snapshot reflects the
        // compacted history. Persistent agents only; the spawn is a few DB
        // inserts — the scout fork itself runs later via the dispatcher.
        self.maybe_fire_skill_scout(agent).await;

        Ok(())
    }

    /// Activity-gated skill-scout fire. No-op unless: persistent agent,
    /// skills + scout enabled, interval reached with substantive work since
    /// the last fire, and no scout already live for this parent (overlap-skip).
    async fn maybe_fire_skill_scout(&self, agent: &Agent) {
        if agent.ephemeral_parent_id.is_some() {
            return; // no scout-of-fork
        }
        if !self.skills_config.enabled || !self.skills_config.scout.enabled {
            return;
        }
        let interval = self.skills_config.scout.interval_turns;
        if !crate::skills::scout::tick(&self.scout_tracker, &agent.id, interval) {
            return;
        }
        match db::has_live_skill_scout(&self.pool, &agent.id).await {
            Ok(true) => {
                debug!(agent_id = %agent.id, "skill scout: one already live, skipping fire");
                return;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(agent_id = %agent.id, error = %e, "skill scout: live-check failed, skipping");
                return;
            }
        }
        let model = self.resolve_scout_model(agent).await;
        match crate::skills::scout::spawn_scout_fork(
            &self.pool,
            &self.events,
            &self.interrupt_map,
            &self.workspace_config,
            agent,
            model.as_deref(),
            self.tools_config.callback_ping_interval_secs,
        )
        .await
        {
            Ok(scout_id) => {
                info!(agent_id = %agent.id, scout_id = %scout_id, "skill scout dispatched")
            }
            Err(e) => warn!(agent_id = %agent.id, error = %e, "skill scout spawn failed"),
        }
    }

    /// The concrete model string to store on the scout fork: per-agent
    /// `skill_scout_model` override → `config.skills.scout.default_model`, with a
    /// tier keyword resolved through the tier table here. A raw-alias override is
    /// honored (passed through for the dispatcher to resolve); a tier-keyword
    /// default is resolved now, because the dispatcher's `resolve_agent_model`
    /// does not understand tier keywords and would hand the bare keyword to genai.
    async fn resolve_scout_model(&self, agent: &Agent) -> Option<String> {
        let per_agent = match db::get_skill_scout_model(&self.pool, &agent.id).await {
            Ok(m) => m,
            Err(e) => {
                warn!(agent_id = %agent.id, error = %e, "skill scout: model read failed, using default");
                None
            }
        };
        Some(crate::skills::scout::resolve_scout_model_value(
            per_agent,
            &self.skills_config.scout.default_model,
            &self.resolved_tiers,
        ))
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
