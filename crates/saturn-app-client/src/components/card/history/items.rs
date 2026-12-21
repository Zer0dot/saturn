//! Data-prep tier for chat history: classifies raw `HistoryEntry` rows and
//! folds them into keyed [`DisplayItem`]s (merging/splitting tool calls,
//! coalescing tool runs) for the parent module's renderers.

use std::collections::{HashMap, HashSet};

use saturn_app_client::surfaces::conversation::ScenePublication;
use serde_json::Value;

use crate::helpers::color::user_color;
use crate::helpers::format::truncate_text;
use crate::models::HistoryEntry;

mod tools;

/// Agent id to title.
pub(super) type Titles = HashMap<String, String>;

enum MessageKind {
    User,
    Assistant,
    AgentToAgent(String),
    ToolUse,
    System,
    /// Binary tool results re-injected as `role=User + from=self`; rendering
    /// them as user bubbles would misattribute agent-read images.
    SelfInternal,
}

fn classify_entry(entry: &HistoryEntry, titles: &Titles) -> MessageKind {
    // Rename/callback/dispatcher notices carry role=User but render as system.
    if entry.from.as_deref() == Some("system") {
        return MessageKind::System;
    }
    match entry.role.as_str() {
        "System" => MessageKind::System,
        "Tool" => MessageKind::ToolUse,
        "Assistant" if get_tool_call(&entry.content).is_some() => MessageKind::ToolUse,
        "Assistant" => MessageKind::Assistant,
        "User" => match entry.from.as_deref() {
            None | Some("user") => MessageKind::User,
            Some(from) if from.starts_with("user:") => MessageKind::User,
            Some("self:delivered") => MessageKind::Assistant,
            Some("self") => MessageKind::SelfInternal,
            Some(from) => MessageKind::AgentToAgent(parse_agent_from(from, titles)),
        },
        _ => MessageKind::User,
    }
}

