//! One provider call: retries, binding recovery and stream consumption.
use super::binding::{self, Binding};
use crate::ask_snapshot::Publisher;
use crate::config::Destination;
use crate::context::Transcript;
use crate::db::Agent;
use crate::events::{self, SystemEvent};
use crate::executor::llm_retry::{self, latched_interrupt, RetryState};
use crate::executor::turn_log::Row;
use crate::executor::utilities::{is_refusal_stop, partial_turn_to_save};
use crate::executor::{prompt_cache, reasoning_summary, ExecutorContext, ExecutorError};
use crate::interrupt::InterruptCause;
use crate::reasoning;
use futures::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{ChatOptions, ChatRequest, ChatStreamEvent, StreamEnd};
use tokio::sync::watch;
use tracing::{info, warn};

pub(super) struct ProviderRequest<'a> {
    pub(super) agent: &'a Agent,
    pub(super) publisher: Option<&'a Publisher>,
    pub(super) chat: &'a ChatRequest,
    pub(super) destination: Destination,
    pub(super) options: ChatOptions,
    pub(super) tool_round: u32,
    pub(super) counted_tokens: usize,
}

pub(super) enum ProviderRound {
    Reply(Box<StreamEnd>, AdapterKind),
    /// The request was built for a destination the model has since left.
    Rebuild,
    Interrupted(InterruptCause),
}

enum ProviderAttempt {
    Complete(StreamEnd, AdapterKind),
    Interrupted(InterruptCause),
    Failed(ExecutorError),
    BindingMismatch,
}

impl ExecutorContext {
    pub(super) async fn stream_provider_round(
        &self,
        mut request: ProviderRequest<'_>,
        transcript: &mut Transcript,
        retry: &mut RetryState,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ProviderRound, ExecutorError> {
        let agent = request.agent;
        let tool_round = request.tool_round;
        let mut binding = if binding::eligible(&self.model, &self.overrides()) {
            Binding::strict(&mut request.options)
        } else {
            Binding::Off
        };
        let mut summary_refusal = None;
        loop {
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                self.emit_interrupt_notice(&agent.id, cause).await?;
                return Ok(ProviderRound::Interrupted(cause));
            }
            let now = self.destination();
            if now.binding != request.destination.binding {
                return Ok(ProviderRound::Rebuild);
            }
            request.destination = now;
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
                    if let Some(refusal) = summary_refusal {
                        reasoning_summary::remember(refusal);
                    }
                    binding
                        .commit(&self.pool, &agent.id, request.chat, transcript)
                        .await;
                    return Ok(ProviderRound::Reply(Box::new(end), adapter));
                }
                ProviderAttempt::Interrupted(cause) => {
                    return Ok(ProviderRound::Interrupted(cause))
                }
                ProviderAttempt::Failed(failure) => failure,
            };
            let cause = match failure {
                ExecutorError::Llm(error) => {
                    let refused = self.drop_refused_summary(&error, &mut request.options);
                    if refused.is_some() {
                        warn!(agent_id=%agent.id, "OpenAI refused a reasoning summary; retrying without it");
                        summary_refusal = refused;
                        continue;
                    }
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
                return Ok(ProviderRound::Interrupted(cause));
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
        let call = self.client.exec_chat_stream(
            self.model.as_str(),
            request.chat.clone(),
            Some(&request.options),
        );
        // `biased;` lets a same-tick stream result win over the interrupt.
        let stream_result = tokio::select! {
            biased;
            result = request.destination.send(call) => result,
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
                        if let Some(mut partial) = partial {
                            let issuer = &request.destination;
                            reasoning::mark_partial(
                                &mut partial,
                                issuer.provider,
                                source_adapter,
                                issuer.binding.as_deref(),
                            );
                            self.store_row(&agent.id, Row::new(partial, "self")).await?;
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
                        let cache = prompt_cache::CacheUsage::from_usage(usage);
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
}
