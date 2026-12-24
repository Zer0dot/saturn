//! The scripted stand-in provider. Speaks enough of the OpenAI
//! chat-completions surface for genai's `openai` adapter, and records every
//! request so the prompt Saturn *built* is greppable after the fact.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::now_us;
use crate::openai::{self, ChatRequest};
use crate::script::{Outcome, Script};

/// A poisoned lock means some other request panicked mid-record; the data is
/// still coherent, and killing the mock for the rest of the run is worse.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Caps on what `/__requests` keeps in memory. Bodies are unbounded, so both
/// a count and a byte budget are needed — 200 multi-megabyte prompts is
/// hundreds of MB. The JSONL file keeps every record regardless.
const MAX_RETAINED: usize = 200;
const MAX_RETAINED_BYTES: usize = 32 * 1024 * 1024;

/// Delivery of a streamed reply; the default writes every frame at once.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pace {
    /// Wait before the first frame.
    pub ttfb: Duration,
    /// Wait between frames after it.
    pub per_frame: Duration,
    /// Words per text delta; `None` sends the text whole.
    pub delta_tokens: Option<usize>,
}

/// One provider request on the [`now_us`] clock.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Exchange {
    pub arrived_us: u64,
    /// When the last response frame was handed to the socket; `None` while
    /// streaming, or if the client hung up first.
    pub ended_us: Option<u64>,
}

/// `/__stats`: every request since the last reset, per [`conversation`].
pub type Stats = BTreeMap<String, Vec<Exchange>>;

pub struct MockState {
    pub pace: Pace,
    /// Whether records keep the verbatim request body.
    pub record_bodies: bool,
    script: Mutex<Script>,
    /// Request+reply records, newest last, plus the JSONL sink. Both live
    /// under one lock so `n`, vector order, and file order can't diverge.
    records: Mutex<Records>,
    stats: Mutex<Stats>,
}

/// A retained record plus the serialized size it accounts for in the budget.
struct Retained {
    bytes: usize,
    entry: Value,
}

#[derive(Default)]
struct Records {
    entries: std::collections::VecDeque<Retained>,
    file: Option<std::fs::File>,
    /// Monotonic, independent of `entries.len()`, which trimming would move.
    next_n: usize,
    retained_bytes: usize,
}

impl MockState {
    /// Fails if `record_path` can't be opened — a silently dropped recording
    /// is worse than no recording, since the run looks fine either way.
    pub fn new(script: Script, record_path: Option<PathBuf>) -> Result<Self> {
        let file = match &record_path {
            Some(p) => Some(open_record(p)?),
            None => None,
        };
        Ok(Self {
            pace: Pace::default(),
            record_bodies: true,
            stats: Mutex::default(),
            script: Mutex::new(script),
            records: Mutex::new(Records {
                file,
                ..Default::default()
            }),
        })
    }

    pub fn turn_count(&self) -> usize {
        lock(&self.script).len()
    }

    /// Opens an exchange; the returned call closes it.
    fn begin_exchange(self: Arc<Self>, conversation: String, arrived_us: u64) -> impl FnOnce() {
        let index = {
            let mut stats = lock(&self.stats);
            let exchanges = stats.entry(conversation.clone()).or_default();
            exchanges.push(Exchange {
                arrived_us,
                ended_us: None,
            });
            exchanges.len() - 1
        };
        move || {
            let mut stats = lock(&self.stats);
            let exchange = stats.get_mut(&conversation).and_then(|e| e.get_mut(index));
            // After a reset, a newer request can hold this index.
            if let Some(exchange) = exchange.filter(|x| x.arrived_us == arrived_us) {
                exchange.ended_us = Some(now_us());
            }
        }
    }

