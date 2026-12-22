//! Integrations-tab debug section listing the open agent's live ephemeral
//! forks with confirm-first terminate; hidden when the agent has none.

use std::collections::HashMap;

use dioxus::prelude::*;

use crate::helpers::color::node_fill;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::short_id;
use crate::helpers::hooks::set_if_mounted;
use crate::models::{AgentNode, AgentStatus, GraphState, ToastState};
use crate::net::api;

/// Nodes whose `ephemeral_parent_id` is `parent_id`, excluding terminated
/// ones, sorted by title for a stable list.
fn forks_of<'a>(nodes: &'a HashMap<String, AgentNode>, parent_id: &str) -> Vec<&'a AgentNode> {
    let mut forks: Vec<&AgentNode> = nodes
        .values()
        .filter(|n| {
            n.ephemeral_parent_id.as_deref() == Some(parent_id)
                && !matches!(n.status, AgentStatus::Terminated)
        })
        .collect();
    forks.sort_by(|a, b| a.title.cmp(&b.title));
    forks
}

#[component]
pub fn EphemeralForksSection(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    // Reading the graph subscribes us, so forks appear/dissolve live.
    let graph = graph.read();
    let forks = forks_of(&graph.nodes, &agent_id);
    if forks.is_empty() {
        return rsx! {};
    }
    rsx! {
        div {
            class: "mt-4 pt-3 border-t border-gray-700/60",
            div {
                class: "font-mono text-[10px] text-mute font-bold mb-1",
                style: "letter-spacing: 0.18em;",
                "EPHEMERAL FORKS \u{00B7} {forks.len()}"
            }
            p {
                class: "text-[10px] text-mute/60 mb-2 leading-relaxed",
                "Transient one-turn agents (asks, skill scouts). Terminating one fails its pending callback. Debugging only."
            }
            div {
                class: "flex flex-col gap-1.5",
                for fork in forks.iter() {
                    ForkRow {
                        key: "{fork.id}",
                        id: fork.id.clone(),
                        title: fork.title.clone(),
                        status: fork.status.clone(),
                    }
                }
            }
        }
    }
}

#[component]
fn ForkRow(id: String, title: String, status: AgentStatus) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut confirming = use_signal(|| false);
    let mut terminating = use_signal(|| false);

    let dot_color = node_fill(&status);
    let short_id = short_id(&id).to_string();
    let term_id = id.clone();

    rsx! {
        div {
            class: "flex items-center gap-2 px-2 py-1.5 border border-gray-700 rounded-sm",
            span {
                class: "shrink-0 inline-block w-1.5 h-1.5",
                style: "border-radius: 50%; background-color: {dot_color};",
            }
            span { class: "text-xs text-cream/90 truncate flex-1", "{title}" }
            span { class: "font-mono text-[10px] text-mute/50 shrink-0", "{short_id}" }

            if confirming() {
                div {
                    class: "flex items-center gap-1 shrink-0",
                    span {
                        class: "font-mono text-[10px] font-bold",
                        style: "letter-spacing: 0.12em; color: #ff9a3c;",
                        if terminating() { "\u{2026}" } else { "TERMINATE?" }
                    }
                    button {
                        class: "font-mono text-[10px] font-bold px-1.5 py-0.5 text-bg cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed",
                        style: "letter-spacing: 0.12em; border-radius: 2px; background-color: #ff9a3c;",
                        disabled: terminating(),
                        onclick: move |_| {
                            if terminating() {
                                return;
                            }
                            terminating.set(true);
                            let id = term_id.clone();
                            wasm_bindgen_futures::spawn_local(async move {
                                // No optimistic removal — SSE `agent.terminated` drops the
                                // row (dust burst); on error, re-enable the row.
                                if let Err(e) = api::terminate_agent(&id).await {
                                    report_api_error(&mut toasts, "Terminate fork", e);
                                    set_if_mounted(terminating, false);
                                    set_if_mounted(confirming, false);
                                }
                            });
                        },
                        "YES"
                    }
                    button {
                        class: "font-mono text-[10px] font-bold px-1.5 py-0.5 border border-gray-700 text-mute hover:text-cream cursor-pointer transition-colors disabled:opacity-50",
                        style: "letter-spacing: 0.12em; border-radius: 2px;",
                        disabled: terminating(),
                        onclick: move |_| confirming.set(false),
                        "NO"
                    }
                }
            } else {
                button {
                    class: "font-mono text-[10px] font-bold px-2 py-0.5 border border-gray-700 text-mute hover:text-hot hover:border-hot/50 cursor-pointer transition-colors shrink-0",
                    style: "letter-spacing: 0.12em; border-radius: 2px;",
                    title: "Terminate this fork",
                    onclick: move |_| confirming.set(true),
                    "TERMINATE"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, title: &str, parent: Option<&str>) -> AgentNode {
        AgentNode::new(
            id.into(),
            title.into(),
            None,
            None,
            parent.map(|p| p.to_string()),
        )
    }

    #[test]
    fn forks_of_lists_live_children_of_one_parent_by_title() {
        let mut dead = node("f3", "Dead", Some("p"));
        dead.status = AgentStatus::Terminated;
        let nodes: HashMap<_, _> = [
            node("p", "Parent", None),
            node("f1", "Zeta", Some("p")),
            node("f2", "Alpha", Some("p")),
            node("other", "OtherFork", Some("q")),
            dead,
        ]
        .into_iter()
        .map(|n| (n.id.clone(), n))
        .collect();
        let ids: Vec<&str> = forks_of(&nodes, "p")
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(ids, ["f2", "f1"]);
        assert!(forks_of(&nodes, "f1").is_empty());
    }
}