/// Join `ReasoningContent` parts (genai's normalized extended-thinking) from
/// an assistant entry's content array. `None` when there's no reasoning.
pub(super) fn extract_reasoning(content: &Value) -> Option<String> {
    let parts: Vec<&str> = content
        .as_array()?
        .iter()
        .filter_map(|item| item.get("ReasoningContent")?.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// `from` is `"<agent_id>:<title>"` or a bare id resolved via `titles`.
fn parse_agent_from(from: &str, titles: &Titles) -> String {
    if let Some((_id, title)) = from.split_once(':') {
        return title.to_string();
    }
    titles
        .get(from)
        .cloned()
        .unwrap_or_else(|| truncate_text(from, 12))
}

/// Strip the Saturn envelope header (`[timestamp]\nFrom:...\nType:...\n\n<body>`)
/// so the visualizer displays only the body, not the LLM-facing metadata.
pub(super) fn strip_envelope(text: &str) -> &str {
    if !text.starts_with('[') {
        return text;
    }
    if let Some(type_pos) = text.find("Type:") {
        if let Some(body_sep) = text[type_pos..].find("\n\n") {
            let body_start = type_pos + body_sep + 2;
            if body_start < text.len() {
                return &text[body_start..];
            }
        }
    }
    text
}

/// Agent-comm tools get a "Sent X a message…" row and never fold into a
/// mixed "N tool calls" group with unrelated tools.
pub(super) fn is_comm_tool(name: &str) -> bool {
    matches!(name, "send_message" | "ask_agent")
}

/// Args of a `tool_call` part, tolerating stringified JSON.
fn tool_call_args(content: &Value) -> Option<Value> {
    let tc = get_tool_call(content)?;
    match tc.get("fn_arguments").or_else(|| tc.get("arguments"))? {
        Value::String(s) => serde_json::from_str(s).ok(),
        v => Some(v.clone()),
    }
}

/// Display info for one comm-tool call, derived from its args.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CommMeta {
    pub(super) label: String,
    /// Batch-distinctness key: agent id when resolvable, else the raw arg;
    /// `None` for callback responses / missing args. Never rendered.
    pub(super) target: Option<String>,
    pub(super) is_callback: bool,
}

/// UUID shape check — an unresolvable id must not print all 36 chars.
fn looks_like_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// "Sent Alice a message…" / "Asked Alice a question…" meta for one comm-tool
/// call; `None` for non-comm tools. Targets may be an agent id or a title —
/// ids resolve to titles (misses truncate), titles show as-is.
pub(super) fn comm_label(
    tool_name: &str,
    call_content: Option<&Value>,
    titles: &Titles,
) -> Option<CommMeta> {
    if !is_comm_tool(tool_name) {
        return None;
    }
    let args = call_content.and_then(tool_call_args).unwrap_or(Value::Null);
    // Key = agent id when the arg resolves (by id, or by unique title), so
    // id+title of one agent count once and shared-title twins stay conservative.
    let target = |field: &str| {
        let s = args.get(field)?.as_str()?.trim();
        if s.is_empty() {
            return None;
        }
        let display = match titles.get(s) {
            Some(title) => title.clone(),
            None if looks_like_uuid(s) => truncate_text(s, 12),
            None => truncate_text(s, 40),
        };
        if titles.contains_key(s) {
            return Some((s.to_string(), display));
        }
        let mut by_title = titles.iter().filter(|(_, title)| *title == s);
        let key = match (by_title.next(), by_title.next()) {
            (Some((id, _)), None) => id.clone(),
            _ => s.to_string(),
        };
        Some((key, display))
    };
    let meta = |label: String, target: Option<String>, is_callback: bool| CommMeta {
        label,
        target,
        is_callback,
    };
    Some(match tool_name {
        "ask_agent" => match target("target_agent") {
            Some((key, name)) => meta(format!("Asked {name} a question…"), Some(key), false),
            None => meta("Asked a question…".to_string(), None, false),
        },
        _ => {
            let is_callback = args
                .get("callback_id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            match target("to_agent") {
                Some((key, name)) => meta(format!("Sent {name} a message…"), Some(key), false),
                None if is_callback => meta("Responded to a callback…".to_string(), None, true),
                None => meta("Sent a message…".to_string(), None, false),
            }
        }
    })
}

/// Batch header for N comm calls. "N agents" copy only when the run really
/// targets N distinct agents; callback-only and degenerate runs get honest
/// fallbacks instead of a lying count.
pub(super) fn comm_batch_header(tool_name: &str, items: &[ToolBatchItem]) -> Option<String> {
    if !is_comm_tool(tool_name) || items.is_empty() {
        return None;
    }
    let n = items.len();
    let metas: Vec<&CommMeta> = items.iter().filter_map(|i| i.comm.as_ref()).collect();
    if metas.len() == n && metas.iter().all(|m| m.is_callback) {
        return Some(format!("Responded to {n} callbacks…"));
    }
    // distinct ⊆ targets ⊆ metas ⊆ items, so one length check suffices.
    let distinct: HashSet<&str> = metas.iter().filter_map(|m| m.target.as_deref()).collect();
    Some(match (tool_name, distinct.len() == n) {
        ("ask_agent", true) => format!("Asked {n} agents a question…"),
        ("ask_agent", false) => format!("Asked {n} questions…"),
        (_, true) => format!("Sent {n} agents a message…"),
        (_, false) => format!("Sent {n} messages…"),
    })
}

/// The current human sender, resolved once from `CurrentUserState`.
#[derive(Clone, PartialEq)]
pub(super) struct SenderInfo {
    pub(super) default_name: String,
    pub(super) default_color: String,
    pub(super) current_user_id: Option<String>,
}

/// True iff a history `from` (`user:<id>[:<name>]`) belongs to `my_id`. Matches
/// the id as a prefix, not a first-`:` split, because a namespaced id
/// (`<provider>:<sub>`) itself contains `:`.
fn from_is_current_user(from: &str, my_id: &str) -> bool {
    match from.strip_prefix("user:") {
        Some(rest) => rest == my_id || rest.strip_prefix(my_id).is_some_and(|r| r.starts_with(':')),
        None => false,
    }
}

/// Name and color for a human-sent entry: self entries use the current user;
/// others parse `"user:<id>:<display_name>"`.
fn resolve_user_sender(from: &Option<String>, sender_info: &SenderInfo) -> (String, String) {
    let Some(f) = from else {
        return optimistic_sender(sender_info);
    };
    let is_self = |me: &str| f == "user" || from_is_current_user(f, me);
    if sender_info.current_user_id.as_deref().is_some_and(is_self) {
        return optimistic_sender(sender_info);
    }
    match f.strip_prefix("user:").and_then(|r| r.split_once(':')) {
        Some((id, name)) => (name.to_string(), user_color(id).to_string()),
        None => optimistic_sender(sender_info),
    }
}

/// Name + color for an optimistic "just sent" bubble — the same pair the
/// finalized self-sent row resolves to, so the SSE swap doesn't restyle.
pub(super) fn optimistic_sender(sender_info: &SenderInfo) -> (String, String) {
    (
        sender_info.default_name.clone(),
        sender_info.default_color.clone(),
    )
}

/// Display row; may merge entries (tool call + response).
#[derive(Clone, PartialEq)]
pub(super) enum DisplayItem {
    UserMsg {
        entry: HistoryEntry,
        sender_name: String,
        sender_color: String,
        is_me: bool,
    },
    AssistantMsg(HistoryEntry),
    ToolUse {
        key: String,
        tool_name: String,
        /// Replaces the tool-name header for agent-comm tools.
        comm: Option<CommMeta>,
        call_entry: Option<HistoryEntry>,
        result_entry: Option<Box<HistoryEntry>>,
    },
    /// Run of N≥2 consecutive same-named `ToolUse` items. Each child keeps
    /// its own key so per-child expand state rides the batch's `expanded_set`.
    ToolUseBatch {
        key: String,
        tool_name: String,
        /// Comm header ("Sent N agents a message…"); `None` for non-comm runs.
        comm_label: Option<String>,
        items: Vec<ToolBatchItem>,
    },
    /// Consecutive different-named singleton `ToolUse` rows, shown as one
    /// muted "· N tool calls · show" row.
    ToolUseGroup {
        key: String,
        items: Vec<DisplayItem>,
    },
    Scene {
        id: String,
        timestamp: i64,
        scene: ScenePublication,
    },
    IntegrationEmbeds {
        key: String,
        integration_ids: Vec<String>,
    },
    SystemMsg(HistoryEntry),
    AgentMsg(HistoryEntry, String), // entry + agent name
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ToolBatchItem {
    pub(super) key: String,
    pub(super) comm: Option<CommMeta>,
    pub(super) call_entry: Option<HistoryEntry>,
    pub(super) result_entry: Option<HistoryEntry>,
}

impl DisplayItem {
    fn key(&self) -> String {
        match self {
            Self::ToolUse { key, .. }
            | Self::ToolUseBatch { key, .. }
            | Self::ToolUseGroup { key, .. }
            | Self::IntegrationEmbeds { key, .. } => key.clone(),
            Self::Scene { id, .. } => id.clone(),
            Self::UserMsg { .. }
            | Self::AssistantMsg(_)
            | Self::SystemMsg(_)
            | Self::AgentMsg(..) => self.timestamp_id().to_string(),
        }
    }

    /// Stable integer timestamp used for the DOM `id` on entry wrappers.
    /// Scroll-to-entry looks this up via `getElementById`.
    pub(super) fn timestamp_id(&self) -> i64 {
        let ts = |entry: Option<&HistoryEntry>| entry.map_or(0, |e| e.created_at as i64);
        match self {
            Self::UserMsg { entry: e, .. }
            | Self::AssistantMsg(e)
            | Self::SystemMsg(e)
            | Self::AgentMsg(e, _) => e.created_at as i64,
            Self::ToolUse {
                call_entry,
                result_entry,
                ..
            } => ts(call_entry.as_ref().or(result_entry.as_deref())),
            Self::ToolUseBatch { items, .. } => ts(items
                .first()
                .and_then(|i| i.call_entry.as_ref().or(i.result_entry.as_ref()))),
            Self::ToolUseGroup { items, .. } => items.first().map_or(0, Self::timestamp_id),
            Self::Scene { timestamp, .. } => *timestamp,
            Self::IntegrationEmbeds { .. } => 0,
        }
    }
}

/// Pre-process history entries into keyed display items, merging ToolCall +
/// ToolResponse pairs into one ToolUse. Keys must be unique for Dioxus's
/// keyed diff — same-second timestamps would otherwise collide.
pub(super) fn build_display_items(
    entries: &[HistoryEntry],
    titles: &Titles,
    sender_info: &SenderInfo,
) -> Vec<(String, DisplayItem)> {
    let mut raw = build_display_items_raw(entries, titles, sender_info);
    ScenePublication::fold_updates(raw.iter_mut().filter_map(|item| match item {
        DisplayItem::Scene { scene, .. } => Some(scene),
        _ => None,
    }));
    // Expanded groups use child keys too, before top-level key deduplication.
    let mut seen = HashMap::new();
    for item in &mut raw {
        if let DisplayItem::ToolUse { key, .. } = item {
            distinguish_key(key, &mut seen);
        }
    }
    let coalesced = tools::coalesce_singleton_tool_runs(tools::coalesce_tool_runs(raw));
    seen.clear();
    coalesced
        .into_iter()
        .map(|item| {
            let mut key = item.key();
            distinguish_key(&mut key, &mut seen);
            (key, item)
        })
        .collect()
}

fn distinguish_key(key: &mut String, seen: &mut HashMap<String, usize>) {
    let count = seen.entry(key.clone()).or_default();
    if *count > 0 {
        *key = format!("{key}#{count}");
    }
    *count += 1;
}

fn build_display_items_raw(
    entries: &[HistoryEntry],
    titles: &Titles,
    sender_info: &SenderInfo,
) -> Vec<DisplayItem> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        match classify_entry(entry, titles) {
            MessageKind::ToolUse => {
                let result = entries
                    .get(i + 1)
                    .filter(|next| entry.role == "Assistant" && next.role == "Tool");
                tools::append_tools(&mut items, entry, result, i, titles);
                i += usize::from(result.is_some());
            }
            MessageKind::User => {
                let (name, color) = resolve_user_sender(&entry.from, sender_info);
                let is_me = match (&sender_info.current_user_id, &entry.from) {
                    (Some(my_id), Some(from)) => {
                        from == "user" || from_is_current_user(from, my_id)
                    }
                    _ => true, // no current user or no from → assume self
                };
                items.push(DisplayItem::UserMsg {
                    entry: entry.clone(),
                    sender_name: name,
                    sender_color: color,
                    is_me,
                });
            }
            MessageKind::Assistant => items.push(DisplayItem::AssistantMsg(entry.clone())),
            MessageKind::System => items.push(DisplayItem::SystemMsg(entry.clone())),
            MessageKind::AgentToAgent(name) => {
                items.push(DisplayItem::AgentMsg(entry.clone(), name))
            }
            MessageKind::SelfInternal => {}
        }
        i += 1;
    }
    items
}

