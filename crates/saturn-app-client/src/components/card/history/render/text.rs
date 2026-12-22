use dioxus::prelude::*;
use serde_json::Value;

use crate::components::card::history::items::{
    get_text, get_tool_call, get_tool_response, strip_envelope,
};
use crate::helpers::format::truncate_text;
use crate::models::PendingAttachment;
use crate::net::api;
use saturn_app_client::ui::file_markers::{parse_file_markers, FileMarkerToken};
use saturn_app_client::ui::markdown::render_markdown;

/// Render text, replacing `[File: filename (mime/type)]` placeholders with inline
/// images or file chips. Each segment between markers is its own markdown block.
pub(in crate::components::card::history) fn render_text_with_files(
    text: &str,
    message_seq: Option<i64>,
) -> Element {
    let text = strip_envelope(text);
    if let Some((filename, body)) = parse_inline_file(text) {
        return rsx! { InlineFileBlock { filename, body } };
    }
    if text.is_empty() {
        return rsx! {};
    }
    if !text.contains("[File: ") {
        return render_markdown(text);
    }

    let mut parts: Vec<Element> = Vec::new();
    for token in parse_file_markers(text) {
        match token {
            FileMarkerToken::Text("") => {}
            FileMarkerToken::Text(seg) => parts.push(render_markdown(seg)),
            FileMarkerToken::File { filename, mime } => parts.push(rsx! {
                FilePlaceholder { filename, mime_type: mime, message_seq }
            }),
        }
    }
    rsx! {
        div { class: "break-words",
            for part in parts { {part} }
        }
    }
}

/// Optimistic-send bubble text: markdown from the first frame so the
/// finalized-row swap doesn't reflow plain text into formatted text.
/// `[attachment:N]` markers render as the same file chip/image the finalized
/// row will show (N maps to `attachments[N-1]`); unmatched markers stay
/// literal spans (markdown would drop them as undefined link refs).
pub(in crate::components::card::history) fn render_pending_text(
    text: &str,
    attachments: &[PendingAttachment],
) -> Element {
    if !text.contains("[attachment:") {
        return render_markdown(text);
    }
    let mut parts: Vec<Element> = Vec::new();
    for (is_marker, seg) in split_attachment_markers(text) {
        match is_marker
            .then(|| marker_attachment(&seg, attachments))
            .flatten()
        {
            Some(att) => parts.push(rsx! {
                FilePlaceholder {
                    filename: att.filename.clone(),
                    mime_type: att.mime.clone(),
                    message_seq: None,
                }
            }),
            None if is_marker => {
                parts.push(rsx! { span { class: "whitespace-pre-wrap", "{seg}" } })
            }
            None => parts.push(render_markdown(&seg)),
        }
    }
    rsx! {
        div { class: "break-words",
            for part in parts { {part} }
        }
    }
}

/// Parses a runtime-inlined text attachment part
/// (`--- File: name ---\nbody\n--- End file ---`) into (filename, body).
/// Exact-frame only: the runtime emits it as a standalone Text part.
pub(in crate::components::card::history) fn parse_inline_file(
    text: &str,
) -> Option<(String, String)> {
    let t = text.trim_start_matches('\n');
    let rest = t.strip_prefix("--- File: ")?;
    let (name, body) = rest.split_once(" ---\n")?;
    let body = body.strip_suffix("\n--- End file ---")?;
    Some((name.to_string(), body.to_string()))
}

/// Extension badge + name shared by the file chip and inline-file summary.
fn file_chip_label(filename: &str) -> Element {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();
    rsx! {
        span {
            class: "text-xs text-gray-400 font-mono bg-gray-600 px-1.5 py-0.5 rounded flex-shrink-0",
            "{ext}"
        }
        span { class: "text-xs text-gray-300 truncate", "{filename}" }
    }
}

/// Collapsed disclosure for an inlined text attachment: file-chip summary
/// (matching `FilePlaceholder`'s chip) with the body expandable below.
#[component]
fn InlineFileBlock(filename: String, body: String) -> Element {
    rsx! {
        details { class: "mb-1 max-w-full",
            // Synthetic-only, but the enclosing chip onclick is synthetic too —
            // without this, toggling or body clicks collapse AgentMessageChip.
            onclick: move |evt| evt.stop_propagation(),
            summary {
                class: "inline-flex items-center gap-2 p-2 bg-gray-700 rounded border border-gray-600 max-w-full hover:bg-gray-600 transition-colors cursor-pointer select-none list-none",
                {file_chip_label(&filename)}
            }
            pre {
                class: "mt-1 pl-2 border-l-2 border-gray-700 text-[11px] text-gray-400 whitespace-pre-wrap break-words",
                "{body}"
            }
        }
    }
}

