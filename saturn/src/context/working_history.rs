use super::{count_history_tokens, count_tokens, message_to_text};
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const INPUT_TOKENS: usize = 256;
const ID_TOKENS: usize = 48;
const METADATA_TOKENS: usize = 128;

/// One message per source row, including a counted boundary excerpt.
pub(super) struct WorkingHistory {
    pub messages: Vec<ChatMessage>,
    pub split: usize,
    pub summary: Vec<ChatMessage>,
    pub boundary_tokens: usize,
}

impl WorkingHistory {
    /// Restore signed rows after sizing and previewing the projected tail.
    pub(super) fn restore_signed_rows(
        &mut self,
        source: &[ChatMessage],
        signed_rows: Vec<usize>,
        exclusions: &std::collections::BTreeSet<String>,
    ) {
        for index in signed_rows {
            // Tools become user records. A boundary row is summarized in full
            // but only its projected excerpt survives in the tail.
            if self.messages[index].role != ChatRole::Assistant {
                continue;
            }
            let original = &source[index];
            if let Some(summary) = self.summary.get_mut(index) {
                *summary = original.clone();
                crate::reasoning::exclude_thinking(std::slice::from_mut(summary), exclusions);
            } else {
                self.messages[index] = original.clone();
            }
        }
    }
}

pub(super) fn prepare(history: &[ChatMessage], budget: usize, is_fork: bool) -> WorkingHistory {
    let messages = compact_tools(history);
    let mut working = WorkingHistory {
        split: messages.len(),
        messages,
        summary: Vec::new(),
        boundary_tokens: 0,
    };
    if budget == 0 || is_fork {
        working.summary = working.messages.clone();
        return working;
    }
    let mut remaining = budget;
    for index in (0..working.messages.len()).rev() {
        let tokens = count_history_tokens(&working.messages[index..index + 1]);
        if tokens <= remaining {
            remaining -= tokens;
            working.split = index;
            continue;
        }
        if let Some(excerpt) = boundary_excerpt(&working.messages[index], remaining) {
            working.summary = working.messages[..=index].to_vec();
            working.boundary_tokens = count_history_tokens(std::slice::from_ref(&excerpt));
            working.messages[index] = excerpt;
            working.split = index;
        }
        break;
    }
    if working.boundary_tokens == 0 {
        working.summary = working.messages[..working.split].to_vec();
    }
    working
}

fn is_tool_part(part: &ContentPart) -> bool {
    matches!(
        part,
        ContentPart::ToolCall(_) | ContentPart::ToolResponse(_)
    )
}

const UNCONFIRMED: &str = " [execution unconfirmed]";

struct ToolOwner {
    row: usize,
    name: String,
    ordinal: usize,
    confirmed: bool,
    pending_parts: Vec<usize>,
}

impl ToolOwner {
    fn confirm(&mut self, parts: &mut [ContentPart]) {
        self.confirmed = true;
        for index in self.pending_parts.drain(..) {
            if let ContentPart::Text(text) = &mut parts[index] {
                text.truncate(text.len() - UNCONFIRMED.len());
            }
        }
    }
}

