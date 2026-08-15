use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;
use crate::helpers::color::message_color;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::hooks::{call_if_mounted, use_mounted, use_tick};
use crate::models::{
    CurrentUserState, InboxMessage, MessageType, ToastKind, ToastState, UsersState,
};
use crate::net::api;

#[component]
pub fn MessageList(messages: Vec<InboxMessage>, agent_id: String) -> Element {
    let t = use_tick(10_000);
    let mut show_clear_modal = use_signal(|| false);

    // Dioxus reuses this instance across agent switches; without resetting,
    // agent A's open modal would carry over and Clear the wrong inbox.
    let mut current_agent = use_signal(String::new);
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        show_clear_modal.set(false);
    }

    // Best-effort preview; may go stale if a row processes before the click —
    // the response toast always carries the authoritative final counts.
    let (unprocessed_count, callback_request_count) = {
        let mut unprocessed = 0u32;
        let mut callbacks = 0u32;
        for m in &messages {
            if !m.processed {
                unprocessed += 1;
                if matches!(m.msg_type, MessageType::CallbackRequest) {
                    callbacks += 1;
                }
            }
        }
        (unprocessed, callbacks)
    };
    let total_count = messages.len() as u32;

    rsx! {
        div {
            class: "flex flex-col h-full",
            // Header strip hidden when nothing to clear; count shows blast radius upfront.
            if unprocessed_count > 0 {
                div {
                    class: "shrink-0 flex items-center justify-between px-2 py-1.5 border-b border-gray-700 bg-gray-800/50",
                    span {
                        class: "text-[10px] text-gray-400 uppercase tracking-wide",
                        // Show pending/total: processed messages stay rendered, greyed out.
                        if total_count > unprocessed_count {
                            "{unprocessed_count} pending of {total_count}"
                        } else {
                            "{unprocessed_count} pending"
                        }
                    }
                    button {
                        class: "text-xs px-2 py-0.5 bg-gray-700 hover:bg-red-700 text-gray-300 hover:text-white rounded transition-colors",
                        title: "Drain all unprocessed messages from this inbox",
                        onclick: move |_| show_clear_modal.set(true),
                        "Clear all"
                    }
                }
            }
            div {
                class: "flex-1 overflow-y-auto p-2",
                if messages.is_empty() {
                    p { class: "text-xs text-gray-500 text-center py-4", "No messages" }
                }
                for msg in messages {
                    MessageRow {
                        key: "{msg.id}",
                        msg: msg.clone(),
                        agent_id: agent_id.clone(),
                        tick: t,
                    }
                }
            }
        }
        if show_clear_modal() {
            ClearInboxModal {
                agent_id: agent_id.clone(),
                unprocessed_count,
                callback_request_count,
                on_close: move |_| show_clear_modal.set(false),
            }
        }
    }
}

