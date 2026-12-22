use dioxus::prelude::*;
use std::collections::HashMap;
use wasm_bindgen::{JsCast, JsValue};

mod bindings;
mod bootstrap;
mod components;
mod debug_transcript;
mod helpers;
mod models;
mod net;
#[cfg(feature = "ui-production")]
mod production;
mod render_health;
mod settings;
mod sim;

use bootstrap::{fit_to_viewport, github_error_toast, mock_graph, should_auto_fit};
use components::agent_launcher::AgentLauncher;
use components::agent_panel::RightDrawer;
use components::canvas::Canvas;
use components::files_panel::FilesPanel;
use components::lightbox::Lightbox;
use components::login_screen::LoginScreen;
use components::overlays::OverlayLayer;
use components::shell::{use_dialog_notification_host, DevPanel, Toasts, Toolbar};
use components::sim_loop::SimLoop;
use models::{resolve_agent_panel_toggle, resolve_escape, AgentPanelToggle};
use models::{
    Action, AgentNode, AgentPanelWidth, AskUserState, AskedEdgesState, AskedQuestionsState,
    AvatarModalState, BoxSelectState, CameraState, ConnectionState, CurrentUserState,
    DispatcherState, DraftsState, Edge, EdgeKey, EscapeOutcome, FilesState, GithubAuthState,
    GithubPatState, GraphState, HistoryScrollState, HistoryStreamState, HostGrantsRevision,
    InboxStreamState, IntegrationsState, KeyBinding, LightboxState, ModelContextState, ModelsState,
    NodePositions, OverlayFlags, ParticleState, PendingBuiltinKeysState, PendingSendsState,
    PointerState, Position, PresenceState, ProviderKeysState, SimState, StreamingState,
    TierModelsState, ToastKind, ToastState, TutorialState, UiState, UsersState, WebSearchState,
};
use net::{api::AuthError, github_grant::GithubGrantStatus};
use saturn_app_client::dom::{active, add_listener};
use settings::{DraftSettings, SimSettings, UiSettings, SIM_SETTINGS_KEY, UI_SETTINGS_KEY};

/// Retry cadence/cap for auto-fit while `#canvas` has no laid-out area yet
/// (0×0 until styles apply); the cap force-latches so rendering can't stall.
const AUTO_FIT_RETRY_MS: u32 = 100;
const AUTO_FIT_MAX_RETRIES: u32 = 40;

const FAVICON: Asset = asset!("/assets/favicon.svg");
const MAIN_CSS: Asset = asset!("/assets/main.css");
const TAILWIND_CSS: Asset = asset!("/assets/tailwind.css");

