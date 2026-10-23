//! Controlled application frame, navigation and new-chat transition wrappers.
mod model;
mod navigation;
mod platform;
mod scene;

pub use model::*;
pub use navigation::{AgentAvatar, AgentStatusView, ShellHeader, ShellNavigation};
pub use scene::{StartQuote, StartScene};

/// Byte-exact approved v39 art; motion and reduced-motion fallback are separate.
///
/// Dioxus CLI 0.7.9 infers image processing from lowercase extensions even when
/// AssetOptions is Unknown. Its DynamicImage decode/save flattens animated WebP.
/// Uppercase extensions deliberately select the generic byte-copy branch; keep
/// these spellings until the CLI provides a verified opaque-file option. Built
/// and hosted asset hashes/frame counts are checked separately by the gallery smoke.
pub const APPROVED_PLANET_MOTION: Asset = asset!("/src/surfaces/shell/art/planet-motion.WEBP");
pub const APPROVED_PLANET_STILL: Asset = asset!("/src/surfaces/shell/art/planet.PNG");

#[cfg(feature = "ui-gallery")]
pub mod preview;
#[cfg(test)]
mod tests;

use dioxus::prelude::*;

/// Slots stay mounted across phases; their controller owns drafts and sending.
#[component]
pub fn ShellFrame(
    id: String,
    navigation: NavigationModel,
    sidebar: SidebarState,
    phase: StartPhase,
    conversation: Element,
    composer: Element,
    loadout: Element,
    on_intent: EventHandler<ShellIntent>,
    #[props(default)] header: Option<HeaderModel>,
    #[props(default)] planet_src: String,
    #[props(default)] planet_still_src: String,
    #[props(default)] operation: StartOperation,
    #[props(default)] loadout_open: bool,
    #[props(default)] reduced_motion: bool,
    #[props(default = true)] keyboard_shortcuts: bool,
    #[props(default)] on_unhandled_escape: Option<EventHandler<()>>,
) -> Element {
    let resize_id = format!("{id}-resize");
    let drawer_id = format!("{id}-loadout");
    let narrow = platform::use_narrow();
    let compact = platform::use_compact();
    // This is transient presentation only. Never overwrite the controlled desktop
    // width/collapse preference merely because the viewport crossed a breakpoint.
    let mut compact_open = use_signal(|| false);
    use_effect(use_reactive!(|compact| {
        if !compact {
            compact_open.set(false);
        }
    }));
    let sidebar = sidebar.presented(compact, compact_open());
    let on_intent = EventHandler::new(move |intent: ShellIntent| {
        if compact {
            if intent == ShellIntent::ToggleSidebar {
                compact_open.set(!compact_open());
                return;
            }
            if intent.closes_compact_navigation() {
                compact_open.set(false);
            }
        }
        on_intent.call(intent);
    });
    platform::use_drawer_focus(drawer_id.clone(), loadout_open, narrow);
    let focus_id = drawer_id.clone();
    let launcher_id = format!("{id}-launcher");
    let mut pointer = use_signal(|| None::<i32>);
    let class = format!(
        "ui-shell ui-shell-{}{}{}{}",
        phase.class(),
        if sidebar.collapsed {
            " ui-shell-rail"
        } else {
            ""
        },
        if loadout_open {
            " ui-shell-loadout-open"
        } else {
            ""
        },
        if reduced_motion {
            " ui-shell-reduced"
        } else {
            ""
        }
    );
    let style = format!(
        "--ui-shell-width:{}px;--ui-shell-reveal:{};",
        sidebar.width(),
        if sidebar.collapsed { 0 } else { 1 }
    );
    let capture_id = resize_id.clone();
    let release_id = resize_id.clone();
    let lost_id = resize_id.clone();
    let keyboard_header = header.clone();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-shell.css") }
        section {
            id: id.clone(), class, style,
            "data-dragging": sidebar.dragging.to_string(),
            "data-phase": phase.class(),
            onkeydown: move |event: KeyboardEvent| {
                if platform::native_dialog_active() { return; }
                if loadout_open && narrow && event.key() == Key::Tab && platform::wrap_drawer_focus(&focus_id, event.modifiers().shift()) {
                    event.prevent_default(); event.stop_propagation(); return;
                }
                if event.key() == Key::Escape {
                    if keyboard_header.as_ref().is_some_and(|header| header.menu_open) { on_intent.call(ShellIntent::ToggleAgentMenu); }
                    else if loadout_open { on_intent.call(ShellIntent::CloseLoadout); }
                    else if compact && !sidebar.collapsed { on_intent.call(ShellIntent::ToggleSidebar); }
                    else if let Some(on_escape) = on_unhandled_escape { on_escape.call(()); }
                    return;
                }
                if platform::editing() || !keyboard_shortcuts { return; }
                let modifiers = event.modifiers();
                if (modifiers.ctrl() || modifiers.meta()) && event.key() == Key::Character("e".into()) {
                    event.prevent_default(); on_intent.call(ShellIntent::ToggleLauncher);
                } else if modifiers.is_empty() {
                    match event.key() {
                        Key::Character(key) if key.eq_ignore_ascii_case("g") => on_intent.call(ShellIntent::NewChat),
                        Key::Character(key) if key.eq_ignore_ascii_case("c") => on_intent.call(ShellIntent::CreateAgent),
                        Key::Character(key) if key.eq_ignore_ascii_case("m") => {
                            if let Some(header) = keyboard_header.as_ref().filter(|header| header.capabilities.loadout) {
                                on_intent.call(ShellIntent::AgentAction { agent_id: header.agent.id.clone(), action: AgentAction::Loadout });
                            }
                        },
                        _ => {}
                    }
                }
            },
            div { class: "ui-shell-product", inert: (loadout_open && narrow).then_some(""), aria_hidden: (loadout_open && narrow).to_string(),
            StartScene { planet_src, planet_still_src, phase, operation }
            ShellNavigation { id: id.clone(), navigation: navigation.clone(), sidebar, preserve_input_focus: !compact, on_intent }
            div {
                id: resize_id, class: "ui-shell-resize", role: "separator", tabindex: "0",
                aria_label: "Resize sidebar", aria_orientation: "vertical",
                aria_valuemin: "260", aria_valuemax: "480", aria_valuenow: sidebar.expanded_width.to_string(),
                onpointerdown: move |event: PointerEvent| {
                    if sidebar.collapsed { return; }
                    event.prevent_default();
                    pointer.set(Some(event.pointer_id()));
                    platform::capture(&capture_id, event.pointer_id(), true);
                    on_intent.call(ShellIntent::SidebarChanged(SidebarState { dragging: true, ..sidebar }));
                },
                onpointermove: move |event: PointerEvent| {
                    if pointer() == Some(event.pointer_id()) {
                        on_intent.call(ShellIntent::SidebarChanged(sidebar.dragged(event.client_coordinates().x)));
                    }
                },
                onpointerup: move |event: PointerEvent| {
                    if pointer() == Some(event.pointer_id()) {
                        pointer.set(None);
                        platform::capture(&release_id, event.pointer_id(), false);
                        on_intent.call(ShellIntent::SidebarChanged(SidebarState { dragging: false, ..sidebar }));
                    }
                },
                onpointercancel: move |event: PointerEvent| {
                    if pointer() == Some(event.pointer_id()) {
                        pointer.set(None);
                        platform::capture(&lost_id, event.pointer_id(), false);
                        on_intent.call(ShellIntent::SidebarChanged(SidebarState { dragging: false, ..sidebar }));
                    }
                },
                onlostpointercapture: move |_| {
                    if pointer().is_some() {
                        pointer.set(None);
                        on_intent.call(ShellIntent::SidebarChanged(SidebarState { dragging: false, ..sidebar }));
                    }
                },
                onkeydown: move |event: KeyboardEvent| {
                    let delta = match event.key() { Key::ArrowLeft => -20., Key::ArrowRight => 20., _ => 0. };
                    if delta != 0. {
                        event.prevent_default(); event.stop_propagation();
                        let width = (sidebar.expanded_width + delta).clamp(260., 480.);
                        on_intent.call(ShellIntent::SidebarChanged(SidebarState { expanded_width: width, ..sidebar }));
                    }
                },
            }
            if compact && !sidebar.collapsed {
                button { class: "ui-shell-nav-backdrop", aria_label: "Close navigation",
                    onclick: move |_| on_intent.call(ShellIntent::ToggleSidebar)
                }
            }
            main { class: "ui-shell-main", inert: (compact && !sidebar.collapsed).then_some(""),
                if let Some(header) = header {
                    ShellHeader { id: format!("{id}-header"), model: header, on_intent }
                }
                div { class: "ui-shell-conversation", "data-slot": "conversation", {conversation} }
                div { class: "ui-shell-composer", "data-slot": "composer", {composer} StartQuote { id: format!("{id}-quote"), phase, reduced_motion } }
            }
            }
            if loadout_open && narrow {
                button { class: "ui-shell-drawer-backdrop", tabindex: "-1", aria_label: "Close Loadout", onclick: move |_| on_intent.call(ShellIntent::CloseLoadout) }
            }
            // Keep the slot mounted when hidden so per-agent controller drafts survive.
            aside { id: drawer_id, class: "ui-shell-loadout", hidden: !loadout_open, inert: (!loadout_open).then_some(""), aria_hidden: (!loadout_open).to_string(), aria_label: "Loadout",
                role: if loadout_open && narrow { "dialog" } else { "complementary" },
                aria_modal: if loadout_open && narrow { Some("true") } else { None }, tabindex: "-1",
                div { class: "ui-shell-loadout-heading",
                    h2 { "Loadout" }
                    button { class: "ui-icon-button", aria_label: "Close Loadout", onclick: move |_| on_intent.call(ShellIntent::CloseLoadout), "×" }
                }
                {loadout}
            }
            if navigation.launcher_open {
                crate::ui::DialogFrame {
                    id: launcher_id.clone(), title: "Agents", on_close: move |_| on_intent.call(ShellIntent::ToggleLauncher),
                    div { class: "ui-shell-launcher",
                        input {
                            id: format!("{launcher_id}-search"), r#type: "search", class: "ui-input",
                            aria_label: "Find agent", placeholder: "Find agent…", value: navigation.launcher_query.clone(),
                            onmounted: move |event| async move { let _ = event.data().set_focus(true).await; },
                            oninput: move |event| on_intent.call(ShellIntent::LauncherQuery(event.value())),
                        }
                        for agent in navigation.agents.iter().filter(|agent| agent.name.to_lowercase().contains(&navigation.launcher_query.to_lowercase())) {
                            button { key: "{agent.id}", class: "ui-shell-launcher-result",
                                onclick: { let agent_id = agent.id.clone(); move |_| on_intent.call(ShellIntent::SelectAgent(agent_id.clone())) },
                                AgentAvatar { agent: agent.clone() }
                                span { "{agent.name}" }
                                AgentStatusView { status: agent.status, stale: agent.stale }
                            }
                        }
                    }
                }
            }
        }
    }
}
