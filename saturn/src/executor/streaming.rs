use crate::ask_snapshot::Publisher;
use crate::context;
use crate::db::{self, Agent, Integration};
use crate::events::{self, SystemEvent};
use crate::github_app::GithubAuth;
use crate::interrupt::InterruptCause;
use crate::tools::{self, ToolContext, ToolResult};
use futures::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, ContentPart, MessageContent, StreamEnd,
    ToolResponse,
};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::message_builder::build_tool_results_message;
use super::tool_approval_retry::{self, BlockedWrites, DeniedWrite};
use super::utilities::{
    args_fingerprint, cap_tool_response, check_failed_call_cap, check_send_message_dup_cap,
    emit_history_entry, interrupted_tool_result_payload, is_refusal_stop, is_truncated_stop,
    partial_turn_to_save, prepare_request_messages, record_tool_outcome, redact_tool_args,
    stub_cut_off_tool_calls, truncation_notice, CUT_OFF_TOOL_ERROR, TURN_MAX_OUTPUT_TOKENS,
};
use super::{ExecutorContext, ExecutorError};

/// An admitted dispatch either borrows the current model call or owns the
/// exact previously denied invocation claimed by this request.
enum ToolInvocation {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Protected(tools::protected_build::Build),
    Current(crate::approval::CallScope),
    Retry(DeniedWrite, tokio::time::Instant),
}

/// How a turn finished. Only `Answered` leaves the model's own words as the
/// last history row; the others end on executor-authored prose (or nothing),
/// which must never be delivered as a fork's answer.
#[derive(Debug)]
pub(super) enum TurnEnd {
    Answered(Option<tokio::sync::OwnedMutexGuard<()>>),
    Interrupted(InterruptCause),
    Aborted(Option<tokio::sync::OwnedMutexGuard<()>>),
}

impl TurnEnd {
    pub(super) fn release_finalization(&mut self) {
        match self {
            Self::Answered(guard) | Self::Aborted(guard) => {
                guard.take();
            }
            Self::Interrupted(_) => {}
        }
    }

    pub(super) fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted(_))
    }
}

struct ProviderRequest<'a> {
    agent: &'a Agent,
    publisher: Option<&'a Publisher>,
    chat: &'a ChatRequest,
    options: &'a ChatOptions,
    tool_round: u32,
    counted_tokens: usize,
}

enum ProviderFailure {
    Llm(genai::Error),
    Refusal,
    MissingEnd,
}

enum ProviderAttempt {
    Complete(StreamEnd, AdapterKind),
    Interrupted(InterruptCause),
    Failed(ProviderFailure),
}

#[derive(Debug, PartialEq, Eq)]
enum HistoryStep {
    Ready,
    Compact,
    Project,
}

#[derive(Default)]
struct MidTurnCompactions(u8);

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

impl ExecutorContext {
    /// Builds the per-turn tool catalog (builtin + HTTP-integration +
    /// namespaced MCP tools) and the namespaced → `(integration_id, name)`
    /// dispatch map `execute_tool` uses for `mcp_*` calls. Re-run mid-turn
    /// after integration-mutating tools so new integrations work same-turn.
    pub(crate) async fn build_tool_artifacts(
        &self,
        agent: &Agent,
    ) -> (
        Vec<genai::chat::Tool>,
        Vec<Integration>,
        std::collections::HashMap<String, (String, String)>,
        std::collections::HashSet<String>,
    ) {
        let mut tools_def = tools::get_tool_definitions();
        // Dedup tool names across injection paths (colliding names cause a
        // 400 loop) — defense-in-depth beyond validate_http_integration_tool_name.
        let mut seen_tool_names: std::collections::HashSet<String> =
            tools_def.iter().map(|t| t.name.to_string()).collect();
        // Ephemeral forks inherit the parent's integration tools via this
        // lookup (rows aren't copied) so defs stay byte-identical for cache hits.
        let lookup_id = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
        let injected_integrations = db::get_integrations_for_agent(&self.pool, lookup_id)
            .await
            .unwrap_or_default();
        for node in &injected_integrations {
            if let Some(tool) = tools::http_integration::derive_tool(node) {
                if !seen_tool_names.insert(tool.name.to_string()) {
                    tracing::warn!(
                        agent_id = %agent.id,
                        integration_id = %node.id,
                        integration_title = %node.title,
                        tool_name = %tool.name,
                        "duplicate tool name in agent's integration list — dropping the \
                         second; delete one of the colliding integrations to clean up"
                    );
                    continue;
                }
                tools_def.push(tool);
            }
        }
        // Unregistered MCP integrations are skipped and retried next build.
        let namespace = self.mcp.namespace(&injected_integrations).await;
        for name in &namespace.ambiguous {
            tracing::warn!(
                agent_id = %agent.id,
                tool_name = %name,
                "two MCP integrations both produce this tool name; dropping it"
            );
        }
        let mut mcp_namespace_map: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        for (namespaced, integration_id, t) in &namespace.tools {
            if !seen_tool_names.insert(namespaced.clone()) {
                tracing::warn!(
                    agent_id = %agent.id,
                    integration_id = %integration_id,
                    tool_name = %namespaced,
                    "MCP tool name shadows another tool; dropping it"
                );
                continue;
            }
            tools_def.push(crate::mcp::translate_tool_as(namespaced, t));
            mcp_namespace_map.insert(
                namespaced.clone(),
                (integration_id.clone(), t.name.to_string()),
            );
        }
        if agent.ephemeral_parent_id.is_some() || agent.is_skill_scout {
            tools_def.retain(|tool| tool.name.as_str() != tool_approval_retry::TOOL);
        }
        if matches!(
            genai::adapter::AdapterKind::from_model(self.model.as_str()),
            Ok(genai::adapter::AdapterKind::OpenAIResp)
        ) {
            // Optional tool arguments must not inherit Responses' strict default.
            for tool in &mut tools_def {
                tool.strict.get_or_insert(false);
            }
        }
        let task_metadata_tools = tools::task_metadata::decorate(&mut tools_def);
        (
            tools_def,
            injected_integrations,
            mcp_namespace_map,
            task_metadata_tools,
        )
    }