fn main() {
    if saturn_app_client::scenes::detached() {
        dioxus::launch(saturn_app_client::scenes::SceneWindow);
        return;
    }
    #[cfg(feature = "ui-production")]
    if production::work::window::detached() {
        dioxus::launch(production::work::window::WorkWindow);
        return;
    }
    // Read-only stored-transcript debug root; the server's auth layer gates every row.
    if debug_transcript::requested().is_some() {
        dioxus::launch(debug_transcript::TranscriptViewer);
        return;
    }
    #[cfg(target_arch = "wasm32")]
    render_health::install_panic_hook();
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    let operator_bootstrap = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(Some(
            bootstrap::operator::consume_fragment(),
        )))
    });
    let mut authorization_ready = use_signal(|| false);
    let mut graph = use_context_provider(|| Signal::new(GraphState::default()));
    let mut positions = use_context_provider(|| Signal::new(NodePositions::default()));
    let mut pointer = use_context_provider(|| Signal::new(PointerState::default()));
    let mut ui = use_context_provider(|| Signal::new(UiState::default()));
    let mut camera = use_context_provider(|| Signal::new(CameraState::default()));
    let mut box_select = use_context_provider(|| Signal::new(BoxSelectState::default()));
    // Split out so 60Hz drag writes don't re-render every UiState subscriber.
    // Seeded from localStorage: resized width survives reloads.
    let panel_width = use_context_provider(|| {
        let stored = helpers::storage::get_json::<f64>(settings::PANEL_WIDTH_KEY)
            .and_then(components::agent_panel::sanitize_stored_panel_width);
        Signal::new(AgentPanelWidth(stored))
    });
    let mut sim = use_context_provider(|| Signal::new(SimState::default()));
    use_context_provider(|| Signal::new(ConnectionState::default()));
    use_context_provider(|| Signal::new(DispatcherState::default()));
    // The production root uses these same providers/bootstrap, never a second App.
    #[cfg(feature = "ui-production")]
    let production_ui_on = use_hook(production::requested);
    #[cfg(not(feature = "ui-production"))]
    let production_ui_on = false;

    // Fixed for this page load: no producers without a graph to drain them.
    use_context_provider(|| {
        Signal::new(ParticleState {
            disabled: production_ui_on,
            ..Default::default()
        })
    });
    use_context_provider(HistoryScrollState::default);
    use_context_provider(|| Signal::new(HistoryStreamState::default()));
    use_context_provider(|| Signal::new(InboxStreamState::default()));
    use_context_provider(|| Signal::new(StreamingState::default()));
    let mut ask_user = use_context_provider(|| Signal::new(AskUserState::default()));
    use_context_provider(|| Signal::new(AskedEdgesState::default()));
    use_context_provider(|| Signal::new(AskedQuestionsState::default()));
    let mut pending_sends = use_context_provider(|| Signal::new(PendingSendsState::default()));
    use_context_provider(|| Signal::new(FilesState::default()));
    let mut current_user = use_context_provider(|| Signal::new(CurrentUserState::default()));
    let mut users = use_context_provider(|| Signal::new(UsersState::default()));
    let mut github_auth = use_context_provider(|| Signal::new(GithubAuthState::default()));
    let mut github_pat = use_context_provider(|| Signal::new(GithubPatState::default()));
    let github_can_grant = use_context_provider(|| GithubGrantStatus::new(current_user));
    let mut toasts = use_context_provider(|| Signal::new(ToastState::default()));
    use_dialog_notification_host();
    let mut lightbox = use_context_provider(|| Signal::new(LightboxState::default()));
    use_context_provider(|| Signal::new(AvatarModalState::default()));
    use_context_provider(|| Signal::new(IntegrationsState::default()));
    let mut provider_keys = use_context_provider(|| Signal::new(ProviderKeysState::default()));
    use_context_provider(|| Signal::new(PendingBuiltinKeysState::default()));
    let mut tier_models = use_context_provider(|| Signal::new(TierModelsState::default()));
    let mut models_registry = use_context_provider(|| Signal::new(ModelsState::default()));
    // Self-host Codex sign-in status, shared so `codex.auth_invalidated` can
    // fail a mounted Settings closed. None until loaded / on hosted builds.
    use_context_provider(|| Signal::new(None::<models::CodexStatus>));
    use_context_provider(|| Signal::new(models::CodexStatusRequestRevision::default()));
    let mut model_context = use_context_provider(|| Signal::new(ModelContextState::default()));
    use_context_provider(|| Signal::new(WebSearchState::default()));
    let presence = use_context_provider(|| Signal::new(PresenceState::default()));
    // Seeded from localStorage: draft text survives reloads (files/priority don't).
    let mut drafts = use_context_provider(|| {
        let stored = helpers::storage::get_json::<DraftSettings>(&settings::drafts_key())
            .unwrap_or_default();
        Signal::new(DraftsState::from_texts(stored.chat, stored.ask))
    });
    use_context_provider(|| Signal::new(HostGrantsRevision::default()));
    use_context_provider(|| Signal::new(models::SkillLoadoutRevision::default()));
    use_context_provider(|| Signal::new(models::ToolApprovalRevision::default()));
    use_context_provider(|| Signal::new(models::WorkState::default()));
    use_context_provider(|| Signal::new(models::RecentSendsState::default()));
    let tutorial = use_context_provider(|| Signal::new(TutorialState::load()));
    let keymap = bindings::use_keymap();
    let ws_socket: Signal<Option<web_sys::WebSocket>> =
        use_context_provider(|| Signal::new(None::<web_sys::WebSocket>));
    let sse_signals = net::sse::SseSignals::from_context();

    // Memos keep `App` from re-rendering on every `UiState` write.
    let dev_panel_open = use_memo(move || ui.read().dev_panel_open);
    let selected_node = use_memo(move || ui.read().selected_node.clone());
    // Ensures the main bootstrap (SSE + REST hydration) runs once per session.
    let mut bootstrapped = use_signal(|| false);

    // Load before the save effects run (else defaults overwrite).
    let mut settings_loaded = use_signal(|| false);
    use_hook(|| {
        if let Some(stored) = helpers::storage::get_json::<SimSettings>(SIM_SETTINGS_KEY) {
            sim.write().params = stored.params;
        }

        if let Some(stored) = helpers::storage::get_json::<UiSettings>(UI_SETTINGS_KEY) {
            stored.apply(&mut ui.write());
        }

        settings_loaded.set(true);
    });

    let (sim_settings, ui_settings) = settings_projections(sim, ui, settings_loaded);
    use_effect(move || {
        if let Some(params) = sim_settings() {
            helpers::storage::set_json(SIM_SETTINGS_KEY, &SimSettings { params });
        }
    });
    use_effect(move || {
        if let Some(settings) = ui_settings() {
            helpers::storage::set_json(UI_SETTINGS_KEY, &settings);
        }
    });

    // Memo dedupes the text projection so file/height churn skips localStorage.
    let draft_texts = use_memo(move || drafts.read().persisted_texts());
    use_effect(move || {
        let (chat, ask) = draft_texts();
        helpers::storage::set_json(&settings::drafts_key(), &DraftSettings { chat, ask });
    });

    // Bind on window (not the app div) so shortcuts fire regardless of focus.
    use_hook(|| {
        let window = web_sys::window().unwrap();
        let target: &web_sys::EventTarget = window.unchecked_ref();
        let handle = add_listener(target, "keydown", move |evt| {
            // Do not run legacy canvas/overlay actions under the new view tree.
            if production_ui_on {
                return;
            }
            let Ok(kb) = evt.dyn_into::<web_sys::KeyboardEvent>() else {
                return;
            };
            // A claimed key (default prevented) is dead: a mid-dispatch
            // re-render can replay the press that committed an answer.
            if kb.default_prevented() {
                return;
            }
            let target_tag = kb
                .target()
                .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                .map(|el| el.tag_name());
            let focus_tag = active().map(|el| el.tag_name());
            if components::shell::question_answer::editable_key_origin(
                target_tag.as_deref(),
                focus_tag.as_deref(),
            ) {
                return;
            }
            let key = kb.key();
            let ctrl = kb.ctrl_key() || kb.meta_key();
            let binding = KeyBinding::new(key, ctrl, kb.shift_key(), kb.alt_key());
            // Drop the keymap guard before mutating other signals below.
            let action = keymap.read().lookup(&binding);
            let Some(action) = action else {
                return;
            };
            match action {
                Action::NewWindow
                | Action::CloseWindow
                | Action::ZoomIn
                | Action::ZoomOut
                | Action::ResetZoom => (),
                Action::ToggleDevPanel => ui.with_mut(|u| u.dev_panel_open = !u.dev_panel_open),
                Action::ToggleNodesSidebar => ui.with_mut(|u| u.sidebar_open = !u.sidebar_open),
                Action::ToggleAgentPanel => {
                    // Panel needs a selected agent; toast instead of no-opping silently.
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
                        AgentPanelToggle::Toggle => ui.write().agent_panel_open = !current,
                    }
                }
                Action::FitToViewport => {
                    // Guards are statement-temporaries: dropped before the fit
                    // writes `ui`.
                    let inset = components::agent_panel::drawer_inset(
                        &ui.read(),
                        &graph.read(),
                        panel_width.read().0,
                        components::agent_panel::viewport_width(),
                    );
                    fit_to_viewport(&positions, &mut camera, inset);
                }
                Action::ToggleAgentLauncher => {
                    kb.prevent_default();
                    ui.with_mut(|u| u.agent_launcher_open = !u.agent_launcher_open);
                }
                Action::CreateAgent => {
                    // Fails open mid-fetch only; fails closed once loaded.
                    let has_keys =
                        models::can_spawn_agents(&provider_keys.read(), &models_registry.read());
                    models::request_create_agent(has_keys, ui, toasts);
                }
                Action::EscapeOrSettings => {
                    // Snapshot from one ui read + sibling signals, drop guards, then write.
                    let flags = {
                        let ui_r = ui.read();
                        OverlayFlags {
                            settings_open: ui_r.settings_modal_open,
                            lightbox_open: lightbox.read().url.is_some(),
                            tutorial_launched: tutorial.read().launched,
                            box_select_active: !box_select.read().is_inactive(),
                            dragging_node: ui_r.dragging_node.is_some(),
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
                        EscapeOutcome::DismissBoxSelect => box_select.write().clear(),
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
        std::mem::forget(handle);
    });

    // Avoids ghost-paint at a stale last_mouse_* before first move; pan/drag keeps it live.
    use_hook(|| {
        // Only the legacy canvas reads PointerState.
        if production_ui_on {
            return;
        }
        let window = web_sys::window().unwrap();
        let target: &web_sys::EventTarget = window.unchecked_ref();
        let handle = add_listener(target, "mousemove", move |evt| {
            let panning = camera.try_read().map(|c| c.panning).unwrap_or(true);
            let skip = panning
                || ui
                    .try_read()
                    .map(|u| u.dragging_node.is_some())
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
        std::mem::forget(handle);
    });

    // Toasts on ?github_auth=..., then strips params so refresh doesn't re-trigger.
    use_effect(move || {
        if !authorization_ready() {
            return;
        }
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
            // Install finished on github.com (no local flow): reconcile picks
            // it up — force a fresh status so adoption happens right now.
            "pending" => {
                if current_user.read().user.is_none() {
                    return;
                }
                toasts
                    .write()
                    .push(ToastKind::Info, "Finishing GitHub setup…");
                let mut ga = github_auth;
                let mut gp = github_pat;
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(state) = github_can_grant.fetch(true).await {
                        ga.set(state.auth);
                        gp.set(state.pat);
                    }
                });
            }
            "error" => {
                // Install callback param is `code`, manifest's is `err`; accept both.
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

    // Probes /me: valid cookie triggers Effect B; 401 -> LoginScreen, else error shown.
    use_effect(move || {
        current_user.write().loading = true;
        let Some(bootstrap) = operator_bootstrap.borrow_mut().take() else {
            return;
        };
        wasm_bindgen_futures::spawn_local(async move {
            let authorization = match bootstrap {
                Ok(Some(token)) => net::api::authorize_operator(&token).await,
                Ok(None) => Ok(()),
                Err(message) => Err(AuthError::Network(message.into())),
            };
            if let Err(error) = authorization {
                let mut cu = current_user.write();
                cu.error = Some(error.to_string());
                cu.loading = false;
                cu.bootstrap_complete = true;
                return;
            }
            authorization_ready.set(true);
            match net::api::accept_pending_invite().await {
                Some(Ok(())) => toasts.write().push(ToastKind::Success, "Joined canvas"),
                Some(Err(message)) => toasts.write().push(ToastKind::Error, message),
                None => {}
            }
            match net::api::fetch_me_bootstrap().await {
                Ok(user) => {
                    // Sync stored timezone to browser's; failures are silent.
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
                    cu.sign_in(user);
                }
                Err(AuthError::Unauthorized) => {} // expected on first visit
                Err(e) => current_user.write().error = Some(format!("{e}")),
            }
            let mut cu = current_user.write();
            cu.loading = false;
            cu.bootstrap_complete = true;
        });
    });

    let mut owner = use_signal(|| None::<String>);
    let mut signed_in = use_signal(|| None::<String>);
    let viewer = current_user.read().id();
    if *signed_in.peek() != viewer {
        if viewer.is_some() {
            if owner.peek().is_some() && *owner.peek() != viewer {
                for draft in drafts.peek().chat.values() {
                    helpers::dom::revoke_object_urls(&draft.files);
                }
                drafts.set(DraftsState::default());
                ui.write().selected_node = None;
            }
            owner.set(viewer.clone());
        }
        pending_sends.set(PendingSendsState::default());
        lightbox.set(LightboxState::default());
        net::sse::change_viewer(sse_signals, viewer.as_deref());
        signed_in.set(viewer);
    }

    // User-facing asks must never survive an authenticated identity change.
    use_effect(move || {
        let user_id = current_user.read().id();
        if github_can_grant.sync_user(user_id.as_deref()) && user_id.is_some() {
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(state) = github_can_grant.fetch(false).await {
                    github_auth.set(state.auth);
                    github_pat.set(state.pat);
                }
            });
        }
        if ask_user.write().sync_user(user_id.as_deref()) && user_id.is_some() {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = net::sse::refresh_pending_questions(
                    ask_user,
                    graph,
                    current_user,
                    github_can_grant,
                )
                .await;
            });
        }
    });

    // Effect B: main bootstrap; re-fires on user None→Some, runs once per session.
    use_effect(move || {
        if current_user.read().user.is_none() || bootstrapped() {
            return;
        }
        bootstrapped.set(true);

        // Runs even if the graph fetch fails: `loaded` closes the spawn gate.
        wasm_bindgen_futures::spawn_local(async move {
            let (keys, tiers, tier, effort, models) = futures_util::future::join5(
                net::api::fetch_provider_keys(),
                net::api::fetch_tier_models(),
                net::api::fetch_default_tier(),
                net::api::fetch_default_reasoning_effort(),
                net::api::fetch_models(),
            )
            .await;
            {
                let mut st = provider_keys.write();
                if let Some(summary) = reported(&mut toasts, "Fetch provider keys", keys) {
                    st.summary = summary;
                }
                st.loaded = true;
            }
            {
                let mut st = tier_models.write();
                if let Some(tiers) = reported(&mut toasts, "Fetch tier models", tiers) {
                    st.tiers = tiers;
                }
                if let Some(tier) = reported(&mut toasts, "Fetch default tier", tier) {
                    st.default_tier = tier;
                }
                let effort = reported(&mut toasts, "Fetch default reasoning effort", effort);
                if let Some(effort) = effort {
                    st.default_reasoning_effort = effort;
                }
                st.loaded = true;
            }
            let mut st = models_registry.write();
            if let Some(models) = reported(&mut toasts, "Fetch models", models) {
                st.models = models;
            }
            st.loaded = true;
        });

        wasm_bindgen_futures::spawn_local(async move {
            let resp = reported(
                &mut toasts,
                "Fetch model context",
                net::api::fetch_model_context().await,
            );
            let mut st = model_context.write();
            if let Some(resp) = resp {
                st.overrides = resp.overrides;
                st.global = resp.global;
                st.discovered = resp.discovered;
            }
            st.loaded = true;
        });

        wasm_bindgen_futures::spawn_local(async move {
            // Production renders waits from /work, not historical message edges.
            match net::api::fetch_graph(production_ui_on).await {
                Ok(resp) => {
                    let mut nodes = HashMap::new();
                    for node_data in resp.nodes {
                        let node: AgentNode = node_data.into();
                        nodes.insert(node.id.clone(), node);
                    }
                    // Also drops sentinel/fork edges, as in handle_message_sent.
                    let edges: HashMap<EdgeKey, Edge> = resp
                        .edges
                        .into_iter()
                        .map(|e| -> Edge { e.into() })
                        .filter(|edge| net::api::keep_bootstrap_edge(&nodes, &edge.from, &edge.to))
                        .map(|edge| ((edge.from.clone(), edge.to.clone()), edge))
                        .collect();
                    // Wholesale replace; may race with in-flight SSE self-heal.

                    // Seed positions before flipping graph; WS Welcome may overlay later.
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

                    let user_list = net::api::fetch_users().await;
                    if let Some(user_list) = reported(&mut toasts, "Fetch users", user_list) {
                        let mut us = users.write();
                        for u in user_list {
                            us.users.insert(u.id.clone(), u);
                        }
                    }

                    // Must run after fetch_users() (Welcome resolves display names)
                    // and after the graph write: the first Welcome is the only
                    // saved-layout restore, so the graph must exist to receive it.
                    net::ws::connect_ws(
                        net::ws::WsSignals {
                            presence,
                            users,
                            graph,
                            positions,
                            ui,
                            sim,
                        },
                        ws_socket,
                    );

                    // Reconcile after the graph exists so asks route to named chats.
                    let refreshed = net::sse::refresh_pending_questions(
                        ask_user,
                        graph,
                        current_user,
                        github_can_grant,
                    )
                    .await;
                    reported(&mut toasts, "Fetch pending callbacks", refreshed);
                }
                Err(e) => {
                    // 401 here means the session cookie expired between /me and bootstrap.
                    if e.contains("status 401") {
                        let mut cu = current_user.write();
                        cu.user = None;
                        cu.error = Some("session expired, please log in again".into());
                        bootstrapped.set(false);
                    } else {
                        // No Saturn server — toast, then fall back to mock data.
                        helpers::errors::report_api_error(
                            &mut toasts,
                            "Couldn't reach Saturn — showing mock graph",
                            &e,
                        );
                        let (mock_g, mock_pos) = mock_graph();
                        *graph.write() = mock_g;
                        *positions.write() = mock_pos;
                        // Dev-only mock: no Welcome comes, so relax the layout here.
                        sim.write().running = true;
                    }
                }
            }
            // No Welcome within 1.5s: seeds become authoritative and the sim
            // relaxes them; a restored Welcome layout stays asleep.
            {
                let mut positions = positions;
                let mut sim = sim;
                wasm_bindgen_futures::spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(1500).await;
                    let fell_back = match positions.try_write() {
                        Ok(mut p) if !p.authoritative => {
                            p.authoritative = true;
                            true
                        }
                        _ => false,
                    };
                    if fell_back {
                        sim.write().running = true;
                    }
                });
            }
        });
    });

    // Broadcast focus (selected agent) changes to viz-server WS.
    use_effect(move || {
        let agent_id = ui.read().selected_node.clone();
        net::ws::send_message(&ws_socket, &net::ws::ClientMessage::Focus { agent_id });
    });

    // Latches only after a valid fit; a fallback fit re-arms once on Welcome.
    let mut auto_fit: Signal<Option<bool>> = use_signal(|| None);
    let mut auto_fit_retry = use_signal(|| 0u32);
    let mut auto_fit_retry_scheduled = use_signal(|| false);
    use_effect(move || {
        let attempts = auto_fit_retry();
        let p = positions.read();
        let (authoritative, empty, seeded) = (p.authoritative, p.positions.is_empty(), p.seeded);
        drop(p);
        if !should_auto_fit(auto_fit(), authoritative, empty, seeded) {
            return;
        }
        // Peeks: drawer state must not re-trigger this effect.
        let inset = components::agent_panel::drawer_inset(
            &ui.peek(),
            &graph.peek(),
            panel_width.peek().0,
            components::agent_panel::viewport_width(),
        );
        // No later positions write may come: the cap latches display_ready.
        if fit_to_viewport(&positions, &mut camera, inset) || attempts >= AUTO_FIT_MAX_RETRIES {
            auto_fit.set(Some(seeded));
            if let Ok(mut p) = positions.try_write() {
                p.display_ready = true;
            }
        } else if !*auto_fit_retry_scheduled.peek() {
            // One timer chain, or position churn would burn the retry cap.
            auto_fit_retry_scheduled.set(true);
            wasm_bindgen_futures::spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(AUTO_FIT_RETRY_MS).await;
                auto_fit_retry_scheduled.set(false);
                auto_fit_retry += 1;
            });
        }
    });

    let cu = current_user.read();
    let logged_in = cu.user.is_some();
    let viewer = cu.id();
    let deck = saturn_app_client::scenes::use_deck(viewer, selected_node());
    let bootstrap_complete = cu.bootstrap_complete;
    drop(cu);
    // Hide both LoginScreen and app shell until the initial /me probe resolves.
    let show_login = bootstrap_complete && !logged_in;
    let show_app = bootstrap_complete && logged_in;

    #[cfg(feature = "ui-production")]
    let production_layer = if production_ui_on && show_app {
        rsx! { production::ProductionRoot {} }
    } else {
        rsx! {}
    };
    #[cfg(not(feature = "ui-production"))]
    let production_layer = rsx! {};

    rsx! {
        document::Link { rel: "icon", r#type: "image/svg+xml", href: FAVICON }
        document::Stylesheet { href: MAIN_CSS }
        document::Stylesheet { href: TAILWIND_CSS }
        render_health::RenderProbe {}
        saturn_app_client::scenes::Studio { deck }
        // Always rendered; avoids Dioxus VDOM error on conditional insert/remove.
        LoginScreen { visible: show_login }
        if !production_ui_on {
            LegacyRoot { visible: show_app, dev_panel_open: dev_panel_open() }
            SimLoop {}
        }
        {production_layer}
        Toasts {}
        Lightbox {}
        components::card::avatar_modal::AvatarModalHost {}
        if show_app && !production_ui_on {
            components::tutorial::TutorialOverlay {}
            components::integrations::mcp_form::DesktopHandoff {}
        }
    }
}

