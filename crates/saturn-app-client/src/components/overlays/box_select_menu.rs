//! One-action menu beside the box-select drag-end corner: Delete for any live
//! selection (mixed included), Restore when every selected agent is terminated.

use std::collections::HashSet;

use dioxus::prelude::*;

use crate::helpers::removal::{delete_confirms_removal, remove_agent_node, RemovalCtx};
use crate::models::{
    delete_partition, menu_action, AgentStatus, BoxMenuAction, BoxSelectState, DraftsState,
    GraphState, MenuSide, NodePositions, ParticleState, SimState, ToastKind, ToastState, UiState,
    WorkstreamState,
};

#[component]
pub fn BoxSelectMenu() -> Element {
    let mut box_select = use_context::<Signal<BoxSelectState>>();
    let graph = use_context::<Signal<GraphState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let removal = RemovalCtx {
        graph,
        positions: use_context::<Signal<NodePositions>>(),
        workstreams: use_context::<Signal<WorkstreamState>>(),
        particles: use_context::<Signal<ParticleState>>(),
        sim: use_context::<Signal<SimState>>(),
        ui: use_context::<Signal<UiState>>(),
        drafts: use_context::<Signal<DraftsState>>(),
    };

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
                    // Re-filter at click time: only graph-present agents (SSE
                    // may have flipped/removed some since drag end).
                    let present: Vec<(String, AgentStatus, bool)> = {
                        let graph_r = graph.read();
                        selected
                            .iter()
                            .filter_map(|id| {
                                graph_r
                                    .nodes
                                    .get(id.as_str())
                                    .map(|n| (id.clone(), n.status.clone(), n.is_ephemeral()))
                            })
                            .collect()
                    };
                    box_select.write().clear();
                    let mut toasts_c = toasts;
                    match action {
                        BoxMenuAction::Delete => {
                            let split = delete_partition(present);
                            // Lingering grey nodes are already terminated
                            // server-side; dismiss them client-side only.
                            for t in &split.lingering {
                                remove_agent_node(removal, &t.id, t.ephemeral, js_sys::Date::now());
                            }
                            wasm_bindgen_futures::spawn_local(async move {
                                let mut errors = Vec::new();
                                for t in split.live {
                                    let result = crate::net::api::terminate_agent(&t.id).await;
                                    if delete_confirms_removal(&result) {
                                        remove_agent_node(
                                            removal,
                                            &t.id,
                                            t.ephemeral,
                                            js_sys::Date::now(),
                                        );
                                    }
                                    if let Err(e) = result {
                                        errors.push(e);
                                    }
                                }
                                for msg in batch_error_messages(action, &errors) {
                                    toasts_c.write().push(ToastKind::Error, msg);
                                }
                            });
                        }
                        BoxMenuAction::Restore => {
                            let targets: Vec<String> = present
                                .into_iter()
                                .filter(|(_, s, _)| matches!(s, AgentStatus::Terminated))
                                .map(|(id, _, _)| id)
                                .collect();
                            wasm_bindgen_futures::spawn_local(async move {
                                let mut errors = Vec::new();
                                for id in targets {
                                    if let Err(e) = crate::net::api::restore_agent(&id).await {
                                        errors.push(e);
                                    }
                                }
                                for msg in batch_error_messages(action, &errors) {
                                    toasts_c.write().push(ToastKind::Error, msg);
                                }
                            });
                        }
                    }
                },
                "{label}"
            }
        }
    }
}

/// Batch failures → unique toast messages: drops errors whose outcome matched
/// the click anyway (removal-confirming deletes, already-live restores) and
/// collapses duplicates so a near-cap restore toasts once.
fn batch_error_messages(action: BoxMenuAction, errors: &[String]) -> Vec<String> {
    let benign = |e: &String| match action {
        // A toast here would contradict the node the delete just removed.
        BoxMenuAction::Delete => crate::helpers::removal::delete_confirms_removal(&Err(e.clone())),
        BoxMenuAction::Restore => e.contains("not_terminated"),
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for e in errors {
        if benign(e) {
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
        let errors = ["terminate_agent returned 409: {\"error\":\"Agent is already terminated\",\"code\":\"already_terminated\"}".to_string()];
        assert!(batch_error_messages(BoxMenuAction::Delete, &errors).is_empty());
    }

    #[test]
    fn not_found_delete_failures_are_silent() {
        // 404 confirms removal — a "Delete failed" toast would contradict
        // the node that just vanished.
        let errors = [
            "terminate_agent returned 404: {\"error\":\"Agent not found\",\"code\":\"not_found\"}"
                .to_string(),
        ];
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
