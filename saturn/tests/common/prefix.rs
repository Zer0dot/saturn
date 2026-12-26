//! Prompt-prefix regression kit: a mock provider that records every request
//! of a scripted conversation, and the append-only check over the record.
//!
//! A request is compared as tools, system, then one unit per message, each its
//! JSON with keys in the order sent. Only what a moving cache marker does is
//! tolerated: the marker key, and a string where the marked form is one text
//! block, except where OpenAI's own API is sent blocks alone. Same-role
//! messages are never joined and text is never trimmed.

use genai::chat::{ContentPart, MessageContent};
use serde_json::{json, Value};
use std::fmt;

#[path = "prefix/alarms.rs"]
mod alarms;
#[path = "prefix/provider.rs"]
mod provider;
#[path = "prefix/talk.rs"]
mod talk;

pub use provider::{blocks, call, calls, failure, raw, refusal, search, text, Reply};
pub use talk::{quick_shells, Talk, World};

/// Provider dialects Saturn speaks, each with the model that selects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// Preserved-thinking model: the mock runs the prefix check on it.
    Anthropic,
    Responses,
    /// The same API at the backend of a ChatGPT sign-in.
    Codex,
    Chat,
    Gemini,
    DeepSeek,
    Moonshot,
}

impl Wire {
    pub fn model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-opus-5-6",
            Self::Responses => "gpt-5.6",
            Self::Codex => "openai_resp::gpt-5.6",
            Self::Chat => "openai::gpt-5.6",
            Self::Gemini => "gemini-3.7-flash",
            Self::DeepSeek => "deepseek::deepseek-v4-pro",
            Self::Moonshot => "openai::kimi-k2.6",
        }
    }

    pub fn is_responses(self) -> bool {
        matches!(self, Self::Responses | Self::Codex)
    }
}

/// One request as comparable units, in the order providers cache them.
#[derive(Clone, Debug, PartialEq)]
pub struct Canon {
    pub tools: Value,
    pub system: Value,
    pub messages: Vec<Value>,
}

const MARKERS: [&str; 2] = ["cache_control", "prompt_cache_breakpoint"];

/// `blocks` without cache markers; a string becomes one text block if `wire`
/// may send that for it.
fn plain(blocks: &Value, wire: Wire) -> Value {
    match blocks {
        Value::String(text) if !wire.is_responses() && wire != Wire::Chat => {
            json!([{"type": "text", "text": text}])
        }
        Value::Array(blocks) => blocks
            .iter()
            .cloned()
            .map(|mut block| {
                if let Some(block) = block.as_object_mut() {
                    block.retain(|key, _| !MARKERS.contains(&key.as_str()));
                }
                block
            })
            .collect(),
        other => other.clone(),
    }
}

impl Canon {
    pub fn of(wire: Wire, body: &Value) -> Self {
        let row = |row: &Value| {
            let mut row = row.clone();
            for field in ["content", "output"] {
                if let Some(blocks) = row.get_mut(field) {
                    *blocks = plain(blocks, wire);
                }
            }
            row
        };
        let field = match wire {
            Wire::Gemini => "contents",
            _ if wire.is_responses() => "input",
            _ => "messages",
        };
        let mut messages: Vec<Value> = body[field].as_array().unwrap().iter().map(row).collect();
        let system = match wire {
            Wire::Anthropic => plain(&body["system"], wire),
            Wire::Gemini => body["systemInstruction"].clone(),
            _ if messages[0]["role"] == "system" => messages.remove(0),
            _ => Value::Null,
        };
        Self {
            tools: plain(&body["tools"], wire),
            system,
            messages,
        }
    }

    /// One line per unit, so a string prefix is a prefix of whole units.
    pub fn text(&self) -> String {
        let mut text = format!("T {}\nS {}\n", self.tools, self.system);
        for message in &self.messages {
            text.push_str(&format!("M {message}\n"));
        }
        text
    }

    /// How many user messages hold one text block and nothing else, with
    /// `text` in it: a tool result or a merged message does not count.
    pub fn notices(&self, text: &str) -> usize {
        let tells = |row: &&Value| match content(row) {
            Some([block]) => block["text"].as_str().is_some_and(|it| it.contains(text)),
            _ => false,
        };
        let users = self.messages.iter().filter(|row| row["role"] == "user");
        users.filter(tells).count()
    }

