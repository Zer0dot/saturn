//! Drawer Work section: the selected agent's wait map from the live wait
//! graph (`WorkState`, kept fresh by SSE + the rail loader).

use crate::models::{GraphState, UiState, WorkState};
use crate::production::{navigation::projection, rail::WaitProjection};
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{AgentRow, AgentStatus, AgentSwitch, AvatarShape};
use saturn_app_client::surfaces::work::{WorkMap, WorkMapModel};
use saturn_app_client::ui::markdown::AgentChatLinks;
use saturn_app_client::work_graph::WorkAgent;
use std::collections::BTreeSet;

#[derive(Clone, PartialEq)]
pub(super) struct MapProjection {
    pub agents: Vec<AgentRow>,
    pairs: BTreeSet<(String, String)>,
    stuck: BTreeSet<String>,
}

impl MapProjection {
    pub fn model(&self, instance: &str, selected: &str) -> WorkMapModel {
        WorkMapModel {
            instance: instance.to_owned(),
            agents: self.agents.clone(),
            pairs: self.pairs.clone(),
            stuck: self.stuck.clone(),
            selected: selected.to_owned(),
        }
    }
}

pub(super) fn use_projection(
    work: Option<Signal<WorkState>>,
    graph: Signal<GraphState>,
    ui: Signal<UiState>,
    wait: WaitProjection,
) -> Memo<Option<MapProjection>> {
    // A snapshot can contain an edge before it contains a row for the selected
    // endpoint. Keep that identity check reactive without rerunning the walk for
    // a rename, a fetch ticket, or a second callback along an existing arrow.
    let selected = use_memo(move || {
        let work = work?;
        let selected = ui.read().selected_node.clone()?;
        work.read().graph.agent(&selected)?;
        Some(selected)
    });
    let membership = use_memo(move || {
        let work = work?;
        let selected = selected()?;
        let pairs = wait.pairs.read();
        #[cfg(test)]
        GROUP_RUNS.with(|runs| runs.set(runs.get() + 1));
        let members = work.peek().graph.wait_group(&selected);
        if members.len() < 2 {
            return None;
        }
        let pairs: BTreeSet<_> = pairs
            .iter()
            .filter(|(from, to)| members.contains(from) && members.contains(to))
            .cloned()
            .collect();
        Some((members, pairs))
    });
    use_memo(move || {
        let work = work?;
        let membership = membership.read();
        let (members, pairs) = membership.as_ref()?;
        let stuck = wait.stuck.read().intersection(members).cloned().collect();
        let work = work.read();
        let graph = graph.read();
        let agents = members
            .iter()
            .filter_map(|id| work.graph.agent(id).map(|agent| member_row(&graph, agent)))
            .collect();
        Some(MapProjection {
            agents,
            pairs: pairs.clone(),
            stuck,
        })
    })
}

