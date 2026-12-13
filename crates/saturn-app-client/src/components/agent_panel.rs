//! Right sidebar panel for the selected agent's chat, config, and inbox.
//! Replaces floating AgentCard overlays with a fixed sidebar.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::card::asked::{AskedComposer, AskedQuestionsView};
use crate::components::card::config::ConfigView;
use crate::components::card::header::CardHeader;
use crate::components::card::history::HistoryView;
use crate::components::card::message_input::MessageInput;
use crate::components::card::message_list::MessageList;
use crate::components::card::skills::LoadoutView;
use crate::helpers::errors::report_api_error;
use crate::models::{
    AgentPanelWidth, AgentStatus, GraphState, InboxMessage, InboxStreamState, PresenceState,
    ToastState, UiState,
};
use crate::net::api;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Config,
    History,
    Inbox,
    Asked,
    Loadout,
}

impl Tab {
    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "config" => Some(Tab::Config),
            "chat" => Some(Tab::History),
            "inbox" => Some(Tab::Inbox),
            "asked" => Some(Tab::Asked),
            // "integrations" = pre-rename persisted slug.
            "loadout" | "integrations" => Some(Tab::Loadout),
            _ => None,
        }
    }
}

/// Drawer offset: flush open, parked off-screen closed. Uses an inline CSS
/// `transform` transition (not class-toggled keyframes, unreliable on this
/// stack) so both open triggers share one declarative path.
fn drawer_translate_x(open: bool) -> &'static str {
    if open {
        "0"
    } else {
        "100%"
    }
}

/// True only when flagged open AND an agent is selected. `agent_panel_open`
/// defaults `true`, so a flag-only check skips the slide-in on first agent
/// click; this also makes the drawer auto-close when the shown agent terminates.
fn drawer_shown(panel_open: bool, is_agent: bool) -> bool {
    panel_open && is_agent
}

/// Width the drawer covers, from live state: its rendered width when shown,
/// else 0. Fit-to-viewport subtracts it, the minimap offsets right by it
/// (fit's 0.5× zoom floor can still overflow the uncovered strip).
pub(crate) fn drawer_inset(
    ui: &UiState,
    graph: &GraphState,
    stored: Option<f64>,
    viewport_w: f64,
) -> f64 {
    let is_agent = ui
        .selected_node
        .as_ref()
        .is_some_and(|id| graph.nodes.contains_key(id));
    if drawer_shown(ui.agent_panel_open, is_agent) {
        effective_panel_width(stored, viewport_w)
    } else {
        0.0
    }
}

/// Live viewport width; single fallback so every width computation agrees.
pub(crate) fn viewport_width() -> f64 {
    web_sys::window()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or(1200.0)
}

/// Default drawer width (1/3 viewport) until the user resizes, which sets
/// `AgentPanelWidth`.
pub(crate) fn default_panel_width() -> f64 {
    viewport_width() / 3.0
}

const PANEL_MIN_W: f64 = 300.0;
const PANEL_MAX_VW_FRAC: f64 = 0.8;

/// Rendered width: stored preference (default 1/3 viewport) clamped to 80% of
/// the viewport. Mirrors the CSS `min(..px, ..vw)` so camera/minimap math
/// matches what's on screen when the OS window is narrower than the preference.
pub(crate) fn effective_panel_width(stored: Option<f64>, viewport_w: f64) -> f64 {
    stored
        .unwrap_or(viewport_w / 3.0)
        .min(viewport_w * PANEL_MAX_VW_FRAC)
}

/// Drag clamp. The ceiling floors at `PANEL_MIN_W`: on viewports narrower than
/// 375px, 0.8*vw < 300 would invert `clamp` bounds and panic.
pub(crate) fn drag_panel_width(start_w: f64, dx: f64, viewport_w: f64) -> f64 {
    let max_w = (viewport_w * PANEL_MAX_VW_FRAC).max(PANEL_MIN_W);
    (start_w + dx).clamp(PANEL_MIN_W, max_w)
}

