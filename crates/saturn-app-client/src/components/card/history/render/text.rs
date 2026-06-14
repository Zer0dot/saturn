use dioxus::prelude::*;
use serde_json::Value;

use crate::components::card::history::items::{
    get_text, get_tool_call, get_tool_response, strip_envelope,
};
use crate::helpers::files::{parse_file_markers, FileMarkerToken};
use crate::helpers::format::truncate_text;
use crate::helpers::markdown::render_markdown;
use crate::net::api;

// ── Content rendering helpers ───────────────────────────────────────────

fn should_render_markdown(role: &str) -> bool {
    matches!(role, "assistant" | "user" | "Assistant" | "User")
}

/// Render a text segment (between `[File:]` markers) as markdown when the
/// role supports it, otherwise as plain pre-wrapped text. Each segment is
/// treated as its own block — attachment markers in the middle of a
/// paragraph will split it visually, which is fine since Saturn virtually
/// always emits markers on their own line.
fn render_segment(text: &str, role: &str) -> Element {
    if should_render_markdown(role) {
        render_markdown(text)
    } else {
        let owned = text.to_string();
        rsx! { span { class: "whitespace-pre-wrap", "{owned}" } }
    }
}

/// Render text, replacing `[File: filename (mime/type)]` placeholders with inline
/// images or file chips. Files are served at `GET /api/v1/files/{filename}`.
pub(in crate::components::card::history) fn render_text_with_files(
    text: &str,
    role: &str,
) -> Element {
    let text = strip_envelope(text);
    if !text.contains("[File: ") {
        if text.is_empty() {
            return rsx! {};
        }
        return if should_render_markdown(role) {
            render_markdown(text)
        } else {
            rsx! { p { class: "whitespace-pre-wrap", "{text}" } }
        };
    }

    let mut parts: Vec<Element> = Vec::new();
    for token in parse_file_markers(text) {
        match token {
            FileMarkerToken::Text(seg) => {
                if !seg.is_empty() {
                    parts.push(render_segment(seg, role));
                }
            }
            FileMarkerToken::File { filename, mime } => {
                parts.push(rsx! {
                    FilePlaceholder {
                        filename,
                        mime_type: mime,
                    }
                });
            }
        }
    }

    rsx! {
        div { class: "break-words",
            for part in parts { {part} }
        }
    }
}

/// Render a `[File: filename (mime/type)]` placeholder as an inline image or
/// file chip. Non-image chips are an `<a download>` for click-to-download.
/// Images open a full-screen lightbox on click; the wrapping `<a href>`
/// preserves middle-click / Cmd-click "open in new tab" and right-click
/// "Save image as".
#[component]
fn FilePlaceholder(filename: String, mime_type: String) -> Element {
    let mut lightbox = use_context::<Signal<crate::models::LightboxState>>();
    let url = format!("{}/files/{filename}", api::BASE_URL);
    let is_image = mime_type.starts_with("image/");

    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();

    let url_for_click = url.clone();
    rsx! {
        div {
            class: "mb-1 max-w-full",
            if is_image {
                a {
                    href: "{url}",
                    class: "inline-block max-w-full",
                    onclick: move |evt| {
                        // Plain left-click → lightbox. Middle-click and modified
                        // clicks fall through to the browser, opening the image
                        // in a new tab via the href. Right-click is unaffected.
                        let m = evt.modifiers();
                        if !m.ctrl() && !m.meta() && !m.shift() && !m.alt() {
                            evt.prevent_default();
                            lightbox.write().url = Some(url_for_click.clone());
                        }
                    },
                    img {
                        src: "{url}",
                        class: "max-w-full max-h-[200px] rounded object-contain cursor-zoom-in",
                        alt: "{filename}",
                    }
                }
            } else {
                a {
                    href: "{url}",
                    download: "{filename}",
                    target: "_blank",
                    class: "inline-flex items-center gap-2 p-2 bg-gray-700 rounded border border-gray-600 max-w-full hover:bg-gray-600 transition-colors no-underline",
                    span {
                        class: "text-xs text-gray-400 font-mono bg-gray-600 px-1.5 py-0.5 rounded flex-shrink-0",
                        "{ext}"
                    }
                    span { class: "text-xs text-gray-300 truncate", "{filename}" }
                }
            }
        }
    }
}

