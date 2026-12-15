//! Jev's allow/block cutoffs and the zoned-bar picker that edits them.
use dioxus::prelude::*;

/// Jev allow cutoff when none is stored.
pub const DEFAULT_JEV_ALLOW_BELOW: f64 = 0.2;
/// Solo blocking cutoff when none is stored.
pub const DEFAULT_JEV_BLOCK_AT: f64 = 0.5;

/// Parses a cutoff input; `None` unless a number in `[0, 1]`.
pub fn parse_cutoff(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=1.0).contains(v))
}

fn hundredths(v: f64) -> f64 {
    (v.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

/// Independent cutoffs for LLM escalation and solo blocking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JevCutoffs {
    pub allow_below: f64,
    pub block_at: f64,
}

impl Default for JevCutoffs {
    fn default() -> Self {
        Self {
            allow_below: DEFAULT_JEV_ALLOW_BELOW,
            block_at: DEFAULT_JEV_BLOCK_AT,
        }
    }
}

impl JevCutoffs {
    pub fn active(self, llm_on: bool) -> f64 {
        if llm_on {
            self.allow_below
        } else {
            self.block_at
        }
    }

    pub fn with_active(mut self, llm_on: bool, value: f64) -> Self {
        if llm_on {
            self.allow_below = hundredths(value);
        } else {
            self.block_at = hundredths(value);
        }
        self
    }
}

const ALLOW_RANGE: &str = "jev-allow-range";
const BLOCK_RANGE: &str = "jev-block-range";
const ALLOW_NUM: &str = "jev-allow-below";
const BLOCK_NUM: &str = "jev-block-at";

/// Writes `value` into the input `id` when the DOM holds a rejected or clamped
/// value the virtual DOM would not re-send.
#[cfg(target_arch = "wasm32")]
fn sync_input(id: &str, value: f64) {
    use wasm_bindgen::JsCast;
    let input = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok());
    if let Some(input) = input {
        let value = value.to_string();
        if input.value() != value {
            input.set_value(&value);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn sync_input(_id: &str, _value: f64) {}

#[component]
pub fn JevThresholds(
    cutoffs: JevCutoffs,
    llm_on: bool,
    #[props(default)] disabled: bool,
    on_cutoff: EventHandler<f64>,
) -> Element {
    let mut error = use_signal(|| false);
    use_effect(use_reactive((&llm_on,), move |_| error.set(false)));
    let edge = cutoffs.active(llm_on);
    let (range, number, label, action, zone) = if llm_on {
        (ALLOW_RANGE, ALLOW_NUM, "Jev allows below", "LLM", "judge")
    } else {
        (
            BLOCK_RANGE,
            BLOCK_NUM,
            "Jev blocks at or above",
            "Block",
            "block",
        )
    };
    let width = |w: f64| format!("width: {:.1}%", w * 100.0);
    let mut commit = move |value: Option<f64>| {
        error.set(value.is_none());
        let next = value.map(hundredths).unwrap_or(edge);
        sync_input(range, next);
        sync_input(number, next);
        if value.is_some() {
            on_cutoff.call(next);
        }
    };
    let invalid = *error.read();
    rsx! {
        document::Stylesheet { href: asset!("/assets/jev-thresholds.css") }
        div {
            class: "jev-picker",
            "data-testid": "jev-thresholds",
            h4 { class: "jev-picker-title", "Threshold" }
            div {
                class: "jev-track",
                div {
                    class: "jev-bar",
                    div { class: "jev-zone jev-zone-allow", style: width(edge) }
                    div { class: "jev-zone jev-zone-{zone}", style: width(1.0 - edge) }
                }
                input {
                    id: range,
                    class: "jev-range",
                    r#type: "range",
                    min: "0",
                    max: "1",
                    step: "0.01",
                    disabled,
                    aria_label: label,
                    aria_valuetext: "Allow below {edge}; {action} at {edge} or above",
                    value: "{edge}",
                    oninput: move |evt| commit(parse_cutoff(&evt.value())),
                }
            }
            div {
                class: "jev-legend",
                label {
                    class: "jev-key",
                    r#for: number,
                    span { class: "jev-swatch jev-swatch-allow" }
                    "Allow <"
                    input {
                        id: number,
                        class: "jev-num",
                        r#type: "number",
                        min: "0",
                        max: "1",
                        step: "0.01",
                        disabled,
                        aria_label: label,
                        aria_invalid: "{invalid}",
                        aria_describedby: if invalid { "jev-error" },
                        value: "{edge}",
                        onchange: move |evt| commit(parse_cutoff(&evt.value())),
                    }
                }
                span {
                    class: "jev-key",
                    span { class: "jev-swatch jev-swatch-{zone}" }
                    "{action} ≥ {edge}"
                }
                button {
                    r#type: "button",
                    class: "jev-reset",
                    disabled,
                    onclick: move |_| commit(Some(JevCutoffs::default().active(llm_on))),
                    "Reset to default"
                }
                if invalid {
                    span { id: "jev-error", class: "jev-error", role: "alert", "Enter a number from 0 to 1." }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoffs_parse_in_range() {
        assert_eq!(parse_cutoff(" 0.3 "), Some(0.3));
        assert_eq!(parse_cutoff("1"), Some(1.0));
        for bad in ["", "x", "-0.1", "1.01", "NaN"] {
            assert_eq!(parse_cutoff(bad), None, "{bad}");
        }
    }

    #[test]
    fn each_cutoff_can_span_the_full_range_without_changing_the_other() {
        let c = JevCutoffs::default()
            .with_active(true, 1.0)
            .with_active(false, 0.0);
        assert_eq!((c.allow_below, c.block_at), (1.0, 0.0));
        assert_eq!(c.with_active(false, 0.333).block_at, 0.33);
        assert_eq!(JevCutoffs::default().active(false), 0.5);
        assert_eq!(JevCutoffs::default().active(true), 0.2);
    }
}