    /// Stamps the record's sequence number under the same lock that appends
    /// it, so `n` always matches line order in the file. Returns that `n`.
    fn record(&self, mut entry: Value) -> usize {
        let mut r = lock(&self.records);
        r.next_n += 1;
        let n = r.next_n;
        if let Some(o) = entry.as_object_mut() {
            o.insert("n".into(), json!(n));
        }
        let serialized = serde_json::to_string(&entry).ok();
        let bytes = serialized.as_ref().map_or(0, String::len);
        if let Some(f) = r.file.as_mut() {
            if let Some(mut line) = serialized {
                // One write_all, not writeln!: two syscalls interleave under
                // concurrent agents and corrupt the JSONL.
                line.push('\n');
                use std::io::Write;
                if let Err(e) = f.write_all(line.as_bytes()) {
                    // Silence here would look like "the request never happened".
                    eprintln!("mockllm: recording to disk failed: {e}");
                    r.file = None;
                }
            }
        }
        r.retained_bytes += bytes;
        r.entries.push_back(Retained { bytes, entry });
        while r.entries.len() > MAX_RETAINED
            || (r.retained_bytes > MAX_RETAINED_BYTES && r.entries.len() > 1)
        {
            if let Some(dropped) = r.entries.pop_front() {
                r.retained_bytes = r.retained_bytes.saturating_sub(dropped.bytes);
            }
        }
        n
    }
}

/// Truncating, not appending: `n` restarts at 1 each process, so appending to
/// a previous run's file would interleave two numberings in one JSONL.
fn open_record(path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("opening record file {}", path.display()))
}

pub fn router(state: Arc<MockState>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/models", get(models))
        .route("/__health", get(|| async { "ok" }))
        .route("/__requests", get(requests))
        .route("/__stats", get(stats))
        .route("/__reset", post(reset))
        // A big canvas history blows past axum's 2MB default, and the 413
        // reaches Saturn as an opaque provider error.
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

async fn models() -> Response {
    Json(json!({
        "object": "list",
        "data": [{ "id": "mock", "object": "model", "created": 0, "owned_by": "saturn-harness" }],
    }))
    .into_response()
}

#[derive(Deserialize)]
struct RequestsQuery {
    /// Include the verbatim request body; omitted keeps the listing skimmable.
    /// Typed as a string because serde_urlencoded rejects `?full=1` for a
    /// `bool`, and a 400 on a debugging endpoint is pure friction.
    full: Option<String>,
}

fn truthy(v: Option<&String>) -> bool {
    matches!(v.map(String::as_str), Some("1" | "true" | "yes" | ""))
}

async fn requests(State(state): State<Arc<MockState>>, Query(q): Query<RequestsQuery>) -> Response {
    let r = lock(&state.records);
    let out: Vec<Value> = if truthy(q.full.as_ref()) {
        r.entries.iter().map(|e| e.entry.clone()).collect()
    } else {
        // Built field by field rather than cloned-then-stripped: cloning the
        // verbatim bodies only to drop them peaks at gigabytes on a big canvas.
        r.entries
            .iter()
            .map(|e| {
                let mut out = serde_json::Map::new();
                if let Some(o) = e.entry.as_object() {
                    for (k, v) in o.iter().filter(|(k, _)| k.as_str() != "request") {
                        out.insert(k.clone(), v.clone());
                    }
                }
                let count = e
                    .entry
                    .get("request")
                    .and_then(|r| r.get("messages"))
                    .and_then(Value::as_array)
                    .map(Vec::len);
                out.insert("message_count".into(), json!(count));
                Value::Object(out)
            })
            .collect()
    };
    drop(r);
    Json(out).into_response()
}

async fn stats(State(state): State<Arc<MockState>>) -> Json<Stats> {
    Json(lock(&state.stats).clone())
}

async fn reset(State(state): State<Arc<MockState>>) -> Response {
    lock(&state.script).reset();
    lock(&state.stats).clear();
    let mut r = lock(&state.records);
    r.entries.clear();
    r.next_n = 0;
    r.retained_bytes = 0;
    // Truncate the live handle rather than unlink-and-reopen: the old handle
    // stays valid, so a failure here can't silently stop recording.
    if let Some(f) = r.file.as_mut() {
        use std::io::{Seek, SeekFrom};
        if let Err(e) = f
            .set_len(0)
            .and_then(|()| f.seek(SeekFrom::Start(0)).map(|_| ()))
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("truncating the record file: {e}"),
            )
                .into_response();
        }
    }
    (StatusCode::OK, "reset").into_response()
}