pub(in crate::components::card::history) fn render_content(value: &Value, role: &str) -> Element {
    match value {
        Value::String(s) => render_text_with_files(s, role),
        Value::Object(_) => render_object_part(value, role, false),
        Value::Array(arr) => {
            rsx! {
                for (i, item) in arr.iter().enumerate() {
                    {render_array_item(item, role, i)}
                }
            }
        }
        Value::Null => rsx! {
            p { class: "text-gray-500 italic", "(empty)" }
        },
        _ => {
            let s = value.to_string();
            rsx! {
                p { class: "whitespace-pre-wrap", "{s}" }
            }
        }
    }
}

fn render_array_item(item: &Value, role: &str, _index: usize) -> Element {
    match item {
        Value::Object(_) => render_object_part(item, role, true),
        Value::String(s) => {
            rsx! { div { class: "mb-1", {render_text_with_files(s, role)} } }
        }
        _ => render_content(item, role),
    }
}

/// Shared object-part inspection for `render_content` and `render_array_item`:
/// text → files-aware text, tool call → args, tool response → result text,
/// otherwise pretty-printed JSON. `in_array` adds the per-item bottom margin
/// and skips `ReasoningContent` parts — reasoning is surfaced by the
/// collapsible "Thinking" disclosure in `ChatBubbleAssistant`, so rendering
/// it here would also dump it as raw JSON.
fn render_object_part(item: &Value, role: &str, in_array: bool) -> Element {
    if in_array && item.get("ReasoningContent").is_some() {
        return rsx! {};
    }
    if let Some(text) = get_text(item) {
        if in_array {
            return rsx! { div { class: "mb-1", {render_text_with_files(text, role)} } };
        }
        return render_text_with_files(text, role);
    }
    if get_tool_call(item).is_some() {
        return render_tool_call_args(item);
    }
    if get_tool_response(item).is_some() {
        let txt = extract_tool_result_text(item);
        let pre_class = if in_array {
            "text-gray-400 text-xs whitespace-pre-wrap mb-1"
        } else {
            "text-gray-400 text-xs whitespace-pre-wrap"
        };
        return rsx! { pre { class: pre_class, "{txt}" } };
    }
    // Fallback: render as JSON
    let json_str = serde_json::to_string_pretty(item).unwrap_or_default();
    let pre_class = if in_array {
        "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap mb-1"
    } else {
        "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap"
    };
    rsx! {
        pre { class: pre_class, "{json_str}" }
    }
}

/// Extract a plain-text preview from content for chips/dividers.
pub(in crate::components::card::history) fn extract_text_preview(
    content: &Value,
    max_len: usize,
) -> String {
    let raw = match content {
        Value::Array(arr) => {
            for item in arr {
                if let Some(text) = get_text(item) {
                    return truncate_text(text, max_len).to_string();
                }
            }
            return String::new();
        }
        _ => match get_text(content) {
            Some(s) => s.to_string(),
            None => return String::new(),
        },
    };
    let stripped = strip_envelope(&raw);
    truncate_text(stripped, max_len).to_string()
}

/// Render tool call arguments as a compact key/value display.
pub(in crate::components::card::history) fn render_tool_call_args(content: &Value) -> Element {
    let args_str = get_tool_call(content)
        .and_then(|tc| tc.get("fn_arguments").or(tc.get("arguments")))
        .filter(|v| !v.is_null())
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .unwrap_or_default();
    if args_str.is_empty() {
        return rsx! {};
    }
    rsx! {
        pre {
            class: "whitespace-pre-wrap break-words max-h-32 overflow-y-auto text-gray-400 text-[11px]",
            "{args_str}"
        }
    }
}

/// Extract the text content of a tool result for display.
pub(in crate::components::card::history) fn extract_tool_result_text(content: &Value) -> String {
    get_tool_response(content)
        .and_then(|tr| tr.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