/// Floors a persisted width at the minimum; `None` on non-finite junk so the
/// viewport-relative default applies instead.
pub(crate) fn sanitize_stored_panel_width(w: f64) -> Option<f64> {
    w.is_finite().then(|| w.max(PANEL_MIN_W))
}

/// Always-mounted, right-pinned overlay; slides via CSS `transform` so the
/// heavy chat subtree stays on the compositor (`left` would relayout every
/// frame; lighter overlays animate `left` to dodge a backdrop-filter fringe).
#[component]
pub fn RightDrawer() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();
    let panel_width = use_context::<Signal<AgentPanelWidth>>();

    let ui_r = ui.read();
    let open = ui_r.agent_panel_open;
    let selected = ui_r.selected_node.clone();
    drop(ui_r);

    let is_agent = selected
        .as_ref()
        .is_some_and(|id| graph.read().nodes.contains_key(id));

    let w = panel_width.read().0.unwrap_or_else(default_panel_width);
    let max_vw = PANEL_MAX_VW_FRAC * 100.0;
    let shown = drawer_shown(open, is_agent);
    let tx = drawer_translate_x(shown);
    let pointer_events = if shown { "auto" } else { "none" };

    rsx! {
        div {
            // z-20: above canvas overlay (z-10, minimap), below modals/spotlight (z-50+).
            class: "agent-drawer absolute top-0 right-0 bottom-0 z-20 flex",
            // min(..vw) keeps the resize grip on-screen when the OS window
            // shrinks below the stored width (right-pinned drawer).
            style: "width: min({w}px, {max_vw}vw); transform: translateX({tx}); \
                    transition: transform 200ms cubic-bezier(0.4, 0, 0.2, 1); \
                    pointer-events: {pointer_events};",
            if let Some(id) = selected {
                if is_agent {
                    AgentPanel { key: "{id}", agent_id: id }
                }
            }
        }
    }
}

