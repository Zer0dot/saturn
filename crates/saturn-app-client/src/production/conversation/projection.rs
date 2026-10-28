//! History projection with bounded tool detail and protected credential handling.
use saturn_app_client::surfaces::conversation::*;
use saturn_app_client::surfaces::shell::NeedsYouRow;
use serde_json::Value;

use crate::helpers::files::{parse_file_refs, upload_url};
use crate::models::{HistoryEntry, PendingQuestion};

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
                safe_preview: if protected(&question) {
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
) -> HumanRequest {
    let content = if protected(question) {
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
                })
                .collect()
        };
        RequestContent::Questions(questions)
    };
    HumanRequest {
        id: question.callback_id.clone(),
        agent_name: question.agent_title.clone(),
        eligible: true,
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
    entry.content.to_string().hash(&mut hasher);
    format!("legacy-{:x}", hasher.finish())
}

pub(super) fn tool_names(entries: &[HistoryEntry]) -> std::collections::HashMap<String, String> {
    entries
        .iter()
        .flat_map(|entry| entry.content.as_array().into_iter().flatten())
        .filter_map(|part| part.get("ToolCall").or_else(|| part.get("tool_call")))
        .filter_map(|call| {
            Some((
                call.get("call_id")?.as_str()?.to_owned(),
                call.get("fn_name")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

#[cfg(test)]
pub(super) fn history_entries(
    entries: &[HistoryEntry],
    agent: &str,
    name: &str,
    me: &str,
) -> Vec<TranscriptEntry> {
    history_entries_named(entries, agent, name, me, &tool_names(entries))
}

pub(super) fn history_entries_named(
    entries: &[HistoryEntry],
    agent: &str,
    name: &str,
    me: &str,
    names: &std::collections::HashMap<String, String>,
) -> Vec<TranscriptEntry> {
    let mut output = Vec::new();
    for entry in entries {
        let id = stable_id(entry);
        let body = text(&entry.content);
        let role = entry.role.to_ascii_lowercase();
        let from = entry.from.as_deref();
        if role == "assistant" || from == Some("self:delivered") {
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
                activity(
                    &mut output,
                    ActivityEvent {
                        tool_call_id: None,
                        id: format!("{id}-reasoning"),
                        arrival_label: "Thinking".into(),
                        detail: ActivityDetail::System {
                            origin: "Reasoning".into(),
                            detail: reasoning,
                        },
                    },
                );
            }
            if !body.is_empty() {
                output.push(TranscriptEntry::Assistant {
                    id: id.clone(),
                    text: body,
                    streaming: false,
                    attachments: parse_file_refs(entry, agent)
                        .iter()
                        .map(|file| uploaded_attachment(&file.filename, &file.mime_type))
                        .collect(),
                });
            }
            tool_events(&mut output, &entry.content, &id, names);
        } else if role == "tool" {
            tool_events(&mut output, &entry.content, &id, names);
        } else if role == "system" || from == Some("system") {
            if !body.is_empty() {
                activity(
                    &mut output,
                    ActivityEvent {
                        tool_call_id: None,
                        id,
                        arrival_label: "Runtime update".into(),
                        detail: ActivityDetail::System {
                            origin: "Runtime".into(),
                            detail: body,
                        },
                    },
                );
            }
        } else if role == "user"
            && from.is_none_or(|from| from == "user" || from.starts_with("user:"))
        {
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
                attachments: parse_file_refs(entry, agent)
                    .iter()
                    .map(|file| uploaded_attachment(&file.filename, &file.mime_type))
                    .collect(),
                edit: None,
                can_edit: can_edit(entry, me),
            }));
        } else if !body.is_empty() {
            let sender = from.unwrap_or("Agent");
            activity(
                &mut output,
                ActivityEvent {
                    tool_call_id: None,
                    id,
                    arrival_label: "Agent message".into(),
                    detail: ActivityDetail::System {
                        origin: sender.to_owned(),
                        detail: body,
                    },
                },
            );
        }
    }
    let _ = name;
    output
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
    names: &std::collections::HashMap<String, String>,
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
                    .and_then(|id| names.get(id).map(String::as_str))
            })
            .unwrap_or("Tool");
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
                arrival_label: format!("{status} {name}"),
                detail: ActivityDetail::Tool {
                    name: name.to_owned(),
                    status: status.to_owned(),
                    detail: super::detail::display(payload),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::HistoryEntry;

    #[test]
    fn persisted_assistant_from_self_is_visible_and_wire_identity_is_optional() {
        let row: HistoryEntry = serde_json::from_value(serde_json::json!({
            "role":"Assistant", "from":"self", "content":[{"Text":"durable reply"}],
            "seq":2,"created_at":1.0 }))
        .unwrap();
        assert!(row.message_id.is_none());
        let output = history_entries(&[row], "a", "Agent 1", "u");
        assert!(matches!(&output[0], TranscriptEntry::Assistant{text,..} if text=="durable reply"));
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
                let row: HistoryEntry = serde_json::from_value(serde_json::json!({"role":"User", "from":owner,
                    "content":"same human text", "message_id":"id", "msg_type":kind, "created_at":1.0})).unwrap();
                let output = history_entries(&[row], "a", "Agent", "u");
                assert!(
                    matches!(&output[0], TranscriptEntry::Human(row) if row.can_edit == (kind == Some("standard") && owner == "user:u:Me"))
                );
            }
        }
    }
    #[test]
    fn equal_text_messages_with_distinct_canonical_ids_remain_distinct() {
        let rows: Vec<HistoryEntry> = ["one", "two"]
            .into_iter()
            .enumerate()
            .map(|(seq, id)| {
                serde_json::from_value(serde_json::json!({"role":"User", "from":"user:u:Person",
                "content":"same", "message_id":id,"seq":seq+1,"created_at":1.0}))
                .unwrap()
            })
            .collect();
        let output = history_entries(&rows, "a", "Agent 1", "u");
        let ids: Vec<_> = output
            .iter()
            .filter_map(|row| match row {
                TranscriptEntry::Human(row) => Some(row.id.as_str()),
                _ => None,
            })
            .collect();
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
        let row = HistoryEntry {
            msg_type: None,
            message_id: None,
            role: "Assistant".into(),
            from: None,
            seq: Some(1),
            created_at: 0.0,
            content: serde_json::json!([{ "ToolCall": { "fn_name": "create_mcp_integration", "fn_arguments": { "secret": "NEVER_VISIBLE" } } }]),
        };
        let output = history_entries(&[row], "a", "Agent", "u");
        let TranscriptEntry::Activity(block) = &output[0] else {
            panic!("expected tool activity")
        };
        let ActivityDetail::Tool { detail, .. } = &block.events[0].detail else {
            panic!("expected tool")
        };
        assert!(!detail.contains("NEVER_VISIBLE"));
    }

    #[test]
    fn reasoning_tool_names_arguments_and_failures_remain_inspectable() {
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"Assistant", "content":[
                {"ReasoningContent":"Plan before editing"},
                {"ToolCall":{"call_id":"call-1", "fn_name":"bash", "fn_arguments":{"command":"cargo test", "api_key":"HIDDEN"}}}
            ], "seq":1, "created_at":1.0},
            {"role":"Tool", "content":[{"ToolResponse":{"call_id":"call-1", "content":"{\"stdout\":\"failed tests\",\"error\":\"permission denied\"}"}}], "seq":2, "created_at":2.0}
        ])).unwrap();
        let output = history_entries(&rows, "a", "Agent", "u");
        let events: Vec<_> = output
            .iter()
            .flat_map(|entry| match entry {
                TranscriptEntry::Activity(block) => block.events.iter().collect(),
                _ => vec![],
            })
            .collect();
        assert!(events.iter().any(|event| matches!(&event.detail, ActivityDetail::System{origin, detail} if origin == "Reasoning" && detail == "Plan before editing")));
        assert!(events.iter().any(|event| matches!(&event.detail, ActivityDetail::Tool{name, detail, ..} if name == "bash" && detail.contains("cargo test") && !detail.contains("HIDDEN"))));
        assert!(events.iter().any(|event| matches!(&event.detail, ActivityDetail::Tool{name, status, detail} if name == "bash" && status == "Failed" && detail.contains("permission denied"))));
    }

    #[test]
    fn same_second_rows_have_distinct_sequence_keys() {
        let mut row = HistoryEntry {
            msg_type: None,
            message_id: None,
            role: "Assistant".into(),
            from: None,
            seq: Some(1),
            created_at: 1.0,
            content: Value::String("same".into()),
        };
        let first = stable_id(&row);
        row.seq = Some(2);
        assert_ne!(first, stable_id(&row));
    }
}

