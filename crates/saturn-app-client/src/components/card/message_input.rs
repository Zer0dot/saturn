use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::components::shell::question_answer::{
    can_answer_question, is_credential_purpose, submit_user_answer, QuestionAnswerControls,
};
use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::format::format_file_size;
use crate::helpers::markdown::render_markdown;
use crate::models::{
    AgentStatus, AskUserState, CurrentUserState, GraphState, PendingQuestion, PendingSendsState,
    ToastKind, ToastState, UiState,
};
use crate::net::{api, ws};

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB
const TEXTAREA_MIN_HEIGHT: f64 = 48.0;
const TEXTAREA_MAX_HEIGHT: f64 = 360.0;

#[derive(Clone, PartialEq)]
struct PendingFile {
    local_id: usize,
    name: String,
    mime_type: String,
    size_bytes: u64,
    preview_url: Option<String>,
    status: UploadStatus,
    uploaded_path: Option<String>,
}

#[derive(Clone, PartialEq)]
enum UploadStatus {
    Uploading,
    Done,
    Error(String),
}

fn is_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/svg+xml"
    )
}

/// The chat composer is live only for a persisted agent. A freshly-placed
/// `local-` draft shows the composer greyed with a "name me first" hint —
/// sending needs a server-backed agent, and naming it (via the header editor)
/// persists it and re-enables the composer.
fn composer_enabled(agent_id: &str) -> bool {
    !agent_id.starts_with("local-")
}

/// Index of the oldest pending question not yet deferred — the one the takeover
/// surfaces (one at a time, oldest first). `None` when every question is
/// deferred or the list is empty.
fn active_question_index(pending: &[PendingQuestion], deferred: &HashSet<String>) -> Option<usize> {
    pending
        .iter()
        .position(|q| !deferred.contains(&q.callback_id))
}

/// The composer morphs into the question UI only with an active question AND
/// either an empty chat box (auto) or an explicit reopen via the pending banner
/// (`force_open`) — so a typed draft is never hidden without a deliberate click.
fn should_take_over(has_active: bool, composer_empty: bool, force_open: bool) -> bool {
    has_active && (composer_empty || force_open)
}

