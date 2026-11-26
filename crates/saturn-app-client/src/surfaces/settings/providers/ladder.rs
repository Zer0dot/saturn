//! Model tiers ladder: three fixed rows (Cheap, Normal, Powerful) with
//! a model popover, a constant-width effort segment and a Default radio.
//! Edits are drafts until Apply; the Apply/Discard slot is always reserved.
use super::{FormStatus, ProviderIntent};
use dioxus::prelude::*;

/// Canonical effort order and labels; xhigh and max are Anthropic-only
/// (the runtime clamps them to high elsewhere).
pub const EFFORTS: [(&str, &str); 6] = [
    ("off", "Off"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "XHigh"),
    ("max", "Max"),
];
pub const fn effort_ids() -> [&'static str; 6] {
    let mut ids = [""; 6];
    let mut i = 0;
    while i < 6 {
        ids[i] = EFFORTS[i].0;
        i += 1;
    }
    ids
}

pub const TIERS: [(&str, &str); 3] = [
    ("cheap", "Cheap"),
    ("normal", "Normal"),
    ("powerful", "Powerful"),
];

pub fn effort_label(level: &str) -> &str {
    EFFORTS
        .iter()
        .find(|(id, _)| *id == level)
        .map(|(_, label)| *label)
        .unwrap_or(level)
}

/// `medium` when offered, else the lower-middle of the levels excluding
/// `off`; `None` when the model has no adjustable effort.
pub fn middle_effort(levels: &[String]) -> Option<String> {
    if levels.iter().any(|level| level == "medium") {
        return Some("medium".into());
    }
    let on: Vec<&String> = levels.iter().filter(|level| *level != "off").collect();
    match on.len() {
        0 => levels.first().cloned(),
        n => Some(on[(n - 1) / 2].clone()),
    }
}

/// Effort after a model switch: identical level sets keep `current`;
/// otherwise the new model's middle level.
pub fn effort_after_switch(
    old_levels: &[String],
    new_levels: &[String],
    current: Option<&str>,
) -> Option<String> {
    if old_levels == new_levels {
        if let Some(current) = current.filter(|c| new_levels.iter().any(|l| l == c)) {
            return Some(current.into());
        }
    }
    middle_effort(new_levels)
}

/// `Low–Max`, `Medium`, or `No effort`.
pub fn effort_range(levels: &[String]) -> String {
    match levels {
        [] => "No effort".into(),
        [one] => effort_label(one).into(),
        [first, .., last] => format!("{}–{}", effort_label(first), effort_label(last)),
    }
}