    /// The thinking blocks, and the request without them.
    fn split_thinking(mut self) -> (Value, Self) {
        let mut thinking = Vec::new();
        for message in &mut self.messages {
            let blocks = message.get_mut("content");
            if let Some(blocks) = blocks.and_then(Value::as_array_mut) {
                thinking.extend(blocks.extract_if(.., |block| is_thinking(block)));
            }
        }
        (json!(thinking), self)
    }
}

/// `canon` without what only the destination that issued it may read.
fn public(mut canon: Canon) -> Canon {
    omit_reasoning_items(&mut canon.messages);
    for row in &mut canon.messages {
        if let Some(row) = row.as_object_mut() {
            row.remove("reasoning_content");
        }
        for field in ["content", "parts"] {
            if let Some(blocks) = row.get_mut(field).and_then(Value::as_array_mut) {
                blocks.retain(|block| !is_thinking(block));
                for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
                    block.remove("thoughtSignature");
                }
            }
        }
    }
    canon
}

/// Leaves out Responses reasoning, and the id of each item it came before in
/// the same answer.
fn omit_reasoning_items(rows: &mut Vec<Value>) {
    let mut reasoned = false;
    rows.retain_mut(|row| {
        let kind = row["type"].as_str().unwrap_or_default();
        let answers = kind == "function_call" || row["role"] == "assistant";
        let is_reasoning = kind == "reasoning";
        reasoned = is_reasoning || (reasoned && answers);
        if let Some(row) = row.as_object_mut().filter(|_| reasoned) {
            row.shift_remove("id");
        }
        !is_reasoning
    });
}

fn is_thinking(block: &Value) -> bool {
    block["type"] == "thinking"
}

fn content(row: &Value) -> Option<&[Value]> {
    let blocks = row.get("content").or(row.get("parts"))?;
    blocks.as_array().map(Vec::as_slice)
}

/// What a message says beside its content: role, tool calls, reasoning, ids.
fn envelope(row: &Value) -> Value {
    let mut row = row.clone();
    if let Some(row) = row.as_object_mut() {
        row.retain(|key, _| key != "content" && key != "parts");
    }
    row
}

/// How a sent message differs from `now` in its place.
pub fn change(sent: &Value, now: &Value) -> Part {
    let (Some(old), Some(new)) = (content(sent), content(now)) else {
        return Part::Messages;
    };
    // How Saturn and the OpenAI adapters join texts.
    let joined = |blocks: &[Value]| {
        let texts = blocks.iter().map(|it| it["text"].as_str());
        let parts = texts.map(|text| text.map(ContentPart::from_text));
        MessageContent::from_parts(parts.collect::<Option<Vec<_>>>()?).joined_texts()
    };
    let grown = |(was, is): (String, String)| is.starts_with(&format!("{was}\n"));
    let texts = joined(old).zip(joined(new));
    let same = texts.as_ref().is_some_and(|(was, is)| was == is);
    if envelope(sent) != envelope(now) {
        Part::Messages
    } else if old.len() > 1 && new.len() == 1 && same {
        Part::Joined
    } else if new.len() > old.len() && new.starts_with(old) || texts.is_some_and(grown) {
        Part::Merged
    } else {
        Part::Messages
    }
}

/// What a request may change besides adding to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rebuild {
    Nothing,
    /// System prompt and tools, after an instruction edit.
    Prompt,
    /// Private reasoning, after a move to another destination.
    Reasoning,
    /// Anything, after a compaction the scenario announced.
    Everything,
}

/// One recorded provider request of a conversation.
#[derive(Clone, Debug)]
pub struct Seen {
    pub wire: Wire,
    pub body: Value,
    /// The history was compacted since the previous request.
    compacted: bool,
    allowed: Rebuild,
    /// The prefix check answered 400.
    pub rejected: bool,
    /// The messages that must come back next: only for Anthropic and
    /// Responses, whose replies and requests share one shape, and when kept.
    pub reply: Vec<Value>,
    /// Holds Responses reasoning that is bound to another prefix.
    stale: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Tools,
    System,
    Messages,
    /// Another message's blocks or text, added to the end of one.
    Merged,
    /// The text blocks of one message, sent as a single block.
    Joined,
    /// Thinking Saturn stopped replaying after a new prefix or a 400.
    Thinking,
    /// A compaction the scenario did not announce.
    Rebuild,
}