/// Default/missing legacy timestamps and values outside the browser Date range are unknown.
pub(super) fn valid_recorded_timestamp(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= 8_640_000_000_000.0
}

pub(super) fn recorded_dates(
    entries: &[HistoryEntry],
) -> std::collections::HashMap<String, RecordedMessageDate> {
    entries
        .iter()
        .filter_map(|entry| {
            if !valid_recorded_timestamp(entry.created_at) {
                return None;
            }
            recorded_date(entry.created_at).map(|date| (stable_id(entry), date))
        })
        .collect()
}

#[cfg(target_arch = "wasm32")]
fn recorded_date(timestamp: f64) -> Option<RecordedMessageDate> {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(timestamp * 1000.0));
    date.get_time().is_finite().then(|| RecordedMessageDate {
        label: crate::helpers::format::format_local_datetime(timestamp),
        datetime: date.to_iso_string().into(),
    })
}

// The product formatter uses the browser's timezone; native source/SSR checks
// supply explicit fixture metadata instead of inventing a server-side timezone.
#[cfg(not(target_arch = "wasm32"))]
fn recorded_date(_timestamp: f64) -> Option<RecordedMessageDate> {
    None
}

#[cfg(test)]
mod recorded_date_tests {
    use super::valid_recorded_timestamp;
    #[test]
    fn missing_or_invalid_dates_are_not_fabricated() {
        for timestamp in [0.0, -1.0, f64::NAN, f64::INFINITY, 8_640_000_000_001.0] {
            assert!(!valid_recorded_timestamp(timestamp));
        }
        assert!(valid_recorded_timestamp(1_795_000_123.25));
    }
}
