//! Jev's allow/block cutoffs and the zoned-bar picker that edits them.
use dioxus::prelude::*;

/// Jev allow cutoff when none is stored.
pub const DEFAULT_JEV_ALLOW_BELOW: f64 = 0.2;
/// Jev block cutoff when none is stored, with the LLM layer on and off.
pub const DEFAULT_JEV_BLOCK_AT: f64 = 0.9;
pub const DEFAULT_JEV_SOLO_BLOCK_AT: f64 = 0.5;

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

/// Jev's two cutoffs; `allow_below <= block_at` always holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JevCutoffs {
    pub allow_below: f64,
    pub block_at: f64,
}

impl Default for JevCutoffs {
    fn default() -> Self {
        Self::defaults(true)
    }
}

impl JevCutoffs {
    pub fn defaults(llm_on: bool) -> Self {
        Self {
            allow_below: DEFAULT_JEV_ALLOW_BELOW,
            block_at: if llm_on {
                DEFAULT_JEV_BLOCK_AT
            } else {
                DEFAULT_JEV_SOLO_BLOCK_AT
            },
        }
    }

    /// Both cutoffs in `[0, 1]` at hundredths, allow never above block.
    pub fn clamped(self) -> Self {
        let block_at = hundredths(self.block_at);
        Self {
            allow_below: hundredths(self.allow_below).min(block_at),
            block_at,
        }
    }

    /// Moves the allow handle; it stops at the block handle.
    pub fn with_allow(self, v: f64) -> Self {
        Self {
            allow_below: hundredths(v).min(self.block_at),
            ..self
        }
    }

    /// Moves the block handle; with the LLM layer on it stops at the allow
    /// handle, with it off the hidden allow cutoff follows it down.
    pub fn with_block(self, v: f64, llm_on: bool) -> Self {
        let v = hundredths(v);
        if llm_on {
            Self {
                block_at: v.max(self.allow_below),
                ..self
            }
        } else {
            Self {
                allow_below: self.allow_below.min(v),
                block_at: v,
            }
        }
    }

    /// Moves `handle` to `v`; a drag that began with the handles stacked moves
    /// the one on the side it heads toward.
    pub fn drag(self, handle: Handle, v: f64, llm_on: bool, from_stack: bool) -> Self {
        let v = hundredths(v);
        match handle {
            Handle::Block if llm_on && from_stack && v < self.block_at => self.with_allow(v),
            Handle::Allow if from_stack && v > self.allow_below => self.with_block(v, llm_on),
            Handle::Allow => self.with_allow(v),
            Handle::Block => self.with_block(v, llm_on),
        }
    }

    /// Cutoffs once the LLM layer flips to `now_on`: the ones last used with
    /// it that way, else these with a default block cutoff swapped for the
    /// other default.
    pub fn after_toggle(self, now_on: bool, previous: Option<Self>) -> Self {
        if let Some(previous) = previous {
            return previous;
        }
        let block = Self::defaults(now_on).block_at;
        if self.block_at != Self::defaults(!now_on).block_at {
            return self;
        }
        if now_on {
            Self {
                block_at: block,
                ..self
            }
        } else {
            self.with_block(block, false)
        }
    }
}

/// One of the two cutoff handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    Allow,
    Block,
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

fn sync_all(c: JevCutoffs) {
    sync_input(ALLOW_RANGE, c.allow_below);
    sync_input(ALLOW_NUM, c.allow_below);
    sync_input(BLOCK_RANGE, c.block_at);
    sync_input(BLOCK_NUM, c.block_at);
}