/// Relative cost class (1 = `$`, 3 = `$$$`) from well-known model-family
/// names; `None` (no glyph) when unknown. Heuristic — Saturn has no pricing.
pub fn cost_rank(id: &str) -> Option<u8> {
    let id = id.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| id.contains(word));
    if has(&[
        "mini", "nano", "haiku", "flash", "lite", "small", "8b", "instant", "fast", "turbo",
    ]) {
        Some(1)
    } else if has(&[
        "opus", "-pro", "pro-", "ultra", "o1", "o3", "gpt-5", "grok-4", "large", "reasoner",
    ]) {
        Some(3)
    } else if has(&[
        "sonnet", "gemini", "gpt-4", "grok", "command", "kimi", "deepseek", "llama", "qwen", "glm",
        "mistral", "codex",
    ]) {
        Some(2)
    } else {
        None
    }
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct LadderModel {
    pub id: String,
    pub label: String,
    /// Popover group heading (provider display name).
    pub group: String,
    pub cost: Option<u8>,
    pub efforts: Vec<String>,
    pub available: bool,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct LadderRow {
    pub tier: String,
    pub model: LadderModel,
    pub effort: Option<String>,
    pub model_changed: bool,
    pub effort_changed: bool,
    pub default_changed: bool,
}
impl LadderRow {
    pub fn changed(&self) -> bool {
        self.model_changed || self.effort_changed || self.default_changed
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct LadderData {
    pub rows: Vec<LadderRow>,
    pub default_tier: String,
    pub default_dirty: bool,
    /// Dispatchable models only (popover options).
    pub models: Vec<LadderModel>,
    pub changes: usize,
    pub status: FormStatus,
    pub can_prefill: bool,
}

fn mark(group: &str) -> String {
    group
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

fn focus(id: &str) {
    let _ = js_sys::eval(&format!("document.getElementById({id:?})?.focus()"));
}

fn move_option(pop: &str, delta: i32) {
    let _ = js_sys::eval(&format!(
        "(()=>{{const o=[...(document.getElementById({pop:?})?.querySelectorAll('[role=option]')||[])];\
         if(!o.length)return;let i=o.indexOf(document.activeElement);\
         i={delta}===0?0:{delta}>9?o.length-1:Math.max(0,Math.min(o.length-1,i+({delta})));o[i].focus();}})()"
    ));
}

#[component]
fn Cost(rank: Option<u8>) -> Element {
    let Some(rank) = rank else { return rsx! {} };
    let name = ["", "Lowest", "Moderate", "Highest"][rank.min(3) as usize];
    rsx! {
        span { class: "ladder-cost", title: "{name} cost", aria_label: "{name} cost",
            for i in 1..=3u8 { i { class: if i <= rank { "on" } else { "" }, "$" } }
        }
    }
}

#[component]
pub fn TierLadder(data: LadderData, on_intent: EventHandler<ProviderIntent>) -> Element {
    let mut open = use_signal(|| None::<String>);
    let pending = data.status.pending;
    let mut groups: Vec<(String, Vec<LadderModel>)> = Vec::new();
    for model in data.models.iter().filter(|m| m.available) {
        match groups.iter_mut().find(|(g, _)| *g == model.group) {
            Some((_, list)) => list.push(model.clone()),
            None => groups.push((model.group.clone(), vec![model.clone()])),
        }
    }
    let mut close = move |tier: &str| {
        open.set(None);
        focus(&format!("ladder-model-{tier}"));
    };
    let changes = data.changes;
    rsx! {
        section { class: "ladder", "data-testid": "tier-ladder", aria_labelledby: "ladder-title",
            div { class: "ladder-head",
                h3 { id: "ladder-title", "Model tiers" }
                if data.can_prefill {
                    button { r#type: "button", class: "ladder-link", disabled: pending,
                        onclick: move |_| on_intent.call(ProviderIntent::Prefill), "Suggest from keys" }
                }
            }
            div { class: "ladder-row ladder-cols", aria_hidden: "true",
                span { "Tier" } span { "Model" } span { class: "ladder-col-effort", "Effort" } span { class: "ladder-col-default", "Default" }
            }
            for row in data.rows.clone() {
                {
                    let tier = row.tier.clone();
                    let name = TIERS.iter().find(|(id, _)| *id == tier).map(|(_, n)| *n).unwrap_or("");
                    let is_open = open().as_deref() == Some(tier.as_str());
                    let is_default = data.default_tier == tier;
                    let pop_id = format!("ladder-pop-{tier}");
                    rsx! {
                        div { class: "ladder-row", key: "{tier}", "data-tier": "{tier}", "data-changed": if row.changed() { "true" } else { "false" },
                            role: "group", aria_label: "{name} tier",
                            span { class: "ladder-tier", "{name}" }
                            div { class: "ladder-model",
                                span { class: "ladder-dot", "data-on": if row.model_changed { "true" } else { "false" }, aria_hidden: "true" }
                                button { r#type: "button", class: "ladder-model-btn", id: "ladder-model-{tier}",
                                    disabled: pending, aria_haspopup: "listbox", aria_expanded: if is_open { "true" } else { "false" },
                                    aria_controls: pop_id.clone(), aria_label: "{name} model: {row.model.label}",
                                    onclick: { let tier = tier.clone(); move |_| {
                                        if open().as_deref() == Some(tier.as_str()) { open.set(None) }
                                        else { open.set(Some(tier.clone())); let pop = format!("ladder-pop-{tier}");
                                            spawn(async move { move_option_selected(&pop); }); }
                                    } },
                                    if !row.model.group.is_empty() { span { class: "ladder-mark", aria_hidden: "true", {mark(&row.model.group)} } }
                                    span { class: "ladder-model-name", "{row.model.label}" }
                                    Cost { rank: row.model.cost }
                                    span { class: "ladder-chev", aria_hidden: "true", "▾" }
                                }
                                if is_open {
                                    div { class: "ladder-backdrop", onclick: move |_| open.set(None) }
                                    div { class: "ladder-pop", id: "{pop_id}", role: "listbox", aria_label: "{name} model",
                                        onkeydown: { let tier = tier.clone(); let pop = pop_id.clone(); move |event: KeyboardEvent| {
                                            let delta = match event.key() {
                                                Key::ArrowDown => 1, Key::ArrowUp => -1, Key::Home => 0, Key::End => 10,
                                                Key::Escape => { event.prevent_default(); close(&tier); return; }
                                                Key::Tab => { open.set(None); return; }
                                                _ => return,
                                            };
                                            event.prevent_default();
                                            move_option(&pop, delta);
                                        } },
                                        for (group, models) in groups.clone() {
                                            div { class: "ladder-pop-group", role: "group", aria_label: "{group}",
                                                div { class: "ladder-pop-head", aria_hidden: "true", "{group}" }
                                                for model in models {
                                                    button { r#type: "button", role: "option", class: "ladder-option", tabindex: "-1",
                                                        key: "{model.id}", "data-model": "{model.id}",
                                                        aria_selected: if model.id == row.model.id { "true" } else { "false" },
                                                        onclick: { let tier = tier.clone(); let id = model.id.clone(); move |_| {
                                                            on_intent.call(ProviderIntent::LadderModel(tier.clone(), id.clone()));
                                                            close(&tier);
                                                        } },
                                                        span { class: "ladder-mark", aria_hidden: "true", {mark(&model.group)} }
                                                        span { class: "ladder-option-name", "{model.label}" }
                                                        span { class: "ladder-option-range", {effort_range(&model.efforts)} }
                                                        Cost { rank: model.cost }
                                                    }
                                                }
                                            }
                                        }
                                        if groups.is_empty() { p { class: "ladder-pop-empty", "No dispatchable models. Add a provider key first." } }
                                    }
                                }
                            }
                            div { class: "ladder-effort-cell",
                                span { class: "ladder-dot", "data-on": if row.effort_changed { "true" } else { "false" }, aria_hidden: "true" }
                                if row.model.efforts.is_empty() {
                                    span { class: "ladder-effort ladder-noeffort", aria_disabled: "true", title: "This model has no effort setting", "Not adjustable" }
                                } else {
                                    div { class: "ladder-effort", role: "radiogroup", aria_label: "{name} effort",
                                        for level in row.model.efforts.clone() {
                                            label { class: "ladder-seg", key: "{level}",
                                                input { r#type: "radio", name: "ladder-effort-{tier}", value: "{level}",
                                                    checked: row.effort.as_deref() == Some(level.as_str()), disabled: pending,
                                                    onchange: { let tier = tier.clone(); let level = level.clone(); move |_| on_intent.call(ProviderIntent::LadderEffort(tier.clone(), level.clone())) } }
                                                span { {effort_label(&level)} }
                                            }
                                        }
                                    }
                                }
                            }
                            label { class: "ladder-default",
                                span { class: "ladder-dot", "data-on": if row.default_changed { "true" } else { "false" }, aria_hidden: "true" }
                                input { r#type: "radio", name: "ladder-default", value: "{tier}", checked: is_default, disabled: pending,
                                    aria_label: "Use {name} as default tier",
                                    onchange: { let tier = tier.clone(); move |_| on_intent.call(ProviderIntent::LadderDefault(tier.clone())) } }
                                span { class: "ladder-default-text", "Default" }
                            }
                        }
                    }
                }
            }
            div { class: "ladder-slot", "data-active": if changes > 0 || data.status.error.is_some() || pending { "true" } else { "false" },
                if let Some(error) = data.status.error.clone() {
                    span { class: "ladder-slot-text ui-error", role: "alert", title: "{error}", "{error}" }
                } else if pending {
                    span { class: "ladder-slot-text", role: "status", "Applying…" }
                } else if changes > 0 {
                    span { class: "ladder-slot-text", role: "status", if changes == 1 { "1 unsaved change" } else { "{changes} unsaved changes" } }
                }
                if changes > 0 || pending {
                    button { r#type: "button", class: "ui-button", disabled: pending,
                        onclick: move |_| on_intent.call(ProviderIntent::Discard("tier:ladder".into())), "Discard" }
                    button { r#type: "button", class: "ui-button ui-button-primary", disabled: pending || changes == 0,
                        onclick: move |_| on_intent.call(ProviderIntent::ApplyLadder), "Apply" }
                }
            }
        }
    }
}

/// Focus the selected option (else the first) after the popover mounts.
fn move_option_selected(pop: &str) {
    let _ = js_sys::eval(&format!(
        "requestAnimationFrame(()=>{{const p=document.getElementById({pop:?});\
         (p?.querySelector('[aria-selected=true]')||p?.querySelector('[role=option]'))?.focus();}})"
    ));
}

#[cfg(test)]
mod effort_table_tests {
    use super::*;

    #[test]
    fn effort_ids_follow_table_order_and_xhigh_label_is_unhyphenated() {
        assert_eq!(
            effort_ids(),
            ["off", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(effort_label("xhigh"), "XHigh");
    }
}
