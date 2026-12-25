//! The per-round budget guard: compact, project or bound before a request.
use super::TurnEnd;
use crate::context::ingress::{self, RequestTools};
use crate::context::{self, Transcript};
use crate::executor::llm_retry::{latched_interrupt, RetryState};
use crate::executor::prompt::StandingInstructions;
use crate::executor::{ExecutorContext, ExecutorError};
use crate::interrupt::InterruptCause;
use genai::chat::ChatMessage;
use tokio::sync::watch;
use tracing::info;

#[derive(Debug, PartialEq, Eq)]
enum HistoryStep {
    Ready,
    Compact,
    Project,
}

#[derive(Default)]
pub(super) struct MidTurnCompactions(u8);

impl MidTurnCompactions {
    const LIMIT: u8 = 2;

    fn step(&mut self, over_budget: bool) -> HistoryStep {
        if !over_budget {
            self.0 = 0;
            HistoryStep::Ready
        } else if self.0 >= Self::LIMIT {
            HistoryStep::Project
        } else {
            self.0 += 1;
            HistoryStep::Compact
        }
    }

    fn exhaust(&mut self) {
        self.0 = Self::LIMIT;
    }
}

fn rebuild_history(
    agent_id: &str,
    messages: &mut Vec<ChatMessage>,
    compacted: Vec<ChatMessage>,
    target: crate::media_capabilities::MediaTarget<'_>,
    uploads_dir: &str,
) {
    // Preserve standing instructions; the DB tail may contain broken tool rounds.
    messages.truncate(1);
    messages.extend(compacted);
    ExecutorContext::normalize_history_for_provider(agent_id, messages, target, uploads_dir);
}

/// What the guard left the round to do.
pub(super) enum Fit {
    Ready {
        provider_budget: usize,
    },
    /// History was rewritten; the round starts over.
    Compacted,
    Ended(TurnEnd),
}

/// What the next request holds beside the transcript.
pub(super) struct NextRequest<'a> {
    pub(super) agent_id: &'a str,
    pub(super) request_tools: &'a RequestTools,
    pub(super) standing: &'a StandingInstructions,
    pub(super) tool_round: u32,
}