/// Resolves a `[attachment:N]` marker segment to its 1-indexed attachment.
fn marker_attachment<'a>(
    seg: &str,
    attachments: &'a [PendingAttachment],
) -> Option<&'a PendingAttachment> {
    let digits = seg.strip_prefix("[attachment:")?.strip_suffix(']')?;
    let n: usize = digits.parse().ok()?;
    attachments.get(n.checked_sub(1)?)
}

/// Splits out `[attachment:N]` markers (N ≥ 1, as `resolve_markers` emits)
/// so markdown can't drop them as undefined link references. Returns
/// (is_marker, segment) pairs covering the input; empty segments omitted.
fn split_attachment_markers(text: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut seg_start = 0;
    let mut search = 0;
    while let Some(rel) = text[search..].find("[attachment:") {
        let m_start = search + rel;
        let after = &text[m_start + 12..];
        let Some(dlen) = after.find(']') else { break };
        if after[..dlen].parse::<usize>().is_ok_and(|n| n > 0) {
            let m_end = m_start + 12 + dlen + 1;
            if m_start > seg_start {
                out.push((false, text[seg_start..m_start].to_string()));
            }
            out.push((true, text[m_start..m_end].to_string()));
            seg_start = m_end;
            search = m_end;
        } else {
            search = m_start + 12;
        }
    }
    if seg_start < text.len() {
        out.push((false, text[seg_start..].to_string()));
    }
    out
}

fn message_scoped_file_url(filename: &str, message_seq: Option<i64>) -> String {
    let url = format!("{}/files/{filename}", api::BASE_URL);
    message_seq.map_or(url.clone(), |seq| format!("{url}?v={seq}"))
}