#[component]
pub fn AgentPanel(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();

    let node = match graph.read().nodes.get(&agent_id).cloned() {
        Some(n) => n,
        None => return rsx! {},
    };

    let mut ui = use_context::<Signal<UiState>>();
    let mut panel_width = use_context::<Signal<AgentPanelWidth>>();

    let is_local = agent_id.starts_with("local-");
    let persisted_tab = ui.read().card_tab(&agent_id);
    let initial_tab = match persisted_tab.as_deref().and_then(Tab::from_slug) {
        Some(tab) => tab,
        None => {
            // New drafts default to Chat; composer stays greyed until named.
            ui.write().card_mut(&agent_id).tab = Some("chat".to_string());
            Tab::History
        }
    };
    let mut active_tab = use_signal(move || initial_tab);

    // Syncs active_tab when the persisted tab slug changes externally (e.g.
    // Files-panel Jump); inequality check avoids the tab button's own write loop.
    let aid_tab_sync = agent_id.clone();
    use_effect(move || {
        let persisted = ui.read().card_tab(&aid_tab_sync);
        let Some(target_tab) = persisted.as_deref().and_then(Tab::from_slug) else {
            return;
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

    // Drains SSE inbox buffer; tracks only this agent's invalidation counter.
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

        // Deleted rows are removed entirely (distinct from `processed`, which
        // keeps the row visible); retain-by-id preserves surviving row order.
        if !removed_ids.is_empty() {
            let mut msgs = inbox_messages.write();
            msgs.retain(|m| !removed_ids.contains(&m.id));
        }
    });

    let messages: Vec<InboxMessage> = inbox_messages.read().clone();
    let status = node.status.clone();
    // Terminated agent still in graph: Chat tab shows restore-only body.
    let is_terminated = matches!(status, AgentStatus::Terminated);

    // Draft (empty title) can't use Config until it's named via the Chat tab.
    let config_enabled = config_tab_enabled(&node.title);
    let config_disabled = !config_enabled;

    // Falls back to Chat if persisted state somehow points an unnamed draft at
    // Config, so the gated tab never renders; onclick guard keeps it unselectable.
    let current_tab = {
        let t = active_tab();
        if config_disabled && t == Tab::Config {
            Tab::History
        } else {
            t
        }
    };
    let config_active = current_tab == Tab::Config;
    let history_active = current_tab == Tab::History;
    let inbox_active = current_tab == Tab::Inbox;
    let asked_active = current_tab == Tab::Asked;
    let loadout_active = current_tab == Tab::Loadout;
    let restore_body = show_restore_body(history_active, is_terminated);
    // Composer shows only on non-terminated Chat or on Asked tab.
    let show_composer = (history_active && !is_terminated) || asked_active;

    // Mono caps, amber underline on active; 0.18em tracking matches HUD chrome.
    let tab_class = |active: bool, disabled: bool| -> &'static str {
        if disabled {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-mute/40 border-b-2 border-transparent cursor-not-allowed"
        } else if active {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-cream border-b-2 border-amber cursor-pointer"
        } else {
            "flex-1 py-2 font-mono text-[10px] font-bold text-center text-mute hover:text-cream border-b-2 border-transparent cursor-pointer transition-colors"
        }
    };

    // Held in AgentPanelWidth (not UiState) so RightDrawer tracks drag live
    // without a 60Hz write re-rendering every UI subscriber.
    let default_w = default_panel_width();
    let mut resizing = use_signal(|| false);
    let mut resize_start_x = use_signal(|| 0.0f64);
    let mut resize_start_w = use_signal(|| 0.0f64);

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
                    let new_w = drag_panel_width(resize_start_w(), dx, viewport_width());
                    // own signal so the 60Hz drag doesn't re-render UI subscribers.
                    panel_width.set(AgentPanelWidth(Some(new_w)));
                },
            ));

            h.push(crate::helpers::dom::add_listener(
                target,
                "mouseup",
                move |_| {
                    if resizing() {
                        resizing.set(false);
                        let w = panel_width.read().0;
                        // Persist on drag-end only — never at the 60Hz drag rate.
                        if let Some(w) = w {
                            crate::helpers::storage::set_json(crate::settings::PANEL_WIDTH_KEY, &w);
                        }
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

    let w = panel_width.read().0.unwrap_or(default_w);
    let max_vw = PANEL_MAX_VW_FRAC * 100.0;
    let resize_class = if resizing() { "select-none" } else { "" };
    let font_scale = ui.read().agent_panel_font_scale;

    rsx! {
        div {
            // Border color is inlined rgba (Tailwind arbitrary-alpha unreliable on the
            // gold token). brk-flush keeps brackets inside the border-box so the
            // body's `overflow:hidden` never clips them (no spacer margin needed).
            class: "brk-flush relative flex-shrink-0 flex flex-row {resize_class}",
            style: "width: min({w}px, {max_vw}vw); background-color: rgba(20,26,36,0.72); backdrop-filter: blur(6px); border-left: 1px solid rgba(212,168,87,0.55);",

            // Corner brackets — gold L-shapes anchoring the active panel.
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            div {
                class: "w-1 cursor-col-resize hover:bg-gold/30 active:bg-gold/50 flex-shrink-0",
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    resizing.set(true);
                    resize_start_x.set(evt.page_coordinates().x);
                    let stored = panel_width.read().0;
                    // Seed from the rendered (clamped) width: the raw stored
                    // value after a window shrink would make the drag inert.
                    resize_start_w.set(effective_panel_width(stored, viewport_width()));
                },
            }

            div {
                class: "flex-1 flex flex-col min-w-0",
                style: "zoom: {font_scale};",

                CardHeader {
                    title: node.title.clone(),
                    status: status.clone(),
                    agent_id: agent_id.clone(),
                    compacting: node.compacting,
                    interrupted: node.interrupted,
                    is_ephemeral: node.is_ephemeral(),
                }

                // Panel-level so the error banner shows on any tab; cleared on leaving
                // errored. Renders without error_message so Retry stays reachable.
                if matches!(status, AgentStatus::Errored) {
                    ErroredBanner {
                        agent_id: agent_id.clone(),
                        error_message: node.error_message.clone(),
                    }
                }

                // Chat always enabled; Config gates on the agent being named; other tabs
                // gate on is_local since a draft has nothing there until persisted.
                div { class: "flex border-b border-gray-700 shrink-0 px-3",
                    for (tab , slug , label , disabled) in [
                        (Tab::Config, "config", "CONFIG", config_disabled),
                        (Tab::History, "chat", "CHAT", false),
                        (Tab::Inbox, "inbox", "INBOX", is_local),
                        (Tab::Asked, "asked", "ASKED", is_local),
                        (Tab::Loadout, "loadout", "LOADOUT", is_local),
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

                div { class: "flex-1 overflow-hidden",
                    if config_active {
                        ConfigView { agent_id: agent_id.clone() }
                    }
                    if history_active {
                        if restore_body {
                            TerminatedRestoreBody { agent_id: agent_id.clone() }
                        } else {
                            HistoryView { agent_id: agent_id.clone() }
                        }
                    }
                    if inbox_active {
                        MessageList { messages, agent_id: agent_id.clone() }
                    }
                    if asked_active {
                        AskedQuestionsView { agent_id: agent_id.clone() }
                    }
                    if loadout_active {
                        LoadoutView { agent_id: agent_id.clone() }
                    }
                }

                // `contents` keeps the wrapper layout-transparent; Asked swaps in a
                // one-off composer, dropping the inactive composer's local draft on switch.
                div { class: if show_composer { "contents" } else { "hidden" },
                    TypingIndicator { agent_id: agent_id.clone() }
                    if asked_active {
                        AskedComposer { agent_id: agent_id.clone() }
                    } else {
                        MessageInput { agent_id: agent_id.clone() }
                    }
                }
            }
        }
    }
}

/// Shown when an agent halts on an LLM error. Retry posts `/agents/{id}/retry`
/// and clears via `status_changed{idle}` SSE; reachable without error_message.
/// Saturn's compaction-halt marker: the one halt whose retry force-truncates
/// history, so the button has to say so before the rows are gone.
const COMPACTION_HALT_MARKER: &str = "history compaction failed and cannot self-recover";

pub(crate) fn retry_drops_history(error_message: Option<&str>) -> bool {
    error_message.is_some_and(|m| m.contains(COMPACTION_HALT_MARKER))
}

#[component]
fn ErroredBanner(agent_id: String, error_message: Option<String>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut retrying = use_signal(|| false);
    let aid = agent_id.clone();
    let lossy = retry_drops_history(error_message.as_deref());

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
                title: if retrying() {
                    "Retrying…"
                } else if lossy {
                    "Retry — compaction failed, so retrying discards the oldest messages to fit the context window. They are gone for good."
                } else {
                    "Retry — re-runs the queued message against the LLM"
                },
                onclick: move |_| {
                    if retrying() {
                        return;
                    }
                    retrying.set(true);
                    let id = aid.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Err(e) = api::retry_agent(&id).await {
                            if let Ok(mut r) = retrying.try_write() {
                                *r = false;
                            }
                            report_api_error(&mut toasts, "Retry agent", e);
                        }
                    });
                },
                if retrying() {
                    span { class: "inline-block animate-spin", "⟳" }
                } else if lossy {
                    "Retry (drops old history)"
                } else {
                    "Retry"
                }
            }
        }
    }
}

