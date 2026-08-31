use dioxus::prelude::*;

use crate::models::UiState;

/// Canvas display toggles — minimap, hotkey hints, and coordinate/zoom readout
/// — plus the terminated-node linger delay. Each binds directly to the
/// persisted `UiState` field it controls.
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
                LingerRow {}
            }
        }
    }
}

/// Seconds an expired / callback-terminated node stays greyed out before it
/// leaves the canvas. Manual deletes always vanish immediately.
#[component]
fn LingerRow() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut linger_input = use_signal(|| format!("{}", ui.peek().terminated_linger_secs));

    rsx! {
        div {
            class: "flex items-center justify-between gap-3",
            div {
                class: "flex flex-col",
                span { class: "text-xs text-cream", "Terminated node linger (s)" }
                span {
                    class: "text-[10px] text-gray-500",
                    "Delay before auto-terminated agents leave the canvas"
                }
            }
            input {
                r#type: "number",
                min: "1",
                max: "3600",
                step: "1",
                class: "w-20 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                value: "{linger_input.read()}",
                oninput: move |evt: FormEvent| {
                    let raw = evt.value();
                    if let Some(v) = parse_linger_secs(&raw) {
                        ui.write().terminated_linger_secs = v;
                    }
                    linger_input.set(raw);
                },
                // Rejected edits would otherwise leave the field lying about
                // the live setting — snap back to the effective value.
                onblur: move |_| {
                    linger_input.set(format!("{}", ui.peek().terminated_linger_secs));
                },
            }
        }
    }
}

/// Accepts 1–3600 seconds (fractions allowed); else the setting is untouched.
fn parse_linger_secs(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && (1.0..=3600.0).contains(v))
}

#[cfg(test)]
mod tests {
    use super::parse_linger_secs;

    #[test]
    fn linger_input_accepts_in_range_seconds() {
        assert_eq!(parse_linger_secs("30"), Some(30.0));
        assert_eq!(parse_linger_secs(" 1 "), Some(1.0));
        assert_eq!(parse_linger_secs("3600"), Some(3600.0));
    }

    #[test]
    fn linger_input_rejects_out_of_range_and_garbage() {
        // Mid-edit values must not clobber the live setting.
        assert_eq!(parse_linger_secs(""), None);
        assert_eq!(parse_linger_secs("0"), None);
        assert_eq!(parse_linger_secs("-5"), None);
        assert_eq!(parse_linger_secs("3601"), None);
        assert_eq!(parse_linger_secs("abc"), None);
        assert_eq!(parse_linger_secs("NaN"), None);
    }
}

#[component]
fn DisplayToggle(label: String, checked: bool, on_toggle: EventHandler<bool>) -> Element {
    // Custom box, not native checkbox: `accent-color` only tints the fill,
    // leaving a stock-light-control border that clashes with the dark panel.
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
