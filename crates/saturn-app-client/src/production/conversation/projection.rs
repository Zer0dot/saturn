//! History projection with bounded tool detail and protected credential handling.
use saturn_app_client::surfaces::conversation::*;
use saturn_app_client::surfaces::shell::NeedsYouRow;
use serde_json::Value;

use crate::components::shell::question_answer::withheld_options;
use crate::helpers::files::{parse_file_refs, upload_url};
use crate::helpers::format::untagged;
use crate::models::{GithubCanGrant, HistoryEntry, HistoryOrigin, PendingQuestion};

pub(super) fn compacting(node: &crate::models::AgentNode) -> Option<CompactingInfo> {
    node.compacting.then_some(CompactingInfo {
        token_count: node.compaction_tokens,
    })
}

/// Shown only while the agent is errored; leaving errored clears it.
pub(super) fn agent_error(node: &crate::models::AgentNode) -> Option<AgentErrorDisplay> {
    (node.status == crate::models::AgentStatus::Errored).then(|| AgentErrorDisplay {
        message: node
            .error_message
            .clone()
            .filter(|message| !message.trim().is_empty()),
        drops_history: crate::components::agent_panel::retry_drops_history(
            node.error_message.as_deref(),
        ),
        can_retry: crate::production::navigation::projection::capabilities(node).retry,
    })
}

pub(super) fn protected(question: &PendingQuestion) -> bool {
    question
        .purpose
        .as_deref()
        .is_some_and(|purpose| purpose.ends_with("_credential"))
}

pub(super) fn needs_you(questions: &[PendingQuestion]) -> Vec<NeedsYouRow> {
    let mut ordered = questions.to_vec();
    ordered.sort_by(|a, b| {
        a.created_at
            .total_cmp(&b.created_at)
            .then(a.callback_id.cmp(&b.callback_id))
    });
    let mut rows: Vec<NeedsYouRow> = Vec::new();
    for question in ordered {
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.agent_id == question.agent_id)
        {
            row.pending_requests += 1;
        } else {
            rows.push(NeedsYouRow {
                agent_id: question.agent_id.clone(),
                agent_name: question.agent_title.clone(),
                pending_requests: 1,
                oldest_request_id: question.callback_id.clone(),
                safe_preview: if question.is_tool_approval() {
                    "Tool approval".into()
                } else if protected(&question) {
                    "Protected credential request".into()
                } else if !question.sub_questions.is_empty() {
                    format!("{} questions", question.sub_questions.len())
                } else {
                    question.question.chars().take(120).collect()
                },
            });
        }
    }
    rows
}

pub(super) fn request(
    question: &PendingQuestion,
    drafts: &[String],
    submitting: bool,
    error: Option<&String>,
    can_grant: GithubCanGrant,
) -> HumanRequest {
    let content = if question.is_tool_approval() {
        RequestContent::ToolApproval {
            preview: question.question.clone(),
        }
    } else if protected(question) {
        RequestContent::Protected {
            label:
                "Provide this value in the protected form. It will not appear in this conversation."
                    .into(),
        }
    } else {
        let questions: Vec<_> = if question.sub_questions.is_empty() {
            vec![QuestionDisplay {
                prompt: question.question.clone(),
                options: question.options.clone(),
                draft: drafts.first().cloned().unwrap_or_default(),
                withheld: withheld_options(
                    question.purpose.as_deref(),
                    &question.options,
                    can_grant,
                ),
            }]
        } else {
            question
                .sub_questions
                .iter()
                .enumerate()
                .map(|(index, sub)| QuestionDisplay {
                    prompt: sub.question.clone(),
                    options: sub.options.clone(),
                    draft: drafts.get(index).cloned().unwrap_or_default(),
                    withheld: Vec::new(),
                })
                .collect()
        };
        RequestContent::Questions(questions)
    };
    HumanRequest {
        id: question.callback_id.clone(),
        agent_name: question.agent_title.clone(),
        content,
        state: if submitting {
            RequestState::Submitting
        } else if let Some(error) = error {
            RequestState::Failed(error.clone())
        } else {
            RequestState::Pending
        },
    }
}