impl ExecutorContext {
    /// Makes the next request fit its budgets, compacting at most
    /// [`MidTurnCompactions::LIMIT`] times in a row.
    pub(super) async fn fit_request(
        &self,
        request: NextRequest<'_>,
        messages: &mut Transcript,
        compactions: &mut MidTurnCompactions,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Fit, ExecutorError> {
        let NextRequest {
            agent_id,
            request_tools,
            standing,
            tool_round,
        } = request;
        let (provider_budget, budget) = self.round_budgets();
        // Tool defs count toward the trigger; post-turn compaction never sees them.
        let standing_overflow = !standing.install(messages, request_tools, budget, self, false)?;
        let aggregate_projected = messages.bound_history(budget, self.archive()).await?;
        let totals = messages.tally(request_tools);
        let bytes_fit = ingress::check_bytes(totals.bytes, budget).is_ok();
        let prompt_tokens = if bytes_fit {
            totals.total_tokens()
        } else {
            budget.saturating_add(1)
        };
        let compaction_trigger = self.compaction_trigger(budget);
        let over_budget = standing_overflow
            || aggregate_projected
            || !bytes_fit
            || prompt_tokens >= compaction_trigger;
        let project = match compactions.step(over_budget) {
            HistoryStep::Ready => false,
            HistoryStep::Project => prompt_tokens > budget,
            HistoryStep::Compact => {
                info!(
                    agent_id,
                    tool_round,
                    prompt_tokens,
                    threshold = compaction_trigger,
                    "Mid-turn compaction guard tripped; compacting in-line"
                );
                match self
                    .compact_with_retry(agent_id, prompt_tokens, Some(interrupt_rx), retry)
                    .await
                {
                    Ok((compacted, preserved_appends)) => {
                        let target = self.media_target().await;
                        messages
                            .edit(|messages| {
                                rebuild_history(
                                    agent_id,
                                    messages,
                                    compacted,
                                    target,
                                    &self.uploads_dir,
                                )
                            })
                            .await;
                        crate::skills::prompt_cache::invalidate(
                            &self.skills_prompt_cache,
                            agent_id,
                        );
                        info!(
                            agent_id,
                            new_message_count = messages.len(),
                            preserved_appends,
                            "Mid-turn compaction successful; continuing turn"
                        );
                        return Ok(Fit::Compacted);
                    }
                    Err(context::CompactionError::SummaryInputTooLarge { .. }) => {
                        // Project only the model request from authoritative
                        // history; never truncate it or drop unfinished work.
                        if let Some(cause) = latched_interrupt(interrupt_rx) {
                            return self.interrupted(agent_id, cause).await.map(Fit::Ended);
                        }
                        let (fresh, _) = self
                            .load_provider_history(agent_id, true, retry, interrupt_rx)
                            .await?;
                        messages
                            .edit(|messages| {
                                messages.truncate(1);
                                messages.extend(fresh);
                            })
                            .await;
                        compactions.exhaust();
                        true
                    }
                    Err(error @ context::CompactionError::Ingress(_)) => return Err(error.into()),
                    Err(context::CompactionError::Interrupted { cause }) => {
                        return self.interrupted(agent_id, cause).await.map(Fit::Ended);
                    }
                    // Not recoverable: never persist executor prose as an
                    // answer or ACK unfinished work.
                    Err(error) => return Err(error.into()),
                }
            }
        };
        if project {
            standing.install(messages, request_tools, budget, self, true)?;
            messages
                .edit(|messages| {
                    ingress::recover_request(messages, request_tools, budget, self.archive())
                })
                .await?;
        }
        messages
            .bound(request_tools, budget, self.archive())
            .await?;

        // Priority arriving mid-compaction must still stop the old request.
        if let Some(cause) = latched_interrupt(interrupt_rx) {
            info!(agent_id, tool_round, cause = ?cause, "Turn interrupted after compaction");
            return self.interrupted(agent_id, cause).await.map(Fit::Ended);
        }
        Ok(Fit::Ready { provider_budget })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{ContentPart, ToolResponse};

    #[test]
    fn mid_turn_rebuild_repairs_cross_provider_tool_rounds() {
        let mut messages = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("obsolete"),
        ];
        let raw_id = "functions.read_file:0";
        let call = genai::chat::ToolCall {
            call_id: raw_id.into(),
            fn_name: "read_file".into(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        };
        let compacted = vec![
            ChatMessage::user("summary"),
            ChatMessage::from(vec![call]),
            ChatMessage::user("concurrent input"),
            ChatMessage::from(ToolResponse::new(raw_id, "observed")),
        ];
        rebuild_history(
            "agent",
            &mut messages,
            compacted,
            "anthropic::claude-sonnet-4-6".into(),
            "",
        );
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].content.first_text(), Some("standing"));
        assert_eq!(messages[1].content.first_text(), Some("summary"));
        let ContentPart::ToolCall(call) = &messages[2].content.parts()[0] else {
            panic!("missing call")
        };
        let ContentPart::ToolResponse(result) = &messages[3].content.parts()[0] else {
            panic!("unpaired tool response")
        };
        assert_ne!(call.call_id, raw_id);
        assert_eq!(result.call_id, call.call_id);
        assert_eq!(result.content, "observed");
        assert_eq!(messages[4].content.first_text(), Some("concurrent input"));
    }

    #[test]
    fn repeated_overflow_projects_after_two_compactions_until_a_round_fits() {
        use HistoryStep::{Compact, Project, Ready};
        let mut budget = MidTurnCompactions::default();
        assert_eq!(budget.step(true), Compact);
        assert_eq!(budget.step(true), Compact);
        assert_eq!(budget.step(true), Project);
        assert_eq!(budget.step(true), Project);
        assert_eq!(budget.step(false), Ready);
        assert_eq!(budget.step(true), Compact);
        budget.exhaust();
        assert_eq!(budget.step(true), Project);
    }
}
