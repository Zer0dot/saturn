use crate::config::ContextConfig;
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::{
    ChatMessage, ChatOptions, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse,
};
use std::collections::HashMap;
use tokio::sync::broadcast;

use super::message_builder::{
    build_assistant_message_with_tools_and_reasoning, build_tool_results_message,
};
use super::ExecutorContext;
use crate::interrupt::InterruptCause;

/// Anthropic's only documented server-side fallback target; carries no
/// refusal classifier itself.
const ANTHROPIC_REFUSAL_FALLBACK_MODEL: &str = "claude-opus-4-8";

/// True when a captured stop reason is a classifier decline: HTTP 200,
/// `stop_reason:"refusal"`, empty content. Terminal here — the server-side
/// fallback (when configured) already declined too. Must halt the agent, not
/// fall through to the silent empty-completion path.
pub(crate) fn is_refusal_stop(reason: Option<&genai::chat::StopReason>) -> bool {
    reason.is_some_and(|r| r.raw() == "refusal")
}

/// True when the provider stopped generating at its output-token ceiling.
pub(super) fn is_truncated_stop(reason: Option<&genai::chat::StopReason>) -> bool {
    matches!(reason, Some(genai::chat::StopReason::MaxTokens(_)))
}

/// Appended as a `system` history row after a turn the provider cut short, so
/// the next turn can continue instead of treating the fragment as finished.
pub(super) const TRUNCATED_TURN_NOTICE: &str =
    "[Your previous reply hit the model's output-token limit and was cut off \
     mid-answer. Continue from where it stopped; keep replies shorter.]";

/// The notice as a history row. User role keeps it out of the model's voice
/// and out of Anthropic's cached top-level system prompt.
pub(crate) fn truncation_notice() -> ChatMessage {
    ChatMessage {
        role: genai::chat::ChatRole::User,
        content: MessageContent::from_text(TRUNCATED_TURN_NOTICE),
        options: None,
    }
}

/// Whether `msg` is the truncation notice, which must never stand in for the
/// user's latest request.
pub(crate) fn is_truncation_notice(msg: &ChatMessage) -> bool {
    msg.role == genai::chat::ChatRole::User
        && matches!(msg.content.parts().as_slice(), [ContentPart::Text(text)] if text == TRUNCATED_TURN_NOTICE)
}

/// Tool result for a call whose arguments the output limit cut off.
pub(super) const CUT_OFF_TOOL_ERROR: &str =
    "arguments were cut off by the output limit; resend the call with smaller arguments";

/// On a length stop, replaces every tool call whose arguments are not a parsed
/// object with `{}` (in both the message and `calls`); returns their call ids.
/// Raw-string arguments replay as a string `input`, which providers reject.
pub(super) fn stub_cut_off_tool_calls(
    msg: &mut ChatMessage,
    calls: &mut [ToolCall],
) -> std::collections::HashSet<String> {
    let in_message = msg.content.iter_mut().filter_map(|part| match part {
        ContentPart::ToolCall(call) => Some(call),
        _ => None,
    });
    let mut cut_off = std::collections::HashSet::new();
    for call in in_message.chain(calls.iter_mut()) {
        if !call.fn_arguments.is_object() {
            call.fn_arguments = serde_json::json!({});
            cut_off.insert(call.call_id.clone());
        }
    }
    cut_off
}

/// Provider-shaped ChatOptions: adaptive-thinking shim, refusal fallback,
/// reasoning effort, and the streaming capture flags (ignored by `exec_chat`).
/// `effort`: off/low/medium/high/xhigh/max; Moonshot thinking-by-default
/// models need explicit `thinking:{type:disabled}` for "off" (other providers
/// leave it unset — OpenAI 400s on it); `supports_disable` skips that for
/// models that themselves 400 on `disabled` (e.g. kimi-k2.7-code).
///
/// Carries no output reservation — reach for [`ExecutorContext::chat_options`]
/// instead so every LLM call this turn makes is bounded identically.
pub fn provider_chat_options(
    effort: &str,
    provider: Option<crate::provider_keys::ProviderName>,
    supports_disable: bool,
    model: &str,
) -> ChatOptions {
    let opts = ChatOptions::default()
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(true);
    // Shim models: send an explicit adaptive body via extra_body (merged in,
    // wins over genai's derived thinking config) and skip reasoning_effort so
    // genai can't also emit a conflicting legacy body. `display:summarized`
    // is required — these models default to empty reasoning text otherwise.
    if crate::config::anthropic_needs_adaptive_shim(model) {
        let mut body =
            serde_json::json!({"thinking": {"type": "adaptive", "display": "summarized"}});
        if let Some(kw) = anthropic_effort_keyword(effort) {
            body["output_config"] = serde_json::json!({ "effort": kw });
        }
        // Classifier models: decline is re-served by the fallback model in
        // the same call. Beta header must ride with `fallbacks` or it 400s.
        if crate::config::anthropic_wants_refusal_fallback(model) {
            body["fallbacks"] = serde_json::json!([{ "model": ANTHROPIC_REFUSAL_FALLBACK_MODEL }]);
            return opts
                .with_extra_body(body)
                .with_extra_headers(genai::Headers::from((
                    "anthropic-beta".to_string(),
                    crate::config::ANTHROPIC_FALLBACK_BETA.to_string(),
                )));
        }
        return opts.with_extra_body(body);
    }
    match crate::config::parse_reasoning_effort(effort) {
        Some(e) => {
            // Only adapters with extended effort tiers may receive xhigh/max.
            use genai::adapter::AdapterKind;
            use genai::chat::ReasoningEffort;
            let extended_effort = matches!(
                AdapterKind::from_model(model),
                Ok(AdapterKind::Anthropic | AdapterKind::OpenAIResp)
            );
            let e = match e {
                ReasoningEffort::XHigh | ReasoningEffort::Max if !extended_effort => {
                    ReasoningEffort::High
                }
                e => e,
            };
            opts.with_reasoning_effort(e)
        }
        None if crate::config::reasoning_effort_is_off(effort)
            && provider == Some(crate::provider_keys::ProviderName::Moonshot)
            && supports_disable =>
        {
            opts.with_extra_body(serde_json::json!({"thinking": {"type": "disabled"}}))
        }
        None => opts,
    }
}

/// OpenRouter reasons by default, so "off" must disable it in the body; other
/// OpenAI-wire endpoints may reject the unknown `reasoning` field.
pub fn with_openrouter_reasoning_off(
    mut opts: ChatOptions,
    effort: &str,
    model: &str,
    endpoint: Option<&str>,
) -> ChatOptions {
    let openrouter = endpoint
        .and_then(|e| reqwest::Url::parse(e).ok())
        .is_some_and(|url| {
            url.host_str()
                .is_some_and(|h| h == "openrouter.ai" || h.ends_with(".openrouter.ai"))
        });
    if !openrouter
        || !crate::config::reasoning_effort_is_off(effort)
        || !matches!(
            genai::adapter::AdapterKind::from_model(model),
            Ok(genai::adapter::AdapterKind::OpenAI)
        )
    {
        return opts;
    }
    let mut body = opts
        .extra_body
        .take()
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(map) = body.as_object_mut() {
        map.insert("reasoning".into(), serde_json::json!({"effort": "none"}));
    }
    opts.with_extra_body(body)
}

/// Map a Saturn effort keyword to the Anthropic `output_config.effort` value.
/// `None` (off/unset/unknown) omits effort — adaptive thinking then defaults
/// to the model's own effort. For shim models "off" keeps adaptive: Fable and
/// Mythos 400 on an explicit disable; the rest stay adaptive as safe default.
fn anthropic_effort_keyword(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

pub(super) fn prepare_request_messages(
    messages: Vec<ChatMessage>,
    provider: Option<crate::provider_keys::ProviderName>,
    model: &str,
) -> Vec<ChatMessage> {
    let mut messages =
        ensure_trailing_user(normalize_replayed_reasoning(messages, provider, model));
    coalesce_consecutive_user_messages(&mut messages);
    super::prompt_cache::with_cache_breakpoints(messages)
}

/// Per-tool-response char cap so one chatty response can't blow the round's
/// token budget: ~4 chars/token, 30K chars ≈ 7.5K tokens; 5 parallel calls ×
/// 7.5K stays inside the 40K margin between max_tokens=200K and
/// compact_threshold=160K, so the mid-turn guard catches overflow next turn.
/// Keep `MAX × N_typical_calls < (max_tokens - compact_threshold)`.
const MAX_TOOL_RESPONSE_CHARS: usize = 30_000;

/// Truncates an oversize tool-response payload into a small JSON envelope
/// (head + a recovery hint). Synthetic tool_result for a mid-tool interrupt:
/// the round's assistant message has unmatched tool_use blocks needing a
/// paired tool_result next prompt, so this reads as a normal tool failure.
/// `None` for `Terminated` (no next prompt; mirrors `InterruptCause::history_framing`).
pub(super) fn interrupted_tool_result_payload(
    tool_name: &str,
    cause: crate::interrupt::InterruptCause,
) -> Option<String> {
    if matches!(cause, crate::interrupt::InterruptCause::Terminated) {
        return None;
    }
    Some(
        serde_json::json!({
            "error": format!("Tool '{}' was interrupted by {}", tool_name, cause.as_str()),
            "interrupted": true,
            "cause": cause.as_str(),
        })
        .to_string(),
    )
}

pub(super) fn cap_tool_response(content: String, tool_name: &str) -> String {
    if content.len() <= MAX_TOOL_RESPONSE_CHARS {
        return content;
    }
    let original_len = content.len();
    let boundary = content
        .char_indices()
        .nth(MAX_TOOL_RESPONSE_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let head = &content[..boundary];
    serde_json::json!({
        "truncated": true,
        "original_len": original_len,
        "tool_name": tool_name,
        "head": head,
        "note": format!(
            "Tool response exceeded {}-char cap and was truncated to protect compaction headroom. \
             Narrow your query, request a smaller page, or filter server-side to retrieve the rest.",
            MAX_TOOL_RESPONSE_CHARS
        ),
    })
    .to_string()
}

/// Per-turn dedup gate for `send_message`: returns `Some(error_msg)` past
/// `cap` same-target sends in one turn, else bumps the counter and returns
/// `None`. Pure — dispatch swaps in a synthetic `ToolResult::Error` on
/// `Some`, skipping `execute_tool` entirely.
pub(super) fn check_send_message_dup_cap(
    counter: &mut HashMap<String, u32>,
    tool_name: &str,
    args: &serde_json::Value,
    cap: u32,
) -> Option<String> {
    if tool_name != "send_message" {
        return None;
    }
    let to_agent = args.get("to_agent").and_then(|v| v.as_str())?;
    let key = format!("send_message:{}", to_agent);
    let count = counter.entry(key).or_insert(0);
    if *count >= cap {
        return Some(format!(
            "You have already sent {count} send_message calls to '{to_agent}' in this turn (cap: {cap}). \
             Stop sending duplicates to this target. End your turn — your messages are queued and the target \
             will process them. Further parallel sends to the same target are blocked until your next turn.",
            count = *count,
            to_agent = to_agent,
            cap = cap,
        ));
    }
    *count += 1;
    None
}

/// Fingerprint of a tool call for the identical-failure breaker: hash of
/// name + serialized args (byte-stable for identical wire payloads).
pub(super) fn args_fingerprint(name: &str, args: &serde_json::Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    args.to_string().hash(&mut h);
    h.finish()
}

/// Per-turn breaker for identical failing tool calls: `Some(error)` once a
/// (name, args) fingerprint has failed `cap` consecutive times — dispatch is
/// skipped so a stuck model can't burn every round on one dead call.
pub(super) fn check_failed_call_cap(
    counter: &HashMap<u64, u32>,
    fp: u64,
    cap: u32,
) -> Option<String> {
    (*counter.get(&fp)? >= cap).then(|| {
        format!(
            "This exact tool call has failed {cap} times with identical arguments. \
             Do NOT retry it unchanged — fix the arguments (check types against the \
             tool schema: arrays and objects must be literal JSON, not quoted \
             strings) or stop calling this tool."
        )
    })
}

/// Records a dispatch outcome for the breaker: an error bumps the
/// fingerprint's count, success clears it (only consecutive failures trip).
pub(super) fn record_tool_outcome(counter: &mut HashMap<u64, u32>, fp: u64, failed: bool) {
    if failed {
        *counter.entry(fp).or_insert(0) += 1;
    } else {
        counter.remove(&fp);
    }
}

pub(super) fn emit_history_entry(
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    message: &ChatMessage,
    from_label: &str,
    row: &db::AppendedHistoryRow,
) {
    if let Some(entry) = events::history_entry_json(message, from_label, row) {
        events::emit(
            events,
            SystemEvent::AgentHistoryUpdated {
                agent_id: agent_id.to_string(),
                entry,
            },
        );
    }
}

/// Output reservation for a normal turn: thinking + text + tool calls.
pub const TURN_MAX_OUTPUT_TOKENS: u32 = 64_000;

/// Output reservation for a compaction call. The summary itself is short, but
/// models whose thinking can't be disabled (Fable) spend this budget thinking
/// first — too tight and the response truncates before any text is emitted.
pub const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 32_000;

/// Floor for any reservation — below this even a refusal notice won't fit.
pub const MIN_OUTPUT_TOKENS: u32 = 1_024;

/// True when this model always gets an explicit output reservation. Only
/// Anthropic needs one (`input + max_tokens` must fit the window); other
/// adapters get one only from a known cap, since some (DeepSeek) reject any
/// value above their own output cap.
fn reserves_output(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic))
}