/// Legacy tree remains the default/rollback and is never mounted alongside the
/// opt-in controller tree. The authenticated App owns all shared providers.
#[component]
fn LegacyRoot(visible: bool, dev_panel_open: bool) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();
    components::shell::use_toast_route(use_callback(move |id: String| {
        if !visible
            || graph
                .peek()
                .nodes
                .get(&id)
                .is_none_or(|node| node.status == models::AgentStatus::Terminated)
        {
            return false;
        }
        let mut ui = ui.write();
        ui.agent_panel_open = true;
        ui.selected_node = Some(id);
        true
    }));
    rsx! {
        div {
            class: if visible { "flex flex-col h-screen w-screen overflow-hidden bg-gray-950 text-white" } else { "hidden" },
            Toolbar {}
            div {
                // `relative` lets RightDrawer overlay the canvas without taking flex space.
                class: "relative flex flex-1 min-h-0",
                div {
                    // Anchor target for tutorial "watch the swarm" steps.
                    id: "tutorial-canvas",
                    class: "relative flex-1 min-h-0 flex",
                    Canvas {}
                    OverlayLayer {}
                }
                RightDrawer {}
                saturn_app_client::scenes::WorkspaceRails {}
            }
            if dev_panel_open {
                DevPanel {}
            }
            AgentLauncher {}
            components::shell::questions_panel::QuestionsPanel {}
            FilesPanel {}
        }
    }
}

