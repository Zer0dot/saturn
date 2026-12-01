//! New-chat model and effort picker: a trigger plus one native popover menu
//! with Effort and More models submenus. Selection authority is the adapter's.
use dioxus::prelude::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelPickerRow {
    pub value: String,
    pub title: String,
    pub detail: Option<String>,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelPickerGroup {
    pub name: String,
    pub models: Vec<ModelPickerRow>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelPickerDisplay {
    pub id: String,
    pub label: String,
    pub effort: Option<String>,
    pub tiers: Vec<ModelPickerRow>,
    /// Empty when the chosen model has no adjustable effort.
    pub efforts: Vec<ModelPickerRow>,
    pub groups: Vec<ModelPickerGroup>,
    pub disabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelPickerIntent {
    Tier(String),
    Model(String),
    /// Empty value selects the inherited default.
    Effort(String),
}

#[derive(Clone, Copy)]
enum Side {
    Trigger,
    Submenu,
}

/// Top-layer popovers ignore positioned ancestors, so anchor them by rect.
fn place(anchor: &str, popover: &str, side: Side) {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some(document) = window.document() else {
            return;
        };
        let (Some(anchor), Some(popover)) = (
            document.get_element_by_id(anchor),
            document.get_element_by_id(popover),
        ) else {
            return;
        };
        let size = |value: Result<wasm_bindgen::JsValue, _>| {
            value.ok().and_then(|value| value.as_f64()).unwrap_or(0.)
        };
        let (width, height) = (size(window.inner_width()), size(window.inner_height()));
        let rect = anchor.get_bounding_client_rect();
        let style = match side {
            Side::Trigger => {
                let right = (width - rect.right()).max(8.);
                if height - rect.bottom() >= 300. {
                    format!("top:{}px;right:{right}px", rect.bottom() + 6.)
                } else {
                    format!("bottom:{}px;right:{right}px", height - rect.top() + 6.)
                }
            }
            Side::Submenu => {
                let menu = anchor
                    .closest("[popover]")
                    .ok()
                    .flatten()
                    .map(|menu| menu.get_bounding_client_rect())
                    .unwrap_or_else(|| rect.clone());
                let horizontal = if width - menu.right() >= 250. {
                    format!("left:{}px", menu.right() + 4.)
                } else {
                    format!("right:{}px", (width - menu.left() + 4.).max(8.))
                };
                let vertical = if height - rect.top() >= 260. {
                    format!("top:{}px", rect.top() - 5.)
                } else {
                    format!("bottom:{}px", (height - rect.bottom() - 5.).max(8.))
                };
                format!("{horizontal};{vertical}")
            }
        };
        let _ = popover.set_attribute("style", &style);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (anchor, popover, side);
}

#[component]
fn PickerRow(
    row: ModelPickerRow,
    close: String,
    intent: ModelPickerIntent,
    on_intent: EventHandler<ModelPickerIntent>,
) -> Element {
    rsx! {
        button { class: "cv-model-row", r#type: "button", role: "menuitemradio",
            aria_checked: row.selected.to_string(),
            popovertarget: close, popovertargetaction: "hide",
            onclick: move |_| on_intent.call(intent.clone()),
            span { class: "cv-model-row-text",
                span { class: "cv-model-row-title", "{row.title}" }
                if let Some(detail) = row.detail { span { class: "cv-model-row-detail", "{detail}" } }
            }
            span { class: "cv-model-check", aria_hidden: "true", if row.selected { "✓" } }
        }
    }
}

#[component]
pub fn ModelPicker(
    display: ModelPickerDisplay,
    on_intent: EventHandler<ModelPickerIntent>,
) -> Element {
    let trigger = format!("{}-trigger", display.id);
    let menu = format!("{}-menu", display.id);
    let effort_row = format!("{}-effort-row", display.id);
    let effort_menu = format!("{}-effort", display.id);
    let more_row = format!("{}-more-row", display.id);
    let more_menu = format!("{}-more", display.id);
    let effort_value = display
        .efforts
        .iter()
        .find(|row| row.selected)
        .map(|row| row.title.clone())
        .unwrap_or_default();
    let (trigger_anchor, trigger_menu) = (trigger.clone(), menu.clone());
    let (effort_anchor, effort_target) = (effort_row.clone(), effort_menu.clone());
    let (more_anchor, more_target) = (more_row.clone(), more_menu.clone());
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-conversation.css") }
        div { class: "ui-conversation cv-model-pick",
            button { id: trigger, class: "cv-model-trigger", r#type: "button",
                disabled: display.disabled, aria_haspopup: "menu",
                aria_label: "Model for new chat: {display.label}",
                popovertarget: menu.clone(),
                onclick: move |_| place(&trigger_anchor, &trigger_menu, Side::Trigger),
                span { class: "cv-model-label", "{display.label}" }
                if let Some(effort) = display.effort { span { class: "cv-model-effort", "{effort}" } }
                span { class: "cv-model-caret", aria_hidden: "true", "⌄" }
            }
            div { id: menu.clone(), class: "cv-model-menu", popover: "auto", role: "menu", aria_label: "Model",
                for row in display.tiers {
                    PickerRow { key: "{row.value}", intent: ModelPickerIntent::Tier(row.value.clone()), row, close: menu.clone(), on_intent }
                }
                div { class: "cv-model-divider", role: "separator" }
                if !display.efforts.is_empty() {
                    button { id: effort_row, class: "cv-model-row cv-model-sub", r#type: "button",
                        role: "menuitem", aria_haspopup: "menu", popovertarget: effort_menu.clone(),
                        onclick: move |_| place(&effort_anchor, &effort_target, Side::Submenu),
                        span { class: "cv-model-row-title", "Effort" }
                        span { class: "cv-model-sub-value", "{effort_value}" }
                        span { class: "cv-model-chevron", aria_hidden: "true", "›" }
                    }
                }
                if !display.groups.is_empty() {
                    button { id: more_row, class: "cv-model-row cv-model-sub", r#type: "button",
                        role: "menuitem", aria_haspopup: "menu", popovertarget: more_menu.clone(),
                        onclick: move |_| place(&more_anchor, &more_target, Side::Submenu),
                        span { class: "cv-model-row-title", "More models" }
                        span { class: "cv-model-chevron", aria_hidden: "true", "›" }
                    }
                }
            }
            div { id: effort_menu, class: "cv-model-menu cv-model-submenu", popover: "auto", role: "menu", aria_label: "Effort",
                for row in display.efforts {
                    PickerRow { key: "{row.value}", intent: ModelPickerIntent::Effort(row.value.clone()), row, close: menu.clone(), on_intent }
                }
            }
            div { id: more_menu, class: "cv-model-menu cv-model-submenu", popover: "auto", role: "menu", aria_label: "More models",
                for group in display.groups {
                    div { key: "{group.name}", class: "cv-model-group", role: "group", aria_label: "{group.name}",
                        div { class: "cv-model-group-name", aria_hidden: "true", "{group.name}" }
                        for row in group.models {
                            PickerRow { key: "{row.value}", intent: ModelPickerIntent::Model(row.value.clone()), row, close: menu.clone(), on_intent }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: &str, selected: bool) -> ModelPickerRow {
        ModelPickerRow {
            value: value.into(),
            title: value.into(),
            detail: Some(format!("{value}-model")),
            selected,
        }
    }

    fn render(display: ModelPickerDisplay) -> String {
        let mut dom = VirtualDom::new_with_props(
            |display: ModelPickerDisplay| rsx! { ModelPicker { display, on_intent: |_| {} } },
            display,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn trigger_and_menus_are_native_popovers_and_effort_row_hides_without_levels() {
        let display = ModelPickerDisplay {
            id: "p".into(),
            label: "Normal · neon".into(),
            effort: Some("Medium".into()),
            tiers: vec![row("cheap", false), row("normal", true)],
            efforts: vec![row("medium", true), row("", false)],
            groups: vec![ModelPickerGroup {
                name: "Google".into(),
                models: vec![row("neon", false)],
            }],
            disabled: false,
        };
        let html = render(display.clone());
        assert!(html.contains(r#"popovertarget="p-menu""#));
        assert!(html.contains(r#"id="p-menu""#) && html.contains(r#"popover="auto""#));
        assert!(html.contains(r#"popovertarget="p-effort""#));
        assert!(html.contains(r#"popovertarget="p-more""#));
        assert!(html.contains("Normal · neon") && html.contains("Medium"));
        assert!(html.contains("normal-model"));
        assert_eq!(html.matches(r#"aria-checked="true""#).count(), 2);
        let html = render(ModelPickerDisplay {
            efforts: vec![],
            effort: None,
            ..display
        });
        assert!(!html.contains(r#"popovertarget="p-effort""#));
        assert!(!html.contains("cv-model-effort"));
    }
}