pub(super) fn text(content: &Value) -> String {
    match content {
        Value::String(text) => strip_envelope(text).to_owned(),
        Value::Array(parts) => parts
            .iter()
            .map(text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        Value::Object(map) => map
            .get("Text")
            .or_else(|| map.get("text"))
            .and_then(Value::as_str)
            .map(strip_envelope)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

fn strip_envelope(text: &str) -> &str {
    if text.starts_with('[') {
        if let Some(start) = text.find("\nType:") {
            if let Some(body) = text[start..].find("\n\n") {
                return &text[start + body + 2..];
            }
        }
    }
    text
}

pub(super) fn own_sender(from: Option<&str>, me: Option<&str>) -> bool {
    let (Some(from), Some(me)) = (from, me) else {
        return false;
    };
    from == "user"
        || from.strip_prefix("user:").is_some_and(|rest| {
            rest == me
                || rest
                    .strip_prefix(me)
                    .is_some_and(|tail| tail.starts_with(':'))
        })
}

pub(super) fn can_edit(entry: &HistoryEntry, me: &str) -> bool {
    entry.role.eq_ignore_ascii_case("user")
        && entry
            .origin
            .is_none_or(|origin| origin == HistoryOrigin::User)
        && entry.message_id.is_some()
        && entry.msg_type == Some(crate::models::HistorySourceType::Standard)
        && entry
            .from
            .as_deref()
            .is_some_and(|from| from.starts_with("user:") && own_sender(Some(from), Some(me)))
}

pub(super) fn stable_id(entry: &HistoryEntry) -> String {
    if let Some(id) = &entry.message_id {
        return id.clone();
    }
    if let Some(seq) = entry.seq {
        return format!("history-{seq}");
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entry.role.hash(&mut hasher);
    entry.created_at.to_bits().hash(&mut hasher);
    entry.from.hash(&mut hasher);
    entry.origin.hash(&mut hasher);
    entry.content.to_string().hash(&mut hasher);
    format!("legacy-{:x}", hasher.finish())
}

/// Authenticated sender namespaces, not roles or prose, identify pending authors.
pub(super) fn pending_transcript_entry(
    message: &crate::models::InboxMessage,
    fallback: HumanMessage,
    agent_name: Option<&str>,
) -> TranscriptEntry {
    if let Some(sender) = message
        .sender
        .as_ref()
        .filter(|sender| sender.kind == "agent")
    {
        let label = match sender.id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => match agent_name.filter(|name| !name.is_empty()) {
                Some(name) => format!("{id}:{name}"),
                None => id.to_owned(),
            },
            None => "Agent".into(),
        };
        return TranscriptEntry::Activity(ActivityBlock {
            id: format!("activity-{}", message.id),
            events: vec![note(&message.id, "Agent message", &label, &message.payload)],
        });
    }
    if message
        .sender
        .as_ref()
        .is_none_or(|sender| sender.kind != "system")
    {
        return TranscriptEntry::Human(fallback);
    }
    // Match the real runtime's HistoryOrigin::delivered classification. Prefixes
    // are inspected only after the authenticated System namespace is established.
    let origin = if message.payload.starts_with("[trigger:schedule:") {
        HistoryOrigin::Schedule
    } else if message.payload.starts_with("[trigger:watcher:") {
        HistoryOrigin::Watcher
    } else if message.payload.starts_with("[trigger:webhook:") {
        HistoryOrigin::Webhook
    } else {
        HistoryOrigin::Runtime
    };
    system_activity(&message.id, origin, &message.payload)
}

fn system_activity(id: &str, origin: HistoryOrigin, body: &str) -> TranscriptEntry {
    let label = origin.activity_label().unwrap_or("Runtime update");
    TranscriptEntry::Activity(ActivityBlock {
        // Same block/event keys as persisted projection, including on reload.
        id: format!("activity-{id}"),
        events: vec![note(id, label, label, untagged(body))],
    })
}

/// A non-tool activity line: runtime notice, peer message or reasoning.
pub(super) fn note(id: &str, arrival: &str, origin: &str, detail: &str) -> ActivityEvent {
    ActivityEvent {
        id: id.to_owned(),
        tool_call_id: None,
        arrival_label: arrival.into(),
        detail: ActivityDetail::System {
            origin: origin.into(),
            detail: detail.into(),
        },
    }
}

fn attachments(entry: &HistoryEntry, agent: &str) -> Vec<AttachmentDisplay> {
    parse_file_refs(entry, agent)
        .iter()
        .map(|file| uploaded_attachment(&file.filename, &file.mime_type))
        .collect()
}

#[derive(Clone)]
pub(super) struct ToolIdentity {
    name: String,
    task_description: Option<String>,
}

pub(super) fn tool_names(
    entries: &[HistoryEntry],
) -> std::collections::HashMap<String, ToolIdentity> {
    entries
        .iter()
        .flat_map(|entry| entry.content.as_array().into_iter().flatten())
        .filter_map(|part| part.get("ToolCall").or_else(|| part.get("tool_call")))
        .filter_map(|call| {
            Some((
                call.get("call_id")?.as_str()?.to_owned(),
                ToolIdentity {
                    name: call.get("fn_name")?.as_str()?.to_owned(),
                    task_description: super::detail::task_description(
                        call.get("task_description").unwrap_or(&Value::Null),
                        call.get("fn_arguments").unwrap_or(&Value::Null),
                    ),
                },
            ))
        })
        .collect()
}

#[cfg(test)]
fn history_entries(entries: &[HistoryEntry]) -> Vec<TranscriptEntry> {
    history_entries_named(entries, "a", "u", &tool_names(entries))
}

pub(super) fn history_entries_named(
    entries: &[HistoryEntry],
    agent: &str,
    me: &str,
    names: &std::collections::HashMap<String, ToolIdentity>,
) -> Vec<TranscriptEntry> {
    let mut output = Vec::new();
    for entry in entries {
        let id = stable_id(entry);
        let body = text(&entry.content);
        let role = entry.role.to_ascii_lowercase();
        let from = entry.from.as_deref();
        // Provenance wins over the provider-facing role (e.g. the cap notice
        // is Assistant for protocol continuity, but never agent-authored).
        let runtime_label = match entry.origin {
            Some(origin) => origin.activity_label(),
            None => (from == Some("system") || role == "system").then_some("Runtime update"),
        };
        let human_origin = match entry.origin {
            Some(HistoryOrigin::User) => true,
            None => {
                role == "user"
                    && from.is_some_and(|from| from == "user" || from.starts_with("user:"))
            }
            _ => false,
        };
        if let Some(label) = runtime_label {
            let detail = if entry.origin == Some(HistoryOrigin::Compaction) {
                "Earlier context was compacted. The internal summary is not shown.".to_owned()
            } else {
                untagged(&body).to_owned()
            };
            if !detail.is_empty() {
                activity(&mut output, note(&id, label, label, &detail));
            }
        } else if human_origin {
            let own = own_sender(from, Some(me));
            let sender = if own {
                "You".to_owned()
            } else {
                from.and_then(|from| from.strip_prefix("user:"))
                    .and_then(|rest| rest.rsplit_once(':'))
                    .map(|(_, name)| name.to_owned())
                    .unwrap_or_else(|| "Person".into())
            };
            output.push(TranscriptEntry::Human(HumanMessage {
                id,
                sender_id: if own {
                    me.to_owned()
                } else {
                    from.unwrap_or("unknown").to_owned()
                },
                sender_name: sender,
                text: body,
                attachments: attachments(entry, agent),
                can_edit: can_edit(entry, me),
            }));
        } else if role == "assistant" || from == Some("self:delivered") {
            let reasoning = entry
                .content
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part.get("ReasoningContent").and_then(Value::as_str))
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !reasoning.is_empty() {
                let reasoning = note(
                    &format!("{id}-reasoning"),
                    "Thinking",
                    "Reasoning",
                    &reasoning,
                );
                activity(&mut output, reasoning);
            }
            let body = super::compacted::boundary_prose(&body);
            if !body.is_empty() {
                output.push(TranscriptEntry::Assistant {
                    id: id.clone(),
                    text: body.into_owned(),
                    streaming: false,
                    attachments: attachments(entry, agent),
                });
            }
            tool_events(&mut output, &entry.content, &id, names, None);
        } else if role == "tool" {
            tool_events(&mut output, &entry.content, &id, names, Some(agent));
            let ids = entry.tool_integration_ids();
            if !ids.is_empty() {
                output.push(TranscriptEntry::IntegrationEmbeds {
                    id: format!("{id}-integrations"),
                    integration_ids: ids.to_vec(),
                });
            }
        } else if let Some(items) = super::compacted::items(entry) {
            compacted_events(&mut output, entry, agent, &id, items);
        } else if !body.is_empty() {
            let sender = from.unwrap_or("Agent");
            activity(&mut output, note(&id, "Agent message", sender, &body));
        }
    }
    output
}

/// Compaction-projected tool rows, shown like the tool rows they replaced.
fn compacted_events(
    output: &mut Vec<TranscriptEntry>,
    entry: &HistoryEntry,
    agent: &str,
    row: &str,
    items: Vec<super::compacted::Item>,
) {
    use super::compacted::Item;
    for (index, item) in items.into_iter().enumerate() {
        let (key, name, status, payload) = match item {
            Item::Prose(text) => {
                let prose = HistoryEntry {
                    content: Value::String(text.clone()),
                    ..entry.clone()
                };
                output.push(TranscriptEntry::Assistant {
                    id: format!("{row}-text-{index}"),
                    text,
                    streaming: false,
                    attachments: attachments(&prose, agent),
                });
                continue;
            }
            Item::Call {
                key,
                name,
                arguments,
            } => (Some(key), name, "Called", Value::String(arguments)),
            Item::Result {
                key,
                name,
                metadata,
            } => {
                let payload = Value::String(metadata);
                let status = if super::detail::failed(&payload) {
                    "Failed"
                } else {
                    "Completed"
                };
                (key, name, status, payload)
            }
        };
        if name == "publish_scene" && status == "Called" {
            continue;
        }
        activity(
            output,
            ActivityEvent {
                tool_call_id: key,
                id: format!("{row}-tool-{index}"),
                arrival_label: format!("{status} {name}"),
                detail: ActivityDetail::Tool {
                    name,
                    status: status.to_owned(),
                    detail: super::detail::display(&payload),
                },
            },
        );
    }
}

fn activity(output: &mut Vec<TranscriptEntry>, event: ActivityEvent) {
    if let Some(TranscriptEntry::Activity(block)) = output.last_mut() {
        block.events.push(event);
    } else {
        output.push(TranscriptEntry::Activity(ActivityBlock {
            id: format!("activity-{}", event.id),
            events: vec![event],
        }));
    }
}

fn tool_events(
    output: &mut Vec<TranscriptEntry>,
    content: &Value,
    row: &str,
    names: &std::collections::HashMap<String, ToolIdentity>,
    result_owner: Option<&str>,
) {
    let parts: Vec<&Value> = content
        .as_array()
        .map(|parts| parts.iter().collect())
        .unwrap_or_else(|| vec![content]);
    for (index, part) in parts.into_iter().enumerate() {
        let (value, status, payload) =
            if let Some(call) = part.get("ToolCall").or_else(|| part.get("tool_call")) {
                (
                    call,
                    "Called",
                    call.get("fn_arguments")
                        .or_else(|| call.get("arguments"))
                        .unwrap_or(&Value::Null),
                )
            } else if let Some(result) = part
                .get("ToolResponse")
                .or_else(|| part.get("tool_response"))
            {
                let payload = result.get("content").unwrap_or(&Value::Null);
                (
                    result,
                    if super::detail::failed(payload) {
                        "Failed"
                    } else {
                        "Completed"
                    },
                    payload,
                )
            } else {
                continue;
            };
        let name = value
            .get("fn_name")
            .or_else(|| value.get("tool_name"))
            .or_else(|| value.get("name"))
            .and_then(Value::as_str)
            .or_else(|| {
                value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .and_then(|id| names.get(id).map(|identity| identity.name.as_str()))
            })
            .unwrap_or("Tool");
        if name == "publish_scene" {
            if status == "Called" {
                // The scene program is never tool-detail prose.
                continue;
            }
            if let (Some(agent), "Completed", Some(scene)) =
                (result_owner, status, ScenePublication::from_result(payload))
            {
                output.push(TranscriptEntry::Scene {
                    id: format!("{row}-scene-{index}"),
                    agent_id: agent.to_owned(),
                    scene,
                });
                continue;
            }
        }
        let task = if status == "Called" {
            super::detail::task_description(
                value.get("task_description").unwrap_or(&Value::Null),
                payload,
            )
        } else {
            value
                .get("call_id")
                .and_then(Value::as_str)
                .and_then(|id| names.get(id))
                .and_then(|identity| identity.task_description.clone())
        };
        // Extracted UI prose must not reappear unsanitized among the tool inputs.
        let display_arguments = (status == "Called"
            && value.get("task_description").is_some_and(Value::is_string))
        .then(|| {
            let mut arguments = payload
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or_else(|| payload.clone());
            if let Some(arguments) = arguments.as_object_mut() {
                arguments.remove("_task_description");
            }
            arguments
        });
        let id = format!("{row}-tool-{index}");
        activity(
            output,
            ActivityEvent {
                tool_call_id: value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
                id,
                arrival_label: task.unwrap_or_else(|| format!("{status} {name}")),
                detail: ActivityDetail::Tool {
                    name: name.to_owned(),
                    status: status.to_owned(),
                    detail: super::detail::display(display_arguments.as_ref().unwrap_or(payload)),
                },
            },
        );
    }
}

pub(super) fn uploaded_attachment(path: &str, mime: &str) -> AttachmentDisplay {
    let mime = if mime.is_empty() {
        match path
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "",
        }
    } else {
        mime
    };
    AttachmentDisplay {
        id: format!("file:{path}"),
        name: path.rsplit('/').next().unwrap_or(path).to_owned(),
        detail: mime.to_owned(),
        state: AttachmentState::Ready,
        image_src: (mime.starts_with("image/") && !mime.starts_with("image/svg+xml"))
            .then(|| upload_url(path)),
    }
}

/// Default/missing legacy timestamps and values outside the browser Date range are unknown.
#[cfg(any(target_arch = "wasm32", test))]
pub(super) fn valid_recorded_timestamp(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= 8_640_000_000_000.0
}

pub(super) fn recorded_dates(
    entries: &[HistoryEntry],
) -> std::collections::HashMap<String, RecordedMessageDate> {
    #[cfg(target_arch = "wasm32")]
    {
        // Reuse ICU setup across this projection, but pick up the browser's
        // current timezone on the next projection, not just on page load.
        let mut format = None;
        entries
            .iter()
            .filter_map(|entry| {
                if !valid_recorded_timestamp(entry.created_at) {
                    return None;
                }
                let date =
                    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(entry.created_at * 1000.0));
                if !date.get_time().is_finite() {
                    return None;
                }
                let format = format.get_or_insert_with(|| {
                    let locales = js_sys::Array::of1(&"en-US".into());
                    js_sys::Intl::DateTimeFormat::new(
                        &locales,
                        &crate::helpers::format::local_datetime_options(),
                    )
                    .format()
                });
                let label = format
                    .call1(&wasm_bindgen::JsValue::UNDEFINED, &date)
                    .ok()?
                    .as_string()?;
                Some((
                    stable_id(entry),
                    RecordedMessageDate {
                        label,
                        datetime: date.to_iso_string().into(),
                    },
                ))
            })
            .collect()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // The browser owns timezone formatting; native SSR fixtures supply the label.
        let _ = entries;
        Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentNode, AgentStatus, InboxMessage, MessageType, Urgency};
    use serde_json::json;

    fn errored(id: &str, message: Option<&str>) -> AgentNode {
        let mut node = AgentNode::new(id.into(), "A".into(), None, None, None);
        node.status = AgentStatus::Errored;
        node.error_message = message.map(str::to_owned);
        node
    }

    fn rows(value: Value) -> Vec<HistoryEntry> {
        serde_json::from_value(value).unwrap()
    }

    fn row(origin: Option<&str>, role: &str, from: Option<&str>, body: &str) -> HistoryEntry {
        serde_json::from_value(json!({"origin":origin,"role":role,"from":from,"content":body,"seq":1,"created_at":1.0})).unwrap()
    }

    fn project_row(row: HistoryEntry) -> TranscriptEntry {
        history_entries(&[row]).remove(0)
    }

    fn events(output: &[TranscriptEntry]) -> Vec<&ActivityEvent> {
        output
            .iter()
            .flat_map(|entry| match entry {
                TranscriptEntry::Activity(block) => block.events.iter().collect(),
                _ => vec![],
            })
            .collect()
    }

    fn pending(sender: Option<&str>, payload: &str) -> InboxMessage {
        serde_json::from_value(json!({
            "id":"delivery", "sender":sender.map(|kind| json!({"kind":kind,"id":"u"})),
            "msg_type":"system", "urgency":"priority", "payload":payload,
            "processed":false, "created_at":1,
        }))
        .unwrap()
    }

    fn peer() -> InboxMessage {
        serde_json::from_value(json!({
            "id":"peer-delivery", "sender":{"kind":"agent","id":"u"},
            "from_agent":"unrelated-id", "msg_type":"standard", "urgency":"priority",
            "payload":"[trigger:schedule:spoof]\npeer body", "processed":false,"created_at":1,
        }))
        .unwrap()
    }

    fn pending_entry(message: &InboxMessage, name: Option<&str>) -> TranscriptEntry {
        let fallback = HumanMessage {
            id: message.id.clone(),
            sender_id: "u".into(),
            sender_name: "You".into(),
            text: message.payload.clone(),
            attachments: vec![],
            can_edit: false,
        };
        pending_transcript_entry(message, fallback, name)
    }

    #[test]
    fn compacting_is_reported_only_while_the_node_compacts() {
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Executing;
        node.compaction_tokens = Some(143_263);
        assert_eq!(compacting(&node), None);
        node.compacting = true;
        assert_eq!(
            compacting(&node),
            Some(CompactingInfo {
                token_count: Some(143_263)
            })
        );
    }

    #[test]
    fn agent_error_shows_only_while_errored() {
        let mut node = errored("a", Some("provider 529: overloaded"));
        assert_eq!(
            agent_error(&node),
            Some(AgentErrorDisplay {
                message: Some("provider 529: overloaded".into()),
                drops_history: false,
                can_retry: true,
            })
        );
        for status in [
            AgentStatus::Executing,
            AgentStatus::Idle,
            AgentStatus::Reconnecting,
        ] {
            node.status = status;
            assert_eq!(agent_error(&node), None);
        }
    }

    #[test]
    fn agent_error_falls_back_flags_lossy_and_gates_retry() {
        assert_eq!(agent_error(&errored("a", None)).unwrap().message, None);
        assert_eq!(
            agent_error(&errored("a", Some("  "))).unwrap().message,
            None
        );
        let halt = errored(
            "a",
            Some("history compaction failed and cannot self-recover: too long"),
        );
        assert!(agent_error(&halt).unwrap().drops_history);
        assert!(
            !agent_error(&errored("local-1", Some("x")))
                .unwrap()
                .can_retry
        );
    }

    #[test]
    fn persisted_assistant_from_self_is_visible_and_wire_identity_is_optional() {
        let row: HistoryEntry = serde_json::from_value(json!({
            "role":"Assistant", "from":"self", "content":[{"Text":"durable reply"}],
            "seq":2,"created_at":1.0 }))
        .unwrap();
        assert!(row.message_id.is_none());
        assert!(
            matches!(project_row(row), TranscriptEntry::Assistant{text,..} if text=="durable reply")
        );
    }

    #[test]
    fn only_explicit_standard_own_canonical_human_rows_can_edit() {
        for kind in [
            None,
            Some("callback_response"),
            Some("system"),
            Some("unknown"),
            Some("standard"),
        ] {
            for owner in ["user:u:Me", "user:other:Other", "user"] {
                let row = serde_json::from_value(json!({"role":"User", "from":owner,
                    "content":"same human text", "message_id":"id", "msg_type":kind, "created_at":1.0})).unwrap();
                assert!(
                    matches!(project_row(row), TranscriptEntry::Human(row) if row.can_edit == (kind == Some("standard") && owner == "user:u:Me"))
                );
            }
        }
    }

    #[test]
    fn equal_text_messages_with_distinct_canonical_ids_remain_distinct() {
        let rows = rows(json!([
            {"role":"User", "from":"user:u:Person", "content":"same", "message_id":"one",
             "seq":1, "created_at":1.0},
            {"role":"User", "from":"user:u:Person", "content":"same", "message_id":"two",
             "seq":2, "created_at":1.0}
        ]));
        let output = history_entries(&rows);
        let ids: Vec<_> = output.iter().map(TranscriptEntry::id).collect();
        assert_eq!(ids, ["one", "two"]);
    }

    #[test]
    fn current_user_matching_supports_namespaced_ids_without_prefix_impersonation() {
        assert!(own_sender(
            Some("user:google:123:Alice"),
            Some("google:123")
        ));
        assert!(!own_sender(
            Some("user:google:1234:Other"),
            Some("google:123")
        ));
    }

    #[test]
    fn known_secrets_never_enter_visible_projection() {
        let output = history_entries(&rows(
            json!([{"role":"Assistant", "seq":1, "created_at":0.0,
            "content":[{ "ToolCall": { "fn_name": "create_mcp_integration",
                "fn_arguments": { "secret": "NEVER_VISIBLE" } } }]}]),
        ));
        let TranscriptEntry::Activity(block) = &output[0] else {
            panic!("expected tool activity")
        };
        let ActivityDetail::Tool { detail, .. } = &block.events[0].detail else {
            panic!("expected tool")
        };
        assert!(!detail.contains("NEVER_VISIBLE"));
    }

    #[test]
    fn embeds_are_adjacent_to_the_exact_tool_result_that_stamped_them() {
        let rows = rows(json!([
            {"role":"Assistant", "content":"Not a tool outcome", "seq":1, "created_at":1.0,
             "integration_ids":["ignore-assistant"]},
            {"role":"Tool", "content":[{"ToolResponse":{"call_id":"call-1",
             "content":{"integration_ids":["ignore-result-body"]}}}], "seq":2, "created_at":2.0,
             "integration_ids":["canonical"]},
            {"role":"Tool", "content":[{"ToolResponse":{"call_id":"call-2",
             "content":{"integration_ids":["ignore-old-row-body"]}}}], "seq":3, "created_at":3.0}
        ]));
        assert!(
            matches!(&history_entries(&rows)[..], [TranscriptEntry::Assistant { .. }, TranscriptEntry::Activity(_),
            TranscriptEntry::IntegrationEmbeds { id, integration_ids }, TranscriptEntry::Activity(_)]
            if id == "history-2-integrations" && integration_ids == &["canonical"])
        );
    }

    #[test]
    fn reasoning_tool_names_arguments_and_failures_remain_inspectable() {
        let output = history_entries(&rows(json!([
            {"role":"Assistant", "content":[
                {"ReasoningContent":"Plan before editing"},
                {"ToolCall":{"call_id":"call-1", "fn_name":"bash", "fn_arguments":{"command":"cargo test", "api_key":"HIDDEN"}}}
            ], "seq":1, "created_at":1.0},
            {"role":"Tool", "content":[{"ToolResponse":{"call_id":"call-1", "content":"{\"stdout\":\"failed tests\",\"error\":\"permission denied\"}"}}], "seq":2, "created_at":2.0}
        ])));
        let events = events(&output);
        assert!(events.iter().any(|event| event.id == "history-1-reasoning"
            && event.arrival_label == "Thinking"
            && matches!(&event.detail, ActivityDetail::System{origin, detail} if origin == "Reasoning" && detail == "Plan before editing")));
        assert!(events.iter().any(|event| matches!(&event.detail, ActivityDetail::Tool{name, detail, ..} if name == "bash" && detail.contains("cargo test") && !detail.contains("HIDDEN"))));
        assert!(events.iter().any(|event| matches!(&event.detail, ActivityDetail::Tool{name, status, detail} if name == "bash" && status == "Failed" && detail.contains("permission denied"))));
    }

    #[test]
    fn same_second_rows_have_distinct_sequence_keys() {
        let mut row = row(None, "Assistant", None, "same");
        let first = stable_id(&row);
        row.seq = Some(2);
        assert_ne!(first, stable_id(&row));
    }

    #[test]
    fn missing_or_invalid_dates_are_not_fabricated() {
        for timestamp in [0.0, -1.0, f64::NAN, f64::INFINITY, 8_640_000_000_001.0] {
            assert!(!valid_recorded_timestamp(timestamp));
        }
        assert!(valid_recorded_timestamp(1_795_000_123.25));
    }

    #[test]
    fn runtime_origin_precedes_assistant_role_while_real_agent_summary_remains_separate() {
        let entries = history_entries(&[
            row(
                Some("tool_round_limit"),
                "Assistant",
                Some("system"),
                "100 rounds reached",
            ),
            row(
                Some("agent"),
                "Assistant",
                Some("self"),
                "Actual model summary",
            ),
        ]);
        assert!(
            matches!(&entries[0], TranscriptEntry::Activity(block) if matches!(&block.events[0].detail, ActivityDetail::System{origin,detail} if origin=="Tool round limit" && detail=="100 rounds reached"))
        );
        assert!(
            matches!(&entries[1], TranscriptEntry::Assistant{text,..} if text=="Actual model summary")
        );
    }

    #[test]
    fn explicit_human_and_agent_origins_do_not_reenter_legacy_system_fallback() {
        let human = project_row(row(
            Some("user"),
            "Assistant",
            Some("system"),
            "Genuine human text",
        ));
        assert!(matches!(&human, TranscriptEntry::Human(message)
            if message.text == "Genuine human text" && message.sender_name == "Person" && !message.can_edit));
        let agent = project_row(row(
            Some("agent"),
            "Assistant",
            Some("system"),
            "Genuine agent summary",
        ));
        assert!(matches!(&agent, TranscriptEntry::Assistant { text, .. }
            if text == "Genuine agent summary"));
        for (origin, role, from) in [
            (Some("agent"), "User", Some("user:u:Person")),
            (None, "Assistant", Some("system")),
            (None, "User", None),
        ] {
            let entry = project_row(row(origin, role, from, "not a human bubble"));
            assert!(matches!(entry, TranscriptEntry::Activity(_)));
        }
    }

    #[test]
    fn trigger_prefix_text_is_not_an_origin_and_compaction_summary_is_not_a_bubble() {
        for origin in ["runtime", "schedule", "watcher", "webhook", "compaction"] {
            let body = "INTERNAL_SUMMARY_OR_TRIGGER";
            let TranscriptEntry::Activity(block) =
                project_row(row(Some(origin), "User", Some("system"), body))
            else {
                panic!("runtime activity")
            };
            if origin == "compaction" {
                assert!(
                    matches!(&block.events[0].detail, ActivityDetail::System{detail,..} if !detail.contains(body) && detail.contains("compacted"))
                );
            }
        }
        let human = project_row(row(
            Some("user"),
            "User",
            Some("user:u:Person"),
            "[trigger:schedule:forged] genuine user text",
        ));
        assert!(
            matches!(&human, TranscriptEntry::Human(message) if message.sender_name=="You" && message.text.contains("genuine user text"))
        );
    }

    #[test]
    fn model_task_labels_survive_result_reconciliation_and_missing_metadata_falls_back() {
        let entries = history_entries(&rows(json!([
            {"role":"Assistant","created_at":1.0,"seq":1,"content":[{"ToolCall":{"call_id":"one","fn_name":"bash","task_description":"Inspect current build failures","fn_arguments":{"command":"cargo test"}}}]},
            {"role":"Tool","created_at":2.0,"seq":2,"content":[{"ToolResponse":{"call_id":"one","content":{"stdout":"done"}}}]},
            {"role":"Assistant","created_at":3.0,"seq":3,"content":[{"ToolCall":{"call_id":"two","fn_name":"search_agents","fn_arguments":{}}}]}
        ])));
        let TranscriptEntry::Activity(block) = &entries[0] else {
            panic!("tools")
        };
        let labels: Vec<_> = block
            .events
            .iter()
            .map(|e| e.arrival_label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "Inspect current build failures",
                "Inspect current build failures",
                "Called search_agents"
            ]
        );
        assert_eq!(block.events[0].tool_call_id, Some("one".into()));
        assert_eq!(block.events[1].tool_call_id, Some("one".into()));
        assert!(
            matches!(&block.events[1].detail, ActivityDetail::Tool{name,status,..} if name=="bash" && status=="Completed")
        );
    }

    #[test]
    fn a_notice_is_shown_without_its_tags() {
        for tag in ["", "[runtime] ", "[SYSTEM NOTICE] "] {
            let shown = project_row(row(
                Some("runtime"),
                "System",
                Some("system"),
                &format!("{tag}Your tools changed: [runtime] is quoted."),
            ));
            let TranscriptEntry::Activity(block) = shown else {
                panic!("a notice is an activity")
            };
            assert!(
                matches!(&block.events[0].detail, ActivityDetail::System { detail, .. }
                    if detail == "Your tools changed: [runtime] is quoted."),
                "{tag:?}"
            );
        }
    }

    #[test]
    fn pending_system_kind_not_message_type_priority_or_prefix_selects_activity() {
        let payload = "[trigger:schedule:real-id]\nscheduled body";
        for kind in [Some("system"), Some("user"), Some("agent"), None] {
            for msg_type in [MessageType::System, MessageType::Standard] {
                let mut message = pending(kind, payload);
                message.msg_type = msg_type;
                let output = pending_entry(&message, None);
                if kind == Some("system") {
                    assert!(matches!(output, TranscriptEntry::Activity(_)));
                } else if kind == Some("agent") {
                    assert!(matches!(output, TranscriptEntry::Activity(block)
                        if block.events[0].arrival_label == "Agent message"));
                } else {
                    assert!(matches!(output, TranscriptEntry::Human(row)
                        if row.text == payload && row.id == "delivery" && !row.can_edit));
                }
            }
        }
    }

    #[test]
    fn pending_system_and_persisted_origin_share_exact_event_and_block_identity() {
        for (payload, origin, label) in [
            ("[trigger:schedule:id]\nbody", "schedule", "Schedule"),
            ("[trigger:watcher:id]\nbody", "watcher", "Watcher"),
            ("[trigger:webhook:id]\nbody", "webhook", "Webhook"),
            ("Runtime body", "runtime", "Runtime update"),
        ] {
            let message = pending(Some("system"), payload);
            let before = pending_entry(&message, None);
            let after = history_entries(&rows(json!([{
                "message_id":message.id,"origin":origin,"role":"User","from":"system",
                "msg_type":"system","seq":1,"created_at":1.0,
                "content":format!("[date]\nFrom: SYSTEM\nType: system\n\n{payload}")
            }])));
            assert_eq!(after.len(), 1);
            assert!(
                before == after[0],
                "pending and persisted System activity differ"
            );
            let TranscriptEntry::Activity(block) = before else {
                panic!("System activity")
            };
            assert_eq!(block.id, "activity-delivery");
            assert_eq!(block.events.len(), 1);
            assert_eq!(block.events[0].id, "delivery");
            assert!(
                matches!(&block.events[0].detail, ActivityDetail::System{origin,detail}
                if origin == label && detail == payload)
            );
        }
    }

    #[test]
    fn pending_system_fix_preserves_genuine_human_and_self_authored_reply_controls() {
        let payload = "[trigger:schedule:spoof]\nordinary human text";
        let message = pending(Some("user"), payload);
        assert!(matches!(pending_entry(&message, None),
            TranscriptEntry::Human(row) if row.text == payload && !row.can_edit));
        let output = history_entries(&rows(json!([
            {"message_id":"human","origin":"user","role":"User","from":"user:u:Person",
             "msg_type":"standard","content":payload,"seq":1,"created_at":1.0},
            {"origin":"agent","role":"Assistant","from":"self","content":"Actual self reply",
             "seq":2,"created_at":2.0}
        ])));
        assert_eq!(output.len(), 2);
        assert!(matches!(&output[0], TranscriptEntry::Human(row)
            if row.text == payload && row.can_edit));
        assert!(matches!(&output[1], TranscriptEntry::Assistant{text,..}
            if text == "Actual self reply"));
    }

    #[test]
    fn pending_peer_namespace_and_authenticated_id_override_prose_type_and_priority() {
        for urgency in [Urgency::Normal, Urgency::Priority] {
            for msg_type in [MessageType::Standard, MessageType::System] {
                let message = InboxMessage {
                    urgency,
                    msg_type,
                    ..peer()
                };
                let TranscriptEntry::Activity(block) = pending_entry(&message, Some("Peer")) else {
                    panic!("peer activity")
                };
                assert_eq!(block.id, "activity-peer-delivery");
                assert_eq!(block.events.len(), 1);
                assert_eq!(block.events[0].id, "peer-delivery");
                assert_eq!(block.events[0].arrival_label, "Agent message");
                assert!(
                    matches!(&block.events[0].detail, ActivityDetail::System { origin, detail }
                    if origin == "u:Peer" && detail == &message.payload)
                );
            }
        }
    }

    #[test]
    fn pending_peer_missing_identity_is_generic_and_other_namespaces_cannot_spoof_it() {
        let mut message = peer();
        for id in [Some("u"), Some(""), None] {
            message.sender.as_mut().unwrap().id = id.map(str::to_owned);
            for name in [Some("Peer"), Some(""), None] {
                let TranscriptEntry::Activity(block) = pending_entry(&message, name) else {
                    panic!("peer activity")
                };
                let expected = match (id, name) {
                    (Some("u"), Some("Peer")) => "u:Peer",
                    (Some("u"), _) => "u",
                    _ => "Agent",
                };
                assert!(
                    matches!(&block.events[0].detail, ActivityDetail::System { origin, .. }
                    if origin == expected)
                );
            }
        }
        for kind in [Some("user"), Some("future"), None] {
            message.sender = kind.map(|kind| crate::models::InboxMessageSender {
                kind: kind.into(),
                id: Some("u".into()),
            });
            assert!(
                matches!(pending_entry(&message, Some("Peer")), TranscriptEntry::Human(row)
                if row.id == "peer-delivery" && row.text == message.payload && !row.can_edit)
            );
        }
    }

    #[test]
    fn pending_peer_matches_persisted_user_role_without_reclassifying_human_or_self_reply() {
        let message = peer();
        let rows = rows(json!([
            {"origin":"agent","role":"User","from":"u:Peer","msg_type":"standard",
             "message_id":"peer-delivery","seq":1,"created_at":1.0,
             "content":format!("[date]\nFrom: Peer (agent:u)\nType: Standard\n\n{}", message.payload)},
            {"origin":"user","role":"User","from":"user:u:Person","msg_type":"standard",
             "message_id":"human","seq":2,"created_at":2.0,"content":message.payload},
            {"origin":"agent","role":"Assistant","from":"self","seq":3,"created_at":3.0,
             "content":"Actual self reply"},
            {"origin":"agent","role":"User","from":"self:delivered","seq":4,"created_at":4.0,
             "content":"Delivered self reply"}
        ]));
        let output = history_entries_named(&rows, "recipient", "u", &tool_names(&rows));
        assert_eq!(rows[0].role, "User");
        assert!(pending_entry(&message, Some("Peer")) == output[0]);
        assert!(matches!(&output[1], TranscriptEntry::Human(row)
            if row.id == "human" && row.sender_name == "You" && row.can_edit));
        assert!(matches!(&output[2], TranscriptEntry::Assistant { text, .. }
            if text == "Actual self reply"));
        assert!(matches!(&output[3], TranscriptEntry::Assistant { text, .. }
            if text == "Delivered self reply"));
    }
}
