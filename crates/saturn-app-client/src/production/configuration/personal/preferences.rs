use dioxus::prelude::*;
use saturn_app_client::ui::ToggleField;

use crate::models::{SimState, UiState};
use crate::settings::{chat_width, CHAT_WIDTH_MAX, CHAT_WIDTH_MIN};

#[component]
pub(super) fn Preferences() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut sim = use_context::<Signal<SimState>>();
    let preferences = ui.read().clone();
    let batch = sim.read().params.history_batch_size;
    rsx! {
        section { class: "settings-section production-preferences", id: "settings-display",
            h3 { "Conversation display" }
            p { class: "ui-secondary", "Saved in this browser, shared with the legacy UI." }
            ToggleField { id: "production-hotkey-hints", label: "Show shortcut hints", checked: preferences.show_hotkey_hints,
                onchange: move |value| ui.write().show_hotkey_hints = value }
            label { r#for: "production-chat-width", "Chat width · {preferences.chat_width}px" }
            input { id: "production-chat-width", r#type: "range", min: CHAT_WIDTH_MIN, max: CHAT_WIDTH_MAX, step: "20", value: preferences.chat_width,
                aria_valuetext: "{preferences.chat_width} pixels",
                oninput: move |event| { if let Ok(value) = event.value().parse::<u32>() { ui.write().chat_width = chat_width(value); } } }
            label { r#for: "production-font-scale", "Panel font · {(preferences.agent_panel_font_scale * 100.0).round()}%" }
            input { id: "production-font-scale", r#type: "range", min: "50", max: "200", step: "5", value: preferences.agent_panel_font_scale * 100.0,
                oninput: move |event| { if let Some(value) = bounded(&event.value(), 50.0, 200.0) { ui.write().agent_panel_font_scale = value / 100.0; } } }
            label { r#for: "production-history-batch", "History batch · {batch}" }
            input { id: "production-history-batch", r#type: "range", min: "10", max: "50", step: "10", value: batch,
                oninput: move |event| { if let Ok(value) = event.value().parse::<u32>() { sim.write().params.history_batch_size = value.clamp(10, 50); } } }
        }
        section { class: "settings-section production-preferences", id: "settings-streaming",
            h3 { "Streaming" }
            ToggleField { id: "production-typewriter", label: "Typewriter streaming", checked: preferences.typewriter_enabled,
                onchange: move |value| ui.write().typewriter_enabled = value }
            label { r#for: "production-typewriter-rate", "Typewriter rate · {preferences.typewriter_rate_cps.round()} characters/s" }
            input { id: "production-typewriter-rate", r#type: "range", min: "30", max: "1500", step: "10", value: preferences.typewriter_rate_cps,
                oninput: move |event| { if let Some(value) = bounded(&event.value(), 30.0, 1500.0) { ui.write().typewriter_rate_cps = value; } } }
            label { r#for: "production-typewriter-drain", "Drain speedup · {preferences.typewriter_drain_multiplier:.1}×" }
            input { id: "production-typewriter-drain", r#type: "range", min: "10", max: "100", step: "5", value: preferences.typewriter_drain_multiplier * 10.0,
                oninput: move |event| { if let Some(value) = bounded(&event.value(), 10.0, 100.0) { ui.write().typewriter_drain_multiplier = value / 10.0; } } }
        }
    }
}

fn bounded(raw: &str, min: f64, max: f64) -> Option<f64> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_or_nonfinite_preferences_do_not_change_live_values() {
        for value in ["", "NaN", "inf", "-inf", "not a number"] {
            assert_eq!(bounded(value, 1.0, 2.0), None);
        }
        assert_eq!(bounded("9", 1.0, 2.0), Some(2.0));
        assert_eq!(bounded("0", 1.0, 2.0), Some(1.0));
    }
}
