//! Read-only debug viewer for an agent's stored DB transcript (`?debug-transcript=<agent>`).
//!
//! Separate launch root: it only issues authenticated GETs against the existing paginated
//! history endpoint (the server's auth layer is the access boundary) and never mutates,
//! exports, or feeds rows anywhere. Pages use the `before_seq` keyset so boundaries stay
//! exact while rows are appended.

use std::collections::HashSet;

use dioxus::prelude::*;
use serde_json::Value;

use crate::net::api::{fetch_graph, fetch_stored_history_page};

const PARAM: &str = "debug-transcript";
/// Text longer than this is clipped behind an explicit "show all" toggle.
pub(crate) const CLIP_CHARS: usize = 2_000;
const PAGE_SIZES: [u32; 4] = [25, 50, 100, 200];
/// Sentinel part index for a row's raw-JSON block in the expansion set.
const RAW: usize = usize::MAX;

/// `Some(agent)` (possibly empty) when the viewer was explicitly requested.
pub fn requested() -> Option<String> {
    let search = web_sys::window()?.location().search().ok()?;
    requested_from(&search)
}

pub(crate) fn requested_from(search: &str) -> Option<String> {
    let params = search.trim_start_matches('?');
    params.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == PARAM).then(|| decode(value))
    })
}

fn decode(value: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::decode_uri_component(&value.replace('+', " "))
            .map(String::from)
            .unwrap_or_else(|_| value.to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        value.to_string()
    }
}

/// A fetched page: rows oldest-first for display plus the older-page cursor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Page {
    pub rows: Vec<Value>,
    /// `before_seq` for the next older page; `None` only once a probe returned no rows.
    pub older: Option<i64>,
}

/// `newest_first` was fetched with `limit + 1`. A short page is NOT proof of the start:
/// the server drops rows whose stored JSON fails to parse after applying its SQL LIMIT, so
/// older valid rows may still exist. Keep paging from the oldest returned seq and declare
/// the start of stored history only when a page comes back empty.
pub(crate) fn split_page(mut newest_first: Vec<Value>, limit: usize) -> Page {
    newest_first.truncate(limit);
    let older = newest_first.last().and_then(seq);
    newest_first.reverse();
    Page {
        rows: newest_first,
        older,
    }
}

pub(crate) fn seq(row: &Value) -> Option<i64> {
    row.get("seq").and_then(Value::as_i64)
}

/// Char-boundary clip; `None` when the text fits.
pub(crate) fn clip(text: &str, max: usize) -> Option<&str> {
    text.char_indices().nth(max).map(|(at, _)| &text[..at])
}

