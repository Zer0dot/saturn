use dioxus::prelude::*;
use std::collections::{HashMap, HashSet};

mod components;
mod helpers;
mod models;
mod net;
mod sim;


use components::ask_user_toast::AskUserToast;
use components::canvas::Canvas;
use components::card::AgentCard;
use components::card::effect_card::EffectCard;
use components::files_panel::FilesPanel;
use components::shell::{DevPanel, StatusBar, Toolbar};
use components::sidebar::Sidebar;
use components::sim_loop::SimLoop;
use models::{
    AgentNode, AgentStatus, AskUserState, ConnectionState, Edge, EdgeKey, FilesState, GraphState,
    HistoryStreamState, InboxStreamState, ParticleState, SimState, StreamingState, UiState,
    WorkstreamInfo, WorkstreamState,
};

const FAVICON: Asset = asset!("/assets/favicon.ico");
const MAIN_CSS: Asset = asset!("/assets/main.css");
const TAILWIND_CSS: Asset = asset!("/assets/tailwind.css");

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    let mut graph = use_context_provider(|| Signal::new(GraphState::default()));
    let mut ui = use_context_provider(|| Signal::new(UiState::default()));
    let mut sim = use_context_provider(|| Signal::new(SimState::default()));
    let conn = use_context_provider(|| Signal::new(ConnectionState::default()));
    let mut workstreams = use_context_provider(|| Signal::new(WorkstreamState::default()));
    let particles = use_context_provider(|| Signal::new(ParticleState::default()));
    let history_stream = use_context_provider(|| Signal::new(HistoryStreamState::default()));
    let inbox_stream = use_context_provider(|| Signal::new(InboxStreamState::default()));
    let streaming = use_context_provider(|| Signal::new(StreamingState::default()));
    let ask_user = use_context_provider(|| Signal::new(AskUserState::default()));
    let files = use_context_provider(|| Signal::new(FilesState::default()));

    let dev_panel_open = ui.read().dev_panel_open;

    // Bootstrap: connect SSE first so no events are lost during initial fetch,
    // then populate state via REST.
    use_effect(move || {
        // Subscribe to SSE immediately — handlers that update existing nodes
        // no-op safely on missing nodes; agent.spawned inserts are idempotent
        // (REST overwrites); edge/particle creation for absent nodes is harmless.
        net::sse::connect_sse(net::sse::SseSignals {
            graph, sim, conn, workstreams, ui, particles,
            history_stream, inbox_stream, streaming, ask_user, files,
        });

        wasm_bindgen_futures::spawn_local(async move {
            match net::api::fetch_graph().await {
                Ok(resp) => {
                    let mut nodes = HashMap::new();
                    // Always include user node
                    let mut user_node = AgentNode::new("user".into(), "User".into(), None, None);
                    user_node.x = -200.0;
                    user_node.y = 0.0;
                    nodes.insert("user".into(), user_node);

                    for node_data in resp.nodes {
                        let node: AgentNode = node_data.into();
                        nodes.insert(node.id.clone(), node);
                    }
                    let edges: HashMap<EdgeKey, Edge> = resp.edges.into_iter().map(|e| {
                        let edge: Edge = e.into();
                        ((edge.from.clone(), edge.to.clone()), edge)
                    }).collect();
                    // Wholesale replace — any SSE mutations (status, inbox counts) applied
                    // during the fetch window are transiently lost but refreshed by the
                    // next SSE event. A merge-based approach would preserve them but adds
                    // complexity for a ~100-500ms window that self-heals.
                    // Fetch effects
                    let mut effects = HashMap::new();
                    if let Ok(effect_data) = net::api::fetch_effects().await {
                        for ed in effect_data {
                            let hash = ed.id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
                            let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
                            let radius = 100.0 + (hash % 200) as f64;
                            let mut effect = models::EffectNode::new(ed.id.clone(), ed.title);
                            effect.node_type = ed.node_type;
                            effect.config = models::HttpEffectConfig {
                                tool_name: ed.config.get("tool_name").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                                tool_description: ed.config.get("tool_description").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                                url: ed.config.get("url").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                                method: ed.config.get("method").and_then(|v| v.as_str()).unwrap_or("POST").to_string(),
                                headers: ed.config.get("headers").map(|v| v.to_string()).unwrap_or_else(|| "{}".to_string()),
                                payload_template: ed.config.get("payload_template").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                            };
                            effect.discoverable = ed.discoverable;
                            effect.x = angle.cos() * radius;
                            effect.y = angle.sin() * radius;
                            effects.insert(ed.id, effect);
                        }
                    }

                    // Fetch existing agent↔effect connections
                    let mut connections = Vec::new();
                    for agent_id in nodes.keys() {
                        if agent_id == "user" { continue; }
                        if let Ok(agent_effects) = net::api::fetch_agent_effects(agent_id).await {
                            for ef in agent_effects {
                                if effects.contains_key(&ef.id) {
                                    connections.push(models::Connection {
                                        id: format!("conn-init-{}-{}", agent_id, ef.id),
                                        from_node: agent_id.clone(),
                                        from_port: "tool-out",
                                        to_node: ef.id,
                                        to_port: "tool-in",
                                    });
                                }
                            }
                        }
                    }

                    // Overlay stored positions from localStorage (survive refresh).
                    let stored = helpers::storage::load_layout();
                    for (id, node) in nodes.iter_mut() {
                        if let Some(&(sx, sy)) = stored.nodes.get(id) {
                            node.x = sx;
                            node.y = sy;
                            node.pinned = true;
                        }
                    }
                    for (id, effect) in effects.iter_mut() {
                        if let Some(&(sx, sy)) = stored.effects.get(id) {
                            effect.x = sx;
                            effect.y = sy;
                        }
                    }

                    *graph.write() = GraphState { nodes, edges, connections, effects };

                    // Fetch workstreams
                    if let Ok(ws_data) = net::api::fetch_workstreams().await {
                        let mut ws = WorkstreamState::default();
                        for wd in ws_data {
                            ws.workstreams.insert(wd.id.clone(), WorkstreamInfo {
                                color: helpers::color::workstream_color(&wd.id),
                                id: wd.id,
                                agent_count: wd.agent_count,
                            });
                        }
                        *workstreams.write() = ws;
                    }
                }
                Err(_) => {
                    // No AMS server — use mock data
                    *graph.write() = mock_graph();
                }
            }
            sim.write().running = true;
        });
    });

    rsx! {
        document::Link { rel: "icon", href: FAVICON }
        document::Stylesheet { href: MAIN_CSS }
        document::Stylesheet { href: TAILWIND_CSS }
        div {
            class: "flex flex-col h-screen w-screen overflow-hidden bg-gray-950 text-white",
            tabindex: "0",
            onkeydown: move |evt| {
                // Ignore shortcuts when typing in an input or textarea
                if let Some(active) = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.active_element())
                {
                    let tag = active.tag_name().to_ascii_lowercase();
                    if tag == "input" || tag == "textarea" {
                        return;
                    }
                }
                match evt.key() {
                    Key::Character(ref c) if c == "d" || c == "D" => {
                        let current = ui.read().dev_panel_open;
                        ui.write().dev_panel_open = !current;
                    }
                    Key::Character(ref c) if c == "n" || c == "N" => {
                        let current = ui.read().sidebar_open;
                        ui.write().sidebar_open = !current;
                    }
                    Key::Character(ref c) if c == "f" || c == "F" => {
                        fit_to_viewport(&graph, &mut ui);
                    }
                    Key::Escape => {
                        let mut ui_w = ui.write();
                        if ui_w.connecting_from.is_some() {
                            ui_w.connecting_from = None;
                        } else if ui_w.creating_node.is_some() {
                            ui_w.creating_node = None;
                        } else {
                            ui_w.selected_node = None;
                        }
                    }
                    _ => {}
                }
            },
            Toolbar {}
            div {
                class: "flex flex-1 min-h-0",
                Sidebar {}
                Canvas {}
            }
            StatusBar {}
            {
                let ui_r = ui.read();
                let pinned = ui_r.pinned_cards.clone();
                let selected = ui_r.selected_node.clone();
                drop(ui_r);
                let add_selected = selected.as_ref().is_some_and(|id| !pinned.contains(id));
                let mut visible: Vec<String> = pinned.into_iter().collect();
                visible.sort();
                if let Some(id) = selected {
                    if add_selected {
                        visible.push(id);
                    }
                }
                {
                    let g = graph.read();
                    let effect_ids: std::collections::HashSet<String> = g.effects.keys().cloned().collect();
                    drop(g);
                    rsx! {
                        for id in visible {
                            if effect_ids.contains(&id) {
                                EffectCard { key: "{id}", effect_id: id }
                            } else {
                                AgentCard { key: "{id}", agent_id: id }
                            }
                        }
                    }
                }
            }
            if dev_panel_open {
                DevPanel {}
            }
            AskUserToast {}
            FilesPanel {}
            SimLoop {}
        }
    }
}

