//! Debug section at the bottom of the Integrations tab: the open agent's live
//! ephemeral forks (ask responders, skill scouts, user-ask forks), each with a
//! confirm-first terminate. Hidden entirely when the agent has none, so it
//! never crowds the tab.

use std::collections::HashMap;

use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{AgentNode, AgentStatus, GraphState, ToastState};
use crate::net::api;

/// The open agent's ephemeral forks: nodes whose `ephemeral_parent_id` is
/// `parent_id`, excluding terminated ones (the SSE removal path drops those from
/// the graph anyway), sorted by title for a stable list.
fn forks_of(nodes: &HashMap<String, AgentNode>, parent_id: &str) -> Vec<AgentNode> {
    let mut forks: Vec<AgentNode> = nodes
        .values()
        .filter(|n| {
            n.ephemeral_parent_id.as_deref() == Some(parent_id)
                && !matches!(n.status, AgentStatus::Terminated)
        })
        .cloned()
        .collect();
    forks.sort_by(|a, b| a.title.cmp(&b.title));
    forks
}

#[component]
pub fn EphemeralForksSection(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    // Reading the graph subscribes us, so forks appear/dissolve live.
    let forks = forks_of(&graph.read().nodes, &agent_id);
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

    let dot_color = match status {
        AgentStatus::Executing => "#e89a3c",
        AgentStatus::Errored => "#ff9a3c",
        AgentStatus::Idle => "#ede4c8",
        AgentStatus::Terminated => "#7c8699",
    };
    let short_id = id.chars().take(8).collect::<String>();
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
                                // On success the row disappears when the SSE
                                // `agent.terminated` removes the fork from the
                                // graph (which also fires the dust burst from the
                                // node's position) — so we never optimistically
                                // remove it here. On error, re-enable the row.
                                if let Err(e) = api::terminate_agent(&id).await {
                                    report_api_error(&mut toasts, "Terminate fork", e);
                                    let _ = terminating.try_write().map(|mut t| *t = false);
                                    let _ = confirming.try_write().map(|mut c| *c = false);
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
    fn forks_of_filters_by_parent_and_excludes_non_forks() {
        let mut nodes = HashMap::new();
        nodes.insert("p".into(), node("p", "Parent", None)); // persistent, not a fork
        nodes.insert("f1".into(), node("f1", "Zeta", Some("p")));
        nodes.insert("f2".into(), node("f2", "Alpha", Some("p")));
        nodes.insert("other".into(), node("other", "OtherFork", Some("q"))); // different parent
                                                                             // Only this parent's forks, sorted by title (Alpha before Zeta).
        let ids: Vec<String> = forks_of(&nodes, "p").into_iter().map(|f| f.id).collect();
        assert_eq!(ids, vec!["f2".to_string(), "f1".to_string()]);
    }

    #[test]
    fn forks_of_excludes_terminated() {
        let mut nodes = HashMap::new();
        let mut dead = node("f1", "Dead", Some("p"));
        dead.status = AgentStatus::Terminated;
        nodes.insert("f1".into(), dead);
        nodes.insert("f2".into(), node("f2", "Live", Some("p")));
        let forks = forks_of(&nodes, "p");
        assert_eq!(forks.len(), 1);
        assert_eq!(forks[0].id, "f2");
    }

    #[test]
    fn forks_of_empty_when_no_children() {
        let mut nodes = HashMap::new();
        nodes.insert("p".into(), node("p", "Parent", None));
        assert!(forks_of(&nodes, "p").is_empty());
    }
}
