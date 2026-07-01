use dioxus::prelude::*;
use std::collections::HashMap;
use wasm_bindgen::{JsCast, JsValue};

mod bootstrap;
mod components;
mod helpers;
mod models;
mod net;
mod settings;
mod sim;

use bootstrap::{fit_to_viewport, github_error_toast, mock_graph};
use components::agent_launcher::AgentLauncher;
use components::agent_panel::RightDrawer;
use components::canvas::Canvas;
use components::files_panel::FilesPanel;
use components::lightbox::Lightbox;
use components::login_screen::LoginScreen;
use components::overlays::OverlayLayer;
use components::shell::{DevPanel, Toasts, Toolbar};
use components::sim_loop::SimLoop;
use models::{
    resolve_agent_panel_toggle, resolve_create_agent, resolve_escape, AgentPanelToggle,
    CreateAgentOutcome,
};
use models::{
    Action, AgentNode, AgentPanelWidth, AskUserState, AskedEdgesState, AskedQuestionsState,
    ConnectionState, CurrentUserState, DispatcherState, Edge, EdgeKey, EscapeOutcome, FilesState,
    GithubAuthState, GraphState, HistoryStreamState, InboxStreamState, IntegrationsState,
    KeyBinding, Keymap, LightboxState, ModelsState, NodePositions, OverlayFlags, ParticleState,
    PendingSendsState, PointerState, Position, PresenceState, ProviderKeysState, SimState,
    StreamingState, TierModelsState, ToastKind, ToastState, TutorialState, UiState, UsersState,
    WorkstreamInfo, WorkstreamState,
};
use net::api::AuthError;
use settings::{
    DevSettings, SimSettings, UiSettings, DEV_SETTINGS_KEY, SIM_SETTINGS_KEY, UI_SETTINGS_KEY,
};

