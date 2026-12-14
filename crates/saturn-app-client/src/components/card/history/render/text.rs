use dioxus::prelude::*;
use serde_json::Value;

use crate::components::card::history::items::{
    get_text, get_tool_call, get_tool_response, strip_envelope,
};
use crate::helpers::files::{parse_file_markers, FileMarkerToken};
use crate::helpers::format::truncate_text;
use crate::helpers::markdown::render_markdown;
use crate::models::PendingAttachment;
use crate::net::api;

fn should_render_markdown(role: &str) -> bool {
    matches!(role, "assistant" | "user" | "Assistant" | "User")
}

/// Render a segment between `[File:]` markers as markdown (role-gated) or
/// pre-wrapped text. Each segment is its own block — a mid-paragraph marker
/// splits it visually, acceptable since markers land on their own line.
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
    message_seq: Option<i64>,
) -> Element {
    let text = strip_envelope(text);
    if let Some((filename, body)) = parse_inline_file(text) {
        return rsx! { InlineFileBlock { filename, body } };
    }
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
                        message_seq,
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

/// Collapsed disclosure for an inlined text attachment: file-chip summary
/// (matching `FilePlaceholder`'s chip) with the body expandable below.
#[component]
fn InlineFileBlock(filename: String, body: String) -> Element {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();
    rsx! {
        details { class: "mb-1 max-w-full",
            // Synthetic-only, but the enclosing chip onclick is synthetic too —
            // without this, toggling or body clicks collapse AgentMessageChip.
            onclick: move |evt| evt.stop_propagation(),
            summary {
                class: "inline-flex items-center gap-2 p-2 bg-gray-700 rounded border border-gray-600 max-w-full hover:bg-gray-600 transition-colors cursor-pointer select-none list-none",
                span {
                    class: "text-xs text-gray-400 font-mono bg-gray-600 px-1.5 py-0.5 rounded flex-shrink-0",
                    "{ext}"
                }
                span { class: "text-xs text-gray-300 truncate", "{filename}" }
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

#[cfg(test)]
mod parse_inline_file_tests {
    use super::parse_inline_file;

    #[test]
    fn runtime_frame_parses_to_name_and_body() {
        assert_eq!(
            parse_inline_file("\n--- File: notes.md ---\n# hi\nbody\n--- End file ---"),
            Some(("notes.md".to_string(), "# hi\nbody".to_string()))
        );
    }

    #[test]
    fn empty_contents_frame_parses_to_empty_body() {
        assert_eq!(
            parse_inline_file("\n--- File: empty.txt ---\n\n--- End file ---"),
            Some(("empty.txt".to_string(), String::new()))
        );
    }

    #[test]
    fn interior_end_token_stays_in_body() {
        assert_eq!(
            parse_inline_file("--- File: a.txt ---\nx\n--- End file ---\ny\n--- End file ---"),
            Some(("a.txt".to_string(), "x\n--- End file ---\ny".to_string()))
        );
    }

    #[test]
    fn plain_text_and_unterminated_frames_are_not_inline_files() {
        assert_eq!(parse_inline_file("just some text"), None);
        assert_eq!(parse_inline_file("--- File: a.txt ---\nno end"), None);
    }
}

#[cfg(test)]
mod marker_attachment_tests {
    use super::marker_attachment;
    use crate::models::PendingAttachment;

    fn atts() -> Vec<PendingAttachment> {
        vec![
            PendingAttachment {
                filename: "aa.png".into(),
                mime: "image/png".into(),
            },
            PendingAttachment {
                filename: "bb.txt".into(),
                mime: "text/plain".into(),
            },
        ]
    }

    #[test]
    fn marker_n_maps_to_one_indexed_attachment() {
        assert_eq!(
            marker_attachment("[attachment:2]", &atts()).map(|a| a.filename.as_str()),
            Some("bb.txt")
        );
    }

    #[test]
    fn out_of_range_marker_resolves_to_none() {
        assert!(marker_attachment("[attachment:3]", &atts()).is_none());
        assert!(marker_attachment("[attachment:1]", &[]).is_none());
    }

    #[test]
    fn malformed_segments_resolve_to_none_without_panicking() {
        assert!(marker_attachment("junk", &atts()).is_none());
        assert!(marker_attachment("[attachment:0]", &atts()).is_none());
    }
}

#[cfg(test)]
mod split_attachment_marker_tests {
    use super::split_attachment_markers;

    fn split(text: &str) -> Vec<(bool, String)> {
        split_attachment_markers(text)
    }

    #[test]
    fn plain_text_is_a_single_text_segment() {
        assert_eq!(
            split("**bold** text"),
            vec![(false, "**bold** text".into())]
        );
    }

    #[test]
    fn marker_between_text_yields_three_segments() {
        assert_eq!(
            split("see [attachment:1] please"),
            vec![
                (false, "see ".into()),
                (true, "[attachment:1]".into()),
                (false, " please".into()),
            ]
        );
    }

    #[test]
    fn marker_only_payload_yields_one_marker_segment() {
        assert_eq!(
            split("[attachment:2]"),
            vec![(true, "[attachment:2]".into())]
        );
    }

    #[test]
    fn non_numeric_and_zero_brackets_stay_text() {
        assert_eq!(
            split("[attachment:x] and [attachment:0]"),
            vec![(false, "[attachment:x] and [attachment:0]".into())]
        );
    }

    #[test]
    fn unterminated_marker_stays_text() {
        assert_eq!(
            split("tail [attachment:3"),
            vec![(false, "tail [attachment:3".into())]
        );
    }

    #[test]
    fn dud_marker_prefix_then_real_marker_recovers() {
        assert_eq!(
            split("[attachment:x] then [attachment:1]"),
            vec![
                (false, "[attachment:x] then ".into()),
                (true, "[attachment:1]".into()),
            ]
        );
    }

    #[test]
    fn multibyte_text_around_markers_splits_on_char_boundaries() {
        assert_eq!(
            split("é → [attachment:1] ✓"),
            vec![
                (false, "é → ".into()),
                (true, "[attachment:1]".into()),
                (false, " ✓".into()),
            ]
        );
    }

    #[test]
    fn adjacent_markers_split_cleanly() {
        assert_eq!(
            split("[attachment:1] [attachment:2]"),
            vec![
                (true, "[attachment:1]".into()),
                (false, " ".into()),
                (true, "[attachment:2]".into()),
            ]
        );
    }
}

fn message_scoped_file_url(filename: &str, message_seq: Option<i64>) -> String {
    let url = format!("{}/files/{filename}", api::BASE_URL);
    message_seq.map_or(url.clone(), |seq| format!("{url}?v={seq}"))
}

#[cfg(test)]
mod message_scoped_file_url_tests {
    use super::*;
    use crate::models::{HistoryEntry, LightboxState};
    use serde_json::json;

    #[component]
    fn HistoryAttachment(entry: HistoryEntry) -> Element {
        use_context_provider(|| Signal::new(LightboxState::default()));
        render_content(&entry.content, "User", entry.seq)
    }

    fn history_entry(seq: Option<i64>) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!("[File: reused.png (image/png)]"),
            created_at: 0.0,
            seq,
            from: None,
        }
    }

    fn render_history_attachment(entry: HistoryEntry) -> String {
        let mut dom =
            VirtualDom::new_with_props(HistoryAttachment, HistoryAttachmentProps { entry });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn text_preview_download_keeps_canvas_and_message_scope() {
        let mut entry = history_entry(Some(42));
        entry.content = json!("[File: notes #1.txt (text/plain)]");
        let html =
            saturn_app_client::canvas::with_prefix("/c/work", || render_history_attachment(entry));
        assert!(
            html.contains("/c/work/api/v1/files/notes%20%231.txt?v=42"),
            "{html}"
        );
        assert!(html.contains("aria-expanded=\"false\""));
    }

    #[test]
    fn message_scoped_file_url_distinguishes_reused_history_filenames() {
        let first = render_history_attachment(history_entry(Some(41)));
        let second = render_history_attachment(history_entry(Some(42)));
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
    }

    #[test]
    fn message_scoped_file_url_versions_content_addressed_filenames() {
        let filename = "0123456789abcdef.png";

        assert_eq!(
            message_scoped_file_url(filename, Some(41)),
            format!("{}/files/{filename}?v=41", api::BASE_URL)
        );
        assert_eq!(
            message_scoped_file_url(filename, Some(42)),
            format!("{}/files/{filename}?v=42", api::BASE_URL)
        );
        assert_eq!(
            message_scoped_file_url(filename, None),
            format!("{}/files/{filename}", api::BASE_URL)
        );
    }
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
                        // Left-click opens lightbox; modified/middle clicks use href.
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

pub(in crate::components::card::history) fn render_content(
    value: &Value,
    role: &str,
    message_seq: Option<i64>,
) -> Element {
    match value {
        Value::String(s) => render_text_with_files(s, role, message_seq),
        Value::Object(_) => render_object_part(value, role, false, message_seq),
        Value::Array(arr) => {
            rsx! {
                for (i, item) in arr.iter().enumerate() {
                    {render_array_item(item, role, i, message_seq)}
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

fn render_array_item(item: &Value, role: &str, _index: usize, message_seq: Option<i64>) -> Element {
    match item {
        Value::Object(_) => render_object_part(item, role, true, message_seq),
        Value::String(s) => {
            rsx! { div { class: "mb-1", {render_text_with_files(s, role, message_seq)} } }
        }
        _ => render_content(item, role, message_seq),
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
fn render_object_part(
    item: &Value,
    role: &str,
    in_array: bool,
    message_seq: Option<i64>,
) -> Element {
    if is_opaque_protocol_part(item) || (in_array && item.get("ReasoningContent").is_some()) {
        return rsx! {};
    }
    if let Some(text) = get_text(item) {
        if in_array {
            return rsx! { div { class: "mb-1", {render_text_with_files(text, role, message_seq)} } };
        }
        return render_text_with_files(text, role, message_seq);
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

/// True when a tool result carries the runtime's `{"error": …}` failure
/// shape — the only failure signal a history entry has.
pub(in crate::components::card::history) fn tool_result_is_error(content: &Value) -> bool {
    serde_json::from_str::<Value>(&extract_tool_result_text(content))
        .ok()
        // `"error": null` (HTTP-integration passthrough) is not a failure.
        .is_some_and(|v| v.get("error").is_some_and(|e| !e.is_null()))
}

/// The `error` string from a failed tool result, for previews that shouldn't
/// show the raw JSON wrapper. `None` when not an error, not a string, or blank.
pub(in crate::components::card::history) fn tool_result_error_message(
    content: &Value,
) -> Option<String> {
    serde_json::from_str::<Value>(&extract_tool_result_text(content))
        .ok()?
        .get("error")?
        .as_str()
        // Empty message → raw-preview fallback, not an invisible red span.
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tool_result_error_tests {
    use super::*;
    use serde_json::json;

    fn resp(content: &str) -> Value {
        json!([{"ToolResponse": {"call_id": "toolu_1", "content": content}}])
    }

    #[test]
    fn tool_result_error_shape_detected() {
        assert!(tool_result_is_error(&resp(
            r#"{"error":"Agent 'X' is terminated"}"#
        )));
        assert!(!tool_result_is_error(&resp(r#"{"status":"queued"}"#)));
        assert!(!tool_result_is_error(&resp(
            r#"{"data":"ok","error":null}"#
        )));
        assert!(!tool_result_is_error(&resp("plain text result")));
        assert!(!tool_result_is_error(&json!([])));
    }

    #[test]
    fn error_message_extracted_without_json_wrapper() {
        assert_eq!(
            tool_result_error_message(&resp(r#"{"error":"Agent 'X' is terminated"}"#)).as_deref(),
            Some("Agent 'X' is terminated")
        );
        assert_eq!(
            tool_result_error_message(&resp(r#"{"status":"queued"}"#)),
            None
        );
        // Non-string / empty error values fall back to the raw preview path.
        assert_eq!(
            tool_result_error_message(&resp(r#"{"error":{"code":500}}"#)),
            None
        );
        assert_eq!(tool_result_error_message(&resp(r#"{"error":""}"#)), None);
        assert_eq!(tool_result_error_message(&resp(r#"{"error":"   "}"#)), None);
    }
}

#[cfg(test)]
mod opaque_history_tests {
    use super::*;
    use serde_json::json;

    #[component]
    fn Fixture(content: Value) -> Element {
        render_content(&content, "Assistant", None)
    }

    fn render(content: Value) -> String {
        let mut dom = VirtualDom::new_with_props(Fixture, FixtureProps { content });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn opaque_protocol_state_is_hidden_in_single_and_multipart_history() {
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
