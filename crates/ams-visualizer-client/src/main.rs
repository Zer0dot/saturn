use dioxus::prelude::*;
use std::collections::{HashMap, HashSet};
use wasm_bindgen::{JsCast, JsValue};

mod components;
mod helpers;
mod models;
mod net;
mod sim;


use components::agent_launcher::AgentLauncher;
use components::agent_panel::AgentPanel;
use components::canvas::Canvas;
use components::card::effect_card::EffectCard;
use components::files_panel::FilesPanel;
use components::login_screen::LoginScreen;
use components::shell::{DevPanel, StatusBar, Toasts, Toolbar};
use components::sidebar::Sidebar;
use components::sim_loop::SimLoop;
use models::{
    AgentNode, AgentStatus, AskUserState, ConnectionState, CurrentUserState, Edge, EdgeKey,
    FilesState, GithubAuthState, GraphState, HistoryStreamState, InboxStreamState, ParticleState,
    PendingSendsState, PresenceState, SimParams, SimState, StreamingState, ToastKind, ToastState,
    UiState, UsersState, WorkstreamInfo, WorkstreamState,
};
use net::api::AuthError;

const DEV_SETTINGS_KEY: &str = "ams_viz_dev_settings";

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct DevSettings {
    #[serde(default)]
    sim_params: Option<SimParams>,
    #[serde(default)]
    font_scale: Option<f64>,
}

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
    let mut ask_user = use_context_provider(|| Signal::new(AskUserState::default()));
    let _pending_sends = use_context_provider(|| Signal::new(PendingSendsState::default()));
    let files = use_context_provider(|| Signal::new(FilesState::default()));
    let mut current_user = use_context_provider(|| Signal::new(CurrentUserState::default()));
    let mut users = use_context_provider(|| Signal::new(UsersState::default()));
    let mut github_auth = use_context_provider(|| Signal::new(GithubAuthState::default()));
    let mut toasts = use_context_provider(|| Signal::new(ToastState::default()));
    let presence = use_context_provider(|| Signal::new(PresenceState::default()));
    let ws_socket: Signal<Option<web_sys::WebSocket>> =
        use_context_provider(|| Signal::new(None::<web_sys::WebSocket>));

    let dev_panel_open = ui.read().dev_panel_open;
    // `bootstrapped` ensures the main bootstrap (SSE + REST hydration) only
    // runs once per session, even if the user logs out and back in.
    let mut bootstrapped = use_signal(|| false);

    // Load persisted dev-panel settings (force sim params + panel font scale)
    // from localStorage. Runs once before the save effect below so the defaults
    // don't overwrite stored values. `settings_loaded` gates the save effect.
    let mut settings_loaded = use_signal(|| false);
    use_hook(|| {
        if let Some(stored) = helpers::storage::get_json::<DevSettings>(DEV_SETTINGS_KEY) {
            if let Some(params) = stored.sim_params {
                sim.write().params = params;
            }
            if let Some(scale) = stored.font_scale {
                ui.write().agent_panel_font_scale = scale.clamp(0.5, 2.0);
            }
        }
        settings_loaded.set(true);
    });

    // Persist dev-panel settings on change. Skip the initial render before
    // `settings_loaded` flips, so defaults don't clobber a stored config.
    use_effect(move || {
        if !settings_loaded() {
            return;
        }
        let settings = DevSettings {
            sim_params: Some(sim.read().params.clone()),
            font_scale: Some(ui.read().agent_panel_font_scale),
        };
        helpers::storage::set_json(DEV_SETTINGS_KEY, &settings);
    });

    // Window-level keyboard shortcuts. Using `window` instead of the app div's
    // onkeydown so shortcuts fire regardless of focus — closing a modal moves
    // focus to document.body, which isn't a descendant of the app div, so
    // div-level handlers would miss events there. The browser's Ctrl+E etc.
    // would take over without this.
    use_hook(|| {
        let window = web_sys::window().unwrap();
        let target: &web_sys::EventTarget = window.unchecked_ref();
        let handle = helpers::dom::add_listener(target, "keydown", move |evt| {
            // Ignore when typing in an input or textarea
            if let Some(active) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.active_element())
            {
                let tag = active.tag_name().to_ascii_lowercase();
                if tag == "input" || tag == "textarea" {
                    return;
                }
            }
            let kb: web_sys::KeyboardEvent = match evt.dyn_into() {
                Ok(k) => k,
                Err(_) => return,
            };
            let key = kb.key();
            let ctrl = kb.ctrl_key() || kb.meta_key();
            match key.as_str() {
                "d" | "D" if !ctrl => {
                    let current = ui.read().dev_panel_open;
                    ui.write().dev_panel_open = !current;
                }
                "n" | "N" if !ctrl => {
                    let current = ui.read().sidebar_open;
                    ui.write().sidebar_open = !current;
                }
                "m" | "M" if !ctrl => {
                    let current = ui.read().agent_panel_open;
                    ui.write().agent_panel_open = !current;
                }
                "f" | "F" if !ctrl => {
                    fit_to_viewport(&graph, &mut ui);
                }
                "e" | "E" if ctrl => {
                    kb.prevent_default();
                    let current = ui.read().agent_launcher_open;
                    ui.write().agent_launcher_open = !current;
                }
                "Escape" => {
                    let mut ui_w = ui.write();
                    if ui_w.agent_launcher_open {
                        ui_w.agent_launcher_open = false;
                    } else if ui_w.connecting_from.is_some() {
                        ui_w.connecting_from = None;
                    } else if ui_w.creating_node.is_some() {
                        ui_w.creating_node = None;
                    }
                }
                _ => {}
            }
        });
        // Leak the handle — listener lives for app lifetime
        std::mem::forget(handle);
    });

    // Check URL for ?github_auth=success|error&code=<code> set by AMS's
    // OAuth callback redirect. Show a toast, then strip the params so
    // refreshing doesn't re-trigger it.
    use_hook(move || {
        let Some(window) = web_sys::window() else { return };
        let Ok(search) = window.location().search() else { return };
        let params = web_sys::UrlSearchParams::new_with_str(&search)
            .ok()
            .and_then(|p| p.get("github_auth").map(|v| (p, v)));
        let Some((p, status)) = params else { return };

        match status.as_str() {
            "success" => toasts.write().push(ToastKind::Success, "GitHub connected"),
            "error" => {
                let code = p.get("code").unwrap_or_default();
                let (kind, msg) = github_error_toast(&code);
                toasts.write().push(kind, msg);
            }
            _ => return,
        }

        // Strip query params so refresh doesn't re-toast
        p.delete("github_auth");
        p.delete("code");
        let remaining = p.to_string().as_string().unwrap_or_default();
        let new_search = if remaining.is_empty() {
            String::new()
        } else {
            format!("?{remaining}")
        };
        if let Ok(hist) = window.history() {
            let path = window.location().pathname().unwrap_or_else(|_| "/".into());
            let hash = window.location().hash().unwrap_or_default();
            let new_url = format!("{path}{new_search}{hash}");
            let _ = hist.replace_state_with_url(&JsValue::NULL, "", Some(&new_url));
        }
    });

    // Effect A: probe `/me` once on mount. If the cookie is valid, populate
    // CurrentUserState and the gated bootstrap effect (Effect B) fires.
    // If 401, stay on the LoginScreen. Other errors are surfaced via the
    // `error` field on CurrentUserState.
    use_effect(move || {
        current_user.write().loading = true;
        wasm_bindgen_futures::spawn_local(async move {
            match net::api::fetch_me().await {
                Ok(user) => {
                    let mut cu = current_user.write();
                    cu.user = Some(user);
                    cu.error = None;
                }
                Err(AuthError::Unauthorized) => {} // expected on first visit
                Err(e) => current_user.write().error = Some(format!("{e}")),
            }
            current_user.write().loading = false;
        });
    });

    // Effect B: main bootstrap. Subscribes to current_user (read at the top)
    // so it re-fires when the user transitions from None → Some after login.
    // Guarded by `bootstrapped` so it doesn't run more than once per session.
    use_effect(move || {
        if current_user.read().user.is_none() || bootstrapped() {
            return;
        }
        bootstrapped.set(true);

        // Subscribe to SSE immediately — handlers that update existing nodes
        // no-op safely on missing nodes; agent.spawned inserts are idempotent
        // (REST overwrites); edge/particle creation for absent nodes is harmless.
        net::sse::connect_sse(net::sse::SseSignals {
            graph, sim, conn, workstreams, ui, particles,
            history_stream, inbox_stream, streaming, ask_user, files,
            github_auth, toasts, users, current_user,
        });

        wasm_bindgen_futures::spawn_local(async move {
            match net::api::fetch_graph().await {
                Ok(resp) => {
                    let mut nodes = HashMap::new();
                    for node_data in resp.nodes {
                        let node: AgentNode = node_data.into();
                        nodes.insert(node.id.clone(), node);
                    }
                    // Filter out edges whose endpoints don't exist as nodes.
                    // AMS may still include edges sourced at the legacy "user"
                    // sentinel; since we no longer render a user node, those
                    // would orphan-render as phantom lines.
                    let edges: HashMap<EdgeKey, Edge> = resp.edges.into_iter()
                        .map(|e| -> Edge { e.into() })
                        .filter(|edge| nodes.contains_key(&edge.from) && nodes.contains_key(&edge.to))
                        .map(|edge| ((edge.from.clone(), edge.to.clone()), edge))
                        .collect();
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

                    *graph.write() = GraphState { nodes, edges, connections, effects };

                    // Fetch user registry (for multi-user sender attribution)
                    if let Ok(user_list) = net::api::fetch_users().await {
                        let mut us = users.write();
                        for u in user_list {
                            us.users.insert(u.id.clone(), u);
                        }
                    }

                    // Fetch GitHub OAuth connection status
                    match net::api::fetch_github_status().await {
                        Ok(state) => github_auth.set(state),
                        Err(e) => web_sys::console::warn_1(
                            &format!("[bootstrap] fetch_github_status failed: {e}").into(),
                        ),
                    }

                    // Connect to viz-server WebSocket for multiplayer presence.
                    // Must run after fetch_users() so the Welcome handler can
                    // resolve display names from the populated UsersState.
                    net::ws::connect_ws(
                        net::ws::WsSignals { presence, users, graph, ui },
                        ws_socket,
                    );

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

                    // Fetch pending ask_user callbacks so questions survive refresh.
                    if let Ok(callbacks) = net::api::fetch_pending_callbacks().await {
                        let g = graph.read();
                        let mut questions = Vec::new();
                        for cb in callbacks {
                            let agent_title = g.nodes.get(&cb.from_agent)
                                .map(|n| n.title.clone())
                                .unwrap_or_else(|| cb.from_agent[..8.min(cb.from_agent.len())].to_string());
                            questions.push(models::PendingQuestion {
                                agent_id: cb.from_agent,
                                agent_title,
                                callback_id: cb.id,
                                question: cb.question.unwrap_or_default(),
                                options: cb.options.unwrap_or_default(),
                                target_user: cb.target_user_id,
                                created_at: js_sys::Date::now() / 1000.0,
                            });
                        }
                        drop(g);
                        if !questions.is_empty() {
                            ask_user.write().pending = questions;
                        }
                    }
                }
                Err(e) => {
                    // Detect cookie expiry / auth loss between /me and bootstrap.
                    // Crude string match — see plan §7. The error format from
                    // net::api fetch helpers is "...returned status 401".
                    if e.contains("status 401") {
                        let mut cu = current_user.write();
                        cu.user = None;
                        cu.error = Some("session expired, please log in again".into());
                        bootstrapped.set(false);
                    } else {
                        // No AMS server — use mock data so the canvas isn't empty.
                        *graph.write() = mock_graph();
                    }
                }
            }
            sim.write().running = true;
        });
    });

    // Broadcast focus (selected agent) changes to viz-server WS.
    use_effect(move || {
        let agent_id = ui.read().selected_node.clone();
        net::ws::send_message(
            &ws_socket,
            &net::ws::ClientMessage::Focus { agent_id },
        );
    });

    let logged_in = current_user.read().user.is_some();

    rsx! {
        document::Link { rel: "icon", href: FAVICON }
        document::Stylesheet { href: MAIN_CSS }
        document::Stylesheet { href: TAILWIND_CSS }
        // LoginScreen is always rendered (per CLAUDE.md "always-render + display
        // toggle" pattern to avoid Dioxus 0.7 VDOM HierarchyRequestError on
        // conditional component insert/remove). It hides itself when logged in.
        LoginScreen { visible: !logged_in }
        div {
            class: if logged_in { "flex flex-col h-screen w-screen overflow-hidden bg-gray-950 text-white" } else { "hidden" },
            Toolbar {}
            div {
                class: "flex flex-1 min-h-0",
                Sidebar {}
                Canvas {}
                // Right sidebar: agent chat panel (toggle with M key)
                {
                    let ui_r = ui.read();
                    let panel_open = ui_r.agent_panel_open;
                    let selected = ui_r.selected_node.clone();
                    drop(ui_r);
                    let is_agent = selected.as_ref().is_some_and(|id| {
                        graph.read().nodes.contains_key(id)
                    });
                    rsx! {
                        if panel_open {
                            if let Some(id) = selected {
                                if is_agent {
                                    AgentPanel { key: "{id}", agent_id: id }
                                }
                            }
                        }
                    }
                }
            }
            StatusBar {}
            // Floating effect cards (agent cards replaced by sidebar)
            {
                let ui_r = ui.read();
                let pinned = ui_r.pinned_cards.clone();
                let selected = ui_r.selected_node.clone();
                drop(ui_r);
                let g = graph.read();
                let effect_ids: std::collections::HashSet<String> = g.effects.keys().cloned().collect();
                drop(g);
                let mut visible: Vec<String> = pinned.into_iter()
                    .filter(|id| effect_ids.contains(id))
                    .collect();
                visible.sort();
                if let Some(id) = selected {
                    if effect_ids.contains(&id) && !visible.contains(&id) {
                        visible.push(id);
                    }
                }
                rsx! {
                    for id in visible {
                        EffectCard { key: "{id}", effect_id: id }
                    }
                }
            }
            if dev_panel_open {
                DevPanel {}
            }
            AgentLauncher {}
            components::shell::questions_panel::QuestionsPanel {}
            FilesPanel {}
            SimLoop {}
        }
        Toasts {}
    }
}

