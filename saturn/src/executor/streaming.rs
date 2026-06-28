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

use super::message_builder::{
    build_assistant_message_with_tools_and_reasoning, build_tool_results_message,
    split_binary_message,
};
use super::utilities::{
    cap_tool_response, check_send_message_dup_cap, interrupted_tool_result_payload,
    partial_turn_to_save, redact_tool_args, stream_chat_options, with_tail_cache_breakpoint,
};
use super::{ExecutorContext, ExecutorError};

impl ExecutorContext {
    /// Build the per-turn tool catalog: builtin tools + HTTP-integration
    /// derived tools + namespaced MCP tools (`mcp_<name>_<tool>`). Also
    /// returns the snapshot of integrations attached to this agent and the
    /// dispatch map from namespaced names → `(integration_id, original_name)`
    /// used by `execute_tool`'s `mcp_*` branch.
    ///
    /// Called at turn start AND mid-turn after any integration-mutating tool
    /// (see `INTEGRATION_MUTATING_TOOLS`) — without the second call, agents
    /// would have to end the turn just to make a newly-attached integration's
    /// tools callable. With it, an agent can `attach_integration` to an existing
    /// MCP server and call `mcp_<name>_<tool>` in the same round.
    async fn build_tool_artifacts(
        &self,
        agent: &Agent,
    ) -> (
        Vec<genai::chat::Tool>,
        Vec<Integration>,
        std::collections::HashMap<String, (String, String)>,
    ) {
        let mut tools_def = tools::get_tool_definitions();
        // Track tool names already in `tools_def` so duplicates from any
        // injection path get dropped instead of poisoning the LLM call.
        // Without this, two integrations sharing a tool_name (e.g. two
        // catalog installs of the same slug under different
        // `name_prefix`) produce duplicate function definitions and the
        // OpenAI-shaped client returns 400 "function name X is
        // duplicated" every turn — unrecoverable loop. The
        // `validate_http_integration_tool_name` gate is the primary
        // prevention; this is defense in depth so a duplicate that
        // slipped in via any other path (DB-level edit, future
        // attach-existing flow, etc.) doesn't take an agent permanently
        // dark.
        let mut seen_tool_names: std::collections::HashSet<String> =
            tools_def.iter().map(|t| t.name.to_string()).collect();
        // Ephemeral forks inherit the parent's HTTP + MCP integration tool
        // suite. The spec's "killer use case" — schedule fires that dispatch
        // attached bot APIs (telegram_send_message, mcp_*), and ask_agent
        // forks answering with the target's tools — requires this. Tool
        // defs become byte-identical with the parent so prompt cache stays
        // tight. `create_ephemeral_agent` deliberately doesn't copy
        // `agent_integrations` rows; this lookup is the runtime read.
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
        // MCP integrations: pull the catalog snapshot from the supervisor for
        // each kind='mcp' integration. Skipped silently for integrations not
        // yet registered (status=pending_credentials/error) — those reappear
        // on the next refresh once status flips.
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
        (tools_def, injected_integrations, mcp_namespace_map)
    }

    /// History + SSE side effects for an interrupt caught at a non-streaming
    /// site (pre-LLM check, stream-connect race, post-tool-loop). A
    /// silent-merge cause (`PriorityMessage`) does nothing — no framing row,
    /// no INTERRUPTED badge — so the next turn folds the new message in. Other
    /// causes write their framing entry (if any) and emit `AgentInterrupted`.
    async fn emit_interrupt_notice(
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

    /// Interrupt caught mid-stream. Flushes buffered chunks to the live
    /// preview, then: for a silent-merge cause, persists the partial answer
    /// generated so far as a real assistant turn (the work is kept, not
    /// overwritten by a framing notice — and that assistant turn keeps
    /// user/assistant alternation for the next, merged turn; when there's no
    /// partial output, `coalesce_consecutive_user_messages` handles it). For
    /// other causes, falls back to the framing-notice path.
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
        self.emit_interrupt_notice(agent_id, cause).await
    }