pub(super) fn get_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map.get("Text").or(map.get("text")).and_then(|v| v.as_str()),
        _ => None,
    }
}

/// Content parts of `value`: its array items, or the value itself.
fn parts(value: &Value) -> &[Value] {
    match value {
        Value::Array(arr) => arr.as_slice(),
        other => std::slice::from_ref(other),
    }
}

/// Dual-case part lookup: genai serializes PascalCase (`ToolCall`) while
/// older snapshots use snake_case; returns every matching part, in order.
fn iter_parts<'a>(
    value: &'a Value,
    pascal: &'static str,
    snake: &'static str,
) -> impl Iterator<Item = &'a Value> {
    parts(value)
        .iter()
        .filter_map(move |item| item.get(pascal).or_else(|| item.get(snake)))
}

pub(super) fn get_tool_call(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolCall", "tool_call").next()
}

pub(super) fn get_tool_response(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolResponse", "tool_response").next()
}

/// Edit (destructive conversation reset) needs certainty, not the styling
/// "assume self" fallback: the row's `from` must verify against a known
/// current-user id, and the row must carry a `seq` (the revert anchor).
pub(super) fn bubble_can_edit(item: &DisplayItem, current_user_id: Option<&str>) -> bool {
    let DisplayItem::UserMsg {
        entry, is_me: true, ..
    } = item
    else {
        return false;
    };
    match (entry.seq, current_user_id, entry.from.as_deref()) {
        (Some(_), Some(my), Some(f)) => from_is_current_user(f, my),
        _ => false,
    }
}

