mod attachments;
mod handlers;
use crate::helpers::message_markers as markers;

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::html::Modifiers;
use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use attachments::AttachmentChip;
use handlers::{element_by_id, ingest_files};
use markers::{pending_attachment_meta, resolve_markers, strip_marker};

use crate::components::shell::question_answer::{
    is_credential_purpose, submit_user_answer, BatchedQuestionForm, QuestionAnswerControls,
    QuestionText, UserAnswer,
};
use crate::components::shell::tool_approval::ToolApprovalControls;
use crate::helpers::dom::{add_listener, next_frame, revoke_object_urls, ListenerHandle};
use crate::models::{
    AgentStatus, AskUserState, CurrentUserState, DraftsState, GraphState, ModelsState,
    PendingQuestion, PendingSendsState, TierModelsState, ToastKind, ToastState, UiState,
    UploadStatus,
};
use crate::net::{api, ws};

const TEXTAREA_MIN_HEIGHT: f64 = 48.0;
const TEXTAREA_MAX_HEIGHT: f64 = 360.0;

fn submit_composer_enter(evt: &KeyboardEvent, mut send: impl FnMut()) {
    if evt.is_composing() || evt.key() != Key::Enter || evt.modifiers().shift() {
        return;
    }
    evt.prevent_default();
    send();
}

/// Oldest non-deferred pending index — the takeover target; `None` if all deferred/empty.
fn active_question_index(pending: &[PendingQuestion], deferred: &HashSet<String>) -> Option<usize> {
    pending
        .iter()
        .position(|q| q.is_tool_approval() || !deferred.contains(&q.callback_id))
}

fn questions_for_chat(
    pending: &[PendingQuestion],
    agent_id: &str,
    my_id: Option<&str>,
) -> Vec<PendingQuestion> {
    let Some(my_id) = my_id else {
        return Vec::new();
    };
    pending
        .iter()
        .filter(|question| question.agent_id == agent_id && question.is_for_user(my_id))
        .cloned()
        .collect()
}

/// Active question AND (empty box or forced) — never hides a typed draft.
fn should_take_over(has_active: bool, composer_empty: bool, force_open: bool) -> bool {
    has_active && (composer_empty || force_open)
}

/// Esc in the composer: dismiss the topmost UI layer, regardless of agent
/// status — interrupting is the STOP button's job, not Esc's.
fn apply_composer_escape(ui: &mut UiState) {
    if ui.agent_launcher_open {
        ui.agent_launcher_open = false;
    } else if ui.creating_node.is_some() {
        ui.creating_node = None;
    } else if ui.agent_panel_open || ui.sidebar_open {
        ui.agent_panel_open = false;
        ui.sidebar_open = false;
    }
}

fn ctrl_left_nudge(
    value: &str,
    selection_start: u32,
    selection_end: u32,
    modifiers: Modifiers,
) -> Option<u32> {
    let plain_ctrl =
        modifiers.ctrl() && !modifiers.meta() && !modifiers.shift() && !modifiers.alt();
    if !plain_ctrl || selection_start != selection_end {
        return None;
    }
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut position = usize::try_from(selection_start).ok()?.min(units.len());
    let original = position;
    while position > 0 && units[position - 1] == b'\n' as u16 {
        position -= 1;
    }
    if position < original {
        u32::try_from(position).ok()
    } else {
        None
    }
}

fn prepare_ctrl_left(textarea_id: &str, modifiers: Modifiers) {
    let Some(textarea) = element_by_id::<web_sys::HtmlTextAreaElement>(textarea_id) else {
        return;
    };
    let (Ok(Some(start)), Ok(Some(end))) = (textarea.selection_start(), textarea.selection_end())
    else {
        return;
    };
    if let Some(position) = ctrl_left_nudge(&textarea.value(), start, end, modifiers) {
        // The browser completes locale-aware word movement from the prior line.
        let _ = textarea.set_selection_range(position, position);
    }
}

