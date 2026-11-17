//! Drawer Work section: the selected agent's wait map from the live wait
//! graph (`WorkState`, kept fresh by SSE + the rail loader).

use crate::models::{GraphState, WorkState};
use crate::production::navigation::projection;
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{AgentRow, AgentStatus, AgentSwitch, AvatarShape};
use saturn_app_client::surfaces::work::{WorkMap, WorkMapModel};
use saturn_app_client::ui::markdown::AgentChatLinks;
use std::collections::{HashMap, HashSet};

/// Wait map for `selected`, or `None` when it neither waits nor is awaited.
pub(super) fn project(
    work: &WorkState,
    graph: &GraphState,
    selected: &str,
    instance: &str,
) -> Option<WorkMapModel> {
    if work.graph.wait_group(selected).len() < 2 {
        return None;
    }
    let rows: HashMap<String, AgentRow> = projection::rows(graph, &HashSet::new(), true)
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    WorkMapModel::project(&work.graph, selected, instance, |agent| {
        rows.get(&agent.id).cloned().unwrap_or_else(|| AgentRow {
            id: agent.id.clone(),
            name: agent.name.clone(),
            role: String::new(),
            initial: agent
                .name
                .chars()
                .find(|c| !c.is_whitespace())
                .map(|c| c.to_uppercase().collect())
                .unwrap_or_else(|| "?".into()),
            avatar_src: None,
            shape: AvatarShape::Circle,
            depth: 0,
            status: match agent.status.as_str() {
                "executing" | "working" => AgentStatus::Working,
                "errored" | "error" => AgentStatus::Error,
                "reconnecting" => AgentStatus::Reconnecting,
                _ => AgentStatus::Idle,
            },
            stale: false,
            favorite: false,
        })
    })
}

/// Node clicks take the guarded SelectAgent route, like rail rows, but are the
/// only picks that play the agent-switch glass. While it covers, the map
/// highlights its target from frame 0.
#[component]
pub(super) fn WorkSection(model: WorkMapModel) -> Element {
    let links = try_use_context::<AgentChatLinks>();
    let switch = try_use_context::<AgentSwitch>();
    let highlight = switch.and_then(|switch| switch.target());
    rsx! {
        WorkMap { model, highlight, on_select: move |id: String| {
            let Some(links) = links else { return };
            match switch {
                Some(switch) => switch.from_work_map(|| links.navigate.call(id)),
                None => links.navigate.call(id),
            };
        } }
    }
}
