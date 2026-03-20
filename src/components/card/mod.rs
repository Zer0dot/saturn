pub mod card_shell;
mod config;
pub mod effect_card;
mod header;
mod history;
mod message_input;
mod message_list;

use dioxus::prelude::*;

use crate::models::{GraphState, InboxMessage, InboxStreamState};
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

    // Don't show card for user node
    if agent_id == "user" {
        return rsx! {};
    }

    let node = match graph.read().nodes.get(&agent_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    let is_local = agent_id.starts_with("local-");
    let default_tab = if is_local { Tab::Config } else { Tab::History };
    let mut active_tab = use_signal(move || default_tab);

    // Track current agent to detect switches (component is reused, not remounted)
    let mut current_agent = use_signal(String::new);
    let mut inbox_messages = use_signal(Vec::<InboxMessage>::new);
    let mut inbox_loaded = use_signal(|| false);
    let mut inbox_stream = use_context::<Signal<InboxStreamState>>();

    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        active_tab.set(default_tab);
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

    let tab_class = |active: bool| -> &'static str {
        if active {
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
            div {
                class: "flex border-b border-gray-700 shrink-0",
                button {
                    class: tab_class(config_active),
                    onclick: move |_| active_tab.set(Tab::Config),
                    "Config"
                }
                button {
                    class: tab_class(history_active),
                    onclick: move |_| active_tab.set(Tab::History),
                    "History"
                }
                button {
                    class: tab_class(inbox_active),
                    onclick: move |_| active_tab.set(Tab::Inbox),
                    "Inbox"
                }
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
                MessageInput { agent_id: agent_id.clone() }
            }
        }
    }
}
