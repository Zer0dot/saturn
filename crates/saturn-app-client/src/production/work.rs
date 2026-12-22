//! The selected agent’s live wait group.

use crate::helpers::avatar_crop::initial_for;
use crate::models::{GraphState, UiState, WorkState};
use crate::production::navigation::projection;
use dioxus::prelude::*;
use saturn_app_client::scenes::{Deck, Place, WorkspaceRails};
use saturn_app_client::surfaces::shell::{AgentRow, AgentSwitch};
use saturn_app_client::surfaces::work::{WorkMap, WorkMapModel};
use saturn_app_client::work_graph::WorkAgent;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(super) struct Dock {
    place: Signal<Place>,
    model: Memo<Option<WorkMapModel>>,
}

pub(super) fn use_dock() -> Dock {
    let work = try_use_context::<Signal<WorkState>>();
    let graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();
    let place = use_signal(|| Place::Inline);
    // A snapshot can contain an edge before it contains a row for the selected
    // endpoint. Keep that identity check reactive without rerunning the walk for
    // a rename, a fetch ticket, or a second callback along an existing arrow.
    let selected = use_memo(move || {
        let work = work?;
        let selected = ui.read().selected_node.clone()?;
        work.read().graph.agent(&selected)?;
        Some(selected)
    });
    let pairs = use_memo(move || {
        work.map(|work| {
            work.read()
                .graph
                .pairs()
                .into_iter()
                .map(|(from, to)| (from.to_owned(), to.to_owned()))
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default()
    });
    let membership = use_memo(move || {
        let work = work?;
        let selected = selected()?;
        let pairs = pairs.read();
        #[cfg(test)]
        tests::count(&tests::GROUP_RUNS);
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
    let model = use_memo(move || {
        let work = work?;
        let membership = membership.read();
        let (members, pairs) = membership.as_ref()?;
        #[cfg(test)]
        tests::count(&tests::MODEL_RUNS);
        let work = work.read();
        let graph = graph.read();
        let agents = members
            .iter()
            .filter_map(|id| work.graph.agent(id).map(|agent| member_row(&graph, agent)))
            .collect();
        Some(WorkMapModel {
            instance: format!("production-{}", place().name()),
            agents,
            pairs: pairs.clone(),
            selected: selected()?,
        })
    });
    Dock { place, model }
}

fn member_row(graph: &GraphState, agent: &WorkAgent) -> AgentRow {
    let node = graph
        .nodes
        .get(&agent.id)
        .filter(|node| projection::visible(node));
    let name = node.map_or(agent.name.as_str(), |node| &node.title);
    let status = projection::status(&node.map_or_else(
        || crate::models::AgentStatus::from_wire(&agent.status),
        |node| node.status.clone(),
    ));
    AgentRow {
        id: agent.id.clone(),
        name: name.to_owned(),
        role: node.and_then(|node| node.role.clone()).unwrap_or_default(),
        initial: initial_for(name),
        avatar_src: node
            .and_then(|node| node.avatar_path.as_deref())
            .map(crate::helpers::files::upload_url),
        depth: 0,
        status,
        stale: false,
        favorite: false,
    }
}

pub(crate) mod window;

impl Dock {
    pub(super) fn on_left(self) -> bool {
        (self.place)() == Place::Left && self.model.read().is_some()
    }
}

pub(super) fn use_slots(
    dock: Dock,
    switch: AgentSwitch,
    navigate: Callback<String, bool>,
) -> (Element, Element) {
    let deck = use_context::<Deck>();
    let mut place = dock.place;
    let model = (dock.model)();
    let highlight = switch.target();
    let select = use_callback(move |id| {
        switch.from_work_map(|| navigate.call(id));
    });
    let popup = window::use_window(model.clone(), highlight.clone(), select);
    let current = place();
    let view = model.map(|model| {
        if popup.is_open() {
            return rsx! {
                div { class: "scene-link",
                    strong { "Work map" }
                    button { r#type: "button", onclick: move |_| popup.focus(), "Show ↗" }
                    button { r#type: "button", onclick: move |_| popup.close(), "Return" }
                }
            };
        }
        rsx! {
            WorkMap {
                model, highlight, on_select: select,
                controls: rsx! {
                    button {
                        class: "work-map-fit", r#type: "button", aria_label: "Pop out work map", title: "Pop out",
                        onclick: move |_| popup.open(),
                        svg { view_box: "0 0 20 20", width: "16", height: "16", "aria-hidden": "true",
                            path { d: "M8 5H3v12h12v-5M10 10l7-7M11 3h6v6" }
                        }
                    }
                    button {
                        r#type: "button", title: "Work map options", aria_label: "Work map options",
                        popovertarget: "work-placement", style: "anchor-name: --work-placement;",
                        "⋯"
                    }
                    div { id: "work-placement", style: "position-anchor: --work-placement;", popover: "auto", class: "scene-menu", role: "group", aria_label: "Work map options",
                        for (target, label) in [(Place::Left,"Move left"),(Place::Right,"Move right"),(Place::Inline,"Move inline")] {
                            if target != current {
                                button {
                                    r#type: "button", popovertarget: "work-placement", popovertargetaction: "hide",
                                    onclick: move |_| {
                                        deck.show_lane(target);
                                        place.set(target);
                                    }, "{label}"
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    let (inline, dock) = match current {
        Place::Inline => (view, None),
        side => (None, view.map(|view| (side, view))),
    };
    (rsx! { {inline} }, rsx! { WorkspaceRails { dock } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentNode, AgentStatus as RuntimeStatus};
    use dioxus::dioxus_core::NoOpMutations;
    use saturn_app_client::surfaces::shell::AgentStatus;
    use saturn_app_client::work_graph::{WorkEdge, WorkGraph, WorkSnapshot};
    use std::cell::{Cell, RefCell};
    use std::thread::LocalKey;

    type Inputs = (
        Signal<WorkState>,
        Signal<GraphState>,
        Signal<UiState>,
        Signal<String>,
        Signal<Place>,
    );
    type Output = Option<WorkMapModel>;
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static OUTPUT: RefCell<Output> = const { RefCell::new(None) };
        static RENDERS: Cell<usize> = const { Cell::new(0) };
        pub(super) static GROUP_RUNS: Cell<usize> = const { Cell::new(0) };
        pub(super) static MODEL_RUNS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count(runs: &'static LocalKey<Cell<usize>>) {
        runs.with(|runs| runs.set(runs.get() + 1));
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
        use_context_provider(|| work);
        use_context_provider(|| graph);
        use_context_provider(|| ui);
        let dock = use_dock();
        INPUTS.with(|slot| *slot.borrow_mut() = Some((work, graph, ui, chat_draft, dock.place)));
        OUTPUT.with(|slot| *slot.borrow_mut() = dock.model.read().clone());
        let _ = chat_draft.read();
        RENDERS.with(|renders| renders.set(renders.get() + 1));
        rsx! {}
    }

    fn output() -> Output {
        OUTPUT.with(|slot| slot.borrow().clone())
    }

    fn step(dom: &mut VirtualDom, change: impl FnOnce()) {
        dom.in_runtime(change);
        dom.render_immediate(&mut NoOpMutations);
    }

    #[test]
    fn chat_edits_and_duplicate_callbacks_skip_wait_traversal_but_real_changes_update() {
        for runs in [&GROUP_RUNS, &MODEL_RUNS, &RENDERS] {
            runs.with(|runs| runs.set(0));
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (mut work, mut graph, mut ui, mut chat_draft, mut place) =
            INPUTS.with(|slot| slot.borrow().unwrap());
        let initial = output();
        assert_eq!(GROUP_RUNS.with(Cell::get), 1);
        let model = initial.as_ref().unwrap();
        assert_eq!(model.instance, "production-inline");
        assert_eq!(
            model.pairs,
            [("a".into(), "b".into()), ("b".into(), "a".into())].into()
        );
        assert_eq!(model.agents[0].name, "Alice");
        assert_eq!(model.agents[1].name, "b fallback");
        assert_eq!(model.agents[1].status, AgentStatus::Reconnecting);

        step(&mut dom, || chat_draft.set("typing".into()));
        assert!(
            RENDERS.with(Cell::get) > 1,
            "the parent must really rerender"
        );
        assert_eq!(GROUP_RUNS.with(Cell::get), 1);
        assert_eq!(output(), initial);
        step(&mut dom, || {
            work.write().graph.begin_fetch();
            assert!(work.write().graph.remove_callback("1"));
        });
        assert_eq!(GROUP_RUNS.with(Cell::get), 1);
        assert_eq!(output(), initial);

        step(&mut dom, || {
            let mut graph = graph.write();
            let alice = graph.nodes.get_mut("a").unwrap();
            alice.title = "Renamed".into();
            alice.status = RuntimeStatus::Executing;
        });
        let renamed = output().unwrap();
        assert_eq!(GROUP_RUNS.with(Cell::get), 1);
        assert_eq!(renamed.agents[0].name, "Renamed");
        assert_eq!(renamed.agents[0].status, AgentStatus::Working);
        assert_eq!(renamed.pairs, model.pairs);

        step(&mut dom, || {
            assert!(work.write().graph.remove_callback("2"))
        });
        let map = output().unwrap();
        let groups = GROUP_RUNS.with(Cell::get);
        assert!(groups > 1, "topology must refresh");
        assert_eq!(map.pairs, [("b".into(), "a".into())].into());
        step(&mut dom, || chat_draft.set("still typing".into()));
        assert_eq!(GROUP_RUNS.with(Cell::get), groups);
        let models = MODEL_RUNS.with(Cell::get);
        step(&mut dom, || ui.write().sidebar_open ^= true);
        assert_eq!(GROUP_RUNS.with(Cell::get), groups);
        assert_eq!(MODEL_RUNS.with(Cell::get), models);
        step(&mut dom, || place.set(Place::Left));
        assert_eq!(output().unwrap().instance, "production-left");
        assert_eq!(GROUP_RUNS.with(Cell::get), groups);

        step(&mut dom, || ui.write().selected_node = Some("b".into()));
        assert_eq!(output().unwrap().selected, "b");
        let selected_groups = GROUP_RUNS.with(Cell::get);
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
        step(&mut dom, || {
            replace_members(&mut work.write(), vec![fallback("a", "A")])
        });
        assert_eq!(output(), None);
        assert_eq!(GROUP_RUNS.with(Cell::get), selected_groups);
        step(&mut dom, || {
            replace_members(
                &mut work.write(),
                vec![fallback("a", "A"), fallback("b", "Fresh B")],
            );
        });
        assert_eq!(output().unwrap().agents[1].name, "Fresh B");
        let restored_groups = GROUP_RUNS.with(Cell::get);
        assert!(restored_groups > selected_groups);
        step(&mut dom, || {
            assert!(work.write().graph.remove_callback("3"))
        });
        assert_eq!(output(), None);
    }

    #[test]
    fn graphless_member_status_falls_back_to_the_wire_status() {
        for (wire, shown) in [
            ("executing", AgentStatus::Working),
            ("errored", AgentStatus::Error),
            ("terminated", AgentStatus::Idle),
            ("bogus", AgentStatus::Idle),
        ] {
            let agent = WorkAgent {
                id: "gone".into(),
                name: "Gone".into(),
                status: wire.into(),
            };
            assert_eq!(member_row(&GraphState::default(), &agent).status, shown);
        }
    }
}