    /// Step 4: Stream LLM responses and execute tool calls in a loop.
    /// Returns `(final_text, interrupted)`.
    pub(super) async fn run_tool_loop(
        &self,
        agent: &Agent,
        messages: &mut Vec<ChatMessage>,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        github: Option<&GithubAuth>,
    ) -> Result<bool, ExecutorError> {
        // Resolve at turn start; refreshed mid-turn after any tool that may
        // have mutated `agent_integrations` (see `INTEGRATION_MUTATING_TOOLS`
        // below) so newly-attached MCP / HTTP integrations become callable
        // in the SAME turn — agents don't have to call e.g. attach_integration
        // and then end the turn just to wait for re-injection.
        let (mut tools_def, mut injected_integrations, mut mcp_namespace_map) =
            self.build_tool_artifacts(agent).await;
        // Token cost of the tool definitions sent on every LLM call. Cached
        // because tool defs only mutate when an integration-mutating tool
        // runs (see refresh below), and the per-iteration check would
        // otherwise tokenize ~25 schemas every round.
        let mut tools_def_tokens = context::count_tools_def_tokens(&tools_def);
        let mut final_text = String::new();
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let send_message_dup_cap = self.tools_config.max_same_target_send_messages_per_turn;
        let mut tool_round = 0;
        // Turn-scoped counter: key = format!("send_message:{to_agent}"); value
        // = call count this turn. Closes the runaway-loop attractor where the
        // LLM, seeing N small "queued" successes, fires another N in the next
        // round and so on. Capped at `send_message_dup_cap`; over-cap calls
        // get a synthetic Error result so the LLM gets a loud stop signal.
        let mut send_message_dup_counter: HashMap<String, u32> = HashMap::new();
        // Cap mid-turn compactions per turn so a freshly-compacted history
        // that's still over the threshold (e.g., system_prompt + tools_def
        // alone exceed it) doesn't spin forever; after this many compactions
        // trip the guard in a single turn, fall back to defensive abort.
        let mut mid_turn_compactions: u32 = 0;
        const MAX_MID_TURN_COMPACTIONS: u32 = 2;
        // SSE stream batching: flush accumulated chunks to the client when either
        // threshold is reached, whichever comes first.
        const CHUNK_BATCH_SIZE: u32 = 4; // max LLM chunks to buffer before flushing
        const CHUNK_BYTE_THRESHOLD: usize = 80; // max bytes to buffer before flushing

        loop {
            tool_round += 1;
            if tool_round > max_tool_rounds {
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
                self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                    .await?;
                break;
            }

            // Check for interrupt before starting the LLM call. Drop the
            // watch::Ref before any await — holding it across .await is not
            // Send. The notice helper branches on cause: a priority message is
            // a silent merge (no row, no badge — folded into the next turn);
            // an operator stop writes its framing entry; a termination is a
            // clean cut (the visualizer learns of it via `agent.terminated`).
            let cause_opt = *interrupt_rx.borrow();
            if let Some(cause) = cause_opt {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(true);
            }

            // Mid-turn compaction guard: if the prompt we'd send next
            // (messages + tools_def) is already at/over the compaction
            // threshold, compact in-line and continue the turn. The guard
            // sits between rounds — at this point the previous round's
            // assistant→tool→(maybe binary) is already saved to DB, so
            // history is in a consistent state for `compact_history` to
            // summarize. Continuing the loop with the compacted history
            // means the agent doesn't lose a turn; the next LLM call gets
            // `[system, summary]` + tools_def, which the summary's
            // "Pending Items" / "Key State" sections preserve enough
            // continuity for.
            //
            // Without in-line compaction, the alternative is end-turn-
            // and-defer to post_turn_cleanup — but `needs_compaction`
            // there checks history-only tokens (misses tools_def
            // overhead), so the post-turn check often misses the trigger
            // that fired here, and the next dispatch's pre-turn check
            // misses it for the same reason → agent ends every turn
            // immediately with no compaction ever running. That was the
            // bug the user hit.
            let prompt_tokens = context::count_history_tokens(messages) + tools_def_tokens;
            if prompt_tokens >= self.context_config.compact_threshold {
                if mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS {
                    warn!(
                        agent_id = %agent.id,
                        tool_round,
                        prompt_tokens,
                        threshold = self.context_config.compact_threshold,
                        "Mid-turn guard tripped after compaction already ran this turn; aborting defensively"
                    );
                    let abort_msg = ChatMessage::assistant(format!(
                        "[Turn ended early: prompt still at {}K tokens after in-turn compaction. \
                         The system prompt or tool schemas may exceed the threshold; ask an operator to review.]",
                        prompt_tokens / 1000
                    ));
                    self.history_append_and_emit(&agent.id, &abort_msg, None, "self")
                        .await?;
                    break;
                }

                info!(
                    agent_id = %agent.id,
                    tool_round,
                    prompt_tokens,
                    threshold = self.context_config.compact_threshold,
                    "Mid-turn compaction guard tripped; compacting in-line"
                );
                events::emit(
                    &self.events,
                    SystemEvent::CompactionStarted {
                        agent_id: agent.id.clone(),
                        token_count: prompt_tokens,
                    },
                );
                match context::compact_history(
                    &self.pool,
                    &agent.id,
                    self.model.as_str(),
                    &self.client,
                    &self.events,
                    self.context_config.compact_tail_tokens,
                    None,
                )
                .await
                {
                    Ok(compacted) => {
                        // Replace `messages` with [system_prompt,
                        // ...compacted]. The system prompt sits at index 0
                        // (placed by build_message_history); preserve it
                        // and drop everything after.
                        let system_msg = messages.first().cloned();
                        messages.clear();
                        if let Some(sys) = system_msg {
                            messages.push(sys);
                        }
                        messages.extend(compacted);
                        mid_turn_compactions += 1;
                        // History prefix rewritten — let the frozen SKILLS
                        // section refresh on the next turn's prompt build.
                        crate::skills::prompt_cache::invalidate(
                            &self.skills_prompt_cache,
                            &agent.id,
                        );
                        info!(
                            agent_id = %agent.id,
                            new_message_count = messages.len(),
                            "Mid-turn compaction successful; continuing turn"
                        );
                        // Fall through to the LLM call with the new history.
                    }
                    Err(e) => {
                        warn!(
                            agent_id = %agent.id,
                            error = %e,
                            "Mid-turn compaction failed; ending turn defensively"
                        );
                        let abort_msg = ChatMessage::assistant(format!(
                            "[Turn ended early: prompt at {}K tokens hit compaction threshold but in-turn compaction failed ({}). \
                             Will retry compaction before next message.]",
                            prompt_tokens / 1000, e
                        ));
                        self.history_append_and_emit(&agent.id, &abort_msg, None, "self")
                            .await?;
                        break;
                    }
                }
            }

            // Build a fresh ChatRequest each iteration. Mark a rolling cache
            // breakpoint on the last message so the whole prefix (tools +
            // system + history up to here) caches; the next call reads it and
            // writes only the newly-appended delta. Set on the clone, never the
            // persistent `messages` vec, so markers don't accumulate across
            // tool-loop rounds. Provider-agnostic — genai maps CacheControl per
            // adapter (Anthropic content-part, OpenAI retention, others ignore).
            let chat_req = ChatRequest::new(with_tail_cache_breakpoint(messages.clone()))
                .with_tools(tools_def.clone());
            // Provider hint for effort dialects (Moonshot thinking-disable);
            // cheap map lookup, re-resolved per round like the auth path is.
            let dispatch_provider = {
                let overrides = self
                    .models_overrides
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                crate::config::resolve_dispatch_provider(&overrides, self.model.as_str())
            };
            // Some Moonshot models (kimi-k2.7-code) reject an explicit
            // thinking-disable; gate the disable body on the model's capability.
            let supports_disable =
                crate::config::model_supports_thinking_disable(self.model.as_str());
            let options =
                stream_chat_options(&self.reasoning_effort, dispatch_provider, supports_disable);

            // Phase A: Establish the stream connection (race against interrupt).
            // `biased;` makes select! poll branches in source order, so a
            // ready stream-result wins same-tick contention against an
            // interrupt — without it, an unbiased select! can drop an
            // already-resolved result when both branches are ready.
            let stream_response = tokio::select! {
                biased;
                result = self.client.exec_chat_stream(self.model.as_str(), chat_req, Some(&options)) => result?,
                _ = interrupt_rx.changed() => {
                    // Copy the value out so the Ref doesn't span the awaits
                    // below. `signal` is the only writer and always sends
                    // `Some(_)`; expect locks that invariant — a future caller
                    // that sends `None` would surface as a clear panic, not
                    // silent miscategorization.
                    let cause = (*interrupt_rx.borrow())
                        .expect("interrupt::signal must always send Some(cause)");
                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "LLM stream connection interrupted");
                    self.emit_interrupt_notice(&agent.id, cause).await?;
                    return Ok(true);
                }
            };

            // Phase B: Consume stream chunks with per-chunk interrupt check and SSE emission.
            let mut stream = stream_response.stream;
            let mut stream_end = None;
            let mut chunk_buffer = String::new();
            let mut chunk_count: u32 = 0;
            // Parallel buffer for reasoning/thinking deltas, batched + emitted
            // on its own `agent.reasoning_chunk` channel so the UI can show live
            // thinking distinctly from the answer.
            let mut reasoning_buffer = String::new();
            let mut reasoning_count: u32 = 0;
            let mut interrupted = false;
            // Full accumulators (the *_buffer strings are drained on each SSE
            // flush). On a silent priority interrupt these let us persist the
            // partial answer generated so far as a real assistant turn instead
            // of discarding it.
            let mut full_response_text = String::new();
            let mut full_reasoning = String::new();

            loop {
                // An interrupt already latched on a prior iteration:
                // watch::changed only wakes on an UNSEEN transition, so the
                // select below wouldn't fire for it. Copy the value out before
                // any await — a held watch::Ref is not Send.
                let cause_opt = *interrupt_rx.borrow();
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
                    interrupted = true;
                    break;
                }

                // Race the next chunk against a fresh interrupt so a priority
                // message drops the in-flight chunk the instant it lands rather
                // than blocking on the model's next token. `biased` lets a
                // ready chunk win a same-tick race so a delivered token isn't
                // dropped in favor of the interrupt.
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
                        interrupted = true;
                        break;
                    }
                };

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
                        stream_end = Some(end);
                        break;
                    }
                    Some(Ok(_)) => {} // Start, ToolCallChunk, ThoughtSignatureChunk — captured by genai
                    Some(Err(e)) => {
                        self.flush_and_end_stream(
                            &agent.id,
                            &mut chunk_buffer,
                            &mut reasoning_buffer,
                        );
                        return Err(ExecutorError::Llm(e));
                    }
                    None => {
                        // Stream ended without End event
                        self.flush_and_end_stream(
                            &agent.id,
                            &mut chunk_buffer,
                            &mut reasoning_buffer,
                        );
                        break;
                    }
                }
            }

            // If interrupted during stream consumption, exit the tool loop
            if interrupted {
                return Ok(true);
            }

            // Phase C: Extract final content from StreamEnd.
            final_text.clear();

            let stream_end = match stream_end {
                Some(end) => end,
                None => {
                    warn!(agent_id = %agent.id, "Stream ended without StreamEnd event");
                    break;
                }
            };

            let reasoning_content = stream_end.captured_reasoning_content.clone();
            if let Some(text) = stream_end.captured_first_text() {
                if !text.is_empty() {
                    final_text = text.to_string();
                    info!("[{}] {}", agent.title, final_text);
                }
            }

            let tool_calls = stream_end.captured_into_tool_calls().unwrap_or_default();

            // No tool calls = LLM is done with this message
            if tool_calls.is_empty() {
                // Save final assistant response (text + reasoning, no tools).
                // Must attach reasoning_content here too — the tool-call branch
                // below does it via build_assistant_message_with_tools_and_reasoning,
                // but a plain ChatMessage::assistant() would silently drop the
                // captured thinking for pure-chat turns (the common case).
                if !final_text.is_empty() || reasoning_content.is_some() {
                    let assistant_msg = build_assistant_message_with_tools_and_reasoning(
                        &final_text,
                        Vec::new(),
                        reasoning_content,
                    );
                    self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
                        .await?;
                }
                break;
            }

            // Record substantive work for the skill scout's activity gate —
            // this turn issued ≥1 tool call. Persistent agents only; recording
            // ephemeral fork ids would leak the in-memory tracker.
            if agent.ephemeral_parent_id.is_none() {
                crate::skills::scout::note_activity(&self.scout_tracker, &agent.id);
            }

            // Save assistant message with tool_use blocks (include reasoning for history)
            let assistant_msg = build_assistant_message_with_tools_and_reasoning(
                &final_text,
                tool_calls.clone(),
                reasoning_content,
            );
            self.history_append_and_emit(&agent.id, &assistant_msg, None, "self")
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
                mcp_namespace_map: &mcp_namespace_map,
                ephemeral_parent_id: agent.ephemeral_parent_id.as_deref(),
                is_skill_scout: agent.is_skill_scout,
                interrupt_map: &self.interrupt_map,
                sync_parked: &self.sync_parked,
                watcher_runtime: &self.watcher_runtime,
            };
            let mut tool_responses = Vec::new();
            let mut pending_binary_parts: Vec<ContentPart> = Vec::new();
            // Parallel to `pending_binary_parts`: per-binary basename (history
            // placeholder label) and real source path (outgoing-reference target).
            let mut pending_binary_paths: Vec<String> = Vec::new();
            let mut pending_binary_src_paths: Vec<String> = Vec::new();
            // Set if the tool loop is broken by an operator-stop / priority
            // interrupt. The post-loop block writes the framing message and
            // emits AgentInterrupted using this cause.
            let mut tool_loop_interrupted: Option<crate::interrupt::InterruptCause> = None;

            for (idx, call) in tool_calls.iter().enumerate() {
                // Inter-call interrupt check: catches an interrupt that
                // landed between two tool calls (no `execute_tool` in
                // flight yet) so we don't kick off the next tool just to
                // bail mid-execution. For terminations (`Terminated` cause)
                // we skip the synthetic tool_result writes — the agent is
                // dying, there's no next prompt to need balanced tool_use ↔
                // tool_result, and a `{"interrupted":"...","cause":"terminated"}`
                // entry would surface as a misleading tool error in the
                // agent's final history. Same "clean cut" principle as the
                // history-framing skip at the post-loop interrupt site.
                let pre_cause = *interrupt_rx.borrow();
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

                debug!(
                    "Tool: {} args: {}",
                    call.fn_name,
                    redact_tool_args(&call.fn_arguments)
                );

                let result = if let Some(err) = check_send_message_dup_cap(
                    &mut send_message_dup_counter,
                    &call.fn_name,
                    &call.fn_arguments,
                    send_message_dup_cap,
                ) {
                    ToolResult::Error(err)
                } else {
                    // Wrap execute_tool against the interrupt channel so a
                    // long-running bash / HTTP integration doesn't pin the
                    // executor past the operator's Stop click. Dropping the
                    // tool future cancels it: `kill_on_drop` on the bash
                    // spawn kills the OS process; HTTP-integration
                    // `reqwest` calls drop the connection.
                    //
                    // `biased;` gives tool-completion priority over a
                    // same-tick interrupt — an unbiased select! could drop
                    // an instant-return tool's ToolResult and replace it
                    // with a synthetic "interrupted" payload even though
                    // the tool fully ran and committed side effects.
                    //
                    // At-most-once contract: dropping a Future in the
                    // middle of a multi-DB-write tool (spawn_agent,
                    // send_message+callback, create_* integration tools)
                    // can leave partially-committed state visible. The
                    // synthetic tool_result tells the LLM the call was
                    // interrupted, but the partial DB writes persist.
                    // Operator accepts this when hitting Stop; documented
                    // as a follow-on for transactional tool handlers.
                    tokio::select! {
                        biased;
                        r = tools::execute_tool(&tool_ctx, &call.fn_name, &call.fn_arguments) => r,
                        _ = interrupt_rx.changed() => {
                            let cause = (*interrupt_rx.borrow())
                                .expect("interrupt::signal must always send Some(cause)");
                            tool_loop_interrupted = Some(cause);
                            // Synthetic tool_results for the in-flight call
                            // + every un-started remaining call. The
                            // assistant message at line 884 already has
                            // tool_use blocks for ALL of these; the LLM API
                            // requires balanced tool_use ↔ tool_result so
                            // the next prompt (if any) doesn't error.
                            // Skipped for `Terminated`: no next prompt and
                            // the synthetic entries would surface as
                            // misleading tool errors in the agent's final
                            // history (see the pre-call check above).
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
                let content = match &result {
                    ToolResult::Success(v) => {
                        let s = v.to_string();
                        debug!("Tool result: {} -> ok ({}B)", call.fn_name, s.len());
                        s
                    }
                    ToolResult::SuccessWithBinary(v, parts) => {
                        // `path` is the tool's real target (read_file's absolute
                        // path, or read_upload's bare filename); `filename` is its
                        // basename for the history placeholder. The reference points
                        // at `path` so it names the actual file, not a same-named one
                        // reconstructed under uploads_dir.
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

                let content = cap_tool_response(content, &call.fn_name);
                tool_responses.push(ToolResponse::new(call.call_id.clone(), content));
            }

            // Save tool results message (includes synthetic "interrupted"
            // entries when tool_loop_interrupted is set — keeps the
            // tool_use ↔ tool_result balance for the next prompt).
            let tool_msg = build_tool_results_message(tool_responses.clone());
            self.history_append_and_emit(&agent.id, &tool_msg, None, "self")
                .await?;

            // Tool loop was interrupted mid-execution. The assistant(tool_use)
            // message and the (real + synthetic) tool_results are already
            // saved above, so the tool_use ↔ tool_result balance holds for the
            // next prompt. The notice helper then branches on cause: a priority
            // message ends the turn silently (folded into the next turn), an
            // operator stop writes its framing entry, a termination is a clean
            // cut.
            if let Some(cause) = tool_loop_interrupted {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Tool execution interrupted");
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(true);
            }

            // If tools returned binary content, inject as a user message so the LLM can see it.
            // This is a genai workaround: Binary content parts are only serialized for user-role
            // messages, so we fake a user message. We persist it to DB (for history reload) but
            // do NOT emit an SSE event — the visualizer doesn't need to see this internal plumbing.
            let binary_msg = if !pending_binary_parts.is_empty() {
                // History keeps the stripped placeholder copy; the outgoing copy
                // degrades document binaries the target can't ingest (e.g. a PDF a
                // tool returned, on Kimi/Moonshot) to a bash-extraction reference.
                let (msg_stripped, outgoing) = split_binary_message(
                    pending_binary_parts,
                    self.model.as_str(),
                    &self.uploads_dir,
                    &pending_binary_paths,
                    &pending_binary_src_paths,
                );
                db::append_history_message(
                    &self.pool,
                    &agent.id,
                    &msg_stripped,
                    None,
                    Some("self"),
                )
                .await?;
                Some(outgoing)
            } else {
                None
            };

            // Append new messages for the next iteration.
            // Order matters: assistant(tool_calls) → tool(responses) → user(binary)
            messages.push(assistant_msg);
            for tr in tool_responses {
                messages.push(ChatMessage::from(tr));
            }
            if let Some(msg) = binary_msg {
                messages.push(msg);
            }

            // Mid-turn refresh: if any tool the agent just called is in the
            // integration-mutating set, rebuild `tools_def` /
            // `injected_integrations` / `mcp_namespace_map` so newly-attached
            // tools become callable in the SAME turn (no end-turn-and-wait
            // dance for the agent). Skipping the rebuild when nothing
            // mutated keeps the hot path on a 0-cost branch.
            //
            // Why a name-allowlist rather than always-rebuild: rebuild costs
            // one DB query + one read-lock-and-clone per registered MCP
            // integration. Cheap, but not free; gating on tool name keeps
            // the steady state (most rounds don't touch integrations) on the
            // fast path.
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
                let (new_tools_def, new_injected, new_map) = self.build_tool_artifacts(agent).await;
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

        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    /// The mid-turn compaction cap is local to `run_tool_loop` (a single
    /// large function) and isn't exposed as a module-level const, so we
    /// pin its value via source grep — the comment above the const names
    /// the invariant ("after this many compactions trip the guard in a
    /// single turn, fall back to defensive abort"), and the value
    /// determines whether one compaction or two are permitted before the
    /// abort path fires. A regression that drops it back to 1 would
    /// re-introduce the off-by-one where the documented "two compactions
    /// is plenty" intent and the actual behavior diverged.
    #[test]
    fn mid_turn_compaction_cap_permits_two_compactions_before_abort() {
        let src = include_str!("streaming.rs");
        assert!(
            src.contains("const MAX_MID_TURN_COMPACTIONS: u32 = 2;"),
            "MAX_MID_TURN_COMPACTIONS must remain 2 — the abort fires only \
             when `mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS`, so a \
             cap of 1 aborts after the FIRST compaction (off-by-one)."
        );
        // Defense-in-depth: pin the comparison shape too so a refactor
        // that changes `>=` to `>` doesn't silently turn the cap into "3
        // compactions permitted" without anyone noticing.
        assert!(
            src.contains("mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS"),
            "abort condition must remain `>=` — `>` would let one extra \
             compaction slip past the cap each turn"
        );
    }

    /// Source-level regression guard for the duplicate-tool-name death
    /// loop observed 2026-05-04. When two integrations attached to the
    /// same agent produced the same tool name (e.g. two catalog installs
    /// of the telegram slug under different `name_prefix` values), both
    /// landed in `tools_def` and the LLM client returned 400 "function
    /// name X is duplicated" every turn — agent stuck forever. The
    /// `validate_http_integration_tool_name` gate is the primary
    /// prevention; `build_tool_artifacts` carries a `HashSet`-based
    /// dedup as defense in depth so a duplicate that slipped in via any
    /// other path (DB-level edit, future attach-existing flow,
    /// concurrent install pre-validation race) doesn't take an agent
    /// permanently dark. Lock the pattern in source so a future refactor
    /// can't silently revert it.
    #[test]
    fn build_tool_artifacts_dedupes_tool_names() {
        let src = include_str!("streaming.rs");
        let fn_start = src
            .find("async fn build_tool_artifacts(")
            .expect("build_tool_artifacts must exist");
        let window_end = (fn_start + 4096).min(src.len());
        let window = &src[fn_start..window_end];

        // Defense-in-depth dedup must use a set keyed on tool name and
        // skip duplicates. We don't pin the exact identifier, but the
        // load-bearing pieces must be present:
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
        // The duplicate path must `continue` (skip the push) — without
        // this the integration is still added even though it's flagged.
        assert!(
            window.contains("continue;"),
            "build_tool_artifacts must skip duplicates with `continue;` after \
             the warn log; otherwise the dedup is decorative"
        );
        // And it must log so operators can diagnose without grepping
        // every turn's output.
        assert!(
            window.contains("warn!"),
            "build_tool_artifacts must `warn!` on duplicates so operators can \
             see which integration was dropped and clean up the colliding pair"
        );
    }
}