#[cfg(test)]
thread_local! {
    static GROUP_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn member_row(graph: &GraphState, agent: &WorkAgent) -> AgentRow {
    let node = graph
        .nodes
        .get(&agent.id)
        .filter(|node| projection::visible(node));
    let name = node.map_or(agent.name.as_str(), |node| &node.title);
    let status = node.map_or_else(
        || match agent.status.as_str() {
            "executing" | "working" => AgentStatus::Working,
            "errored" | "error" => AgentStatus::Error,
            "reconnecting" => AgentStatus::Reconnecting,
            _ => AgentStatus::Idle,
        },
        |node| projection::status(&node.status),
    );
    AgentRow {
        id: agent.id.clone(),
        name: name.to_owned(),
        role: node.and_then(|node| node.role.clone()).unwrap_or_default(),
        initial: name
            .chars()
            .find(|c| !c.is_whitespace())
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_else(|| "?".into()),
        avatar_src: node
            .and_then(|node| node.avatar_path.as_deref())
            .map(crate::helpers::files::upload_url),
        shape: AvatarShape::Circle,
        depth: 0,
        status,
        stale: false,
        favorite: false,
    }
}

/// Node clicks take the guarded SelectAgent route, like rail rows, but are the
/// only picks that play the agent-switch glass. While it covers, the map
/// highlights its target from frame 0.
#[component]
pub(super) fn WorkSection(
    map: Memo<Option<MapProjection>>,
    instance: String,
    selected: String,
) -> Element {
    let links = try_use_context::<AgentChatLinks>();
    let switch = try_use_context::<AgentSwitch>();
    let highlight = switch.and_then(|switch| switch.target());
    let Some(model) = map
        .read()
        .as_ref()
        .map(|map| map.model(&instance, &selected))
    else {
        return rsx! {};
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentNode, AgentStatus as RuntimeStatus};
    use crate::production::rail::{use_wait_projection, CYCLE_RUNS};
    use dioxus::dioxus_core::NoOpMutations;
    use saturn_app_client::work_graph::{WorkEdge, WorkGraph, WorkSnapshot};
    use std::cell::{Cell, RefCell};

    type Inputs = (
        Signal<WorkState>,
        Signal<GraphState>,
        Signal<UiState>,
        Signal<String>,
    );
    type Output = (BTreeSet<String>, Option<WorkMapModel>);
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static OUTPUT: RefCell<Option<Output>> = const { RefCell::new(None) };
        static RENDERS: Cell<usize> = const { Cell::new(0) };
    }

    fn root() -> Element {
        let work = use_signal(|| WorkState {
            graph: WorkGraph::from_snapshot(WorkSnapshot {
                agents: ["a", "b"]
                    .map(|id| WorkAgent {
                        id: id.into(),
                        name: format!("{id} fallback"),
                        status: "reconnecting".into(),
                    })
                    .to_vec(),
                edges: [("1", "a", "b"), ("2", "a", "b"), ("3", "b", "a")]
                    .map(|(id, from, to)| WorkEdge {
                        callback_id: id.into(),
                        from: from.into(),
                        to: to.into(),
                        created_at: String::new(),
                    })
                    .to_vec(),
            }),
            ..Default::default()
        });
        let graph = use_signal(|| GraphState {
            nodes: [(
                "a".into(),
                AgentNode::new("a".into(), "Alice".into(), None, None, None),
            )]
            .into(),
            ..Default::default()
        });
        let ui = use_signal(|| UiState {
            selected_node: Some("a".into()),
            ..Default::default()
        });
        let chat_draft = use_signal(String::new);
        let wait = use_wait_projection(Some(work));
        let map = use_projection(Some(work), graph, ui, wait);
        let selected = ui.read().selected_node.clone().unwrap_or_default();
        INPUTS.with(|slot| *slot.borrow_mut() = Some((work, graph, ui, chat_draft)));
        OUTPUT.with(|slot| {
            *slot.borrow_mut() = Some((
                wait.stuck.read().clone(),
                map.read().as_ref().map(|map| map.model("test", &selected)),
            ))
        });
        let _ = chat_draft.read();
        RENDERS.with(|renders| renders.set(renders.get() + 1));
        rsx! {}
    }

    fn output() -> Output {
        OUTPUT.with(|slot| slot.borrow().as_ref().unwrap().clone())
    }

    fn traversals() -> (usize, usize) {
        (CYCLE_RUNS.with(Cell::get), GROUP_RUNS.with(Cell::get))
    }

    #[test]
    fn chat_edits_and_duplicate_callbacks_skip_wait_traversal_but_real_changes_update() {
        CYCLE_RUNS.with(|runs| runs.set(0));
        GROUP_RUNS.with(|runs| runs.set(0));
        RENDERS.with(|runs| runs.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (mut work, mut graph, mut ui, mut chat_draft) =
            INPUTS.with(|slot| slot.borrow().unwrap());
        let initial = output();
        assert_eq!(traversals(), (1, 1));
        assert_eq!(initial.0, ["a".into(), "b".into()].into());
        let model = initial.1.as_ref().unwrap();
        assert_eq!(model.stuck, initial.0);
        assert_eq!(model.pairs.len(), 2);
        assert_eq!(model.agents[0].name, "Alice");
        assert_eq!(model.agents[1].name, "b fallback");
        assert_eq!(model.agents[1].status, AgentStatus::Reconnecting);

        dom.in_runtime(|| chat_draft.set("typing".into()));
        dom.render_immediate(&mut NoOpMutations);
        assert!(
            RENDERS.with(Cell::get) > 1,
            "the parent must really rerender"
        );
        assert_eq!(traversals(), (1, 1));
        assert_eq!(output(), initial);
        dom.in_runtime(|| {
            work.write().graph.begin_fetch();
            assert!(work.write().graph.remove_callback("1"));
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(traversals(), (1, 1));
        assert_eq!(output(), initial);

        dom.in_runtime(|| {
            let mut graph = graph.write();
            let alice = graph.nodes.get_mut("a").unwrap();
            alice.title = "Renamed".into();
            alice.status = RuntimeStatus::Executing;
        });
        dom.render_immediate(&mut NoOpMutations);
        let renamed = output().1.unwrap();
        assert_eq!(traversals(), (1, 1));
        assert_eq!(renamed.agents[0].name, "Renamed");
        assert_eq!(renamed.agents[0].status, AgentStatus::Working);
        assert_eq!(renamed.stuck, initial.0);

        dom.in_runtime(|| assert!(work.write().graph.remove_callback("2")));
        dom.render_immediate(&mut NoOpMutations);
        let (rail, map) = output();
        let map = map.unwrap();
        let (cycles, groups) = traversals();
        assert!(cycles > 1 && groups > 1, "topology must refresh");
        assert!(rail.is_empty() && map.stuck.is_empty());
        assert_eq!(map.pairs, [("b".into(), "a".into())].into());
        dom.in_runtime(|| chat_draft.set("still typing".into()));
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(traversals(), (cycles, groups));

        dom.in_runtime(|| ui.write().selected_node = Some("b".into()));
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(output().1.unwrap().selected, "b");
        let (next_cycles, selected_groups) = traversals();
        assert_eq!(next_cycles, cycles);
        assert!(selected_groups > groups);

        let fallback = |id: &str, name: &str| WorkAgent {
            id: id.into(),
            name: name.into(),
            status: "idle".into(),
        };
        let replace_members = |work: &mut WorkState, agents| {
            let edges = work.graph.edges().into_iter().cloned().collect();
            let ticket = work.graph.begin_fetch();
            assert!(work
                .graph
                .apply_snapshot(ticket, WorkSnapshot { agents, edges }));
        };
        dom.in_runtime(|| replace_members(&mut work.write(), vec![fallback("a", "A")]));
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(output(), (BTreeSet::new(), None));
        assert_eq!(traversals(), (cycles, selected_groups));
        dom.in_runtime(|| {
            replace_members(
                &mut work.write(),
                vec![fallback("a", "A"), fallback("b", "Fresh B")],
            );
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(output().1.unwrap().agents[1].name, "Fresh B");
        let (next_cycles, restored_groups) = traversals();
        assert_eq!(next_cycles, cycles);
        assert!(restored_groups > selected_groups);
        dom.in_runtime(|| assert!(work.write().graph.remove_callback("3")));
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(output(), (BTreeSet::new(), None));
    }
}
