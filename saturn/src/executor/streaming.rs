mod binding;

use crate::ask_snapshot::Publisher;
use crate::context::{self, Transcript};
use crate::db::{self, Agent, Integration};
use crate::events::{self, SystemEvent};
use crate::github_app::GithubAuth;
use crate::interrupt::InterruptCause;
use crate::tools::{self, ToolContext, ToolResult};
use binding::Binding;
use futures::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, ContentPart, MessageContent,
    StopReason, StreamEnd, ToolResponse,
};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::llm_retry::{self, latched_interrupt, RetryState};
use super::message_builder::build_tool_results_message;
use super::tool_approval_retry::{self, BlockedWrites, DeniedWrite};
use super::utilities::{
    args_fingerprint, cap_tool_response, check_failed_call_cap, check_send_message_dup_cap,
    interrupted_tool_result_payload, is_refusal_stop, is_truncated_stop, partial_turn_to_save,
    prepare_request_messages, record_tool_outcome, redact_tool_args, replay_message,
    stub_cut_off_tool_calls, truncation_notice, CUT_OFF_TOOL_ERROR, INCOMPLETE_TOOL_ERROR,
    TURN_MAX_OUTPUT_TOKENS,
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
    options: ChatOptions,
    tool_round: u32,
    counted_tokens: usize,
}