fn revoke_all_object_urls(files: &[PendingFile]) {
    for file in files {
        if let Some(ref url) = file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

/// Process a list of files, returning the local_ids of files to insert markers for.
/// Duplicates return the existing file's local_id (marker inserted, no re-upload).
fn process_file_list(
    files: &web_sys::FileList,
    pending_files: Signal<Vec<PendingFile>>,
    next_file_id: Signal<usize>,
) -> Vec<usize> {
    let mut ids = Vec::new();
    for i in 0..files.length() {
        if let Some(file) = files.get(i) {
            if let Some(id) = process_file(file, pending_files, next_file_id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Process a single file. Returns the local_id to use for the marker.
/// If the file is a duplicate of an already-pending file, returns the existing
/// file's local_id (so a new marker is inserted without re-uploading).
fn process_file(
    file: web_sys::File,
    mut pending_files: Signal<Vec<PendingFile>>,
    mut next_file_id: Signal<usize>,
) -> Option<usize> {
    let name = file.name();
    let mime = file.type_();
    let size = file.size() as u64;

    if size > MAX_FILE_SIZE {
        web_sys::console::warn_1(
            &format!("File too large: {name} ({size} bytes, max 10MB)").into(),
        );
        return None;
    }

    // Duplicate of already-pending file: return existing id for marker, skip upload
    if let Some(existing) = pending_files
        .read()
        .iter()
        .find(|f| f.name == name && f.size_bytes == size)
    {
        return Some(existing.local_id);
    }

    let id = next_file_id();
    next_file_id.set(id + 1);

    let preview_url = if is_image_mime(&mime) {
        web_sys::Url::create_object_url_with_blob(&file).ok()
    } else {
        None
    };

    pending_files.write().push(PendingFile {
        local_id: id,
        name,
        mime_type: mime,
        size_bytes: size,
        preview_url,
        status: UploadStatus::Uploading,
        uploaded_path: None,
    });

    wasm_bindgen_futures::spawn_local(async move {
        let (status, path) = match api::upload_file(&file).await {
            Ok(resp) => (UploadStatus::Done, Some(resp.path)),
            Err(e) => (UploadStatus::Error(e), None),
        };
        let mut files = pending_files.write();
        if let Some(f) = files.iter_mut().find(|f| f.local_id == id) {
            f.status = status;
            f.uploaded_path = path;
        }
    });

    Some(id)
}

fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

fn get_file_input(aid: &str) -> Option<web_sys::HtmlInputElement> {
    let document = web_sys::window()?.document()?;
    document
        .get_element_by_id(&format!("file-picker-{aid}"))
        .and_then(|el| el.dyn_into().ok())
}

fn get_textarea(aid: &str) -> Option<web_sys::HtmlTextAreaElement> {
    let document = web_sys::window()?.document()?;
    document
        .get_element_by_id(&format!("textarea-{aid}"))
        .and_then(|el| el.dyn_into().ok())
}

/// Build marker text for the given file local_ids, e.g. "[attachment:1] [attachment:2]".
/// Marker numbers are local_id + 1 (1-indexed).
fn build_markers_text(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| format!("[attachment:{}]", id + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Process files from a FileList and, if any are accepted, build markers and insert
/// them at the textarea cursor. Shared by paste, drop, and file-picker handlers.
fn ingest_files(
    files: &web_sys::FileList,
    pending_files: Signal<Vec<PendingFile>>,
    next_file_id: Signal<usize>,
    input_text: Signal<String>,
    aid: &str,
) {
    let ids = process_file_list(files, pending_files, next_file_id);
    if !ids.is_empty() {
        let markers = build_markers_text(&ids);
        insert_text_at_cursor(input_text, aid, &markers);
    }
}

/// Remove every occurrence of the given attachment marker (e.g. `[attachment:3]`) from
/// `text` in a single pass. Returns None if no occurrence was found, so callers can
/// avoid an unnecessary signal write.
fn strip_marker(text: &str, marker: &str) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;
    let mut found = false;
    while let Some(idx) = remaining.find(marker) {
        result.push_str(&remaining[..idx]);
        remaining = &remaining[idx + marker.len()..];
        found = true;
    }
    if !found {
        return None;
    }
    result.push_str(remaining);
    Some(result)
}

/// Insert text at the textarea's current cursor position, updating the input_text signal.
/// Falls back to appending at the end if cursor position is unavailable.
fn insert_text_at_cursor(mut input_text: Signal<String>, aid: &str, text_to_insert: &str) {
    let cursor_char_offset = get_textarea(aid)
        .and_then(|ta| ta.selection_start().ok().flatten())
        .map(|p| p as usize);

    let current = input_text.read().clone();
    let original_char_count = current.chars().count();

    let byte_pos = match cursor_char_offset {
        Some(char_off) => current
            .char_indices()
            .nth(char_off)
            .map(|(i, _)| i)
            .unwrap_or(current.len()),
        None => current.len(),
    };

    let mut new_text = current;
    new_text.insert_str(byte_pos, text_to_insert);

    let new_cursor_chars =
        cursor_char_offset.unwrap_or(original_char_count) + text_to_insert.chars().count();
    input_text.set(new_text);

    // Restore cursor position after Dioxus re-renders the textarea
    let ta_id = format!("textarea-{aid}");
    let new_pos = new_cursor_chars as u32;
    let cb = Closure::once(move || {
        if let Some(ta) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&ta_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        {
            let _ = ta.set_selection_range(new_pos, new_pos);
            let _ = ta.focus();
        }
    });
    let _ = web_sys::window()
        .unwrap()
        .request_animation_frame(cb.as_ref().unchecked_ref());
    cb.forget();
}

/// Parse [attachment:N] markers in text (where N = local_id + 1), build an ordered
/// attachments array, and renumber markers to be contiguous 1-indexed.
/// Files not referenced by any marker are appended at the end.
fn resolve_markers(text: &str, files: &[PendingFile]) -> (String, Vec<String>) {
    let file_paths: HashMap<usize, &str> = files
        .iter()
        .filter_map(|f| f.uploaded_path.as_deref().map(|p| (f.local_id, p)))
        .collect();

    let mut attachments: Vec<String> = Vec::new();
    let mut id_to_new_idx: HashMap<usize, usize> = HashMap::new();
    let mut referenced: HashSet<usize> = HashSet::new();
    let mut result = String::new();
    let mut remaining = text;

    while let Some(start) = remaining.find("[attachment:") {
        result.push_str(&remaining[..start]);
        let after = &remaining[start + 12..]; // skip "[attachment:"
        if let Some(end) = after.find(']') {
            if let Ok(n) = after[..end].parse::<usize>() {
                if n > 0 {
                    let local_id = n - 1;
                    if let Some(&path) = file_paths.get(&local_id) {
                        let new_idx = *id_to_new_idx.entry(local_id).or_insert_with(|| {
                            attachments.push(path.to_string());
                            attachments.len()
                        });
                        referenced.insert(local_id);
                        result.push_str(&format!("[attachment:{new_idx}]"));
                    }
                    // else: file removed or upload pending — drop the marker
                }
            } else {
                // Not a number — keep text as-is
                result.push_str(&remaining[start..start + 12 + end + 1]);
            }
            remaining = &after[end + 1..];
        } else {
            // No closing bracket — keep remainder as-is
            result.push_str(&remaining[start..]);
            remaining = "";
            break;
        }
    }
    result.push_str(remaining);

    // Append markers for files not referenced in the text
    for file in files {
        if let Some(ref path) = file.uploaded_path {
            if !referenced.contains(&file.local_id) {
                attachments.push(path.clone());
                let idx = attachments.len();
                if !result.is_empty() && !result.ends_with('\n') {
                    result.push('\n');
                }
                result.push_str(&format!("[attachment:{idx}]"));
            }
        }
    }

    (result, attachments)
}

#[component]
pub fn MessageInput(agent_id: String) -> Element {
    let mut input_text = use_signal(String::new);
    // Default ON — user messages should interrupt the agent unless the user
    // explicitly opts out via the toggle. Matches the Baymax-style "react
    // now, don't queue" UX. Saturn-side: routes through POST /agents/{id}/priority
    // and signals the interrupt channel; non-priority sits in the inbox queue.
    let mut is_priority = use_signal(|| true);
    let mut pending_files: Signal<Vec<PendingFile>> = use_signal(Vec::new);
    let mut next_file_id = use_signal(|| 0usize);
    let mut is_dragging = use_signal(|| false);
    let mut last_typing_sent = use_signal(|| 0.0_f64);
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();

    let mut aid = use_signal(|| agent_id.clone());
    // Manual override height (set when user drags the resize grip).
    // None = auto-grow based on content. Cleared when the input is sent.
    let mut manual_height = use_signal(|| None::<f64>);
    let mut resizing = use_signal(|| false);
    let mut resize_start = use_signal(|| (0.0_f64, 0.0_f64)); // (mouse_y, height)
                                                              // Question-takeover state. `force_open` lets the pending-question banner
                                                              // re-expand the takeover even over a typed draft (the draft is preserved
                                                              // and restored on defer); `sending_answer` is shared by the takeover's
                                                              // answer controls, dismiss, and answer-later to block double-submit.
    let mut force_open = use_signal(|| false);
    let mut sending_answer = use_signal(|| false);
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
        input_text.set(String::new());
        is_priority.set(true);
        revoke_all_object_urls(&pending_files.read());
        pending_files.set(Vec::new());
        next_file_id.set(0);
        manual_height.set(None);
        force_open.set(false);
        sending_answer.set(false);
    }

    // --- Event listeners (paste + drag-drop) ---
    let handles: Rc<RefCell<Vec<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(Vec::new())));

    {
        let handles = handles.clone();
        use_effect(move || {
            handles.borrow_mut().clear();
            let document = web_sys::window().unwrap().document().unwrap();
            let container_id = format!("message-input-{}", aid.read());

            if let Some(el) = document.get_element_by_id(&container_id) {
                let target: &web_sys::EventTarget = el.unchecked_ref();
                let mut h = handles.borrow_mut();

                h.push(add_listener(target, "paste", move |evt| {
                    if let Some(clip) = evt.dyn_ref::<web_sys::ClipboardEvent>() {
                        if let Some(dt) = clip.clipboard_data() {
                            if let Some(files) = dt.files() {
                                if files.length() > 0 {
                                    evt.prevent_default();
                                    ingest_files(
                                        &files,
                                        pending_files,
                                        next_file_id,
                                        input_text,
                                        &aid.read(),
                                    );
                                }
                            }
                        }
                    }
                }));

                h.push(add_listener(target, "dragover", move |evt| {
                    evt.prevent_default();
                    is_dragging.set(true);
                }));

                h.push(add_listener(target, "dragleave", move |_| {
                    is_dragging.set(false);
                }));

                h.push(add_listener(target, "drop", move |evt| {
                    evt.prevent_default();
                    is_dragging.set(false);
                    if let Some(drag) = evt.dyn_ref::<web_sys::DragEvent>() {
                        if let Some(dt) = drag.data_transfer() {
                            if let Some(files) = dt.files() {
                                ingest_files(
                                    &files,
                                    pending_files,
                                    next_file_id,
                                    input_text,
                                    &aid.read(),
                                );
                            }
                        }
                    }
                }));
            }
        });
    }

    {
        let handles = handles.clone();
        use_drop(move || {
            revoke_all_object_urls(&pending_files.read());
            handles.borrow_mut().clear();
        });
    }

    // --- Window listeners for manual resize drag ---
    let resize_handles: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    {
        let resize_handles = resize_handles.clone();
        use_effect(move || {
            resize_handles.borrow_mut().clear();
            let window = web_sys::window().unwrap();
            let target: &web_sys::EventTarget = window.unchecked_ref();
            let mut h = resize_handles.borrow_mut();

            h.push(add_listener(target, "mousemove", move |evt| {
                if !resizing() {
                    return;
                }
                let mouse_evt: web_sys::MouseEvent = evt.unchecked_into();
                let (start_y, start_h) = resize_start();
                // Top-right handle: dragging up (current_y < start_y) grows the
                // textarea. delta_y is positive when the mouse moves up.
                let delta_y = start_y - mouse_evt.client_y() as f64;
                let new_h = (start_h + delta_y).clamp(TEXTAREA_MIN_HEIGHT, TEXTAREA_MAX_HEIGHT);
                manual_height.set(Some(new_h));
            }));

            h.push(add_listener(target, "mouseup", move |_| {
                if resizing() {
                    resizing.set(false);
                }
            }));
        });
    }
    {
        let resize_handles = resize_handles.clone();
        use_drop(move || {
            resize_handles.borrow_mut().clear();
        });
    }

    // --- Auto-grow textarea based on content ---
    // Runs whenever input_text changes OR the agent switches. When a manual
    // override is set, skip — the user's drag is authoritative until send.
    let textarea_id_for_effect = format!("textarea-{}", aid.read());
    use_effect(move || {
        // Subscribe to input_text + aid so this reruns on edits / agent switch.
        let _ = input_text.read();
        let _ = aid.read();
        if manual_height.read().is_some() {
            return;
        }
        let id = textarea_id_for_effect.clone();
        // Defer to after Dioxus commits the new value into the DOM.
        let cb = Closure::once(move || {
            if let Some(ta) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&id))
                .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let style = ta.style();
                // Reset to auto first so scrollHeight reflects the content
                // height, not the previous (larger) height.
                let _ = style.set_property("height", "auto");
                let scroll_h = ta.scroll_height() as f64;
                let clamped = scroll_h.clamp(TEXTAREA_MIN_HEIGHT, TEXTAREA_MAX_HEIGHT);
                let _ = style.set_property("height", &format!("{clamped}px"));
            }
        });
        if let Some(win) = web_sys::window() {
            let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
    });

    // --- File picker ---
    let open_file_picker = move |_| {
        if let Some(input) = get_file_input(&aid.read()) {
            input.click();
        }
    };

    let on_file_input_change = move |_evt: Event<FormData>| {
        if let Some(input) = get_file_input(&aid.read()) {
            if let Some(files) = input.files() {
                ingest_files(&files, pending_files, next_file_id, input_text, &aid.read());
            }
            input.set_value("");
        }
    };

    // --- Send logic ---
    let files_ref = pending_files.read();
    let can_send = !files_ref
        .iter()
        .any(|f| f.status == UploadStatus::Uploading)
        && !files_ref
            .iter()
            .any(|f| matches!(f.status, UploadStatus::Error(_)));
    let files_snapshot = files_ref.clone();
    drop(files_ref);

    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut ask_user = use_context::<Signal<AskUserState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    // Focus the composer after a draft is named: the header editor sets
    // `focus_composer` to the new id once the agent is persisted. Subscribe (not
    // peek) so this fires on whichever render the flag lands on — after the
    // greyed → live composer swap commits — then clear it. rAF defers the focus
    // until the freshly-mounted textarea is painted.
    {
        let mut ui = ui;
        use_effect(move || {
            let current = aid.read().clone();
            let matches = ui.read().focus_composer.as_deref() == Some(current.as_str());
            if !matches {
                return;
            }
            if let Ok(mut u) = ui.try_write() {
                u.focus_composer = None;
            }
            let ta_id = format!("textarea-{current}");
            let cb = Closure::once(move || {
                if let Some(ta) = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.get_element_by_id(&ta_id))
                    .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
                {
                    let _ = ta.focus();
                }
            });
            if let Some(win) = web_sys::window() {
                let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
            }
            cb.forget();
        });
    }

    let mut do_send = move || {
        if !can_send {
            return;
        }
        let text = input_text.read().clone();
        let (payload, attachments) = {
            let files = pending_files.read();
            resolve_markers(&text, &files)
        };

        if payload.trim().is_empty() {
            return;
        }

        web_sys::console::log_1(
            &format!("[do_send] payload={payload:?} attachments={attachments:?}").into(),
        );

        let id = aid.read().clone();

        // Show "Sending..." bubble immediately in chat
        pending_sends
            .write()
            .messages
            .push((id.clone(), payload.clone()));

        let priority = is_priority();
        wasm_bindgen_futures::spawn_local(async move {
            let result = if priority {
                api::send_priority_message(&id, &payload, &attachments, None).await
            } else {
                api::send_message(&id, &payload, &attachments).await
            };
            if let Err(e) = result {
                // Clear the stuck "Sending..." bubble for this agent so the user
                // isn't misled into thinking it's still in flight.
                {
                    let mut ps = pending_sends.write();
                    if let Some(idx) = ps.messages.iter().position(|(aid, _)| aid == &id) {
                        ps.messages.remove(idx);
                    }
                }
                crate::helpers::errors::report_api_error(&mut toasts, "Send message", e);
            }
        });

        input_text.set(String::new());
        revoke_all_object_urls(&pending_files.read());
        pending_files.set(Vec::new());
        manual_height.set(None);
    };

    // A freshly-placed `local-` draft can reach the Chat tab but isn't a server
    // agent yet — grey the composer with a "name me first" hint until the
    // header name editor persists it. All hooks above still run, so the
    // component stays valid across the draft → persisted remount.
    if !composer_enabled(&agent_id) {
        return rsx! {
            div {
                class: "p-2 border-t border-gray-700",
                div {
                    class: "px-3 py-3 bg-gray-800/40 border border-gray-700 rounded text-center",
                    p {
                        class: "font-mono text-[10px] text-mute",
                        style: "letter-spacing: 0.08em;",
                        "Name this agent to start chatting"
                    }
                }
            }
        };
    }

    // --- Question takeover ---
    // When the open agent has a pending question for this user, the composer
    // morphs into the answer UI (options + masked-or-plain field + Send) so the
    // answer happens in-context and a credential is never typed into normal
    // chat. Auto-takeover only over an empty composer; a typed draft yields to a
    // compact banner instead (the draft survives in `input_text`). One question
    // at a time, oldest first; "answer later" defers stickily via `deferred`.
    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let (pending_for_agent, active_idx) = {
        let st = ask_user.read();
        let pending: Vec<PendingQuestion> = st
            .pending
            .iter()
            .filter(|q| {
                q.agent_id == agent_id && can_answer_question(&q.target_user, my_id.as_deref())
            })
            .cloned()
            .collect();
        let idx = active_question_index(&pending, &st.deferred);
        (pending, idx)
    };
    // Drop a stale force-open once the agent has nothing answerable left (all
    // resolved or deferred), so the next question still honors the
    // empty-composer gate instead of barging over a fresh draft. Guarded to
    // write only when actually set, so it converges (no render loop).
    if force_open() && active_idx.is_none() {
        force_open.set(false);
    }
    let composer_empty = input_text.read().trim().is_empty();
    if should_take_over(active_idx.is_some(), composer_empty, force_open()) {
        let idx = active_idx.expect("should_take_over implies an active question");
        let q = &pending_for_agent[idx];
        let n = pending_for_agent.len();
        let pos = idx + 1;
        let is_cred = is_credential_purpose(&q.purpose);
        let q_agent = q.agent_id.clone();
        let q_cb = q.callback_id.clone();
        let q_question = q.question.clone();
        let q_options = q.options.clone();
        let dismiss_agent = q_agent.clone();
        let dismiss_cb = q_cb.clone();
        let defer_cb = q_cb.clone();
        let minimize_cb = q_cb.clone();
        return rsx! {
            div {
                class: "p-2 border-t border-gold/40",
                style: "background-color: rgba(232,154,60,0.06);",
                div {
                    class: "flex items-center gap-2 mb-2",
                    span { class: "text-amber text-xs", "?" }
                    // Click the title to minimize — same as ANSWER LATER (defer
                    // the question to the pending banner, keep it answerable).
                    span {
                        class: "font-mono text-[10px] text-amber font-bold cursor-pointer hover:text-gold transition-colors",
                        style: "letter-spacing: 0.16em;",
                        title: "Minimize — answer later",
                        onclick: move |_| {
                            ask_user.write().deferred.insert(minimize_cb.clone());
                            force_open.set(false);
                        },
                        if is_cred { "AGENT NEEDS A CREDENTIAL" } else { "AGENT IS ASKING" }
                    }
                    if is_cred {
                        span {
                            class: "text-amber text-xs",
                            title: "Credential ask — input is masked",
                            "\u{1F512}"
                        }
                    }
                    if n > 1 {
                        span {
                            class: "font-mono text-[10px] text-mute",
                            style: "letter-spacing: 0.12em;",
                            "{pos} OF {n}"
                        }
                    }
                    button {
                        class: "ml-auto text-mute hover:text-cream text-sm leading-none px-1 cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed",
                        title: "Dismiss (sends \"User declined to answer.\")",
                        disabled: sending_answer(),
                        onclick: move |_| submit_user_answer(
                            ask_user,
                            pending_sends,
                            toasts,
                            sending_answer,
                            dismiss_agent.clone(),
                            dismiss_cb.clone(),
                            is_cred,
                            "User declined to answer.".into(),
                        ),
                        "\u{00D7}"
                    }
                }
                div {
                    class: "text-gray-200 text-xs mb-2 break-words",
                    {render_markdown(&q_question)}
                }
                QuestionAnswerControls {
                    agent_id: q_agent,
                    callback_id: q_cb,
                    options: q_options,
                    is_credential: is_cred,
                    sending: sending_answer,
                }
                button {
                    class: "mt-2 font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute cursor-pointer hover:text-cream hover:border-mute/60 transition-colors",
                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                    title: "Keep this question pending and use the normal chat box",
                    onclick: move |_| {
                        ask_user.write().deferred.insert(defer_cb.clone());
                        force_open.set(false);
                    },
                    "ANSWER LATER"
                }
            }
        };
    }
    // Not taking over but questions remain (deferred, or yielding to a draft):
    // a compact banner above the composer re-opens the takeover on click.
    let pending_count = pending_for_agent.len();
    let banner_cbs: Vec<String> = pending_for_agent
        .iter()
        .map(|q| q.callback_id.clone())
        .collect();

    let container_id = format!("message-input-{}", aid.read());
    let file_picker_id = format!("file-picker-{}", aid.read());
    let textarea_id = format!("textarea-{}", aid.read());

    rsx! {
        if pending_count > 0 {
            div {
                class: "px-2 pt-2",
                button {
                    class: "w-full flex items-center gap-2 px-3 py-1.5 border border-amber/40 cursor-pointer transition-colors hover:bg-amber/10",
                    style: "border-radius: 2px; background-color: rgba(232,154,60,0.06);",
                    title: "Answer the agent's pending question",
                    onclick: move |_| {
                        // Un-defer this agent's questions + force the takeover
                        // open even over a draft (preserved, restored on defer).
                        let mut st = ask_user.write();
                        for cb in banner_cbs.iter() {
                            st.deferred.remove(cb);
                        }
                        drop(st);
                        force_open.set(true);
                    },
                    span { class: "text-amber text-xs", "?" }
                    span {
                        class: "font-mono text-[10px] text-amber font-bold",
                        style: "letter-spacing: 0.16em;",
                        if pending_count == 1 {
                            "1 PENDING — ANSWER"
                        } else {
                            "{pending_count} PENDING — ANSWER"
                        }
                    }
                }
            }
        }
        div {
            id: "{container_id}",
            class: "p-2 border-t border-gray-700 transition-colors",
            class: if is_dragging() { "bg-gold/10 border-gold/60" } else { "" },

            if !files_snapshot.is_empty() {
                div {
                    class: "mb-2 flex flex-wrap gap-1.5",
                    for file in files_snapshot.iter() {
                        AttachmentChip {
                            key: "{file.local_id}",
                            file: file.clone(),
                            on_remove: move |local_id: usize| {
                                let mut files = pending_files.write();
                                if let Some(idx) = files.iter().position(|f| f.local_id == local_id) {
                                    if let Some(ref url) = files[idx].preview_url {
                                        let _ = web_sys::Url::revoke_object_url(url);
                                    }
                                    files.remove(idx);
                                }
                                drop(files);
                                let marker = format!("[attachment:{}]", local_id + 1);
                                let stripped = {
                                    let text = input_text.read();
                                    strip_marker(&text, &marker)
                                };
                                if let Some(new_text) = stripped {
                                    input_text.set(new_text);
                                }
                            },
                        }
                    }
                }
            }

            div {
                class: "relative",
                textarea {
                    id: "{textarea_id}",
                    class: "w-full bg-gray-800 text-gray-200 text-xs p-2 rounded resize-none border border-gray-600 focus:border-blue-500 focus:outline-none overflow-y-auto",
                    style: match manual_height() {
                        Some(h) => format!("min-height: {TEXTAREA_MIN_HEIGHT}px; max-height: {TEXTAREA_MAX_HEIGHT}px; height: {h}px;"),
                        None => format!("min-height: {TEXTAREA_MIN_HEIGHT}px; max-height: {TEXTAREA_MAX_HEIGHT}px;"),
                    },
                    placeholder: "Send message...",
                    value: "{input_text}",
                    oninput: move |evt| {
                        input_text.set(evt.value());
                        let now = js_sys::Date::now();
                        if now - last_typing_sent() >= 1000.0 {
                            last_typing_sent.set(now);
                            ws::send_message(
                                &ws_socket,
                                &ws::ClientMessage::Typing { agent_id: aid.read().clone() },
                            );
                        }
                    },
                    onkeydown: move |evt| {
                        // Esc behavior depends on agent status:
                        //   Executing → Stop the agent (keyboard shortcut for
                        //               the header Stop button). Panel stays
                        //               open so the user can keep the agent in
                        //               view.
                        //   Otherwise → close the agent panel (and N sidebar)
                        //               via the same chain as the window-level
                        //               Esc handler (main.rs:221–236). The
                        //               window handler skips when a textarea is
                        //               focused, so we have to do it here.
                        if evt.key() == Key::Escape {
                            let executing = graph
                                .read()
                                .nodes
                                .get(&*aid.read())
                                .map(|n| matches!(n.status, AgentStatus::Executing))
                                .unwrap_or(false);
                            evt.prevent_default();
                            if executing {
                                let id = aid.read().clone();
                                wasm_bindgen_futures::spawn_local(async move {
                                    match api::stop_agent(&id).await {
                                        Ok(resp) => {
                                            let msg = if resp.was_executing {
                                                "Stopped"
                                            } else {
                                                "Already idle"
                                            };
                                            toasts.write().push(ToastKind::Info, msg);
                                        }
                                        Err(e) => {
                                            crate::helpers::errors::report_api_error(
                                                &mut toasts,
                                                "Stop agent",
                                                e,
                                            );
                                        }
                                    }
                                });
                            } else {
                                let mut ui_w = ui.write();
                                if ui_w.agent_launcher_open {
                                    ui_w.agent_launcher_open = false;
                                } else if ui_w.creating_node.is_some() {
                                    ui_w.creating_node = None;
                                } else if ui_w.agent_panel_open || ui_w.sidebar_open {
                                    ui_w.agent_panel_open = false;
                                    ui_w.sidebar_open = false;
                                }
                            }
                            return;
                        }
                        if evt.key() == Key::Enter && !evt.modifiers().shift() {
                            evt.prevent_default();
                            do_send();
                        }
                    },
                }
                // Manual resize grip — top-right corner. Drag up to grow.
                div {
                    class: "absolute top-0 right-0 w-3 h-3 cursor-ns-resize opacity-40 hover:opacity-80",
                    title: "Drag to resize",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        evt.prevent_default();
                        let current_h = web_sys::window()
                            .and_then(|w| w.document())
                            .and_then(|d| d.get_element_by_id(&format!("textarea-{}", aid.read())))
                            .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
                            .map(|el| el.offset_height() as f64)
                            .unwrap_or(TEXTAREA_MIN_HEIGHT);
                        resize_start.set((evt.page_coordinates().y, current_h));
                        resizing.set(true);
                    },
                    svg {
                        view_box: "0 0 12 12",
                        class: "w-3 h-3 text-gray-400",
                        line { x1: "2", y1: "4", x2: "10", y2: "4", stroke: "currentColor", stroke_width: "1.5" }
                        line { x1: "2", y1: "7", x2: "10", y2: "7", stroke: "currentColor", stroke_width: "1.5" }
                    }
                }
            }

            div {
                class: "flex items-center justify-between mt-1",
                div {
                    class: "flex items-center gap-1",
                    button {
                        class: "font-mono text-[10px] font-bold px-2 py-1 border transition-colors",
                        style: "letter-spacing: 0.18em; border-radius: 2px;",
                        // Saturn voice: Priority ON pops amber-tinted; OFF is
                        // mute ghost. No more loud bg-orange-600.
                        class: if is_priority() {
                            "text-amber border-amber/60 bg-amber/15 hover:bg-amber/20"
                        } else {
                            "text-mute border-gray-700 hover:text-cream hover:border-mute/60"
                        },
                        onclick: move |_| {
                            let current = is_priority();
                            is_priority.set(!current);
                        },
                        if is_priority() { "PRIORITY ON" } else { "PRIORITY" }
                    }
                    button {
                        class: "text-xs px-2 py-1 text-mute hover:text-cream transition-colors",
                        style: "border-radius: 2px;",
                        title: "Attach file",
                        onclick: open_file_picker,
                        svg {
                            class: "w-3.5 h-3.5",
                            view_box: "0 0 20 20",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2",
                            path {
                                d: "M15.172 7l-6.586 6.586a2 2 0 102.828 2.828l6.414-6.586a4 4 0 00-5.656-5.656l-6.415 6.585a6 6 0 108.486 8.486L20.5 13",
                            }
                        }
                    }
                }
                button {
                    class: "font-mono text-[11px] font-bold px-4 py-1.5 border transition-colors",
                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                    // Saturn voice: Send is the primary gold action when
                    // armed; mute ghost when not.
                    class: if can_send {
                        "text-bg bg-gold border-gold hover:bg-amber hover:border-amber"
                    } else {
                        "text-mute/60 border-gray-700 bg-transparent cursor-not-allowed"
                    },
                    disabled: !can_send,
                    onclick: move |_| do_send(),
                    "SEND"
                }
            }

            input {
                r#type: "file",
                multiple: true,
                id: "{file_picker_id}",
                style: "display: none;",
                onchange: on_file_input_change,
            }
        }
    }
}

