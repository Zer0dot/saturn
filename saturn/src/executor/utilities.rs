mod replay;

use crate::config::{ContextConfig, MediaInputs};
use crate::context::ingress::{self, Archive, StoredRow};
use crate::db;
use crate::dispatcher::resolve_agent_model_binding;
use crate::events::{self, SystemEvent};
use crate::media_capabilities::MediaTarget;
use crate::reasoning::{is_provenance, native_thinking_digests};
use genai::chat::{
    BinarySource, ChatMessage, ChatOptions, ChatRole, ContentPart, MessageContent, ReasoningEffort,
    StopReason, ToolCall,
};
use std::collections::HashMap;
use std::path::Path;

use super::codex_transport::{refuses_token, Renewal};
use super::message_builder::{
    build_assistant_message_with_tools_and_reasoning, normalize_replayed_binaries_for_provider,
    row_of_media,
};
use super::turn_log::Row;
use super::ExecutorContext;
use crate::interrupt::InterruptCause;
use crate::prefix::{media::Blobs, NoticeKind};
pub(crate) use replay::replay_message;
use replay::{merge_user_runs, normalize_tool_rounds, sanitize_call_ids};

/// Anthropic's server-side fallback target; it has no refusal classifier.
const ANTHROPIC_REFUSAL_FALLBACK_MODEL: &str = "claude-opus-4-8";

/// A classifier decline (HTTP 200, `stop_reason:"refusal"`, empty content).
/// Must halt the agent, not fall through to the empty-completion path.
pub(crate) fn is_refusal_stop(reason: Option<&StopReason>) -> bool {
    reason.is_some_and(|r| r.raw() == "refusal")
}

/// True when the provider stopped generating at its output-token ceiling.
pub(super) fn is_truncated_stop(reason: Option<&StopReason>) -> bool {
    matches!(reason, Some(StopReason::MaxTokens(_)))
}

/// Appended after a turn the provider cut short so the next turn continues.
pub(super) const TRUNCATED_TURN_NOTICE: &str =
    "[Your previous reply hit the model's output-token limit and was cut off \
     mid-answer. Continue from where it stopped; keep replies shorter.]";

/// Appended after a reply a content filter stopped. The turn ends with it, so
/// it must not ask the model to go on.
pub(super) const FILTERED_TURN_NOTICE: &str =
    "[Your previous reply was stopped by the provider's content filter and ends mid-answer. \
     Do not resume it unless you are asked to.]";

/// User role keeps it out of the model's voice and the cached system prompt.
pub(crate) fn truncation_notice() -> ChatMessage {
    ChatMessage {
        role: genai::chat::ChatRole::User,
        content: MessageContent::from_text(TRUNCATED_TURN_NOTICE),
        options: None,
    }
}

/// Whether `msg` says that a reply was cut off, which must never stand in for
/// the user's latest request.
pub(crate) fn is_truncation_notice(msg: &ChatMessage) -> bool {
    msg.role == genai::chat::ChatRole::User
        && matches!(msg.content.parts().as_slice(), [ContentPart::Text(text)]
            if text == TRUNCATED_TURN_NOTICE || text == FILTERED_TURN_NOTICE)
}

/// Tool result for a call whose arguments the output limit cut off.
pub(super) const CUT_OFF_TOOL_ERROR: &str =
    "arguments were cut off by the output limit; resend the call with smaller arguments";

/// Tool result for any other call whose arguments are not a whole object.
pub(super) const INCOMPLETE_TOOL_ERROR: &str =
    "This call did not run: its arguments were cut off or are not a valid JSON object. \
     Resend the whole call.";

/// Gives a call in `reply` an id of its own where a gateway sent none or one
/// that another call has: only an id tells which result is whose.
pub(super) fn distinguish_calls(reply: &mut ChatMessage) {
    let mut taken = std::collections::HashSet::new();
    for part in reply.content.iter_mut() {
        if let ContentPart::ToolCall(call) = part {
            if call.call_id.is_empty() || !taken.insert(call.call_id.clone()) {
                call.call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
            }
        }
    }
}