/// Jev's allow/block cutoffs on one zoned bar, with the LLM layer toggle
/// unless `hide_toggle` is set.
/// The owner applies `on_toggle` and replays its cutoffs via `cutoffs`.
#[component]
pub fn JevThresholds(
    cutoffs: JevCutoffs,
    llm_on: bool,
    #[props(default)] disabled: bool,
    /// Drops the built-in LLM toggle when the owner renders its own.
    #[props(default)]
    hide_toggle: bool,
    on_cutoffs: EventHandler<JevCutoffs>,
    on_toggle: EventHandler<bool>,
) -> Element {
    let mut from_stack = use_signal(|| false);
    let mut error = use_signal(|| None::<&'static str>);
    // A toggle outside this component clears a stale input error too.
    use_effect(use_reactive((&llm_on,), move |(_llm_on,)| {
        if error.peek().is_some() {
            error.set(None);
        }
    }));
    // Inputs can fire again before the owner re-renders with new props.
    let mut live = use_signal(|| cutoffs);
    use_effect(use_reactive((&cutoffs,), move |(cutoffs,)| {
        live.set(cutoffs)
    }));
    let c = cutoffs;
    let allow_edge = if llm_on { c.allow_below } else { c.block_at };
    let width = |w: f64| format!("width: {:.1}%", w.max(0.0) * 100.0);
    let mut commit = move |handle: Handle, raw: String, typed: bool| {
        let current = *live.peek();
        match parse_cutoff(&raw) {
            Some(v) => {
                let next = current.drag(handle, v, llm_on, !typed && *from_stack.peek());
                error.set(None);
                live.set(next);
                sync_all(next);
                on_cutoffs.call(next);
            }
            None if typed => {
                error.set(Some("Enter a number from 0 to 1."));
                sync_all(current);
            }
            None => sync_all(current),
        }
    };
    let mut grab = move || {
        let current = *live.peek();
        from_stack.set(current.allow_below == current.block_at);
    };
    let invalid = error.read().is_some();
    rsx! {
        document::Stylesheet { href: asset!("/assets/jev-thresholds.css") }
        div {
            class: "jev-picker",
            "data-testid": "jev-thresholds",
            div {
                class: "jev-picker-head",
                h4 { class: "jev-picker-title", if hide_toggle { "Thresholds" } else { "Jev thresholds" } }
                if !hide_toggle {
                    label { class: "jev-toggle-label", r#for: "jev-llm-toggle", "LLM second layer" }
                    button {
                        id: "jev-llm-toggle",
                        r#type: "button",
                        class: "jev-toggle",
                        disabled,
                        aria_pressed: "{llm_on}",
                        onclick: move |_| {
                            error.set(None);
                            on_toggle.call(!llm_on);
                        },
                        span { class: "jev-toggle-knob" }
                    }
                }
            }
            div {
                class: "jev-track",
                div {
                    class: "jev-bar",
                    div { class: "jev-zone jev-zone-allow", style: width(allow_edge) }
                    div { class: "jev-zone jev-zone-judge", style: width(c.block_at - allow_edge) }
                    div { class: "jev-zone jev-zone-block", style: width(1.0 - c.block_at) }
                }
                if llm_on {
                    input {
                        id: ALLOW_RANGE,
                        class: "jev-range",
                        r#type: "range",
                        min: "0",
                        max: "1",
                        step: "0.01",
                        disabled,
                        aria_label: "Jev allows below",
                        aria_valuetext: "Allow below {c.allow_below}",
                        value: "{c.allow_below}",
                        onpointerdown: move |_| grab(),
                        onkeydown: move |_| grab(),
                        oninput: move |evt| commit(Handle::Allow, evt.value(), false),
                    }
                }
                input {
                    id: BLOCK_RANGE,
                    class: "jev-range",
                    r#type: "range",
                    min: "0",
                    max: "1",
                    step: "0.01",
                    disabled,
                    aria_label: "Jev blocks at or above",
                    aria_valuetext: "Block at {c.block_at} or above",
                    value: "{c.block_at}",
                    onpointerdown: move |_| grab(),
                    onkeydown: move |_| grab(),
                    oninput: move |evt| commit(Handle::Block, evt.value(), false),
                }
            }
            div {
                class: "jev-legend",
                if llm_on {
                    label {
                        class: "jev-key",
                        r#for: ALLOW_NUM,
                        span { class: "jev-swatch jev-swatch-allow" }
                        "Allow <"
                        input {
                            id: ALLOW_NUM,
                            class: "jev-num",
                            r#type: "number",
                            min: "0",
                            max: "1",
                            step: "0.01",
                            disabled,
                            aria_invalid: "{invalid}",
                            aria_describedby: if invalid { "jev-error" },
                            value: "{c.allow_below}",
                            onchange: move |evt| commit(Handle::Allow, evt.value(), true),
                        }
                    }
                    span {
                        class: "jev-key",
                        span { class: "jev-swatch jev-swatch-judge" }
                        "LLM"
                    }
                }
                label {
                    class: "jev-key",
                    r#for: BLOCK_NUM,
                    span { class: "jev-swatch jev-swatch-block" }
                    "Block ≥"
                    input {
                        id: BLOCK_NUM,
                        class: "jev-num",
                        r#type: "number",
                        min: "0",
                        max: "1",
                        step: "0.01",
                        disabled,
                        aria_invalid: "{invalid}",
                        aria_describedby: if invalid { "jev-error" },
                        value: "{c.block_at}",
                        onchange: move |evt| commit(Handle::Block, evt.value(), true),
                    }
                }
                button {
                    r#type: "button",
                    class: "jev-reset",
                    disabled,
                    onclick: move |_| {
                        let defaults = JevCutoffs::defaults(llm_on);
                        error.set(None);
                        sync_all(defaults);
                        on_cutoffs.call(defaults);
                    },
                    "Reset to defaults"
                }
                if let Some(message) = *error.read() {
                    span { id: "jev-error", class: "jev-error", role: "alert", "{message}" }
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
    fn cutoff_handles_never_cross() {
        let c = JevCutoffs::defaults(true);
        assert_eq!((c.allow_below, c.block_at), (0.2, 0.9));
        assert_eq!(c.with_allow(0.95).allow_below, 0.9);
        assert_eq!(c.with_allow(-1.0).allow_below, 0.0);
        assert_eq!(c.with_allow(0.333).allow_below, 0.33);
        assert_eq!(c.with_block(0.1, true).block_at, 0.2);
        assert_eq!(c.with_block(1.5, true).block_at, 1.0);
        let off = c.with_block(0.1, false);
        assert_eq!((off.allow_below, off.block_at), (0.1, 0.1));
        assert_eq!(JevCutoffs::defaults(false).block_at, 0.5);
    }

    #[test]
    fn clamped_orders_and_bounds_both_cutoffs() {
        let wild = JevCutoffs {
            allow_below: 0.8,
            block_at: 1.4,
        };
        assert_eq!(
            wild.clamped(),
            JevCutoffs {
                allow_below: 0.8,
                block_at: 1.0
            }
        );
        let crossed = JevCutoffs {
            allow_below: 0.7,
            block_at: 0.333,
        };
        assert_eq!(
            crossed.clamped(),
            JevCutoffs {
                allow_below: 0.33,
                block_at: 0.33
            }
        );
    }

    #[test]
    fn a_drag_from_stacked_handles_moves_the_side_it_heads_to() {
        let stacked = JevCutoffs::defaults(true).with_allow(0.9);
        let left = stacked.drag(Handle::Block, 0.6, true, true);
        assert_eq!((left.allow_below, left.block_at), (0.6, 0.9));
        let right = JevCutoffs {
            allow_below: 0.7,
            block_at: 0.7,
        };
        let right = right.drag(Handle::Allow, 0.8, true, true);
        assert_eq!((right.allow_below, right.block_at), (0.7, 0.8));
        let clamped = stacked.drag(Handle::Block, 0.6, true, false);
        assert_eq!((clamped.allow_below, clamped.block_at), (0.9, 0.9));
    }

    #[test]
    fn toggling_the_layer_restores_the_cutoffs_used_with_it() {
        let mine = JevCutoffs {
            allow_below: 0.3,
            block_at: 0.8,
        };
        let off = mine.after_toggle(false, None);
        assert_eq!(off, mine, "a custom block cutoff stays");
        let solo = JevCutoffs {
            allow_below: 0.1,
            block_at: 0.4,
        };
        assert_eq!(solo.after_toggle(true, Some(mine)), mine);
        let default_on = JevCutoffs::defaults(true).after_toggle(false, None);
        assert_eq!(default_on, JevCutoffs::defaults(false));
        let default_off = JevCutoffs::defaults(false).after_toggle(true, None);
        assert_eq!(default_off, JevCutoffs::defaults(true));
    }
}