fn pretty(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

/// Display parts: `(kind, label, body)`. Unknown shapes fall back to raw JSON, never dropped.
pub(crate) fn parts(content: &Value) -> Vec<(String, String, String)> {
    let items: Vec<&Value> = match content {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    };
    items
        .into_iter()
        .map(|part| match part {
            Value::String(text) => ("Text".into(), String::new(), text.clone()),
            Value::Object(map) if map.len() == 1 => {
                let (kind, inner) = map.iter().next().expect("one key");
                let field = |key: &str| inner.get(key).and_then(Value::as_str).unwrap_or("");
                let (label, body) = match kind.as_str() {
                    "ToolCall" => (
                        format!("{} · call_id {}", field("fn_name"), field("call_id")),
                        pretty(inner.get("fn_arguments").unwrap_or(&Value::Null)),
                    ),
                    "ToolResponse" => (
                        format!("call_id {}", field("call_id")),
                        pretty(inner.get("content").unwrap_or(&Value::Null)),
                    ),
                    _ => (String::new(), pretty(inner)),
                };
                (kind.clone(), label, body)
            }
            other => ("Raw".into(), String::new(), pretty(other)),
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Nav {
    Latest,
    Before(i64),
}

#[component]
pub fn TranscriptViewer() -> Element {
    let initial = requested().unwrap_or_default();
    let mut agent = use_signal(|| initial.clone());
    let mut draft = use_signal(|| initial);
    let mut page_size = use_signal(|| 50u32);
    // Cursor stack; the last entry is the page shown, earlier entries are newer pages.
    let mut stack = use_signal(|| vec![Nav::Latest]);
    let mut expanded = use_signal(HashSet::<(i64, usize)>::new);
    let mut jump = use_signal(String::new);

    let agents = use_resource(|| async { fetch_graph(true).await.map(|graph| graph.nodes) });
    let page = use_resource(move || async move {
        let agent = agent();
        let limit = page_size();
        let cursor = *stack.read().last().unwrap_or(&Nav::Latest);
        if agent.is_empty() {
            return Ok(None);
        }
        let before = match cursor {
            Nav::Latest => None,
            Nav::Before(seq) => Some(seq),
        };
        fetch_stored_history_page(&agent, limit + 1, before)
            .await
            .map(|rows| Some(split_page(rows, limit as usize)))
    });

    let mut open = move |id: String| {
        draft.set(id.clone());
        agent.set(id);
        stack.set(vec![Nav::Latest]);
        expanded.write().clear();
    };

    let picker = match &*agents.read() {
        Some(Ok(nodes)) => {
            let mut nodes: Vec<(String, String)> = nodes
                .iter()
                .map(|n| (n.id.clone(), n.title.clone()))
                .collect();
            nodes.sort_by_key(|n| n.1.to_lowercase());
            rsx! {
                select {
                    class: "dt-select", aria_label: "Agent",
                    onchange: move |evt| open(evt.value()),
                    option { value: "", selected: agent().is_empty(), "Select an agent…" }
                    for (id, title) in nodes {
                        option { key: "{id}", value: "{id}", selected: agent() == id, "{title} — {id}" }
                    }
                }
            }
        }
        Some(Err(err)) => rsx! { span { class: "dt-error", "Agent list unavailable: {err}" } },
        None => rsx! { span { class: "dt-muted", "Loading agents…" } },
    };

    let depth = stack.read().len();
    let body = match &*page.read() {
        None => rsx! { p { class: "dt-muted", "Loading…" } },
        Some(Err(err)) => rsx! { p { class: "dt-error", role: "alert", "{err}" } },
        Some(Ok(None)) => rsx! { p { class: "dt-muted", "Choose an agent or enter its ID." } },
        Some(Ok(Some(page))) => {
            let older = page.older;
            let first = page.rows.first().and_then(seq);
            let last = page.rows.last().and_then(seq);
            let range = match (first, last) {
                (Some(a), Some(b)) => format!("seq {a}–{b} · {} rows", page.rows.len()),
                _ if depth > 1 => "No older stored rows".to_string(),
                _ => "No stored rows".to_string(),
            };
            let start = if older.is_none() && depth > 1 {
                " · start of stored history"
            } else {
                ""
            };
            let latest = if depth == 1 { " · latest" } else { "" };
            let pager = rsx! {
                div { class: "dt-pager",
                    button {
                        r#type: "button", disabled: older.is_none(),
                        onclick: move |_| if let Some(seq) = older {
                            stack.write().push(Nav::Before(seq));
                        },
                        "← Older"
                    }
                    button {
                        r#type: "button", disabled: depth == 1,
                        onclick: move |_| { stack.write().pop(); },
                        "Newer →"
                    }
                    button {
                        r#type: "button", disabled: depth == 1,
                        onclick: move |_| stack.set(vec![Nav::Latest]),
                        "Latest"
                    }
                    span { class: "dt-range", "data-testid": "dt-range", "{range}{start}{latest}" }
                }
            };
            rsx! {
                {pager.clone()}
                ol { class: "dt-rows",
                    for row in page.rows.iter().cloned() {
                        Row { key: "{seq(&row).unwrap_or_default()}", row, expanded }
                    }
                }
                {pager}
            }
        }
    };

    rsx! {
        document::Title { "Saturn · stored transcript (debug)" }
        document::Stylesheet { href: asset!("/assets/debug-transcript.css") }
        main { class: "dt-root",
            header { class: "dt-head",
                h1 { "Stored transcript" }
                p { class: "dt-muted",
                    "Read-only rows from the database history, newest page first. Nothing here is re-run or sent to a model."
                }
                div { class: "dt-controls",
                    {picker}
                    form {
                        class: "dt-inline",
                        onsubmit: move |evt| { evt.prevent_default(); open(draft().trim().to_string()); },
                        input {
                            class: "dt-input", aria_label: "Agent ID", placeholder: "agent id",
                            value: "{draft}", oninput: move |evt| draft.set(evt.value()),
                        }
                        button { r#type: "submit", "Load" }
                    }
                    label { class: "dt-inline",
                        "Page size "
                        select {
                            aria_label: "Page size",
                            onchange: move |evt| {
                                if let Ok(size) = evt.value().parse() {
                                    page_size.set(size);
                                    stack.set(vec![Nav::Latest]);
                                }
                            },
                            for size in PAGE_SIZES {
                                option { key: "{size}", value: "{size}", selected: page_size() == size, "{size}" }
                            }
                        }
                    }
                    form {
                        class: "dt-inline",
                        onsubmit: move |evt| {
                            evt.prevent_default();
                            if let Ok(seq) = jump().trim().parse::<i64>() {
                                if seq > 0 {
                                    // Page ending at `seq` (inclusive).
                                    stack.write().push(Nav::Before(seq.saturating_add(1)));
                                }
                            }
                        },
                        input {
                            class: "dt-input dt-narrow", aria_label: "Jump to seq", placeholder: "seq",
                            value: "{jump}", oninput: move |evt| jump.set(evt.value()),
                        }
                        button { r#type: "submit", "Jump" }
                    }
                }
            }
            section { class: "dt-body", aria_label: "Transcript rows", {body} }
        }
    }
}

#[component]
fn Row(row: Value, expanded: Signal<HashSet<(i64, usize)>>) -> Element {
    let seq_value = seq(&row).unwrap_or_default();
    let text = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let role = text("role");
    let origin = text("origin");
    let from = text("from");
    let msg_type = text("msg_type");
    let message_id = text("message_id");
    let created = row
        .get("created_at")
        .map(Value::to_string)
        .unwrap_or_default();
    let compaction = origin == "compaction";
    let parts = parts(row.get("content").unwrap_or(&Value::Null));
    let raw = serde_json::to_string_pretty(&row).unwrap_or_default();
    let class = if compaction {
        "dt-row dt-compaction"
    } else {
        "dt-row"
    };
    rsx! {
        li { class: "{class}", "data-seq": "{seq_value}",
            div { class: "dt-meta",
                strong { "seq {seq_value}" }
                span { class: "dt-role", "{role}" }
                if compaction { span { class: "dt-badge", "COMPACTION BOUNDARY" } }
                if !origin.is_empty() { span { "origin {origin}" } }
                if !from.is_empty() { span { "from {from}" } }
                if !msg_type.is_empty() { span { "type {msg_type}" } }
                if !message_id.is_empty() { span { "message {message_id}" } }
                span { "created_at {created}" }
            }
            for (index, (kind, label, content)) in parts.into_iter().enumerate() {
                div { key: "{index}", class: "dt-part", "data-kind": "{kind}",
                    div { class: "dt-part-head", "{kind}" if !label.is_empty() { " · {label}" } }
                    Clipped { text: content, id: (seq_value, index), expanded }
                }
            }
            details { class: "dt-raw",
                summary { "Raw stored JSON" }
                Clipped { text: raw, id: (seq_value, RAW), expanded }
            }
        }
    }
}

#[component]
fn Clipped(text: String, id: (i64, usize), expanded: Signal<HashSet<(i64, usize)>>) -> Element {
    let open = expanded.read().contains(&id);
    let total = text.chars().count();
    let shown = if open { None } else { clip(&text, CLIP_CHARS) };
    rsx! {
        pre { class: "dt-pre", {shown.unwrap_or(&text).to_string()} }
        if shown.is_some() {
            button {
                r#type: "button", class: "dt-more",
                onclick: move |_| { expanded.write().insert(id); },
                "Show all {total} chars"
            }
        } else if open {
            button {
                r#type: "button", class: "dt-more",
                onclick: move |_| { expanded.write().remove(&id); },
                "Collapse"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_explicit_param_selects_the_viewer() {
        assert_eq!(requested_from(""), None);
        assert_eq!(requested_from("?ui-gallery=1"), None);
        assert_eq!(requested_from("?debug-transcriptx=a"), None);
        assert_eq!(requested_from("?debug-transcript"), Some(String::new()));
        assert_eq!(
            requested_from("?x=1&debug-transcript=abc"),
            Some("abc".into())
        );
    }

    #[test]
    fn page_boundaries_use_the_extra_row_as_older_proof() {
        let rows = |seqs: &[i64]| seqs.iter().map(|s| json!({"seq": s})).collect::<Vec<_>>();
        // limit 3, server returned 4 newest-first: older page exists before seq 8.
        let page = split_page(rows(&[10, 9, 8, 7]), 3);
        assert_eq!(page.rows, rows(&[8, 9, 10]));
        assert_eq!(page.older, Some(8));
        // Short page (e.g. server skipped an unparseable row inside the probe window) is not
        // proof of the start: older rows before seq 1.. stay reachable.
        let page = split_page(rows(&[3, 2, 1]), 3);
        assert_eq!(page.rows, rows(&[1, 2, 3]));
        assert_eq!(page.older, Some(1));
        let page = split_page(rows(&[9, 5]), 3);
        assert_eq!(page.older, Some(5));
        // Only an empty probe ends paging.
        assert_eq!(
            split_page(Vec::new(), 3),
            Page {
                rows: Vec::new(),
                older: None
            }
        );
    }

    #[test]
    fn clipping_is_char_safe_and_only_when_needed() {
        assert_eq!(clip("abc", 3), None);
        assert_eq!(clip("ééé", 2), Some("éé"));
    }

    #[test]
    fn every_stored_part_shape_is_shown_never_dropped() {
        let content = json!([
            {"Text": "hi"},
            {"ToolCall": {"call_id": "c1", "fn_name": "bash", "fn_arguments": {"command": "ls"}}},
            {"ToolResponse": {"call_id": "c1", "content": "out"}},
            {"ReasoningContent": "why"},
            {"a": 1, "b": 2},
            "bare"
        ]);
        let got = parts(&content);
        assert_eq!(got.len(), 6);
        assert_eq!(got[1].0, "ToolCall");
        assert_eq!(got[1].1, "bash · call_id c1");
        assert!(got[1].2.contains("\"command\": \"ls\""));
        assert_eq!(
            got[2],
            ("ToolResponse".into(), "call_id c1".into(), "out".into())
        );
        assert_eq!(got[3].0, "ReasoningContent");
        assert_eq!(got[4].0, "Raw");
        assert_eq!(got[5], ("Text".into(), String::new(), "bare".into()));
        assert_eq!(parts(&json!("plain")).len(), 1);
    }
}
