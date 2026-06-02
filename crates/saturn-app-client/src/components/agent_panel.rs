//! Right sidebar panel for the selected agent's chat, config, and inbox.
//! Replaces floating AgentCard overlays with a fixed sidebar.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::card::asked::{AskedComposer, AskedQuestionsView};
use crate::components::card::config::ConfigView;
use crate::components::card::header::CardHeader;
use crate::components::card::history::HistoryView;
use crate::components::card::integrations::IntegrationsView;
use crate::components::card::message_input::MessageInput;
use crate::components::card::message_list::MessageList;
use crate::helpers::errors::report_api_error;
use crate::models::{
    AgentStatus, GraphState, InboxMessage, InboxStreamState, PresenceState, ToastState, UiState,
};
use crate::net::api;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Config,
    History,
    Inbox,
    Asked,
    Integrations,
}

#[component]
pub fn AgentPanel(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();

    let node = match graph.read().nodes.get(&agent_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    let mut ui = use_context::<Signal<UiState>>();

    let is_local = agent_id.starts_with("local-");
    let persisted_tab = ui.read().card_tab(&agent_id);
    let initial_tab = match persisted_tab.as_deref() {
        Some("config") => Tab::Config,
        Some("chat") => Tab::History,
        Some("inbox") => Tab::Inbox,
        Some("asked") => Tab::Asked,
        Some("integrations") => Tab::Integrations,
        _ => {
            // Drafts and persisted agents both open on Chat now — a draft lands
            // there with the header name editor focused; its composer is greyed
            // until it's named + saved.
            ui.write().card_mut(&agent_id).tab = Some("chat".to_string());
            Tab::History
        }
    };
    let mut active_tab = use_signal(move || initial_tab);

    // Sync `active_tab` to external writes of `ui.card_tab(agent_id)`
    // (e.g. Files-panel Jump). Without this, `active_tab` stays pinned to
    // its `use_signal` initial value and external slug writes are no-ops.
    // Guarded against the feedback loop (tab-button onclick writes both
    // `active_tab` and the slug) by an inequality check.
    let aid_tab_sync = agent_id.clone();
    use_effect(move || {
        let persisted = ui.read().card_tab(&aid_tab_sync);
        let target_tab = match persisted.as_deref() {
            Some("config") => Tab::Config,
            Some("chat") => Tab::History,
            Some("inbox") => Tab::Inbox,
            Some("asked") => Tab::Asked,
            Some("integrations") => Tab::Integrations,
            _ => return,
        };
        if active_tab() != target_tab {
            active_tab.set(target_tab);
        }
    });

    let mut current_agent = use_signal(String::new);
    let mut inbox_messages = use_signal(Vec::<InboxMessage>::new);
    let mut inbox_loaded = use_signal(|| false);
    let mut last_inbox_invalidation = use_signal(|| 0u64);
    let mut inbox_stream = use_context::<Signal<InboxStreamState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        inbox_messages.set(Vec::new());
        inbox_loaded.set(false);
        last_inbox_invalidation.set(
            inbox_stream
                .read()
                .invalidations
                .get(&agent_id)
                .copied()
                .unwrap_or(0),
        );
    }

    // Initial inbox fetch
    let _inbox_fetch = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || id.starts_with("local-") || inbox_loaded() {
                return;
            }
            match api::fetch_inbox(&id).await {
                Ok(mut msgs) => {
                    msgs.reverse();
                    inbox_messages.set(msgs);
                    inbox_loaded.set(true);
                }
                Err(e) => {
                    crate::helpers::errors::report_api_error(&mut toasts, "Load inbox", e);
                }
            }
        }
    });

    // Drain SSE inbox buffer — subscribe only to this agent's invalidation
    // counter, not the global buffer.
    let aid_inbox = agent_id.clone();
    use_effect(move || {
        let current = inbox_stream
            .read()
            .invalidations
            .get(&aid_inbox)
            .copied()
            .unwrap_or(0);
        if current == last_inbox_invalidation() || !inbox_loaded() {
            return;
        }
        last_inbox_invalidation.set(current);

        let (new_msgs, proc_ids, removed_ids) = {
            let mut stream = inbox_stream.write();
            (
                stream.take_new(&aid_inbox),
                stream.take_processed(&aid_inbox),
                stream.take_removed(&aid_inbox),
            )
        };

        if !new_msgs.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in new_msgs {
                if !msgs.iter().any(|m| m.id == msg.id) {
                    msgs.insert(0, msg);
                }
            }
        }

        if !proc_ids.is_empty() {
            let mut msgs = inbox_messages.write();
            for msg in msgs.iter_mut() {
                if proc_ids.contains(&msg.id) {
                    msg.processed = true;
                }
            }
        }

        // Deleted rows leave the inbox entirely — distinct from `processed`
        // (which keeps the row visible with a "processed" badge). Position-
        // agnostic retain by id; order of surviving rows is preserved.
        if !removed_ids.is_empty() {
            let mut msgs = inbox_messages.write();
            msgs.retain(|m| !removed_ids.contains(&m.id));
        }
    });

    let messages: Vec<InboxMessage> = inbox_messages.read().clone();
    let status = node.status.clone();

    let current_tab = active_tab();
    let config_active = current_tab == Tab::Config;
    let history_active = current_tab == Tab::History;
    let inbox_active = current_tab == Tab::Inbox;
    let asked_active = current_tab == Tab::Asked;
    let integrations_active = current_tab == Tab::Integrations;

    // Saturn voice: mono caps with amber underline on active. Tracking
    // 0.18em matches the rest of the HUD chrome (counters, kbd hints).
    let tab_class = |active: bool, disabled: bool| -> &'static str {
        if disabled {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-mute/40 border-b-2 border-transparent cursor-not-allowed"
        } else if active {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-cream border-b-2 border-amber cursor-pointer"
        } else {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-mute hover:text-cream border-b-2 border-transparent cursor-pointer transition-colors"
        }
    };

    // Panel width — default to 1/3 of viewport, persisted across agent switches
    let default_w = web_sys::window()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or(1200.0)
        / 3.0;
    let mut panel_width = use_signal(move || ui.read().agent_panel_width.unwrap_or(default_w));
    let mut resizing = use_signal(|| false);
    let mut resize_start_x = use_signal(|| 0.0f64);
    let mut resize_start_w = use_signal(|| 0.0f64);

    // Window-level mousemove/mouseup for resize drag
    let handles: std::rc::Rc<std::cell::RefCell<Vec<crate::helpers::dom::ListenerHandle>>> =
        use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(Vec::new())));
    {
        let handles = handles.clone();
        use_effect(move || {
            handles.borrow_mut().clear();
            let window = web_sys::window().unwrap();
            let target: &web_sys::EventTarget = window.unchecked_ref();
            let mut h = handles.borrow_mut();

            h.push(crate::helpers::dom::add_listener(
                target,
                "mousemove",
                move |evt| {
                    if !resizing() {
                        return;
                    }
                    let mouse_evt: web_sys::MouseEvent = evt.unchecked_into();
                    let dx = resize_start_x() - mouse_evt.client_x() as f64;
                    let max_w = web_sys::window()
                        .and_then(|w| w.inner_width().ok())
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1600.0)
                        * 0.8;
                    let new_w = (resize_start_w() + dx).clamp(300.0, max_w);
                    panel_width.set(new_w);
                },
            ));

            h.push(crate::helpers::dom::add_listener(
                target,
                "mouseup",
                move |_| {
                    if resizing() {
                        resizing.set(false);
                        // Persist width
                        ui.write().agent_panel_width = Some(panel_width());
                    }
                },
            ));
        });
    }
    {
        let handles = handles.clone();
        use_drop(move || {
            handles.borrow_mut().clear();
        });
    }

    let w = panel_width();
    let resize_class = if resizing() { "select-none" } else { "" };
    let font_scale = ui.read().agent_panel_font_scale;

    rsx! {
        div {
            // Saturn glass + hot-gold seam per brief: the chart↔chat boundary
            // is the only "active" 1px border in the app and reads as the
            // primary attention anchor. `relative` so the corner brackets
            // below anchor here. Border-hot rgba inlined since Tailwind
            // arbitrary-alpha isn't reliable on the gold token.
            //
            // 1px margin on top/right/bottom so the brackets at `inset: -1px`
            // have breathing room from the toolbar/viewport-right/statusbar
            // and aren't clipped by the body's `overflow: hidden`. Left
            // stays flush so the hot-gold seam reads as a continuous edge
            // against the canvas.
            class: "relative flex-shrink-0 flex flex-row {resize_class}",
            style: "width: {w}px; margin: 1px 1px 1px 0; background-color: rgba(20,26,36,0.72); backdrop-filter: blur(6px); border-left: 1px solid rgba(212,168,87,0.55);",

            // Corner brackets — gold L-shapes anchoring the active panel.
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            // Resize handle (left edge of panel) — gold hover/active tones
            // for the Saturn primary-accent voice.
            div {
                class: "w-1 cursor-col-resize hover:bg-gold/30 active:bg-gold/50 flex-shrink-0",
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    resizing.set(true);
                    resize_start_x.set(evt.page_coordinates().x);
                    resize_start_w.set(panel_width());
                },
            }

            // Panel content
            div {
                class: "flex-1 flex flex-col min-w-0",
                style: "zoom: {font_scale};",

                // Header
                CardHeader {
                    title: node.title.clone(),
                    role: node.role.clone().unwrap_or_default(),
                    status: status.clone(),
                    workstream: node.workstream.clone(),
                    agent_id: agent_id.clone(),
                    compacting: node.compacting,
                    interrupted: node.interrupted,
                    is_ephemeral: node.is_ephemeral(),
                }

                // Errored banner — sits at panel level (not per-tab) so the error
                // context is visible regardless of which tab the user is on.
                // Cleared by `handle_status_changed` when Saturn atomically clears
                // `error_message` on transition out of errored. Renders even when
                // `error_message` is None (Saturn race, restart, or a path that
                // didn't persist the detail) so Retry is always reachable.
                if matches!(status, AgentStatus::Errored) {
                    ErroredBanner {
                        agent_id: agent_id.clone(),
                        error_message: node.error_message.clone(),
                    }
                }

                // Tab bar. `disabled` is per-tab — Config + Chat are always
                // enabled (a draft opens on Chat with a greyed composer until
                // it's named); Inbox/Asked/Integrations stay gated on `is_local`
                // since a draft has nothing there until it's persisted.
                div { class: "flex border-b border-gray-700 shrink-0 px-3",
                    for (tab , slug , label , disabled) in [
                        (Tab::Config, "config", "CONFIG", false),
                        (Tab::History, "chat", "CHAT", false),
                        (Tab::Inbox, "inbox", "INBOX", is_local),
                        (Tab::Asked, "asked", "ASKED", is_local),
                        (Tab::Integrations, "integrations", "INTEGRATIONS", is_local),
                    ]
                    {
                        button {
                            key: "{slug}",
                            class: tab_class(current_tab == tab, disabled),
                            disabled,
                            style: "letter-spacing: 0.18em;",
                            onclick: {
                                let aid = agent_id.clone();
                                move |_| {
                                    if disabled {
                                        return;
                                    }
                                    active_tab.set(tab);
                                    ui.write().card_mut(&aid).tab = Some(slug.to_string());
                                }
                            },
                            "{label}"
                        }
                    }
                }

                // Tab content
                div { class: "flex-1 overflow-hidden",
                    if config_active {
                        ConfigView { agent_id: agent_id.clone() }
                    }
                    if history_active {
                        HistoryView { agent_id: agent_id.clone() }
                    }
                    if inbox_active {
                        MessageList { messages, agent_id: agent_id.clone() }
                    }
                    if asked_active {
                        AskedQuestionsView { agent_id: agent_id.clone() }
                    }
                    if integrations_active {
                        IntegrationsView { agent_id: agent_id.clone() }
                    }
                }

                // Typing indicator + bottom composer. `contents` makes this
                // wrapper layout-transparent. The Asked tab swaps the chat input
                // for a dedicated one-off-question composer (the modal it
                // replaced posted to the same /ask endpoint); switching between
                // Asked and Chat drops the inactive composer's local draft —
                // matches the modal-era behavior, which also lost the chat draft
                // on open.
                div { class: if history_active || asked_active { "contents" } else { "hidden" },
                    TypingIndicator { agent_id: agent_id.clone() }
                    if asked_active {
                        AskedComposer { agent_id: agent_id.clone() }
                    } else {
                        MessageInput { agent_id: agent_id.clone() }
                    }
                }
            } // close panel content div
        }
    }
}