const FAVICON: Asset = asset!("/assets/favicon.svg");
const MAIN_CSS: Asset = asset!("/assets/main.css");
const TAILWIND_CSS: Asset = asset!("/assets/tailwind.css");

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    let mut graph = use_context_provider(|| Signal::new(GraphState::default()));
    let mut positions = use_context_provider(|| Signal::new(NodePositions::default()));
    let pointer = use_context_provider(|| Signal::new(PointerState::default()));
    let mut ui = use_context_provider(|| Signal::new(UiState::default()));
    // Split out of `UiState` so 60Hz resize-drag writes don't re-render every
    // UI subscriber (mirrors `NodePositions`/`PointerState`).
    let _panel_width = use_context_provider(|| Signal::new(AgentPanelWidth::default()));
    let mut sim = use_context_provider(|| Signal::new(SimState::default()));
    let conn = use_context_provider(|| Signal::new(ConnectionState::default()));
    let dispatcher = use_context_provider(|| Signal::new(DispatcherState::default()));
    let mut workstreams = use_context_provider(|| Signal::new(WorkstreamState::default()));
    let particles = use_context_provider(|| Signal::new(ParticleState::default()));
    let history_stream = use_context_provider(|| Signal::new(HistoryStreamState::default()));
    let inbox_stream = use_context_provider(|| Signal::new(InboxStreamState::default()));
    let streaming = use_context_provider(|| Signal::new(StreamingState::default()));
    let mut ask_user = use_context_provider(|| Signal::new(AskUserState::default()));
    let asked_edges = use_context_provider(|| Signal::new(AskedEdgesState::default()));
    let asked_questions = use_context_provider(|| Signal::new(AskedQuestionsState::default()));
    let _pending_sends = use_context_provider(|| Signal::new(PendingSendsState::default()));
    let files = use_context_provider(|| Signal::new(FilesState::default()));
    let mut current_user = use_context_provider(|| Signal::new(CurrentUserState::default()));
    let mut users = use_context_provider(|| Signal::new(UsersState::default()));
    let mut github_auth = use_context_provider(|| Signal::new(GithubAuthState::default()));
    let mut toasts = use_context_provider(|| Signal::new(ToastState::default()));
    let lightbox = use_context_provider(|| Signal::new(LightboxState::default()));
    let integrations = use_context_provider(|| Signal::new(IntegrationsState::default()));
    let provider_keys = use_context_provider(|| Signal::new(ProviderKeysState::default()));
    let tier_models = use_context_provider(|| Signal::new(TierModelsState::default()));
    let models_registry = use_context_provider(|| Signal::new(ModelsState::default()));
    let presence = use_context_provider(|| Signal::new(PresenceState::default()));
    let tutorial = use_context_provider(|| Signal::new(TutorialState::load()));
    let keymap = use_context_provider(|| Signal::new(Keymap::load()));
    let ws_socket: Signal<Option<web_sys::WebSocket>> =
        use_context_provider(|| Signal::new(None::<web_sys::WebSocket>));

    let dev_panel_open = ui.read().dev_panel_open;
    // `bootstrapped` ensures the main bootstrap (SSE + REST hydration) only
    // runs once per session, even if the user logs out and back in.
    let mut bootstrapped = use_signal(|| false);

    // Load persisted UI/dev settings from localStorage. Runs once before the
    // save effects below so defaults don't overwrite stored values. New keys
    // (`saturn_settings_sim`, `saturn_settings_ui`) win; the legacy combined
    // key is read as a fallback so existing users don't lose their config.
    let mut settings_loaded = use_signal(|| false);
    use_hook(|| {
        let legacy = helpers::storage::get_json::<DevSettings>(DEV_SETTINGS_KEY);

        if let Some(stored) = helpers::storage::get_json::<SimSettings>(SIM_SETTINGS_KEY) {
            sim.write().params = stored.params;
        } else if let Some(params) = legacy.as_ref().and_then(|s| s.sim_params.clone()) {
            sim.write().params = params;
        }

        if let Some(stored) = helpers::storage::get_json::<UiSettings>(UI_SETTINGS_KEY) {
            let mut ui_w = ui.write();
            ui_w.agent_panel_font_scale = stored.font_scale.clamp(0.5, 2.0);
            ui_w.sidebar_open = stored.sidebar_open;
            ui_w.agent_panel_open = stored.agent_panel_open;
            if let Some(v) = stored.typewriter_enabled {
                ui_w.typewriter_enabled = v;
            }
            if let Some(v) = stored.typewriter_rate_cps {
                ui_w.typewriter_rate_cps = v.clamp(30.0, 1500.0);
            }
            if let Some(v) = stored.typewriter_drain_multiplier {
                ui_w.typewriter_drain_multiplier = v.clamp(1.0, 10.0);
            }
            if let Some(v) = stored.show_hotkey_hints {
                ui_w.show_hotkey_hints = v;
            }
            if let Some(v) = stored.show_xyzoom {
                ui_w.show_xyzoom = v;
            }
            if let Some(v) = stored.show_minimap {
                ui_w.show_minimap = v;
            }
        } else if let Some(stored) = legacy {
            let mut ui_w = ui.write();
            if let Some(scale) = stored.font_scale {
                ui_w.agent_panel_font_scale = scale.clamp(0.5, 2.0);
            }
            if let Some(open) = stored.sidebar_open {
                ui_w.sidebar_open = open;
            }
            if let Some(open) = stored.agent_panel_open {
                ui_w.agent_panel_open = open;
            }
        }

        settings_loaded.set(true);
    });

    use_effect(move || {
        if !settings_loaded() {
            return;
        }
        let settings = SimSettings {
            params: sim.read().params.clone(),
        };
        helpers::storage::set_json(SIM_SETTINGS_KEY, &settings);
    });

    use_effect(move || {
        if !settings_loaded() {
            return;
        }
        let ui_r = ui.read();
        let settings = UiSettings {
            font_scale: ui_r.agent_panel_font_scale,
            sidebar_open: ui_r.sidebar_open,
            agent_panel_open: ui_r.agent_panel_open,
            typewriter_enabled: Some(ui_r.typewriter_enabled),
            typewriter_rate_cps: Some(ui_r.typewriter_rate_cps),
            typewriter_drain_multiplier: Some(ui_r.typewriter_drain_multiplier),
            show_hotkey_hints: Some(ui_r.show_hotkey_hints),
            show_xyzoom: Some(ui_r.show_xyzoom),
            show_minimap: Some(ui_r.show_minimap),
        };
        drop(ui_r);
        helpers::storage::set_json(UI_SETTINGS_KEY, &settings);
    });

    use_effect(move || {
        if !settings_loaded() {
            return;
        }
        let bindings = keymap.read().bindings.clone();
        helpers::storage::set_json(settings::KEYMAP_SETTINGS_KEY, &bindings);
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
            let binding = KeyBinding::new(key, ctrl, kb.shift_key(), kb.alt_key());
            // Read+clone the matched action, then drop the keymap guard before
            // mutating other signals.
            let action = keymap.read().lookup(&binding);
            let Some(action) = action else {
                return;
            };
            match action {
                Action::ToggleDevPanel => {
                    let current = ui.read().dev_panel_open;
                    ui.write().dev_panel_open = !current;
                }
                Action::ToggleNodesSidebar => {
                    let current = ui.read().sidebar_open;
                    ui.write().sidebar_open = !current;
                }
                Action::ToggleAgentPanel => {
                    // The panel only mounts for a selected agent, so opening it
                    // with nothing selected renders nothing. Tell the user why
                    // instead of silently no-opping. Closing always works.
                    let (current, has_agent) = {
                        let ui_r = ui.read();
                        let has_agent = ui_r
                            .selected_node
                            .as_ref()
                            .is_some_and(|id| graph.read().nodes.contains_key(id));
                        (ui_r.agent_panel_open, has_agent)
                    };
                    match resolve_agent_panel_toggle(current, has_agent) {
                        AgentPanelToggle::NeedsAgent => toasts
                            .write()
                            .push(ToastKind::Info, "Select an agent to open the agent panel"),
                        AgentPanelToggle::Toggle => {
                            ui.write().agent_panel_open = !current;
                        }
                    }
                }
                Action::FitToViewport => {
                    fit_to_viewport(&positions, &mut ui);
                }
                Action::ToggleAgentLauncher => {
                    kb.prevent_default();
                    let current = ui.read().agent_launcher_open;
                    ui.write().agent_launcher_open = !current;
                }
                Action::CreateAgent => {
                    // Mirror the create button's onclick via the shared decision
                    // fn. The `loaded` flag is set on every bootstrap outcome
                    // (success OR error), so `!loaded` only opens the gate during
                    // the in-flight initial fetch; after that we fail closed.
                    let pk = provider_keys.read();
                    let has_keys = !pk.loaded || pk.summary.any_set();
                    drop(pk);
                    let ui_r = ui.read();
                    let modal_already_open = ui_r.settings_modal_open;
                    let placing = ui_r.creating_node.is_some();
                    drop(ui_r);
                    match resolve_create_agent(has_keys, modal_already_open, placing) {
                        CreateAgentOutcome::OpenByokGate { toast } => {
                            let mut ui_w = ui.write();
                            // Cancel any armed placement — the user can't place
                            // anything until they BYOK, and a lingering
                            // `creating_node = Some` keeps the canvas in
                            // ghost-preview mode behind the modal.
                            ui_w.creating_node = None;
                            ui_w.settings_modal_open = true;
                            drop(ui_w);
                            if toast {
                                toasts.write().push(
                                    ToastKind::Info,
                                    "Add an LLM API key to spawn agents".to_string(),
                                );
                            }
                        }
                        CreateAgentOutcome::CancelPlacement => ui.write().creating_node = None,
                        CreateAgentOutcome::ArmPlacement => {
                            let mut ui_w = ui.write();
                            ui_w.restoring_agent = None;
                            ui_w.creating_node = Some("agent");
                        }
                    }
                }
                Action::EscapeOrSettings => {
                    // Build the overlay snapshot from a single ui read plus the
                    // two sibling context signals, drop all guards, then write.
                    let flags = {
                        let ui_r = ui.read();
                        OverlayFlags {
                            settings_open: ui_r.settings_modal_open,
                            lightbox_open: lightbox.read().url.is_some(),
                            tutorial_launched: tutorial.read().launched,
                            agent_launcher_open: ui_r.agent_launcher_open,
                            creating_node: ui_r.creating_node.is_some(),
                            restoring_agent: ui_r.restoring_agent.is_some(),
                            questions_panel_open: ui_r.questions_panel_open,
                            files_panel_open: ui_r.files_panel_open,
                            dev_panel_open: ui_r.dev_panel_open,
                            agent_panel_open: ui_r.agent_panel_open,
                            sidebar_open: ui_r.sidebar_open,
                        }
                    };
                    match resolve_escape(&flags) {
                        EscapeOutcome::Ignore => {}
                        EscapeOutcome::CloseLauncher => ui.write().agent_launcher_open = false,
                        EscapeOutcome::ClearCreatingNode => ui.write().creating_node = None,
                        EscapeOutcome::ClearRestoring => ui.write().restoring_agent = None,
                        EscapeOutcome::CloseQuestions => ui.write().questions_panel_open = false,
                        EscapeOutcome::CloseFiles => ui.write().files_panel_open = false,
                        EscapeOutcome::CloseDevPanel => ui.write().dev_panel_open = false,
                        EscapeOutcome::ClosePanels => {
                            let mut ui_w = ui.write();
                            ui_w.agent_panel_open = false;
                            ui_w.sidebar_open = false;
                        }
                        EscapeOutcome::OpenSettings => ui.write().settings_modal_open = true,
                    }
                }
            }
        });
        // Leak the handle — listener lives for app lifetime
        std::mem::forget(handle);
    });

    // Global pointer tracking. The placement ghost (graph layer) paints at
    // `PointerState.last_mouse_*` the instant placement is armed (C hotkey,
    // Create button, restore). The canvas only refreshes that position on its
    // own mouse events, so without a window-level tracker the ghost would paint
    // at a stale position until the first move over the canvas. Stored
    // canvas-element-relative (clientX/Y minus the canvas rect) so it composes
    // with `Camera::screen_to_world`. Skipped while panning or dragging a node,
    // where the canvas's own handlers keep `last_mouse_*` current in the same
    // canvas-element frame.
    use_hook(|| {
        let window = web_sys::window().unwrap();
        let target: &web_sys::EventTarget = window.unchecked_ref();
        let mut pointer = pointer;
        let handle = helpers::dom::add_listener(target, "mousemove", move |evt| {
            let skip = ui
                .try_read()
                .map(|u| u.panning || u.dragging_node.is_some())
                .unwrap_or(true);
            if skip {
                return;
            }
            let Ok(me) = evt.dyn_into::<web_sys::MouseEvent>() else {
                return;
            };
            let Some((x, y)) =
                helpers::dom::client_to_canvas(me.client_x() as f64, me.client_y() as f64)
            else {
                return;
            };
            if let Ok(mut p) = pointer.try_write() {
                p.last_mouse_x = x;
                p.last_mouse_y = y;
            }
        });
        // Leak the handle — listener lives for app lifetime
        std::mem::forget(handle);
    });

    // Check URL for ?github_auth=success|error set by Saturn's GitHub callback
    // redirects. The error label rides `code` (install flow) or `err` (manifest
    // flow); read either. Show a toast, then strip the params so refreshing
    // doesn't re-trigger it.
    use_hook(move || {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(search) = window.location().search() else {
            return;
        };
        let params = web_sys::UrlSearchParams::new_with_str(&search)
            .ok()
            .and_then(|p| p.get("github_auth").map(|v| (p, v)));
        let Some((p, status)) = params else { return };

        match status.as_str() {
            "success" => toasts.write().push(ToastKind::Success, "GitHub connected"),
            "error" => {
                // The install callback labels errors with `code`; the manifest
                // callback uses `err` (its `code` param is the secret conversions
                // code, never reflected here). Accept either.
                let code = p
                    .get("err")
                    .filter(|s| !s.is_empty())
                    .or_else(|| p.get("code"))
                    .unwrap_or_default();
                let (kind, msg) = github_error_toast(&code);
                toasts.write().push(kind, msg);
            }
            _ => return,
        }

        // Strip query params so refresh doesn't re-toast
        p.delete("github_auth");
        p.delete("code");
        p.delete("err");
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
                    // Reconcile stored timezone against the browser's current
                    // zone. Catches the "user moved + repeat-logged-in" path
                    // that POST /login on first login already covered. Silent:
                    // a failure here doesn't block app boot.
                    if let Some(browser_tz) = helpers::timezone::browser_timezone() {
                        if user.timezone.as_deref() != Some(browser_tz.as_str()) {
                            wasm_bindgen_futures::spawn_local(async move {
                                if let Err(e) = net::api::set_timezone(Some(&browser_tz)).await {
                                    web_sys::console::warn_1(
                                        &format!("[bootstrap] set_timezone failed: {e}").into(),
                                    );
                                }
                            });
                        }
                    }
                    let mut cu = current_user.write();
                    cu.user = Some(user);
                    cu.error = None;
                }
                Err(AuthError::Unauthorized) => {} // expected on first visit
                Err(e) => current_user.write().error = Some(format!("{e}")),
            }
            let mut cu = current_user.write();
            cu.loading = false;
            cu.bootstrap_complete = true;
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
            graph,
            positions,
            sim,
            conn,
            dispatcher,
            workstreams,
            ui,
            particles,
            history_stream,
            inbox_stream,
            streaming,
            ask_user,
            asked_edges,
            asked_questions,
            files,
            github_auth,
            toasts,
            users,
            current_user,
            integrations,
            provider_keys,
            tier_models,
            models_registry,
        });

        // BYOK + tier-model + model-registry bootstrap — runs as a SIBLING
        // task to the graph fetch below (not nested inside its Ok arm). If
        // the graph fetch fails and we fall back to mock_graph, this still
        // completes — the spawn-gate would otherwise stay open forever
        // because `loaded` wouldn't get set. Four independent GETs run
        // concurrently via join4; `loaded = true` is asserted on every
        // outcome so the gate fails CLOSED on network errors.
        wasm_bindgen_futures::spawn_local(async move {
            let (pk_res, tm_res, dt_res, re_res, models_res) = futures_util::future::join5(
                net::api::fetch_provider_keys(),
                net::api::fetch_tier_models(),
                net::api::fetch_default_tier(),
                net::api::fetch_default_reasoning_effort(),
                net::api::fetch_models(),
            )
            .await;

            {
                let mut provider_keys = provider_keys;
                let mut st = provider_keys.write();
                match pk_res {
                    Ok(summary) => st.summary = summary,
                    Err(e) => {
                        helpers::errors::report_api_error(&mut toasts, "Fetch provider keys", &e)
                    }
                }
                st.loaded = true;
            }

            {
                let mut tier_models = tier_models;
                let mut st = tier_models.write();
                match tm_res {
                    Ok(tiers) => st.tiers = tiers,
                    Err(e) => {
                        helpers::errors::report_api_error(&mut toasts, "Fetch tier models", &e)
                    }
                }
                match dt_res {
                    Ok(tier) => st.default_tier = tier,
                    Err(e) => {
                        helpers::errors::report_api_error(&mut toasts, "Fetch default tier", &e)
                    }
                }
                match re_res {
                    Ok(value) => st.default_reasoning_effort = value,
                    Err(e) => helpers::errors::report_api_error(
                        &mut toasts,
                        "Fetch default reasoning effort",
                        &e,
                    ),
                }
                st.loaded = true;
            }

            {
                let mut models_registry = models_registry;
                let mut st = models_registry.write();
                match models_res {
                    Ok(models) => st.models = models,
                    Err(e) => helpers::errors::report_api_error(&mut toasts, "Fetch models", &e),
                }
                st.loaded = true;
            }
        });

        wasm_bindgen_futures::spawn_local(async move {
            match net::api::fetch_graph().await {
                Ok(resp) => {
                    let mut nodes = HashMap::new();
                    for node_data in resp.nodes {
                        let node: AgentNode = node_data.into();
                        nodes.insert(node.id.clone(), node);
                    }
                    // Keep only edges whose endpoints both exist as persistent
                    // nodes. Drops edges sourced at the legacy "user" sentinel
                    // (no user node → orphan phantom lines) and edges touching
                    // an ephemeral fork — the latter mirrors the live
                    // `handle_message_sent` skip so an in-flight `ask_agent`
                    // doesn't rehydrate as a stray solid line to the orbiting
                    // fork. See `net::api::keep_bootstrap_edge`.
                    let edges: HashMap<EdgeKey, Edge> = resp
                        .edges
                        .into_iter()
                        .map(|e| -> Edge { e.into() })
                        .filter(|edge| net::api::keep_bootstrap_edge(&nodes, &edge.from, &edge.to))
                        .map(|edge| ((edge.from.clone(), edge.to.clone()), edge))
                        .collect();
                    // Wholesale replace — any SSE mutations (status, inbox counts) applied
                    // during the fetch window are transiently lost but refreshed by the
                    // next SSE event. A merge-based approach would preserve them but adds
                    // complexity for a ~100-500ms window that self-heals.

                    // Seed positions for every agent before flipping the graph.
                    // Welcome (WS) will overlay server-persisted positions once
                    // the socket connects.
                    {
                        let mut pos_w = positions.write();
                        for id in nodes.keys() {
                            let (x, y) = net::api::initial_position_for(id);
                            pos_w
                                .positions
                                .entry(id.clone())
                                .or_insert_with(|| Position::at(x, y));
                        }
                    }

                    *graph.write() = GraphState { nodes, edges };

                    // Fetch user registry (for multi-user sender attribution)
                    match net::api::fetch_users().await {
                        Ok(user_list) => {
                            let mut us = users.write();
                            for u in user_list {
                                us.users.insert(u.id.clone(), u);
                            }
                        }
                        Err(e) => helpers::errors::report_api_error(&mut toasts, "Fetch users", &e),
                    }

                    // Fetch GitHub OAuth connection status
                    match net::api::fetch_github_status().await {
                        Ok(state) => github_auth.set(state),
                        Err(e) => helpers::errors::report_api_error(
                            &mut toasts,
                            "Fetch GitHub status",
                            &e,
                        ),
                    }

                    // Connect to viz-server WebSocket for multiplayer presence.
                    // Must run after fetch_users() so the Welcome handler can
                    // resolve display names from the populated UsersState.
                    net::ws::connect_ws(
                        net::ws::WsSignals {
                            presence,
                            users,
                            graph,
                            positions,
                            ui,
                        },
                        ws_socket,
                    );

                    // Fallback gate: if Welcome hasn't flipped
                    // `positions.authoritative` within 1.5s (WS failed,
                    // viz-server offline, slow network), flip it anyway so
                    // GraphLayer + auto-fit don't hang on a blank canvas.
                    // Seeded ring positions become canonical in that case.
                    {
                        let mut positions = positions;
                        wasm_bindgen_futures::spawn_local(async move {
                            gloo_timers::future::TimeoutFuture::new(1500).await;
                            if let Ok(mut p) = positions.try_write() {
                                if !p.authoritative {
                                    p.authoritative = true;
                                }
                            }
                        });
                    }

                    // Fetch workstreams
                    match net::api::fetch_workstreams().await {
                        Ok(ws_data) => {
                            let mut ws = WorkstreamState::default();
                            for wd in ws_data {
                                ws.workstreams.insert(
                                    wd.id.clone(),
                                    WorkstreamInfo {
                                        color: helpers::color::workstream_color(&wd.id),
                                        id: wd.id,
                                        agent_count: wd.agent_count,
                                    },
                                );
                            }
                            *workstreams.write() = ws;
                        }
                        Err(e) => {
                            helpers::errors::report_api_error(&mut toasts, "Fetch workstreams", &e)
                        }
                    }

                    // Fetch pending ask_user callbacks so questions survive refresh.
                    match net::api::fetch_pending_callbacks().await {
                        Ok(callbacks) => {
                            let g = graph.read();
                            let mut questions = Vec::new();
                            for cb in callbacks {
                                // `/callbacks/pending` returns user-facing callbacks; in
                                // practice the asker is always an agent. Defensive skip
                                // if the wire shape ever broadens to user/system askers.
                                let Some(agent_id) =
                                    cb.asker.id.filter(|_| cb.asker.kind == "agent")
                                else {
                                    continue;
                                };
                                let agent_title = g
                                    .nodes
                                    .get(&agent_id)
                                    .map(|n| n.title.clone())
                                    .unwrap_or_else(|| {
                                        agent_id[..8.min(agent_id.len())].to_string()
                                    });
                                questions.push(models::PendingQuestion {
                                    agent_id,
                                    agent_title,
                                    callback_id: cb.id,
                                    question: cb.question.unwrap_or_default(),
                                    options: cb.options.unwrap_or_default(),
                                    sub_questions: cb.sub_questions.unwrap_or_default(),
                                    target_user: cb.target_user_id,
                                    purpose: cb.purpose,
                                    created_at: cb.created_at as f64,
                                });
                            }
                            drop(g);
                            if !questions.is_empty() {
                                ask_user.write().pending = questions;
                            }
                        }
                        Err(e) => helpers::errors::report_api_error(
                            &mut toasts,
                            "Fetch pending callbacks",
                            &e,
                        ),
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
                        // No Saturn server — toast so the mock-graph mode is visible,
                        // then fall back to mock data so the canvas isn't empty.
                        helpers::errors::report_api_error(
                            &mut toasts,
                            "Couldn't reach Saturn — showing mock graph",
                            &e,
                        );
                        let (mock_g, mock_pos) = mock_graph();
                        *graph.write() = mock_g;
                        *positions.write() = mock_pos;
                    }
                }
            }
            sim.write().running = true;
        });
    });

    // Broadcast focus (selected agent) changes to viz-server WS.
    use_effect(move || {
        let agent_id = ui.read().selected_node.clone();
        net::ws::send_message(&ws_socket, &net::ws::ClientMessage::Focus { agent_id });
    });

    // Auto-fit on first load — same effect as pressing F once nodes have
    // populated. Runs once per session, gated by `auto_fit_done`, and gated
    // on `positions.authoritative` so the fit happens against the user's
    // saved layout (not the seeded ring fallbacks).
    //
    // The effect fires after vdom commit, by which point the canvas has
    // been mounted for hundreds of ms (since login flipped logged_in true).
    // So `get_bounding_client_rect()` inside `fit_to_viewport` returns real
    // dimensions immediately — no async delay needed. We also flip
    // `display_ready` here in the same effect tick, so GraphLayer's next
    // render sees nodes + camera as one atomic state. The user goes from
    // "backdrop only" straight to "nodes at their fitted position", no
    // intermediate seeded-camera frame.
    let mut auto_fit_done = use_signal(|| false);
    use_effect(move || {
        if auto_fit_done() {
            return;
        }
        let p = positions.read();
        if !p.authoritative || p.positions.is_empty() {
            return;
        }
        drop(p);
        auto_fit_done.set(true);
        fit_to_viewport(&positions, &mut ui);
        if let Ok(mut p) = positions.try_write() {
            p.display_ready = true;
        }
    });

    let cu = current_user.read();
    let logged_in = cu.user.is_some();
    let bootstrap_complete = cu.bootstrap_complete;
    drop(cu);
    // Hide both LoginScreen and the app shell until the initial /me probe
    // resolves. Without this gate, a logged-in user sees "Sign in with
    // Google" for ~50-200ms before the auth check completes and the app
    // takes over.
    let show_login = bootstrap_complete && !logged_in;
    let show_app = bootstrap_complete && logged_in;

    // Dev gallery for the Spotlight primitive — `?spotlight_demo=1`. Read once.
    let spotlight_demo_on = use_hook(components::shell::demo_enabled);

    rsx! {
        document::Link { rel: "icon", r#type: "image/svg+xml", href: FAVICON }
        document::Stylesheet { href: MAIN_CSS }
        document::Stylesheet { href: TAILWIND_CSS }
        // LoginScreen is always rendered (per CLAUDE.md "always-render + display
        // toggle" pattern to avoid Dioxus 0.7 VDOM HierarchyRequestError on
        // conditional component insert/remove). It hides itself when logged in
        // or before the /me probe has finished.
        LoginScreen { visible: show_login }
        div {
            class: if show_app { "flex flex-col h-screen w-screen overflow-hidden bg-gray-950 text-white" } else { "hidden" },
            Toolbar {}
            div {
                // `relative` anchors the absolute right chat drawer (RightDrawer)
                // to this row so it overlays the canvas instead of reserving
                // flex width — the canvas keeps full width underneath.
                class: "relative flex flex-1 min-h-0",
                // Canvas + floating HUD overlays. The wrapper is `relative` so
                // OverlayLayer's `absolute inset-0` anchors to the canvas area
                // (not the viewport), keeping panels off the toolbar.
                div {
                    // Anchor target for tutorial "watch the swarm" steps.
                    id: "tutorial-canvas",
                    class: "relative flex-1 min-h-0 flex",
                    Canvas {}
                    OverlayLayer {}
                }
                // Right chat drawer: slides in/out over the canvas (toggle with
                // M key). Owns its own open/close animation + mount lifecycle.
                RightDrawer {}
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
        Lightbox {}
        if show_app {
            components::tutorial::TutorialOverlay {}
        }
        if spotlight_demo_on {
            components::shell::SpotlightDemo {}
        }
    }
}