    /// History + SSE side effects for an interrupt caught outside the
    /// stream loop. Silent-merge causes (`PriorityMessage`) do nothing — no
    /// framing row/badge, folded into the next turn. Other causes write
    /// their framing entry and emit `AgentInterrupted`.
    pub(super) async fn emit_interrupt_notice(
        &self,
        agent_id: &str,
        cause: InterruptCause,
    ) -> Result<(), ExecutorError> {
        if cause.is_silent_merge() {
            return Ok(());
        }
        if let Some(framing) = cause.history_framing() {
            let interrupt_msg = ChatMessage::assistant(framing);
            self.history_append_and_emit(agent_id, &interrupt_msg, None, "self")
                .await?;
            events::emit(
                &self.events,
                SystemEvent::AgentInterrupted {
                    id: agent_id.to_string(),
                    cause: cause.as_str().to_string(),
                },
            );
        }
        Ok(())
    }

    /// Interrupt caught mid-stream: flushes buffered chunks to the live
    /// preview, then persists a silent-merge cause's partial answer as an
    /// assistant turn; other causes take the framing-notice path.
    #[allow(clippy::too_many_arguments)]
    async fn handle_stream_interrupt(
        &self,
        agent_id: &str,
        cause: InterruptCause,
        full_text: &str,
        full_reasoning: &str,
        chunk_buffer: &mut String,
        reasoning_buffer: &mut String,
    ) -> Result<(), ExecutorError> {
        self.flush_and_end_stream(agent_id, chunk_buffer, reasoning_buffer);
        if cause.is_silent_merge() {
            if let Some(assistant_msg) = partial_turn_to_save(cause, full_text, full_reasoning) {
                self.history_append_and_emit(agent_id, &assistant_msg, None, "self")
                    .await?;
            }
            return Ok(());
        }
        if cause.retries_batch() {
            return Ok(());
        }
        self.emit_interrupt_notice(agent_id, cause).await
    }

