//! The mock provider: scripted answers per dialect, a record of what was asked,
//! and Anthropic's prefix check on thinking blocks.

use super::{is_thinking, Canon, Rebuild, Seen, Wire};
use crate::common::{anthropic_sse, drain, openai_chat_sse, openai_tool_call, sse_events};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use saturn::context::count_tokens;
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Anthropic's prefix fingerprint: tools, system, then turns, where a run of
/// same-role messages is one turn and thinking is linked but not hashed.
#[derive(Clone)]
struct Seal {
    hash: Sha256,
    role: String,
    last: Option<String>,
}

impl Seal {
    fn new(canon: &Canon) -> Self {
        let hash = Sha256::new().chain_update(json!([canon.tools, canon.system]).to_string());
        Self {
            hash,
            role: String::new(),
            last: None,
        }
    }

    fn turn(&mut self, role: &str) {
        if self.role != role {
            self.role = role.to_string();
            self.hash.update(format!("\n{role}\n"));
        }
    }

    fn prefix(&self) -> String {
        hex::encode(&self.hash.clone().finalize()[..8])
    }

    fn sign(&mut self) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = format!("think-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let previous = self.last.replace(id.clone());
        let previous = previous.unwrap_or_else(|| "none".into());
        format!("{id}.{}.{previous}", self.prefix())
    }

    /// Whether `signature` was made here; only a run's first block may miss
    /// its predecessor.
    fn accepts(&mut self, signature: &str) -> bool {
        let mut fields = signature.split('.');
        let (id, prefix, previous) = (fields.next(), fields.next(), fields.next());
        let linked = self.last.is_none() || self.last.as_deref() == previous;
        let accepted = linked && prefix == Some(self.prefix().as_str());
        if accepted {
            self.last = id.map(str::to_string);
        }
        accepted
    }

    /// Reads a request; returns the seal at its end and the paths of thinking
    /// bound to another prefix.
    fn read(canon: &Canon) -> (Self, Vec<String>) {
        let mut seal = Self::new(canon);
        let mut invalid = Vec::new();
        for (i, message) in canon.messages.iter().enumerate() {
            seal.turn(message["role"].as_str().unwrap());
            for (j, block) in message["content"].as_array().unwrap().iter().enumerate() {
                if !is_thinking(block) {
                    seal.hash.update(block.to_string());
                } else if !seal.accepts(block["signature"].as_str().unwrap()) {
                    invalid.push(format!("messages.{i}.content.{j}"));
                }
            }
        }
        (seal, invalid)
    }
}

pub(super) type Hook = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One scripted provider answer; it carries private reasoning unless `bare`.
#[derive(Default)]
pub struct Reply {
    text: String,
    calls: Vec<(String, Value)>,
    blocks: Vec<Value>,
    raw: Option<String>,
    stop: Option<&'static str>,
    status: Option<u16>,
    usage: Option<f64>,
    bare: bool,
    unkept: bool,
    before: Option<Hook>,
}

pub fn text(text: &str) -> Reply {
    Reply {
        text: text.into(),
        ..Default::default()
    }
}

pub fn call(tool: &str, args: Value) -> Reply {
    calls(vec![(tool, args)])
}

/// A call without side effects, to give a turn one more round.
pub fn search() -> Reply {
    call("search_agents", json!({}))
}

/// Parallel tool calls in one round.
pub fn calls(calls: Vec<(&str, Value)>) -> Reply {
    let calls = calls.into_iter().map(|(name, args)| (name.into(), args));
    Reply {
        calls: calls.collect(),
        ..Default::default()
    }
}

/// An HTTP error in place of an answer.
pub fn failure(status: u16) -> Reply {
    Reply {
        status: Some(status),
        unkept: true,
        ..Default::default()
    }
}

/// A verbatim event stream.
pub fn raw(stream: String) -> Reply {
    Reply {
        raw: Some(stream),
        ..Default::default()
    }
}

/// Anthropic content blocks verbatim; `thinking` blocks are signed on the way.
pub fn blocks(blocks: Vec<Value>) -> Reply {
    Reply {
        blocks,
        ..Default::default()
    }
}

impl Reply {
    /// Runs `work` after the request arrives and before this answer leaves,
    /// so while the agent is executing.
    pub fn after(mut self, work: impl Future<Output = ()> + Send + 'static) -> Self {
        self.before = Some(Box::pin(work));
        self
    }

    /// Puts `text` before the tool calls.
    pub fn saying(mut self, text: &str) -> Self {
        self.text = text.into();
        self
    }

    pub fn stop(mut self, reason: &'static str) -> Self {
        self.stop = Some(reason);
        self
    }

    /// Reports `ratio` prompt tokens for each token of the request.
    pub fn usage(mut self, ratio: f64) -> Self {
        self.usage = Some(ratio);
        self
    }

    /// Leaves out the private reasoning.
    pub fn bare(mut self) -> Self {
        self.bare = true;
        self
    }

