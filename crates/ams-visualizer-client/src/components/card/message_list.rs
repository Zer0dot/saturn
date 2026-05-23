use dioxus::prelude::*;

use crate::helpers::color::message_type_color;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::hooks::use_tick;
use crate::models::{CurrentUserState, InboxMessage, MessageType, ToastState, UsersState};
use crate::net::api;

#[component]
pub fn MessageList(messages: Vec<InboxMessage>, agent_id: String) -> Element {
    let t = use_tick(10_000);

    rsx! {
        div {
            class: "h-full overflow-y-auto p-2",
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
}

#[component]
fn MessageRow(msg: InboxMessage, agent_id: String, tick: u64) -> Element {
    let mut expanded = use_signal(|| false);
    let _ = tick; // triggers re-render so relative_time recomputes

    // Resolve sender label: look up the sender id in UsersState first
    // (covers human users), fall back to the raw id (covers agents), then
    // to the current user's name as a last resort.
    let current_user = use_context::<Signal<CurrentUserState>>();
    let users_state = use_context::<Signal<UsersState>>();
    let graph = use_context::<Signal<crate::models::GraphState>>();
    let from_label = match msg.sender_id() {
        Some(id) => {
            // Check users first (human senders), then agents (graph nodes)
            users_state
                .read()
                .users
                .get(id)
                .map(|u| u.display_name.clone())
                .or_else(|| {
                    graph.read().nodes.get(id).map(|n| n.title.clone())
                })
                .unwrap_or_else(|| id[..8.min(id.len())].to_string())
        }
        None => current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| "user".to_string()),
    };
    let type_label = msg.msg_type.label();
    let type_color = message_type_color(&msg.msg_type);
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
    // Per-row in-flight delete state. Disables the button + shows a spinner
    // until the SSE event drains the row out (Ok path) or the API errors
    // and we restore the clickable state (Err path).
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
            // Header row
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
                    // Delete button for unprocessed messages. Disabled +
                    // spinning while the API call is in-flight so a frantic
                    // double-click can't issue a second DELETE that 404s
                    // after the first one already removed the row server-side.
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
                                        // Restore clickable state so the user
                                        // can retry. Success path: SSE
                                        // `message.deleted` arrives → drain
                                        // removes the whole row → this signal
                                        // is dropped with the component.
                                        deleting.set(false);
                                        report_api_error(&mut toasts, "Delete message", e);
                                    }
                                });
                            },
                            // animate-spin needs a block-level child to rotate
                            // around its center. Inline-block on a span keeps
                            // the glyph compact.
                            if deleting() {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "✕"
                            }
                        }
                    }
                }
            }
            // Content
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
