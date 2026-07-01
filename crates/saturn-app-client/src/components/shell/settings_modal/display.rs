use dioxus::prelude::*;

use crate::models::UiState;

/// Canvas display toggles — minimap, hotkey hints, and coordinate/zoom readout.
/// Each binds directly to the persisted `UiState` flag it controls.
#[component]
pub fn DisplaySection() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let show_minimap = ui.read().show_minimap;
    let show_hotkey_hints = ui.read().show_hotkey_hints;
    let show_xyzoom = ui.read().show_xyzoom;

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Display"
            }
            div {
                class: "flex flex-col gap-2",
                DisplayToggle {
                    label: "Show minimap",
                    checked: show_minimap,
                    on_toggle: move |v| {
                        let mut ui = ui;
                        ui.write().show_minimap = v;
                    },
                }
                DisplayToggle {
                    label: "Show hotkey hints",
                    checked: show_hotkey_hints,
                    on_toggle: move |v| {
                        let mut ui = ui;
                        ui.write().show_hotkey_hints = v;
                    },
                }
                DisplayToggle {
                    label: "Show coordinates & zoom",
                    checked: show_xyzoom,
                    on_toggle: move |v| {
                        let mut ui = ui;
                        ui.write().show_xyzoom = v;
                    },
                }
            }
        }
    }
}

#[component]
fn DisplayToggle(label: String, checked: bool, on_toggle: EventHandler<bool>) -> Element {
    // A custom box instead of a native checkbox: `accent-color` only tints the
    // checked fill and leaves the browser-default border/shape, which reads as a
    // stock light control on the dark panel. The box reuses Saturn gold classes.
    let box_class = if checked {
        "w-4 h-4 rounded-sm border border-gold bg-gold flex items-center justify-center transition"
    } else {
        "w-4 h-4 rounded-sm border border-gold flex items-center justify-center transition"
    };
    rsx! {
        div {
            class: "flex items-center justify-between gap-3 cursor-pointer select-none",
            role: "checkbox",
            "aria-checked": "{checked}",
            onclick: move |_| on_toggle.call(!checked),
            span { class: "text-xs text-cream", "{label}" }
            div {
                class: "{box_class}",
                if checked {
                    span { class: "text-bg text-xs leading-none font-bold", "✓" }
                }
            }
        }
    }
}
