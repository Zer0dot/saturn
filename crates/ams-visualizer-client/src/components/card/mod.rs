pub mod card_shell;
mod config;
pub mod effect_card;
mod header;
mod history;
mod message_input;
mod message_list;

use dioxus::prelude::*;

use crate::models::{GraphState, InboxMessage, InboxStreamState, PresenceState, UiState};
use crate::net::api;
use card_shell::CardShell;
use config::ConfigView;
use header::CardHeader;
use history::HistoryView;
use message_input::MessageInput;
use message_list::MessageList;

#[derive(Clone, Copy, PartialEq)]
enum Tab { Config, History, Inbox }

/// Agent card overlay, positioned relative to the given agent node.
#[component]
pub fn AgentCard(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();

    let node = match graph.read().nodes.get(&agent_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    let mut ui = use_context::<Signal<UiState>>();

    let is_local = agent_id.starts_with("local-");
    let persisted_tab = ui.read().card_tabs.get(&agent_id).cloned();
    let initial_tab = match persisted_tab.as_deref() {
        Some("config") => Tab::Config,
        Some("chat") => Tab::History,
        Some("inbox") => Tab::Inbox,
        _ => {
            // Persist the default tab so it survives remount from ID replacement
            let tab = if is_local { Tab::Config } else { Tab::History };
            let tab_str = if is_local { "config" } else { "chat" };
            ui.write().card_tabs.insert(agent_id.clone(), tab_str.to_string());
            tab
        }
    };
    let mut active_tab = use_signal(move || initial_tab);

    // Track current agent to detect switches (component is reused, not remounted)
    let mut current_agent = use_signal(String::new);
    let mut inbox_messages = use_signal(Vec::<InboxMessage>::new);
    let mut inbox_loaded = use_signal(|| false);
    let mut inbox_stream = use_context::<Signal<InboxStreamState>>();

    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        // Don't reset active_tab — preserves tab across ID replacement
        // (local-N → UUID) and genuine agent switches
        inbox_messages.set(Vec::new());
        inbox_loaded.set(false);
    }

    // Initial inbox fetch (once per agent)
    let _inbox_fetch = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || inbox_loaded() {
                return;
            }
            match api::fetch_inbox(&id).await {
                Ok(mut msgs) => {
                    msgs.reverse();
                    inbox_messages.set(msgs);
                    inbox_loaded.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("fetch_inbox failed: {e}").into());
                }
            }
        }
    });

    // Drain SSE inbox buffer: new messages + processed markers
    let aid_inbox = agent_id.clone();
    use_effect(move || {
        let buf_new = inbox_stream.read().new_messages.clone();
        let buf_proc = inbox_stream.read().processed_ids.clone();
        if (buf_new.is_empty() && buf_proc.is_empty()) || !inbox_loaded() {
            return;
        }

        let current = inbox_messages.read().clone();
        let new_msgs: Vec<InboxMessage> = buf_new
            .iter()
            .filter(|(to, msg)| to == &aid_inbox && !current.iter().any(|m| m.id == msg.id))
            .map(|(_, msg)| msg.clone())
            .collect();

        if buf_new.iter().any(|(to, _)| to == &aid_inbox) {
            inbox_stream.write().new_messages.retain(|(to, _)| to != &aid_inbox);
        }

        if !new_msgs.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in new_msgs {
                msgs.insert(0, msg);
            }
        }

        let proc_ids: Vec<String> = buf_proc
            .iter()
            .filter(|(agent, _)| agent == &aid_inbox)
            .map(|(_, id)| id.clone())
            .collect();

        if buf_proc.iter().any(|(agent, _)| agent == &aid_inbox) {
            inbox_stream.write().processed_ids.retain(|(agent, _)| agent != &aid_inbox);
        }

        if !proc_ids.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in msgs.iter_mut() {
                if proc_ids.contains(&msg.id) {
                    msg.processed = true;
                }
            }
        }
    });

    let messages: Vec<InboxMessage> = inbox_messages.read().clone();
    let status = node.status.clone();

    let current_tab = active_tab();
    let config_active = current_tab == Tab::Config;
    let history_active = current_tab == Tab::History;
    let inbox_active = current_tab == Tab::Inbox;

    let tab_class = |active: bool, disabled: bool| -> &'static str {
        if disabled {
            "flex-1 py-1.5 text-xs font-medium text-center text-gray-600 border-b-2 border-transparent cursor-not-allowed"
        } else if active {
            "flex-1 py-1.5 text-xs font-medium text-center text-white border-b-2 border-blue-500"
        } else {
            "flex-1 py-1.5 text-xs font-medium text-center text-gray-400 hover:text-gray-200 border-b-2 border-transparent cursor-pointer"
        }
    };

    let node_x = node.x;
    let node_y = node.y;

    rsx! {
        CardShell {
            card_id: agent_id.clone(),
            node_x: node_x,
            node_y: node_y,
            CardHeader {
                title: node.title.clone(),
                role: node.role.clone().unwrap_or_default(),
                status: status,
                workstream: node.workstream.clone(),
                agent_id: agent_id.clone(),
                compacting: node.compacting,
                interrupted: node.interrupted,
            }
            // Tab bar
            {
                let tab_aid_1 = agent_id.clone();
                let tab_aid_2 = agent_id.clone();
                let tab_aid_3 = agent_id.clone();
                rsx! { div {
                class: "flex border-b border-gray-700 shrink-0",
                button {
                    class: tab_class(config_active, false),
                    onclick: move |_| {
                        active_tab.set(Tab::Config);
                        ui.write().card_tabs.insert(tab_aid_1.clone(), "config".to_string());
                    },
                    "Config"
                }
                button {
                    class: tab_class(history_active, is_local),
                    disabled: is_local,
                    onclick: move |_| {
                        if !is_local {
                            active_tab.set(Tab::History);
                            ui.write().card_tabs.insert(tab_aid_2.clone(), "chat".to_string());
                        }
                    },
                    "Chat"
                }
                button {
                    class: tab_class(inbox_active, is_local),
                    disabled: is_local,
                    onclick: move |_| {
                        if !is_local {
                            active_tab.set(Tab::Inbox);
                            ui.write().card_tabs.insert(tab_aid_3.clone(), "inbox".to_string());
                        }
                    },
                    "Inbox"
                }
            } }
            }
            // Tab content
            div {
                class: "flex-1 overflow-hidden",
                if config_active {
                    ConfigView { agent_id: agent_id.clone() }
                }
                if history_active {
                    HistoryView { agent_id: agent_id.clone() }
                }
                if inbox_active {
                    MessageList { messages: messages, agent_id: agent_id.clone() }
                }
            }
            if !config_active {
                TypingIndicator { agent_id: agent_id.clone() }
                MessageInput { agent_id: agent_id.clone() }
            }
        }
    }
}

/// Shows "Alice is typing…" when remote users are typing in this agent's chatbox.
#[component]
fn TypingIndicator(agent_id: String) -> Element {
    let presence = use_context::<Signal<PresenceState>>();
    let now = js_sys::Date::now();

    let p = presence.read();
    let typers: Vec<_> = p
        .typing
        .get(&agent_id)
        .map(|users| {
            users
                .values()
                .filter(|info| info.expires_at > now)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    drop(p);

    if typers.is_empty() {
        return rsx! {};
    }

    let label = if typers.len() == 1 {
        format!("{} is typing", typers[0].display_name)
    } else {
        let names: Vec<_> = typers.iter().map(|t| t.display_name.as_str()).collect();
        format!("{} are typing", names.join(", "))
    };

    let color = typers[0].color.clone();

    rsx! {
        div {
            class: "px-3 py-1 text-[10px] italic",
            style: "color: {color};",
            "{label}…"
        }
    }
}