    /// The answer never enters history, or not as sent.
    pub fn unkept(mut self) -> Self {
        self.unkept = true;
        self
    }

    /// Anthropic blocks as the API returns them, signed under `seal`.
    fn sealed(&self, mut seal: Seal, first_id: usize) -> Vec<Value> {
        let mut blocks = self.blocks.clone();
        if blocks.is_empty() {
            if !self.bare {
                blocks.push(json!({"type":"thinking", "thinking":"private"}));
            }
            if !self.text.is_empty() {
                blocks.push(json!({"type":"text", "text":self.text}));
            }
            for (index, (name, args)) in self.calls.iter().enumerate() {
                let id = format!("call_{}", first_id + index);
                blocks.push(json!({"type":"tool_use", "id":id, "name":name, "input":args}));
            }
        }
        seal.turn("assistant");
        let before = seal.last.clone();
        for block in &mut blocks {
            if is_thinking(block) {
                block["signature"] = json!(seal.sign());
                continue;
            }
            if block["type"] == "fallback" {
                seal.last = before.clone();
            }
            seal.hash.update(block.to_string());
        }
        blocks
    }

    fn stream(&self, wire: Wire, first_id: usize, tokens: usize) -> String {
        if let Some(stream) = &self.raw {
            return stream.clone();
        }
        let named = |index: usize| format!("call_{}", first_id + index);
        match wire {
            Wire::Anthropic => unreachable!("sealed blocks stream through anthropic_sse"),
            Wire::Gemini => {
                let mut parts = Vec::new();
                if !self.text.is_empty() {
                    parts.push(json!({"text":self.text}));
                }
                for (name, args) in &self.calls {
                    let mut part = json!({"functionCall":{"name":name, "args":args}});
                    if !self.bare {
                        part["thoughtSignature"] = json!("private");
                    }
                    parts.push(part);
                }
                let content = json!({"role":"model", "parts":parts});
                let body = json!({"candidates":[{"content":content, "finishReason":"STOP"}],
                    "usageMetadata":{"promptTokenCount":tokens}});
                format!("data: {body}\n\n")
            }
            Wire::Responses => {
                let mut items = Vec::new();
                if !self.bare {
                    items.push(json!({"type":"reasoning", "id":"rs", "summary":[],
                        "encrypted_content":"private"}));
                }
                for (index, (name, args)) in self.calls.iter().enumerate() {
                    items.push(json!({"type":"function_call", "id":format!("fc{index}"),
                        "call_id":named(index), "name":name, "arguments":args.to_string(),
                        "status":"completed"}));
                }
                let mut events = Vec::new();
                if !self.text.is_empty() {
                    events.push(json!({"type":"response.output_text.delta", "delta":self.text}));
                }
                for (index, item) in items.iter().enumerate() {
                    for kind in ["added", "done"] {
                        events.push(json!({"type":format!("response.output_item.{kind}"),
                            "output_index":index, "item":item}));
                    }
                }
                events.push(
                    json!({"type":"response.completed", "response":{"id":"fixture",
                    "status":"completed", "model":"gpt-5.6", "output":items}}),
                );
                sse_events(&events)
            }
            Wire::Chat | Wire::DeepSeek | Wire::Moonshot => {
                let calls: Vec<Value> = self
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(at, (name, args))| openai_tool_call(at, &named(at), name, args.clone()))
                    .collect();
                let answer = openai_chat_sse(&self.text, &calls);
                if wire == Wire::Chat || self.bare {
                    return answer;
                }
                let delta = json!({"reasoning_content":"private"});
                let chunk = json!({"choices":[{"index":0, "delta":delta, "finish_reason":null}]});
                format!("data: {chunk}\n\n{answer}")
            }
        }
    }
}

/// What a kept assistant turn looks like when sent back: a fallback leaves out
/// the thinking and tool calls before it.
fn returned(blocks: &[Value]) -> Value {
    let fallback = blocks.iter().rposition(|b| b["type"] == "fallback");
    let kept: Vec<&Value> = blocks
        .iter()
        .enumerate()
        .filter(|(index, block)| {
            fallback.is_none_or(|at| *index >= at)
                || !(is_thinking(block) || block["type"] == "tool_use")
        })
        .map(|(_, block)| block)
        .collect();
    json!({"role":"assistant", "content":kept})
}

/// The mock provider's state: the script, and the requests of the current turn.
pub(super) struct Desk {
    pub wire: Wire,
    pub agent: String,
    pub events: broadcast::Receiver<SystemEvent>,
    pub script: VecDeque<Reply>,
    pub seen: Vec<Seen>,
    /// The next request may carry a new prompt and tool list.
    pub new_prompt: bool,
    /// The running turn has to compact, once.
    pub compacting: bool,
    pub calls: usize,
}

