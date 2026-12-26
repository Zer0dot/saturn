//! The per-round budget guard: history that does not fit is compacted, then cut.
use super::TurnEnd;
use crate::context::ingress::{self, RequestTools};
use crate::context::{self, Transcript};
use crate::executor::llm_retry::RetryState;
use crate::executor::{ExecutorContext, ExecutorError};
use crate::interrupt::InterruptCause;
use crate::prefix::Prefix;
use genai::chat::ChatMessage;
use tokio::sync::watch;
use tracing::info;

#[derive(Debug, PartialEq, Eq)]
enum HistoryStep {
    Ready,
    Compact,
    Cut,
}

/// How many compactions ran in a row without a request that fits.
#[derive(Default)]
pub(super) struct MidTurnCompactions(u8);

impl MidTurnCompactions {
    const LIMIT: u8 = 2;

    fn step(&mut self, over_budget: bool) -> HistoryStep {
        if !over_budget {
            self.0 = 0;
            HistoryStep::Ready
        } else if self.0 >= Self::LIMIT {
            HistoryStep::Cut
        } else {
            self.0 += 1;
            HistoryStep::Compact
        }
    }

    fn exhaust(&mut self) {
        self.0 = Self::LIMIT;
    }

    /// Whether one ran and another comes before anything is cut.
    fn may_repeat(&self) -> bool {
        (1..Self::LIMIT).contains(&self.0)
    }
}

/// The next request against its limits, in counted tokens.
#[derive(Debug)]
struct Load {
    /// All but the media; over the budget when over the byte bound.
    text: usize,
    media: usize,
    /// Media is over its own limits, and a reply followed some of it.
    piled_up: bool,
    budget: usize,
    trigger: usize,
    /// The most that a compaction leaves, and the recent history in that.
    kept: usize,
    tail: usize,
}

impl Load {
    /// A compaction must drop more than this share of the tail.
    const SLACK: usize = 4;

    fn tokens(&self) -> usize {
        self.text + self.media
    }

    /// The provider judges the media, and gets text when it refuses that.
    fn must_fit(&self) -> bool {
        self.text > self.budget
    }

    fn is_over(&self) -> bool {
        let gains = self.tokens() > self.kept + self.tail / Self::SLACK;
        self.must_fit() || self.piled_up || self.tokens() >= self.trigger && gains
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
    /// The transcript holds the new history; the round starts over.
    Compacted,
    Ended(TurnEnd),
}

/// What the next request holds beside the transcript.
pub(super) struct NextRequest<'a> {
    pub(super) agent_id: &'a str,
    pub(super) request_tools: &'a RequestTools,
    pub(super) prefix: &'a Prefix,
    pub(super) tool_round: u32,
}

impl NextRequest<'_> {
    /// [`Prefix::install`], with the request's tools.
    fn install(
        &self,
        messages: &mut Transcript,
        budget: usize,
        excerpt: bool,
    ) -> std::io::Result<bool> {
        self.prefix
            .install(messages, self.request_tools, budget, excerpt)
    }
}

