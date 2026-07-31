//! One-action menu beside the box-select drag-end corner: Delete for any live
//! selection (mixed included), Restore when every selected agent is terminated.

use std::collections::HashSet;

use dioxus::prelude::*;

use crate::models::{
    menu_action, AgentStatus, BoxMenuAction, BoxSelectState, GraphState, MenuSide, ToastKind,
    ToastState,
};

#[component]
pub fn BoxSelectMenu() -> Element {
    let mut box_select = use_context::<Signal<BoxSelectState>>();
    let graph = use_context::<Signal<GraphState>>();
    let toasts = use_context::<Signal<ToastState>>();

    let bs = box_select.read();
    let Some(menu) = bs.menu.clone() else {
        return rsx! {};
    };
    let selected: Vec<String> = bs.selected.iter().cloned().collect();
    drop(bs);

    // Re-derived from graph each render so SSE status flips while the menu is
    // open keep the label honest; a fully-vanished selection renders nothing.
    let statuses: Vec<AgentStatus> = {
        let graph_r = graph.read();
        selected
            .iter()
            .filter_map(|id| graph_r.nodes.get(id).map(|n| n.status.clone()))
            .collect()
    };
    let Some(action) = menu_action(statuses.iter()) else {
        return rsx! {};
    };

    let (label, color) = match action {
        BoxMenuAction::Delete => ("DELETE", "#ef4444"),
        BoxMenuAction::Restore => ("RESTORE", "#e89a3c"),
    };
    let translate = match menu.side {
        MenuSide::Right => "translate(10px, -50%)",
        MenuSide::Left => "translate(calc(-100% - 10px), -50%)",
    };

    rsx! {
        div {
            class: "absolute pointer-events-auto",
            style: "left: {menu.x}px; top: {menu.y}px; transform: {translate}; \
                    background-color: rgba(20,26,36,0.92); backdrop-filter: blur(8px); \
                    border: 1px solid var(--border); border-radius: 2px;",
            button {
                class: "px-3 py-1.5 cursor-pointer hover:brightness-125",
                style: "color: {color}; font-family: 'JetBrains Mono', monospace; \
                        font-size: 10px; letter-spacing: 0.12em;",
                onclick: move |_| {
                    // Re-filter at click time: only graph-present agents in the
                    // action's source state (SSE may have flipped/removed some).
                    let targets: Vec<String> = {
                        let graph_r = graph.read();
                        selected
                            .iter()
                            .filter(|id| {
                                graph_r.nodes.get(id.as_str()).is_some_and(|n| {
                                    let terminated =
                                        matches!(n.status, AgentStatus::Terminated);
                                    match action {
                                        BoxMenuAction::Delete => !terminated,
                                        BoxMenuAction::Restore => terminated,
                                    }
                                })
                            })
                            .cloned()
                            .collect()
                    };
                    box_select.write().clear();
                    let mut toasts_c = toasts;
                    wasm_bindgen_futures::spawn_local(async move {
                        let mut errors = Vec::new();
                        for id in targets {
                            let result = match action {
                                BoxMenuAction::Delete => {
                                    crate::net::api::terminate_agent(&id).await
                                }
                                BoxMenuAction::Restore => crate::net::api::restore_agent(&id).await,
                            };
                            if let Err(e) = result {
                                errors.push(e);
                            }
                        }
                        for msg in batch_error_messages(action, &errors) {
                            toasts_c.write().push(ToastKind::Error, msg);
                        }
                    });
                },
                "{label}"
            }
        }
    }
}

/// Batch failures → unique toast messages: drops already-in-desired-state 409s
/// (raced SSE) and collapses duplicates so a near-cap restore toasts once.
fn batch_error_messages(action: BoxMenuAction, errors: &[String]) -> Vec<String> {
    let benign = match action {
        BoxMenuAction::Delete => "already_terminated",
        BoxMenuAction::Restore => "not_terminated",
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for e in errors {
        if e.contains(benign) {
            continue;
        }
        let msg = match action {
            BoxMenuAction::Delete => format!("Delete failed: {e}"),
            BoxMenuAction::Restore => crate::net::api::restore_error_message(e),
        };
        if seen.insert(msg.clone()) {
            out.push(msg);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_terminated_delete_failures_are_silent() {
        let errors = ["terminate_agent returned 409: already_terminated".to_string()];
        assert!(batch_error_messages(BoxMenuAction::Delete, &errors).is_empty());
    }

    #[test]
    fn real_delete_failures_toast_with_the_error() {
        let errors = ["terminate_agent returned 500: boom".to_string()];
        let msgs = batch_error_messages(BoxMenuAction::Delete, &errors);
        assert_eq!(
            msgs,
            vec!["Delete failed: terminate_agent returned 500: boom".to_string()]
        );
    }

    #[test]
    fn already_live_restore_failures_are_silent() {
        let errors = ["restore_agent returned 409: not_terminated".to_string()];
        assert!(batch_error_messages(BoxMenuAction::Restore, &errors).is_empty());
    }

    #[test]
    fn duplicate_cap_failures_collapse_to_one_toast() {
        let cap = "restore_agent returned 429: agent_cap_reached".to_string();
        let msgs = batch_error_messages(BoxMenuAction::Restore, &[cap.clone(), cap.clone(), cap]);
        assert_eq!(
            msgs,
            vec!["Agent cap reached — terminate an agent to make room.".to_string()]
        );
    }

    #[test]
    fn distinct_failures_each_get_a_toast() {
        let errors = [
            "restore_agent returned 409: name_collision".to_string(),
            "restore_agent returned 500: boom".to_string(),
        ];
        let msgs = batch_error_messages(BoxMenuAction::Restore, &errors);
        assert_eq!(msgs.len(), 2);
        assert!(msgs[0].contains("live agent now has that name"));
        assert!(msgs[1].contains("Restore failed"));
    }
}
