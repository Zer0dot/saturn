mod replay;

use crate::config::ContextConfig;
use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::{ChatMessage, ChatOptions, ChatRole, ContentPart, MessageContent, ToolCall};
use std::collections::HashMap;
use tokio::sync::broadcast;

use super::message_builder::build_assistant_message_with_tools_and_reasoning;
use super::ExecutorContext;
use crate::interrupt::InterruptCause;
pub(super) use replay::coalesce_consecutive_user_messages;
use replay::{
    normalize_replayed_reasoning, normalize_tool_rounds, sanitize_tool_call_ids_for_provider,
};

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

/// Per-tool-response char cap (~7.5K tokens). Keep cap x typical parallel
/// calls < `max_tokens - compact_threshold`.
const MAX_TOOL_RESPONSE_CHARS: usize = 30_000;

/// Synthetic tool_result pairing a mid-tool interrupt's unmatched tool_use.
/// `None` for `Terminated`: no next prompt needs the balance.
pub(super) fn interrupted_tool_result_payload(
    tool_name: &str,
    cause: crate::interrupt::InterruptCause,
    state: &crate::tools::DispatchState,
) -> Option<String> {
    if matches!(cause, crate::interrupt::InterruptCause::Terminated) {
        return None;
    }
    use crate::tools::DispatchState;
    use serde_json::json;
    let mut payload = match state {
        DispatchState::NotStarted => json!({"state":"not_started"}),
        DispatchState::Unknown => {
            json!({"state":"unknown", "next":"verify effects before retrying"})
        }
        DispatchState::Shell(session) => {
            let mut status = session.status();
            status["next"] = if status["running"] == true {
                json!("await_completion")
            } else {
                json!("shell_read")
            };
            status
        }
    };
    payload["error"] = json!(format!(
        "Tool '{}' was interrupted by {}",
        tool_name,
        cause.as_str()
    ));
    payload["interrupted"] = json!(true);
    payload["cause"] = json!(cause.as_str());
    Some(payload.to_string())
}

/// Truncates an oversize tool response into a JSON envelope (head + hint).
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
        Self::normalize_history_for_provider(
            agent_id,
            &mut history,
            self.media_target().await,
            &self.uploads_dir,
        );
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

    /// Options for a compaction call: the turn's provider shim (classifier
    /// models need its refusal fallback) at effort "off" — on pre-effort
    /// Anthropic models an effort derives a `budget_tokens` near `max_tokens`.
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
    pub(super) fn normalize_history_for_provider(
        agent_id: &str,
        messages: &mut Vec<ChatMessage>,
        target: crate::media_capabilities::MediaTarget<'_>,
        uploads_dir: &str,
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
            target,
            uploads_dir,
        );
        if binary_replacements > 0 {
            tracing::warn!(
                agent_id = %agent_id,
                count = binary_replacements,
                "Referenced unsupported binary attachments in replayed history"
            );
        }
        let target_is_anthropic = matches!(
            genai::adapter::AdapterKind::from_model(target.model),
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

    /// Persists the notice with its `AgentHistoryUpdated` emit. Labeled
    /// `system` so a fork never answers with it as the agent's own words.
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

/// Assistant turn to persist when a silent-merge interrupt caught partial
/// output mid-stream, keeping user/assistant alternation. `None` when
/// nothing streamed or the cause isn't silent-merge; reasoning-only saves.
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

/// Case-insensitive substrings of tool-arg keys whose values are credentials.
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

/// Tool args for logging: sensitive-key values become `[REDACTED]`, other
/// values over 80 chars are head-truncated.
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
mod tests;
