//! Prompt-prefix regression kit: a mock provider that records every request
//! of a scripted conversation, and the append-only check over the record.
//!
//! A request is compared as tools, system, then one unit per message, each its
//! JSON with keys in the order sent. Only what a moving cache marker does is
//! tolerated: the marker key, and a string where the marked form is one text
//! block. Same-role messages are never joined and text is never trimmed.

use genai::chat::{ContentPart, MessageContent};
use serde_json::{json, Value};
use std::fmt;

#[path = "prefix/provider.rs"]
mod provider;
#[path = "prefix/talk.rs"]
mod talk;

pub use provider::{blocks, call, calls, failure, raw, search, text};
pub use talk::{quick_shells, Talk, World};

/// Provider dialects Saturn speaks, each with the model that selects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// Preserved-thinking model: the mock runs the prefix check on it.
    Anthropic,
    Responses,
    Chat,
    Gemini,
    DeepSeek,
    Moonshot,
}

impl Wire {
    pub fn model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-opus-5-6",
            Self::Responses => "openai_resp::gpt-5.6",
            Self::Chat => "openai::gpt-5.6",
            Self::Gemini => "gemini-3.7-flash",
            Self::DeepSeek => "deepseek::deepseek-v4-pro",
            Self::Moonshot => "openai::kimi-k2.6",
        }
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

/// `blocks` without cache markers; a string becomes one `kind` text block.
fn plain(blocks: &Value, kind: &str) -> Value {
    match blocks {
        Value::String(text) => json!([{"type": kind, "text": text}]),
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
            let kind = match (wire, row["role"].as_str()) {
                (Wire::Responses, Some("assistant")) => "output_text",
                (Wire::Responses, _) => "input_text",
                _ => "text",
            };
            let mut row = row.clone();
            for field in ["content", "output"] {
                if let Some(blocks) = row.get_mut(field) {
                    *blocks = plain(blocks, kind);
                }
            }
            row
        };
        let field = match wire {
            Wire::Gemini => "contents",
            Wire::Responses => "input",
            _ => "messages",
        };
        let mut messages: Vec<Value> = body[field].as_array().unwrap().iter().map(row).collect();
        let system = match wire {
            Wire::Anthropic => plain(&body["system"], "text"),
            Wire::Gemini => body["systemInstruction"].clone(),
            _ if messages[0]["role"] == "system" => messages.remove(0),
            _ => Value::Null,
        };
        Self {
            tools: plain(&body["tools"], "text"),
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
    /// The assistant message that must come back next: only for Anthropic,
    /// whose replies and requests share one shape, and only when kept.
    reply: Option<Value>,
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
    /// Thinking Saturn stopped replaying after a rejected request.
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
        if now.text().starts_with(&sent.text()) {
            continue;
        }
        if new_prompt || seen[..at].iter().any(|old| old.rejected) {
            let (thought, thinks);
            (thought, sent) = sent.split_thinking();
            (thinks, now) = now.split_thinking();
            if thought != thinks && !new_prompt {
                let (thought, thinks) = (thought.to_string(), thinks.to_string());
                drift(Part::Thinking, 0, thought, thinks);
            }
        }
        for (part, sent, now) in [
            (Part::Tools, &sent.tools, &now.tools),
            (Part::System, &sent.system, &now.system),
        ] {
            let (sent, now) = (sent.to_string(), now.to_string());
            if sent != now && !new_prompt {
                drift(part, 0, sent, now);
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
