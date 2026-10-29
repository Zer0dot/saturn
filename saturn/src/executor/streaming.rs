use crate::context;
use crate::db::{self, Agent, Integration};
use crate::events::{self, SystemEvent};
use crate::github_app::GithubAuth;
use crate::interrupt::InterruptCause;
use crate::tools::{self, ToolContext, ToolResult};
use futures::StreamExt;
use genai::chat::{ChatMessage, ChatRequest, ChatStreamEvent, ContentPart, ToolResponse};
use std::collections::HashMap;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::message_builder::{build_tool_results_message, split_binary_message};
use super::utilities::{
    args_fingerprint, cap_tool_response, check_failed_call_cap, check_send_message_dup_cap,
    ensure_trailing_user, interrupted_tool_result_payload, is_refusal_stop, is_truncated_stop,
    normalize_replayed_reasoning, partial_turn_to_save, record_tool_outcome, redact_tool_args,
    with_tail_cache_breakpoint, TURN_MAX_OUTPUT_TOKENS,
};
use super::{ExecutorContext, ExecutorError};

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

impl ExecutorContext {
    /// Builds the per-turn tool catalog (builtin + HTTP-integration +
    /// namespaced MCP tools) and the namespaced → `(integration_id, name)`
    /// dispatch map `execute_tool` uses for `mcp_*` calls. Re-run mid-turn
    /// after integration-mutating tools so new integrations work same-turn.
    async fn build_tool_artifacts(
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
        // Pull each kind='mcp' integration's tool snapshot from the
        // supervisor; not-yet-registered ones are skipped and retried later.
        let mut mcp_namespace_map: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        for integration in &injected_integrations {
            if integration.kind != "mcp" {
                continue;
            }
            let mcp_tools = match self.mcp.list_tools(&integration.id).await {
                Ok(t) => t,
                Err(_) => continue,
            };
            for t in &mcp_tools {
                let namespaced = format!("mcp_{}_{}", integration.title, t.name);
                if !seen_tool_names.insert(namespaced.clone()) {
                    tracing::warn!(
                        agent_id = %agent.id,
                        integration_id = %integration.id,
                        integration_title = %integration.title,
                        tool_name = %namespaced,
                        "duplicate MCP tool name in agent's integration list — dropping; \
                         two MCP integrations share `name`, which produces colliding \
                         `mcp_<name>_<tool>` namespaced tool names"
                    );
                    continue;
                }
                tools_def.push(crate::mcp::translate_tool_namespaced(&integration.title, t));
                mcp_namespace_map.insert(namespaced, (integration.id.clone(), t.name.to_string()));
            }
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
    /// preview, then persists a silent-merge cause's partial answer as a
    /// real assistant turn (keeps user/assistant alternation; no-output
    /// case handled by `coalesce_consecutive_user_messages`). Other causes
    /// fall back to the framing-notice path.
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

    /// Streams LLM responses and executes tool calls in a loop.
    pub(super) async fn run_tool_loop(
        &self,
        agent: &Agent,
        messages: &mut Vec<ChatMessage>,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        github: Option<&GithubAuth>,
        standing: &super::prompt::StandingInstructions,
    ) -> Result<TurnEnd, ExecutorError> {
        // Resolved at turn start, refreshed mid-turn after any
        // `INTEGRATION_MUTATING_TOOLS` call so newly-attached integrations
        // become callable in the SAME turn.
        let (
            mut tools_def,
            mut injected_integrations,
            mut mcp_namespace_map,
            mut task_metadata_tools,
        ) = self.build_tool_artifacts(agent).await;
        // Token cost of tool defs sent every call; cached (defs mutate only
        // on integration-mutating tools) to avoid re-tokenizing ~25 schemas/round.
        context::ingress::check_request_bytes(&[], &tools_def, self.input_budget())?;
        let mut tools_def_tokens = context::count_tools_def_tokens(&tools_def);
        let mut final_text = String::new();
        // Fail closed: only the branch that persists the model's own final
        // turn flips this to `Answered`, so any exit path added later can't
        // silently hand executor prose (or nothing) to a fork's asker.
        let mut end = TurnEnd::Aborted(None);
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let send_message_dup_cap = self.tools_config.max_same_target_send_messages_per_turn;
        let mut tool_round = 0;
        // Turn-scoped counter (key: "send_message:{to_agent}") closing the
        // runaway-loop attractor where repeated "queued" successes trigger
        // more sends; over-cap calls get a synthetic Error to stop the LLM.
        let mut send_message_dup_counter: HashMap<String, u32> = HashMap::new();
        // Turn-scoped consecutive-error counts per (tool, args) fingerprint;
        // trips the identical-failure breaker for any tool.
        let failed_call_cap = self.tools_config.failed_call_repeat_cap;
        let mut failed_call_counter: HashMap<u64, u32> = HashMap::new();
        // Caps mid-turn compactions per turn so a still-over-threshold
        // history (e.g. system_prompt + tools_def alone exceed it) doesn't
        // spin forever; past this many, use a bounded model-request projection.
        let mut mid_turn_compactions: u32 = 0;
        const MAX_MID_TURN_COMPACTIONS: u32 = 2;
        // SSE stream batching: flush chunks when either threshold below is hit first.
        const CHUNK_BATCH_SIZE: u32 = 4; // max LLM chunks to buffer before flushing
        const CHUNK_BYTE_THRESHOLD: usize = 80; // max bytes to buffer before flushing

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

            // If prompt tokens (messages + tools_def) hit threshold, compact
            // in-line; history is DB-consistent between rounds so this is
            // safe. post_turn_cleanup's needs_compaction only counts history
            // tokens (misses tools_def), so deferring would never trigger.
            standing.check_mandatory(&tools_def, self.input_budget())?;
            let standing_overflow = standing
                .install(messages, &tools_def, self.input_budget(), self, false)
                .is_err();
            let mut history = messages.split_off(1);
            let aggregate_projected = self.bound_context(&mut history)?;
            messages.extend(history);
            let bytes_fit =
                context::ingress::check_request_bytes(messages, &tools_def, self.input_budget())
                    .is_ok();
            let prompt_tokens = if bytes_fit {
                context::count_history_tokens(messages) + tools_def_tokens
            } else {
                self.input_budget().saturating_add(1)
            };
            if standing_overflow
                || aggregate_projected
                || !bytes_fit
                || prompt_tokens >= self.context_config.compact_threshold
            {
                if mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS {
                    if context::ingress::check_request(messages, &tools_def, self.input_budget())
                        .is_err()
                    {
                        standing.install(messages, &tools_def, self.input_budget(), self, true)?;
                        context::ingress::recover_request(
                            messages,
                            &tools_def,
                            self.input_budget(),
                            self.archive(),
                        )?;
                    }
                } else {
                    info!(
                        agent_id = %agent.id,
                        tool_round,
                        prompt_tokens,
                        threshold = self.context_config.compact_threshold,
                        "Mid-turn compaction guard tripped; compacting in-line"
                    );
                    match self
                        .compact_with_reconciliation(&agent.id, prompt_tokens, Some(interrupt_rx))
                        .await
                    {
                        Ok((compacted, preserved_appends)) => {
                            // Replace `messages` with [system_prompt, ...compacted];
                            // system prompt is always at index 0 (build_message_history).
                            let system_msg = messages.first().cloned();
                            messages.clear();
                            if let Some(sys) = system_msg {
                                messages.push(sys);
                            }
                            messages.extend(compacted);
                            // The rebuilt tail comes straight from the DB and can
                            // carry broken rounds or foreign call ids just like a
                            // turn-start load.
                            self.normalize_history_for_provider(&agent.id, messages);
                            mid_turn_compactions += 1;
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
                            // Fall through to the LLM call with the new history.
                        }
                        Err(
                            context::CompactionError::SummaryInputTooLarge { .. }
                            | context::CompactionError::NoSummary
                            | context::CompactionError::Truncated { .. },
                        ) => {
                            // Reduction failed to yield usable bounded context.
                            // Reload authoritative history and project only the
                            // model request; never call
                            // force_truncate_to_budget or delete unfinished work.
                            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                                self.emit_interrupt_notice(&agent.id, cause).await?;
                                return Ok(TurnEnd::Interrupted(cause));
                            }
                            let fresh = self.reload_bounded_history(&agent.id).await?;
                            messages.truncate(1);
                            messages.extend(fresh);
                            standing.install(
                                messages,
                                &tools_def,
                                self.input_budget(),
                                self,
                                true,
                            )?;
                            context::ingress::recover_request(
                                messages,
                                &tools_def,
                                self.input_budget(),
                                self.archive(),
                            )?;
                            mid_turn_compactions = MAX_MID_TURN_COMPACTIONS;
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
                &tools_def,
                self.input_budget(),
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
            // Fresh ChatRequest each iteration; cache breakpoint marks the
            // last message so the prefix (tools+system+history) caches —
            // set on the clone, never persistent `messages`, or markers
            // accumulate across rounds. genai maps this per-provider.
            // Reasoning normalize + trailing-role guard run on the clone too —
            // DB history keeps reasoning and never sees the synthetic turn.
            let chat_req = ChatRequest::new(with_tail_cache_breakpoint(ensure_trailing_user(
                normalize_replayed_reasoning(
                    messages.clone(),
                    dispatch_provider,
                    self.model.as_str(),
                ),
            )))
            .with_tools(tools_def.clone());
            context::ingress::check_request(&chat_req.messages, &tools_def, self.input_budget())?;
            info!(
                agent_id = %agent.id,
                assembled_request_tokens = context::count_history_tokens(&chat_req.messages) + tools_def_tokens,
                history_and_system_tokens = context::count_history_tokens(&chat_req.messages),
                tool_schema_tokens = tools_def_tokens,
                native_tool_tokens = chat_req.messages.iter()
                    .filter(|m| m.content.parts().iter().any(|p| matches!(p, ContentPart::ToolCall(_) | ContentPart::ToolResponse(_))))
                    .map(|m| context::count_history_tokens(std::slice::from_ref(m)))
                    .sum::<usize>(),
                tail_budget_tokens = self.context_config.compact_tail_tokens,
                threshold = self.context_config.compact_threshold,
                "Provider request token accounting"
            );
            // Count real provider rounds, not bounded compaction/recovery
            // attempts. A low tool-round cap must still allow the first answer.
            tool_round += 1;
            let options = self.chat_options(TURN_MAX_OUTPUT_TOKENS);

            // Reconnect-retry state, per tool round: connect-phase transport
            // failures retry unbounded; server-class and billed (post-content)
            // transport failures spend bounded budgets. genai streams connect
            // lazily, so a dead network can surface as the FIRST stream item
            // error — phases A and B share one retry path.
            let mut retry = super::llm_retry::RetryState::default();
            let mut interrupted: Option<InterruptCause> = None;

            let stream_end = 'attempt: loop {
                if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                    self.emit_interrupt_notice(&agent.id, cause).await?;
                    return Ok(TurnEnd::Interrupted(cause));
                }
                // Phase A: establish the stream connection, racing interrupt.
                // `biased;` makes a same-tick ready stream-result win over the
                // interrupt branch — unbiased select! could drop it otherwise.
                let stream_result = tokio::select! {
                    biased;
                    result = self.client.exec_chat_stream(self.model.as_str(), chat_req.clone(), Some(&options)) => result,
                    _ = interrupt_rx.changed() => {
                        // Copy the value out so the Ref doesn't span the awaits
                        // below. `signal` always sends `Some(_)`; expect locks
                        // that invariant so a future `None` sender panics loudly.
                        let cause = (*interrupt_rx.borrow())
                            .expect("interrupt::signal must always send Some(cause)");
                        info!(agent_id = %agent.id, tool_round, cause = ?cause, "LLM stream connection interrupted");
                        self.emit_interrupt_notice(&agent.id, cause).await?;
                        return Ok(TurnEnd::Interrupted(cause));
                    }
                };
                let stream_response = match stream_result {
                    Ok(r) => r,
                    Err(e) => {
                        match super::llm_retry::llm_failure_backoff(
                            &self.pool,
                            &self.events,
                            &agent.id,
                            e,
                            false,
                            &mut retry,
                            interrupt_rx,
                        )
                        .await?
                        {
                            None => continue 'attempt,
                            Some(cause) => {
                                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Interrupted during LLM reconnect backoff");
                                self.emit_interrupt_notice(&agent.id, cause).await?;
                                return Ok(TurnEnd::Interrupted(cause));
                            }
                        }
                    }
                };

                // Phase B: consume chunks; per-chunk interrupt check + SSE emit.
                let source_adapter = stream_response.model_iden.adapter_kind;
                let mut stream = stream_response.stream;
                let mut saw_progress = false;
                let mut chunk_buffer = String::new();
                let mut chunk_count: u32 = 0;
                // Parallel buffer for reasoning/thinking deltas, batched onto its
                // own `agent.reasoning_chunk` channel so the UI shows thinking separately.
                let mut reasoning_buffer = String::new();
                let mut reasoning_count: u32 = 0;
                // Full accumulators (*_buffer strings drain on each SSE flush) so
                // a silent priority interrupt can persist the partial answer
                // instead of discarding it. Attempt-scoped: a failed attempt's
                // partial output is discarded, the retry regenerates it.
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
                        interrupted = Some(cause);
                        break 'attempt None;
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
                            interrupted = Some(cause);
                            break 'attempt None;
                        }
                    };

                    // First REAL item this attempt: genai's `Start` is synthetic
                    // (fires pre-I/O), so only content-bearing events count as
                    // progress / restore the status after a reconnect.
                    if let Some(Ok(ev)) = &next {
                        if super::llm_retry::is_stream_progress(ev) {
                            saw_progress = true;
                            if retry.entered_reconnecting {
                                super::llm_retry::exit_reconnecting(
                                    &self.pool,
                                    &self.events,
                                    &agent.id,
                                )
                                .await;
                                retry.entered_reconnecting = false;
                            }
                        }
                    }

                    match next {
                        Some(Ok(ChatStreamEvent::Chunk(chunk))) => {
                            full_response_text.push_str(&chunk.content);
                            chunk_buffer.push_str(&chunk.content);
                            chunk_count += 1;
                            if chunk_count >= CHUNK_BATCH_SIZE
                                || chunk_buffer.len() >= CHUNK_BYTE_THRESHOLD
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
                            self.flush_and_end_stream(
                                &agent.id,
                                &mut chunk_buffer,
                                &mut reasoning_buffer,
                            );
                            break 'attempt Some((end, source_adapter));
                        }
                        Some(Ok(_)) => {} // other chunk kinds: no-op here
                        Some(Err(e)) => {
                            // Cut mid-stream (net drop, provider overload event):
                            // discard this attempt's partial output and re-issue
                            // the call when the class is retryable.
                            self.flush_and_end_stream(
                                &agent.id,
                                &mut chunk_buffer,
                                &mut reasoning_buffer,
                            );
                            match super::llm_retry::llm_failure_backoff(
                                &self.pool,
                                &self.events,
                                &agent.id,
                                e,
                                saw_progress,
                                &mut retry,
                                interrupt_rx,
                            )
                            .await?
                            {
                                None => continue 'attempt,
                                Some(cause) => {
                                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "Interrupted during LLM reconnect backoff");
                                    self.emit_interrupt_notice(&agent.id, cause).await?;
                                    return Ok(TurnEnd::Interrupted(cause));
                                }
                            }
                        }
                        None => {
                            // Clean FIN without an End event — same physical
                            // killer as a mid-event cut, just at an SSE event
                            // boundary. Bounded retry (server budget); past
                            // budget, halt like any other exhausted budget.
                            self.flush_and_end_stream(
                                &agent.id,
                                &mut chunk_buffer,
                                &mut reasoning_buffer,
                            );
                            retry.server_attempts += 1;
                            let detail = "stream ended without a completion event";
                            if retry.server_attempts > super::llm_retry::MAX_SERVER_ATTEMPTS {
                                let cause_opt = super::llm_retry::latched_interrupt(interrupt_rx);
                                if let Some(cause) = cause_opt {
                                    self.emit_interrupt_notice(&agent.id, cause).await?;
                                    return Ok(TurnEnd::Interrupted(cause));
                                }
                                warn!(
                                    agent_id = %agent.id,
                                    "Stream ended without End event; retry budget spent"
                                );
                                return Err(ExecutorError::StreamTruncated {
                                    attempts: retry.server_attempts,
                                });
                            }
                            // Notice once per reconnecting episode; repeats
                            // would spam a duplicate row + toast per retry.
                            if !retry.entered_reconnecting {
                                super::llm_retry::note_api_error(
                                    &self.pool,
                                    &self.events,
                                    &agent.id,
                                    detail,
                                    true,
                                )
                                .await;
                                super::llm_retry::enter_reconnecting(
                                    &self.pool,
                                    &self.events,
                                    &agent.id,
                                )
                                .await;
                                retry.entered_reconnecting = true;
                            }
                            warn!(
                                agent_id = %agent.id,
                                attempt = retry.attempt,
                                "Stream ended without End event; retrying after backoff"
                            );
                            match super::llm_retry::backoff_wait(&mut retry, interrupt_rx).await {
                                None => continue 'attempt,
                                Some(cause) => {
                                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "Interrupted during LLM reconnect backoff");
                                    self.emit_interrupt_notice(&agent.id, cause).await?;
                                    return Ok(TurnEnd::Interrupted(cause));
                                }
                            }
                        }
                    }
                }
            };

            if let Some(cause) = interrupted {
                return Ok(TurnEnd::Interrupted(cause));
            }

            // Phase C: Extract final content from StreamEnd.
            final_text.clear();

            let (stream_end, source_adapter) = match stream_end {
                Some(end) => end,
                None => {
                    // Interrupt-only breaks reach here (they returned above).
                    // A failure path must return Err, never break None — this
                    // arm ends the turn as SUCCESS, consuming the message.
                    warn!(agent_id = %agent.id, "Stream ended without StreamEnd event");
                    break;
                }
            };

            let outcome_guard =
                crate::interrupt::lock_finalization(&self.interrupt_map, &agent.id).await;
            if let Some(cause) = super::llm_retry::latched_interrupt(interrupt_rx) {
                return Ok(TurnEnd::Interrupted(cause));
            }

            // Refusals arrive as a successful stream with empty content;
            // without this check the turn ends as a silent idle no-op.
            if is_refusal_stop(stream_end.captured_stop_reason.as_ref()) {
                warn!(agent_id = %agent.id, model = %self.model, "LLM refused the request");
                return Err(ExecutorError::Refusal {
                    model: self.model.to_string(),
                });
            }
            let stop_reason = stream_end.captured_stop_reason.clone();

            final_text = stream_end.captured_texts().unwrap_or_default().concat();
            if !final_text.is_empty() {
                info!("[{}] {}", agent.title, final_text);
            }

            let tool_calls = stream_end
                .captured_tool_calls()
                .unwrap_or_default()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>();
            let assistant_msg =
                crate::reasoning::captured_message(stream_end, dispatch_provider, source_adapter);

            // No tool calls = LLM is done with this message
            if tool_calls.is_empty() {
                let finalization_guard = outcome_guard;

                if assistant_msg
                    .content
                    .parts()
                    .iter()
                    .any(|part| !matches!(part, ContentPart::Text(text) if text.is_empty()))
                {
                    self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                        .await?;
                    // The one exit that leaves the model's own words last.
                    end = TurnEnd::Answered(finalization_guard);
                    if is_truncated_stop(stop_reason.as_ref()) {
                        warn!(
                            agent_id = %agent.id,
                            model = %self.model,
                            "LLM output hit the token ceiling; turn was truncated"
                        );
                        self.append_truncation_notice(&agent.id).await?;
                    }
                } else {
                    end = TurnEnd::Aborted(finalization_guard);
                    // Fully-empty completion: nothing to persist, but the
                    // message still gets consumed — leave a diagnosable trace.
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

            // Execute each tool and collect responses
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
            let mut pending_binary_parts: Vec<ContentPart> = Vec::new();
            // Parallel to `pending_binary_parts`: basename (history label)
            // and real source path (outgoing-reference target).
            let mut pending_binary_paths: Vec<String> = Vec::new();
            let mut pending_binary_src_paths: Vec<String> = Vec::new();
            // Set if the tool loop breaks on interrupt; the post-loop block
            // writes the framing message and emits AgentInterrupted from this.
            let mut tool_loop_interrupted: Option<crate::interrupt::InterruptCause> = None;

            for (idx, call) in tool_calls.iter().enumerate() {
                // Inter-call interrupt check: catches an interrupt landed
                // between tool calls, before the next kicks off. For
                // `Terminated`, skip synthetic tool_result writes — no next
                // prompt needs the tool_use/tool_result balance, and the
                // entry would misleadingly read as a tool error in history.
                let pre_cause = super::llm_retry::latched_interrupt(interrupt_rx);
                if let Some(cause) = pre_cause {
                    tool_loop_interrupted = Some(cause);
                    for remaining in &tool_calls[idx..] {
                        if let Some(payload) =
                            interrupted_tool_result_payload(&remaining.fn_name, cause)
                        {
                            tool_responses
                                .push(ToolResponse::new(remaining.call_id.clone(), payload));
                        }
                    }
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
                let result = if let Some(err) = check_send_message_dup_cap(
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
                    // select! races execute_tool against interrupt; drop
                    // cancels the future. `biased` favors a finished tool
                    // over a same-tick interrupt. Caveat: dropping mid
                    // multi-DB-write tools (spawn_agent, send_message+
                    // callback, create_* integration) can partially commit
                    // state the interrupted result won't undo — accepted.
                    tokio::select! {
                        biased;
                        r = tools::execute_tool(&tool_ctx, &call.fn_name, &dispatch_args) => r,
                        _ = interrupt_rx.changed() => {
                            let cause = (*interrupt_rx.borrow())
                                .expect("interrupt::signal must always send Some(cause)");
                            tool_loop_interrupted = Some(cause);
                            // Synthetic tool_results for the in-flight call +
                            // every un-started remaining one, since the
                            // assistant message already has tool_use blocks
                            // for all of them (API requires balanced
                            // tool_use/tool_result). Skipped for `Terminated`
                            // — see the pre-call check above.
                            for remaining in &tool_calls[idx..] {
                                if let Some(payload) =
                                    interrupted_tool_result_payload(&remaining.fn_name, cause)
                                {
                                    tool_responses.push(ToolResponse::new(
                                        remaining.call_id.clone(),
                                        payload,
                                    ));
                                }
                            }
                            break;
                        }
                    }
                };
                record_tool_outcome(
                    &mut failed_call_counter,
                    call_fp,
                    matches!(result, ToolResult::Error(_)),
                );
                let content = match &result {
                    ToolResult::Success(v) => {
                        let s = v.to_string();
                        debug!("Tool result: {} -> ok ({}B)", call.fn_name, s.len());
                        s
                    }
                    ToolResult::SuccessWithBinary(v, parts) => {
                        // `path` is the tool's real target (read_file's abs
                        // path or read_upload's bare filename); `filename` is
                        // just the history-placeholder basename. Reference
                        // `path`, not a same-named file reconstructed under uploads_dir.
                        let path = v
                            .get("path")
                            .and_then(|p| p.as_str())
                            .or_else(|| v.get("filename").and_then(|p| p.as_str()))
                            .unwrap_or("unknown");
                        let filename = std::path::Path::new(path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(path);
                        for _ in 0..parts.len() {
                            pending_binary_paths.push(filename.to_string());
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
                        serde_json::json!({"error": e.to_string()}).to_string()
                    }
                };

                let content = context::ingress::bound_text(
                    &content,
                    self.input_budget().min(120_000),
                    Some(self.archive()),
                )?;
                let content = cap_tool_response(content, &call.fn_name);
                tool_responses.push(ToolResponse::new(call.call_id.clone(), content));
            }

            // Save tool results (includes synthetic "interrupted" entries
            // when tool_loop_interrupted — keeps tool_use/tool_result balance).
            let tool_msg = build_tool_results_message(tool_responses.clone());
            self.history_append_and_emit(&agent.id, &tool_msg, None, "self")
                .await?;

            // Tool loop interrupted mid-execution; assistant + tool_results
            // are already saved so the tool_use/tool_result balance holds.
            // Notice helper branches on cause as elsewhere.
            if let Some(cause) = tool_loop_interrupted {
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
                    pending_binary_parts.clone(),
                    &self.uploads_dir,
                    &pending_binary_src_paths,
                );
                let (_, outgoing) = split_binary_message(
                    pending_binary_parts,
                    self.model.as_str(),
                    &self.uploads_dir,
                    &pending_binary_paths,
                    &pending_binary_src_paths,
                )?;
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
                context::ingress::check_request_bytes(&[], &new_tools_def, self.input_budget())?;
                tools_def = new_tools_def;
                injected_integrations = new_injected;
                mcp_namespace_map = new_map;
                tools_def_tokens = context::count_tools_def_tokens(&tools_def);
                debug!(
                    agent_id = %agent.id,
                    "tool catalog refreshed mid-turn (integration-mutating tool was called)"
                );
            }
        }

        Ok(end)
    }
}

#[cfg(test)]
mod tests {
    /// Source-grep pin: the refusal check must sit between StreamEnd
    /// extraction and every history write / empty-completion branch. Without
    /// it, a refusal (HTTP 200, empty content) ends the turn as a silent
    /// idle no-op — the exact bug this guards against.
    #[test]
    fn refusal_check_precedes_history_writes() {
        let src = include_str!("streaming.rs");
        let refusal = src
            .find("is_refusal_stop(stream_end.captured_stop_reason.as_ref())")
            .expect("StreamEnd refusal check must exist");
        let first_persist = src
            .find("if tool_calls.is_empty()")
            .expect("empty-tool-calls branch must exist");
        assert!(
            refusal < first_persist,
            "refusal check must run before the final-response branch"
        );
        assert!(
            src[refusal..first_persist].contains("ExecutorError::Refusal"),
            "refusal must return ExecutorError::Refusal, not fall through"
        );
    }

    /// `streaming.rs` source truncated at the test module, so pin needles
    /// can't match their own test code.
    fn code_src() -> &'static str {
        let src = include_str!("streaming.rs");
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    /// Source-grep pin: both LLM failure surfaces — the Phase A call result
    /// AND the mid-stream `Some(Err(e))` arm — must route through
    /// `llm_failure_backoff` rather than returning `ExecutorError::Llm`
    /// directly. A direct return reverts net-drop errors to instant halts.
    #[test]
    fn llm_failures_route_through_reconnect_backoff() {
        let occurrences = code_src()
            .matches("llm_retry::llm_failure_backoff(")
            .count();
        assert_eq!(
            occurrences, 2,
            "expected exactly Phase A + mid-stream Err arms to call llm_failure_backoff"
        );
        // Identifier-agnostic: whatever the binding is named, the line that
        // awaits exec_chat_stream must not `?`-propagate its result.
        for line in code_src()
            .lines()
            .filter(|l| l.contains("exec_chat_stream("))
        {
            assert!(
                !line.contains('?'),
                "exec_chat_stream result must be matched for retry, not propagated: {line}"
            );
        }
    }

    /// Source-grep pin: retry state is round-scoped. Hoisting it above the
    /// round loop would let server/billed-transport budgets accumulate
    /// across tool rounds and exhaust mid-turn.
    #[test]
    fn retry_state_resets_each_tool_round() {
        let src = code_src();
        let round_start = src
            .find("tool_round += 1")
            .expect("round loop increment must exist");
        let decl = src
            .find("llm_retry::RetryState::default()")
            .expect("RetryState::default() must exist");
        assert!(
            decl > round_start,
            "RetryState must be declared inside the round loop (after tool_round += 1)"
        );
        assert_eq!(
            src.matches("llm_retry::RetryState::default()").count(),
            1,
            "exactly one round-scoped RetryState declaration expected"
        );
    }

    /// Source-grep pin: a clean FIN without an End event (no-End `None`)
    /// retries via `backoff_wait` with server-budget bookkeeping instead of
    /// silently ending the turn on first occurrence.
    #[test]
    fn stream_eof_without_end_retries() {
        let src = code_src();
        assert_eq!(
            src.matches("llm_retry::backoff_wait(").count(),
            1,
            "the no-End arm must be the one backoff_wait call site"
        );
        assert!(
            src.contains("retry.server_attempts += 1"),
            "the no-End arm must spend the server retry budget"
        );
        // Past budget the turn must HALT — a `break` here ends the turn as
        // successful, silently consuming the message.
        assert!(
            src.contains("ExecutorError::StreamTruncated"),
            "no-End budget exhaustion must halt the turn, not end it"
        );
    }

    /// Source-grep pin: the no-End arm's retrying notice sits inside the
    /// `entered_reconnecting` gate — one notice per episode, not per retry.
    #[test]
    fn stream_eof_notice_collapses_per_episode() {
        let src = code_src();
        let arm = src
            .find("stream ended without a completion event")
            .expect("no-End arm must exist");
        let gate = src[arm..]
            .find("if !retry.entered_reconnecting")
            .map(|i| &src[arm + i..])
            .expect("episode gate must exist in the no-End arm");
        let notice = gate
            .find("llm_retry::note_api_error(")
            .expect("gated retrying notice must exist");
        let enter = gate
            .find("llm_retry::enter_reconnecting(")
            .expect("enter_reconnecting must exist");
        assert!(
            notice < enter,
            "the retrying notice must sit inside the episode gate"
        );
    }

    /// Source-grep pin: the partial-output accumulators are attempt-scoped.
    /// Hoisting them above `'attempt` would concatenate a failed attempt's
    /// discarded partial into the next attempt's interrupt-persist path.
    #[test]
    fn partial_accumulators_are_attempt_scoped() {
        let src = code_src();
        let attempt_loop = src.find("'attempt: loop").expect("attempt loop must exist");
        for needle in [
            "let mut full_response_text",
            "let mut full_reasoning",
            "let mut saw_progress",
        ] {
            let decl = src.find(needle).expect("accumulator decl must exist");
            assert!(
                decl > attempt_loop,
                "{needle} must be declared inside the 'attempt loop"
            );
        }
    }

    /// Source-grep pin: only content-bearing events (`is_stream_progress`)
    /// exit `reconnecting` — genai's synthetic `Start` fires before any I/O
    /// and must not flip the status back to executing.
    #[test]
    fn reconnect_exit_gated_on_stream_progress() {
        let src = code_src();
        let gate = src
            .find("llm_retry::is_stream_progress(")
            .expect("progress gate must exist");
        let exit = src
            .find("llm_retry::exit_reconnecting(")
            .expect("exit_reconnecting call must exist");
        let dispatch = src.find("match next").expect("event dispatch must exist");
        assert!(
            gate < exit && exit < dispatch,
            "exit_reconnecting must sit inside the progress-gate block, before dispatch"
        );
        assert_eq!(
            src.matches("llm_retry::exit_reconnecting(").count(),
            1,
            "exactly one (gated) exit_reconnecting call expected"
        );
    }

    /// Source-grep pin: the outgoing request chain must nest
    /// breakpoint(trailing_user(normalize_replayed_reasoning(…)))
    /// — normalize first so the guard sees the final tail (the strip arm can
    /// drop a reasoning-only assistant), breakpoint outermost so the cache
    /// marker lands on the true last message. Reordering silently reopens the
    /// assistant-prefill 400. Also pins the `dispatch_provider` argument —
    /// passing `None` compiles and re-breaks the DeepSeek/Moonshot echo.
    #[test]
    fn chat_request_chain_guards_trailing_role_in_order() {
        let src = code_src();
        assert!(
            src.contains("with_tail_cache_breakpoint(ensure_trailing_user("),
            "trailing-role guard must sit inside the cache-breakpoint wrapper"
        );
        let guard = src
            .find("ensure_trailing_user(")
            .expect("guard must be in the chat_req chain");
        let norm = src
            .find("normalize_replayed_reasoning(")
            .expect("normalize must be in the chat_req chain");
        assert!(
            guard < norm,
            "guard wraps normalize: normalize runs first, guard sees its output"
        );
        // Format-stable argument pin: `None` or a hardcoded model compiles
        // fine but silently re-breaks the DeepSeek/Moonshot echo.
        let call_window = &src[norm..norm + 200];
        assert!(
            call_window.contains("dispatch_provider")
                && call_window.contains("self.model.as_str()"),
            "normalize must receive dispatch_provider and self.model, got: {call_window}"
        );
    }

    /// Source-grep pin: the mid-turn compaction rebuild must re-run history
    /// normalization — the compacted tail comes straight from the DB and can
    /// carry broken tool rounds / foreign call ids exactly like a turn-start
    /// load. Deleting the call compiles clean; this pins it.
    #[test]
    fn mid_turn_rebuild_normalizes_history() {
        let src = code_src();
        let extend = src
            .find("messages.extend(compacted);")
            .expect("mid-turn rebuild must exist");
        let norm = src[extend..]
            .find("normalize_history_for_provider(&agent.id, messages)")
            .expect("rebuild must be followed by normalize_history_for_provider");
        assert!(
            norm < 600,
            "normalize must run in the rebuild block, before the next LLM call"
        );
    }

    /// Source-grep pin for MAX_MID_TURN_COMPACTIONS: the cap is local to
    /// `run_tool_loop`, not a module-level const. Guards against a
    /// regression back to 1, which would abort after just one compaction.
    #[test]
    fn mid_turn_compaction_cap_permits_two_compactions_before_abort() {
        let src = include_str!("streaming.rs");
        assert!(
            src.contains("const MAX_MID_TURN_COMPACTIONS: u32 = 2;"),
            "MAX_MID_TURN_COMPACTIONS must remain 2 — the abort fires only \
             when `mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS`, so a \
             cap of 1 aborts after the FIRST compaction (off-by-one)."
        );
        // Also pin `>=` — changing to `>` would silently permit a third compaction.
        assert!(
            src.contains("mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS"),
            "abort condition must remain `>=` — `>` would let one extra \
             compaction slip past the cap each turn"
        );
    }

    /// Source-level regression guard: two integrations sharing a tool name
    /// make the LLM client 400 "duplicated function name" every turn,
    /// sticking the agent forever. `validate_http_integration_tool_name` is
    /// the primary gate; this pins `build_tool_artifacts`'s HashSet-based
    /// dedup as defense-in-depth against other paths (DB edits, races).
    #[test]
    fn build_tool_artifacts_dedupes_tool_names() {
        let src = include_str!("streaming.rs");
        let fn_start = src
            .find("async fn build_tool_artifacts(")
            .expect("build_tool_artifacts must exist");
        let window_end = (fn_start + 4096).min(src.len());
        let window = &src[fn_start..window_end];

        // Dedup must use a set keyed on tool name and skip duplicates;
        // exact identifier not pinned, but these pieces must be present.
        assert!(
            window.contains("seen_tool_names"),
            "build_tool_artifacts must track tool names already seen so duplicate \
             integrations don't poison the LLM call (cf. duplicate-tool-name 400 \
             loop, 2026-05-04). Expected `seen_tool_names` HashSet missing."
        );
        assert!(
            window.contains("HashSet"),
            "build_tool_artifacts must use HashSet for the dedup tracker"
        );
        assert!(
            window.contains(".insert("),
            "build_tool_artifacts must use HashSet::insert's bool return to \
             detect duplicates (false on collision)"
        );
        // Duplicate path must `continue` — otherwise it's added despite being flagged.
        assert!(
            window.contains("continue;"),
            "build_tool_artifacts must skip duplicates with `continue;` after \
             the warn log; otherwise the dedup is decorative"
        );
        // Must log too, so operators can diagnose without grepping every turn.
        assert!(
            window.contains("warn!"),
            "build_tool_artifacts must `warn!` on duplicates so operators can \
             see which integration was dropped and clean up the colliding pair"
        );
    }
}