fn compact_tools(history: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut owners: HashMap<&str, ToolOwner> = HashMap::new();
    let mut ordinal = 0usize;
    let mut result: Vec<ChatMessage> = Vec::with_capacity(history.len());
    for (index, message) in history.iter().enumerate() {
        let has_tools = message.content.parts().iter().any(is_tool_part);
        if !has_tools {
            result.push(message.clone());
            continue;
        }
        let mut parts = Vec::new();
        for part in message.content.parts() {
            match part {
                ContentPart::ToolCall(call) => {
                    let owner = owners
                        .entry(call.call_id.as_str())
                        .or_insert_with(|| ToolOwner {
                            row: index,
                            name: String::new(),
                            ordinal,
                            confirmed: false,
                            pending_parts: Vec::new(),
                        });
                    // Same-row repeated ids share completion state.
                    if owner.row != index {
                        owner.row = index;
                        owner.confirmed = false;
                        owner.pending_parts.clear();
                    }
                    owner.name = bounded_text(&call.fn_name, ID_TOKENS);
                    owner.ordinal = ordinal;
                    let unknown = if owner.confirmed {
                        ""
                    } else {
                        owner.pending_parts.push(parts.len());
                        UNCONFIRMED
                    };
                    parts.push(ContentPart::Text(format!(
                        "tool#{ordinal} {} {}{unknown}",
                        owner.name,
                        bounded_text(
                            &compact_value(&call.fn_arguments, 0).to_string(),
                            INPUT_TOKENS
                        )
                    )));
                    ordinal += 1;
                }
                ContentPart::ToolResponse(response) => {
                    let parsed = serde_json::from_str::<Value>(&response.content).ok();
                    let mut metadata = Map::new();
                    if let Some(Value::Object(fields)) = parsed {
                        for key in [
                            "status",
                            "exit_code",
                            "error",
                            "interrupted",
                            "cause",
                            "path",
                            "filename",
                            "file_hash",
                            "new_hash",
                            "id",
                            "callback_id",
                            "replacements",
                            "truncated",
                        ] {
                            if let Some(value) = fields.get(key) {
                                metadata.insert(key.into(), compact_value(value, 0));
                            }
                        }
                    }
                    let identity = if let Some(owner) = owners.get_mut(response.call_id.as_str()) {
                        if owner.row == index {
                            owner.confirm(&mut parts);
                        } else {
                            let mut previous =
                                std::mem::take(&mut result[owner.row].content).into_parts();
                            owner.confirm(&mut previous);
                            result[owner.row].content = MessageContent::from_parts(previous);
                        }
                        format!("{} {}", owner.ordinal, owner.name)
                    } else {
                        "? unknown".into()
                    };
                    parts.push(ContentPart::Text(format!(
                        "result#{identity} {}",
                        bounded_text(&Value::Object(metadata).to_string(), METADATA_TOKENS)
                    )));
                }
                ContentPart::ThoughtSignature(_) | ContentPart::ReasoningContent(_) => {}
                ContentPart::Text(text) if message.role == ChatRole::Tool => {
                    parts.push(ContentPart::Text(format!(
                        "[Historical tool output omitted; {} bytes]",
                        text.len()
                    )));
                }
                ContentPart::Binary(binary) => parts.push(ContentPart::Text(format!(
                    "[Historical tool file: {}; body omitted]",
                    bounded_text(&super::file_of(binary), METADATA_TOKENS)
                ))),
                // Protocol state, which only its provider reads.
                ContentPart::Custom(custom) if custom.typ().is_some() => {}
                ContentPart::Custom(_) => parts.push(ContentPart::Text(
                    "[Historical tool metadata omitted]".into(),
                )),
                other => parts.push(other.clone()),
            }
        }
        result.push(ChatMessage {
            role: ChatRole::User,
            content: MessageContent::from_parts(parts),
            options: message.options.clone(),
        });
    }
    result
}

fn compact_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(text) => Value::String(bounded_text(text, 64)),
        Value::Array(values) if depth < 3 => {
            let mut kept: Vec<Value> = values
                .iter()
                .take(8)
                .map(|v| compact_value(v, depth + 1))
                .collect();
            if values.len() > kept.len() {
                kept.push(json!({"omitted_items": values.len() - kept.len()}));
            }
            Value::Array(kept)
        }
        Value::Object(fields) if depth < 3 => {
            let mut kept = Map::new();
            for (key, value) in fields.iter().take(16) {
                kept.insert(bounded_text(key, 16), compact_value(value, depth + 1));
            }
            if fields.len() > kept.len() {
                kept.insert("omitted_fields".into(), json!(fields.len() - kept.len()));
            }
            Value::Object(kept)
        }
        Value::Array(_) | Value::Object(_) => Value::String("[nested content omitted]".into()),
        other => other.clone(),
    }
}

fn bounded_text(text: &str, budget: usize) -> String {
    if count_tokens(text) <= budget {
        return text.to_string();
    }
    let marker = format!(" [omitted; {} bytes total]", text.len());
    fit_suffix(text, &marker, budget).unwrap_or_default()
}