impl ExecutorContext {
    /// Makes the next request fit its budgets. History that still does not fit
    /// after [`MidTurnCompactions::LIMIT`] compactions in a row is cut.
    pub(super) async fn fit_request(
        &self,
        request: NextRequest<'_>,
        messages: &mut Transcript,
        compactions: &mut MidTurnCompactions,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Fit, ExecutorError> {
        let agent_id = request.agent_id;
        loop {
            self.place_standing(&request, messages, compactions)?;
            let load = self
                .measure(&request, messages, retry, interrupt_rx)
                .await?;
            let step = compactions.step(load.is_over());
            if step == HistoryStep::Ready || step == HistoryStep::Cut && !load.must_fit() {
                let provider_budget = self.provider_input_budget();
                return Ok(Fit::Ready { provider_budget });
            }
            let cuts = step == HistoryStep::Cut;
            if cuts {
                request.install(messages, load.budget, true)?;
            }
            let standing = messages[0].clone();
            let cut = cuts.then_some(context::Cut {
                standing: &standing,
                tools: request.request_tools,
                budget: load.budget,
            });
            info!(
                agent_id,
                tool_round = request.tool_round,
                tokens = load.tokens(),
                threshold = load.trigger,
                cut = cuts,
                "Mid-turn compaction guard tripped; compacting in-line"
            );
            match self
                .compact_or_cut(agent_id, load.tokens(), cut, Some(interrupt_rx), retry)
                .await
            {
                Ok((compacted, preserved_appends)) => {
                    let target = self.media_target().await;
                    let rebuild = |messages: &mut Vec<ChatMessage>| {
                        rebuild_history(agent_id, messages, compacted, target, &self.uploads_dir)
                    };
                    messages.edit(rebuild).await;
                    info!(
                        agent_id,
                        new_message_count = messages.len(),
                        preserved_appends,
                        "Mid-turn compaction successful; continuing turn"
                    );
                    return Ok(Fit::Compacted);
                }
                Err(context::CompactionError::SummaryInputTooLarge { .. }) => compactions.exhaust(),
                Err(context::CompactionError::Interrupted { cause }) => {
                    return self.interrupted(agent_id, cause).await.map(Fit::Ended);
                }
                // Not recoverable: never persist executor prose as an answer or
                // ACK unfinished work.
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Once the history was cut, or compacting it did not help, a prompt that
    /// does not fit is excerpted; until the next compaction, as it was then.
    fn place_standing(
        &self,
        request: &NextRequest<'_>,
        messages: &mut Transcript,
        compactions: &MidTurnCompactions,
    ) -> std::io::Result<()> {
        let budget = self.input_budget();
        let first = messages.get(1);
        let was_cut = first.is_some_and(ingress::is_cut);
        let summarized = first.is_some_and(ingress::is_summary);
        let whole = !was_cut && request.install(messages, budget, false)?;
        if !whole && (was_cut || summarized && !compactions.may_repeat()) {
            request.install(messages, budget, true)?;
        }
        Ok(())
    }

    async fn measure(
        &self,
        request: &NextRequest<'_>,
        messages: &mut Transcript,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Load, ExecutorError> {
        let blobs = self.read_media(request.agent_id, messages.unweighed(), retry, interrupt_rx);
        let blobs = blobs.await?;
        let (media, new_media) = messages.weigh(&blobs, &self.token_ratio);
        let budget = self.input_budget();
        let totals = messages.tally(request.request_tools);
        let summarized = messages.get(1).is_some_and(ingress::is_summary);
        let tail = self.compaction_tail();
        Ok(Load {
            text: match ingress::check_bytes(totals.bytes, budget) {
                Ok(()) => totals.total_tokens() - totals.media_tokens,
                Err(_) => budget.saturating_add(1),
            },
            media: totals.media_tokens,
            piled_up: media.is_excessive() && media != new_media,
            budget,
            trigger: self.compaction_trigger(budget),
            kept: messages.tokens(0)
                + totals.tool_schema_tokens
                + self.token_ratio.counted(new_media.tokens)
                + if summarized { messages.tokens(1) } else { 0 }
                + tail,
            tail,
        })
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
    fn repeated_overflow_is_cut_after_two_compactions_until_a_round_fits() {
        use HistoryStep::{Compact, Cut, Ready};
        let mut budget = MidTurnCompactions::default();
        assert!(!budget.may_repeat());
        assert_eq!(budget.step(true), Compact);
        assert!(budget.may_repeat());
        assert_eq!(budget.step(true), Compact);
        assert!(!budget.may_repeat());
        assert_eq!(budget.step(true), Cut);
        assert_eq!(budget.step(true), Cut);
        assert_eq!(budget.step(false), Ready);
        assert_eq!(budget.step(true), Compact);
        assert!(budget.may_repeat());
        budget.exhaust();
        assert!(!budget.may_repeat());
        assert_eq!(budget.step(true), Cut);
    }

    #[test]
    fn a_compaction_needs_a_reason_and_must_gain_something() {
        for (text, media, piled_up, trigger, kept, over) in [
            (1_000, 0, false, 10_000, 9_000, false),
            (6_000, 5_001, false, 10_000, 9_000, true),
            (6_000, 5_000, false, 10_000, 9_000, false),
            (6_000, 5_001, false, 11_002, 9_000, false),
            (6_000, 90_000, false, 100_000, 9_000, false),
            (1_000, 0, true, 10_000, 9_000, true),
            (20_000, 0, false, 10_000, 90_000, false),
            (20_001, 0, false, 10_000, 90_000, true),
        ] {
            let load = Load {
                text,
                media,
                piled_up,
                budget: 20_000,
                trigger,
                kept,
                tail: 8_000,
            };
            assert_eq!(load.is_over(), over, "{load:?}");
        }
    }
}