#[component]
pub fn MessageInput(agent_id: String) -> Element {
    // Draft text/files/priority/height live in the app-lifetime store so they
    // survive panel unmounts (agent switches, Asked-tab swap) — keyed by agent.
    let mut drafts = use_context::<Signal<DraftsState>>();
    // `false` = click-to-name button, `true` = open text entry (draft naming).
    let mut naming = use_signal(|| false);
    let mut is_dragging = use_signal(|| false);
    let mut last_typing_sent = use_signal(|| 0.0_f64);
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();

    let mut aid = use_signal(|| agent_id.clone());
    let mut resizing = use_signal(|| false);
    // (mouse_y, height)
    let mut resize_start = use_signal(|| (0.0_f64, 0.0_f64));
    // Banner re-expands the takeover over a typed draft; restored on defer.
    let mut force_open = use_signal(|| false);
    // Blocks double-submit across the takeover's answer/dismiss/defer controls.
    let mut sending_answer = use_signal(|| false);
    // One media-capability model fetch per agent; see `needs_model_probe`.
    let mut model_probed = use_signal(|| false);
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
        force_open.set(false);
        sending_answer.set(false);
        naming.set(false);
        model_probed.set(false);
    }

    let resize_handles: Rc<RefCell<Vec<ListenerHandle>>> = use_hook(Rc::default);
    let handles = resize_handles.clone();
    use_effect(move || {
        let window = web_sys::window().unwrap();
        let target: &web_sys::EventTarget = window.unchecked_ref();
        let mousemove = add_listener(target, "mousemove", move |evt| {
            if !resizing() {
                return;
            }
            let mouse_evt: web_sys::MouseEvent = evt.unchecked_into();
            let (start_y, start_h) = resize_start();
            // Top-right handle: dragging up grows the textarea (delta_y > 0).
            let delta_y = start_y - mouse_evt.client_y() as f64;
            let new_h = (start_h + delta_y).clamp(TEXTAREA_MIN_HEIGHT, TEXTAREA_MAX_HEIGHT);
            let id = aid.read().clone();
            drafts.write().chat_mut(&id).manual_height = Some(new_h);
        });
        let mouseup = add_listener(target, "mouseup", move |_| {
            if resizing() {
                resizing.set(false);
            }
        });
        *handles.borrow_mut() = vec![mousemove, mouseup];
    });
    use_drop(move || resize_handles.borrow_mut().clear());

    // Auto-grow skipped once manual resize is set; user's drag wins until send.
    let textarea_id_for_effect = format!("textarea-{}", aid.read());
    use_effect(move || {
        // Reads establish reactivity: rerun on edits / agent switch.
        let id = aid.read().clone();
        let manual = drafts.read().chat.get(&id).and_then(|d| d.manual_height);
        if manual.is_some() {
            return;
        }
        let id = textarea_id_for_effect.clone();
        // Defer to after Dioxus commits the new value into the DOM.
        next_frame(move || {
            if let Some(ta) = element_by_id::<web_sys::HtmlElement>(&id) {
                let style = ta.style();
                // Reset to auto so scrollHeight reflects new content, not old height.
                let _ = style.set_property("height", "auto");
                let scroll_h = ta.scroll_height() as f64;
                let clamped = scroll_h.clamp(TEXTAREA_MIN_HEIGHT, TEXTAREA_MAX_HEIGHT);
                let _ = style.set_property("height", &format!("{clamped}px"));
            }
        });
    });

    let file_input =
        move || element_by_id::<web_sys::HtmlInputElement>(&format!("file-picker-{}", aid.read()));
    let open_file_picker = move |_| {
        if let Some(input) = file_input() {
            input.click();
        }
    };

    let on_file_input_change = move |_evt: Event<FormData>| {
        if let Some(input) = file_input() {
            if let Some(files) = input.files() {
                let id = aid.read().clone();
                ingest_files(&files, drafts, &id);
            }
            input.set_value("");
        }
    };

    // One-scope render snapshot of this agent's draft (subscribes to drafts).
    let (draft_text, files_snapshot, is_priority, manual_height) = {
        let d = drafts.read();
        let c = d.chat.get(&agent_id);
        (
            c.map(|c| c.text.clone()).unwrap_or_default(),
            c.map(|c| c.files.clone()).unwrap_or_default(),
            c.map(|c| c.is_priority).unwrap_or(true),
            c.and_then(|c| c.manual_height),
        )
    };
    let can_send = !files_snapshot
        .iter()
        .any(|f| matches!(f.status, UploadStatus::Uploading | UploadStatus::Error(_)));

    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let positions = use_context::<Signal<crate::models::NodePositions>>();
    let save_signals = crate::components::card::config::SaveSignals {
        graph,
        ui,
        positions,
        ws_socket,
        drafts,
    };
    let mut ask_user = use_context::<Signal<AskUserState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    // Text-only models (DeepSeek) reject image/audio parts; Saturn degrades
    // them to a file-path reference, so say so before the user hits send.
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();
    {
        let probe_id = agent_id.clone();
        use_effect(move || {
            let files = drafts
                .read()
                .chat
                .get(&probe_id)
                .map(|c| c.files.clone())
                .unwrap_or_default();
            // No files, no probe: skip the graph read so agent events don't rerun this.
            if files.is_empty() {
                return;
            }
            let known = {
                let g = graph.read();
                g.nodes.get(&probe_id).is_none_or(|n| n.model.is_some())
            };
            if !attachments::needs_model_probe(&files, &probe_id, known, model_probed()) {
                return;
            }
            model_probed.set(true);
            let id = probe_id.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(resp) = api::fetch_agent(&id).await {
                    if let Some(node) = graph.write().nodes.get_mut(&id) {
                        node.model = resp.model;
                    }
                }
            });
        });
    }

    // Without files there is no warning; skipping the reads avoids subscribing.
    let media_warning = if files_snapshot.is_empty() {
        None
    } else {
        let agent_model = graph
            .read()
            .nodes
            .get(&agent_id)
            .and_then(|n| n.model.clone());
        attachments::media_warning(
            &files_snapshot,
            agent_model.as_deref(),
            &tier_models.read(),
            &models_registry.read(),
        )
    };

    // Must subscribe (not peek) focus_composer to catch whichever render sets
    // it, then clear it; rAF defers focus until the new textarea mounts.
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
        next_frame(move || {
            if let Some(ta) = element_by_id::<web_sys::HtmlTextAreaElement>(&ta_id) {
                let _ = ta.focus();
            }
        });
    });

    let mut do_send = move || {
        if !can_send {
            return;
        }
        let id = aid.read().clone();
        let (payload, attachments, attachment_meta) = {
            let d = drafts.read();
            let (text, files) = match d.chat.get(&id) {
                Some(c) => (&c.text, &c.files),
                None => return,
            };
            let (payload, attachments) = resolve_markers(text, files);
            let meta = pending_attachment_meta(&attachments, files);
            (payload, attachments, meta)
        };

        if payload.trim().is_empty() {
            return;
        }

        // Capture executing-at-send once; push() derives the queued style from
        // it, so the agent flipping to executing on THIS send can't restyle it.
        let executing = graph.read().nodes.get(&id).is_some_and(|n| {
            matches!(n.status, AgentStatus::Executing | AgentStatus::Reconnecting)
        });

        // Optimistic bubble; id ties it to this send so a failure flips the right one.
        let send_id = pending_sends.write().push_with_attachments(
            id.clone(),
            payload.clone(),
            is_priority,
            executing,
            attachment_meta,
        );
        let send_target = id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = if is_priority {
                api::send_priority_message(&send_target, &payload, &attachments, None).await
            } else {
                api::send_message(&send_target, &payload, &attachments).await
            };
            if let Err(e) = result {
                // Keep the bubble, flip it to an inline error instead of a transient toast.
                pending_sends.write().mark_failed(send_id);
                crate::helpers::errors::report_api_error(&mut toasts, "Send message", e);
            }
        });

        let removed = drafts.write().clear_chat(&id);
        revoke_object_urls(&removed);
    };

    // Unnamed local- draft: name step replaces the chat box; live edits write
    // graph.title (mirrored by the header); commit persists + re-keys to a UUID.
    if agent_id.starts_with("local-") {
        let draft_title = graph
            .read()
            .nodes
            .get(&agent_id)
            .map(|n| n.title.clone())
            .unwrap_or_default();
        let name_entry_id = format!("draft-name-{agent_id}");
        let focus_agent_id = agent_id.clone();
        let input_agent_id = agent_id.clone();
        let commit_id_key = agent_id.clone();
        let commit_id_blur = agent_id.clone();
        return rsx! {
            div {
                class: "p-2 border-t border-gray-700",
                if naming() {
                    input {
                        id: "{name_entry_id}",
                        class: "w-full bg-gray-800 text-cream text-xs p-2 rounded border border-gold/60 focus:outline-none",
                        r#type: "text",
                        value: "{draft_title}",
                        placeholder: "Name this agent…",
                        oninput: move |evt| set_node_title(&mut graph.write(), &input_agent_id, &evt.value()),
                        onkeydown: move |evt| {
                            match evt.key() {
                                Key::Enter => {
                                    evt.prevent_default();
                                    commit_draft_name(naming, save_signals, toasts, commit_id_key.clone());
                                }
                                Key::Escape => {
                                    evt.prevent_default();
                                    naming.set(false);
                                }
                                _ => {}
                            }
                        },
                        onblur: move |_| {
                            commit_draft_name(naming, save_signals, toasts, commit_id_blur.clone());
                        },
                    }
                } else {
                    button {
                        class: "w-full px-3 py-3 bg-gray-800/40 border border-gray-700 rounded text-center font-mono text-[10px] text-mute cursor-pointer hover:bg-gold/10 hover:border-gold/50 hover:text-cream transition-colors",
                        style: "letter-spacing: 0.08em;",
                        onclick: move |_| {
                            naming.set(true);
                            focus_draft_name(format!("draft-name-{focus_agent_id}"));
                        },
                        "Name this agent to start chatting"
                    }
                }
            }
        };
    }

    // Pending question replaces the composer (credentials never typed in chat);
    // auto-takeover only over an empty box — oldest first, one at a time.
    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let (mut pending_for_agent, active_idx) = {
        let st = ask_user.read();
        let pending = questions_for_chat(&st.pending, &agent_id, my_id.as_deref());
        let idx = active_question_index(&pending, &st.deferred);
        (pending, idx)
    };
    // Clear force_open once nothing's answerable so the next question re-gates.
    if force_open() && active_idx.is_none() {
        force_open.set(false);
    }
    let composer_empty = draft_text.trim().is_empty();
    if should_take_over(active_idx.is_some(), composer_empty, force_open()) {
        if is_dragging() {
            is_dragging.set(false);
        }
        let idx = active_idx.expect("should_take_over implies an active question");
        let n = pending_for_agent.len();
        let q = pending_for_agent.swap_remove(idx);
        if q.is_tool_approval() {
            return rsx! {
                div { class: "p-2 border-t border-gold/40", style: "background-color: rgba(232,154,60,0.06);",
                    h3 { class: "font-mono text-[10px] text-amber font-bold mb-2", "TOOL APPROVAL" }
                    ToolApprovalControls { key: "{q.callback_id}", callback_id: q.callback_id.clone(), preview: q.question }
                }
            };
        }
        let pos = idx + 1;
        let is_cred = is_credential_purpose(&q.purpose);
        let is_batch = q.sub_questions.len() > 1;
        let sub_count = q.sub_questions.len();
        let dismiss_agent = q.agent_id.clone();
        let dismiss_cb = q.callback_id.clone();
        let defer_cb = q.callback_id.clone();
        let minimize_cb = q.callback_id.clone();
        return rsx! {
            div {
                class: "p-2 border-t border-gold/40",
                style: "background-color: rgba(232,154,60,0.06);",
                div {
                    class: "flex items-center gap-2 mb-2",
                    span { class: "text-amber text-xs", "?" }
                    // Title click minimizes, like ANSWER LATER: defers, stays answerable.
                    span {
                        class: "font-mono text-[10px] text-amber font-bold cursor-pointer hover:text-gold transition-colors",
                        style: "letter-spacing: 0.16em;",
                        title: "Minimize — answer later",
                        onclick: move |_| {
                            ask_user.write().set_deferred(&minimize_cb, true);
                            force_open.set(false);
                        },
                        if is_cred {
                            "AGENT NEEDS A CREDENTIAL"
                        } else if is_batch {
                            "AGENT IS ASKING ({sub_count})"
                        } else {
                            "AGENT IS ASKING"
                        }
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
                            UserAnswer::Decline,
                        ),
                        "\u{00D7}"
                    }
                }
                if is_batch {
                    BatchedQuestionForm {
                        agent_id: q.agent_id,
                        callback_id: q.callback_id,
                        sub_questions: q.sub_questions,
                        sending: sending_answer,
                    }
                } else {
                    QuestionText {
                        text: q.question,
                        class: "text-gray-200 text-xs mb-2 break-words",
                    }
                    QuestionAnswerControls {
                        agent_id: q.agent_id,
                        callback_id: q.callback_id,
                        options: q.options,
                        is_credential: is_cred,
                        sending: sending_answer,
                        purpose: q.purpose,
                    }
                }
                button {
                    class: "mt-2 font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute cursor-pointer hover:text-cream hover:border-mute/60 transition-colors",
                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                    title: "Keep this question pending and use the normal chat box",
                    onclick: move |_| {
                        ask_user.write().set_deferred(&defer_cb, true);
                        force_open.set(false);
                    },
                    "ANSWER LATER"
                }
            }
        };
    }
    // Deferred or yielded questions surface as a banner that reopens takeover.
    let pending_count = pending_for_agent.len();
    let has_approval = pending_for_agent
        .iter()
        .any(PendingQuestion::is_tool_approval);
    let banner_cbs: Vec<String> = pending_for_agent
        .iter()
        .map(|q| q.callback_id.clone())
        .collect();

    let manual_height_style = manual_height
        .map(|h| format!(" height: {h}px;"))
        .unwrap_or_default();
    let container_id = format!("message-input-{}", aid.read());
    let file_picker_id = format!("file-picker-{}", aid.read());
    let textarea_id = format!("textarea-{}", aid.read());
    let textarea_id_for_keydown = textarea_id.clone();
    let paste_agent = agent_id.clone();
    let drop_agent = agent_id.clone();

    rsx! {
        if pending_count > 0 {
            div {
                class: "px-2 pt-2",
                button {
                    class: "w-full flex items-center gap-2 px-3 py-1.5 border border-amber/40 cursor-pointer transition-colors hover:bg-amber/10",
                    style: "border-radius: 2px; background-color: rgba(232,154,60,0.06);",
                    title: if has_approval { "View pending requests" } else { "Answer the agent's pending question" },
                    onclick: move |_| {
                        // Un-defer questions; force takeover open over any draft.
                        let mut st = ask_user.write();
                        for cb in banner_cbs.iter() {
                            st.set_deferred(cb, false);
                        }
                        drop(st);
                        force_open.set(true);
                    },
                    span { class: "text-amber text-xs", "?" }
                    span {
                        class: "font-mono text-[10px] text-amber font-bold",
                        style: "letter-spacing: 0.16em;",
                        if has_approval {
                            "{pending_count} PENDING — VIEW"
                        } else if pending_count == 1 {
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
            onpaste: move |evt| {
                if *aid.peek() != paste_agent {
                    return;
                }
                // Dioxus erases the clipboard event's browser subtype to Event.
                if let Some(files) = evt
                    .downcast::<web_sys::Event>()
                    .and_then(|event| event.dyn_ref::<web_sys::ClipboardEvent>())
                    .and_then(|clip| clip.clipboard_data())
                    .and_then(|data| data.files())
                {
                    if files.length() > 0 {
                        evt.prevent_default();
                        ingest_files(&files, drafts, &paste_agent);
                    }
                }
            },
            ondragover: move |evt| {
                evt.prevent_default();
                is_dragging.set(true);
            },
            ondragleave: move |_| is_dragging.set(false),
            ondrop: move |evt| {
                if *aid.peek() != drop_agent {
                    return;
                }
                evt.prevent_default();
                is_dragging.set(false);
                if let Some(files) = evt
                    .downcast::<web_sys::DragEvent>()
                    .and_then(|drag| drag.data_transfer())
                    .and_then(|data| data.files())
                {
                    ingest_files(&files, drafts, &drop_agent);
                }
            },

            if let Some(ref warning) = media_warning {
                div {
                    class: "mb-2 flex gap-2 px-2 py-1 bg-amber-900/20 border border-amber-700/40 rounded",
                    span { class: "text-amber-400 text-[10px]", "⚠" }
                    p { class: "text-[10px] text-amber-200/80 leading-relaxed", "{warning}" }
                }
            }

            if !files_snapshot.is_empty() {
                div {
                    class: "mb-2 flex flex-wrap gap-1.5",
                    for file in files_snapshot.iter() {
                        AttachmentChip {
                            key: "{file.local_id}",
                            file: file.clone(),
                            on_remove: move |local_id: usize| {
                                let id = aid.read().clone();
                                // One write guard: remove + strip must not re-acquire drafts.
                                let mut d = drafts.write();
                                if let Some(file) = d.remove_file(&id, local_id) {
                                    revoke_object_urls(&[file]);
                                }
                                let marker = format!("[attachment:{}]", local_id + 1);
                                let stripped = strip_marker(d.chat_text(&id), &marker);
                                if let Some(new_text) = stripped {
                                    d.set_chat_text(&id, new_text);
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
                    style: "min-height: {TEXTAREA_MIN_HEIGHT}px; max-height: {TEXTAREA_MAX_HEIGHT}px;{manual_height_style}",
                    placeholder: "Send message...",
                    value: "{draft_text}",
                    oninput: move |evt| {
                        let id = aid.read().clone();
                        drafts.write().set_chat_text(&id, evt.value());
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
                        // Esc only dismisses UI (STOP owns interrupts); window skips focus.
                        if evt.key() == Key::Escape {
                            evt.prevent_default();
                            apply_composer_escape(&mut ui.write());
                            return;
                        }
                        if evt.key() == Key::ArrowLeft {
                            prepare_ctrl_left(&textarea_id_for_keydown, evt.modifiers());
                        }
                        submit_composer_enter(&evt, do_send);
                    },
                }
                // Manual resize grip — top-right corner. Drag up to grow.
                div {
                    class: "absolute top-0 right-0 w-3 h-3 cursor-ns-resize opacity-40 hover:opacity-80",
                    title: "Drag to resize",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        evt.prevent_default();
                        let textarea_id = format!("textarea-{}", aid.read());
                        let current_h = element_by_id::<web_sys::HtmlElement>(&textarea_id)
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
                        // Saturn voice: Priority ON pops amber-tinted; OFF is mute ghost.
                        class: if is_priority {
                            "text-amber border-amber/60 bg-amber/15 hover:bg-amber/20"
                        } else {
                            "text-mute border-gray-700 hover:text-cream hover:border-mute/60"
                        },
                        onclick: move |_| {
                            let id = aid.read().clone();
                            let mut d = drafts.write();
                            let draft = d.chat_mut(&id);
                            draft.is_priority = !draft.is_priority;
                        },
                        if is_priority { "PRIORITY ON" } else { "PRIORITY" }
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
                    // Saturn voice: Send is gold when armed, mute ghost when not.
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

/// Writes a node's title into shared graph state (mirrored live by the card
/// header). No-op for an unknown id.
fn set_node_title(state: &mut GraphState, id: &str, name: &str) {
    if let Some(node) = state.nodes.get_mut(id) {
        node.title = name.to_string();
    }
}

/// Persists a draft named inline in the composer via `save_agent`, re-keying
/// it to a UUID. Blank title is a no-op; `naming` is closed here first so a
/// blur right after Enter doesn't double-fire.
fn commit_draft_name(
    mut naming: Signal<bool>,
    sig: crate::components::card::config::SaveSignals,
    mut toasts: Signal<ToastState>,
    id: String,
) {
    if !naming() {
        return;
    }
    naming.set(false);
    let is_empty = sig
        .graph
        .read()
        .nodes
        .get(&id)
        .map(|n| n.title.trim().is_empty())
        .unwrap_or(true);
    if is_empty {
        return;
    }
    let mut ui = sig.ui;
    wasm_bindgen_futures::spawn_local(async move {
        match crate::components::card::config::save_agent(sig, id).await {
            // Draft just created — focus the now-enabled chat composer.
            Ok(Some(new_id)) => {
                if let Ok(mut u) = ui.try_write() {
                    u.focus_composer = Some(new_id);
                }
            }
            Ok(None) => {}
            Err(msg) => {
                toasts.write().push(ToastKind::Error, msg);
            }
        }
    });
}

/// rAF-deferred focus of the draft-name entry once it mounts.
fn focus_draft_name(input_id: String) {
    next_frame(move || {
        if let Some(input) = element_by_id::<web_sys::HtmlInputElement>(&input_id) {
            let _ = input.focus();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AgentNode;
    use dioxus::dioxus_core::{ElementId, Mutation, Mutations};
    use dioxus::html::{Code, HasKeyboardData, KeyboardData, Location};

    struct EnterKey {
        shift: bool,
        composing: bool,
    }

    impl ModifiersInteraction for EnterKey {
        fn modifiers(&self) -> Modifiers {
            if self.shift {
                Modifiers::SHIFT
            } else {
                Modifiers::empty()
            }
        }
    }

    impl HasKeyboardData for EnterKey {
        fn key(&self) -> Key {
            Key::Enter
        }
        fn code(&self) -> Code {
            Code::Enter
        }
        fn location(&self) -> Location {
            Location::Standard
        }
        fn is_auto_repeating(&self) -> bool {
            false
        }
        fn is_composing(&self) -> bool {
            self.composing
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn enter(shift: bool, composing: bool) -> KeyboardEvent {
        Event::new(
            Rc::new(KeyboardData::new(EnterKey { shift, composing })),
            true,
        )
    }

    #[test]
    fn composing_enter_keeps_confirmation_native_and_only_plain_enter_sends() {
        let mut draft = "日本語".to_string();
        let mut sent = Vec::new();
        for (shift, composing) in [(false, true), (true, true), (true, false)] {
            let event = enter(shift, composing);
            submit_composer_enter(&event, || sent.push(std::mem::take(&mut draft)));
            assert!(event.default_action_enabled());
            assert_eq!(draft, "日本語");
            assert!(sent.is_empty());
        }
        let event = enter(false, false);
        submit_composer_enter(&event, || sent.push(std::mem::take(&mut draft)));
        assert!(!event.default_action_enabled());
        assert_eq!(sent, ["日本語"]);
        assert!(draft.is_empty());
    }

    #[derive(Clone, Copy)]
    struct ComposerControls {
        agent: Signal<String>,
        visible: Signal<bool>,
        drafts: Signal<DraftsState>,
        questions: Signal<AskUserState>,
    }

    fn composer_fixture(output: Rc<RefCell<Option<ComposerControls>>>) -> Element {
        let agent = use_signal(|| "a".to_string());
        let visible = use_signal(|| true);
        let drafts = use_context_provider(|| Signal::new(DraftsState::default()));
        let questions = use_context_provider(|| Signal::new(AskUserState::default()));
        use_context_provider(|| Signal::new(None::<web_sys::WebSocket>));
        use_context_provider(|| Signal::new(GraphState::default()));
        use_context_provider(|| Signal::new(UiState::default()));
        use_context_provider(|| Signal::new(crate::models::NodePositions::default()));
        use_context_provider(|| Signal::new(PendingSendsState::default()));
        use_context_provider(|| Signal::new(ToastState::default()));
        use_context_provider(|| Signal::new(TierModelsState::default()));
        use_context_provider(|| Signal::new(ModelsState::default()));
        use_context_provider(|| {
            Signal::new(CurrentUserState {
                user: Some(crate::models::User {
                    id: "alice".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        });
        *output.borrow_mut() = Some(ComposerControls {
            agent,
            visible,
            drafts,
            questions,
        });
        rsx! {
            if visible() {
                MessageInput { agent_id: agent() }
            }
        }
    }

    fn render_composer(dom: &mut VirtualDom) -> Mutations {
        // Keep browser-only effects queued; this fixture exercises VDOM ownership.
        dom.mark_dirty(ScopeId::ROOT);
        dom.render_immediate_to_vec()
    }

    fn editor_listeners(mutations: &Mutations) -> ElementId {
        let mut target = None;
        for event in ["paste", "dragover", "dragleave", "drop"] {
            let ids: Vec<_> = mutations
                .edits
                .iter()
                .filter_map(|edit| match edit {
                    Mutation::NewEventListener { name, id } if name == event => Some(*id),
                    _ => None,
                })
                .collect();
            assert_eq!(ids.len(), 1, "{event}: {mutations:?}");
            assert_eq!(*target.get_or_insert(ids[0]), ids[0]);
        }
        target.unwrap()
    }

    fn assert_editor_absent(dom: &VirtualDom, detached: ElementId) {
        assert!(!dioxus_ssr::render(dom).contains("message-input-"));
        for name in ["paste", "dragover", "dragleave", "drop"] {
            let event = Event::new(Rc::new(()), true);
            dom.runtime()
                .handle_event(name, event.clone().into_any(), detached);
            assert!(event.default_action_enabled());
        }
    }

    #[test]
    fn legacy_chat_tool_approval_takes_over_with_only_fixed_decisions() {
        let output = Rc::new(RefCell::new(None));
        let mut dom = VirtualDom::new_with_props(composer_fixture, output.clone());
        dom.rebuild_in_place();
        let mut controls = output.borrow().unwrap();
        dom.in_runtime(|| {
            let mut approval = q("approval");
            approval.question = "Read preview: <redacted>".into();
            approval.options = vec!["Ignored option".into()];
            approval.target_user = Some("alice".into());
            approval.purpose = Some(crate::models::TOOL_APPROVAL_PURPOSE.into());
            controls
                .questions
                .write()
                .upsert_for_user(approval, Some("alice"));
        });
        render_composer(&mut dom);
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Read preview: &#60;redacted&#62;"));
        assert!(html.contains(">Allow once</button>"));
        assert!(html.contains(">Deny</button>"));
        assert_eq!(html.matches("<button").count(), 2);
        assert!(!html.contains("Ignored option"));
        assert!(!html.contains("<textarea"));
    }

    #[test]
    fn editor_listeners_follow_takeover_defer_reopen_and_panel_remount() {
        let output = Rc::new(RefCell::new(None));
        let mut dom = VirtualDom::new_with_props(composer_fixture, output.clone());
        let initial = dom.rebuild_to_vec();
        let mut controls = output.borrow().unwrap();
        let mut detached = editor_listeners(&initial);
        for _ in 0..3 {
            dom.in_runtime(|| {
                let mut questions = controls.questions.write();
                questions.pending = vec![q("c1")];
                questions.deferred.clear();
            });
            render_composer(&mut dom);
            assert_editor_absent(&dom, detached);

            dom.in_runtime(|| {
                controls.questions.write().deferred.insert("c1".into());
            });
            detached = editor_listeners(&render_composer(&mut dom));
            assert!(dioxus_ssr::render(&dom).contains("message-input-a"));
            let unchanged = render_composer(&mut dom);
            assert!(!unchanged.edits.iter().any(|edit| matches!(
                edit,
                Mutation::NewEventListener { name, .. }
                    if ["paste", "dragover", "dragleave", "drop"].contains(&name.as_str())
            )));
        }
        dom.in_runtime(|| controls.visible.set(false));
        render_composer(&mut dom);
        assert_editor_absent(&dom, detached);
        dom.in_runtime(|| controls.visible.set(true));
        editor_listeners(&render_composer(&mut dom));
        assert!(dioxus_ssr::render(&dom).contains("message-input-a"));

        dom.in_runtime(|| {
            controls
                .drafts
                .write()
                .set_chat_text("a", "saved draft".into());
            controls.agent.set("b".into());
        });
        render_composer(&mut dom);
        assert!(dioxus_ssr::render(&dom).contains("message-input-b"));
        dom.in_runtime(|| controls.agent.set("a".into()));
        render_composer(&mut dom);
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("message-input-a"));
        assert!(html.contains("saved draft"));
    }

    #[test]
    fn ctrl_left_nudge_steps_only_before_trailing_newlines() {
        let ctrl = Modifiers::CONTROL;
        let cases = [
            ("alpha beta\n", 11, 11, ctrl, Some(10)),
            ("alpha beta\n\n", 12, 12, ctrl, Some(10)),
            // Intraline and document boundaries are left to the browser.
            ("alpha beta", 10, 10, ctrl, None),
            ("alpha beta", 0, 0, ctrl, None),
            // Other platform shortcuts and selections are not claimed.
            ("alpha beta\n", 11, 11, Modifiers::META, None),
            ("alpha beta\n", 11, 11, ctrl | Modifiers::SHIFT, None),
            ("alpha beta\n", 11, 11, ctrl | Modifiers::ALT, None),
            ("alpha beta\n", 6, 11, ctrl, None),
            // Offsets are the browser's UTF-16 units.
            ("😀 beta\n", 8, 8, ctrl, Some(7)),
        ];
        for (value, start, end, modifiers, expected) in cases {
            assert_eq!(
                ctrl_left_nudge(value, start, end, modifiers),
                expected,
                "{value:?} {start}..{end} {modifiers:?}"
            );
        }
    }

    #[test]
    fn local_draft_shows_the_naming_step_instead_of_chat() {
        let output = Rc::new(RefCell::new(None));
        let mut dom = VirtualDom::new_with_props(composer_fixture, output.clone());
        dom.rebuild_in_place();
        assert!(dioxus_ssr::render(&dom).contains("<textarea"));
        let mut controls = output.borrow().unwrap();
        dom.in_runtime(|| controls.agent.set("local-3".into()));
        render_composer(&mut dom);
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Name this agent to start chatting"), "{html}");
        assert!(!html.contains("<textarea"), "{html}");
    }

    #[test]
    fn set_node_title_writes_only_known_nodes() {
        let mut graph = GraphState::default();
        graph.nodes.insert(
            "local-1".to_string(),
            AgentNode::new("local-1".to_string(), "Keep".to_string(), None, None, None),
        );
        set_node_title(&mut graph, "local-99", "Nope");
        assert_eq!(graph.nodes.get("local-1").unwrap().title, "Keep");
        assert!(!graph.nodes.contains_key("local-99"));
        set_node_title(&mut graph, "local-1", "Scout");
        assert_eq!(graph.nodes.get("local-1").unwrap().title, "Scout");
    }

    fn q(cb: &str) -> PendingQuestion {
        PendingQuestion {
            agent_id: "a".into(),
            agent_title: "A".into(),
            callback_id: cb.into(),
            question: "?".into(),
            options: vec![],
            sub_questions: vec![],
            target_user: None,
            purpose: None,
            created_at: 0.0,
        }
    }

    #[test]
    fn question_appears_only_in_its_agent_chat_for_the_target_user() {
        let mut mine = q("mine");
        mine.target_user = Some("alice".into());
        let mut other_agent = q("other-agent");
        other_agent.agent_id = "b".into();
        let mut other_user = q("other-user");
        other_user.target_user = Some("alice".into());

        let pending = vec![mine, other_agent, other_user];
        let routed = questions_for_chat(&pending, "a", Some("alice"));
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].callback_id, "mine");
        assert!(questions_for_chat(&pending, "b", Some("alice"))
            .iter()
            .any(|question| question.callback_id == "other-agent"));
        assert!(questions_for_chat(&pending, "a", Some("alice"))
            .iter()
            .any(|question| question.callback_id == "other-user"));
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
        assert_eq!(active_question_index(&[], &HashSet::new()), None);
    }

    #[test]
    fn take_over_only_with_active_and_empty_or_forced() {
        assert!(should_take_over(true, true, false));
        assert!(should_take_over(true, false, true));
        assert!(!should_take_over(true, false, false));
        assert!(!should_take_over(false, true, true));
    }

    // Esc must only close the panel, never stop an executing agent.
    #[test]
    fn composer_escape_closes_open_panel() {
        let mut ui = UiState {
            agent_panel_open: true,
            sidebar_open: true,
            ..Default::default()
        };
        apply_composer_escape(&mut ui);
        assert!(!ui.agent_panel_open);
        assert!(!ui.sidebar_open);
    }

    #[test]
    fn composer_escape_dismisses_overlays_before_panel() {
        let mut ui = UiState {
            agent_panel_open: true,
            agent_launcher_open: true,
            creating_node: Some("agent"),
            sidebar_open: false,
            ..Default::default()
        };
        apply_composer_escape(&mut ui);
        assert!(!ui.agent_launcher_open);
        assert!(ui.agent_panel_open);
        apply_composer_escape(&mut ui);
        assert!(ui.creating_node.is_none());
        assert!(ui.agent_panel_open);
        apply_composer_escape(&mut ui);
        assert!(!ui.agent_panel_open);
    }

    #[test]
    fn composer_escape_noop_when_nothing_open() {
        let mut ui = UiState {
            agent_panel_open: false,
            sidebar_open: false,
            ..Default::default()
        };
        let before = ui.clone();
        apply_composer_escape(&mut ui);
        assert_eq!(ui, before);
    }
}