#[component]
fn AttachmentChip(file: PendingFile, on_remove: EventHandler<usize>) -> Element {
    let size_str = format_file_size(file.size_bytes);
    let ext = file_extension(&file.name).to_uppercase();
    let local_id = file.local_id;

    let (status_class, status_icon) = match &file.status {
        UploadStatus::Uploading => ("text-sky animate-pulse", "..."),
        UploadStatus::Done => ("text-good", "ok"),
        UploadStatus::Error(_) => ("text-hot", "err"),
    };

    rsx! {
        div {
            class: "flex items-center gap-1.5 px-2 py-1 bg-gray-800 rounded border border-gray-600 max-w-[200px]",
            if let Some(ref url) = file.preview_url {
                img {
                    src: "{url}",
                    class: "w-8 h-8 rounded object-cover flex-shrink-0",
                }
            } else {
                span {
                    class: "text-[9px] text-gray-400 font-mono bg-gray-700 px-1 py-0.5 rounded flex-shrink-0",
                    "{ext}"
                }
            }
            div {
                class: "min-w-0 flex-1",
                p {
                    class: "text-[10px] text-gray-300 truncate",
                    title: "{file.name}",
                    "{file.name}"
                }
                p {
                    class: "text-[9px] text-gray-500",
                    "{size_str}"
                }
            }
            span {
                class: "text-[9px] {status_class}",
                "{status_icon}"
            }
            button {
                class: "text-mute hover:text-hot text-xs leading-none",
                onclick: move |_| on_remove.call(local_id),
                "x"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_disabled_for_local_draft() {
        assert!(!composer_enabled("local-3"));
    }

    #[test]
    fn composer_enabled_for_persisted_agent() {
        assert!(composer_enabled("3f9a1c2e-uuid"));
    }

    fn q(cb: &str) -> PendingQuestion {
        PendingQuestion {
            agent_id: "a".into(),
            agent_title: "A".into(),
            callback_id: cb.into(),
            question: "?".into(),
            options: vec![],
            target_user: None,
            purpose: None,
            created_at: 0.0,
        }
    }

    #[test]
    fn active_index_picks_oldest_non_deferred() {
        let pending = vec![q("c1"), q("c2"), q("c3")];
        let mut deferred = HashSet::new();
        assert_eq!(active_question_index(&pending, &deferred), Some(0));
        deferred.insert("c1".to_string());
        assert_eq!(active_question_index(&pending, &deferred), Some(1));
        deferred.insert("c2".to_string());
        deferred.insert("c3".to_string());
        assert_eq!(active_question_index(&pending, &deferred), None);
    }

    #[test]
    fn active_index_none_when_empty() {
        assert_eq!(active_question_index(&[], &HashSet::new()), None);
    }

    #[test]
    fn take_over_only_with_active_and_empty_or_forced() {
        assert!(should_take_over(true, true, false)); // active + empty box
        assert!(should_take_over(true, false, true)); // active + forced over a draft
        assert!(!should_take_over(true, false, false)); // active but draft present, not forced
        assert!(!should_take_over(false, true, true)); // no active question
    }
}