/// Clamp an output reservation to the headroom the compaction threshold
/// guarantees. Anthropic counts `input + max_tokens` against the context
/// window, so an unclamped reservation turns a near-threshold prompt into a
/// hard 400 before a single token is generated.
///
/// Window headroom says nothing about how much the model will emit: an older
/// model caps output far below it (8K on claude-3-5), and a reservation over
/// that cap is its own 400. Callers must clamp with the model's own limit —
/// see [`output_reservation`].
pub fn output_budget(context_config: &ContextConfig, ceiling: u32) -> u32 {
    let headroom = context_config
        .max_tokens
        .saturating_sub(context_config.compact_threshold);
    u32::try_from(headroom)
        .unwrap_or(u32::MAX)
        .min(ceiling)
        .max(MIN_OUTPUT_TOKENS)
}

/// Whether `model` dispatches to the Codex backend.
pub fn routes_to_codex(overrides: &crate::config::ModelOverridesMap, model: &str) -> bool {
    overrides
        .get(model)
        .and_then(|entry| entry.endpoint.as_deref())
        .is_some_and(crate::codex_oauth::is_endpoint)
}

/// Which request an output reservation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputPurpose {
    Turn,
    Compaction,
}

/// What decides a request's output limit.
pub struct OutputLimits<'a> {
    pub model: &'a str,
    pub context: &'a ContextConfig,
    /// The model's reported output cap.
    pub reported: Option<u32>,
    /// The user's per-model limit; turns only.
    pub user: Option<u32>,
    pub effort: &'a str,
    /// The Codex backend rejects any output limit in the request body.
    pub codex: bool,
}

/// Output limit to send, `None` for the provider default. Precedence for a
/// turn: user limit (never above the reported cap or threshold headroom) >
/// reported cap > default. Anthropic always gets one (see [`reserves_output`]).
pub fn output_reservation(
    limits: &OutputLimits,
    purpose: OutputPurpose,
    ceiling: u32,
) -> Option<u32> {
    if limits.codex {
        return None;
    }
    let anthropic = reserves_output(limits.model);
    let reported = limits.reported;
    // Anthropic rejects a `max_tokens` at or under the legacy
    // `thinking.budget_tokens` genai derives for pre-effort models.
    let floor = if anthropic {
        crate::config::anthropic_legacy_thinking_budget(limits.model, limits.effort)
            .saturating_add(1)
    } else {
        0
    };
    match (purpose, limits.user) {
        (OutputPurpose::Turn, Some(user)) => {
            Some(output_budget(limits.context, user.min(reported.unwrap_or(u32::MAX))).max(floor))
        }
        _ if anthropic => Some(
            output_budget(limits.context, ceiling)
                .max(floor)
                .min(reported.unwrap_or(u32::MAX)),
        ),
        _ => {
            let reported = reported?;
            let target = match purpose {
                OutputPurpose::Turn => reported,
                OutputPurpose::Compaction => ceiling.min(reported),
            };
            let budget = output_budget(limits.context, target).min(target);
            // Thin headroom would starve every reply; the default is better.
            (budget >= target / 4).then_some(budget)
        }
    }
}