/// The first difference in one part between a request and what followed it.
#[derive(Clone, Debug)]
pub struct Drift {
    pub wire: Wire,
    /// Index of the request that broke the prefix, and of the changed message.
    pub at: (usize, usize),
    pub part: Part,
    pub sent: String,
    pub now: String,
}

fn shared(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> usize {
    let same = a.zip(b).take_while(|(a, b)| a == b);
    same.map(|(a, _)| a.len_utf8()).sum()
}

impl Drift {
    /// Length of what both texts start with.
    fn head(&self) -> usize {
        shared(self.sent.chars(), self.now.chars())
    }

    /// Both texts without what they share at either end.
    pub fn changed(&self) -> (&str, &str) {
        let head = self.head();
        let (sent, now) = (&self.sent[head..], &self.now[head..]);
        let tail = shared(sent.chars().rev(), now.chars().rev());
        (&sent[..sent.len() - tail], &now[..now.len() - tail])
    }

    /// Whether `text` is in the change, or within 60 characters before it.
    pub fn shows(&self, text: &str) -> bool {
        let (sent, now) = self.changed();
        let head = &self.sent[..self.head()];
        let near = head.char_indices().rev().nth(59).map_or(0, |(at, _)| at);
        [sent, now]
            .iter()
            .any(|side| format!("{}{side}", &head[near..]).contains(text))
    }
}

impl fmt::Display for Drift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clip = |text: &str| match text.char_indices().nth(400) {
            Some((end, _)) => format!("{}… ({} bytes)", &text[..end], text.len()),
            None => text.to_string(),
        };
        let (sent, now) = self.changed();
        let (request, message) = self.at;
        write!(
            f,
            "{:?} request #{request}, {:?}[{message}]\n  - {}\n  + {}",
            self.wire,
            self.part,
            clip(sent),
            clip(now)
        )
    }
}

/// Every break of the append-only rule: a request must extend the previous one
/// of its wire, and the reply to it, unless a rebuild was allowed.
pub fn drifts(seen: &[Seen]) -> Vec<Drift> {
    let mut found = Vec::new();
    for (at, request) in seen.iter().enumerate() {
        let mut drift = |part, message, sent: String, now: String| {
            found.push(Drift {
                wire: request.wire,
                at: (at, message),
                part,
                sent,
                now,
            })
        };
        let earlier = seen[..at].iter().rfind(|old| old.wire == request.wire);
        let Some(old) = earlier.filter(|_| request.allowed != Rebuild::Everything) else {
            continue;
        };
        if request.compacted {
            drift(Part::Rebuild, 0, String::new(), "compacted".into());
            continue;
        }
        let new_prompt = request.allowed == Rebuild::Prompt;
        let mut sent = Canon::of(old.wire, &old.body);
        let mut now = Canon::of(request.wire, &request.body);
        sent.messages.extend(old.reply.clone());
        if request.allowed == Rebuild::Reasoning {
            (sent, now) = (public(sent), public(now));
        }
        if now.text().starts_with(&sent.text()) {
            let rebuilt = |old: &Seen| old.allowed != Rebuild::Nothing;
            if request.stale && !seen[..=at].iter().any(rebuilt) {
                drift(Part::Thinking, 0, String::new(), "removed".into());
            }
            continue;
        }
        let rebuilt = sent.tools != now.tools || sent.system != now.system;
        for (part, sent, now) in [
            (Part::Tools, &sent.tools, &now.tools),
            (Part::System, &sent.system, &now.system),
        ] {
            let (sent, now) = (sent.to_string(), now.to_string());
            if sent != now && !new_prompt {
                drift(part, 0, sent, now);
            }
        }
        // A new prefix leaves out the thinking bound to the old one.
        if new_prompt || rebuilt || seen[..at].iter().any(|old| old.rejected) {
            let (thought, thinks);
            (thought, sent) = sent.split_thinking();
            (thinks, now) = now.split_thinking();
            if thought != thinks && !new_prompt {
                let (thought, thinks) = (thought.to_string(), thinks.to_string());
                drift(Part::Thinking, 0, thought, thinks);
            }
        }
        for (index, message) in sent.messages.iter().enumerate() {
            let now = now.messages.get(index).unwrap_or(&Value::Null);
            let texts = (message.to_string(), now.to_string());
            if texts.0 == texts.1 {
                continue;
            }
            let part = change(message, now);
            drift(part, index, texts.0, texts.1);
            // Only a join leaves the messages after it in place.
            if part != Part::Joined {
                break;
            }
        }
    }
    found
}