/// Map an AMS GitHub OAuth error code (arriving via `?github_auth=error&code=...`)
/// to a user-facing toast message. Falls back to showing the raw code.
fn github_error_toast(code: &str) -> (ToastKind, String) {
    match code {
        "oauth_denied" => (ToastKind::Info, "GitHub connection cancelled".into()),
        "invalid_state" | "missing_code" | "missing_state" => (
            ToastKind::Error,
            "GitHub authentication failed — please try again".into(),
        ),
        "oauth_exchange_failed" | "github_user_fetch_failed" => (
            ToastKind::Error,
            "GitHub API unreachable — try again later".into(),
        ),
        "db_error" => (
            ToastKind::Error,
            "Could not save GitHub connection — try again".into(),
        ),
        other => (
            ToastKind::Error,
            format!("GitHub connection failed: {other}"),
        ),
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
        Edge { from: "a1".into(), to: "a2".into(), message_count: 12, last_message_at: None, pending_callbacks: HashSet::new(), is_spawn: true, unprocessed_count: 0, pending_callback_count: 0 },
        Edge { from: "a1".into(), to: "a3".into(), message_count: 8, last_message_at: None, pending_callbacks: HashSet::new(), is_spawn: true, unprocessed_count: 0, pending_callback_count: 0 },
        Edge { from: "a2".into(), to: "a4".into(), message_count: 3, last_message_at: None, pending_callbacks: HashSet::from(["mock-cb-1".into()]), is_spawn: false, unprocessed_count: 0, pending_callback_count: 1 },
        Edge { from: "a1".into(), to: "a5".into(), message_count: 2, last_message_at: None, pending_callbacks: HashSet::new(), is_spawn: true, unprocessed_count: 0, pending_callback_count: 0 },
        Edge { from: "a2".into(), to: "a3".into(), message_count: 1, last_message_at: None, pending_callbacks: HashSet::new(), is_spawn: false, unprocessed_count: 0, pending_callback_count: 0 },
    ];
    let edges: HashMap<EdgeKey, Edge> = edge_list.into_iter()
        .map(|e| ((e.from.clone(), e.to.clone()), e))
        .collect();

    GraphState { nodes, edges, connections: Vec::new(), effects: HashMap::new() }
}