impl ExecutorContext {
    pub(super) fn archive(&self) -> crate::context::ingress::Archive<'_> {
        match self.workspace_dir.as_deref() {
            Some(root) => crate::context::ingress::Archive::Workspace(root),
            None => crate::context::ingress::Archive::Uploads(&self.uploads_dir),
        }
    }

    /// Budget for the history, standing context and tools a turn sends. The
    /// outgoing request may add the managed system prefix and a
    /// synthetic continue turn, so this leaves room for both. Otherwise a
    /// history just under the provider budget skips compaction and is then
    /// rejected once framed.
    pub(super) fn input_budget(&self) -> usize {
        self.round_budgets().1
    }

    /// `(provider_input_budget, input_budget)` from one options build.
    pub(super) fn round_budgets(&self) -> (usize, usize) {
        let provider = self.provider_input_budget();
        (
            provider,
            provider.saturating_sub(self.request_framing_tokens()),
        )
    }

    /// What the provider accepts, in counted tokens: the window minus the
    /// turn's output reservation. Only the final, framed request is checked
    /// against it.
    pub(super) fn provider_input_budget(&self) -> usize {
        self.token_ratio.counted(
            self.context_config.max_tokens.saturating_sub(
                self.chat_options(TURN_MAX_OUTPUT_TOKENS)
                    .max_tokens
                    .unwrap_or(0) as usize,
            ),
        )
    }

    /// Upper bound on the tokens the outgoing request adds to the history.
    fn request_framing_tokens(&self) -> usize {
        let mut framing = vec![ChatMessage::user(CONTINUE_PROMPT)];
        crate::context::count_history_tokens(&framing)
    }

    /// Counted token count at which compaction runs. A configured threshold
    /// above the input budget would leave a band where requests are rejected
    /// before compaction is ever tried, so the budget caps it.
    pub(super) fn compaction_trigger(&self, input_budget: usize) -> usize {
        self.token_ratio
            .counted(self.context_config.compact_threshold)
            .min(input_budget)
    }

    /// Recent history kept through compaction, in counted tokens.
    pub(super) fn compaction_tail(&self) -> usize {
        self.token_ratio
            .counted(self.context_config.compact_tail_tokens)
    }

    pub(super) fn bound_context(
        &self,
        messages: &mut Vec<ChatMessage>,
        input_budget: usize,
    ) -> std::io::Result<bool> {
        crate::context::ingress::bound_messages(messages, input_budget, Some(self.archive()))
    }

    /// Referenced, provider-normalized copy of `messages`.
    pub(super) async fn provider_history(
        &self,
        agent_id: &str,
        messages: &[ChatMessage],
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Vec<ChatMessage>, super::ExecutorError> {
        let mut history = crate::context::reference_history_with_retry(
            &self.pool,
            &self.events,
            agent_id,
            messages,
            Some(self.archive()),
            retry,
            interrupt_rx,
            super::llm_retry::RetryScope::Turn,
        )
        .await?;
        self.normalize_history_for_provider(agent_id, &mut history)
            .await;
        Ok(history)
    }

    /// Loads, prepares and bounds history; true when it was projected. A
    /// `snapshot` read fails on a missing agent: recovery after an unusable
    /// summary must never substitute the stale pre-summary vector.
    pub(super) async fn load_provider_history(
        &self,
        agent_id: &str,
        snapshot: bool,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<(Vec<ChatMessage>, bool), super::ExecutorError> {
        let history = if snapshot {
            self.retry_read(agent_id, retry, interrupt_rx, || {
                crate::db::get_history_snapshot(&self.pool, agent_id)
            })
            .await?
            .ok_or(super::ExecutorError::Compaction(
                crate::context::CompactionError::AgentMissing,
            ))?
            .messages
        } else {
            self.retry_read(agent_id, retry, interrupt_rx, || {
                crate::db::get_history_messages(&self.pool, agent_id)
            })
            .await?
        };
        let mut history = self
            .provider_history(agent_id, &history, retry, interrupt_rx)
            .await?;
        let projected = self.bound_context(&mut history, self.input_budget())?;
        Ok((history, projected))
    }

    pub(super) fn cache_affinity(&self, options: ChatOptions, identity: &str) -> ChatOptions {
        let overrides = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let endpoint = overrides
            .get(self.model.as_str())
            .and_then(|entry| entry.endpoint.as_deref());
        super::prompt_cache::with_affinity(options, self.model.as_str(), endpoint, identity)
    }

    /// Provider shim at a given effort; shared by both builders below.
    fn provider_options(&self, effort: &str) -> ChatOptions {
        let dispatch_provider = {
            let overrides = self
                .models_overrides
                .read()
                .unwrap_or_else(|e| e.into_inner());
            crate::config::resolve_dispatch_provider(&overrides, self.model.as_str())
        };
        let supports_disable = crate::config::model_supports_thinking_disable(self.model.as_str());
        provider_chat_options(
            effort,
            dispatch_provider,
            supports_disable,
            self.model.as_str(),
        )
    }

    fn on_codex_endpoint(&self) -> bool {
        let overrides = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        routes_to_codex(&overrides, self.model.as_str())
    }

    fn with_reservation(
        &self,
        opts: ChatOptions,
        ceiling: u32,
        effort: &str,
        purpose: OutputPurpose,
    ) -> ChatOptions {
        let limits = OutputLimits {
            model: self.model.as_str(),
            context: &self.context_config,
            reported: self.max_output_tokens,
            user: self.max_output_override,
            effort,
            codex: self.on_codex_endpoint(),
        };
        match output_reservation(&limits, purpose, ceiling) {
            Some(reservation) => opts.with_max_tokens(reservation),
            None => opts,
        }
    }

    /// Options for the streamed turn.
    pub fn chat_options(&self, ceiling: u32) -> ChatOptions {
        self.with_reservation(
            self.provider_options(&self.reasoning_effort),
            ceiling,
            &self.reasoning_effort,
            OutputPurpose::Turn,
        )
    }

    /// Compact from a fresh authoritative snapshot. Revision conflicts retry
    /// with a new provider summary in this same call, never the stale vector.
    pub async fn compact(
        &self,
        agent_id: &str,
        token_count: usize,
        interrupt_rx: Option<&mut tokio::sync::watch::Receiver<Option<InterruptCause>>>,
    ) -> Result<Vec<ChatMessage>, crate::context::CompactionError> {
        self.compact_with_retry(
            agent_id,
            token_count,
            interrupt_rx,
            &mut super::llm_retry::RetryState::default(),
        )
        .await
        .map(|(history, _)| history)
    }

    pub(super) async fn compact_with_retry(
        &self,
        agent_id: &str,
        token_count: usize,
        interrupt_rx: Option<&mut tokio::sync::watch::Receiver<Option<InterruptCause>>>,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<(Vec<ChatMessage>, usize), crate::context::CompactionError> {
        let (_sender, mut fallback_rx) = tokio::sync::watch::channel(None);
        let interrupt_rx = interrupt_rx.unwrap_or(&mut fallback_rx);
        let _compaction = crate::interrupt::begin_compaction(&self.interrupt_map, agent_id).await;
        events::emit(
            &self.events,
            SystemEvent::CompactionStarted {
                agent_id: agent_id.to_string(),
                token_count,
            },
        );

        let mut attempt = 0;
        let outcome = loop {
            attempt += 1;
            let options = self.cache_affinity(self.compaction_chat_options(), agent_id);
            let result = crate::context::compact_history_with_reconciliation(
                &self.pool,
                agent_id,
                self.model.as_str(),
                &self.client,
                &self.events,
                self.compaction_tail(),
                Some(
                    self.token_ratio.counted(
                        self.context_config
                            .max_tokens
                            .saturating_sub(options.max_tokens.unwrap_or(0) as usize),
                    ),
                ),
                Some(self.archive()),
                &options,
                Some(&mut *interrupt_rx),
                Some(&self.interrupt_map),
                retry,
            )
            .await;
            match result {
                Err(error @ crate::context::CompactionError::HistoryChanged { .. }) => {
                    match super::llm_retry::failure_backoff(
                        &self.pool,
                        &self.events,
                        agent_id,
                        error,
                        retry,
                        interrupt_rx,
                        super::llm_retry::RetryScope::Compaction,
                    )
                    .await
                    {
                        Ok(None) => continue,
                        Ok(Some(cause)) => {
                            break Err(crate::context::CompactionError::Interrupted { cause })
                        }
                        Err(crate::context::CompactionError::HistoryChanged {
                            expected_rows,
                            actual_rows,
                        }) => {
                            break Err(crate::context::CompactionError::HistoryRaceExhausted {
                                attempts: attempt,
                                expected_rows,
                                actual_rows,
                            });
                        }
                        Err(error) => break Err(error),
                    }
                }
                other => break other,
            }
        };
        match &outcome {
            Err(crate::context::CompactionError::Interrupted { .. }) => events::emit(
                &self.events,
                SystemEvent::CompactionCompleted {
                    agent_id: agent_id.to_string(),
                    summary_len: 0,
                },
            ),
            Err(error) => events::emit(
                &self.events,
                SystemEvent::CompactionFailed {
                    agent_id: agent_id.to_string(),
                    reason: error.to_string(),
                },
            ),
            Ok(_) => {}
        }
        outcome
    }

    /// Options for a compaction call. Same provider shim as the turn —
    /// compaction drifted out of that path once already and silently lost the
    /// refusal fallback the classifier models depend on — but at effort "off":
    /// summarizing is mechanical, and on pre-effort Anthropic models an effort
    /// makes genai emit a legacy `budget_tokens` that must stay under
    /// `max_tokens` (24K at high vs a 32K reservation is too close to risk).
    pub fn compaction_chat_options(&self) -> ChatOptions {
        self.with_reservation(
            self.provider_options("off"),
            COMPACTION_MAX_OUTPUT_TOKENS,
            "off",
            OutputPurpose::Compaction,
        )
    }

    /// Make loaded history safe for the outgoing provider: repair tool rounds,
    /// normalize legacy binaries, then rewrite strict Anthropic call ids. Must
    /// run before both turn requests and compaction requests.
    pub(super) async fn normalize_history_for_provider(
        &self,
        agent_id: &str,
        messages: &mut Vec<ChatMessage>,
    ) {
        let repairs = normalize_tool_rounds(messages);
        if repairs.total() > 0 {
            tracing::warn!(
                agent_id = %agent_id,
                moved = repairs.moved,
                synthesized = repairs.synthesized,
                deduped = repairs.deduped,
                orphaned = repairs.orphaned,
                "Normalized broken tool rounds in history"
            );
        }
        let binary_replacements = super::message_builder::normalize_replayed_binaries_for_provider(
            messages,
            self.media_target().await,
            &self.uploads_dir,
        );
        if binary_replacements > 0 {
            tracing::warn!(
                agent_id = %agent_id,
                count = binary_replacements,
                "Referenced unsupported binary attachments in replayed history"
            );
        }
        let target_is_anthropic = matches!(
            genai::adapter::AdapterKind::from_model(self.model.as_str()),
            Ok(genai::adapter::AdapterKind::Anthropic)
        );
        let id_rewrites = sanitize_tool_call_ids_for_provider(messages, target_is_anthropic);
        if id_rewrites > 0 {
            tracing::warn!(
                agent_id = %agent_id,
                count = id_rewrites,
                "Rewrote cross-provider tool_call ids to match Anthropic's strict pattern",
            );
        }
    }

    /// Persist a history entry and emit the matching `AgentHistoryUpdated`
    /// SSE event. The pair must travel together — a DB row without the SSE
    /// emit leaves the visualizer stale until the next reload.
    /// `system`-labeled so it reaches the next prompt without being mistaken
    /// for the agent's own words — a fork must not answer with this notice.
    pub(super) async fn append_truncation_notice(&self, agent_id: &str) -> Result<(), sqlx::Error> {
        self.history_append_and_emit(agent_id, &truncation_notice(), None, "system")
            .await
    }

    pub(super) async fn history_append_and_emit(
        &self,
        agent_id: &str,
        message: &ChatMessage,
        message_id: Option<&str>,
        from_label: &str,
    ) -> Result<(), sqlx::Error> {
        self.history_append_activity(
            agent_id,
            message,
            message_id,
            from_label,
            None,
            &HashMap::new(),
        )
        .await
    }

    pub(super) async fn history_append_activity(
        &self,
        agent_id: &str,
        message: &ChatMessage,
        message_id: Option<&str>,
        from_label: &str,
        origin: Option<crate::history_projection::HistoryOrigin>,
        labels: &HashMap<String, String>,
    ) -> Result<(), sqlx::Error> {
        let row = db::append_history_activity(
            &self.pool,
            agent_id,
            message,
            message_id,
            Some(from_label),
            origin,
            labels,
        )
        .await?;
        emit_history_entry(&self.events, agent_id, message, from_label, &row);
        Ok(())
    }
}

/// Returns `Some(new_id)` iff `id` contains a character outside Anthropic's
/// strict `tool_use.id` regex (`^[a-zA-Z0-9_-]+$`). The rewrite is a SHA-256
/// prefix so a matching `ToolCall.call_id` and `ToolResponse.call_id` collide
/// onto the same new id and stay paired.
fn sanitize_call_id(id: &str) -> Option<String> {
    use sha2::Digest;
    if !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let digest = sha2::Sha256::digest(id.as_bytes());
    Some(format!("id_{}", hex::encode(&digest[..16])))
}

/// Rewrites cross-provider-incompatible tool_call ids in place. Anthropic
/// rejects ids outside `^[a-zA-Z0-9_-]+$`; Moonshot/Kimi's
/// `functions.<name>:<index>` shape fails it. Matching ToolCall/ToolResponse
/// pairs rewrite to the same id (`sanitize_call_id` is deterministic).
/// Returns the count of part-level rewrites.
pub(super) fn sanitize_tool_call_ids_for_provider(
    messages: &mut [ChatMessage],
    target_is_anthropic: bool,
) -> usize {
    // Only Anthropic rejects these id shapes — no-op elsewhere avoids wasted
    // rewrite/logging work.
    if !target_is_anthropic {
        return 0;
    }
    let mut rewrites = 0usize;
    for msg in messages.iter_mut() {
        for part in msg.content.iter_mut() {
            match part {
                ContentPart::ToolCall(tc) => {
                    if let Some(new_id) = sanitize_call_id(&tc.call_id) {
                        tc.call_id = new_id;
                        rewrites += 1;
                    }
                }
                ContentPart::ToolResponse(tr) => {
                    if let Some(new_id) = sanitize_call_id(&tr.call_id) {
                        tr.call_id = new_id;
                        rewrites += 1;
                    }
                }
                _ => {}
            }
        }
    }
    rewrites
}

/// Anthropic replays proven native blocks; DeepSeek and Moonshot echo reasoning.
/// Other adapters retain their opaque state but omit the reasoning text field.
pub(super) fn normalize_replayed_reasoning(
    messages: Vec<ChatMessage>,
    provider: Option<crate::provider_keys::ProviderName>,
    model: &str,
) -> Vec<ChatMessage> {
    use crate::provider_keys::ProviderName;
    let messages: Vec<_> = messages
        .into_iter()
        .map(|message| crate::reasoning::prepare_replay(message, provider, model))
        .filter(|message| !message.content.parts().is_empty())
        .collect();
    if provider == Some(ProviderName::Anthropic) || provider == Some(ProviderName::Moonshot) {
        return messages;
    }
    if provider == Some(ProviderName::DeepSeek)
        || crate::config::model_wants_deepseek_reasoning_echo(model)
    {
        return messages
            .into_iter()
            .map(|msg| {
                if msg.role != ChatRole::Assistant || msg.content.contains_reasoning_content() {
                    return msg;
                }
                let mut parts = msg.content.into_parts();
                parts.push(ContentPart::ReasoningContent(String::new()));
                ChatMessage {
                    role: msg.role,
                    content: MessageContent::from_parts(parts),
                    options: msg.options,
                }
            })
            .collect();
    }
    messages
        .into_iter()
        .filter_map(|msg| {
            if !msg.content.contains_reasoning_content() {
                return Some(msg);
            }
            let parts: Vec<ContentPart> = msg
                .content
                .into_parts()
                .into_iter()
                .filter(|p| !p.is_reasoning_content())
                .collect();
            if parts.is_empty() {
                return None;
            }
            Some(ChatMessage {
                role: msg.role,
                content: MessageContent::from_parts(parts),
                options: msg.options,
            })
        })
        .collect()
}

/// Outcome counts of a `normalize_tool_rounds` pass, for logging.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ToolRoundRepairs {
    /// Real responses re-homed from a non-adjacent position to their tool_use.
    pub moved: usize,
    /// Synthetic error responses injected for tool_uses with no response.
    pub synthesized: usize,
    /// Extra responses dropped for a call_id that already had one.
    pub deduped: usize,
    /// Responses with no matching tool_use, reframed as user text.
    pub orphaned: usize,
}

impl ToolRoundRepairs {
    pub fn total(&self) -> usize {
        self.moved + self.synthesized + self.deduped + self.orphaned
    }
}

/// Rebuilds history so every assistant tool_use is immediately followed by
/// exactly one tool message holding one response per call_id. Responses are
/// pulled from anywhere later (rows interleaved mid-round by concurrent
/// writers land after the round), missing ones get a synthetic error,
/// duplicates are dropped, and responses whose tool_use no longer exists
/// (e.g. summarized away by compaction) become plain user text.
pub(super) fn normalize_tool_rounds(messages: &mut Vec<ChatMessage>) -> ToolRoundRepairs {
    use std::collections::HashMap;
    let mut repairs = ToolRoundRepairs::default();

    // Requester (assistant) indices per call_id, ascending. Ids are NOT
    // globally unique: Moonshot's `functions.<name>:<idx>` repeats across
    // rounds, so a response must bind to the nearest preceding requester —
    // FIFO claiming would let an earlier round with a persisted hole steal a
    // later round's real response and shift every subsequent same-id round.
    let mut requesters: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        if m.role != ChatRole::Assistant {
            continue;
        }
        for p in m.content.parts() {
            if let ContentPart::ToolCall(tc) = p {
                requesters.entry(tc.call_id.clone()).or_default().push(i);
            }
        }
    }

    // (call_id, requester index) -> (source message index, response).
    // A response binds only to a PRECEDING requester. A stray with none
    // (e.g. its round was summarized away and the id got reused later) must
    // not bind forward — it would shadow the later round's real response —
    // so it reframes as orphan text below. Tracked by (msg, part) index.
    let mut assigned: HashMap<(String, usize), (usize, ToolResponse)> = HashMap::new();
    let mut stray_orphans: std::collections::HashSet<(usize, usize)> = Default::default();
    for (i, m) in messages.iter().enumerate() {
        if m.role != ChatRole::Tool {
            continue;
        }
        for (pi, p) in m.content.parts().iter().enumerate() {
            if let ContentPart::ToolResponse(tr) = p {
                let Some(reqs) = requesters.get(&tr.call_id) else {
                    continue; // no requester anywhere: orphan, handled below
                };
                match reqs.iter().rev().find(|&&r| r < i).copied() {
                    Some(r) => match assigned.entry((tr.call_id.clone(), r)) {
                        std::collections::hash_map::Entry::Occupied(_) => repairs.deduped += 1,
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert((i, tr.clone()));
                        }
                    },
                    None => {
                        stray_orphans.insert((i, pi));
                    }
                }
            }
        }
    }

    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for (i, m) in messages.iter().enumerate() {
        match m.role {
            ChatRole::Assistant => {
                let tool_calls: Vec<ToolCall> = m
                    .content
                    .parts()
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::ToolCall(tc) => Some(tc.clone()),
                        _ => None,
                    })
                    .collect();
                out.push(m.clone());
                if tool_calls.is_empty() {
                    continue;
                }
                let mut responses = Vec::with_capacity(tool_calls.len());
                for tc in &tool_calls {
                    match assigned.remove(&(tc.call_id.clone(), i)) {
                        Some((src, tr)) => {
                            if src != i + 1 {
                                repairs.moved += 1;
                            }
                            responses.push(tr);
                        }
                        None => {
                            repairs.synthesized += 1;
                            responses.push(ToolResponse::new(
                                tc.call_id.clone(),
                                serde_json::json!({
                                    "error": format!(
                                        "Tool '{}' has no recorded result; its execution outcome is unknown. Inspect the current state before deciding whether to retry.",
                                        tc.fn_name
                                    )
                                })
                                .to_string(),
                            ));
                        }
                    }
                }
                out.push(build_tool_results_message(responses));
            }
            ChatRole::Tool => {
                // Matched responses were re-homed above; only orphans remain
                // (unknown ids, plus strays with no preceding requester).
                let orphans: Vec<String> = m
                    .content
                    .parts()
                    .iter()
                    .enumerate()
                    .filter_map(|(pi, p)| match p {
                        ContentPart::ToolResponse(tr)
                            if !requesters.contains_key(&tr.call_id)
                                || stray_orphans.contains(&(i, pi)) =>
                        {
                            Some(format!(
                                "[tool result from a summarized call: {}]",
                                tr.content
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                repairs.orphaned += orphans.len();
                if !orphans.is_empty() {
                    out.push(ChatMessage::user(orphans.join("\n")));
                }
            }
            _ => out.push(m.clone()),
        }
    }

    *messages = out;
    repairs
}

/// Synthetic user turn `ensure_trailing_user` appends to the outgoing request.
const CONTINUE_PROMPT: &str =
    "[The previous turn ended without a reply. Continue where you left off, or wrap up.]";

/// Anthropic 400s when the final message is assistant-role ("prefill") — a
/// mid-turn WholeReplace compaction leaves exactly [system, summary]. Appends
/// a synthetic continuation turn to the outgoing request only, never history.
pub(super) fn ensure_trailing_user(mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    if matches!(
        messages.last().map(|m| &m.role),
        Some(ChatRole::Assistant) | Some(ChatRole::System)
    ) {
        messages.push(ChatMessage::user(CONTINUE_PROMPT));
    }
    messages
}

/// True when a re-dispatched batch needs no LLM call: nothing new was
/// appended and the last message is a completed assistant answer (no pending
/// tool_use). A trailing user/tool row means the turn died unanswered.
pub(super) fn batch_already_answered(messages: &[ChatMessage]) -> bool {
    let Some(last) = messages.last() else {
        return false;
    };
    last.role == ChatRole::Assistant
        && !last
            .content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::ToolCall(_)))
}