/// Red banner shown above the tab bar when an agent is halted on an LLM
/// error. Retry button posts `/agents/{id}/retry`; success path doesn't
/// mutate local state — the resulting `agent.status_changed{idle}` SSE
/// event clears the banner via the existing handler. `error_message` is
/// optional so the banner stays present (and Retry stays clickable) even
/// when Saturn didn't surface a per-message description.
#[component]
fn ErroredBanner(agent_id: String, error_message: Option<String>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut retrying = use_signal(|| false);
    let aid = agent_id.clone();

    rsx! {
        div { class: "bg-red-950/50 border-y border-red-700 px-3 py-2 flex items-start gap-2",
            div { class: "flex-1 min-w-0",
                div { class: "text-[10px] font-medium text-red-300 uppercase tracking-wide mb-0.5",
                    "LLM error — agent halted"
                }
                div { class: "text-xs text-red-100 font-mono break-words whitespace-pre-wrap",
                    if let Some(ref msg) = error_message {
                        "{msg}"
                    } else {
                        "Cause not captured. Retry re-runs the queued message; if it fails again, check the agent's last inbox entry and the LLM provider's status."
                    }
                }
            }
            button {
                class: "shrink-0 text-xs px-2 py-1 bg-red-700 hover:bg-red-600 text-white rounded font-medium transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                disabled: retrying(),
                title: if retrying() { "Retrying…" } else { "Retry — re-runs the queued message against the LLM" },
                onclick: move |_| {
                    if retrying() {
                        return;
                    }
                    retrying.set(true);
                    let id = aid.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Err(e) = api::retry_agent(&id).await {
                            retrying.set(false);
                            report_api_error(&mut toasts, "Retry agent", e);
                        }
                    });
                },
                if retrying() {
                    span { class: "inline-block animate-spin", "⟳" }
                } else {
                    "Retry"
                }
            }
        }
    }
}

/// Shows "Alice is typing…" when remote users are typing in this agent's chatbox.
#[component]
fn TypingIndicator(agent_id: String) -> Element {
    let presence = use_context::<Signal<PresenceState>>();
    let now = js_sys::Date::now();

    let p = presence.read();
    let typers: Vec<_> = p
        .typing
        .get(&agent_id)
        .map(|users| {
            users
                .values()
                .filter(|info| info.expires_at > now)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    drop(p);

    if typers.is_empty() {
        return rsx! {};
    }

    let label = if typers.len() == 1 {
        format!("{} is typing", typers[0].display_name)
    } else {
        let names: Vec<_> = typers.iter().map(|t| t.display_name.as_str()).collect();
        format!("{} are typing", names.join(", "))
    };

    let color = typers[0].color.clone();

    rsx! {
        div { class: "px-3 py-1 text-[10px] italic", style: "color: {color};", "{label}…" }
    }
}