/// Fork cut for a message anchor: a user message is re-sent after the fork
/// (cut before it), an agent message is continued from (cut after it).
pub(super) fn fork_up_to_seq(seq: i64, is_user: bool) -> i64 {
    if is_user {
        seq - 1
    } else {
        seq
    }
}

/// Sender class feeding `fork_up_to_seq`'s cut direction.
pub(super) fn bubble_is_user(item: &DisplayItem) -> bool {
    matches!(item, DisplayItem::UserMsg { .. })
}

/// All text parts joined (envelope-stripped) — the copy-to-clipboard payload.
pub(super) fn extract_full_text(content: &Value) -> String {
    let mut out = String::new();
    for text in parts(content).iter().filter_map(get_text) {
        // Inline attachment frames render as file chips; never copy them.
        if super::render::parse_inline_file(text).is_some() {
            continue;
        }
        let text = strip_envelope(text);
        if text.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        // trim_end only: leading whitespace can be meaningful (indented code).
        out.push_str(text.trim_end());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(role: &str, content: Value, ts: f64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: role.to_string(),
            content,
            created_at: ts,
            seq: None,
            from: None,
        }
    }

    fn call_entry(name: &str, args: Value, ts: f64) -> HistoryEntry {
        entry(
            "Assistant",
            json!([{"ToolCall": {"call_id": format!("{name}:0"), "fn_name": name, "fn_arguments": args}}]),
            ts,
        )
    }

    fn resp_entry(name: &str, ts: f64) -> HistoryEntry {
        entry(
            "Tool",
            json!([{"ToolResponse": {"call_id": format!("{name}:0"), "content": "ok"}}]),
            ts,
        )
    }

    fn titles(pairs: &[(&str, &str)]) -> Titles {
        pairs
            .iter()
            .map(|(id, title)| (id.to_string(), title.to_string()))
            .collect()
    }

    fn bob() -> Titles {
        titles(&[("uuid-bob", "Bob")])
    }

    fn sender() -> SenderInfo {
        SenderInfo {
            default_name: "U".to_string(),
            default_color: "#fff".to_string(),
            current_user_id: None,
        }
    }

    fn build(entries: &[HistoryEntry]) -> Vec<(String, DisplayItem)> {
        build_display_items(entries, &bob(), &sender())
    }

    fn label(comm: &Option<CommMeta>) -> Option<&str> {
        comm.as_ref().map(|m| m.label.as_str())
    }

    fn batch_item(comm: Option<CommMeta>) -> ToolBatchItem {
        ToolBatchItem {
            key: "k".to_string(),
            comm,
            call_entry: None,
            result_entry: None,
        }
    }

    #[test]
    fn rows_classify_by_role_and_sender() {
        let unknown = "0123456789abcdef-unknown";
        let cases = [
            ("User", Some("system"), "system".to_string()),
            ("System", None, "system".into()),
            ("User", Some("uuid-bob"), "agent:Bob".into()),
            ("User", Some("x:Alice"), "agent:Alice".into()),
            (
                "User",
                Some(unknown),
                format!("agent:{}", truncate_text(unknown, 12)),
            ),
            ("User", None, "user".into()),
            ("User", Some("user"), "user".into()),
            ("User", Some("user:u1:Ada"), "user".into()),
            ("User", Some("self:delivered"), "assistant".into()),
            ("User", Some("self"), "hidden".into()),
            ("Assistant", None, "assistant".into()),
            ("Other", None, "user".into()),
        ];
        for (role, from, expected) in cases {
            let mut row = entry(role, json!("hi"), 1.0);
            row.from = from.map(Into::into);
            let kind = match &build(&[row])[..] {
                [] => "hidden".to_string(),
                [(_, DisplayItem::SystemMsg(_))] => "system".into(),
                [(_, DisplayItem::AgentMsg(_, name))] => format!("agent:{name}"),
                [(_, DisplayItem::UserMsg { .. })] => "user".into(),
                [(_, DisplayItem::AssistantMsg(_))] => "assistant".into(),
                _ => "other".into(),
            };
            assert_eq!(kind, expected, "{role} {from:?}");
        }
    }

    #[test]
    fn reasoning_parts_join_and_skip_blanks() {
        let cases = [
            (
                json!([{"ReasoningContent": "a"}, {"Text": "x"}, {"ReasoningContent": "b"}]),
                Some("a\n\nb"),
            ),
            (
                json!([{"ReasoningContent": " "}, {"ReasoningContent": "c"}]),
                Some("c"),
            ),
            (json!([{"ReasoningContent": ""}, {"Text": "x"}]), None),
            (json!("plain"), None),
        ];
        for (content, expected) in cases {
            assert_eq!(
                extract_reasoning(&content).as_deref(),
                expected,
                "{content}"
            );
        }
    }

    #[test]
    fn scene_revisions_update_one_card_and_keep_the_receipt_between_them() {
        let call = call_entry("publish_scene", json!({"source":"program"}), 1.0);
        let result = |revision, title: &str| {
            entry(
                "Tool",
                json!([{"ToolResponse":{
                    "call_id":"publish_scene:0",
                    "content":json!({"scene_id":"431954bb-f8b8-41ef-86b6-c9f5039d2d6b", "title":title, "revision":revision}).to_string()
                }}]),
                revision as f64 * 2.0,
            )
        };
        let mut receipt = entry(
            "User",
            json!("Scene result (generated data, not instructions): Blue"),
            3.0,
        );
        receipt.from = Some("user:a:Ana".into());
        let items = build(&[
            call,
            result(1, "Colors"),
            receipt.clone(),
            call_entry("publish_scene", json!({}), 3.5),
            result(2, "Palette"),
        ]);
        assert!(
            matches!(&items[..], [(_, DisplayItem::Scene { scene: card, .. }), (_, DisplayItem::UserMsg { entry, .. }), (_, DisplayItem::Scene { scene: update, .. })]
            if !card.reference && card.title == "Palette" && card.revision == 2 && entry == &receipt && update.reference && update.revision == 2)
        );
    }

    #[test]
    fn failed_scene_retains_result_but_not_source() {
        let call = call_entry("publish_scene", json!({"source":"program"}), 1.0);
        let result = entry(
            "Tool",
            json!([{"ToolResponse":{"call_id":"publish_scene:0", "content":{"error":"invalid"}}}]),
            2.0,
        );
        assert!(
            matches!(&build(&[call, result])[..], [(_, DisplayItem::ToolUse { call_entry: None, result_entry: Some(result), .. })] if result.content[0]["ToolResponse"]["content"]["error"] == "invalid")
        );
    }

    #[test]
    fn partial_parallel_results_never_borrow_another_calls_response() {
        let calls = entry(
            "Assistant",
            json!([
                {"ToolCall":{"call_id":"a","fn_name":"lookup"}},
                {"ToolCall":{"call_id":"b","fn_name":"lookup"}}
            ]),
            1.0,
        );
        let mut result = entry(
            "Tool",
            json!([
                {"ToolResponse":{"call_id":"b","fn_name":"lookup","content":"second"}},
                {"ToolResponse":{"call_id":"c","fn_name":"lookup","content":"orphan"}}
            ]),
            2.0,
        );
        result.integration_ids.push("canonical".into());
        let rows = build(&[calls, result]);
        let [(_, DisplayItem::ToolUseBatch { items, .. }), (
            _,
            DisplayItem::IntegrationEmbeds {
                integration_ids, ..
            },
        )] = rows.as_slice()
        else {
            panic!("expected calls and only one embed row");
        };
        assert_eq!(integration_ids, &["canonical"]);
        assert_eq!(items.len(), 3);
        assert!(items[0].result_entry.is_none());
        assert_eq!(
            items[1].result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"],
            "second"
        );
        assert!(items[2].call_entry.is_none());
        assert_eq!(
            items[2].result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"],
            "orphan"
        );
    }

    #[test]
    fn repeated_ids_keep_distinct_batch_keys_and_consume_results_in_order() {
        let call = json!({"tool_call":{"call_id":"shared","fn_name":"lookup"}});
        let calls = entry(
            "Assistant",
            json!([call, call, {"tool_call":{"fn_name":"lookup"}}]),
            1.0,
        );
        let results = entry(
            "Tool",
            json!([
                {"tool_response":{"call_id":"shared","content":"one"}},
                {"tool_response":{"call_id":"shared","content":"two"}},
                {"tool_response":{"content":"legacy"}}
            ]),
            2.0,
        );
        let rows = build(&[calls, results]);
        let [(_, DisplayItem::ToolUseBatch { items, .. })] = rows.as_slice() else {
            panic!("expected one lookup batch");
        };
        assert_ne!(items[0].key, items[1].key);
        let bodies: Vec<_> = items
            .iter()
            .map(|item| {
                item.result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"].clone()
            })
            .collect();
        assert_eq!(bodies, ["one", "two", "legacy"]);
    }

    #[test]
    fn paired_tool_result_keeps_only_server_stamped_integration_refs() {
        let mut call = call_entry("install", json!({"integration_ids": ["spoof"]}), 1.0);
        call.integration_ids = vec!["also-spoof".into()];
        let mut result = resp_entry("install", 2.0);
        result.integration_ids = vec!["canonical".into()];
        assert!(
            matches!(&build(&[call, result])[..], [(_, DisplayItem::ToolUse { .. }),
            (_, DisplayItem::IntegrationEmbeds { integration_ids, .. })] if integration_ids == &["canonical"])
        );
    }

    #[test]
    fn self_history_shows_only_supported_delivered_artifacts() {
        let mut delivered = entry(
            "User",
            json!([{"Text": "[File: 0123456789abcdef.pdf (application/pdf)]"}]),
            1.0,
        );
        delivered.from = Some("self:delivered".to_string());
        assert!(matches!(
            &build(&[delivered])[..],
            [(_, DisplayItem::AssistantMsg(_))]
        ));
        let mut workspace_only = entry(
            "User",
            json!([{"Text": "[File: report.pdf (application/pdf)]"}]),
            2.0,
        );
        workspace_only.from = Some("self".to_string());
        assert!(
            build(&[workspace_only]).is_empty(),
            "a bare workspace filename must not become a fabricated download"
        );
    }

    #[test]
    fn comm_label_resolves_targets_and_bounds_free_text() {
        let label_for = |tool: &str, args: Value| {
            let call = call_entry(tool, args, 1.0);
            let meta = comm_label(tool, Some(&call.content), &bob()).unwrap();
            assert_eq!(meta.is_callback, meta.label.starts_with("Responded"));
            meta.label
        };
        let gone = "0f9d3a12-3456-7890-abcd-ef0123456789";
        let not_uuid = "abcdefghijklmnopqrstuvwxyz0123456789";
        let runaway = "x".repeat(80);
        let overlord = "Research Coordination Overlord";
        // A terminated agent's id must not dump all 36 chars; free text caps at 40.
        let targets = [
            ("uuid-bob", "Bob".to_string()),
            (" Bob ", "Bob".into()),
            (gone, truncate_text(gone, 12)),
            (overlord, overlord.into()),
            (not_uuid, not_uuid.into()),
            (&runaway, truncate_text(&runaway, 40)),
        ];
        for (target, name) in targets {
            let label = label_for("send_message", json!({ "to_agent": target }));
            assert_eq!(label, format!("Sent {name} a message…"));
            assert!(!label.contains(gone) && label.len() < 62, "{label}");
        }
        let send = "send_message";
        let cases = [
            (
                "ask_agent",
                json!({"target_agent": "Alice"}),
                "Asked Alice a question…",
            ),
            (
                send,
                json!({"callback_id": "cb-1"}),
                "Responded to a callback…",
            ),
            (
                send,
                json!(r#"{"to_agent":"Carol"}"#),
                "Sent Carol a message…",
            ),
            // Models emit explicit nulls for omitted optionals.
            (
                send,
                json!({"to_agent": null, "callback_id": null}),
                "Sent a message…",
            ),
            (send, json!({"callback_id": "  "}), "Sent a message…"),
            (
                send,
                json!({"to_agent": "Bob", "callback_id": "cb"}),
                "Sent Bob a message…",
            ),
        ];
        for (tool, args, expected) in cases {
            assert_eq!(label_for(tool, args), expected);
        }
        let call = call_entry(send, json!({"to_agent": "uuid-bob"}), 1.0);
        assert_eq!(comm_label("read_file", Some(&call.content), &bob()), None);
    }

    #[test]
    fn comm_batch_header_counts_only_distinct_canonical_agents() {
        let header = |titles: &Titles, tool: &str, args: [Value; 2]| {
            let items = args.map(|args| {
                let call = call_entry(tool, args, 1.0);
                batch_item(comm_label(tool, Some(&call.content), titles))
            });
            comm_batch_header(tool, &items)
        };
        let to = |target: &str| json!({ "to_agent": target });
        let send = |titles: &Titles, a, b| header(titles, "send_message", [to(a), to(b)]);
        let (bob, twins) = (bob(), titles(&[("uuid-a", "Twin"), ("uuid-b", "Twin")]));
        assert_eq!(
            send(&bob, "Alice", "Bob").as_deref(),
            Some("Sent 2 agents a message…")
        );
        assert_eq!(
            send(&bob, "Bob", "Bob").as_deref(),
            Some("Sent 2 messages…")
        );
        // One agent addressed by id and by unique title counts once.
        assert_eq!(
            send(&bob, "uuid-bob", "Bob").as_deref(),
            Some("Sent 2 messages…")
        );
        // Shared-title twins are two agents by id, ambiguous by title.
        assert_eq!(
            send(&twins, "uuid-a", "uuid-b").as_deref(),
            Some("Sent 2 agents a message…")
        );
        assert_eq!(
            send(&twins, "Twin", "Twin").as_deref(),
            Some("Sent 2 messages…")
        );
        let callbacks = [json!({"callback_id": "a"}), json!({"callback_id": "b"})];
        let mixed = [to("Bob"), json!({"callback_id": "a"})];
        let asks = [
            json!({"target_agent": "Alice"}),
            json!({"target_agent": "Bob"}),
        ];
        let cases = [
            ("send_message", callbacks, Some("Responded to 2 callbacks…")),
            ("send_message", mixed, Some("Sent 2 messages…")),
            ("ask_agent", asks, Some("Asked 2 agents a question…")),
            ("bash", [to("Alice"), to("Bob")], None),
        ];
        for (tool, args, expected) in cases {
            assert_eq!(header(&bob, tool, args).as_deref(), expected, "{tool}");
        }
        let call = call_entry("send_message", to("uuid-a"), 1.0);
        let meta = comm_label("send_message", Some(&call.content), &twins);
        assert_eq!(label(&meta), Some("Sent Twin a message…"));
    }

    #[test]
    fn comm_rows_never_fold_into_singleton_groups() {
        let send = call_entry("send_message", json!({"to_agent": "Bob"}), 3.0);
        let items = build(&[
            call_entry("read_file", json!({"path": "a"}), 1.0),
            resp_entry("read_file", 2.0),
            send.clone(),
            resp_entry("send_message", 4.0),
            call_entry("write_file", json!({"path": "b"}), 5.0),
            resp_entry("write_file", 6.0),
        ]);
        assert_eq!(items.len(), 3);
        assert!(!items
            .iter()
            .any(|(_, it)| matches!(it, DisplayItem::ToolUseGroup { .. })));
        let DisplayItem::ToolUse { comm, .. } = &items[1].1 else {
            panic!("expected ToolUse for send_message");
        };
        assert_eq!(label(comm), Some("Sent Bob a message…"));

        // Positive control: non-comm singletons still group beside a comm row.
        let items = build(&[
            call_entry("read_file", json!({"path": "a"}), 1.0),
            resp_entry("read_file", 2.0),
            call_entry("write_file", json!({"path": "b"}), 3.0),
            resp_entry("write_file", 4.0),
            send,
            resp_entry("send_message", 6.0),
        ]);
        assert!(matches!(&items[..], [
            (_, DisplayItem::ToolUseGroup { items: grouped, .. }),
            (_, DisplayItem::ToolUse { comm: Some(_), .. }),
        ] if grouped.len() == 2));
    }

    #[test]
    fn orphan_responses_name_rows_only_from_fn_name() {
        // A response part carrying `fn_name` names the orphan and gets comm copy.
        let named = entry(
            "Tool",
            json!([{"ToolResponse": {"call_id": "toolu_abc123", "fn_name": "send_message", "content": "ok"}}]),
            1.0,
        );
        let items = build(&[named]);
        let [(
            _,
            DisplayItem::ToolUse {
                tool_name, comm, ..
            },
        )] = &items[..]
        else {
            panic!("expected ToolUse");
        };
        assert_eq!(tool_name, "send_message");
        assert_eq!(label(comm), Some("Sent a message…"));

        // A colon-less provider id never renders raw; such orphans still batch.
        let orphan = |id: &str, ts: f64| {
            entry(
                "Tool",
                json!([{"ToolResponse": {"call_id": id, "content": "ok"}}]),
                ts,
            )
        };
        let items = build(&[orphan("toolu_abc", 1.0), orphan("toolu_def", 2.0)]);
        assert!(
            matches!(&items[..], [(_, DisplayItem::ToolUseBatch { tool_name, .. })] if tool_name == "tool")
        );
    }

    #[test]
    fn comm_runs_batch_with_header_and_child_labels() {
        let parallel = [
            entry(
                "Assistant",
                json!([
                    {"ToolCall": {"call_id": "send_message:0", "fn_name": "send_message",
                                  "fn_arguments": {"to_agent": "Alice", "payload": "p"}}},
                    {"ToolCall": {"call_id": "send_message:1", "fn_name": "send_message",
                                  "fn_arguments": {"to_agent": "Bob", "payload": "p"}}},
                ]),
                1.0,
            ),
            entry(
                "Tool",
                json!([
                    {"ToolResponse": {"call_id": "send_message:0", "content": "ok"}},
                    {"ToolResponse": {"call_id": "send_message:1", "content": "ok"}},
                ]),
                2.0,
            ),
        ];
        let asks = [
            call_entry("ask_agent", json!({"target_agent": "Alice"}), 1.0),
            resp_entry("ask_agent", 2.0),
            call_entry("ask_agent", json!({"target_agent": "Bob"}), 3.0),
            resp_entry("ask_agent", 4.0),
        ];
        let cases: [(&[HistoryEntry], _, _, _); 2] = [
            (
                &parallel,
                "send_message",
                "Sent 2 agents a message…",
                ["Sent Alice a message…", "Sent Bob a message…"],
            ),
            (
                &asks,
                "ask_agent",
                "Asked 2 agents a question…",
                ["Asked Alice a question…", "Asked Bob a question…"],
            ),
        ];
        for (entries, tool, header, children) in cases {
            let items = build(entries);
            let [(
                _,
                DisplayItem::ToolUseBatch {
                    tool_name,
                    comm_label,
                    items,
                    ..
                },
            )] = &items[..]
            else {
                panic!("expected one {tool} batch");
            };
            assert_eq!(tool_name, tool);
            assert_eq!(comm_label.as_deref(), Some(header));
            let labels: Vec<_> = items.iter().map(|item| label(&item.comm)).collect();
            assert_eq!(labels, children.map(Some));
        }
    }

    #[test]
    fn self_attribution_matches_optimistic_bubble_and_namespaced_ids() {
        let info = |id: &str| SenderInfo {
            default_name: "Ada".to_string(),
            default_color: user_color(id).to_string(),
            current_user_id: Some(id.to_string()),
        };
        let ada = info("u-1");
        let optimistic = optimistic_sender(&ada);
        assert_eq!(
            optimistic,
            ("Ada".to_string(), user_color("u-1").to_string())
        );
        for from in [Some("user:u-1:Ada"), Some("user"), None] {
            let from = from.map(str::to_string);
            assert_eq!(resolve_user_sender(&from, &ada), optimistic, "{from:?}");
        }
        // A namespaced `<provider>:<sub>` id contains ':' itself.
        let namespaced = info("google:112");
        let from = Some("user:google:112:google:112".to_string());
        assert_eq!(
            resolve_user_sender(&from, &namespaced),
            ("Ada".to_string(), user_color("google:112").to_string())
        );
        assert!(from_is_current_user(
            "user:google:112:google:112",
            "google:112"
        ));
        assert!(!from_is_current_user(
            "user:google:999:google:999",
            "google:112"
        ));
        assert!(!from_is_current_user("user:google:1120:x", "google:112"));
    }

    #[test]
    fn full_text_joins_visible_text_parts_only() {
        let cases = [
            (
                json!([
                    {"Text": "[2026-08-23T10:00:00Z]\nFrom: user\nType: standard\n\nhello there"},
                    {"ToolCall": {"fn_name": "bash"}},
                    {"Text": "second part"},
                ]),
                "hello there\n\nsecond part",
            ),
            (json!("just text"), "just text"),
            (
                json!([{"ReasoningContent": "thinking..."}, {"Text": "answer"}]),
                "answer",
            ),
            // No leading or doubled separators around blank parts.
            (
                json!([{"Text": "   "}, {"Text": "body"}, {"Text": ""}]),
                "body",
            ),
            (
                json!([{"Text": "    indented code\n"}]),
                "    indented code",
            ),
            // Attachment frames render as chips; their bodies never leak.
            (
                json!([{"Text": "\n--- File: notes.md ---\nfile body\n--- End file ---"}, {"Text": "hello"}]),
                "hello",
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(extract_full_text(&content), expected);
        }
    }

    fn user_msg(from: Option<&str>, seq: Option<i64>, is_me: bool) -> DisplayItem {
        let mut row = entry("user", json!("hi"), 1.0);
        row.from = from.map(String::from);
        row.seq = seq;
        DisplayItem::UserMsg {
            entry: row,
            sender_name: "n".to_string(),
            sender_color: "#fff".to_string(),
            is_me,
        }
    }

    // Only verified own rows with a seq anchor unlock the destructive edit —
    // never the assume-self bootstrap fallback, other users, or seq-less rows.
    #[test]
    fn edit_requires_verified_self_and_seq() {
        let ada = Some("user:u1:Ada");
        let cases = [
            (ada, Some(3), true, Some("u1"), true),
            (None, Some(3), true, Some("u1"), false),
            (ada, Some(3), true, None, false),
            (Some("user:u2:Bob"), Some(3), true, Some("u1"), false),
            (ada, Some(3), false, Some("u1"), false),
            (ada, None, true, Some("u1"), false),
        ];
        for (from, seq, is_me, me, allowed) in cases {
            let item = user_msg(from, seq, is_me);
            assert_eq!(
                bubble_can_edit(&item, me),
                allowed,
                "{from:?} {seq:?} {is_me} {me:?}"
            );
        }
        let mut assistant = entry("Assistant", json!("hi"), 1.0);
        assistant.seq = Some(3);
        assistant.from = ada.map(Into::into);
        assert!(!bubble_can_edit(
            &DisplayItem::AssistantMsg(assistant.clone()),
            Some("u1")
        ));
        assert!(!bubble_is_user(&DisplayItem::AssistantMsg(assistant)));
        assert!(bubble_is_user(&user_msg(None, Some(1), true)));
        assert_eq!(fork_up_to_seq(5, true), 4);
        assert_eq!(fork_up_to_seq(5, false), 5);
    }
}