/// Shows who's typing in this agent's chatbox (e.g. "Alice is typing…").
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

/// True once the agent has a non-blank name; disabled for an unnamed
/// (empty/whitespace) draft.
fn config_tab_enabled(title: &str) -> bool {
    !title.trim().is_empty()
}

/// True when the Chat tab should show the restore-only body (terminated
/// agent) instead of `HistoryView`, suppressing the composer.
fn show_restore_body(history_active: bool, is_terminated: bool) -> bool {
    history_active && is_terminated
}

/// Restore-only Chat-tab body for a terminated agent: muted line + Restore
/// button. Un-terminates in place (node keeps its canvas position); shares
/// the SSE-driven restore path with the header's Restore button.
#[component]
fn TerminatedRestoreBody(agent_id: String) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let restoring = use_signal(|| false);
    let id = agent_id.clone();

    rsx! {
        div { class: "h-full flex flex-col items-center justify-center gap-4 px-6 text-center",
            p { class: "text-[13px] text-mute", "This agent is terminated." }
            button {
                class: "px-4 py-2 bg-gold hover:bg-amber text-bg font-semibold rounded transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                disabled: restoring(),
                onclick: move |_| {
                    crate::components::card::header::restore_agent_in_place(
                        id.clone(),
                        toasts,
                        restoring,
                    );
                },
                if restoring() { "Restoring…" } else { "Restore" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        config_tab_enabled, drag_panel_width, drawer_inset, drawer_shown, drawer_translate_x,
        effective_panel_width, retry_drops_history, sanitize_stored_panel_width, show_restore_body,
        Tab,
    };
    use crate::models::{AgentNode, GraphState, UiState};

    #[test]
    fn tab_slugs_map_including_legacy_alias() {
        assert!(Tab::from_slug("chat") == Some(Tab::History));
        assert!(Tab::from_slug("loadout") == Some(Tab::Loadout));
        assert!(Tab::from_slug("integrations") == Some(Tab::Loadout));
        assert!(Tab::from_slug("bogus").is_none());
    }

    fn graph_with_agent(id: &str) -> GraphState {
        let mut graph = GraphState::default();
        graph.nodes.insert(
            id.to_string(),
            AgentNode::new(id.to_string(), "t".into(), None, None, None),
        );
        graph
    }

    #[test]
    fn drawer_inset_covers_only_when_drawer_shown() {
        let graph = graph_with_agent("a1");
        // Open flag alone isn't enough: no selection, or a selection that left
        // the graph, means no drawer on screen — inset must be 0.
        let mut ui = UiState::default();
        assert_eq!(drawer_inset(&ui, &graph, Some(400.0), 1200.0), 0.0);
        ui.selected_node = Some("ghost".into());
        assert_eq!(drawer_inset(&ui, &graph, Some(400.0), 1200.0), 0.0);
        ui.selected_node = Some("a1".into());
        assert_eq!(drawer_inset(&ui, &graph, Some(400.0), 1200.0), 400.0);
        ui.agent_panel_open = false;
        assert_eq!(drawer_inset(&ui, &graph, Some(400.0), 1200.0), 0.0);
    }

    #[test]
    fn drawer_inset_clamps_like_the_rendered_panel() {
        let graph = graph_with_agent("a1");
        let ui = UiState {
            selected_node: Some("a1".into()),
            ..Default::default()
        };
        // Stored preference wins; unset falls back to 1/3 viewport; oversize
        // clamps to 80% so the inset matches what's actually on screen.
        assert_eq!(drawer_inset(&ui, &graph, Some(500.0), 1200.0), 500.0);
        assert_eq!(drawer_inset(&ui, &graph, None, 1200.0), 400.0);
        assert_eq!(drawer_inset(&ui, &graph, Some(2000.0), 1000.0), 800.0);
    }

    #[test]
    fn effective_width_clamps_to_viewport_but_keeps_preference_math() {
        // Display clamps to 80% viewport. Shrinking alone leaves the stored
        // preference intact; a drag-end while narrow persists the clamped width.
        assert_eq!(effective_panel_width(Some(1200.0), 1000.0), 800.0);
        assert_eq!(effective_panel_width(Some(400.0), 1000.0), 400.0);
        // No stored width: 1/3-viewport default.
        assert_eq!(effective_panel_width(None, 900.0), 300.0);
    }

    #[test]
    fn drag_seed_is_the_clamped_width_not_raw_preference() {
        // A raw-stored seed would leave the first post-shrink gesture inert.
        let start = effective_panel_width(Some(2000.0), 1000.0);
        assert_eq!(start, 800.0);
        assert_eq!(drag_panel_width(start, -10.0, 1000.0), 790.0);
    }

    #[test]
    fn drag_width_survives_viewports_narrower_than_the_floor() {
        // 0.8*320 = 256 < 300 min: bounds must not invert (f64::clamp panics).
        assert_eq!(drag_panel_width(500.0, 100.0, 320.0), 300.0);
        assert_eq!(drag_panel_width(400.0, 200.0, 1000.0), 600.0);
        assert_eq!(drag_panel_width(400.0, 9999.0, 1000.0), 800.0);
        assert_eq!(drag_panel_width(400.0, -9999.0, 1000.0), 300.0);
    }

    #[test]
    fn stored_width_floors_at_min_and_rejects_junk() {
        // Sub-minimum floors; non-finite falls back to the viewport default.
        assert_eq!(sanitize_stored_panel_width(120.0), Some(300.0));
        assert_eq!(sanitize_stored_panel_width(640.0), Some(640.0));
        assert_eq!(sanitize_stored_panel_width(f64::NAN), None);
        assert_eq!(sanitize_stored_panel_width(f64::INFINITY), None);
    }

    #[test]
    fn only_the_compaction_halt_warns_that_retry_drops_history() {
        // Every other halt leaves history intact; warning there would train the
        // operator to ignore the one case that really destroys it.
        assert!(retry_drops_history(Some(
            "LLM error: history compaction failed and cannot self-recover: LLM returned no summary"
        )));
        assert!(!retry_drops_history(Some(
            "LLM error: no provider key set for 'openai'"
        )));
        assert!(!retry_drops_history(None));
    }

    #[test]
    fn config_tab_gated_until_agent_is_named() {
        // Unnamed drafts can't use Config; any real name enables it. DOM wiring
        // (disabled attr, fallback-to-Chat) is integration-only, not asserted here.
        assert!(!config_tab_enabled(""));
        assert!(!config_tab_enabled("   "));
        assert!(!config_tab_enabled("\t\n"));
        assert!(config_tab_enabled("Alice"));
        assert!(config_tab_enabled("  Alice  "));
    }

    #[test]
    fn open_sits_flush_closed_parks_offscreen() {
        // Explicit width means `translateX(100%)` parks exactly one panel-width
        // off-edge; `0` is flush. Both open triggers flip the same flag.
        assert_eq!(drawer_translate_x(true), "0");
        assert_eq!(drawer_translate_x(false), "100%");
    }

    #[test]
    fn drawer_parked_until_an_agent_is_selected() {
        // `agent_panel_open` defaults true with nothing selected on first load,
        // so the drawer must stay parked until both flag and selection hold.
        assert!(!drawer_shown(true, false));
        assert!(drawer_shown(true, true));
        assert!(!drawer_shown(false, true));
        assert!(!drawer_shown(false, false));
    }

    #[test]
    fn chat_tab_swaps_history_for_restore_only_when_terminated() {
        // Restore-only body replaces HistoryView (and suppresses composer) only
        // on Chat + terminated; restore-control styling isn't asserted here.
        assert!(show_restore_body(true, true));
        assert!(!show_restore_body(true, false));
        assert!(!show_restore_body(false, true));
        assert!(!show_restore_body(false, false));
    }
}