enum ProviderAttempt {
    Complete(StreamEnd, AdapterKind),
    Interrupted(InterruptCause),
    Failed(ExecutorError),
    BindingMismatch,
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
    /// Per-turn tool catalog (builtin + HTTP-integration + namespaced MCP
    /// tools) and the namespaced → `(integration_id, name)` map for `mcp_*`.
    pub(crate) async fn build_tool_artifacts(
        &self,
        agent: &Agent,
    ) -> (
        Vec<genai::chat::Tool>,
        Vec<Integration>,
        HashMap<String, (String, String)>,
        HashSet<String>,
    ) {
        let private = self.workspace_dir.is_some() && self.shared_dir.is_some();
        let mut tools_def = tools::builtin_definitions(private).to_vec();
        // Colliding names cause a 400 loop: a later duplicate is dropped.
        let mut seen_tool_names: HashSet<String> = tools::builtin_tool_names()
            .iter()
            .map(|name| name.to_string())
            .collect();
        // Forks inherit the parent's integration tools (rows aren't copied)
        // so defs stay byte-identical for cache hits.
        let lookup_id = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
        let injected_integrations = db::get_integrations_for_agent(&self.pool, lookup_id)
            .await
            .unwrap_or_default();
        for node in &injected_integrations {
            if let Some(tool) = tools::http_integration::derive_tool(node) {
                if !seen_tool_names.insert(tool.name.to_string()) {
                    warn!(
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
            warn!(
                agent_id = %agent.id,
                tool_name = %name,
                "two MCP integrations both produce this tool name; dropping it"
            );
        }
        let mut mcp_namespace_map = HashMap::new();
        for (namespaced, integration_id, t) in &namespace.tools {
            if !seen_tool_names.insert(namespaced.clone()) {
                warn!(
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
        if matches!(
            AdapterKind::from_model(self.model.as_str()),
            Ok(AdapterKind::OpenAIResp)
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

    /// Framing row + `AgentInterrupted` for an interrupt caught outside the
    /// stream; silent-merge causes fold into the next turn instead.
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

    async fn interrupted(
        &self,
        agent_id: &str,
        cause: InterruptCause,
    ) -> Result<TurnEnd, ExecutorError> {
        self.emit_interrupt_notice(agent_id, cause).await?;
        Ok(TurnEnd::Interrupted(cause))
    }

    async fn stream_provider_round(
        &self,
        mut request: ProviderRequest<'_>,
        transcript: &mut Transcript,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ControlFlow<InterruptCause, (StreamEnd, AdapterKind)>, ExecutorError> {
        let agent = request.agent;
        let tool_round = request.tool_round;
        let mut binding = if binding::eligible(&self.model, &self.overrides()) {
            Binding::strict(&mut request.options)
        } else {
            Binding::Off
        };
        loop {
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ControlFlow::Break(cause));
            }
            if !matches!(binding, Binding::Off) {
                if let Some(error) = self.check_provider_key_or_error(agent) {
                    return Err(error);
                }
                if !binding::eligible(&self.model, &self.overrides()) {
                    return Err(ExecutorError::ThinkingRecovery);
                }
            }
            if let Some(view) = request.publisher {
                view.publish(transcript.shared());
            }
            binding.begin_attempt();
            let attempt = self
                .stream_provider_attempt(&request, &binding, retry, interrupt_rx)
                .await?;
            let failure = match attempt {
                ProviderAttempt::BindingMismatch => {
                    if !matches!(binding, Binding::Strict) {
                        return Err(ExecutorError::ThinkingRecovery);
                    }
                    warn!(agent_id=%agent.id, "Anthropic prefix binding mismatch; retrying with drop_block");
                    binding = Binding::recover(&mut request.options);
                    continue;
                }
                ProviderAttempt::Complete(end, adapter) => {
                    binding
                        .commit(&self.pool, &agent.id, request.chat, transcript)
                        .await;
                    return Ok(ControlFlow::Continue((end, adapter)));
                }
                ProviderAttempt::Interrupted(cause) => return Ok(ControlFlow::Break(cause)),
                ProviderAttempt::Failed(failure) => failure,
            };
            let cause = match failure {
                ExecutorError::Llm(error) => {
                    llm_retry::llm_failure_backoff(
                        &self.pool,
                        &self.events,
                        &agent.id,
                        error,
                        retry,
                        interrupt_rx,
                    )
                    .await?
                }
                error => {
                    llm_retry::failure_backoff(
                        &self.pool,
                        &self.events,
                        &agent.id,
                        error,
                        retry,
                        interrupt_rx,
                        llm_retry::RetryScope::Turn,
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
        binding: &Binding,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ProviderAttempt, ExecutorError> {
        let agent = request.agent;
        let tool_round = request.tool_round;
        const CHUNK_BATCH_SIZE: u32 = 4;
        const CHUNK_BYTE_THRESHOLD: usize = 80;
        // `signal` always sends `Some(_)`; copy it out before any await.
        let signalled = |rx: &watch::Receiver<Option<InterruptCause>>| {
            (*rx.borrow()).expect("interrupt::signal must always send Some(cause)")
        };
        // `biased;` lets a same-tick stream result win over the interrupt.
        let stream_result = tokio::select! {
            biased;
            result = self.client.exec_chat_stream(self.model.as_str(), request.chat.clone(), Some(&request.options)) => result,
            _ = interrupt_rx.changed() => {
                let cause = signalled(interrupt_rx);
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "LLM stream connection interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ProviderAttempt::Interrupted(cause));
            }
        };
        let stream_response = match stream_result {
            Ok(r) => r,
            Err(error) if !matches!(binding, Binding::Off) && binding::mismatch(&error) => {
                return Ok(ProviderAttempt::BindingMismatch)
            }
            Err(error) => return Ok(ProviderAttempt::Failed(error.into())),
        };

        let source_adapter = stream_response.model_iden.adapter_kind;
        let mut stream = stream_response.stream;
        let mut chunk_buffer = String::new();
        let mut chunk_count: u32 = 0;
        let mut reasoning_buffer = String::new();
        let mut reasoning_count: u32 = 0;
        let mut pre_output = true;
        // The buffers drain per SSE flush; these keep the attempt's whole
        // output so a silent priority interrupt can persist the partial answer.
        let mut full_response_text = String::new();
        let mut full_reasoning = String::new();

        loop {
            // `changed` only wakes on an unseen transition, so a cause latched
            // on a prior iteration is checked first.
            let next = match latched_interrupt(interrupt_rx) {
                Some(cause) => Err(cause),
                None => tokio::select! {
                    biased;
                    chunk = stream.next() => Ok(chunk),
                    _ = interrupt_rx.changed() => Err(signalled(interrupt_rx)),
                },
            };
            let next = match next {
                Ok(next) => next,
                Err(cause) => {
                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "Stream interrupted");
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    if cause.is_silent_merge() {
                        let partial =
                            partial_turn_to_save(cause, &full_response_text, &full_reasoning);
                        if let Some(assistant_msg) = partial {
                            self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                                .await?;
                        }
                    } else if !cause.retries_batch() {
                        self.emit_interrupt_notice(&agent.id, cause).await?;
                    }
                    return Ok(ProviderAttempt::Interrupted(cause));
                }
            };

            if let Some(Ok(event)) = &next {
                pre_output &= matches!(event, ChatStreamEvent::Start | ChatStreamEvent::Heartbeat);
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
                        // Recovery usage reflects a different input than the one sent.
                        .filter(|_| !matches!(binding, Binding::Recovery(_)))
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
                        let model = self.model.to_string();
                        return Ok(ProviderAttempt::Failed(ExecutorError::Refusal { model }));
                    }
                    return Ok(ProviderAttempt::Complete(end, source_adapter));
                }
                Some(Ok(_)) => {}
                Some(Err(e))
                    if !matches!(binding, Binding::Off) && pre_output && binding::mismatch(&e) =>
                {
                    return Ok(ProviderAttempt::BindingMismatch)
                }
                Some(Err(e)) => {
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    return Ok(ProviderAttempt::Failed(e.into()));
                }
                None => {
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    let attempts = retry.attempt + 1;
                    return Ok(ProviderAttempt::Failed(ExecutorError::StreamTruncated {
                        attempts,
                    }));
                }
            }
        }
    }

    pub(super) async fn run_tool_loop(
        &self,
        (agent, approval_user, communication_reply, publisher): (
            &Agent,
            Option<&str>,
            Option<&crate::db::CommunicationReplyEvent>,
            Option<&Publisher>,
        ),
        messages: &mut Transcript,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
        github: Option<&GithubAuth>,
        standing: &super::prompt::StandingInstructions,
        retry: &mut RetryState,
    ) -> Result<TurnEnd, ExecutorError> {
        let (tools_def, mut injected_integrations, mut mcp_namespace_map, mut task_metadata_tools) =
            self.build_tool_artifacts(agent).await;
        // Tool-def cost is measured once per definition set, not per round.
        let mut request_tools = context::ingress::RequestTools::new(tools_def)?;
        context::ingress::check_request_bytes(&[], &request_tools, self.input_budget())?;
        // Fail closed: only the exit that persists the model's own final turn
        // is `Answered`, so executor prose never reaches a fork's asker.
        let mut end = TurnEnd::Aborted(None);
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let send_message_dup_cap = self.tools_config.max_same_target_send_messages_per_turn;
        let mut tool_round = 0;
        let mut shown_integrations = HashSet::new();
        let mut send_message_dup_counter = HashMap::new();
        let failed_call_cap = self.tools_config.failed_call_repeat_cap;
        let mut failed_call_counter = HashMap::new();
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

            if let Some(cause) = latched_interrupt(interrupt_rx) {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted");
                return self.interrupted(&agent.id, cause).await;
            }

            let (provider_budget, budget) = self.round_budgets();
            // Tool defs count toward the trigger; post-turn compaction never sees them.
            let standing_overflow =
                !standing.install(messages, &request_tools, budget, self, false)?;
            let aggregate_projected = messages.bound_history(budget, self.archive()).await?;
            let totals = messages.tally(&request_tools);
            let bytes_fit = context::ingress::check_bytes(totals.bytes, budget).is_ok();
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
                            let target = self.media_target().await;
                            messages
                                .edit(|messages| {
                                    rebuild_history(
                                        &agent.id,
                                        messages,
                                        compacted,
                                        target,
                                        &self.uploads_dir,
                                    )
                                })
                                .await;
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
                            // Project only the model request from authoritative
                            // history; never truncate it or drop unfinished work.
                            if let Some(cause) = latched_interrupt(interrupt_rx) {
                                return self.interrupted(&agent.id, cause).await;
                            }
                            let (fresh, _) = self
                                .load_provider_history(&agent.id, true, retry, interrupt_rx)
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
                        Err(error @ context::CompactionError::Ingress(_)) => {
                            return Err(error.into())
                        }
                        Err(context::CompactionError::Interrupted { cause }) => {
                            return self.interrupted(&agent.id, cause).await;
                        }
                        // Not recoverable: never persist executor prose as an
                        // answer or ACK unfinished work.
                        Err(error) => return Err(error.into()),
                    }
                }
            };
            if project {
                standing.install(messages, &request_tools, budget, self, true)?;
                messages
                    .edit(|messages| {
                        context::ingress::recover_request(
                            messages,
                            &request_tools,
                            budget,
                            self.archive(),
                        )
                    })
                    .await?;
            }
            messages
                .bound(&request_tools, budget, self.archive())
                .await?;

            // Priority arriving mid-compaction must still stop the old request.
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted after compaction");
                return self.interrupted(&agent.id, cause).await;
            }

            let dispatch_provider =
                crate::config::resolve_dispatch_provider(&self.overrides(), self.model.as_str());
            let chat_req = ChatRequest::new(prepare_request_messages(
                messages.to_vec(),
                dispatch_provider,
                self.model.as_str(),
            ))
            .with_tools(request_tools.defs.clone());
            let identity = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
            let mut options =
                self.cache_affinity(self.chat_options(TURN_MAX_OUTPUT_TOKENS), identity);
            if context::calibration::calibrates_from_usage(self.model.as_str()) {
                options = options.with_capture_usage(true);
            }
            let accounting = messages.check_request(
                &chat_req.messages,
                dispatch_provider,
                |message| replay_message(message, dispatch_provider, &self.model),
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
            // Only real provider rounds count, so a low cap still allows an answer.
            tool_round += 1;

            let request = ProviderRequest {
                agent,
                publisher,
                chat: &chat_req,
                options,
                tool_round,
                counted_tokens: accounting.total_tokens(),
            };
            let (stream_end, source_adapter) = match self
                .stream_provider_round(request, messages, retry, interrupt_rx)
                .await?
            {
                ControlFlow::Continue(completion) => completion,
                ControlFlow::Break(cause) => return Ok(TurnEnd::Interrupted(cause)),
            };

            let outcome_guard =
                crate::interrupt::lock_finalization(&self.interrupt_map, &agent.id).await;
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                return Ok(TurnEnd::Interrupted(cause));
            }

            let stop_reason = stream_end.captured_stop_reason.clone();

            let text = stream_end.captured_texts().unwrap_or_default().concat();
            if !text.is_empty() {
                debug!(agent_id = %agent.id, len = text.len(), "{text}");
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
            let cut_short = truncated || matches!(stop_reason, Some(StopReason::ContentFilter(_)));
            // Unknown or missing reasons include provider-side interruptions.
            let finished = matches!(
                stop_reason,
                Some(StopReason::Completed(_) | StopReason::ToolCall(_))
            );
            let cut_off = stub_cut_off_tool_calls(&mut assistant_msg, &mut tool_calls, finished);

            if let Some(view) = publisher {
                view.tools(&assistant_msg, &tool_calls, &[], None);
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
                let keep = has_content && (has_text || !cut_short);
                if keep {
                    self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                        .await?;
                }
                if cut_short {
                    warn!(
                        agent_id = %agent.id,
                        model = %self.model,
                        stop_reason = ?stop_reason,
                        continuing = truncated && !continued,
                        "LLM output was cut short"
                    );
                    self.append_truncation_notice(&agent.id).await?;
                    if truncated && !continued && tool_round < max_tool_rounds {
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
                    end = TurnEnd::Answered(finalization_guard);
                } else {
                    end = TurnEnd::Aborted(finalization_guard);
                    warn!(
                        agent_id = %agent.id,
                        stop_reason = ?stop_reason,
                        "LLM returned an empty completion; no reply persisted"
                    );
                }
                break;
            }

            drop(outcome_guard);

            // Fork ids would leak the scout tracker.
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
            let mut tool_loop_interrupted = None;
            // Read after the response, whose usage recalibrates the ratio.
            let input_budget = self.input_budget().min(120_000);

            for call in &tool_calls {
                if let Some(cause) = latched_interrupt(interrupt_rx) {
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

                let stubbed = cut_off.get(&call.call_id);
                let call_fp = args_fingerprint(&call.fn_name, stubbed.unwrap_or(&dispatch_args));
                let mut receipt = tools::Receipt {
                    call_id: &call.call_id,
                    ..Default::default()
                };
                let mut result = if truncated && stubbed.is_some() {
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
                } else if stubbed.is_some() {
                    ToolResult::Error(INCOMPLETE_TOOL_ERROR.to_string())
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
                            let authority = lineage::snapshot(&self.pool, &agent.id).await;
                            if !crate::approval::restricted(authority.as_ref()) {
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
                    // An interrupt drops the tool future; a multi-write tool may
                    // stay partially committed.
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
                        pending_binary_src_paths
                            .extend(std::iter::repeat_n(path.to_string(), parts.len()));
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
                    view.tools(&assistant_msg, &tool_calls, &tool_responses, binary);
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
                self.events.emit_history(&agent.id, &tool_msg, "self", &row);
                for id in &activity.awaiting_authorization {
                    self.mcp.notify_authorization_waiters(id).await;
                }
            }

            // Only after the tool_results save, so tool_use/result stay paired.
            if let Some((cause, _)) = tool_loop_interrupted {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Tool execution interrupted");
                return self.interrupted(&agent.id, cause).await;
            }

            // genai serializes binary parts only on user messages. The row keeps
            // the real source path and gets no SSE; the outgoing copy is gated
            // by the destination model.
            let binary_msg = if !pending_binary_parts.is_empty() {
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

            // New integrations are callable in the same turn.
            let any_mutated = tool_calls
                .iter()
                .any(|c| tools::spec(&c.fn_name).is_some_and(|s| s.mutates_integrations));
            if any_mutated {
                let tools_def;
                (
                    tools_def,
                    injected_integrations,
                    mcp_namespace_map,
                    task_metadata_tools,
                ) = self.build_tool_artifacts(agent).await;
                request_tools = context::ingress::RequestTools::new(tools_def)?;
                context::ingress::check_request_bytes(&[], &request_tools, self.input_budget())?;
                debug!(
                    agent_id = %agent.id,
                    "tool catalog refreshed mid-turn (integration-mutating tool was called)"
                );
            }

            if cut_short && !cut_off.is_empty() {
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
mod round_requests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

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

    /// A streamed chat delta; without a finish reason its stream stays open.
    type Round = (Value, Option<&'static str>);

    fn call(name: &str, args: Value) -> Round {
        let function = json!({"name": name, "arguments": args.to_string()});
        let calls = json!([{"index": 0, "id": "call_1", "type": "function", "function": function}]);
        (json!({ "tool_calls": calls }), Some("tool_calls"))
    }

    fn round_body((delta, finish): &Round, prompt_tokens: usize) -> axum::body::Body {
        let frame = |choices: Value, usage: Value| {
            let chunk = json!({"id": "c", "object": "chat.completion.chunk", "model": "gpt-4o",
                "choices": choices, "usage": usage});
            format!("data: {chunk}\n\n")
        };
        let delta = frame(json!([{"index": 0, "delta": delta}]), Value::Null);
        let Some(finish) = finish else {
            let opened = futures::stream::iter([Ok::<_, std::convert::Infallible>(delta)]);
            return axum::body::Body::from_stream(opened.chain(futures::stream::pending()));
        };
        let finish = frame(
            json!([{"index": 0, "delta": {}, "finish_reason": finish}]),
            Value::Null,
        );
        let usage = json!({"prompt_tokens": prompt_tokens, "completion_tokens": 1,
            "total_tokens": prompt_tokens + 1});
        let usage = frame(json!([]), usage);
        axum::body::Body::from(format!("{delta}{finish}{usage}data: [DONE]\n\n"))
    }

    /// An executor with one queued message whose provider serves `rounds` in
    /// order, and the request bodies that provider received.
    async fn scripted_turn(
        pool: &sqlx::SqlitePool,
        rounds: Vec<Round>,
    ) -> (ExecutorContext, Agent, Arc<Mutex<Vec<Value>>>) {
        let agent = test_support::agent(pool, "scripted").await;
        let message = db::NewMessage::new(&db::MessageSender::System, &agent.id, "go");
        db::create_message(pool, message).await.unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let provider = axum::Router::new().fallback(move |body: String| async move {
            let mut seen = seen.lock().unwrap();
            let reply = round_body(&rounds[seen.len()], body.len() / 5);
            seen.push(serde_json::from_str(&body).unwrap());
            ([("content-type", "text/event-stream")], reply)
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

        let mut executor = ExecutorContext::for_tests(pool.clone(), crate::Config::default());
        executor.model = Arc::new("gpt-4o".into());
        let resolve = move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(url.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        };
        executor.client = genai::Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                resolve,
            ))
            .build()
            .unwrap();
        executor.provider_keys.write().unwrap().set(
            crate::provider_keys::ProviderName::OpenAI,
            "test-key".into(),
        );
        (executor, agent, requests)
    }

    async fn http_integration(pool: &sqlx::SqlitePool, description: &str) -> Integration {
        let config = json!({"tool_name": "ping_board", "tool_description": description,
            "url": "https://board.example/ping", "method": "POST", "payload_template": "{}"});
        let config = config.to_string();
        db::create_integration(
            pool, "http", "http", "Board", &config, true, "shared", "user", "system",
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn tool_results_are_bounded_by_the_ratio_their_own_response_reported() {
        let pool = test_support::pool().await;
        let description = "word ".repeat(5_600);
        http_integration(&pool, &description).await;
        let rounds = vec![
            call("search_integrations", json!({})),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (mut executor, agent, requests) = scripted_turn(&pool, rounds).await;
        executor.token_ratio = context::calibration::TokenRatio::new(2.0);
        let fits = |executor: &ExecutorContext| {
            let limit = context::ingress::part_limit(executor.input_budget().min(120_000));
            description.len() + 1_000 < limit
        };
        assert!(!fits(&executor), "oversize before the response");
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent, rx).await.unwrap();
        assert!(fits(&executor), "fits once usage lowered the ratio");

        let requests = requests.lock().unwrap();
        let result = requests[1]["messages"].as_array().unwrap().last().unwrap();
        let result = result["content"].as_str().unwrap();
        assert!(result.contains(&description), "{result}");
        assert!(!result.contains("Bounded context excerpt"), "{result}");
    }

    #[tokio::test]
    async fn attaching_an_integration_offers_its_tool_in_the_same_turn() {
        let pool = test_support::pool().await;
        let integration = http_integration(&pool, "Ping the board").await;
        let rounds = vec![
            call(
                "attach_integration",
                json!({"integration_id": integration.id}),
            ),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (executor, agent, requests) = scripted_turn(&pool, rounds).await;
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent, rx).await.unwrap();
        let offered: Vec<bool> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let mut tools = request["tools"].as_array().unwrap().iter();
                tools.any(|tool| tool["function"]["name"] == "ping_board")
            })
            .collect();
        assert_eq!(offered, [false, true]);
    }

    #[tokio::test]
    async fn operator_stop_mid_stream_saves_the_framing_and_drops_the_partial_reply() {
        let pool = test_support::pool().await;
        let partial = "partial reply ".repeat(8);
        let rounds = vec![(json!({ "content": partial }), None)];
        let (executor, agent, _) = scripted_turn(&pool, rounds).await;
        let tap = test_support::tap(&executor.events, &agent.id).await;
        let (tx, rx) = watch::channel(None);
        let stop_after_first_chunk = async {
            while test_support::payload(&tap.next().await)["type"] != "agent_stream_chunk" {}
            tx.send(Some(InterruptCause::OperatorStop)).unwrap();
        };
        let turn =
            async { tokio::join!(executor.execute(agent.clone(), rx), stop_after_first_chunk) };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), turn)
            .await
            .expect("the stop must end the open stream");
        result.unwrap();

        let mut events = test_support::queued(&tap);
        events.retain(|event| {
            event["type"] == "agent_stream_end" || event["type"] == "agent_interrupted"
        });
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["type"], "agent_stream_end");
        assert_eq!(events[1]["cause"], InterruptCause::OperatorStop.as_str());
        let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
        let replies: Vec<_> = history
            .iter()
            .filter(|message| message.role == genai::chat::ChatRole::Assistant)
            .map(|message| message.content.first_text())
            .collect();
        assert_eq!(replies, [InterruptCause::OperatorStop.history_framing()]);
    }
}