fn reported<T, E: std::fmt::Display>(
    toasts: &mut Signal<ToastState>,
    context: &str,
    result: Result<T, E>,
) -> Option<T> {
    result
        .map_err(|e| helpers::errors::report_api_error(toasts, context, e))
        .ok()
}

fn settings_projections(
    sim: Signal<SimState>,
    ui: Signal<UiState>,
    loaded: Signal<bool>,
) -> (Memo<Option<models::SimParams>>, Memo<Option<UiSettings>>) {
    let sim = use_memo(move || loaded().then(|| sim.read().params.clone()));
    let ui = use_memo(move || loaded().then(|| UiSettings::from(&*ui.read())));
    (sim, ui)
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    type Inputs = (Signal<SimState>, Signal<UiState>, Signal<bool>);
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static SAVES: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        static SAVED: RefCell<Option<(f64, f64)>> = const { RefCell::new(None) };
    }

    fn root() -> Element {
        let sim = use_signal(SimState::default);
        let ui = use_signal(UiState::default);
        let loaded = use_signal(|| false);
        INPUTS.with(|slot| *slot.borrow_mut() = Some((sim, ui, loaded)));
        let (sim, ui) = settings_projections(sim, ui, loaded);
        use_effect(move || {
            if let Some(value) = sim() {
                SAVES.with(|count| count.set((count.get().0 + 1, count.get().1)));
                SAVED.with(|saved| {
                    let font = saved.borrow().as_ref().map_or(0.0, |(_, font)| *font);
                    *saved.borrow_mut() = Some((value.repulsion_strength, font));
                });
            }
        });
        use_effect(move || {
            if let Some(value) = ui() {
                SAVES.with(|count| count.set((count.get().0, count.get().1 + 1)));
                SAVED.with(|saved| {
                    let force = saved.borrow().as_ref().map_or(0.0, |(force, _)| *force);
                    *saved.borrow_mut() = Some((force, value.font_scale));
                });
            }
        });
        rsx! {}
    }

    #[test]
    fn settings_load_before_save_and_ignore_simulation_frames() {
        SAVES.with(|count| count.set((0, 0)));
        SAVED.with(|saved| *saved.borrow_mut() = None);
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(SAVES.with(Cell::get), (0, 0));
        dom.in_runtime(|| {
            let (mut sim, mut ui, mut loaded) = INPUTS.with(|slot| slot.borrow().unwrap());
            sim.write().params.repulsion_strength = 777.0;
            ui.write().agent_panel_font_scale = 1.5;
            loaded.set(true);
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(SAVES.with(Cell::get), (1, 1));
        assert_eq!(SAVED.with(|saved| *saved.borrow()), Some((777.0, 1.5)));
        for _ in 0..4 {
            dom.in_runtime(|| {
                let (mut sim, _, _) = INPUTS.with(|slot| slot.borrow().unwrap());
                sim.write().running = true;
            });
            dom.render_immediate(&mut NoOpMutations);
        }
        assert_eq!(SAVES.with(Cell::get), (1, 1));
        dom.in_runtime(|| {
            let (mut sim, mut ui, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            sim.write().params.repulsion_strength = 888.0;
            ui.write().agent_panel_font_scale = 1.75;
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(SAVES.with(Cell::get), (2, 2));
    }
}