    async fn stream_provider_round(
        &self,
        request: &ProviderRequest<'_>,
        messages: &[ChatMessage],
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ControlFlow<InterruptCause, (StreamEnd, AdapterKind)>, ExecutorError> {
        let agent = request.agent;
        let tool_round = request.tool_round;
        loop {
            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ControlFlow::Break(cause));
            }
            if let Some(view) = request.publisher {
                view.publish(messages);
            }
            let failure = match self
                .stream_provider_attempt(request, retry, interrupt_rx)
                .await?
            {
                ProviderAttempt::Complete(end, adapter) => {
                    return Ok(ControlFlow::Continue((end, adapter)));
                }
                ProviderAttempt::Interrupted(cause) => return Ok(ControlFlow::Break(cause)),
                ProviderAttempt::Failed(failure) => failure,
            };
            let cause = match failure {
                ProviderFailure::Llm(error) => {
                    super::llm_retry::llm_failure_backoff(
                        &self.pool,
                        &self.events,
                        &agent.id,
                        error,
                        retry,
                        interrupt_rx,
                    )
                    .await?
                }
                ProviderFailure::Refusal => {
                    super::llm_retry::failure_backoff(
                        &self.pool,
                        &self.events,
                        &agent.id,
                        ExecutorError::Refusal {
                            model: self.model.to_string(),
                        },
                        retry,
                        interrupt_rx,
                        super::llm_retry::RetryScope::Turn,
                    )
                    .await?
                }
                ProviderFailure::MissingEnd => {
                    super::llm_retry::failure_backoff(
                        &self.pool,
                        &self.events,
                        &agent.id,
                        ExecutorError::StreamTruncated {
                            attempts: retry.attempt + 1,
                        },
                        retry,
                        interrupt_rx,
                        super::llm_retry::RetryScope::Turn,
                    )
                    .await?
                }
            };
            if let Some(cause) = cause {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Interrupted during LLM reconnect backoff");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ControlFlow::Break(cause));
            }
        }
    }

    async fn stream_provider_attempt(
        &self,
        request: &ProviderRequest<'_>,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ProviderAttempt, ExecutorError> {
        let agent = request.agent;
        let tool_round = request.tool_round;
        const CHUNK_BATCH_SIZE: u32 = 4;
        const CHUNK_BYTE_THRESHOLD: usize = 80;
        // `biased;` lets a same-tick stream result win over the interrupt.
        let stream_result = tokio::select! {
            biased;
            result = self.client.exec_chat_stream(self.model.as_str(), request.chat.clone(), Some(request.options)) => result,
            _ = interrupt_rx.changed() => {
                // Copy the value out so the Ref doesn't span the awaits
                // below. `signal` always sends `Some(_)`; expect locks
                // that invariant so a future `None` sender panics loudly.
                let cause = (*interrupt_rx.borrow())
                    .expect("interrupt::signal must always send Some(cause)");
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "LLM stream connection interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ProviderAttempt::Interrupted(cause));
            }
        };
        let stream_response = match stream_result {
            Ok(r) => r,
            Err(error) => {
                return Ok(ProviderAttempt::Failed(ProviderFailure::Llm(error)));
            }
        };

        let source_adapter = stream_response.model_iden.adapter_kind;
        let mut stream = stream_response.stream;
        let mut chunk_buffer = String::new();
        let mut chunk_count: u32 = 0;
        // Parallel buffer for reasoning/thinking deltas, batched onto its
        // own `agent.reasoning_chunk` channel so the UI shows thinking separately.
        let mut reasoning_buffer = String::new();
        let mut reasoning_count: u32 = 0;
        // Full accumulators (the buffers drain per SSE flush) so a silent
        // priority interrupt can persist the partial answer. Attempt-scoped.
        let mut full_response_text = String::new();
        let mut full_reasoning = String::new();

        loop {
            // An interrupt latched on a prior iteration: watch::changed
            // only wakes on an UNSEEN transition, so the select below
            // won't fire for it. Copy the value out before any await.
            let cause_opt = super::llm_retry::latched_interrupt(interrupt_rx);
            if let Some(cause) = cause_opt {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Stream interrupted");
                self.handle_stream_interrupt(
                    &agent.id,
                    cause,
                    &full_response_text,
                    &full_reasoning,
                    &mut chunk_buffer,
                    &mut reasoning_buffer,
                )
                .await?;
                return Ok(ProviderAttempt::Interrupted(cause));
            }

            // Race the next chunk against interrupt so a priority message
            // lands instantly rather than waiting on the next token;
            // `biased` lets a ready chunk win a same-tick race.
            let next = tokio::select! {
                biased;
                chunk = stream.next() => chunk,
                _ = interrupt_rx.changed() => {
                    let cause = (*interrupt_rx.borrow())
                        .expect("interrupt::signal must always send Some(cause)");
                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "Stream interrupted (mid-chunk)");
                    self.handle_stream_interrupt(
                        &agent.id,
                        cause,
                        &full_response_text,
                        &full_reasoning,
                        &mut chunk_buffer,
                        &mut reasoning_buffer,
                    )
                    .await?;
                    return Ok(ProviderAttempt::Interrupted(cause));
                }
            };

            if let Some(Ok(event)) = &next {
                retry
                    .observe_stream(&self.pool, &self.events, &agent.id, event)
                    .await;
            }

            match next {
                Some(Ok(ChatStreamEvent::Chunk(chunk))) => {
                    if let Some(view) = request.publisher {
                        view.text(&chunk.content);
                    }
                    full_response_text.push_str(&chunk.content);
                    chunk_buffer.push_str(&chunk.content);
                    chunk_count += 1;
                    if chunk_count >= CHUNK_BATCH_SIZE || chunk_buffer.len() >= CHUNK_BYTE_THRESHOLD
                    {
                        events::emit(
                            &self.events,
                            SystemEvent::AgentStreamChunk {
                                agent_id: agent.id.clone(),
                                content: std::mem::take(&mut chunk_buffer),
                            },
                        );
                        chunk_count = 0;
                    }
                }
                Some(Ok(ChatStreamEvent::ReasoningChunk(chunk))) => {
                    full_reasoning.push_str(&chunk.content);
                    reasoning_buffer.push_str(&chunk.content);
                    reasoning_count += 1;
                    if reasoning_count >= CHUNK_BATCH_SIZE
                        || reasoning_buffer.len() >= CHUNK_BYTE_THRESHOLD
                    {
                        events::emit(
                            &self.events,
                            SystemEvent::AgentReasoningChunk {
                                agent_id: agent.id.clone(),
                                content: std::mem::take(&mut reasoning_buffer),
                            },
                        );
                        reasoning_count = 0;
                    }
                }
                Some(Ok(ChatStreamEvent::End(end))) => {
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    if let Some(usage) = &end.captured_usage {
                        let cache = super::prompt_cache::CacheUsage::from_usage(usage);
                        info!(
                            agent_id = %agent.id,
                            model = %self.model,
                            prompt_tokens = ?usage.prompt_tokens,
                            cache_read_tokens = ?cache.read_tokens,
                            cache_write_tokens = ?cache.write_tokens,
                            "Provider prompt cache usage"
                        );
                    }
                    if let Some(real) = end
                        .captured_usage
                        .as_ref()
                        .and_then(|usage| usage.prompt_tokens)
                    {
                        let counted = request.counted_tokens;
                        let real = usize::try_from(real).unwrap_or(0);
                        match self
                            .token_ratio
                            .record(
                                &self.pool,
                                agent
                                    .ephemeral_parent_id
                                    .is_none()
                                    .then_some(agent.id.as_str()),
                                self.model.as_str(),
                                real,
                                counted,
                            )
                            .await
                        {
                            Some(ratio) => info!(
                                agent_id = %agent.id,
                                provider_prompt_tokens = real,
                                counted_prompt_tokens = counted,
                                token_ratio = ratio,
                                "Calibrated token ratio from provider usage"
                            ),
                            None => warn!(
                                agent_id = %agent.id,
                                provider_prompt_tokens = real,
                                counted_prompt_tokens = counted,
                                "Ignored implausible provider prompt usage"
                            ),
                        }
                    }
                    if is_refusal_stop(end.captured_stop_reason.as_ref()) {
                        return Ok(ProviderAttempt::Failed(ProviderFailure::Refusal));
                    }
                    return Ok(ProviderAttempt::Complete(end, source_adapter));
                }
                Some(Ok(_)) => {} // other chunk kinds: no-op here
                Some(Err(e)) => {
                    // Cut mid-stream (net drop, provider overload event):
                    // discard this attempt's partial output and re-issue
                    // the call when the class is retryable.
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    return Ok(ProviderAttempt::Failed(ProviderFailure::Llm(e)));
                }
                None => {
                    // Clean FIN without an End event — same physical
                    // killer as a mid-event cut, just at an SSE event
                    // boundary. Bounded retry (server budget); past
                    // budget, halt like any other exhausted budget.
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    return Ok(ProviderAttempt::Failed(ProviderFailure::MissingEnd));
                }
            }
        }
    }

    /// Streams LLM responses and executes tool calls in a loop.
    pub(super) async fn run_tool_loop(
        &self,
        (agent, approval_user, communication_reply, publisher): (
            &Agent,
            Option<&str>,
            Option<&crate::db::CommunicationReplyEvent>,
            Option<&Publisher>,
        ),
        messages: &mut Vec<ChatMessage>,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        github: Option<&GithubAuth>,
        standing: &super::prompt::StandingInstructions,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<TurnEnd, ExecutorError> {
        // Resolved at turn start, refreshed mid-turn after any
        // `INTEGRATION_MUTATING_TOOLS` call so newly-attached integrations
        // become callable in the SAME turn.
        let (tools_def, mut injected_integrations, mut mcp_namespace_map, mut task_metadata_tools) =
            self.build_tool_artifacts(agent).await;
        // Tool-def cost is measured once per definition set, not per round.
        let mut request_tools = context::ingress::RequestTools::new(tools_def)?;
        context::ingress::check_request_bytes(&[], &request_tools, self.input_budget())?;
        let mut final_text = String::new();
        // Fail closed: only the branch that persists the model's own final
        // turn flips this to `Answered`, so any exit path added later can't
        // silently hand executor prose (or nothing) to a fork's asker.
        let mut end = TurnEnd::Aborted(None);
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let send_message_dup_cap = self.tools_config.max_same_target_send_messages_per_turn;
        let mut tool_round = 0;
        let mut shown_integrations = HashSet::new();
        // Turn-scoped counter (key: "send_message:{to_agent}") closing the
        // runaway-loop attractor where repeated "queued" successes trigger
        // more sends; over-cap calls get a synthetic Error to stop the LLM.
        let mut send_message_dup_counter: HashMap<String, u32> = HashMap::new();
        // Turn-scoped consecutive-error counts per (tool, args) fingerprint;
        // trips the identical-failure breaker for any tool.
        let failed_call_cap = self.tools_config.failed_call_repeat_cap;
        let mut failed_call_counter: HashMap<u64, u32> = HashMap::new();
        let mut compactions = MidTurnCompactions::default();
        let mut continued = false;
        let mut blocked_writes = BlockedWrites::default();

        loop {
            if tool_round >= max_tool_rounds {
                warn!(
                    agent_id = %agent.id,
                    max_tool_rounds,
                    "Tool call loop hit iteration limit, forcing stop"
                );
                let limit_msg = format!(
                    "Tool call limit reached ({} rounds). Stopping tool use. Summarize your progress so far.",
                    max_tool_rounds
                );
                let assistant_msg = ChatMessage::assistant(&limit_msg);
                self.history_append_activity(
                    &agent.id,
                    &assistant_msg,
                    None,
                    "system",
                    Some(crate::history_projection::HistoryOrigin::ToolRoundLimit),
                    &HashMap::new(),
                )
                .await?;
                break;
            }

            // Interrupt check before the LLM call; copy cause out before any
            // await (a held watch::Ref isn't Send). Priority = silent merge;
            // operator stop writes framing; termination is a clean cut.
            let cause_opt = super::llm_retry::latched_interrupt(interrupt_rx);
            if let Some(cause) = cause_opt {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(TurnEnd::Interrupted(cause));
            }

            let (provider_budget, budget) = self.round_budgets();
            // Tool defs count toward the trigger; post-turn compaction never sees them.
            let standing_overflow =
                !standing.install(messages, &request_tools, budget, self, false)?;
            let mut history = messages.split_off(1);
            let aggregate_projected = self.bound_context(&mut history, budget)?;
            messages.extend(history);
            let bytes_fit =
                context::ingress::check_request_bytes(messages, &request_tools, budget).is_ok();
            let prompt_tokens = if bytes_fit {
                context::count_history_tokens(messages) + request_tools.tokens()
            } else {
                budget.saturating_add(1)
            };
            let compaction_trigger = self.compaction_trigger(budget);
            let over_budget = standing_overflow
                || aggregate_projected
                || !bytes_fit
                || prompt_tokens >= compaction_trigger;
            match compactions.step(over_budget) {
                HistoryStep::Ready => {}
                HistoryStep::Project => {
                    if context::ingress::check_request(messages, &request_tools, budget).is_err() {
                        standing.install(messages, &request_tools, budget, self, true)?;
                        context::ingress::recover_request(
                            messages,
                            &request_tools,
                            budget,
                            self.archive(),
                        )?;
                    }
                }
                HistoryStep::Compact => {
                    info!(
                        agent_id = %agent.id,
                        tool_round,
                        prompt_tokens,
                        threshold = compaction_trigger,
                        "Mid-turn compaction guard tripped; compacting in-line"
                    );
                    match self
                        .compact_with_retry(&agent.id, prompt_tokens, Some(interrupt_rx), retry)
                        .await
                    {
                        Ok((compacted, preserved_appends)) => {
                            rebuild_history(
                                &agent.id,
                                messages,
                                compacted,
                                self.media_target().await,
                                &self.uploads_dir,
                            );
                            // History prefix changed — invalidate cached SKILLS section.
                            crate::skills::prompt_cache::invalidate(
                                &self.skills_prompt_cache,
                                &agent.id,
                            );
                            info!(
                                agent_id = %agent.id,
                                new_message_count = messages.len(),
                                preserved_appends,
                                "Mid-turn compaction successful; continuing turn"
                            );
                            continue;
                        }
                        Err(context::CompactionError::SummaryInputTooLarge { .. }) => {
                            // Reduction failed to yield usable bounded context.
                            // Reload authoritative history and project only the
                            // model request; never call
                            // force_truncate_to_budget or delete unfinished work.
                            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                                self.emit_interrupt_notice(&agent.id, cause).await?;
                                return Ok(TurnEnd::Interrupted(cause));
                            }
                            let (fresh, _) = self
                                .load_provider_history(&agent.id, true, retry, interrupt_rx)
                                .await?;
                            messages.truncate(1);
                            messages.extend(fresh);
                            standing.install(messages, &request_tools, budget, self, true)?;
                            context::ingress::recover_request(
                                messages,
                                &request_tools,
                                budget,
                                self.archive(),
                            )?;
                            compactions.exhaust();
                        }
                        Err(error @ context::CompactionError::Ingress(_)) => {
                            return Err(error.into())
                        }
                        Err(context::CompactionError::Interrupted { cause }) => {
                            self.emit_interrupt_notice(&agent.id, cause).await?;
                            return Ok(TurnEnd::Interrupted(cause));
                        }
                        // Storage/privacy, source/revision failures and real
                        // provider refusal/errors are not recoverable reductions.
                        // Never persist executor prose as a fake answer or ACK
                        // unfinished work when no normal request was sent.
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            context::ingress::bound_request(
                messages,
                &request_tools,
                budget,
                Some(self.archive()),
            )?;

            // Priority can arrive while compaction is in flight. It does not
            // cancel the summary, but it must prevent the old turn's request.
            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted after compaction");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(TurnEnd::Interrupted(cause));
            }

            // Provider hint for effort dialects (Moonshot thinking-disable);
            // cheap map lookup, re-resolved per round like the auth path is.
            let dispatch_provider = {
                let overrides = self
                    .models_overrides
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                crate::config::resolve_dispatch_provider(&overrides, self.model.as_str())
            };
            let mut chat_req = ChatRequest::new(prepare_request_messages(
                messages.clone(),
                dispatch_provider,
                self.model.as_str(),
            ))
            .with_tools(request_tools.defs.clone());
            let identity = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
            let mut options =
                self.cache_affinity(self.chat_options(TURN_MAX_OUTPUT_TOKENS), identity);
            // The provider's own prompt size calibrates the counted budgets
            // on adapters that report all of it (context::calibration).
            if context::calibration::calibrates_from_usage(self.model.as_str()) {
                options = options.with_capture_usage(true);
            }
            let accounting = context::ingress::check_request_accounting(
                &chat_req.messages,
                &request_tools,
                provider_budget,
            )?;
            info!(
                agent_id = %agent.id,
                assembled_request_tokens = accounting.total_tokens(),
                token_ratio = self.token_ratio.get(),
                estimated_provider_tokens = self.token_ratio.real(accounting.total_tokens()),
                history_and_system_tokens = accounting.history_tokens,
                tool_schema_tokens = accounting.tool_schema_tokens,
                native_tool_tokens = accounting.native_tool_tokens,
                tail_budget_tokens = self.context_config.compact_tail_tokens,
                threshold = self.context_config.compact_threshold,
                "Provider request token accounting"
            );
            // Count real provider rounds, not bounded compaction/recovery
            // attempts. A low tool-round cap must still allow the first answer.
            tool_round += 1;

            let request = ProviderRequest {
                agent,
                publisher,
                chat: &chat_req,
                options: &options,
                tool_round,
                counted_tokens: accounting.total_tokens(),
            };
            let (stream_end, source_adapter) = match self
                .stream_provider_round(&request, messages, retry, interrupt_rx)
                .await?
            {
                ControlFlow::Continue(completion) => completion,
                ControlFlow::Break(cause) => return Ok(TurnEnd::Interrupted(cause)),
            };

            final_text.clear();
            let outcome_guard =
                crate::interrupt::lock_finalization(&self.interrupt_map, &agent.id).await;
            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                return Ok(TurnEnd::Interrupted(cause));
            }

            let stop_reason = stream_end.captured_stop_reason.clone();

            final_text = stream_end.captured_texts().unwrap_or_default().concat();
            if !final_text.is_empty() {
                info!("[{}] {}", agent.title, final_text);
            }

            let mut tool_calls = stream_end
                .captured_tool_calls()
                .unwrap_or_default()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>();
            let mut assistant_msg =
                crate::reasoning::captured_message(stream_end, dispatch_provider, source_adapter);
            let truncated = is_truncated_stop(stop_reason.as_ref());
            let cut_off = if truncated {
                stub_cut_off_tool_calls(&mut assistant_msg, &mut tool_calls)
            } else {
                Default::default()
            };

            if let Some(view) = publisher {
                view.tools(messages, &assistant_msg, &tool_calls, &[], None);
            }

            if tool_calls.is_empty() {
                let finalization_guard = outcome_guard;
                let parts = assistant_msg.content.parts();
                let has_text = parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::Text(text) if !text.is_empty()));
                let has_content = parts
                    .iter()
                    .any(|part| !matches!(part, ContentPart::Text(text) if text.is_empty()));
                // A cut fragment without text (e.g. unsigned thinking) would
                // replay as an empty assistant turn, which providers reject.
                let keep = has_content && (has_text || !truncated);
                if keep {
                    self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                        .await?;
                }
                if truncated {
                    warn!(
                        agent_id = %agent.id,
                        model = %self.model,
                        continuing = !continued,
                        "LLM output hit the token ceiling; turn was truncated"
                    );
                    self.append_truncation_notice(&agent.id).await?;
                    if !continued && tool_round < max_tool_rounds {
                        continued = true;
                        drop(finalization_guard);
                        if keep {
                            messages.push(assistant_msg);
                        }
                        messages.push(truncation_notice());
                        continue;
                    }
                }
                if keep {
                    // The one exit that leaves the model's own words last.
                    end = TurnEnd::Answered(finalization_guard);
                } else {
                    end = TurnEnd::Aborted(finalization_guard);
                    // Nothing usable to persist, but the message still gets
                    // consumed — leave a diagnosable trace.
                    warn!(
                        agent_id = %agent.id,
                        stop_reason = ?stop_reason,
                        "LLM returned an empty completion; nothing persisted"
                    );
                }
                break;
            }

            drop(outcome_guard);

            // Record activity for the skill scout's gate (≥1 tool call this
            // turn). Persistent agents only — ephemeral ids would leak the tracker.
            if agent.ephemeral_parent_id.is_none() {
                crate::skills::scout::note_activity(&self.scout_tracker, &agent.id);
            }

            let task_labels = tools::task_metadata::labels(&tool_calls, &task_metadata_tools);
            self.history_append_activity(
                &agent.id,
                &assistant_msg,
                None,
                "self",
                None,
                &task_labels,
            )
            .await?;

            let tool_ctx = ToolContext {
                pool: &self.pool,
                agent_id: &agent.id,
                config: &self.tools_config,
                workspace: &self.workspace_config,
                limits: &self.limits_config,
                skills: &self.skills_config,
                mcp_config: &self.mcp_config,
                api: &self.api_config,
                events: &self.events,
                sandbox: &self.sandbox,
                protected_paths: &self.protected_paths,
                uploads_dir: &self.uploads_dir,
                injected_integrations: &injected_integrations,
                resolved_tiers: &self.resolved_tiers,
                workspace_dir: self.workspace_dir.as_deref(),
                shared_dir: self.shared_dir.as_deref(),
                github,
                github_config: &self.github_config,
                credential_key: &self.credential_key,
                mcp: &self.mcp,
                demos: self.demos.clone(),
                mcp_namespace_map: &mcp_namespace_map,
                ephemeral_parent_id: agent.ephemeral_parent_id.as_deref(),
                is_skill_scout: agent.is_skill_scout,
                interrupt_map: &self.interrupt_map,
                sync_parked: &self.sync_parked,
                watcher_runtime: &self.watcher_runtime,
            };
            let mut tool_responses = Vec::new();
            let mut activity = tools::ToolActivity::default();
            let mut pending_binary_parts: Vec<ContentPart> = Vec::new();
            // Parallel to `pending_binary_parts`: real source path per part.
            let mut pending_binary_src_paths: Vec<String> = Vec::new();
            // Set if the tool loop breaks on interrupt; the post-loop block
            // writes the framing message and emits AgentInterrupted from this.
            let mut tool_loop_interrupted = None;

            for call in &tool_calls {
                if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                    tool_loop_interrupted = Some((cause, tools::DispatchState::NotStarted));
                    break;
                }

                let dispatch_args = tools::task_metadata::arguments(
                    &call.fn_arguments,
                    task_metadata_tools.contains(&call.fn_name),
                );
                debug!(
                    "Tool: {} args: {}",
                    call.fn_name,
                    redact_tool_args(&dispatch_args)
                );

                let call_fp = args_fingerprint(&call.fn_name, &dispatch_args);
                let mut receipt = tools::Receipt {
                    call_id: &call.call_id,
                    ..Default::default()
                };
                let result = if cut_off.contains(&call.call_id) {
                    ToolResult::Error(CUT_OFF_TOOL_ERROR.to_string())
                } else if let Some(err) = check_send_message_dup_cap(
                    &mut send_message_dup_counter,
                    &call.fn_name,
                    &dispatch_args,
                    send_message_dup_cap,
                ) {
                    ToolResult::Error(err)
                } else if let Some(err) =
                    check_failed_call_cap(&failed_call_counter, call_fp, failed_call_cap)
                {
                    ToolResult::Error(err)
                } else {
                    let transcript: &[ChatMessage] = messages;
                    let verdict = async {
                        if call.fn_name == tool_approval_retry::TOOL {
                            let user = approval_user.ok_or_else(|| {
                                ToolResult::Error(
                                    "Tool approval requires this turn's single originating human"
                                        .into(),
                                )
                            })?;
                            let claimed = blocked_writes
                                .claim(&dispatch_args)
                                .map_err(|error| ToolResult::Error(error.into()))?;
                            return self
                                .wait_for_write_approval(
                                    agent,
                                    user,
                                    claimed,
                                    &tool_ctx,
                                    transcript,
                                    &mcp_namespace_map,
                                )
                                .await
                                .map(|(write, expires)| ToolInvocation::Retry(write, expires))
                                .map_err(ToolResult::Error);
                        }
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        let protected = if call.fn_name == "bash" && tools::agent_ns::is_native() {
                            let judges = crate::approval::JudgeSource::default();
                            let gate =
                                self.approval_ctx(agent, &judges, transcript, &mcp_namespace_map);
                            Box::pin(tools::protected_build::prepare(
                                &gate,
                                &tool_ctx.config.bash,
                                tool_ctx.sandbox,
                                &dispatch_args,
                            ))
                            .await
                        } else {
                            None
                        };
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        let protected = if let Some(build) = protected {
                            use crate::authorization::lineage;
                            let controls = lineage::checkpoint(&self.pool, &agent.id)
                                .await
                                .map_err(|_| {
                                    ToolResult::Error(crate::approval::CONTROLS_UNAVAILABLE.into())
                                })?;
                            let authority = lineage::snapshot(&self.pool, &agent.id).await;
                            if !crate::approval::restricted(authority.as_ref()) {
                                if !lineage::uninterrupted(&self.pool, &agent.id, &controls).await {
                                    return Err(ToolResult::Error(
                                        crate::approval::AUTHORIZATION_CHANGED.into(),
                                    ));
                                }
                                return Ok(ToolInvocation::Protected(build));
                            }
                            Some(build)
                        } else {
                            None
                        };
                        let candidate = if approval_user.is_some() {
                            DeniedWrite::capture(&tool_ctx, &call.fn_name, &dispatch_args).await
                        } else {
                            None
                        };
                        let (decision, scope) = Box::pin(self.judge_tool(
                            agent,
                            &call.fn_name,
                            &dispatch_args,
                            transcript,
                            &mcp_namespace_map,
                            communication_reply,
                        ))
                        .await;
                        match decision {
                            crate::approval::Decision::Allow => {
                                #[cfg(any(target_os = "linux", target_os = "macos"))]
                                if let Some(build) = protected {
                                    return Ok(ToolInvocation::Protected(build));
                                }
                                Ok(ToolInvocation::Current(scope))
                            }
                            blocked => Err(ToolResult::Error(
                                blocked_writes.blocked(blocked, scope, candidate),
                            )),
                        }
                    };
                    let latch = interrupt_rx.clone();
                    let activity = &mut activity;
                    let dispatch_args_ref = &dispatch_args;
                    let (tool_ctx, mcp_namespace_map) = (&tool_ctx, &mcp_namespace_map);
                    let current = &mut receipt;
                    let dispatch = move |invocation| async move {
                        current.state = tools::DispatchState::Unknown;
                        let retry;
                        let (name, args, approved, http, expires) = match invocation {
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            ToolInvocation::Protected(build) => return build.run().await,
                            ToolInvocation::Current(scope) => (
                                call.fn_name.as_str(),
                                dispatch_args_ref,
                                scope.file,
                                scope.http,
                                None,
                            ),
                            ToolInvocation::Retry(write, expires) => {
                                retry = write;
                                (
                                    retry.name,
                                    &retry.args,
                                    Some(tools::agent_fs::ApprovedTarget::RetryWrite(retry.pin)),
                                    None,
                                    Some(expires),
                                )
                            }
                        };
                        let run = Box::pin(tools::agent_fs::with_approved_target(
                            approved,
                            tools::execute_tool_with_activity(
                                tool_ctx,
                                name,
                                args,
                                Some(activity),
                                http.as_ref(),
                                current,
                            ),
                        ));
                        if let Some(expires) = expires {
                            let result =
                                tools::agent_fs::with_retry_window(expires, latch, run).await;
                            if matches!(result, ToolResult::Success(_)) {
                                crate::approval::note_file_tool_write(&agent.id, name, args);
                            }
                            result
                        } else if name == "use_tool" {
                            let mut gate =
                                self.approval_broker(agent, transcript, mcp_namespace_map);
                            gate.interrupt = Some(latch);
                            crate::approval::with_broker(gate, run).await
                        } else {
                            run.await
                        }
                    };
                    // Dropping the tool future on interrupt cancels it. Caveat:
                    // dropping mid multi-DB-write tools (spawn_agent,
                    // send_message+callback, create_* integration) can partially
                    // commit state the interrupted result won't undo — accepted.
                    match super::approval_gate::admit(interrupt_rx, verdict, dispatch).await {
                        super::approval_gate::Admitted::Done(r) => r,
                        super::approval_gate::Admitted::Interrupted(cause) => {
                            tool_loop_interrupted = Some((cause, receipt.state));
                            break;
                        }
                    }
                };
                record_tool_outcome(
                    &mut failed_call_counter,
                    call_fp,
                    matches!(result, ToolResult::Error(_)),
                );
                let input_budget = self.input_budget().min(120_000);
                let mut result = result;
                let content = match &mut result {
                    ToolResult::Success(v) => {
                        if matches!(receipt.state, tools::DispatchState::Shell(_))
                            || matches!(
                                call.fn_name.as_str(),
                                "shell_read" | "shell_write" | "shell_kill"
                            )
                        {
                            tools::shell_sessions::bound_preview(v, input_budget / 4);
                        }
                        let s = v.to_string();
                        debug!("Tool result: {} -> ok ({}B)", call.fn_name, s.len());
                        s
                    }
                    ToolResult::SuccessWithBinary(v, parts) => {
                        // Reference the tool's real target, never a same-named
                        // file reconstructed under uploads_dir.
                        let path = v
                            .get("path")
                            .and_then(|p| p.as_str())
                            .or_else(|| v.get("filename").and_then(|p| p.as_str()))
                            .unwrap_or("unknown");
                        for _ in 0..parts.len() {
                            pending_binary_src_paths.push(path.to_string());
                        }
                        pending_binary_parts.extend(parts.clone());
                        let s = v.to_string();
                        debug!(
                            "Tool result: {} -> ok+binary ({}B, {} parts)",
                            call.fn_name,
                            s.len(),
                            parts.len()
                        );
                        s
                    }
                    ToolResult::Error(e) => {
                        warn!("Tool result: {} -> ERROR: {}", call.fn_name, e);
                        let value = if let tools::DispatchState::Shell(session) = &receipt.state {
                            let mut value = session.snapshot();
                            value["error"] = serde_json::json!(e);
                            tools::shell_sessions::bound_preview(&mut value, input_budget / 4);
                            value
                        } else {
                            serde_json::json!({"error":e})
                        };
                        value.to_string()
                    }
                };

                let content =
                    context::ingress::bound_text(&content, input_budget, Some(self.archive()))?;
                let content = cap_tool_response(content, &call.fn_name);
                // Scene receipts can be paginated separately from their calls.
                let mut response = ToolResponse::new(call.call_id.clone(), content);
                if call.fn_name == "publish_scene" {
                    response.fn_name = Some(call.fn_name.clone());
                }
                tool_responses.push(response);
                if let Some(view) = publisher {
                    let binary = (!pending_binary_parts.is_empty()).then(|| {
                        super::message_builder::tool_binary_history_references(
                            &pending_binary_parts,
                            &self.uploads_dir,
                            &pending_binary_src_paths,
                        )
                    });
                    view.tools(
                        messages,
                        &assistant_msg,
                        &tool_calls,
                        &tool_responses,
                        binary,
                    );
                }
            }

            if let Some((cause, state)) = &tool_loop_interrupted {
                for (index, remaining) in tool_calls[tool_responses.len()..].iter().enumerate() {
                    let state = if index == 0 {
                        state
                    } else {
                        &tools::DispatchState::NotStarted
                    };
                    if let Some(payload) =
                        interrupted_tool_result_payload(&remaining.fn_name, *cause, state)
                    {
                        tool_responses.push(ToolResponse::new(remaining.call_id.clone(), payload));
                    }
                }
            }
            // Save tool results (includes synthetic "interrupted" entries
            // when tool_loop_interrupted — keeps tool_use/tool_result balance).
            let tool_msg = build_tool_results_message(tool_responses.clone());
            let mut waiters = HashSet::new();
            activity
                .awaiting_authorization
                .retain(|id| waiters.insert(id.clone()));
            activity
                .shown_integrations
                .extend(activity.awaiting_authorization.iter().cloned());
            activity
                .shown_integrations
                .retain(|id| shown_integrations.insert(id.clone()));
            if activity.shown_integrations.is_empty() && activity.awaiting_authorization.is_empty()
            {
                self.history_append_and_emit(&agent.id, &tool_msg, None, "self")
                    .await?;
            } else {
                let row = db::append_tool_activity(
                    &self.pool,
                    &agent.id,
                    &tool_msg,
                    activity.shown_integrations,
                    &activity.awaiting_authorization,
                )
                .await?;
                emit_history_entry(&self.events, &agent.id, &tool_msg, "self", &row);
                for id in &activity.awaiting_authorization {
                    self.mcp.notify_authorization_waiters(id).await;
                }
            }

            // Assistant + tool_results are saved, so the balance already holds.
            if let Some((cause, _)) = tool_loop_interrupted {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Tool execution interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(TurnEnd::Interrupted(cause));
            }

            // genai workaround: Binary content parts only serialize for
            // user-role messages, so inject a fake user message. Persisted
            // to DB (history reload) but no SSE — internal plumbing only.
            let binary_msg = if !pending_binary_parts.is_empty() {
                // Persist the tool's real source path for later turns; the
                // outgoing copy uses the destination model's native gate.
                let retained = super::message_builder::tool_binary_history_references(
                    &pending_binary_parts,
                    &self.uploads_dir,
                    &pending_binary_src_paths,
                );
                let outgoing = ChatMessage::user(MessageContent::from_parts(
                    super::message_builder::prepare_binaries_for_provider(
                        pending_binary_parts,
                        self.media_target().await,
                        &self.uploads_dir,
                        &pending_binary_src_paths,
                    ),
                ));
                db::append_history_message(&self.pool, &agent.id, &retained, None, Some("self"))
                    .await?;
                Some(outgoing)
            } else {
                None
            };

            // Order matters: assistant(tool_calls) → tool(responses) → user(binary)
            messages.push(assistant_msg);
            for tr in tool_responses {
                messages.push(ChatMessage::from(tr));
            }
            if let Some(msg) = binary_msg {
                messages.push(msg);
            }

            // If a called tool mutates integrations, rebuild tools_def/
            // injected_integrations/mcp_namespace_map so new integrations
            // are callable same-turn. Name-gated, not always-rebuild: a
            // rebuild costs a DB query + read-lock-clone per MCP integration.
            const INTEGRATION_MUTATING_TOOLS: &[&str] = &[
                "create_http_integration",
                "update_http_integration",
                "delete_http_integration",
                "create_inbound_webhook",
                "create_mcp_integration",
                "create_remote_mcp_integration",
                "create_schedule",
                "attach_integration",
                "delete_schedule",
                "update_schedule",
            ];
            let any_mutated = tool_calls
                .iter()
                .any(|c| INTEGRATION_MUTATING_TOOLS.contains(&c.fn_name.as_str()));
            if any_mutated {
                let (new_tools_def, new_injected, new_map, new_metadata_tools) =
                    self.build_tool_artifacts(agent).await;
                task_metadata_tools = new_metadata_tools;
                let new_tools = context::ingress::RequestTools::new(new_tools_def)?;
                context::ingress::check_request_bytes(&[], &new_tools, self.input_budget())?;
                request_tools = new_tools;
                injected_integrations = new_injected;
                mcp_namespace_map = new_map;
                debug!(
                    agent_id = %agent.id,
                    "tool catalog refreshed mid-turn (integration-mutating tool was called)"
                );
            }

            if !cut_off.is_empty() {
                if continued {
                    self.append_truncation_notice(&agent.id).await?;
                    break;
                }
                continued = true;
            }
        }

        Ok(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_projection_guards_trailing_role_before_marking_cache() {
        use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent};
        let messages = vec![
            ChatMessage::system("standing"),
            ChatMessage::user("question"),
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::ReasoningContent("private reasoning".into()),
            ])),
        ];
        let projected = super::prepare_request_messages(messages, None, "claude-opus-4-8");
        let last = projected.last().unwrap();
        assert_eq!(last.role, ChatRole::User);
        assert!(last.options.as_ref().unwrap().cache_control.is_some());
    }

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