/// `[File: name (mime)]` placeholder as inline image or `<a download>` chip.
/// Images open a lightbox on click; the wrapping `<a href>` preserves
/// middle/modified-click open-in-tab and right-click save.
#[component]
fn FilePlaceholder(filename: String, mime_type: String, message_seq: Option<i64>) -> Element {
    let mut lightbox = use_context::<Signal<crate::models::LightboxState>>();
    if let Some(preview) = saturn_app_client::ui::text_attachment(&filename, message_seq) {
        return preview;
    }
    let url = message_scoped_file_url(&filename, message_seq);
    let url_for_click = url.clone();
    rsx! {
        div {
            class: "mb-1 max-w-full",
            if mime_type.starts_with("image/") {
                a {
                    href: "{url}",
                    class: "inline-block max-w-full",
                    onclick: move |evt| {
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
                    {file_chip_label(&filename)}
                }
            }
        }
    }
}

pub(in crate::components::card::history) fn render_content(
    value: &Value,
    message_seq: Option<i64>,
) -> Element {
    match value {
        Value::String(s) => render_text_with_files(s, message_seq),
        Value::Object(_) => render_object_part(value, false, message_seq),
        Value::Array(arr) => rsx! {
            for item in arr.iter() {
                {render_array_item(item, message_seq)}
            }
        },
        Value::Null => rsx! {
            p { class: "text-gray-500 italic", "(empty)" }
        },
        _ => rsx! {
            p { class: "whitespace-pre-wrap", "{value}" }
        },
    }
}

fn render_array_item(item: &Value, message_seq: Option<i64>) -> Element {
    match item {
        Value::Object(_) => render_object_part(item, true, message_seq),
        Value::String(s) => {
            rsx! { div { class: "mb-1", {render_text_with_files(s, message_seq)} } }
        }
        _ => render_content(item, message_seq),
    }
}

fn is_opaque_protocol_part(item: &Value) -> bool {
    item.get("ThoughtSignature").is_some()
        || matches!(
            item.get("Custom")
                .and_then(|custom| custom.get("data"))
                .and_then(|data| data.get("type"))
                .and_then(Value::as_str),
            Some("redacted_thinking" | "saturn_reasoning_provenance")
        )
}

/// Object-part dispatch: text / tool call / tool response / JSON fallback.
/// `in_array` adds per-item margin and skips `ReasoningContent` — reasoning
/// is shown by the "Thinking" disclosure; rendering here would dump raw JSON.
fn render_object_part(item: &Value, in_array: bool, message_seq: Option<i64>) -> Element {
    if is_opaque_protocol_part(item) || (in_array && item.get("ReasoningContent").is_some()) {
        return rsx! {};
    }
    if let Some(text) = get_text(item) {
        if in_array {
            return rsx! { div { class: "mb-1", {render_text_with_files(text, message_seq)} } };
        }
        return render_text_with_files(text, message_seq);
    }
    if get_tool_call(item).is_some() {
        return render_tool_call_args(item);
    }
    let margin = if in_array { " mb-1" } else { "" };
    if get_tool_response(item).is_some() {
        let txt = extract_tool_result_text(item);
        return rsx! { pre { class: "text-gray-400 text-xs whitespace-pre-wrap{margin}", "{txt}" } };
    }
    let json_str = serde_json::to_string_pretty(item).unwrap_or_default();
    rsx! {
        pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap{margin}", "{json_str}" }
    }
}

/// Extract a plain-text preview from content for chips/dividers.
pub(in crate::components::card::history) fn extract_text_preview(
    content: &Value,
    max_len: usize,
) -> String {
    let preview = match content {
        Value::Array(arr) => arr
            .iter()
            .find_map(get_text)
            .map(|t| truncate_text(t, max_len)),
        _ => get_text(content).map(|t| truncate_text(strip_envelope(t), max_len)),
    };
    preview.unwrap_or_default()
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

/// `Some` when a tool result carries the runtime's `{"error": …}` failure
/// shape, the only failure signal a history entry has. The inner message is
/// `None` unless the error is a non-blank string.
pub(in crate::components::card::history) fn tool_result_error(
    content: &Value,
) -> Option<Option<String>> {
    let result: Value = serde_json::from_str(&extract_tool_result_text(content)).ok()?;
    // `"error": null` (HTTP-integration passthrough) is not a failure.
    let error = result.get("error").filter(|e| !e.is_null())?;
    Some(
        error
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LightboxState;
    use serde_json::json;

    #[test]
    fn extract_text_preview_strips_envelopes_only_outside_arrays() {
        let env = "[t]\nFrom: A\nType: Standard\n\nbody";
        let cases = [
            (json!([{ "Binary": {} }, { "Text": "hi" }]), 40, "hi"),
            (json!([{ "Text": env }]), 40, env),
            (json!(env), 40, "body"),
            (json!({ "Text": env }), 40, "body"),
            (json!([{ "Binary": {} }]), 40, ""),
            (json!(42), 40, ""),
            (json!("abcdef"), 3, "abc..."),
        ];
        for (content, max_len, expected) in cases {
            assert_eq!(
                extract_text_preview(&content, max_len),
                expected,
                "{content}"
            );
        }
    }

    #[test]
    fn parse_inline_file_accepts_only_exact_runtime_frames() {
        let cases = [
            (
                "\n--- File: notes.md ---\n# hi\nbody\n--- End file ---",
                Some(("notes.md", "# hi\nbody")),
            ),
            (
                "\n--- File: empty.txt ---\n\n--- End file ---",
                Some(("empty.txt", "")),
            ),
            (
                "--- File: a.txt ---\nx\n--- End file ---\ny\n--- End file ---",
                Some(("a.txt", "x\n--- End file ---\ny")),
            ),
            ("just some text", None),
            ("--- File: a.txt ---\nno end", None),
        ];
        for (text, expected) in cases {
            let expected = expected.map(|(n, b)| (n.to_string(), b.to_string()));
            assert_eq!(parse_inline_file(text), expected, "{text:?}");
        }
    }

    #[test]
    fn marker_n_maps_to_one_indexed_attachment() {
        let atts = [
            PendingAttachment {
                filename: "aa.png".into(),
                mime: "image/png".into(),
            },
            PendingAttachment {
                filename: "bb.txt".into(),
                mime: "text/plain".into(),
            },
        ];
        assert_eq!(
            marker_attachment("[attachment:2]", &atts).map(|a| a.filename.as_str()),
            Some("bb.txt")
        );
        for (seg, atts) in [
            ("[attachment:3]", &atts[..]),
            ("[attachment:1]", &[][..]),
            ("junk", &atts[..]),
            ("[attachment:0]", &atts[..]),
        ] {
            assert!(marker_attachment(seg, atts).is_none(), "{seg}");
        }
    }

    #[test]
    fn split_attachment_markers_keeps_only_valid_markers() {
        let t = |s: &str| (false, s.to_string());
        let m = |s: &str| (true, s.to_string());
        let cases = [
            ("**bold** text", vec![t("**bold** text")]),
            (
                "see [attachment:1] please",
                vec![t("see "), m("[attachment:1]"), t(" please")],
            ),
            ("[attachment:2]", vec![m("[attachment:2]")]),
            (
                "[attachment:x] and [attachment:0]",
                vec![t("[attachment:x] and [attachment:0]")],
            ),
            ("tail [attachment:3", vec![t("tail [attachment:3")]),
            (
                "[attachment:x] then [attachment:1]",
                vec![t("[attachment:x] then "), m("[attachment:1]")],
            ),
            (
                "é → [attachment:1] ✓",
                vec![t("é → "), m("[attachment:1]"), t(" ✓")],
            ),
            (
                "[attachment:1] [attachment:2]",
                vec![m("[attachment:1]"), t(" "), m("[attachment:2]")],
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(split_attachment_markers(text), expected, "{text}");
        }
    }

    #[component]
    fn Content(content: Value, seq: Option<i64>) -> Element {
        use_context_provider(|| Signal::new(LightboxState::default()));
        render_content(&content, seq)
    }

    fn render(content: Value, seq: Option<i64>) -> String {
        let mut dom = VirtualDom::new_with_props(Content, ContentProps { content, seq });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn text_preview_download_keeps_canvas_and_message_scope() {
        let content = json!("[File: notes #1.txt (text/plain)]");
        let html = saturn_app_client::canvas::with_prefix("/c/work", || render(content, Some(42)));
        assert!(
            html.contains("/c/work/api/v1/files/notes%20%231.txt?v=42"),
            "{html}"
        );
        assert!(html.contains("aria-expanded=\"false\""));
    }

    #[test]
    fn message_scoped_file_url_distinguishes_reused_history_filenames() {
        let reused = || json!("[File: reused.png (image/png)]");
        let first = render(reused(), Some(41));
        let second = render(reused(), Some(42));
        let first_url = format!("{}/files/reused.png?v=41", api::BASE_URL);
        let second_url = format!("{}/files/reused.png?v=42", api::BASE_URL);

        assert!(first.contains(&first_url), "{first}");
        assert!(second.contains(&second_url), "{second}");
        assert!(!first.contains(&second_url), "{first}");
        assert!(!second.contains(&first_url), "{second}");
        assert_eq!(
            message_scoped_file_url("unique.png", None),
            format!("{}/files/unique.png", api::BASE_URL)
        );

        // Content-addressed (hex) names are versioned too, not exempted.
        let hashed = "0123456789abcdef.png";
        for (seq, query) in [(Some(41), "?v=41"), (Some(42), "?v=42"), (None, "")] {
            assert_eq!(
                message_scoped_file_url(hashed, seq),
                format!("{}/files/{hashed}{query}", api::BASE_URL)
            );
        }
    }

    #[test]
    fn tool_result_error_reads_only_the_error_shape() {
        let resp =
            |content: &str| json!([{"ToolResponse": {"call_id": "toolu_1", "content": content}}]);
        let terminated = Some(Some("Agent 'X' is terminated".to_string()));
        let cases = [
            (resp(r#"{"error":"Agent 'X' is terminated"}"#), terminated),
            (resp(r#"{"status":"queued"}"#), None),
            (resp(r#"{"data":"ok","error":null}"#), None),
            (resp("plain text result"), None),
            (json!([]), None),
            // Non-string / blank errors fail but fall back to the raw preview.
            (resp(r#"{"error":{"code":500}}"#), Some(None)),
            (resp(r#"{"error":""}"#), Some(None)),
            (resp(r#"{"error":"   "}"#), Some(None)),
        ];
        for (content, expected) in cases {
            assert_eq!(tool_result_error(&content), expected, "{content}");
        }
    }

    #[test]
    fn opaque_protocol_state_is_hidden_in_single_and_multipart_history() {
        let render = |content| render(content, None);
        let parts = [
            json!({"ThoughtSignature":"signature-sentinel"}),
            json!({"Custom":{"data":{"type":"redacted_thinking","data":"redacted-sentinel"}}}),
            json!({"Custom":{"data":{"type":"saturn_reasoning_provenance","protocol":"provenance-sentinel"}}}),
        ];
        for part in parts {
            for content in [part.clone(), json!([{"Text":"visible answer"},part])] {
                let html = render(content);
                for hidden in [
                    "signature-sentinel",
                    "redacted-sentinel",
                    "provenance-sentinel",
                ] {
                    assert!(!html.contains(hidden), "{html}");
                }
            }
        }
        let html = render(json!([
            {"Text":"visible answer"},
            {"Custom":{"data":{"type":"unrelated","data":"custom-visible"}}},
        ]));
        assert!(html.contains("visible answer"), "{html}");
        assert!(html.contains("custom-visible"), "{html}");
        assert!(
            render(json!({"ReasoningContent":"visible reasoning"})).contains("visible reasoning")
        );
    }
}