fn fit_to_viewport(graph: &Signal<GraphState>, ui: &mut Signal<UiState>) {
    let g = graph.read();
    if g.nodes.is_empty() {
        return;
    }

    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;

    for node in g.nodes.values() {
        min_x = min_x.min(node.x);
        min_y = min_y.min(node.y);
        max_x = max_x.max(node.x);
        max_y = max_y.max(node.y);
    }
    drop(g);

    let padding = 80.0;
    min_x -= padding;
    min_y -= padding;
    max_x += padding;
    max_y += padding;

    let graph_w = max_x - min_x;
    let graph_h = max_y - min_y;

    let (vw, vh) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.width(), rect.height())
        })
        .unwrap_or((1200.0, 700.0));

    let zoom = (vw / graph_w).min(vh / graph_h).clamp(0.2, 3.0);
    let cx = (min_x + max_x) / 2.0;
    let cy = (min_y + max_y) / 2.0;

    let mut ui_w = ui.write();
    ui_w.camera.zoom = zoom;
    ui_w.camera.x = vw / 2.0 - cx * zoom;
    ui_w.camera.y = vh / 2.0 - cy * zoom;
}

fn mock_graph() -> GraphState {
    let mut nodes = HashMap::new();

    let mut user = AgentNode::new("user".into(), "User".into(), None, None);
    user.x = -200.0;
    user.y = 0.0;
    nodes.insert("user".into(), user);

    let mut orch = AgentNode::new("a1".into(), "orchestrator".into(), Some("coordinator".into()), None);
    orch.x = 0.0;
    orch.y = 0.0;
    orch.status = AgentStatus::Executing;
    orch.inbox_count = 3;
    nodes.insert("a1".into(), orch);

    let mut researcher = AgentNode::new("a2".into(), "researcher".into(), Some("code_review".into()), Some("a1".into()));
    researcher.x = 150.0;
    researcher.y = -120.0;
    researcher.workstream = Some("ws-auth".into());
    nodes.insert("a2".into(), researcher);

    let mut writer = AgentNode::new("a3".into(), "writer".into(), Some("documentation".into()), Some("a1".into()));
    writer.x = 150.0;
    writer.y = 120.0;
    writer.workstream = Some("ws-auth".into());
    writer.inbox_count = 1;
    nodes.insert("a3".into(), writer);

    let mut reviewer = AgentNode::new("a4".into(), "reviewer".into(), Some("qa".into()), Some("a2".into()));
    reviewer.x = 300.0;
    reviewer.y = -60.0;
    reviewer.status = AgentStatus::Terminated;
    nodes.insert("a4".into(), reviewer);

    let mut deployer = AgentNode::new("a5".into(), "deployer".into(), Some("ops".into()), Some("a1".into()));
    deployer.x = 300.0;
    deployer.y = 60.0;
    deployer.status = AgentStatus::Executing;
    deployer.workstream = Some("ws-deploy".into());
    nodes.insert("a5".into(), deployer);

    let edge_list = vec![
        Edge { from: "user".into(), to: "a1".into(), message_count: 5, last_message_at: None, pending_callbacks: HashSet::new() },
        Edge { from: "a1".into(), to: "a2".into(), message_count: 12, last_message_at: None, pending_callbacks: HashSet::new() },
        Edge { from: "a1".into(), to: "a3".into(), message_count: 8, last_message_at: None, pending_callbacks: HashSet::new() },
        Edge { from: "a2".into(), to: "a4".into(), message_count: 3, last_message_at: None, pending_callbacks: HashSet::from(["mock-cb-1".into()]) },
        Edge { from: "a1".into(), to: "a5".into(), message_count: 2, last_message_at: None, pending_callbacks: HashSet::new() },
        Edge { from: "a2".into(), to: "a3".into(), message_count: 1, last_message_at: None, pending_callbacks: HashSet::new() },
    ];
    let edges: HashMap<EdgeKey, Edge> = edge_list.into_iter()
        .map(|e| ((e.from.clone(), e.to.clone()), e))
        .collect();

    GraphState { nodes, edges, connections: Vec::new(), effects: HashMap::new() }
}
