//! The slice of the OpenAI chat-completions wire format that genai's
//! `openai` adapter actually reads, in both streaming and one-shot form.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::script::Reply;

#[derive(Debug, Clone, Deserialize)]
pub struct StreamOptions {
    #[serde(default)]
    pub include_usage: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatRequest {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    #[serde(default)]
    pub stream_options: Option<StreamOptions>,
}

impl ChatRequest {
    /// Concatenated system-role content — what `match_system` matches against.
    pub fn system_text(&self) -> String {
        self.text_of_roles(&["system", "developer"])
    }

    /// Last user-role message — what `match_user` matches against.
    pub fn last_user_text(&self) -> String {
        self.messages
            .iter()
            .rev()
            .find(|m| role_of(m) == "user")
            .map(content_text)
            .unwrap_or_default()
    }

    /// Assistant turns since the last user message: the tool rounds this
    /// conversation has finished in its current loop.
    pub fn finished_rounds(&self) -> usize {
        self.messages
            .iter()
            .rev()
            .map(role_of)
            .take_while(|role| role != "user")
            .filter(|role| role == "assistant")
            .count()
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .iter()
            .flatten()
            .filter_map(|t| {
                t.get("function")
                    .and_then(|f| f.get("name"))
                    .or_else(|| t.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    fn text_of_roles(&self, roles: &[&str]) -> String {
        self.messages
            .iter()
            .filter(|m| roles.contains(&role_of(m).as_str()))
            .map(content_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn role_of(msg: &Value) -> String {
    msg.get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Content is a bare string or an array of parts; anything else reads empty.
fn content_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                _ => p.get("text").and_then(Value::as_str).map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn finish_reason(reply: &Reply) -> &'static str {
    if reply.tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    }
}

/// Call ids embed the request id: real providers never reuse one, and a
/// per-turn `call_0` would only ever exercise Saturn's duplicate-id path.
fn tool_call_values(id: &str, reply: &Reply) -> Vec<Value> {
    reply
        .tool_calls
        .iter()
        .enumerate()
        .map(|(i, tc)| {
            json!({
                "index": i,
                "id": format!("{id}-call_{i}"),
                "type": "function",
                "function": { "name": tc.name, "arguments": tc.arguments },
            })
        })
        .collect()
}

fn usage() -> Value {
    json!({ "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 })
}

/// Non-streaming `POST /v1/chat/completions` body.
pub fn completion(model: &str, id: &str, reply: &Reply) -> Value {
    let mut message = json!({ "role": "assistant", "content": reply.text });
    if !reply.tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_call_values(id, reply));
    }
    json!({
        "id": id,
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{ "index": 0, "message": message, "finish_reason": finish_reason(reply) }],
        "usage": usage(),
    })
}

/// `text` cut after every `per_delta`th word; whole when `None`.
fn text_deltas(text: &str, per_delta: Option<usize>) -> Vec<String> {
    let Some(per_delta) = per_delta else {
        return vec![text.to_string()];
    };
    let words: Vec<&str> = text.split_inclusive(' ').collect();
    words.chunks(per_delta.max(1)).map(|w| w.concat()).collect()
}

/// SSE frames for a streamed completion, terminator included. `delta_tokens`
/// splits the text over several chunks.
pub fn stream_frames(
    model: &str,
    id: &str,
    reply: &Reply,
    include_usage: bool,
    delta_tokens: Option<usize>,
) -> Vec<String> {
    let chunk = |delta: Value, finish: Option<&str>| {
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        })
    };

    let mut frames = vec![chunk(json!({ "role": "assistant" }), None)];
    if let Some(text) = &reply.text {
        if !text.is_empty() {
            let deltas = text_deltas(text, delta_tokens).into_iter();
            frames.extend(deltas.map(|text| chunk(json!({ "content": text }), None)));
        }
    }
    // One call per chunk: genai keeps only `delta_tool_calls.first()` on a
    // chunk without a finish_reason, so a bundled array loses all but one.
    for call in tool_call_values(id, reply) {
        frames.push(chunk(json!({ "tool_calls": [call] }), None));
    }
    frames.push(chunk(json!({}), Some(finish_reason(reply))));

    let mut out: Vec<String> = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    if include_usage {
        // Usage rides a choices-less final chunk, and only when asked for —
        // an unsolicited one trips strict stream parsers.
        let u = json!({
            "id": id, "object": "chat.completion.chunk", "created": 0,
            "model": model, "choices": [], "usage": usage(),
        });
        out.push(format!("data: {u}\n\n"));
    }
    out.push("data: [DONE]\n\n".to_string());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::ToolCall;

    fn req(messages: Value) -> ChatRequest {
        serde_json::from_value(json!({ "model": "mock", "messages": messages })).unwrap()
    }

    #[test]
    fn last_user_text_reads_string_content() {
        let r = req(json!([
            { "role": "user", "content": "first" },
            { "role": "assistant", "content": "reply" },
            { "role": "user", "content": "second" },
        ]));
        assert_eq!(r.last_user_text(), "second");
    }

    #[test]
    fn last_user_text_flattens_multipart_content() {
        let r = req(json!([{
            "role": "user",
            "content": [
                { "type": "text", "text": "line one" },
                { "type": "image_url", "image_url": { "url": "x" } },
                { "type": "text", "text": "line two" },
            ],
        }]));
        assert_eq!(r.last_user_text(), "line one\nline two");
    }

    #[test]
    fn system_text_joins_every_system_message() {
        let r = req(json!([
            { "role": "system", "content": "you are a researcher" },
            { "role": "user", "content": "go" },
            { "role": "system", "content": "extra addendum" },
        ]));
        assert_eq!(r.system_text(), "you are a researcher\nextra addendum");
    }

    #[test]
    fn tool_names_reads_the_function_wrapper() {
        let r: ChatRequest = serde_json::from_value(json!({
            "model": "mock",
            "messages": [],
            "tools": [{ "type": "function", "function": { "name": "bash", "parameters": {} } }],
        }))
        .unwrap();
        assert_eq!(r.tool_names(), vec!["bash".to_string()]);
    }

    #[test]
    fn finished_rounds_counts_the_current_tool_loop_only() {
        let mut messages = vec![
            json!({ "role": "user", "content": "first" }),
            json!({ "role": "assistant", "content": "reply" }),
            json!({ "role": "user", "content": "second" }),
        ];
        for finished in 0..3 {
            assert_eq!(req(json!(messages)).finished_rounds(), finished);
            messages.push(json!({ "role": "assistant", "tool_calls": [] }));
            messages.push(json!({ "role": "tool", "content": "out" }));
        }
    }

    #[test]
    fn text_deltas_split_by_word_and_lose_nothing() {
        assert_eq!(text_deltas("a b c", Some(2)), ["a b ", "c"]);
        assert_eq!(text_deltas("a b c", Some(1)), ["a ", "b ", "c"]);
        assert_eq!(text_deltas("a b c", None), ["a b c"]);
    }

    #[test]
    fn text_stream_ends_with_stop_then_done() {
        let reply = Reply {
            text: Some("hi".into()),
            tool_calls: vec![],
        };
        let frames = stream_frames("mock", "id", &reply, false, None);
        assert_eq!(frames.last().unwrap(), "data: [DONE]\n\n");
        assert!(frames.iter().any(|f| f.contains(r#""content":"hi""#)));
        assert!(frames
            .iter()
            .any(|f| f.contains(r#""finish_reason":"stop""#)));
        assert!(!frames.iter().any(|f| f.contains("usage")));
    }

    /// genai reads only the first entry of a `tool_calls` delta on a chunk
    /// with no finish_reason, so bundling parallel calls drops all but one.
    #[test]
    fn each_parallel_tool_call_gets_its_own_chunk() {
        let reply = Reply {
            text: None,
            tool_calls: vec![
                ToolCall {
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                },
                ToolCall {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            ],
        };
        let frames = stream_frames("mock", "id", &reply, false, None);
        // Match on the delta, not the raw text: the finish chunk's
        // `"finish_reason":"tool_calls"` carries the same substring.
        let deltas: Vec<Value> = frames
            .iter()
            .filter_map(|f| serde_json::from_str(f.trim_start_matches("data: ").trim()).ok())
            .filter(|v: &Value| v["choices"][0]["delta"].get("tool_calls").is_some())
            .collect();
        assert_eq!(deltas.len(), 2, "one chunk per call");
        for d in &deltas {
            let calls = d["choices"][0]["delta"]["tool_calls"].as_array().unwrap();
            assert_eq!(calls.len(), 1, "never bundle: genai keeps only the first");
            assert!(d["choices"][0]["finish_reason"].is_null());
        }
        assert_eq!(
            deltas[0]["choices"][0]["delta"]["tool_calls"][0]["index"],
            0
        );
        assert_eq!(
            deltas[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "read_file"
        );

        let joined = frames.concat();
        assert!(joined.contains(r#""finish_reason":"tool_calls""#));
        // No text delta when the turn is tool-only.
        assert!(!joined.contains(r#""content""#));
    }

    #[test]
    fn usage_chunk_only_when_requested() {
        let reply = Reply {
            text: Some("hi".into()),
            tool_calls: vec![],
        };
        let frames = stream_frames("mock", "id", &reply, true, None);
        let usage_idx = frames.iter().position(|f| f.contains("usage")).unwrap();
        assert_eq!(usage_idx, frames.len() - 2, "usage sits just before [DONE]");
        assert!(frames[usage_idx].contains(r#""choices":[]"#));
    }

    #[test]
    fn non_streaming_completion_carries_tool_calls_on_the_message() {
        let reply = Reply {
            text: None,
            tool_calls: vec![ToolCall {
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        };
        let body = completion("mock", "id", &reply);
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            body["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "bash"
        );
    }
}
