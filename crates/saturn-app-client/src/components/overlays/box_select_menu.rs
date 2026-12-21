//! One-action menu beside the box-select drag-end corner: Delete for any live
//! selection (mixed included), Restore when every selected agent is terminated.

use std::collections::HashSet;

use dioxus::prelude::*;

use crate::helpers::removal::{delete_and_remove, remove_agent_node, RemovalCtx};
use crate::models::{
    delete_partition, menu_action, AgentStatus, BoxMenuAction, BoxSelectState, GraphState,
    MenuSide, ToastKind, ToastState,
};

#[component]
pub fn BoxSelectMenu() -> Element {
    let mut box_select = use_context::<Signal<BoxSelectState>>();
    let graph = use_context::<Signal<GraphState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let removal = RemovalCtx::use_ctx();

    let bs = box_select.read();
    let Some(menu) = bs.menu.clone() else {
        return rsx! {};
    };
    let selected: Vec<String> = bs.selected.iter().cloned().collect();
    drop(bs);

    // Re-derived per render so SSE status flips keep the label honest.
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
                    // Re-filter at click time: SSE may have removed some since.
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
                    let targets: Vec<(String, bool)> = match action {
                        BoxMenuAction::Delete => {
                            let split = delete_partition(present);
                            // Already terminated server-side: dismiss client-side only.
                            for t in &split.lingering {
                                remove_agent_node(removal, &t.id, t.ephemeral, js_sys::Date::now());
                            }
                            split.live.into_iter().map(|t| (t.id, t.ephemeral)).collect()
                        }
                        BoxMenuAction::Restore => present
                            .into_iter()
                            .filter(|(_, s, _)| matches!(s, AgentStatus::Terminated))
                            .map(|(id, _, ephemeral)| (id, ephemeral))
                            .collect(),
                    };
                    wasm_bindgen_futures::spawn_local(async move {
                        let mut errors = Vec::new();
                        for (id, ephemeral) in targets {
                            let result = match action {
                                BoxMenuAction::Delete => {
                                    delete_and_remove(removal, &id, ephemeral).await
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

/// Unique toasts for batch failures, minus errors whose outcome matched the
/// click anyway (confirmed removals, already-live restores).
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
    fn batch_errors_drop_benign_outcomes_and_collapse_duplicates() {
        let cap = "restore_agent returned 429: agent_cap_reached";
        let cases: [(BoxMenuAction, &[&str], &[&str]); 6] = [
            (
                BoxMenuAction::Delete,
                &["terminate_agent returned 409: {\"error\":\"Agent is already terminated\",\"code\":\"already_terminated\"}"],
                &[],
            ),
            // 404 confirms the removal the node already shows.
            (
                BoxMenuAction::Delete,
                &["terminate_agent returned 404: {\"error\":\"Agent not found\",\"code\":\"not_found\"}"],
                &[],
            ),
            (
                BoxMenuAction::Delete,
                &["terminate_agent returned 500: boom"],
                &["Delete failed: terminate_agent returned 500: boom"],
            ),
            (
                BoxMenuAction::Restore,
                &["restore_agent returned 409: not_terminated"],
                &[],
            ),
            (
                BoxMenuAction::Restore,
                &[cap, cap, cap],
                &["Agent cap reached — terminate an agent to make room."],
            ),
            (
                BoxMenuAction::Restore,
                &[
                    "restore_agent returned 409: name_collision",
                    "restore_agent returned 500: boom",
                ],
                &[
                    "Can't restore — a live agent now has that name. Rename it first.",
                    "Restore failed: restore_agent returned 500: boom",
                ],
            ),
        ];
        for (action, errors, expected) in cases {
            let errors: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
            assert_eq!(
                batch_error_messages(action, &errors),
                expected,
                "{errors:?}"
            );
        }
    }
}
