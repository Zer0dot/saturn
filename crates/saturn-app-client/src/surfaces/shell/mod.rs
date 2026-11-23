//! Controlled application frame, navigation and new-chat transition wrappers.
mod confirmation;
mod confirmation_state;
mod drawer;
mod launcher;
mod model;
mod names;
mod navigation;
mod platform;
mod scene;
mod scroll_edges;
mod switch;
mod switch_motion;

pub use confirmation::DelayedConfirmButton;
pub use model::*;
pub use navigation::{AgentAvatar, AgentStatusView, ShellHeader, ShellNavigation};
pub use scene::{StartQuote, StartScene};
pub use switch::{use_agent_switch, AgentSwitch, GlassHole, SwitchGlass, SwitchSelection};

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
    #[props(default)] direct_create_revision: u64,
    #[props(default = "Ctrl+E".to_owned())] launcher_hint: String,
    #[props(default = true)] show_hotkey_hints: bool,
    #[props(default)] on_unhandled_escape: Option<EventHandler<()>>,
    #[props(default)] switch: Option<AgentSwitch>,
    #[props(default)] canvases: Option<Element>,
) -> Element {
    let mut navigation = navigation;
    // Frame 0: the rail highlight moves before the content swaps under the glass.
    if let Some(target) = switch.as_ref().and_then(|switch| switch.target()) {
        navigation.selected_agent = Some(target);
    }
    let resize_id = format!("{id}-resize");
    let drawer_id = format!("{id}-loadout");
    let drawer_resize_id = format!("{id}-loadout-resize");
    let mut drawer_width = drawer::use_width();
    let mut drawer_pointer = use_signal(|| None::<i32>);
    let drawer_capture_id = drawer_resize_id.clone();
    let drawer_release_id = drawer_resize_id.clone();
    let drawer_cancel_id = drawer_resize_id.clone();
    let drawer_root_id = id.clone();
    let drawer_closed_id = drawer_resize_id.clone();
    use_effect(use_reactive!(|loadout_open| {
        if !loadout_open {
            if let Some(pointer) = *drawer_pointer.peek() {
                platform::capture(&drawer_closed_id, pointer, false);
            }
            drawer_pointer.set(None);
        }
    }));
    let narrow = platform::use_narrow();
    let compact = platform::use_compact();
    // An agent pick closes the overlay instantly; the strip highlight is the
    // feedback. Explicit closes keep the animated close.
    let mut instant_close = use_signal(|| false);
    // A committed production handoff (never an attempted/failed create) snaps
    // once, then releases normal motion after the new layout has painted.
    let mut painted_creation = use_signal(|| 0u64);
    let direct_create =
        phase == StartPhase::Chat && direct_create_revision > *painted_creation.read();
    use_effect(use_reactive!(|phase, direct_create_revision| {
        if phase == StartPhase::Chat && direct_create_revision > *painted_creation.peek() {
            spawn(async move {
                let _ = document::eval("await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))); return true;").await;
                if direct_create_revision > *painted_creation.peek() {
                    painted_creation.set(direct_create_revision);
                }
            });
        }
    }));
    let on_intent = use_callback(move |intent: ShellIntent| {
        if compact && !sidebar.collapsed && intent.closes_compact_navigation() {
            instant_close.set(intent.closes_compact_navigation_instantly());
            on_intent.call(ShellIntent::SidebarChanged(SidebarState {
                collapsed: true,
                dragging: false,
                ..sidebar
            }));
        } else if matches!(
            intent,
            ShellIntent::ToggleSidebar | ShellIntent::SidebarChanged(_)
        ) {
            instant_close.set(false);
        }
        on_intent.call(intent);
    });
    let drawer_paint = drawer::use_drawer_paint(drawer_id.clone());
    platform::use_drawer_focus(
        drawer_id.clone(),
        loadout_open,
        narrow,
        drawer_paint.settled,
        drawer_paint.visible,
    );
    let focus_id = drawer_id.clone();
    let launcher_id = format!("{id}-launcher");
    let mut pointer = use_signal(|| None::<i32>);
    let class = format!(
        "ui-shell ui-shell-{}{}{}{}{}",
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
        },
        if direct_create { " ui-shell-snap" } else { "" },
    );
    let style = format!(
        "--ui-shell-width:{}px;--ui-shell-reveal:{};--ui-shell-info-opacity:{};--ui-shell-inspector-width:{}px;",
        sidebar.width(),
        if sidebar.collapsed { 0 } else { 1 },
        1. - drawer_paint.progress,
        drawer_width(),
    );
    let capture_id = resize_id.clone();
    let release_id = resize_id.clone();
    let lost_id = resize_id.clone();
    let keyboard_header = header.clone();
    let menu_open = navigation.agent_menu.is_some();
    let drawer_header = header.clone();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-shell.css") }
        section {
            id: id.clone(), class, style,
            "data-dragging": sidebar.dragging.to_string(),
            "data-nav-close": nav_close_mode(instant_close(), sidebar.collapsed),
            "data-drawer-dragging": drawer_pointer().is_some().to_string(),
            "data-phase": phase.class(),
            onkeydown: move |event: KeyboardEvent| {
                if event.is_composing() || event.is_auto_repeating() || platform::native_dialog_active() { return; }
                if loadout_open && narrow && event.key() == Key::Tab && platform::wrap_drawer_focus(&focus_id, event.modifiers().shift()) {
                    event.prevent_default(); event.stop_propagation(); return;
                }
                if event.key() == Key::Escape {
                    if menu_open { on_intent.call(ShellIntent::CloseAgentMenu); }
                    else if loadout_open { on_intent.call(ShellIntent::CloseLoadout); }
                    else if compact && !sidebar.collapsed { on_intent.call(ShellIntent::ToggleSidebar); }
                    else if let Some(on_escape) = on_unhandled_escape { on_escape.call(()); }
                    return;
                }
                if event.is_composing() || platform::editing() || !keyboard_shortcuts { return; }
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
            div { class: "ui-shell-product", inert: (loadout_open && narrow).then_some("true"), aria_hidden: (loadout_open && narrow).to_string(),
            if !direct_create {
                StartScene { planet_src, planet_still_src, phase, operation }
            }
            ShellNavigation { id: id.clone(), navigation: navigation.clone(), sidebar, preserve_input_focus: !compact, launcher_hint, show_hotkey_hints, on_intent, canvases }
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
            main { class: "ui-shell-main", inert: (compact && !sidebar.collapsed).then_some("true"),
                if let Some(header) = header {
                    ShellHeader { id: format!("{id}-header"), model: header, drawer_active: loadout_open || drawer_paint.visible, drawer_open: loadout_open, drawer_id: Some(drawer_id.clone()), on_intent }
                }
                div { class: "ui-shell-conversation", "data-slot": "conversation", {conversation} }
                div { class: "ui-shell-composer", "data-slot": "composer", {composer}
                    if !direct_create {
                        StartQuote { id: format!("{id}-quote"), phase, reduced_motion }
                    } }
            }
            if let Some(menu) = navigation.agent_menu.clone() {
                navigation::AgentContextMenu { key: "{menu.header.agent.id}:{menu.x}:{menu.y}", id: format!("{id}-agent-menu"), model: menu, on_intent }
            }
            }
            if loadout_open && narrow {
                button { class: "ui-shell-drawer-backdrop", tabindex: "-1", aria_label: "Close Loadout", onclick: move |_| on_intent.call(ShellIntent::CloseLoadout) }
            }
            // Keep the slot mounted when hidden so per-agent controller drafts survive.
            aside { id: drawer_id, class: "ui-shell-loadout", "data-open": loadout_open.to_string(), inert: (!loadout_open).then_some("true"), aria_hidden: (!loadout_open).to_string(), aria_label: "Loadout",
                role: if loadout_open && narrow { "dialog" } else { "complementary" },
                aria_modal: if loadout_open && narrow { Some("true") } else { None }, tabindex: "-1",
                div { id: drawer_resize_id, class: "ui-shell-loadout-resize", role: "separator", tabindex: "0",
                    aria_label: "Resize Loadout", aria_orientation: "vertical", aria_valuemin: "340", aria_valuemax: "620", aria_valuenow: drawer_width().to_string(),
                    onpointerdown: move |event: PointerEvent| {
                        event.prevent_default();
                        drawer_pointer.set(Some(event.pointer_id()));
                        platform::capture(&drawer_capture_id, event.pointer_id(), true);
                    },
                    onpointermove: move |event: PointerEvent| {
                        if drawer_pointer() == Some(event.pointer_id()) {
                            if let Some(right) = platform::right_edge(&drawer_root_id) {
                                drawer_width.set(drawer::bounded_width(Some(right - event.client_coordinates().x)));
                            }
                        }
                    },
                    onpointerup: move |event: PointerEvent| {
                        if drawer_pointer() == Some(event.pointer_id()) {
                            drawer_pointer.set(None);
                            platform::capture(&drawer_release_id, event.pointer_id(), false);
                        }
                    },
                    onpointercancel: move |event: PointerEvent| {
                        if drawer_pointer() == Some(event.pointer_id()) {
                            drawer_pointer.set(None);
                            platform::capture(&drawer_cancel_id, event.pointer_id(), false);
                        }
                    },
                    onlostpointercapture: move |_| { drawer_pointer.set(None); },
                    onkeydown: move |event: KeyboardEvent| {
                        let next = match event.key() {
                            Key::ArrowLeft => Some(drawer_width() + 20.), Key::ArrowRight => Some(drawer_width() - 20.),
                            Key::Home => Some(340.), Key::End => Some(620.), _ => None,
                        };
                        if let Some(next) = next {
                            event.prevent_default(); event.stop_propagation();
                            drawer_width.set(drawer::bounded_width(Some(next)));
                        }
                    },
                }
                div { class: "ui-shell-loadout-inner",
                    div { class: "ui-shell-loadout-heading",
                        if let Some(header) = drawer_header { AgentAvatar { agent: header.agent.clone() } }
                        h2 { "Loadout" }
                        button { class: "ui-shell-loadout-close", r#type: "button", aria_label: "Close Loadout", onclick: move |_| on_intent.call(ShellIntent::CloseLoadout), "×" }
                    }
                    scroll_edges::ScrollBoundary { id: format!("{id}-loadout-scroll"), class: "ui-shell-loadout-edges", viewport_class: "ui-shell-loadout-scroll", {loadout} }
                }
            }
            if let Some(switch) = switch {
                SwitchGlass { switch }
            }
            if navigation.launcher_open {
                launcher::AgentLauncher { id: launcher_id, navigation: navigation.clone(), on_intent }

            }
        }
    }
}

/// `instant` only while the overlay is closed because an agent was picked.
fn nav_close_mode(pick_closed: bool, collapsed: bool) -> &'static str {
    if pick_closed && collapsed {
        "instant"
    } else {
        "animated"
    }
}