/// Assistant turn to persist when a silent-merge interrupt (priority message)
/// caught partial output mid-stream — keeps user/assistant alternation for
/// the merged turn instead of a framing notice. Returns `None` when there's
/// nothing to save or the cause isn't silent-merge (caller writes the framing
/// notice). Reasoning-only partials still save (empty text). Pure, so
/// unit-testable without a live LLM stream.
pub(super) fn partial_turn_to_save(
    cause: InterruptCause,
    full_text: &str,
    full_reasoning: &str,
) -> Option<ChatMessage> {
    if !cause.is_silent_merge() || (full_text.is_empty() && full_reasoning.is_empty()) {
        return None;
    }
    let reasoning = (!full_reasoning.is_empty()).then(|| full_reasoning.to_string());
    Some(build_assistant_message_with_tools_and_reasoning(
        full_text,
        Vec::new(),
        reasoning,
    ))
}

/// Merges adjacent user-role messages (concatenating content parts). A
/// silent-merge interrupt (`InterruptCause::is_silent_merge`) lands as a user
/// turn right after the prior one; left alone, some providers 400 on
/// consecutive user roles and others silently merge — this makes it explicit
/// and provider-agnostic. `assistant(tool_use)→tool(results)→user` chains are
/// untouched (tool turns are `ChatRole::Tool`). Returns the merge count.
pub(super) fn coalesce_consecutive_user_messages(messages: &mut Vec<ChatMessage>) -> usize {
    use genai::chat::MessageContent;
    let mut merges = 0;
    let mut i = 0;
    while i + 1 < messages.len() {
        if messages[i].role == ChatRole::User && messages[i + 1].role == ChatRole::User {
            let next = messages.remove(i + 1);
            let mut parts: Vec<ContentPart> = messages[i].content.parts().to_vec();
            parts.extend(next.content.parts().iter().cloned());
            messages[i].content = MessageContent::from_parts(parts);
            merges += 1;
            // Don't advance `i`: a third consecutive user turn folds in too.
        } else {
            i += 1;
        }
    }
    merges
}

/// Case-insensitive substring match against tool-arg object keys; a match
/// replaces the value with `[REDACTED]` when formatted for `tracing::debug!`
/// (non-matching long values still truncate at 80 chars). Covers credential
/// key names across the tool surface; substring match catches case variants
/// like `apiKey`, `BearerToken`, `OAuthSecret`.
const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "bearer",
    "api_key",
    "apikey",
    "authorization",
    "credential",
];

