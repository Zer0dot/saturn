//! The mock provider: scripted answers per dialect, a record of what was asked,
//! and the prefix check on Anthropic's thinking and OpenAI's reasoning.

use super::{is_thinking, Canon, Rebuild, Seen, Wire};
use crate::common::{anthropic_sse, drain, openai_chat_sse, openai_tool_call, sse_events};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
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

/// A prefix fingerprint: tools, system, then turns, where a run of same-role
/// messages is one turn and thinking is linked but not hashed.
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
        let id = unique("think");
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

    /// Reads a request; returns the seal at its end and the paths, or the ids
    /// on Responses, of thinking bound to another prefix.
    fn read(wire: Wire, canon: &Canon) -> (Self, Vec<String>) {
        let mut seal = Self::new(canon);
        let mut invalid = Vec::new();
        for (i, message) in canon.messages.iter().enumerate() {
            if wire.is_responses() {
                if message["type"] != "reasoning" {
                    seal.hash.update(message.to_string());
                } else if !seal.accepts(message["encrypted_content"].as_str().unwrap()) {
                    invalid.push(message["id"].as_str().unwrap_or_default().into());
                }
                continue;
            }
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

fn unique(kind: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{kind}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

pub(super) type Hook = Pin<Box<dyn Future<Output = ()> + Send>>;
type Edit = Box<dyn Fn(&mut Vec<Value>) + Send>;

/// One scripted provider answer; it carries private reasoning unless `bare`.
#[derive(Default)]
pub struct Reply {
    text: String,
    calls: Vec<(String, Value)>,
    blocks: Vec<Value>,
    raw: Option<String>,
    stop: Option<&'static str>,
    refusal: Option<(u16, Value)>,
    edit: Option<Edit>,
    usage: Option<f64>,
    bare: bool,
    unkept: bool,
    before: Option<Hook>,
    midway: Option<Hook>,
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
    refusal(
        status,
        json!({"type":"invalid_request_error", "message":"scripted failure"}),
    )
}

/// An HTTP error with these `error` fields in place of an answer.
pub fn refusal(status: u16, error: Value) -> Reply {
    Reply {
        refusal: Some((status, error)),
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

/// Anthropic content blocks or Responses items verbatim, except that thinking
/// is signed on the way.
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

    /// Runs `work` once this answer was handed over, perhaps before the runtime
    /// has read it, and only then ends its stream.
    pub fn midway(mut self, work: impl Future<Output = ()> + Send + 'static) -> Self {
        self.midway = Some(Box::pin(work));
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

    /// Rewrites the events of a Responses stream before they leave.
    pub fn streamed(mut self, edit: impl Fn(&mut Vec<Value>) + Send + 'static) -> Self {
        self.edit = Some(Box::new(edit));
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
        let fallback = blocks.iter().rposition(|b| b["type"] == "fallback");
        for (index, block) in blocks.iter_mut().enumerate() {
            if is_thinking(block) {
                block["signature"] = json!(seal.sign());
                continue;
            }
            if block["type"] == "fallback" {
                seal.last = before.clone();
            }
            // A declined block must not come back, so nothing is bound to it.
            if !(is_declinable(block) && fallback.is_some_and(|at| index < at)) {
                seal.hash.update(block.to_string());
            }
        }
        blocks
    }

    /// The output items of a Responses answer, signed under `seal`.
    fn items(&self, mut seal: Seal, first_id: usize) -> Vec<Value> {
        let mut items = self.blocks.clone();
        if items.is_empty() {
            if !self.bare {
                items.push(json!({"type":"reasoning", "summary":[]}));
            }
            if !self.text.is_empty() {
                let text = json!({"type":"output_text", "text":self.text, "annotations":[]});
                items.push(
                    json!({"type":"message", "id":unique("msg"), "role":"assistant",
                    "status":"completed", "content":[text]}),
                );
            }
            for (index, (name, args)) in self.calls.iter().enumerate() {
                let call_id = format!("call_{}", first_id + index);
                items.push(
                    json!({"type":"function_call", "id":unique("fc"), "call_id":call_id,
                    "name":name, "arguments":args.to_string(), "status":"completed"}),
                );
            }
        }
        for item in &mut items {
            if item["type"] == "reasoning" {
                item["id"] = json!(unique("rs"));
                item["encrypted_content"] = json!(seal.sign());
            } else {
                seal.hash.update(item.to_string());
            }
        }
        items
    }

    fn stream(&self, wire: Wire, first_id: usize, tokens: usize) -> String {
        if let Some(stream) = &self.raw {
            return stream.clone();
        }
        let named = |index: usize| format!("call_{}", first_id + index);
        match wire {
            Wire::Anthropic | Wire::Responses | Wire::Codex => {
                unreachable!("sealed answers stream apart")
            }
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
            Wire::Chat | Wire::DeepSeek | Wire::Moonshot => {
                let calls: Vec<Value> = self
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(at, (name, args))| openai_tool_call(at, &named(at), name, args.clone()))
                    .collect();
                let mut answer = openai_chat_sse(&self.text, &calls);
                if let Some(reason) = self.stop {
                    let ended = |reason| format!("\"finish_reason\":\"{reason}\"");
                    answer = answer.replace(&ended("stop"), &ended(reason));
                }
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

/// The event stream of a Responses answer with `items`.
fn response_events(items: &[Value], removed: &[Value]) -> Vec<Value> {
    let mut events = vec![json!({"type":"response.created", "response":{"id":"fixture"}})];
    for (index, item) in items.iter().enumerate() {
        let mut event = |kind: &str, field: &str, value: Value| {
            events.push(
                json!({"type":format!("response.{kind}"), "output_index":index,
                "item_id":item["id"], field:value}),
            );
        };
        let mut begun = item.clone();
        if let Some(status) = begun.get_mut("status") {
            *status = json!("in_progress");
        }
        let (mut deltas, mut kind) = (Vec::new(), "function_call_arguments.delta");
        if let Some(content) = begun["content"].as_array_mut() {
            for part in std::mem::take(content) {
                let refusal = part["type"] == "refusal";
                kind = if refusal {
                    "refusal.delta"
                } else {
                    "output_text.delta"
                };
                deltas.push(part[if refusal { "refusal" } else { "text" }].clone());
            }
        }
        if item["type"] == "function_call" {
            deltas.push(std::mem::replace(&mut begun["arguments"], json!("")));
        }
        event("output_item.added", "item", begun);
        deltas
            .into_iter()
            .for_each(|delta| event(kind, "delta", delta));
        event("output_item.done", "item", item.clone());
    }
    events.push(
        json!({"type":"response.completed", "response":{"id":"fixture",
        "status":"completed", "model":"gpt-5.6", "output":items,
        "input_transformations":removed}}),
    );
    events
}

/// Whether the API refuses to get `block` back from before a fallback.
fn is_declinable(block: &Value) -> bool {
    is_thinking(block) || block["type"] == "redacted_thinking" || block["type"] == "tool_use"
}

/// What a kept assistant turn looks like when sent back: a fallback leaves out
/// the thinking and tool calls before it.
fn returned(blocks: &[Value]) -> Value {
    let fallback = blocks.iter().rposition(|b| b["type"] == "fallback");
    let kept: Vec<&Value> = blocks
        .iter()
        .enumerate()
        .filter(|(index, block)| fallback.is_none_or(|at| *index >= at) || !is_declinable(block))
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
    /// The next request goes to another destination, or follows a refusal of
    /// private reasoning.
    pub moved: bool,
    /// Refuses a tool call without its reasoning, as Moonshot does.
    pub demands_reasoning: bool,
    /// The running turn has to compact, once.
    pub compacting: bool,
    /// The requests for a compaction summary.
    pub summaries: Vec<String>,
    /// The `session-id` of each request.
    pub sessions: Vec<Option<String>>,
    /// What the next approval judge awaits before it allows its call.
    pub judging: Option<Hook>,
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
        let refuse = |status: u16, error: Value| {
            let status = StatusCode::from_u16(status).unwrap();
            (status, axum::Json(json!({"type":"error", "error":error}))).into_response()
        };
        // Only a judge and a summary are asked for without tools.
        if body["tools"].as_array().is_none_or(Vec::is_empty) {
            let streams = body["stream"] == true;
            let judges = body.to_string().contains("[transcript]");
            if let Some(work) = self.judging.take_if(|_| judges) {
                let verdict = json!({"allow":true, "reason":"asked for"}).to_string();
                return (completion(wire, streams, &verdict), Some(work));
            }
            let response = completion(wire, streams, "Summary of the earlier work.");
            self.summaries.push(body.to_string());
            return (response, None);
        }
        assert!(body.get("instructions").is_none(), "it is not in the input");
        let compacted = self.compacted();
        let new_prompt = std::mem::take(&mut self.new_prompt);
        let moved = std::mem::take(&mut self.moved);
        let allowed = if compacted && std::mem::take(&mut self.compacting) {
            Rebuild::Everything
        } else if new_prompt {
            Rebuild::Prompt
        } else if moved {
            Rebuild::Reasoning
        } else {
            Rebuild::Nothing
        };
        let mut seen = Seen {
            wire,
            compacted,
            allowed,
            rejected: false,
            stale: false,
            reply: Vec::new(),
            body,
        };
        let is_bare = |row: &Value| {
            row["tool_calls"].is_array() && row["reasoning_content"].as_str().is_none()
        };
        let mut rows = seen.body["messages"].as_array().into_iter().flatten();
        if let Some(index) = rows.position(is_bare).filter(|_| self.demands_reasoning) {
            let message = format!(
                "thinking is enabled but reasoning_content is missing in assistant tool call \
                 message at index {index}"
            );
            seen.rejected = true;
            self.seen.push(seen);
            let error = json!({"type":"invalid_request_error", "message":message});
            return (refuse(400, error), None);
        }
        let mut sealed = None;
        if wire == Wire::Anthropic || wire.is_responses() {
            let (seal, invalid) = Seal::read(wire, &Canon::of(wire, &seen.body));
            let mode = &seen.body["thinking"]["block_binding"]["prefix_mismatch_behavior"];
            seen.stale = wire.is_responses() && !invalid.is_empty();
            let strict = wire == Wire::Anthropic && mode != "drop_block";
            if let Some(path) = invalid.first().filter(|_| strict) {
                let message = format!(
                    "{path}: Invalid `signature` in `thinking` block. The block is bound to a \
                     different conversation. Remove the block, or set \
                     `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\"."
                );
                seen.rejected = true;
                self.seen.push(seen);
                let error = json!({"type":"invalid_request_error", "message":message});
                return (refuse(400, error), None);
            }
            sealed = Some((seal, invalid));
        }
        let Some(mut reply) = self.script.pop_front() else {
            self.seen.push(seen);
            return (refuse(400, json!("unscripted provider request")), None);
        };
        let first_id = self.calls;
        self.calls += reply.calls.len();
        let hook = reply.before.take();
        if let Some((status, error)) = reply.refusal {
            self.moved = status == 404 || error["code"] == "invalid_encrypted_content";
            self.seen.push(seen);
            return (refuse(status, error), hook);
        }
        let tokens = reply.usage.map_or(1, |ratio| {
            (count_tokens(&seen.body.to_string()) as f64 * ratio) as usize
        });
        let stream = match sealed {
            Some((seal, invalid)) if wire.is_responses() && reply.raw.is_none() => {
                let items = reply.items(seal, first_id);
                let removed: Vec<Value> = invalid
                    .iter()
                    .map(|id| {
                        json!({"type":"reasoning", "id":id, "action":"removed",
                            "reason":"prefix_mismatch"})
                    })
                    .collect();
                let mut events = response_events(&items, &removed);
                if let Some(edit) = &reply.edit {
                    edit(&mut events);
                }
                if !reply.unkept {
                    seen.reply = items;
                }
                sse_events(&events)
            }
            Some((seal, invalid)) if wire == Wire::Anthropic => {
                let blocks = reply.sealed(seal, first_id);
                if !reply.unkept {
                    seen.reply = vec![returned(&blocks)];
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
            _ => reply.stream(wire, first_id, tokens),
        };
        self.seen.push(seen);
        let Some(work) = reply.midway else {
            return (event_stream(stream), hook);
        };
        let end = futures::stream::once(work).map(|()| String::new());
        let stream = futures::stream::iter([stream]).chain(end);
        let body = Body::from_stream(stream.map(Ok::<_, std::convert::Infallible>));
        (event_stream(body), hook)
    }
}

fn event_stream(body: impl IntoResponse) -> Response {
    ([("content-type", "text/event-stream")], body).into_response()
}

/// An answer of `text` alone in `wire`'s reply shape.
fn completion(wire: Wire, streams: bool, text: &str) -> Response {
    if streams {
        assert!(wire.is_responses(), "no other summary is streamed");
        let said = json!({"type":"message", "id":"msg_summary", "role":"assistant",
            "status":"completed", "content":[{"type":"output_text", "text":text}]});
        return event_stream(sse_events(&response_events(&[said], &[])));
    }
    let body = match wire {
        Wire::Anthropic => json!({"id":"summary", "type":"message", "role":"assistant",
            "model":"fixture", "content":[{"type":"text", "text":text}],
            "stop_reason":"end_turn", "usage":{"input_tokens":1, "output_tokens":2}}),
        Wire::Gemini => json!({"candidates":[{"finishReason":"STOP",
            "content":{"role":"model", "parts":[{"text":text}]}}]}),
        _ if wire.is_responses() => json!({"id":"summary", "status":"completed", "model":"gpt-5.6",
            "output":[{"type":"message", "id":"msg_summary", "role":"assistant",
                "content":[{"type":"output_text", "text":text}]}]}),
        _ => json!({"id":"summary", "object":"chat.completion", "model":"fixture",
            "choices":[{"index":0, "message":{"role":"assistant", "content":text},
                "finish_reason":"stop"}]}),
    };
    axum::Json(body).into_response()
}

pub(super) async fn answer(
    State(desk): State<Arc<Mutex<Desk>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let body = serde_json::from_str(&body).unwrap();
    let session = headers.get("session-id");
    let (response, hook) = {
        let mut desk = desk.lock().unwrap();
        desk.sessions
            .push(session.map(|id| id.to_str().unwrap().into()));
        desk.receive(body)
    };
    if let Some(hook) = hook {
        hook.await;
    }
    response
}