/// Makes every call's arguments an object, in both the message and `calls`;
/// returns the original arguments of the stubbed calls, which must not run, by
/// call id. Empty arguments mean none were needed only if the reply finished.
/// Raw-string arguments replay as a string `input`, which providers reject.
pub(super) fn stub_cut_off_tool_calls(
    msg: &mut ChatMessage,
    calls: &mut [ToolCall],
    stop_reason: Option<&StopReason>,
) -> HashMap<String, serde_json::Value> {
    // Unknown or missing reasons include provider-side interruptions.
    let finished = matches!(
        stop_reason,
        Some(StopReason::Completed(_) | StopReason::ToolCall(_))
    );
    let last = if finished { None } else { void_cut_call(msg) };
    let in_message = msg.content.iter_mut().filter_map(|part| match part {
        ContentPart::ToolCall(call) => Some(call),
        _ => None,
    });
    let mut cut_off = HashMap::new();
    for call in in_message.chain(calls.iter_mut()) {
        if last.as_ref() == Some(&call.call_id) {
            call.fn_arguments = serde_json::Value::Null;
        } else if call.fn_arguments.is_object() {
            continue;
        }
        let raw = std::mem::replace(&mut call.fn_arguments, serde_json::json!({}));
        let empty = raw.is_null() || raw.as_str().is_some_and(|raw| raw.trim().is_empty());
        if let Some(repaired) = crate::tools::dispatch::repair_stringified_args(&raw) {
            call.fn_arguments = repaired;
        } else if !(empty && finished) {
            cut_off.insert(call.call_id.clone(), raw);
        }
    }
    cut_off
}

/// The id of the call that the cut reply `msg` ended in, if that is unfinished:
/// its arguments may read as whole, so they leave its item. Items come one by
/// one, so those of all other calls are.
fn void_cut_call(msg: &mut ChatMessage) -> Option<String> {
    let is_added = |part: &&mut ContentPart| {
        matches!(part, ContentPart::ReasoningContent(_)) || is_provenance(part)
    };
    let mut parts = msg.content.iter_mut().rev().skip_while(is_added);
    let (ContentPart::ToolCall(call), ContentPart::Custom(header)) = (parts.next()?, parts.next()?)
    else {
        return None;
    };
    let item = header.data.get_mut("item")?.as_object_mut()?;
    if item.get("status")? != "incomplete" {
        return None;
    }
    item.shift_remove("arguments");
    Some(call.call_id.clone())
}