fn key_is_sensitive(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Redacts tool argument values for safe logging. Any object key matching a
/// sensitive substring (`SENSITIVE_KEY_SUBSTRINGS`) has its value fully
/// replaced with `[REDACTED]` (even a short token can identify a credential);
/// other values over 80 chars are head-truncated with a `(N chars)` suffix.
/// Non-object args just get length-truncated.
pub(super) fn redact_tool_args(args: &serde_json::Value) -> String {
    const MAX_VALUE_LEN: usize = 80;

    match args {
        serde_json::Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    if key_is_sensitive(k) {
                        return format!("{}: [REDACTED]", k);
                    }
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if s.len() > MAX_VALUE_LEN {
                        let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                        format!("{}: \"{}...\"({} chars)", k, &s[..boundary], s.len())
                    } else {
                        format!("{}: {}", k, v)
                    }
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        other => {
            let s = other.to_string();
            if s.len() > MAX_VALUE_LEN {
                let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                format!("{}...({} chars)", &s[..boundary], s.len())
            } else {
                s
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context;
    use crate::provider_keys::ProviderName;
    use genai::chat::{CacheControl, MessageContent};

    #[test]
    fn off_plus_moonshot_sends_thinking_disabled_body() {
        let opts = provider_chat_options("off", Some(ProviderName::Moonshot), true, "kimi-k2.6");
        assert_eq!(
            opts.extra_body,
            Some(serde_json::json!({"thinking": {"type": "disabled"}})),
            "Moonshot models think by default; explicit off must send the disable dialect"
        );
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn off_disables_reasoning_only_for_openrouter_openai_wire_models() {
        let router = Some("https://openrouter.ai/api/v1/");
        let glm = "openai::z-ai/glm-5.3-flash";
        let shaped = |effort: &str, model: &str, endpoint: Option<&str>| {
            let base = provider_chat_options(effort, Some(ProviderName::OpenAI), true, model);
            with_openrouter_reasoning_off(base, effort, model, endpoint).extra_body
        };
        assert_eq!(
            shaped("off", glm, router),
            Some(serde_json::json!({"reasoning": {"effort": "none"}}))
        );
        assert_eq!(shaped("high", glm, router), None);
        for endpoint in [
            None,
            Some("https://api.openai.com/v1/"),
            Some("https://api.together.xyz/v1/"),
            Some("https://openrouter.ai.evil.example/v1/"),
        ] {
            assert_eq!(shaped("off", "gpt-4o", endpoint), None, "{endpoint:?}");
            assert_eq!(shaped("off", glm, endpoint), None, "{endpoint:?}");
        }
        assert_eq!(shaped("off", "openai_resp::gpt-5", router), None);
    }

    #[test]
    fn off_plus_moonshot_without_disable_support_sends_nothing() {
        // kimi-k2.7-code forces thinking on (400s on `disabled`). `off` must
        // become a best-effort no-op for it, not an error-triggering body.
        let opts =
            provider_chat_options("off", Some(ProviderName::Moonshot), false, "kimi-k2.7-code");
        assert!(opts.extra_body.is_none());
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn off_on_other_providers_leaves_options_unset() {
        // genai sends reasoning_effort for ANY model when set, and OpenAI
        // rejects it on non-reasoning models - so off stays "unset" outside
        // Moonshot rather than sending an explicit "none".
        for provider in [
            Some(ProviderName::OpenAI),
            Some(ProviderName::Anthropic),
            None,
        ] {
            let opts = provider_chat_options("off", provider, true, "claude-opus-4-8");
            assert!(opts.extra_body.is_none());
            assert!(opts.reasoning_effort.is_none());
        }
    }

    #[test]
    fn normalize_replayed_reasoning_echo_set_is_exactly_moonshot_and_deepseek() {
        // Cerebras-style providers 400 (`wrong_api_format`) on the echo;
        // Moonshot and DeepSeek 400 without it. Sweeps ProviderName::all()
        // so widening or narrowing of the exempt set fails here.
        let exempt = [ProviderName::Moonshot, ProviderName::DeepSeek];
        for provider in ProviderName::all().iter().map(|p| Some(*p)).chain([None]) {
            let msgs = vec![
                ChatMessage::user("hi"),
                build_assistant_message_with_tools_and_reasoning(
                    "hello",
                    Vec::new(),
                    Some("thinking...".to_string()),
                ),
            ];
            let out = normalize_replayed_reasoning(msgs, provider, "gpt-4o");
            let expect_echo = provider.is_some_and(|p| exempt.contains(&p));
            assert_eq!(out.len(), 2);
            assert_eq!(
                out[1].content.contains_reasoning_content(),
                expect_echo,
                "echo mismatch for {provider:?}"
            );
            assert_eq!(out[1].content.first_text(), Some("hello"));
        }
    }

    #[test]
    fn normalize_replayed_reasoning_injects_empty_part_on_bare_assistant_for_deepseek() {
        // DeepSeek thinking mode 400s on ANY assistant message missing
        // reasoning_content once tools are present — compaction summaries and
        // turns inherited from a non-reasoning model arrive bare.
        let msgs = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant("summary of earlier turns"),
            truncation_notice(),
        ];
        let out = normalize_replayed_reasoning(msgs, Some(ProviderName::DeepSeek), "gpt-4o");
        assert_eq!(out.len(), 3);
        assert!(
            !out[0].content.contains_reasoning_content(),
            "user untouched"
        );
        assert!(out[1].content.contains_reasoning_content());
        assert!(out[1]
            .content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::ReasoningContent(r) if r.is_empty())));
        assert_eq!(
            out[1].content.first_text(),
            Some("summary of earlier turns")
        );
        assert!(
            !out[2].content.contains_reasoning_content(),
            "system role untouched"
        );
    }

    #[test]
    fn normalize_replayed_reasoning_does_not_inject_for_moonshot() {
        // Moonshot only wants its own reasoning echoed; bare turns stay bare.
        let msgs = vec![ChatMessage::assistant("no reasoning here")];
        let out = normalize_replayed_reasoning(msgs, Some(ProviderName::Moonshot), "gpt-4o");
        assert!(!out[0].content.contains_reasoning_content());
    }

    #[test]
    fn normalize_replayed_reasoning_treats_gateway_deepseek_as_deepseek() {
        // DeepSeek via an OpenAI-wire gateway (OpenRouter-style slug)
        // resolves provider OpenAI but still needs the DeepSeek contract:
        // echo kept and bare assistant messages gain the empty part.
        for model in [
            "openai::deepseek/deepseek-v4-pro",
            "openai::deepseek-chat",
            "openai::DeepSeek-V3",
        ] {
            let msgs = vec![
                build_assistant_message_with_tools_and_reasoning(
                    "hello",
                    Vec::new(),
                    Some("thinking...".to_string()),
                ),
                ChatMessage::assistant("bare summary"),
            ];
            let out = normalize_replayed_reasoning(msgs, Some(ProviderName::OpenAI), model);
            assert!(
                out[0].content.contains_reasoning_content(),
                "echo kept for {model}"
            );
            assert!(
                out[1].content.contains_reasoning_content(),
                "injection for {model}"
            );
        }
    }

    #[test]
    fn normalize_replayed_reasoning_still_strips_for_deepseek_distills() {
        // Distill hosts (Cerebras) 400 ON the echo — the contract
        // detection must not catch them.
        let msgs = vec![build_assistant_message_with_tools_and_reasoning(
            "hello",
            Vec::new(),
            Some("thinking...".to_string()),
        )];
        let out = normalize_replayed_reasoning(
            msgs,
            Some(ProviderName::OpenAI),
            "openai::deepseek-r1-distill-llama-70b",
        );
        assert!(!out[0].content.contains_reasoning_content());
    }

    #[test]
    fn normalize_replayed_reasoning_keeps_existing_reasoning_intact_for_deepseek() {
        // Replayed reasoning must pass through unmodified — no second part.
        let msgs = vec![build_assistant_message_with_tools_and_reasoning(
            "hello",
            Vec::new(),
            Some("thinking...".to_string()),
        )];
        let out = normalize_replayed_reasoning(msgs, Some(ProviderName::DeepSeek), "gpt-4o");
        let reasoning: Vec<&str> = out[0]
            .content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ReasoningContent(r) => Some(r.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, vec!["thinking..."]);
    }

    #[test]
    fn normalize_replayed_reasoning_drops_reasoning_only_message() {
        let msgs = vec![
            build_assistant_message_with_tools_and_reasoning(
                "",
                Vec::new(),
                Some("only thinking".to_string()),
            ),
            ChatMessage::user("next"),
        ];
        let out = normalize_replayed_reasoning(msgs, None, "gpt-4o");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, ChatRole::User);
    }

    #[test]
    fn normalize_replayed_reasoning_preserves_tool_calls() {
        let msgs = vec![build_assistant_message_with_tools_and_reasoning(
            "",
            vec![ToolCall {
                call_id: "call_1".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }],
            Some("thinking".to_string()),
        )];
        let out = normalize_replayed_reasoning(msgs, None, "gpt-4o");
        assert_eq!(out.len(), 1);
        assert!(!out[0].content.contains_reasoning_content());
        assert_eq!(out[0].content.tool_calls().len(), 1);
    }

    #[test]
    fn normalize_replayed_reasoning_removes_all_parts_and_keeps_order() {
        let mut msg = build_assistant_message_with_tools_and_reasoning(
            "hello",
            vec![ToolCall {
                call_id: "call_1".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }],
            Some("first thought".to_string()),
        );
        msg.content
            .push(ContentPart::ReasoningContent("second thought".to_string()));
        let out = normalize_replayed_reasoning(vec![msg], None, "gpt-4o");
        assert!(!out[0].content.contains_reasoning_content());
        let parts = out[0].content.parts();
        assert_eq!(parts.len(), 2);
        assert!(matches!(&parts[0], ContentPart::Text(t) if t == "hello"));
        assert!(matches!(&parts[1], ContentPart::ToolCall(tc) if tc.call_id == "call_1"));
    }

    #[test]
    fn effort_keyword_is_provider_agnostic() {
        let opts = provider_chat_options("high", Some(ProviderName::Moonshot), true, "kimi-k2.6");
        assert!(matches!(
            opts.reasoning_effort,
            Some(genai::chat::ReasoningEffort::High)
        ));
        assert!(opts.extra_body.is_none());
    }

    #[test]
    fn xhigh_and_max_are_retained_only_for_extended_effort_adapters() {
        use genai::chat::ReasoningEffort;

        for (effort, expected) in [
            ("xhigh", ReasoningEffort::XHigh),
            ("max", ReasoningEffort::Max),
        ] {
            let codex = provider_chat_options(
                effort,
                Some(ProviderName::OpenAI),
                false,
                "openai_resp::gpt-5.5",
            );
            assert_eq!(
                codex
                    .reasoning_effort
                    .as_ref()
                    .map(ReasoningEffort::variant_name),
                Some(expected.variant_name()),
                "Codex must retain {effort}"
            );

            for model in ["kimi-k3", "openai::kimi-k3"] {
                let kimi = provider_chat_options(effort, Some(ProviderName::Moonshot), true, model);
                assert!(
                    matches!(kimi.reasoning_effort, Some(ReasoningEffort::High)),
                    "{effort} must clamp to high for {model}"
                );
            }
        }

        let opus = provider_chat_options("xhigh", None, false, "claude-opus-4-8");
        assert!(matches!(
            opus.reasoning_effort,
            Some(ReasoningEffort::XHigh)
        ));
        let fable = provider_chat_options("max", None, false, "claude-fable-5");
        assert_eq!(
            fable.extra_body.as_ref().unwrap()["output_config"]["effort"],
            "max"
        );
        assert!(fable.reasoning_effort.is_none());
    }

    #[tokio::test]
    async fn codex_wire_request_carries_extended_reasoning_effort() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_1",
                "status": "completed",
                "model": "gpt-5.5",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "ok"}],
                }],
            })))
            .mount(&server)
            .await;

        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        let model = "openai_resp::gpt-5.5";

        for effort in ["xhigh", "max"] {
            let opts = provider_chat_options(effort, Some(ProviderName::OpenAI), false, model);
            client
                .exec_chat(
                    model,
                    genai::chat::ChatRequest::from_user("hi"),
                    Some(&opts),
                )
                .await
                .expect("mock Codex request should succeed");
        }

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        for (request, effort) in received.iter().zip(["xhigh", "max"]) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["model"], "gpt-5.5");
            assert_eq!(body["reasoning"]["effort"], effort);
            assert_eq!(body["reasoning"]["summary"], "detailed");
        }
    }

    #[test]
    fn unset_effort_is_not_off() {
        // "" means never-configured, not "disable" - no dialect fires.
        let opts = provider_chat_options("", Some(ProviderName::Moonshot), true, "kimi-k2.6");
        assert!(opts.extra_body.is_none());
        assert!(opts.reasoning_effort.is_none());
    }

    fn fallback_beta_headers_json(opts: &ChatOptions) -> Option<serde_json::Value> {
        opts.extra_headers
            .as_ref()
            .map(|h| serde_json::to_value(h).unwrap())
    }

    #[test]
    fn fable_sends_adaptive_body_not_enabled_budget() {
        // The shim must send adaptive + output_config.effort and never set
        // reasoning_effort (genai would derive a conflicting body). Classifier
        // models also opt into the server-side refusal fallback: body param +
        // the beta header on the same request (the param 400s headerless).
        let opts = provider_chat_options("high", None, false, "claude-fable-5");
        assert_eq!(
            opts.extra_body,
            Some(serde_json::json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "high"},
                "fallbacks": [{"model": "claude-opus-4-8"}],
            }))
        );
        assert_eq!(
            fallback_beta_headers_json(&opts),
            Some(serde_json::json!({"anthropic-beta": "server-side-fallback-2026-06-01"}))
        );
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn opus_5_shimmed_with_refusal_fallback() {
        // Opus 5 needs the shim (genai's opus regex misses the bare id) and
        // carries refusal classifiers, so it gets fallbacks + header too.
        let opts = provider_chat_options("high", None, false, "claude-opus-5");
        assert_eq!(
            opts.extra_body,
            Some(serde_json::json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "high"},
                "fallbacks": [{"model": "claude-opus-4-8"}],
            }))
        );
        assert_eq!(
            fallback_beta_headers_json(&opts),
            Some(serde_json::json!({"anthropic-beta": "server-side-fallback-2026-06-01"}))
        );
        assert!(opts.reasoning_effort.is_none());
    }

    #[tokio::test]
    async fn anthropic_wire_request_carries_fallbacks_and_beta_header() {
        // Wire-level lock: ChatOptions assertions alone can't prove genai
        // actually forwards extra_body and extra_headers onto the request.
        // Point a real genai client at a mock server and assert on the wire.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_1", "type": "message", "role": "assistant",
                "model": "claude-fable-5",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1},
            })))
            .mount(&server)
            .await;

        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");

        let opts = provider_chat_options("high", None, false, "claude-fable-5");
        let req = genai::chat::ChatRequest::new(vec![ChatMessage::user("hi")]);
        client
            .exec_chat("claude-fable-5", req, Some(&opts))
            .await
            .expect("mock chat should succeed");

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let r = &received[0];
        let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            body["fallbacks"],
            serde_json::json!([{"model": "claude-opus-4-8"}]),
            "fallbacks must reach the wire, got body: {body}"
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(
            r.headers
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok()),
            Some("server-side-fallback-2026-06-01"),
            "beta header must ride the same request as the fallbacks param"
        );
    }

    #[test]
    fn sonnet_5_shimmed_but_sonnet_4_6_and_opus_4_8_are_not() {
        // sonnet-5 shims (explicit display/effort); sonnet-4-6 and opus-4-8
        // stay on the normal reasoning_effort path, no extra_body. sonnet-5
        // has no refusal classifier → no fallbacks key, no beta header.
        let s5 = provider_chat_options("medium", None, false, "claude-sonnet-5");
        assert_eq!(
            s5.extra_body,
            Some(serde_json::json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "medium"},
            }))
        );
        assert!(
            s5.extra_headers.is_none(),
            "no beta header without the param"
        );
        for m in ["claude-sonnet-4-6", "claude-opus-4-8"] {
            let opts = provider_chat_options("high", None, false, m);
            assert!(opts.extra_body.is_none(), "{m} must not be shimmed");
            assert!(matches!(
                opts.reasoning_effort,
                Some(genai::chat::ReasoningEffort::High)
            ));
        }
    }

    #[test]
    fn fable_off_keeps_adaptive_without_effort() {
        // Always-on models can't disable thinking; "off" just omits the effort
        // knob, leaving adaptive thinking with the model's own default.
        let opts = provider_chat_options("off", None, false, "claude-fable-5");
        assert_eq!(
            opts.extra_body,
            Some(serde_json::json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "fallbacks": [{"model": "claude-opus-4-8"}],
            }))
        );
        assert!(opts.extra_headers.is_some(), "beta header rides the param");
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn refusal_stop_detected_by_raw_string_only() {
        use genai::chat::StopReason;
        // StopReason's PartialEq compares discriminant only, so Other("refusal")
        // must be matched by raw string — any other Other(...) is not a refusal.
        assert!(is_refusal_stop(Some(&StopReason::Other("refusal".into()))));
        assert!(!is_refusal_stop(Some(&StopReason::Other("failed".into()))));
        assert!(!is_refusal_stop(Some(&StopReason::Completed(
            "end_turn".into()
        ))));
        assert!(!is_refusal_stop(Some(&StopReason::ContentFilter(
            "content_filter".into()
        ))));
        assert!(!is_refusal_stop(None));
    }

    #[test]
    fn cut_off_tool_arguments_become_an_empty_object() {
        let whole = ToolCall {
            call_id: "whole".into(),
            fn_name: "bash".into(),
            fn_arguments: serde_json::json!({"command": "ls"}),
            thought_signatures: None,
        };
        let cut = ToolCall {
            call_id: "cut".into(),
            fn_name: "write_file".into(),
            fn_arguments: serde_json::json!("{\"path\":\"a\",\"content\":\"hal"),
            thought_signatures: None,
        };
        let mut calls = vec![whole.clone(), cut.clone()];
        let mut msg = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ToolCall(whole),
            ContentPart::ToolCall(cut),
        ]));
        let ids = stub_cut_off_tool_calls(&mut msg, &mut calls);
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec!["cut".to_string()]);
        assert_eq!(calls[1].fn_arguments, serde_json::json!({}));
        assert_eq!(calls[0].fn_arguments, serde_json::json!({"command": "ls"}));
        let stored: Vec<_> = msg.content.tool_calls().into_iter().cloned().collect();
        assert_eq!(stored[1].fn_arguments, serde_json::json!({}));
    }

    #[test]
    fn truncation_notice_is_a_user_row_not_the_models_voice() {
        let notice = truncation_notice();
        assert_eq!(notice.role, genai::chat::ChatRole::User);
        let text: String = notice
            .content
            .parts()
            .iter()
            .filter_map(|p| p.as_text())
            .collect();
        assert!(text.contains("cut off"), "notice must say what happened");
    }

    #[test]
    fn truncated_stop_matches_only_the_token_ceiling() {
        use genai::chat::StopReason;
        for raw in ["max_tokens", "MAX_TOKENS", "length"] {
            assert!(
                is_truncated_stop(Some(&StopReason::from(raw.to_string()))),
                "`{raw}` is a provider spelling of the output ceiling"
            );
        }
        assert!(!is_truncated_stop(Some(&StopReason::Completed(
            "end_turn".into()
        ))));
        assert!(!is_truncated_stop(Some(&StopReason::ToolCall(
            "tool_use".into()
        ))));
        assert!(!is_truncated_stop(None));
    }

    fn user_text(msg: &ChatMessage) -> String {
        msg.content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    fn assistant_with_calls(ids: &[&str]) -> ChatMessage {
        ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(
                ids.iter()
                    .map(|id| ToolCall {
                        call_id: id.to_string(),
                        fn_name: "bash".to_string(),
                        fn_arguments: serde_json::json!({}),
                        thought_signatures: None,
                    })
                    .collect(),
            ),
            options: None,
        }
    }

    fn tool_msg(pairs: &[(&str, &str)]) -> ChatMessage {
        build_tool_results_message(
            pairs
                .iter()
                .map(|(id, body)| ToolResponse::new(id.to_string(), body.to_string()))
                .collect(),
        )
    }

    fn response_ids(msg: &ChatMessage) -> Vec<String> {
        msg.content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolResponse(tr) => Some(tr.call_id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn normalize_rehomes_interleaved_round_without_synthetics() {
        // The production bug: a concurrent writer (sysprompt/rename/skill
        // notice) lands between the tool_use row and its results row. The old
        // adjacency-only repair injected synthetics while the real results
        // sat two rows later → duplicate tool_result ids → Anthropic 400.
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("do it"),
            assistant_with_calls(&["call_1"]),
            ChatMessage::user("[notice] system prompt changed"),
            tool_msg(&[("call_1", "real result")]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.moved, 1);
        assert_eq!(r.synthesized, 0, "real result exists — no synthetic");
        assert_eq!(r.deduped, 0);
        assert_eq!(r.orphaned, 0);
        // Round is adjacent again; the notice lands after it.
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[2].role, ChatRole::Assistant);
        assert_eq!(msgs[3].role, ChatRole::Tool);
        assert_eq!(response_ids(&msgs[3]), vec!["call_1"]);
        assert!(matches!(
            msgs[3].content.parts().first(),
            Some(ContentPart::ToolResponse(tr)) if tr.content == "real result"
        ));
        assert_eq!(msgs[4].role, ChatRole::User);
        // Exactly one response for the id across the whole prompt.
        let total: usize = msgs.iter().map(|m| response_ids(m).len()).sum();
        assert_eq!(total, 1, "duplicate tool_result would 400");
    }

    #[test]
    fn normalize_rescues_a_tool_round_split_by_force_truncation() {
        // Force-truncation drops a raw row prefix to fit the window, so it can
        // cut between a tool_use and its results — the surviving orphan would
        // 400 the very turn the truncation exists to make servable.
        let full = [
            ChatMessage::user("go"),
            assistant_with_calls(&["call_1"]),
            tool_msg(&[("call_1", "the result body")]),
            ChatMessage::user("next"),
        ];
        let mut msgs = full[2..].to_vec();

        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.orphaned, 1, "the widowed response must be reframed");
        assert!(
            msgs.iter().all(|m| m.role != ChatRole::Tool),
            "a tool message with no preceding tool_use is a 400"
        );
        // Reframed, not dropped: the work it recorded is still context.
        assert!(
            msgs.iter().any(|m| m.role == ChatRole::User
                && format!("{:?}", m.content).contains("the result body")),
            "orphan content must survive as user text: {msgs:?}"
        );
    }

    #[test]
    fn normalize_synthesizes_only_truly_missing_results() {
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["call_lost"]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.synthesized, 1);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2].role, ChatRole::Tool);
        assert!(matches!(
            msgs[2].content.parts().first(),
            Some(ContentPart::ToolResponse(tr))
                if tr.call_id == "call_lost"
                    && tr.content.contains("execution outcome is unknown")
                    && tr.content.contains("Inspect the current state")
                    && !tr.content.contains("You may retry")
        ));
    }

    #[test]
    fn normalize_dedupes_duplicate_results_keeping_first() {
        let mut msgs = vec![
            assistant_with_calls(&["call_1"]),
            tool_msg(&[("call_1", "first")]),
            tool_msg(&[("call_1", "second copy")]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.deduped, 1);
        assert_eq!(r.synthesized, 0);
        let all: Vec<String> = msgs.iter().flat_map(response_ids).collect();
        assert_eq!(all, vec!["call_1"], "one response must survive");
        assert!(matches!(
            msgs[1].content.parts().first(),
            Some(ContentPart::ToolResponse(tr)) if tr.content == "first"
        ));
    }

    #[test]
    fn normalize_reframes_orphan_result_as_user_text() {
        // A compaction split that summarized away the tool_use leaves a
        // response the API rejects; keep its content as plain user text.
        let mut msgs = vec![
            ChatMessage::user("hi"),
            tool_msg(&[("call_gone", "stdout: 42")]),
            ChatMessage::assistant("later"),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.orphaned, 1);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, ChatRole::User);
        assert!(matches!(
            msgs[1].content.parts().first(),
            Some(ContentPart::Text(t))
                if t.contains("summarized call") && t.contains("stdout: 42")
        ));
        let total: usize = msgs.iter().map(|m| response_ids(m).len()).sum();
        assert_eq!(total, 0, "orphan ToolResponse must not reach the API");
    }

    #[test]
    fn normalize_is_noop_on_clean_history() {
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            assistant_with_calls(&["call_1"]),
            tool_msg(&[("call_1", "ok")]),
            ChatMessage::assistant("done"),
        ];
        let before = serde_json::to_string(&msgs).unwrap();
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r, ToolRoundRepairs::default());
        assert_eq!(serde_json::to_string(&msgs).unwrap(), before);
    }

    #[test]
    fn normalize_merges_split_response_messages_in_call_order() {
        // In-memory rounds carry one Tool message per response; the round
        // must collapse to a single message ordered by the tool_call list.
        let mut msgs = vec![
            assistant_with_calls(&["call_a", "call_b"]),
            tool_msg(&[("call_b", "rb")]),
            tool_msg(&[("call_a", "ra")]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.synthesized, 0);
        assert_eq!(msgs.len(), 2);
        assert_eq!(response_ids(&msgs[1]), vec!["call_a", "call_b"]);
    }

    #[test]
    fn normalize_binds_repeated_ids_to_nearest_preceding_round() {
        // Moonshot-shaped ids repeat across rounds (`functions.bash:0` every
        // turn). Round 1 has a persisted hole (crash between assistant-row
        // and results-row); FIFO claiming would hand round 1 the response
        // that belongs to round 2. Round 2 must keep its own result.
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["functions.bash:0"]), // round 1: hole
            ChatMessage::assistant("intermediate"),
            assistant_with_calls(&["functions.bash:0"]), // round 2
            tool_msg(&[("functions.bash:0", "round 2 result")]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.synthesized, 1, "only round 1's hole synthesizes");
        assert_eq!(r.deduped, 0);
        // Layout: user, A1, tool(synth), intermediate, A2, tool(real).
        assert_eq!(msgs.len(), 6);
        assert!(matches!(
            msgs[2].content.parts().first(),
            Some(ContentPart::ToolResponse(tr)) if tr.content.contains("execution outcome is unknown")
        ));
        assert!(
            matches!(
                msgs[5].content.parts().first(),
                Some(ContentPart::ToolResponse(tr)) if tr.content == "round 2 result"
            ),
            "round 2 keeps its own real result"
        );
    }

    #[test]
    fn normalize_reframes_leading_stray_instead_of_forward_binding() {
        // A stray response whose round was summarized away, with its id
        // reused by a later round (Moonshot indices reset every turn), must
        // NOT bind forward — that would shadow the round's real result.
        let mut msgs = vec![
            tool_msg(&[("functions.bash:0", "stale result")]),
            ChatMessage::user("go again"),
            assistant_with_calls(&["functions.bash:0"]),
            tool_msg(&[("functions.bash:0", "real fresh result")]),
        ];
        let r = normalize_tool_rounds(&mut msgs);
        assert_eq!(r.orphaned, 1, "stray reframes as orphan text");
        assert_eq!(r.deduped, 0, "real result must not be dropped as dup");
        assert_eq!(r.synthesized, 0);
        assert_eq!(msgs.len(), 4);
        assert!(matches!(
            msgs[0].content.parts().first(),
            Some(ContentPart::Text(t)) if t.contains("stale result")
        ));
        assert!(
            matches!(
                msgs[3].content.parts().first(),
                Some(ContentPart::ToolResponse(tr)) if tr.content == "real fresh result"
            ),
            "the round keeps its own real result"
        );
    }

    #[test]
    fn normalize_preserves_assistant_message_verbatim() {
        // The rebuild clones assistant rows wholesale: text + tool_calls +
        // reasoning + options (cache markers) must survive byte-identical.
        let mut assistant = build_assistant_message_with_tools_and_reasoning(
            "some text",
            vec![ToolCall {
                call_id: "call_1".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }],
            Some("thinking...".to_string()),
        );
        assistant.options = Some(CacheControl::Ephemeral.into());
        let before = serde_json::to_string(&assistant).unwrap();

        let mut msgs = vec![
            assistant,
            ChatMessage::user("interleaved"),
            tool_msg(&[("call_1", "ok")]),
        ];
        normalize_tool_rounds(&mut msgs);
        assert_eq!(serde_json::to_string(&msgs[0]).unwrap(), before);
    }

    #[test]
    fn ensure_trailing_user_covers_assistant_and_system_tails() {
        // Assistant tail = the prefill 400 (e.g. [system, summary] after a
        // WholeReplace mid-turn compaction).
        let out = ensure_trailing_user(vec![
            ChatMessage::system("sys"),
            ChatMessage::assistant("[COMPACTED HISTORY] summary"),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].role, ChatRole::User);

        let sys_only = ensure_trailing_user(vec![ChatMessage::system("sys")]);
        assert_eq!(sys_only.len(), 2);
        assert_eq!(sys_only[1].role, ChatRole::User);
    }

    #[test]
    fn ensure_trailing_user_leaves_valid_tails_untouched() {
        let user_tail = vec![ChatMessage::system("s"), ChatMessage::user("q")];
        assert_eq!(ensure_trailing_user(user_tail.clone()).len(), 2);

        let tool_tail = vec![
            ChatMessage::system("s"),
            assistant_with_calls(&["c1"]),
            tool_msg(&[("c1", "ok")]),
        ];
        assert_eq!(ensure_trailing_user(tool_tail).len(), 3);

        assert!(ensure_trailing_user(Vec::new()).is_empty());
    }

    #[test]
    fn batch_already_answered_only_for_completed_assistant_tail() {
        // Answered: trailing assistant with no pending tool_use → skip LLM.
        let answered = vec![
            ChatMessage::system("s"),
            ChatMessage::user("q"),
            ChatMessage::assistant("full answer"),
        ];
        assert!(batch_already_answered(&answered));

        // Pending tool round → the turn died mid-way, must continue.
        let pending = vec![
            ChatMessage::system("s"),
            ChatMessage::user("q"),
            assistant_with_calls(&["c1"]),
        ];
        assert!(!batch_already_answered(&pending));

        // Unanswered user tail → must run the LLM.
        let unanswered = vec![ChatMessage::system("s"), ChatMessage::user("q")];
        assert!(!batch_already_answered(&unanswered));

        // Tool-results tail → mid-round, must continue.
        let tool_tail = vec![
            ChatMessage::system("s"),
            assistant_with_calls(&["c1"]),
            tool_msg(&[("c1", "ok")]),
        ];
        assert!(!batch_already_answered(&tool_tail));

        assert!(!batch_already_answered(&[]));
    }

    #[test]
    fn coalesce_merges_adjacent_user_turns() {
        // A priority message lands as a user turn right after the previous user
        // turn (agent produced no output before the interrupt). Merge them.
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("first"),
            ChatMessage::user("priority"),
            ChatMessage::assistant("answer"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, ChatRole::User);
        assert_eq!(user_text(&msgs[1]), "first|priority");
        assert_eq!(msgs[2].role, ChatRole::Assistant);
    }

    #[test]
    fn coalesce_folds_three_then_is_noop_when_alternating() {
        let mut three = vec![
            ChatMessage::user("a"),
            ChatMessage::user("b"),
            ChatMessage::user("c"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut three), 2);
        assert_eq!(three.len(), 1);
        assert_eq!(user_text(&three[0]), "a|b|c");

        // An assistant turn between users (the common case: partial answer was
        // saved) leaves the history untouched.
        let mut alt = vec![
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
            ChatMessage::user("u2"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut alt), 0);
        assert_eq!(alt.len(), 3);
    }

    #[test]
    fn coalesce_leaves_tool_result_turns_alone() {
        // assistant(tool_use) → tool(results) → user must not collapse: the
        // tool turn is role=Tool, so the trailing user turn stands on its own.
        let mut msgs = vec![
            ChatMessage::assistant("calling"),
            ChatMessage::from(ToolResponse::new("call_1", "result")),
            ChatMessage::user("next"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 0);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, ChatRole::Tool);
    }

    #[test]
    fn coalesce_matches_db_roundtripped_user_messages() {
        // History round-trips ChatMessage via serde (db::get_history_messages).
        // Coalesce only fires on ChatRole::User, so a role that didn't survive
        // the round-trip would silently no-op and reintroduce the bug.
        let roundtrip = |s: &str| -> ChatMessage {
            let json = serde_json::to_string(&ChatMessage::user(s)).unwrap();
            serde_json::from_str(&json).unwrap()
        };
        let m = roundtrip("From alice:\nmsg M");
        let p = roundtrip("From alice:\nmsg P");
        assert_eq!(m.role, ChatRole::User);
        assert_eq!(p.role, ChatRole::User);
        let mut msgs = vec![ChatMessage::system("sys"), m, p];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
        assert_eq!(msgs.len(), 2);
        assert_eq!(user_text(&msgs[1]), "From alice:\nmsg M|From alice:\nmsg P");
    }

    #[test]
    fn partial_turn_to_save_decision() {
        use crate::interrupt::InterruptCause::*;

        // Silent merge with streamed text → save it as an assistant turn.
        let saved = partial_turn_to_save(PriorityMessage, "partial answer", "")
            .expect("priority + text must save");
        assert_eq!(saved.role, ChatRole::Assistant);
        assert!(saved
            .content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::Text(t) if t == "partial answer")));

        // Reasoning-only partial still saves (thinking attached, empty text).
        assert!(partial_turn_to_save(PriorityMessage, "", "thinking...").is_some());

        // Nothing streamed yet → nothing to save (coalesce handles alternation).
        assert!(partial_turn_to_save(PriorityMessage, "", "").is_none());

        // Non-silent causes never save here — the framing-notice path owns them.
        assert!(partial_turn_to_save(OperatorStop, "partial", "").is_none());
        assert!(partial_turn_to_save(Terminated, "partial", "").is_none());
    }

    #[test]
    fn cap_tool_response_passes_short_content_through_untouched() {
        let small = serde_json::json!({"results": ["a", "b", "c"]}).to_string();
        let out = cap_tool_response(small.clone(), "web_search");
        assert_eq!(out, small);
    }

    fn send_msg_args(to: &str) -> serde_json::Value {
        serde_json::json!({ "to_agent": to, "payload": "hi" })
    }

    #[test]
    fn dup_cap_allows_calls_under_limit() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_blocks_fourth_call_to_same_target() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &args, 3);
        }
        let err = check_send_message_dup_cap(&mut c, "send_message", &args, 3)
            .expect("fourth call must be blocked");
        assert!(err.contains("alice"), "error must name the target: {err}");
        assert!(err.contains("cap: 3"), "error must name the cap: {err}");
        assert!(
            err.contains("End your turn"),
            "error must give corrective action: {err}"
        );
        // Counter must NOT increment past the cap.
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_per_target() {
        let mut c = HashMap::new();
        let alice = send_msg_args("alice");
        let bob = send_msg_args("bob");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3);
        }
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3).is_some(),
            "alice should be capped"
        );
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &bob, 3).is_none(),
            "bob has its own counter and should pass"
        );
    }

    #[test]
    fn dup_cap_only_applies_to_send_message() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..50 {
            assert!(
                check_send_message_dup_cap(&mut c, "ask_agent", &args, 3).is_none(),
                "ask_agent is not capped"
            );
            assert!(
                check_send_message_dup_cap(&mut c, "spawn_agent", &args, 3).is_none(),
                "spawn_agent is not capped"
            );
        }
    }

    #[test]
    fn dup_cap_missing_to_agent_returns_none() {
        // send_message used to respond to a callback derives the recipient
        // via db lookup, not the `to_agent` arg — those calls must bypass.
        let mut c = HashMap::new();
        let args = serde_json::json!({ "callback_id": "cb-1", "payload": "ok" });
        for _ in 0..10 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert!(c.is_empty(), "no counter entry when to_agent is absent");
    }

    #[test]
    fn failed_call_cap_trips_after_consecutive_identical_errors() {
        let mut c = HashMap::new();
        let args = serde_json::json!({"questions": "[broken]"});
        let fp = args_fingerprint("ask_user", &args);
        for _ in 0..3 {
            assert!(check_failed_call_cap(&c, fp, 3).is_none());
            record_tool_outcome(&mut c, fp, true);
        }
        // 4th identical call: short-circuited with the do-not-retry error.
        let err = check_failed_call_cap(&c, fp, 3).expect("breaker trips");
        assert!(err.contains("failed 3 times"), "{err}");
        assert!(err.contains("Do NOT retry"), "{err}");
    }

    #[test]
    fn failed_call_cap_resets_on_success_and_ignores_different_args() {
        let mut c = HashMap::new();
        let args = serde_json::json!({"path": "/a"});
        let fp = args_fingerprint("read_file", &args);
        record_tool_outcome(&mut c, fp, true);
        record_tool_outcome(&mut c, fp, true);
        // A success clears the streak — only CONSECUTIVE failures count.
        record_tool_outcome(&mut c, fp, false);
        record_tool_outcome(&mut c, fp, true);
        assert!(check_failed_call_cap(&c, fp, 3).is_none());

        // Different args (or tool) hash to a different fingerprint.
        let other = args_fingerprint("read_file", &serde_json::json!({"path": "/b"}));
        assert_ne!(fp, other);
        assert!(check_failed_call_cap(&c, other, 3).is_none());
        assert_ne!(fp, args_fingerprint("write_file", &args));
    }

    #[test]
    fn cap_tool_response_truncates_oversize_content_into_envelope() {
        let big = "x".repeat(MAX_TOOL_RESPONSE_CHARS + 10_000);
        let original_len = big.len();
        let out = cap_tool_response(big, "web_search");
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("envelope must be valid JSON");
        assert_eq!(parsed["truncated"], serde_json::json!(true));
        assert_eq!(
            parsed["original_len"].as_u64().unwrap() as usize,
            original_len
        );
        assert_eq!(parsed["tool_name"], serde_json::json!("web_search"));
        let head = parsed["head"].as_str().unwrap();
        assert_eq!(head.len(), MAX_TOOL_RESPONSE_CHARS);
        assert!(parsed["note"].as_str().unwrap().contains("truncated"));
    }

    #[test]
    fn cap_tool_response_keeps_envelope_size_dominated_by_head() {
        let big = "y".repeat(MAX_TOOL_RESPONSE_CHARS * 2);
        let out = cap_tool_response(big, "mcp_telegram_send_message");
        // Envelope (truncated/original_len/tool_name/note) is bounded; the
        // capped output should be MAX + a small overhead, never close to 2×.
        assert!(out.len() < MAX_TOOL_RESPONSE_CHARS + 1_000);
    }

    #[test]
    fn count_tools_def_tokens_scales_with_number_of_tools() {
        let one = vec![genai::chat::Tool::new("t1")
            .with_description("does the thing")
            .with_schema(serde_json::json!({"type": "object"}))];
        let many: Vec<_> = (0..10)
            .map(|i| {
                genai::chat::Tool::new(format!("t{}", i))
                    .with_description("does the thing")
                    .with_schema(serde_json::json!({"type": "object"}))
            })
            .collect();
        let one_tokens = context::count_tools_def_tokens(&one);
        let many_tokens = context::count_tools_def_tokens(&many);
        assert!(
            one_tokens > 0,
            "single tool should contribute non-zero tokens"
        );
        // Not exactly 10× because of name digit length, but clearly larger.
        assert!(
            many_tokens > one_tokens * 5,
            "many_tokens={} should be substantially larger than one_tokens={}",
            many_tokens,
            one_tokens,
        );
    }

    #[test]
    fn interrupted_tool_result_payload_carries_cause_and_interrupted_flag() {
        // Wire-shape regression: next-turn LLM sees these as structured tool
        // failures; visualizer surfaces them as "interrupted" rows.
        let s =
            interrupted_tool_result_payload("bash", crate::interrupt::InterruptCause::OperatorStop)
                .expect("OperatorStop must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["interrupted"], true);
        assert_eq!(v["cause"], "operator_stop");
        assert!(
            v["error"].as_str().unwrap().contains("bash"),
            "error string should name the tool, got: {}",
            v["error"]
        );
        assert!(
            v["error"].as_str().unwrap().contains("operator_stop"),
            "error string should name the cause"
        );

        let p = interrupted_tool_result_payload(
            "http_get",
            crate::interrupt::InterruptCause::PriorityMessage,
        )
        .expect("PriorityMessage must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["cause"], "priority_message");
    }

    #[test]
    fn interrupted_tool_result_payload_is_none_for_terminated() {
        // Terminations are a clean cut: no synthetic tool_result needed since
        // there's no next prompt. Regression: an ephemeral agent's
        // auto-terminate was leaking a misleading "interrupted" entry into
        // the chat panel.
        assert!(interrupted_tool_result_payload(
            "send_message",
            crate::interrupt::InterruptCause::Terminated,
        )
        .is_none());
    }

    #[test]
    fn redact_tool_args_replaces_sensitive_key_values_with_redacted_marker() {
        // Each canonical sensitive-key variant maps to [REDACTED] regardless
        // of value length. Locks the SENSITIVE_KEY_SUBSTRINGS list.
        for key in [
            "token",
            "password",
            "passwd",
            "secret",
            "bearer",
            "api_key",
            "apikey",
            "authorization",
            "credential",
        ] {
            let args = serde_json::json!({ key: "sk-actually-a-real-looking-token" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("sk-actually-a-real-looking-token"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_case_insensitive_substring_match_on_key() {
        // Catches case variants and substring keys: `apiKey`, `BearerToken`,
        // `OAuthSecret`, `clientCredential`, `pAsSwOrD`.
        for key in [
            "apiKey",
            "BearerToken",
            "OAuthSecret",
            "clientCredential",
            "pAsSwOrD",
            "MY_API_KEY",
            "authToken",
        ] {
            let args = serde_json::json!({ key: "leaky-value-xyz" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("leaky-value-xyz"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_truncates_non_sensitive_long_values_with_char_count() {
        // Long `payload` (non-sensitive key) gets truncated, not redacted.
        let long_val = "x".repeat(200);
        let args = serde_json::json!({ "payload": long_val.clone() });
        let out = redact_tool_args(&args);
        assert!(out.contains("payload:"));
        assert!(
            out.contains("(200 chars)"),
            "should include char count; got: {}",
            out
        );
        assert!(
            out.contains("..."),
            "should include truncation marker; got: {}",
            out
        );
        // Truncated head is 80 chars + overhead, not the full 200.
        assert!(
            out.len() < long_val.len(),
            "output should be shorter than input"
        );
    }

    #[test]
    fn redact_tool_args_passes_short_non_sensitive_values_through() {
        let args = serde_json::json!({ "to_agent": "alice", "msg_type": "standard" });
        let out = redact_tool_args(&args);
        // Both values present, not redacted, not truncated.
        assert!(out.contains("alice"), "got: {}", out);
        assert!(out.contains("standard"), "got: {}", out);
        assert!(!out.contains("[REDACTED]"));
    }

    #[test]
    fn redact_tool_args_handles_non_object_args() {
        // Array / scalar — fall back to length-only truncation.
        let arr = serde_json::json!(["a", "b", "c"]);
        let out = redact_tool_args(&arr);
        assert!(out.contains("a"));

        let scalar = serde_json::json!(42);
        assert_eq!(redact_tool_args(&scalar), "42");
    }

    #[test]
    fn redact_tool_args_multiple_sensitive_keys_all_redacted_independently() {
        let args = serde_json::json!({
            "url": "https://api.example.com/v1",
            "bearer": "sk-abc-123",
            "api_key": "key-xyz-456",
            "method": "POST",
        });
        let out = redact_tool_args(&args);
        // Sensitive keys both redacted.
        assert!(out.contains("bearer: [REDACTED]"), "got: {}", out);
        assert!(out.contains("api_key: [REDACTED]"), "got: {}", out);
        // Non-sensitive keys pass through with values.
        assert!(out.contains("https://api.example.com/v1"));
        assert!(out.contains("POST"));
        // No plaintext credentials leak.
        assert!(!out.contains("sk-abc-123"));
        assert!(!out.contains("key-xyz-456"));
    }

    #[test]
    fn sanitize_call_id_passes_anthropic_compatible_ids_through() {
        assert_eq!(sanitize_call_id("toolu_01ABCxyz"), None);
        assert_eq!(sanitize_call_id("call_abc_123-def"), None);
        assert_eq!(sanitize_call_id("simple"), None);
    }

    #[test]
    fn sanitize_call_id_rewrites_moonshot_shape() {
        // `functions.<name>:<index>` is the documented Moonshot/Kimi shape.
        // Anthropic's regex (`^[a-zA-Z0-9_-]+$`) rejects both `.` and `:`.
        let out =
            sanitize_call_id("functions.search:0").expect("moonshot-shape id must be rewritten");
        assert!(out.starts_with("id_"), "got: {out}");
        // Match the Anthropic regex character set.
        assert!(
            out.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "rewrite must satisfy Anthropic's regex; got: {out}"
        );
    }

    #[test]
    fn sanitize_call_id_is_deterministic() {
        // ToolCall and its matching ToolResponse (same raw id) must rewrite
        // to the same new id so the pair stays balanced.
        let a = sanitize_call_id("functions.search:0").unwrap();
        let b = sanitize_call_id("functions.search:0").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn sanitize_call_id_rewrites_empty_string() {
        // Empty id is also outside the regex (which requires `+`, not `*`).
        // Defensive: rewrite rather than pass through.
        assert!(sanitize_call_id("").is_some());
    }

    #[test]
    fn sanitize_tool_call_ids_balances_call_and_response_pair() {
        // Stored assistant message with a Moonshot-shape ToolCall + matching
        // tool ToolResponse. After sanitization both ids must equal, or
        // Anthropic rejects the next turn for unmatched tool_use/tool_result.
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                raw_id.to_string(),
                serde_json::json!({"stdout": "file.txt"}).to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, true);
        assert_eq!(rewrites, 2, "one ToolCall + one ToolResponse rewritten");

        let new_call_id = match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => tc.call_id.clone(),
            _ => panic!("expected ToolCall"),
        };
        let new_response_id = match &messages[1].content.parts()[0] {
            ContentPart::ToolResponse(tr) => tr.call_id.clone(),
            _ => panic!("expected ToolResponse"),
        };
        assert_eq!(
            new_call_id, new_response_id,
            "ToolCall.call_id and ToolResponse.call_id must rewrite to the same value to stay paired",
        );
        assert!(new_call_id.starts_with("id_"));
        assert_ne!(new_call_id, raw_id);
    }

    #[test]
    fn sanitize_tool_call_ids_skips_non_anthropic_target() {
        // Kimi-shaped id must be untouched (no rewrite counted, no log)
        // when target provider isn't Anthropic — Kimi accepts its own shapes.
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let mut messages = vec![assistant];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, false);
        assert_eq!(rewrites, 0, "non-Anthropic target must not rewrite");
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => {
                assert_eq!(
                    tc.call_id, raw_id,
                    "id left untouched for a non-Anthropic target"
                )
            }
            _ => panic!("expected ToolCall"),
        }
    }

    #[test]
    fn sanitize_tool_call_ids_is_noop_on_clean_history() {
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: "toolu_01ABCxyz".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                "toolu_01ABCxyz".to_string(),
                "{}".to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        assert_eq!(sanitize_tool_call_ids_for_provider(&mut messages, true), 0);
        // Ids unchanged.
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => assert_eq!(tc.call_id, "toolu_01ABCxyz"),
            _ => panic!("expected ToolCall"),
        };
    }
}