impl Desk {
    /// Whether the agent's history was compacted since its last request.
    fn compacted(&mut self) -> bool {
        drain(&mut self.events).iter().any(|event| {
            matches!(event, SystemEvent::CompactionCompleted { agent_id, summary_len }
                if *agent_id == self.agent && *summary_len > 0)
        })
    }

    /// Records one request; returns the answer and what to await before it.
    pub fn receive(&mut self, body: Value) -> (Response, Option<Hook>) {
        let wire = self.wire;
        let refuse = |status: u16, message: &str| {
            let error = json!({"type":"invalid_request_error", "message":message});
            let status = StatusCode::from_u16(status).unwrap();
            (status, axum::Json(json!({"type":"error", "error":error}))).into_response()
        };
        // Summaries are the only requests without tools.
        if body["tools"].as_array().is_none_or(Vec::is_empty) {
            return (summary(wire), None);
        }
        let compacted = self.compacted();
        let new_prompt = std::mem::take(&mut self.new_prompt);
        let allowed = if compacted && std::mem::take(&mut self.compacting) {
            Rebuild::Everything
        } else if new_prompt {
            Rebuild::Prompt
        } else {
            Rebuild::Nothing
        };
        let mut seen = Seen {
            wire,
            compacted,
            allowed,
            rejected: false,
            reply: None,
            body,
        };
        let mut sealed = None;
        if wire == Wire::Anthropic {
            let (seal, invalid) = Seal::read(&Canon::of(wire, &seen.body));
            let mode = &seen.body["thinking"]["block_binding"]["prefix_mismatch_behavior"];
            if let (Some(path), false) = (invalid.first(), mode == "drop_block") {
                let message = format!(
                    "{path}: Invalid `signature` in `thinking` block. The block is bound to a \
                     different conversation. Remove the block, or set \
                     `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."
                );
                seen.rejected = true;
                self.seen.push(seen);
                return (refuse(400, &message), None);
            }
            sealed = Some((seal, invalid));
        }
        let Some(mut reply) = self.script.pop_front() else {
            self.seen.push(seen);
            return (refuse(400, "unscripted provider request"), None);
        };
        let first_id = self.calls;
        self.calls += reply.calls.len();
        let hook = reply.before.take();
        if let Some(status) = reply.status {
            self.seen.push(seen);
            return (refuse(status, "scripted failure"), hook);
        }
        let tokens = reply.usage.map_or(1, |ratio| {
            (count_tokens(&seen.body.to_string()) as f64 * ratio) as usize
        });
        let stream = match sealed {
            Some((seal, invalid)) => {
                let blocks = reply.sealed(seal, first_id);
                if !reply.unkept {
                    seen.reply = Some(returned(&blocks));
                }
                let dropped: Vec<Value> = invalid
                    .iter()
                    .map(|path| {
                        json!({"type":"thinking_dropped", "path":path,
                            "reason":"prefix_binding_mismatch"})
                    })
                    .collect();
                let start = json!({"type":"message_start", "message":{"id":"fixture",
                    "type":"message", "role":"assistant", "model":"fixture", "content":[],
                    "input_transformations":dropped,
                    "usage":{"input_tokens":tokens, "output_tokens":0}}});
                let stream = anthropic_sse(&blocks, reply.stop);
                // The shared builder's own start reports neither.
                let (_, rest) = stream.split_once("\n\n").unwrap();
                sse_events(&[start]) + rest
            }
            None => reply.stream(wire, first_id, tokens),
        };
        self.seen.push(seen);
        (event_stream(stream), hook)
    }
}

fn event_stream(body: String) -> Response {
    ([("content-type", "text/event-stream")], body).into_response()
}

/// A compaction summary in `wire`'s reply shape.
fn summary(wire: Wire) -> Response {
    const TEXT: &str = "Summary of the earlier work.";
    let body = match wire {
        Wire::Anthropic => json!({"id":"summary", "type":"message", "role":"assistant",
            "model":"fixture", "content":[{"type":"text", "text":TEXT}],
            "stop_reason":"end_turn", "usage":{"input_tokens":1, "output_tokens":2}}),
        Wire::Gemini => json!({"candidates":[{"finishReason":"STOP",
            "content":{"role":"model", "parts":[{"text":TEXT}]}}]}),
        Wire::Responses => {
            return event_stream(text(TEXT).stream(wire, 0, 1));
        }
        _ => json!({"id":"summary", "object":"chat.completion", "model":"fixture",
            "choices":[{"index":0, "message":{"role":"assistant", "content":TEXT},
                "finish_reason":"stop"}]}),
    };
    axum::Json(body).into_response()
}

pub(super) async fn answer(State(desk): State<Arc<Mutex<Desk>>>, body: String) -> Response {
    let body = serde_json::from_str(&body).unwrap();
    let (response, hook) = desk.lock().unwrap().receive(body);
    if let Some(hook) = hook {
        hook.await;
    }
    response
}