// Count the assembled excerpt, not a separately tokenized prefix + marker.
fn fit_suffix(text: &str, marker: &str, budget: usize) -> Option<String> {
    if count_tokens(marker) > budget {
        return None;
    }
    let tokens = super::TOKENIZER.encode_with_special_tokens(text);
    let mut keep = budget
        .saturating_sub(count_tokens(marker))
        .min(tokens.len());
    loop {
        if let Ok(prefix) = super::TOKENIZER.decode(tokens[..keep].to_vec()) {
            let excerpt = format!("{prefix}{marker}");
            if count_tokens(&excerpt) <= budget {
                return Some(excerpt);
            }
        }
        keep = keep.checked_sub(1)?;
    }
}

fn boundary_excerpt(message: &ChatMessage, budget: usize) -> Option<ChatMessage> {
    let original_tokens = count_history_tokens(std::slice::from_ref(message));
    let marker =
        format!("\n[BOUNDARY EXCERPT - remainder omitted; {original_tokens} tokens in full entry]");
    // The excerpt outlives the marker that keeps reasoning with its issuer.
    let mut said = message.clone();
    crate::reasoning::omit_reasoning(&mut said);
    let text = fit_suffix(&message_to_text(&said), &marker, budget)?;
    Some(ChatMessage {
        role: message.role.clone(),
        content: MessageContent::from_text(text),
        options: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{effective_context_config, ContextConfig, ModelContextOverride};
    use genai::chat::{ToolCall, ToolResponse};

    fn tool_call(id: &str, name: &str, args: Value) -> ContentPart {
        ContentPart::ToolCall(ToolCall {
            call_id: id.into(),
            fn_name: name.into(),
            fn_arguments: args,
            thought_signatures: None,
        })
    }

    fn call_part(id: &str, args: Value) -> ContentPart {
        tool_call(id, "write_file", args)
    }

    fn call(id: &str, args: Value) -> ChatMessage {
        ChatMessage::assistant(MessageContent::from_parts(vec![call_part(id, args)]))
    }

    fn response(id: &str, text: &str) -> ChatMessage {
        ChatMessage::from(ToolResponse::new(id, text))
    }

    fn text(message: &ChatMessage) -> String {
        message_to_text(message)
    }

    #[test]
    fn protocol_state_beside_a_call_leaves_no_trace() {
        let state = json!({"type":"reasoning", "encrypted_content":"opaque"});
        let header = json!({"type":"openai_resp_item", "item":{"type":"function_call"}});
        let row = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::from_custom(state, None),
            ContentPart::from_custom(header, None),
            call_part("call", json!({"path":"a"})),
        ]));
        let compacted = compact_tools(&[row, response("call", "{}")]);
        assert_eq!(text(&compacted[0]), r#"tool#0 write_file {"path":"a"}"#);
    }

    /// Rows retained by one compaction, in source order. The production UI
    /// renders the projected tail from a checked-in copy of this output.
    fn ui_fixture_tail() -> Vec<ChatMessage> {
        let tool_row = |parts: Vec<ContentPart>| ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_parts(parts),
            options: None,
        };
        let history = vec![
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::Text("Reading the build log first.".into()),
                tool_call("c0", "bash", json!({"command":"tail -400 build.log"})),
                tool_call(
                    "c1",
                    "read_file",
                    json!({"path":"src/main.rs", "offset": 1, "limit": 400}),
                ),
            ])),
            tool_row(vec![
                ContentPart::ToolResponse(ToolResponse::new(
                    "c0",
                    r#"{"exit_code":0,"stdout":"Finished release build"}"#,
                )),
                ContentPart::ToolResponse(ToolResponse::new(
                    "c1",
                    r#"{"file_hash":"abc123","content":"fn main() {}"}"#,
                )),
            ]),
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::Text("Build is green; running the flaky test.".into()),
                tool_call("c2", "bash", json!({"command":"cargo test flaky"})),
            ])),
            response("c2", r#"{"error":"exit status 101","exit_code":101}"#),
            call(
                "c3",
                json!({"path":"notes.md", "content":"flaky test tracked"}),
            ),
            tool_row(vec![
                ContentPart::ToolResponse(ToolResponse::new("gone", r#"{"status":"done"}"#)),
                ContentPart::Text("raw tool output".into()),
                ContentPart::from_binary_base64("image/png", "AAAA", Some("chart.png".into())),
                ContentPart::from_custom(json!({"content":"raw custom output"}), None),
            ]),
            // Providers can leave arguments double-encoded or absent.
            ChatMessage::assistant(MessageContent::from_parts(vec![tool_call(
                "c4",
                "bash",
                Value::String(r#"{"command":"ls"}"#.into()),
            )])),
            response("c4", r#"{"exit_code":0}"#),
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::Text("Checking watchers.".into()),
                tool_call("c5", "list_watchers", Value::Null),
            ])),
            response("c5", r#"{"status":"ok"}"#),
            ChatMessage::assistant("Done; the flaky test is tracked in notes.md."),
        ];
        let mut tail = compact_tools(&history);
        tail[0] = boundary_excerpt(&tail[0], 45).expect("boundary excerpt");
        tail
    }

    #[test]
    fn projected_tail_matches_the_production_ui_fixture() {
        // The client parses these records back into tool activity; a format
        // change here must update the fixture and that parser together.
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../crates/saturn-app-client/src/production/conversation/fixtures/compacted_history.json"
        ))
        .unwrap();
        let rows = fixture["rows"].as_array().unwrap();
        assert_eq!(rows[0]["origin"], "compaction");
        let tail = ui_fixture_tail();
        assert_eq!(rows.len(), tail.len() + 1);
        for (row, message) in rows[1..].iter().zip(&tail) {
            let actual = serde_json::to_value(message).unwrap();
            assert_eq!(
                (&row["role"], &row["content"]),
                (&actual["role"], &actual["content"]),
                "regenerate the fixture row from {actual}"
            );
        }
    }

    #[test]
    fn reported_marker_shape_retains_sixty_k_of_projected_history() {
        let mut history = vec![
            ChatMessage::user(" x".repeat(96_729)),
            call(
                "large",
                json!({"path":"large.txt", "content":" y".repeat(200_000)}),
            ),
            response(
                "large",
                &json!({"content":" z".repeat(500_000), "new_hash":"abc"}).to_string(),
            ),
        ];
        for index in 0..100 {
            history.push(ChatMessage::user(format!(
                "recent-{index} {}",
                " x".repeat(10)
            )));
        }
        assert_eq!(count_history_tokens(&history[..1]), 96_729);
        let global = ContextConfig {
            max_tokens: 1_000_000,
            compact_threshold: 600_000,
            compact_tail_tokens: 0,
        };
        for percent in [1, 10, 20, 50, 90] {
            let config = effective_context_config(
                "gpt-test",
                &global,
                Some(&ModelContextOverride {
                    retain_percent: Some(percent),
                    ..Default::default()
                }),
                None,
            );
            let working = prepare(&history, config.compact_tail_tokens, false);
            let tail_tokens = count_history_tokens(&working.messages[working.split..]);
            assert!(tail_tokens <= config.compact_tail_tokens);
            if percent <= 10 {
                assert!(tail_tokens >= config.compact_tail_tokens - 4);
                assert_eq!(working.split, 0);
                assert_eq!(count_history_tokens(&working.summary), 96_729);
                assert!(working.boundary_tokens > 0);
            }
            assert_eq!(working.messages.len(), history.len());
            assert_eq!(
                text(working.messages.last().unwrap()),
                text(history.last().unwrap())
            );
            let tool_tokens: usize = working
                .messages
                .iter()
                .zip(&history)
                .filter(|(_, source)| source.content.parts().iter().any(is_tool_part))
                .map(|(message, _)| count_history_tokens(std::slice::from_ref(message)))
                .sum();
            assert!(tool_tokens < 1_000);
        }
    }

    #[test]
    fn tool_heavy_projection_fitting_budget_preserves_all_rows_without_summary() {
        let mut history = Vec::new();
        for index in 0..20 {
            let id = format!("call-{index}");
            history.push(call(
                &id,
                json!({"path":format!("{index}.txt"), "content":" huge".repeat(1_000)}),
            ));
            history.push(response(
                &id,
                &json!({"content":" body".repeat(30_000), "new_hash":format!("hash-{index}")})
                    .to_string(),
            ));
        }
        assert!(count_history_tokens(&history) > 600_000);
        let working = prepare(&history, 60_000, false);
        assert_eq!(working.split, 0);
        assert!(working.summary.is_empty());
        assert_eq!(working.messages.len(), history.len());
        assert!(count_history_tokens(&working.messages) < 20_000);
        for message in &working.messages {
            assert_eq!(message.role, ChatRole::User);
            assert!(message
                .content
                .parts()
                .iter()
                .all(|p| matches!(p, ContentPart::Text(_))));
            assert!(count_history_tokens(std::slice::from_ref(message)) < 500);
        }
        let outcome = text(&working.messages[1]);
        assert!(outcome.contains("hash-0"));
        assert!(!outcome.contains(" body"));
    }

    #[test]
    fn multipart_boundary_counts_marker_reasoning_and_signature_weight() {
        let huge = ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Text("🌌".repeat(3_000)),
            ContentPart::Text("later-part ".repeat(3_000)),
            ContentPart::ReasoningContent("reasoning ".repeat(3_000)),
            ContentPart::ThoughtSignature("opaque".repeat(3_000)),
            ContentPart::from_custom(json!({"data":"custom ".repeat(3_000)}), None),
        ]));
        for budget in [1, 20, 100, 1_000] {
            let history = vec![
                ChatMessage::user("earlier"),
                huge.clone(),
                ChatMessage::assistant("newest"),
            ];
            let working = prepare(&history, budget, false);
            let tail = &working.messages[working.split..];
            assert!(count_history_tokens(tail) <= budget);
            if working.boundary_tokens > 0 {
                assert!(text(&tail[0]).contains("BOUNDARY EXCERPT"));
                assert!(working.summary.len() >= working.split);
                assert_eq!(tail[0].content.parts().len(), 1);
            }
        }
    }

    #[test]
    fn repeated_ids_interleaved_notices_and_missing_results_are_descriptive_only() {
        let history = vec![
            call("reused", json!({"path":"first"})),
            ChatMessage::user("notice"),
            response("reused", r#"{"error":"failed","exit_code":1}"#),
            call("reused", json!({"path":"second"})),
        ];
        let working = prepare(&history, 10_000, false);
        assert_eq!(working.split, 0);
        assert!(text(&working.messages[0]).starts_with("tool#0 write_file"));
        assert_eq!(text(&working.messages[1]), "notice");
        assert!(text(&working.messages[2]).contains("failed"));
        assert!(text(&working.messages[3]).contains("execution unconfirmed"));
        assert!(working.messages.iter().all(|m| m.role == ChatRole::User));
    }

    #[test]
    fn completion_backpatch_preserves_duplicate_reused_and_orphan_records() {
        let duplicate_calls = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_parts(vec![
                ContentPart::Text("before".into()),
                call_part("shared", json!({"path":"first"})),
                ContentPart::ThoughtSignature("discard".into()),
                call_part("shared", json!({"path":"second"})),
                call_part("other", json!({"path":"waiting"})),
            ]),
            options: Some(genai::chat::CacheControl::Ephemeral1h.into()),
        };
        let untouched = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ThoughtSignature("keep".into()),
            ContentPart::ReasoningContent("reasoning".into()),
        ]));
        let history = vec![
            response("shared", r#"{"error":"orphan"}"#),
            untouched.clone(),
            duplicate_calls,
            ChatMessage::user("interleaved"),
            ChatMessage::from(vec![
                ToolResponse::new("shared", r#"{"exit_code":0}"#),
                ToolResponse::new("shared", r#"{"error":"duplicate"}"#),
                ToolResponse::new("missing", "{}"),
            ]),
            call("shared", json!({"path":"third"})),
            response("other", "{}"),
            call("shared", json!({"path":"fourth"})),
            response("shared", r#"{"status":"done"}"#),
            ChatMessage::assistant("actual answer"),
        ];
        let original = serde_json::to_value(&history).unwrap();
        let projected = compact_tools(&history);
        assert_eq!(serde_json::to_value(&history).unwrap(), original);
        assert_eq!(projected.len(), history.len());
        assert_eq!(
            serde_json::to_value(&projected[1]).unwrap(),
            serde_json::to_value(&untouched).unwrap()
        );
        for (source, output) in history.iter().zip(&projected) {
            assert_eq!(
                serde_json::to_value(&source.options).unwrap(),
                serde_json::to_value(&output.options).unwrap()
            );
        }
        let records: Vec<String> = projected.iter().map(text).collect();
        assert_eq!(records[0], r#"result#? unknown {"error":"orphan"}"#);
        assert_eq!(records[2], "before\ntool#0 write_file {\"path\":\"first\"}\ntool#1 write_file {\"path\":\"second\"}\ntool#2 write_file {\"path\":\"waiting\"}");
        assert_eq!(records[3], "interleaved");
        assert_eq!(records[4], "result#1 write_file {\"exit_code\":0}\nresult#1 write_file {\"error\":\"duplicate\"}\nresult#? unknown {}");
        assert_eq!(
            records[5],
            r#"tool#3 write_file {"path":"third"} [execution unconfirmed]"#
        );
        assert_eq!(records[6], "result#2 write_file {}");
        assert_eq!(records[7], r#"tool#4 write_file {"path":"fourth"}"#);
        assert_eq!(records[8], r#"result#4 write_file {"status":"done"}"#);
        assert_eq!(projected[9].role, ChatRole::Assistant);
    }

    #[test]
    fn mixed_row_completion_and_later_same_row_duplicates_keep_exact_records() {
        let history = vec![ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ToolResponse(ToolResponse::new("shared", "{}")),
            call_part("shared", json!({"path":"first"})),
            ContentPart::ToolResponse(ToolResponse::new("shared", "{}")),
            call_part("shared", json!({"path":"later"})),
            ContentPart::ThoughtSignature("discard".into()),
            call_part("pending", json!({})),
        ]))];
        let projected = compact_tools(&history);
        assert_eq!(projected[0].role, ChatRole::User);
        assert_eq!(text(&projected[0]), "result#? unknown {}\ntool#0 write_file {\"path\":\"first\"}\nresult#0 write_file {}\ntool#1 write_file {\"path\":\"later\"}\ntool#2 write_file {} [execution unconfirmed]");
    }

    #[test]
    fn dense_small_tools_shrink_instead_of_inflating_the_summarizer_input() {
        let mut history = Vec::new();
        for i in 0..1_500 {
            let id = format!("tiny-{i}");
            history.push(ChatMessage::assistant(MessageContent::from_parts(vec![
                tool_call(&id, "bash", json!({"command":"true"})),
            ])));
            history.push(response(&id, r#"{"exit_code":0,"stdout":"","stderr":""}"#));
        }
        let raw = count_history_tokens(&history);
        let working = prepare(&history, 3_000, false);
        assert_eq!(raw, 34_500);
        assert!(count_history_tokens(&working.messages) <= raw);
        assert!(count_history_tokens(&working.messages[working.split..]) <= 3_000);
    }

    #[test]
    fn multipart_tool_outputs_never_retain_body_parts() {
        let history = vec![
            call("binary", json!({"path":"picture.png"})),
            ChatMessage {
                role: ChatRole::Tool,
                content: MessageContent::from_parts(vec![
                    ContentPart::ToolResponse(ToolResponse::new(
                        "binary",
                        r#"{"path":"picture.png"}"#,
                    )),
                    ContentPart::Text("raw output ".repeat(10_000)),
                    ContentPart::from_binary_base64(
                        "image/png",
                        "A".repeat(40_000),
                        Some("picture.png".into()),
                    ),
                    ContentPart::from_custom(
                        json!({"content":"raw custom output".repeat(1_000)}),
                        None,
                    ),
                ]),
                options: None,
            },
        ];
        let working = prepare(&history, 60_000, false);
        assert_eq!(working.split, 0);
        assert!(count_history_tokens(&working.messages) < 200);
        assert!(working.messages[1]
            .content
            .parts()
            .iter()
            .all(|p| matches!(p, ContentPart::Text(_))));
        assert!(!text(&working.messages[1]).contains("raw output"));
        assert!(!text(&working.messages[1]).contains("raw custom output"));
        assert!(text(&working.messages[1]).contains("picture.png"));
    }

    #[test]
    fn zero_budget_and_inherited_forks_summarize_projected_history() {
        let history = vec![
            call("old", json!({"path":"a"})),
            response("old", "large body"),
            ChatMessage::user("question"),
        ];
        for (budget, fork) in [(0, false), (60_000, true)] {
            let working = prepare(&history, budget, fork);
            assert_eq!(working.split, history.len());
            assert_eq!(working.summary.len(), history.len());
            assert!(working.summary.iter().all(|m| m
                .content
                .parts()
                .iter()
                .all(|p| !is_tool_part(p))));
        }
    }
}