/// Provider-shaped ChatOptions without an output reservation (see
/// [`ExecutorContext::chat_options`]). "off" sends Moonshot's explicit
/// disable only when `supports_disable`. A bare OpenAI Responses id gets the
/// closest effort it accepts and no reasoning summary, which only turns show.
pub fn provider_chat_options(
    effort: &str,
    provider: Option<crate::provider_keys::ProviderName>,
    supports_disable: bool,
    model: &str,
) -> ChatOptions {
    let openai_levels = crate::config::openai_responses_efforts(model);
    let opts = ChatOptions::default()
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(openai_levels.is_none());
    if let Some(levels) = openai_levels {
        if effort.is_empty() {
            return opts;
        }
        let level = crate::config::closest_effort(levels, effort);
        return opts.with_reasoning_effort(
            crate::config::parse_reasoning_effort(level).unwrap_or(ReasoningEffort::Zero),
        );
    }
    // No reasoning_effort here, or genai adds a conflicting legacy body;
    // without `display:summarized` these models return empty reasoning.
    if crate::config::anthropic_needs_adaptive_shim(model) {
        let mut body =
            serde_json::json!({"thinking": {"type": "adaptive", "display": "summarized"}});
        if let Some(kw) = anthropic_effort_keyword(effort) {
            body["output_config"] = serde_json::json!({ "effort": kw });
        }
        // The beta header must ride with `fallbacks` or the request 400s.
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
            use genai::adapter::AdapterKind;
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

/// Anthropic `output_config.effort`; `None` leaves adaptive thinking at the
/// model's default, since some shim models 400 on an explicit disable.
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

/// `rows` as they are sent, the first being the standing prompt: one message
/// for each row the destination takes, in order, user runs merged only for a
/// wire that may reject them.
pub(crate) fn prepare_request_messages(
    rows: Vec<ChatMessage>,
    provider: Option<crate::provider_keys::ProviderName>,
    model: &str,
) -> Vec<ChatMessage> {
    let sent = rows.into_iter().enumerate().filter_map(|(index, row)| {
        if index == 0 && row.role == ChatRole::System {
            return Some(row);
        }
        replay_message(row, provider, model)
    });
    let mut messages = sent.collect();
    merge_user_runs(&mut messages, model);
    super::prompt_cache::with_cache_breakpoints(messages)
}

/// Per-tool-response char cap; cap x parallel calls must fit the headroom.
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

/// Per-turn `send_message` cap per target: `Some(error)` past `cap`, else
/// counts the send.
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

/// Identical-failure breaker key: hash of name + serialized args.
pub(super) fn args_fingerprint(name: &str, args: &serde_json::Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    args.to_string().hash(&mut h);
    h.finish()
}

/// `Some(error)` once a call fingerprint failed `cap` consecutive times.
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

/// Only consecutive failures count: a success clears the fingerprint.
pub(super) fn record_tool_outcome(counter: &mut HashMap<u64, u32>, fp: u64, failed: bool) {
    if failed {
        *counter.entry(fp).or_insert(0) += 1;
    } else {
        counter.remove(&fp);
    }
}

/// Output reservation for a normal turn: thinking + text + tool calls.
pub const TURN_MAX_OUTPUT_TOKENS: u32 = 64_000;

/// Output reservation for a compaction call; always-thinking models spend
/// it before any summary text.
pub const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 32_000;

/// Floor for any reservation — below this even a refusal notice won't fit.
pub const MIN_OUTPUT_TOKENS: u32 = 1_024;

/// Anthropic always needs a reservation (`input + max_tokens` must fit);
/// others get one only from a known cap, as some reject values above it.
fn reserves_output(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic))
}

/// Output reservation clamped to the compaction threshold's headroom.
/// Callers must also clamp to the model's own cap ([`output_reservation`]).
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

/// What came of the old rows of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Conversion {
    Unneeded,
    Stored,
    /// Something else changed a row first, or a turn of the agent began.
    Raced,
}