/// Confirm modal for "Clear all"; spins during the API call. Dismissal
/// (Cancel/Esc/backdrop) is gated on `clearing()` so it can't unmount mid-cascade.
/// Toast carries the authoritative counts; rows drop via SSE `message.deleted`.
#[component]
fn ClearInboxModal(
    agent_id: String,
    unprocessed_count: u32,
    callback_request_count: u32,
    on_close: EventHandler<()>,
) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut clearing = use_signal(|| false);
    let mounted = use_mounted();

    rsx! {
        ModalBackdrop {
            on_close: move |_| {
                if !clearing() {
                    on_close.call(());
                }
            },
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg p-5 max-w-md w-full mx-4 shadow-xl",
                h3 {
                    class: "text-base font-bold text-white mb-2",
                    "Clear inbox?"
                }
                p {
                    class: "text-sm text-gray-300 mb-3",
                    "This deletes "
                    // Plural "s" must be inside the styled span or it renders grey.
                    span {
                        class: "text-white font-medium",
                        "{unprocessed_count} pending message"
                        if unprocessed_count != 1 { "s" }
                    }
                    "."
                }
                if callback_request_count > 0 {
                    p {
                        class: "text-xs text-gray-400 mb-4",
                        span {
                            class: "text-amber-400 font-medium",
                            "{callback_request_count} pending callback"
                            if callback_request_count != 1 { "s" }
                        }
                        " will fail — askers get notified and ephemeral forks may auto-terminate."
                    }
                } else {
                    p {
                        class: "text-xs text-gray-400 mb-4",
                        "No pending callbacks — nothing else will be affected."
                    }
                }
                div {
                    class: "flex justify-end gap-2",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-700 hover:bg-gray-600 text-white rounded disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: clearing(),
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-red-700 hover:bg-red-600 text-white rounded font-medium disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: clearing(),
                        onclick: move |_| {
                            if clearing() { return; }
                            clearing.set(true);
                            let id = agent_id.clone();
                            let mounted = mounted.clone();
                            wasm_bindgen_futures::spawn_local(async move {
                                let result = api::clear_inbox(&id).await;
                                // try_write: modal may have unmounted via an agent switch
                                // before the response arrived.
                                if let Ok(mut c) = clearing.try_write() {
                                    *c = false;
                                }
                                match result {
                                    Ok(resp) => {
                                        let mut parts = vec![format!(
                                            "Cleared {} message{}",
                                            resp.deleted,
                                            if resp.deleted == 1 { "" } else { "s" },
                                        )];
                                        if resp.callbacks_failed > 0 {
                                            parts.push(format!(
                                                "{} callback{} failed",
                                                resp.callbacks_failed,
                                                if resp.callbacks_failed == 1 { "" } else { "s" },
                                            ));
                                        }
                                        if resp.auto_terminated_forks > 0 {
                                            parts.push(format!(
                                                "{} fork{} terminated",
                                                resp.auto_terminated_forks,
                                                if resp.auto_terminated_forks == 1 { "" } else { "s" },
                                            ));
                                        }
                                        toasts.write().push(ToastKind::Info, parts.join(" — "));
                                        call_if_mounted(&mounted, on_close, ());
                                    }
                                    Err(e) => {
                                        report_api_error(&mut toasts, "Clear inbox", e);
                                        call_if_mounted(&mounted, on_close, ());
                                    }
                                }
                            });
                        },
                        if clearing() {
                            span { class: "inline-block animate-spin mr-1", "⟳" }
                            "Clearing…"
                        } else {
                            "Clear all"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn MessageRow(msg: InboxMessage, agent_id: String, tick: u64) -> Element {
    let mut expanded = use_signal(|| false);
    let _ = tick; // triggers re-render so relative_time recomputes

    // Sender label: UsersState (users) → raw id (agents) → current user (fallback).
    let current_user = use_context::<Signal<CurrentUserState>>();
    let users_state = use_context::<Signal<UsersState>>();
    let graph = use_context::<Signal<crate::models::GraphState>>();
    let from_label = match msg.sender_id() {
        Some(id) => users_state
            .read()
            .users
            .get(id)
            .map(|u| u.display_name.clone())
            .or_else(|| graph.read().nodes.get(id).map(|n| n.title.clone()))
            .unwrap_or_else(|| id[..8.min(id.len())].to_string()),
        None => current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| "user".to_string()),
    };
    // Urgent messages keep the old "priority" badge regardless of type.
    let type_label = if msg.urgency.is_priority() {
        "priority"
    } else {
        msg.msg_type.label()
    };
    let type_color = message_color(&msg.msg_type, msg.urgency);
    let time_str = relative_time(msg.created_at as f64);

    let content = if expanded() {
        msg.payload.clone()
    } else {
        truncate_text(&msg.payload, 80)
    };

    let is_truncated = msg.payload.len() > 80;
    let msg_id = msg.id.clone();
    let aid = agent_id.clone();

    let mut toasts = use_context::<Signal<ToastState>>();
    // Per-row delete state: disabled+spinning until SSE drains the row,
    // or restored to clickable if the API call errors.
    let mut deleting = use_signal(|| false);
    let is_callback_req = matches!(msg.msg_type, MessageType::CallbackRequest);
    let delete_title = if is_callback_req {
        "Delete this message (will fail the asker's callback)"
    } else {
        "Delete this message"
    };

    rsx! {
        div {
            class: "mb-2 p-2 bg-gray-800 rounded text-xs",
            div {
                class: "flex items-center justify-between mb-1",
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-gray-300 font-medium", "{from_label}" }
                    span {
                        class: "px-1 py-0.5 rounded text-white",
                        style: "background-color: {type_color}; font-size: 9px;",
                        "{type_label}"
                    }
                }
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-gray-500", "{time_str}" }
                    // Disabled+spinning in-flight so a double-click can't fire a second
                    // DELETE that 404s once the row is already gone server-side.
                    if !msg.processed {
                        button {
                            class: "text-gray-400 hover:text-red-500 hover:bg-gray-700 rounded px-1.5 py-0.5 leading-none transition-colors text-sm disabled:opacity-60 disabled:cursor-not-allowed disabled:hover:bg-transparent disabled:hover:text-gray-400",
                            disabled: deleting(),
                            title: if deleting() { "Deleting…" } else { delete_title },
                            "aria-label": if deleting() { "Deleting…" } else { delete_title },
                            onclick: move |_| {
                                if deleting() {
                                    return;
                                }
                                deleting.set(true);
                                let id = msg_id.clone();
                                let agent = aid.clone();
                                wasm_bindgen_futures::spawn_local(async move {
                                    if let Err(e) = api::delete_message(&agent, &id).await {
                                        // Reset for retry; success drops row via SSE.
                                        if let Ok(mut d) = deleting.try_write() {
                                            *d = false;
                                        }
                                        report_api_error(&mut toasts, "Delete message", e);
                                    }
                                });
                            },
                            // animate-spin needs a block child to rotate on center.
                            if deleting() {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "✕"
                            }
                        }
                    }
                }
            }
            p {
                class: "text-gray-400 break-words",
                onclick: move |_| {
                    if is_truncated {
                        let current = expanded();
                        expanded.set(!current);
                    }
                },
                cursor: if is_truncated { "pointer" } else { "default" },
                "{content}"
            }
        }
    }
}