/// Bound on the echoed `system`/`last_user` summary fields. The verbatim
/// body already lives in `request`; duplicating megabytes of it would make
/// the "skimmable" listing larger than the full one.
const SUMMARY_CHARS: usize = 2000;

fn summarize(s: &str) -> String {
    match s.char_indices().nth(SUMMARY_CHARS) {
        None => s.to_string(),
        Some((cut, _)) => format!("{}…", &s[..cut]),
    }
}

/// The agent title a Saturn system prompt opens with; empty for any other
/// request.
fn conversation(system: &str) -> &str {
    system
        .strip_prefix("You are '")
        .and_then(|rest| rest.split_once("', "))
        .map_or("", |(title, _)| title)
}

/// Streams `frames` on the schedule `pace` sets, calling `finished` as the
/// last one goes out. Deadlines are absolute so waits do not accumulate drift.
fn paced_body(frames: Vec<String>, pace: Pace, finished: impl FnOnce() + Send + 'static) -> Body {
    let start = tokio::time::Instant::now();
    let steps = frames.into_iter().enumerate();
    Body::from_stream(stream::unfold(
        (steps, Some(finished)),
        move |(mut steps, mut finished)| async move {
            let (i, frame) = steps.next()?;
            let due = pace.ttfb + pace.per_frame * i as u32;
            if !due.is_zero() {
                tokio::time::sleep_until(start + due).await;
            }
            if steps.len() == 0 {
                if let Some(finished) = finished.take() {
                    finished();
                }
            }
            Some((Ok::<_, Infallible>(frame), (steps, finished)))
        },
    ))
}

async fn chat_completions(State(state): State<Arc<MockState>>, body: String) -> Response {
    let arrived_us = now_us();
    let req: ChatRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        // A rejected request is recorded too: "the runtime sent something the
        // mock couldn't read" is exactly what the recorder exists to show.
        Err(e) => {
            state.record(json!({
                "model": Value::Null,
                "rejected": e.to_string(),
                "request_raw": body,
            }));
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": format!("bad request: {e}") } })),
            )
                .into_response();
        }
    };

    let system = req.system_text();
    let close_exchange = state
        .clone()
        .begin_exchange(conversation(&system).into(), arrived_us);
    let last_user = req.last_user_text();
    let (mut outcome, tool_rounds) = {
        let mut script = lock(&state.script);
        let outcome = script.next_outcome(&system, &last_user);
        (outcome, script.tool_rounds)
    };
    if let Outcome::Reply(reply) = &mut outcome {
        if tool_rounds.is_some_and(|cap| req.finished_rounds() >= cap) {
            reply.tool_calls.clear();
            reply.text.get_or_insert_with(|| "Done.".to_string());
        }
    }

    let mut entry = json!({
        "model": req.model,
        "stream": req.stream,
        "tools": req.tool_names(),
        "system": summarize(&system),
        "last_user": summarize(&last_user),
        "outcome": outcome,
    });
    if state.record_bodies {
        // Verbatim: tool schemas, thinking params and `extra_body` are exactly
        // the prompt-assembly bugs this recording exists to catch, and the
        // parsed subset would drop them.
        entry["request"] = serde_json::from_str(&body).unwrap_or(Value::Null);
    }
    let n = state.record(entry);
    // Unique per request: reused ids would only ever exercise Saturn's
    // duplicate-call_id path.
    let id = format!("mock-{n}");

    let reply = match outcome {
        Outcome::Reply(r) => r,
        // Errors answer the same way whether or not the caller asked to
        // stream — a provider that rejects a request never opens a stream.
        Outcome::Error { status, body } => {
            close_exchange();
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            return (code, [(header::CONTENT_TYPE, "application/json")], body).into_response();
        }
    };

    if !req.stream {
        close_exchange();
        return Json(openai::completion(&req.model, &id, &reply)).into_response();
    }

    let include_usage = req.stream_options.as_ref().is_some_and(|o| o.include_usage);
    let pace = state.pace;
    let frames = openai::stream_frames(&req.model, &id, &reply, include_usage, pace.delta_tokens);
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        paced_body(frames, pace, close_exchange),
    )
        .into_response()
}