impl ExecutorContext {
    pub(super) fn archive(&self) -> Archive<'_> {
        match self.workspace_dir.as_deref() {
            Some(root) => Archive::Workspace(root),
            None => Archive::Uploads(&self.uploads_dir),
        }
    }

    /// Leaves room for a continue notice after a compaction.
    pub(super) fn input_budget(&self) -> usize {
        self.provider_input_budget()
            .saturating_sub(*REQUEST_FRAMING_TOKENS)
    }

    /// The window minus the turn's output reservation, in counted tokens.
    pub(super) fn provider_input_budget(&self) -> usize {
        self.token_ratio.counted(
            self.context_config.max_tokens.saturating_sub(
                self.chat_options(TURN_MAX_OUTPUT_TOKENS)
                    .max_tokens
                    .unwrap_or(0) as usize,
            ),
        )
    }

    /// Counted tokens at which compaction runs, capped by the input budget
    /// so requests are never rejected before compaction is tried.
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

    /// `history` and, if it is due for a compaction, its tokens. A compaction
    /// keeps the media that no reply followed, so only a request counts that.
    pub(super) async fn due_for_compaction(
        &self,
        agent_id: &str,
        history: Vec<ChatMessage>,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<(Vec<ChatMessage>, Option<usize>), super::ExecutorError> {
        let answered = &history[..ingress::last_reply(&history)];
        let blobs = self.read_media(agent_id, answered, retry, interrupt_rx);
        let media = blobs.await?.weigh(answered).tokens;
        let media = self.token_ratio.counted(media);
        let floor = self.compaction_trigger(self.input_budget());
        let floor = floor.saturating_sub(media);
        let (history, text) = crate::context::count_history_tokens_reaching(history, floor).await;
        Ok((history, text.map(|text| text + media)))
    }

    pub(super) async fn read_media(
        &self,
        agent_id: &str,
        rows: &[ChatMessage],
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Blobs, super::ExecutorError> {
        let named = Blobs::default().unread(rows);
        if named.is_empty() {
            return Ok(Blobs::default());
        }
        let read = || Blobs::read(&self.pool, &named);
        self.retry_read(agent_id, retry, interrupt_rx, read).await
    }

    /// Converts what old versions stored in the history of `agent_id`, if one of
    /// its `messages` may need that. Returns whether its history changed.
    pub(super) async fn settle_rows(
        &self,
        agent_id: &str,
        messages: &[ChatMessage],
    ) -> Result<bool, crate::context::CompactionError> {
        let unsettled =
            |it: &ChatMessage| ingress::embeds_files(it) || ingress::is_oversized(it, usize::MAX);
        if !messages.iter().any(unsettled) {
            return Ok(false);
        }
        let mut rows = StoredRow::all(&self.pool, agent_id).await?;
        let own = |rows: &[(StoredRow, _)]| rows.partition_point(|(it, _)| it.agent_id != agent_id);
        let inherited = &rows[..own(&rows)];
        let taken = !inherited.is_empty() && self.settle_inherited(agent_id, inherited).await?;
        if taken {
            rows = StoredRow::all(&self.pool, agent_id).await?;
        }
        let rows = &rows[own(&rows)..];
        let inputs = MediaInputs::load(&self.pool, &self.config).await?;
        let target = inputs.target(&self.overrides(), self.model.as_str());
        let converted = self.convert(rows, self.archive(), target, false).await?;
        // A row that something else has changed is read again, too.
        Ok(taken || converted != Conversion::Unneeded)
    }

    /// Converts the rows that `fork` inherits as their agent would, for both.
    /// While that one runs, or if it has nowhere to save an original, the fork
    /// takes copies to convert instead. Returns whether it reads others now.
    async fn settle_inherited(
        &self,
        fork: &str,
        rows: &[(StoredRow, ChatMessage)],
    ) -> Result<bool, crate::context::CompactionError> {
        let parent_id = &rows[0].0.agent_id;
        match self.convert_idle(parent_id, rows).await {
            Ok(Conversion::Unneeded) => return Ok(false),
            Ok(Conversion::Stored) => return Ok(true),
            Ok(Conversion::Raced) => {}
            Err(error) => tracing::warn!(parent_id, %error, "Old rows not converted for a fork"),
        }
        db::keep_inherited_rows(&self.pool, fork).await?;
        Ok(true)
    }

    /// Converts `rows` of another agent for its own model and into its own
    /// archive, while no turn of it runs.
    pub(super) async fn convert_idle(
        &self,
        agent_id: &str,
        rows: &[(StoredRow, ChatMessage)],
    ) -> Result<Conversion, crate::context::CompactionError> {
        let model = match db::get_agent(&self.pool, agent_id).await? {
            Some(agent) => resolve_agent_model_binding(
                agent.model.as_deref(),
                agent.model_tier.as_deref(),
                &self.config,
                &self.resolved_tiers,
            ),
            None => self.model.to_string(),
        };
        let inputs = MediaInputs::load(&self.pool, &self.config).await?;
        let root = Path::new(&self.workspace_config.root);
        let workspace = root.join("agents").join(agent_id);
        let archive = match self.workspace_config.enabled {
            true => Archive::Workspace(&workspace),
            false => Archive::Uploads(&self.uploads_dir),
        };
        let target = inputs.target(&self.overrides(), &model);
        self.convert(rows, archive, target, true).await
    }

    /// Stores the `rows` of one agent that need another form in it; if `idle`,
    /// only while no turn of that agent runs.
    async fn convert(
        &self,
        rows: &[(StoredRow, ChatMessage)],
        archive: Archive<'_>,
        target: MediaTarget<'_>,
        idle: bool,
    ) -> Result<Conversion, crate::context::CompactionError> {
        let new = ingress::last_reply(&rows.iter().map(|(_, it)| it).collect::<Vec<_>>());
        let mut changed = Vec::new();
        for (at, (row, stored)) in rows.iter().enumerate() {
            let mut message = stored.clone();
            row.reference_files(&mut message, archive)?;
            settle_media(&mut message, target, &self.uploads_dir, archive)?;
            if row.unsent {
                row.bound(&mut message, archive)?;
            }
            if ingress::json(&message) != ingress::json(stored) {
                changed.push((at, message));
            }
        }
        let Some((first, _)) = changed.first() else {
            return Ok(Conversion::Unneeded);
        };
        if *first < new {
            // Thinking after a row that was sent in another form is bound to that.
            let first = &rows[*first].0;
            for id in db::history_readers(&self.pool, &first.agent_id, first.seq).await? {
                let rows = StoredRow::all(&self.pool, &id).await?;
                let after = rows.iter().filter(|(row, _)| row.seq > first.seq);
                let bound = after.flat_map(|(_, message)| native_thinking_digests(message));
                db::record_thinking_drops(&self.pool, &id, &bound.collect()).await?;
            }
        }
        let limit = self.config.uploads.max_file_size_bytes;
        for (at, mut message) in changed {
            let row = &rows[at].0;
            let blobs = crate::prefix::media::detach(&mut message);
            let (json, label) = row.rewritten(&message, &self.uploads_dir, limit)?;
            let replaced = row.replace(&self.pool, &json, label.as_deref(), &blobs, idle);
            if !replaced.await? {
                return Ok(Conversion::Raced);
            }
        }
        Ok(Conversion::Stored)
    }

    /// Provider-normalized copy of `messages`.
    pub(super) async fn provider_history(
        &self,
        agent_id: &str,
        messages: &[ChatMessage],
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Vec<ChatMessage>, super::ExecutorError> {
        let mut history = messages.to_vec();
        if history.iter().any(crate::reasoning::has_private_state) {
            let exclusions = self
                .retry_read(agent_id, retry, interrupt_rx, || {
                    db::thinking_exclusions(&self.pool, agent_id)
                })
                .await?;
            crate::reasoning::exclude_thinking(&mut history, &exclusions);
        }
        Self::normalize_history_for_provider(
            agent_id,
            &mut history,
            self.media_target().await,
            &self.uploads_dir,
        );
        Ok(history)
    }

    /// Loads and prepares history; `true` when its text is over the byte bound,
    /// so that it must be compacted. A `snapshot` read fails on a missing agent.
    pub(super) async fn load_provider_history(
        &self,
        agent_id: &str,
        snapshot: bool,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<(Vec<ChatMessage>, bool), super::ExecutorError> {
        let mut history = self
            .stored_history(agent_id, snapshot, retry, interrupt_rx)
            .await?;
        loop {
            let settle = || self.settle_rows(agent_id, &history);
            let settled = self.retry_read(agent_id, retry, interrupt_rx, settle);
            if !settled.await? {
                break;
            }
            history = self
                .stored_history(agent_id, snapshot, retry, interrupt_rx)
                .await?;
        }
        let none = &ingress::RequestTools::NONE;
        let over = ingress::check_request_bytes(&history, none, self.input_budget()).is_err();
        let history = self
            .provider_history(agent_id, &history, retry, interrupt_rx)
            .await?;
        Ok((history, over))
    }

    async fn stored_history(
        &self,
        agent_id: &str,
        snapshot: bool,
        retry: &mut super::llm_retry::RetryState,
        interrupt_rx: &mut tokio::sync::watch::Receiver<Option<InterruptCause>>,
    ) -> Result<Vec<ChatMessage>, super::ExecutorError> {
        if !snapshot {
            let read = || db::get_history_messages(&self.pool, agent_id);
            return self.retry_read(agent_id, retry, interrupt_rx, read).await;
        }
        let read = || db::get_history_snapshot(&self.pool, agent_id);
        let snapshot = self.retry_read(agent_id, retry, interrupt_rx, read).await?;
        Ok(snapshot
            .ok_or(crate::context::CompactionError::AgentMissing)?
            .messages)
    }

    /// Where a request sent now would go, and as whom.
    pub(super) fn destination(&self) -> crate::config::Destination {
        crate::config::resolve_destination(
            &self.overrides(),
            &self.provider_keys,
            self.config.credentials.key.as_deref().unwrap_or_default(),
            self.model.as_str(),
        )
    }

    /// Provider shim at a given effort; shared by both builders below.
    fn provider_options(&self, effort: &str) -> ChatOptions {
        let dispatch_provider =
            crate::config::resolve_dispatch_provider(&self.overrides(), self.model.as_str());
        let supports_disable = crate::config::model_supports_thinking_disable(self.model.as_str());
        provider_chat_options(
            effort,
            dispatch_provider,
            supports_disable,
            self.model.as_str(),
        )
    }

    pub(super) fn overrides(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, crate::config::ModelOverridesMap> {
        self.models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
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
            codex: routes_to_codex(&self.overrides(), self.model.as_str()),
        };
        match output_reservation(&limits, purpose, ceiling) {
            Some(reservation) => opts.with_max_tokens(reservation),
            None => opts,
        }
    }

    /// Options for the streamed turn.
    pub fn chat_options(&self, ceiling: u32) -> ChatOptions {
        // Only turns show a reasoning summary, which OpenAI returns on request.
        let opts = self
            .provider_options(&self.reasoning_effort)
            .with_capture_reasoning_content(true);
        self.with_reservation(
            self.without_refused_summary(opts),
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
        let (_sender, mut fallback_rx) = tokio::sync::watch::channel(None);
        let interrupt_rx = interrupt_rx.unwrap_or(&mut fallback_rx);
        let mut retry = super::llm_retry::RetryState::default();
        super::llm_retry::retry_operation(
            &self.pool,
            &self.events,
            agent_id,
            &mut retry,
            interrupt_rx,
            super::llm_retry::RetryScope::Compaction,
            || async {
                loop {
                    let rows = db::get_history_messages(&self.pool, agent_id).await?;
                    if !self.settle_rows(agent_id, &rows).await? {
                        break Ok::<_, crate::context::CompactionError>(());
                    }
                }
            },
        )
        .await?;
        self.compact_with_retry(agent_id, token_count, Some(interrupt_rx), &mut retry)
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
        self.compact_or_cut(agent_id, token_count, None, interrupt_rx, retry)
            .await
    }

    /// Compacts the history, or replaces it all by the record that `cut` asks
    /// for.
    pub(super) async fn compact_or_cut(
        &self,
        agent_id: &str,
        token_count: usize,
        cut: Option<crate::context::Cut<'_>>,
        interrupt_rx: Option<&mut tokio::sync::watch::Receiver<Option<InterruptCause>>>,
        retry: &mut super::llm_retry::RetryState,
    ) -> Result<(Vec<ChatMessage>, usize), crate::context::CompactionError> {
        let (_sender, mut fallback_rx) = tokio::sync::watch::channel(None);
        let interrupt_rx = interrupt_rx.unwrap_or(&mut fallback_rx);
        let answering = super::llm_retry::retry_operation(
            &self.pool,
            &self.events,
            agent_id,
            retry,
            interrupt_rx,
            super::llm_retry::RetryScope::Compaction,
            || self.answering(agent_id),
        )
        .await?;
        let _compaction = crate::interrupt::begin_compaction(&self.interrupt_map, agent_id).await;
        events::emit(
            &self.events,
            SystemEvent::CompactionStarted {
                agent_id: agent_id.to_string(),
                token_count,
            },
        );

        let mut attempt = 0;
        let mut renewed = false;
        let mut outcome = loop {
            let destination = self.destination();
            let result = if let Some(cut) = cut {
                crate::context::cut_history(
                    &self.pool,
                    agent_id,
                    &self.events,
                    cut,
                    self.archive(),
                    interrupt_rx,
                    &self.interrupt_map,
                    retry,
                )
                .await
            } else {
                let route = crate::context::SummaryRoute {
                    destination: destination.clone(),
                    now: &|| self.destination(),
                };
                let options = super::prompt_cache::with_affinity(
                    self.compaction_chat_options(),
                    self.model.as_str(),
                    &route.destination,
                    agent_id,
                );
                let window = self.context_config.max_tokens;
                let reserved = options.max_tokens.unwrap_or(0) as usize;
                crate::context::compact_history_with_reconciliation(
                    &self.pool,
                    agent_id,
                    self.model.as_str(),
                    &self.client,
                    &self.events,
                    &self.token_ratio,
                    self.compaction_tail(),
                    Some(self.token_ratio.counted(window.saturating_sub(reserved))),
                    Some(self.archive()),
                    &options,
                    Some(&route),
                    Some(&mut *interrupt_rx),
                    Some(&self.interrupt_map),
                    retry,
                )
                .await
            };
            match result {
                // Nothing went to the new one; the prompt is built again for it.
                Err(crate::context::CompactionError::DestinationChanged) => continue,
                Err(crate::context::CompactionError::Llm(error))
                    if !renewed && refuses_token(&error, &destination) =>
                {
                    renewed = true;
                    let scope = super::llm_retry::RetryScope::Compaction;
                    let renewal = self.renew_codex_token(&destination, scope, interrupt_rx);
                    match renewal.await {
                        Renewal::Retry => {}
                        Renewal::Interrupted(cause) => {
                            break Err(crate::context::CompactionError::Interrupted { cause })
                        }
                        Renewal::SignedOut => {
                            break Err(crate::context::CompactionError::CodexSignedOut)
                        }
                        Renewal::Failed => break Err(error.into()),
                    }
                }
                Err(error @ crate::context::CompactionError::HistoryChanged { .. }) => {
                    attempt += 1;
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
        match &mut outcome {
            // No tail was kept, so nothing asks for the reply any more.
            Ok((history, _))
                if !answering.is_empty() && (cut.is_some() || !awaits_reply(history)) =>
            {
                let notice = self.commit_row(agent_id, history, Row::continue_notice(answering));
                notice.await.map_err(|error| match error {
                    super::ExecutorError::Database(error) => error.into(),
                    error => crate::context::CompactionError::from(std::io::Error::other(error)),
                })?;
            }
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

    /// Queued messages whose own rows, or the continue notice that replaced
    /// them, ask for a reply now. A turn that has yet to add its batch, has
    /// stored its answer, or is over, has none.
    async fn answering(&self, agent_id: &str) -> Result<Vec<String>, sqlx::Error> {
        let notice = db::latest_notice(&self.pool, agent_id, NoticeKind::Continue).await?;
        let replaced = |id: &str| {
            let ids = notice.as_ref().and_then(serde_json::Value::as_array);
            ids.is_some_and(|ids| ids.iter().any(|it| it == id))
        };
        let mut answering = Vec::new();
        for db::Message { id, .. } in db::get_agent_inbox(&self.pool, agent_id, false).await? {
            if replaced(&id) || db::has_history_for_message(&self.pool, agent_id, &id).await? {
                answering.push(id);
            }
        }
        if !answering.is_empty()
            && !awaits_reply(&db::get_history_messages(&self.pool, agent_id).await?)
        {
            answering.clear();
        }
        Ok(answering)
    }

    /// The turn's provider shim at effort "off": on pre-effort Anthropic
    /// models an effort derives a `budget_tokens` near `max_tokens`.
    pub fn compaction_chat_options(&self) -> ChatOptions {
        self.with_reservation(
            self.without_refused_summary(self.provider_options("off")),
            COMPACTION_MAX_OUTPUT_TOKENS,
            "off",
            OutputPurpose::Compaction,
        )
    }

    /// Repairs tool rounds, normalizes binaries, then rewrites call ids for
    /// Anthropic. Runs before both turn and compaction requests.
    pub(super) fn normalize_history_for_provider(
        agent_id: &str,
        messages: &mut Vec<ChatMessage>,
        target: MediaTarget<'_>,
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
        let binary_replacements =
            normalize_replayed_binaries_for_provider(messages, target, uploads_dir);
        if binary_replacements > 0 {
            tracing::warn!(
                agent_id = %agent_id,
                count = binary_replacements,
                "Referenced unsupported binary attachments in replayed history"
            );
        }
        for message in messages {
            sanitize_call_ids(message, target.model);
        }
    }
}

/// Gives media that an old version embedded in `message` the form it has in new
/// rows, for good: `target` is the model of the row's agent. What that cannot
/// get and no upload holds is saved to `archive`.
fn settle_media(
    message: &mut ChatMessage,
    target: MediaTarget<'_>,
    uploads_dir: &str,
    archive: Archive<'_>,
) -> std::io::Result<()> {
    let mut parts = Vec::new();
    for part in std::mem::take(&mut message.content).into_parts() {
        let binary = match &part {
            ContentPart::Binary(it) if matches!(it.source, BinarySource::Base64(_)) => it,
            _ => {
                parts.push(part);
                continue;
            }
        };
        let mut sent = [ChatMessage::user(part.clone())];
        normalize_replayed_binaries_for_provider(&mut sent, target, uploads_dir);
        let lost = crate::prefix::media::unavailable(binary);
        let is_lost = sent[0].content.first_text() == Some(&lost);
        let path = match is_lost {
            true => ingress::archive_media(binary, archive)?,
            false => None,
        };
        parts.extend(row_of_media(
            vec![part],
            target,
            uploads_dir,
            path.as_slice(),
        ));
    }
    message.content = MessageContent::from_parts(parts);
    Ok(())
}

/// Asks for a reply where nothing the conversation ends on does.
pub(super) const CONTINUE_PROMPT: &str =
    "The previous turn ended without a reply. Continue where you left off, or wrap up.";

/// Upper bound on the tokens of a continue notice.
static REQUEST_FRAMING_TOKENS: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    crate::context::count_history_tokens(&[ChatMessage::user(CONTINUE_PROMPT)])
});

/// What the conversation ends on, notices aside.
fn last_spoken(messages: &[ChatMessage]) -> Option<&ChatMessage> {
    messages.iter().rev().find(|message| {
        message.role != ChatRole::System || message.content.first_text() == Some(CONTINUE_PROMPT)
    })
}

/// Whether the conversation, notices aside, ends on something to reply to.
pub(super) fn awaits_reply(messages: &[ChatMessage]) -> bool {
    last_spoken(messages).is_some_and(|message| message.role != ChatRole::Assistant)
}

/// Whether it ends on a completed assistant answer (no tool_use).
pub(super) fn batch_already_answered(messages: &[ChatMessage]) -> bool {
    let Some(last) = last_spoken(messages) else {
        return false;
    };
    last.role == ChatRole::Assistant
        && !last
            .content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::ToolCall(_)))
}

/// Partial output a silent-merge interrupt persists; reasoning-only counts.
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
mod ledger_tests;
#[cfg(test)]
mod tests;
