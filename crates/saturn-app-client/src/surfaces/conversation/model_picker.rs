//! Chat model and effort picker: a trigger plus one native popover menu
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

/// Choose the edge that leaves more room for scrolling.
#[cfg(any(target_arch = "wasm32", test))]
fn vertical_anchor(side: Side, top: f64, bottom: f64, height: f64) -> (&'static str, f64) {
    let (from_top, from_bottom) = match side {
        Side::Trigger => (bottom + 6., height - top + 6.),
        Side::Submenu => (top - 5., height - bottom - 5.),
    };
    if from_top <= from_bottom {
        ("top", from_top)
    } else {
        ("bottom", from_bottom)
    }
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
        let (edge, inset) = vertical_anchor(side, rect.top(), rect.bottom(), height);
        let (horizontal, offset) = match side {
            Side::Trigger => ("right", width - rect.right()),
            Side::Submenu => {
                let menu = anchor
                    .closest("[popover]")
                    .ok()
                    .flatten()
                    .map(|menu| menu.get_bounding_client_rect())
                    .unwrap_or_else(|| rect.clone());
                let space = width - menu.right();
                if space >= 240. + 4. + 8. || space > menu.left() {
                    ("left", menu.right() + 4.)
                } else {
                    ("right", width - menu.left() + 4.)
                }
            }
        };
        let style = format!("--cv-x:{offset}px;--cv-y:{inset}px;{horizontal}:var(--cv-horizontal);{edge}:var(--cv-vertical)");
        let _ = popover.set_attribute("style", &style);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (anchor, popover, side);
}

/// Style revealing `overflow` hidden px at a constant speed; None if it fits.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn marquee_style(overflow: f64) -> Option<String> {
    /// Speed in px/s; the keyframes move during 76% of each cycle.
    const MARQUEE_SPEED: f64 = 35.;
    const MARQUEE_TRAVEL: f64 = 0.76;
    (overflow >= 1.).then(|| {
        let shift = overflow.ceil() + 1.;
        let seconds = shift / (MARQUEE_SPEED * MARQUEE_TRAVEL);
        format!("--cv-marquee-shift:-{shift}px;--cv-marquee-time:{seconds:.2}s")
    })
}

/// Tooltip `(left, top)` below the row, or above when the viewport ends.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn tip_position(row: [f64; 4], tip: (f64, f64), viewport: (f64, f64)) -> (f64, f64) {
    const TIP_GAP: f64 = 4.;
    const VIEWPORT_MARGIN: f64 = 8.;
    let [left, top, _, bottom] = row;
    let x = left
        .min(viewport.0 - tip.0 - VIEWPORT_MARGIN)
        .max(VIEWPORT_MARGIN);
    let y = if bottom + TIP_GAP + tip.1 <= viewport.1 - VIEWPORT_MARGIN {
        bottom + TIP_GAP
    } else {
        (top - TIP_GAP - tip.1).max(VIEWPORT_MARGIN)
    };
    (x, y)
}

/// Measures each truncated name and anchors the row's full-name tooltip.
fn reveal(row: &MountedData) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(row) = row.downcast::<web_sys::Element>() else {
            return;
        };
        let Ok(names) = row.query_selector_all(".cv-marquee") else {
            return;
        };
        let mut truncated = false;
        for index in 0..names.length() {
            let Some(name) = names
                .item(index)
                .and_then(|node| node.dyn_into::<web_sys::Element>().ok())
            else {
                continue;
            };
            let visible = name
                .parent_element()
                .map_or(0, |parent| parent.client_width());
            match marquee_style(f64::from(name.scroll_width() - visible)) {
                Some(style) => {
                    let _ = name.set_attribute("style", &style);
                    let _ = name.set_attribute("data-overflow", "");
                    truncated = true;
                }
                None => {
                    let _ = name.remove_attribute("style");
                    let _ = name.remove_attribute("data-overflow");
                }
            }
        }
        if !truncated {
            let _ = row.remove_attribute("data-overflow");
            return;
        }
        let _ = row.set_attribute("data-overflow", "");
        let (Some(window), Ok(Some(tip))) =
            (web_sys::window(), row.query_selector(".cv-model-tip"))
        else {
            return;
        };
        let size = |value: Result<wasm_bindgen::JsValue, _>| {
            value.ok().and_then(|value| value.as_f64()).unwrap_or(0.)
        };
        let rect = row.get_bounding_client_rect();
        let tip_rect = tip.get_bounding_client_rect();
        let (x, y) = tip_position(
            [rect.left(), rect.top(), rect.right(), rect.bottom()],
            (tip_rect.width(), tip_rect.height()),
            (size(window.inner_width()), size(window.inner_height())),
        );
        let _ = tip.set_attribute("style", &format!("left:{x}px;top:{y}px"));
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = row;
}

#[derive(Clone, Debug, PartialEq)]
enum TipEvent {
    Show(ModelPickerIntent),
    Hide(ModelPickerIntent),
    Scroll,
}

/// The one row whose marquee and tooltip are active after `event`.
fn tip_after(active: Option<ModelPickerIntent>, event: TipEvent) -> Option<ModelPickerIntent> {
    match event {
        TipEvent::Show(row) => Some(row),
        TipEvent::Hide(row) if active.as_ref() == Some(&row) => None,
        TipEvent::Hide(_) => active,
        TipEvent::Scroll => None,
    }
}

fn tip_event(mut active: Signal<Option<ModelPickerIntent>>, event: TipEvent) {
    let next = tip_after(active.peek().clone(), event);
    if *active.peek() != next {
        active.set(next);
    }
}

#[component]
fn PickerRow(
    row: ModelPickerRow,
    close: String,
    intent: ModelPickerIntent,
    active: Signal<Option<ModelPickerIntent>>,
    on_intent: EventHandler<ModelPickerIntent>,
) -> Element {
    let mut mounted = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let show = {
        let intent = intent.clone();
        move || {
            if let Some(row) = mounted.peek().as_ref() {
                reveal(row);
            }
            tip_event(active, TipEvent::Show(intent.clone()));
        }
    };
    let hide = {
        let intent = intent.clone();
        move || tip_event(active, TipEvent::Hide(intent.clone()))
    };
    let (enter, leave) = (show.clone(), hide.clone());
    let lit = active.read().as_ref() == Some(&intent);
    rsx! {
        button { class: "cv-model-row", r#type: "button", role: "menuitemradio",
            aria_checked: row.selected.to_string(),
            popovertarget: close, popovertargetaction: "hide",
            "data-tip": lit.then_some("on"),
            onmounted: move |event: MountedEvent| mounted.set(Some(event.data())),
            onmouseenter: move |_| enter(),
            onfocus: move |_| show(),
            onmouseleave: move |_| leave(),
            onblur: move |_| hide(),
            onclick: move |_| on_intent.call(intent.clone()),
            span { class: "cv-model-row-text",
                span { class: "cv-model-row-title", span { class: "cv-marquee", "{row.title}" } }
                if let Some(detail) = &row.detail {
                    span { class: "cv-model-row-detail", span { class: "cv-marquee", "{detail}" } }
                }
            }
            span { class: "cv-model-check", aria_hidden: "true", if row.selected { "✓" } }
            span { class: "cv-model-tip", aria_hidden: "true",
                span { class: "cv-model-tip-title", "{row.title}" }
                if let Some(detail) = &row.detail { span { class: "cv-model-tip-detail", "{detail}" } }
            }
        }
    }
}

#[component]
pub fn ModelPicker(
    display: ModelPickerDisplay,
    #[props(default = "new chat")] subject: &'static str,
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
    let active = use_signal(|| None::<ModelPickerIntent>);
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-conversation.css") }
        div { class: "ui-conversation cv-model-pick",
            button { id: trigger, class: "cv-model-trigger", r#type: "button",
                disabled: display.disabled, aria_haspopup: "menu",
                aria_label: "Model for {subject}: {display.label}",
                popovertarget: menu.clone(),
                onclick: move |_| place(&trigger_anchor, &trigger_menu, Side::Trigger),
                span { class: "cv-model-label", "{display.label}" }
                if let Some(effort) = display.effort { span { class: "cv-model-effort", "{effort}" } }
                span { class: "cv-model-caret", aria_hidden: "true", "⌄" }
            }
            div { id: menu.clone(), class: "cv-model-menu", popover: "auto", role: "menu", aria_label: "Model",
                onscroll: move |_| tip_event(active, TipEvent::Scroll),
                for row in display.tiers {
                    PickerRow { key: "{row.value}", intent: ModelPickerIntent::Tier(row.value.clone()), row, close: menu.clone(), active, on_intent }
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
                onscroll: move |_| tip_event(active, TipEvent::Scroll),
                for row in display.efforts {
                    PickerRow { key: "{row.value}", intent: ModelPickerIntent::Effort(row.value.clone()), row, close: menu.clone(), active, on_intent }
                }
            }
            div { id: more_menu, class: "cv-model-menu cv-model-submenu", popover: "auto", role: "menu", aria_label: "More models",
                onscroll: move |_| tip_event(active, TipEvent::Scroll),
                for group in display.groups {
                    div { key: "{group.name}", class: "cv-model-group", role: "group", aria_label: "{group.name}",
                        div { class: "cv-model-group-name", aria_hidden: "true", "{group.name}" }
                        for row in group.models {
                            PickerRow { key: "{row.value}", intent: ModelPickerIntent::Model(row.value.clone()), row, close: menu.clone(), active, on_intent }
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

    #[test]
    fn picker_opens_toward_available_space_on_short_screens() {
        assert_eq!(vertical_anchor(Side::Trigger, 60., 88., 360.), ("top", 94.));
        assert_eq!(
            vertical_anchor(Side::Trigger, 280., 308., 360.),
            ("bottom", 86.)
        );
        assert_eq!(
            vertical_anchor(Side::Submenu, 92., 124., 400.),
            ("top", 87.)
        );
        assert_eq!(
            vertical_anchor(Side::Submenu, 300., 332., 600.),
            ("bottom", 263.)
        );
    }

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

    #[test]
    fn every_row_name_is_a_marquee_with_an_aria_hidden_full_name_tip() {
        let long = "thinkingmachines/inkling-2-mini-preview-0925";
        let html = render(ModelPickerDisplay {
            id: "p".into(),
            tiers: vec![row("normal", true)],
            groups: vec![ModelPickerGroup {
                name: "OpenRouter".into(),
                models: vec![row(long, false)],
            }],
            ..Default::default()
        });
        assert!(html.contains(&format!(r#"<span class="cv-marquee">{long}</span>"#)));
        assert!(html.contains(&format!(
            r#"<span class="cv-model-tip-title">{long}</span>"#
        )));
        assert!(html.contains(r#"<span class="cv-marquee">normal-model</span>"#));
        assert_eq!(
            html.matches(r#"class="cv-model-tip" aria-hidden="true""#)
                .count(),
            2
        );
    }

    #[test]
    fn a_new_hover_replaces_the_tip_and_scrolling_hides_it() {
        let (a, b) = (
            ModelPickerIntent::Model("a".into()),
            ModelPickerIntent::Tier("a".into()),
        );
        let active = tip_after(None, TipEvent::Show(a.clone()));
        let active = tip_after(active, TipEvent::Show(b.clone()));
        assert_eq!(active, Some(b.clone()));
        let active = tip_after(active, TipEvent::Hide(a.clone()));
        assert_eq!(active, Some(b.clone()));
        assert_eq!(tip_after(active.clone(), TipEvent::Scroll), None);
        assert_eq!(tip_after(active, TipEvent::Hide(b)), None);
    }

    #[test]
    fn only_the_active_row_renders_its_tip() {
        #[component]
        fn Rows(active: ModelPickerIntent) -> Element {
            let active = use_signal(|| Some(active));
            rsx! {
                for value in ["x", "y", "z"] {
                    PickerRow { key: "{value}", row: row(value, false), close: "m",
                        intent: ModelPickerIntent::Model(value.into()), active, on_intent: |_| {} }
                }
            }
        }
        let mut dom = VirtualDom::new_with_props(
            Rows,
            RowsProps {
                active: ModelPickerIntent::Model("y".into()),
            },
        );
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert_eq!(html.matches(r#"data-tip="on""#).count(), 1);
        let lit = html.split(r#"data-tip="on""#).nth(1).unwrap();
        assert!(lit.split("</button>").next().unwrap().contains(">y<"));
    }

    #[test]
    fn marquee_only_runs_when_the_name_overflows_at_constant_speed() {
        assert_eq!(marquee_style(0.), None);
        assert_eq!(marquee_style(0.5), None);
        assert_eq!(marquee_style(-12.), None);
        assert_eq!(
            marquee_style(52.),
            Some("--cv-marquee-shift:-53px;--cv-marquee-time:1.99s".into())
        );
        let seconds = |overflow: f64| {
            let style = marquee_style(overflow).unwrap();
            let time = style.split("time:").nth(1).unwrap();
            time.trim_end_matches('s').parse::<f64>().unwrap()
        };
        assert!((seconds(265.) / seconds(132.) - 2.).abs() < 0.02);
    }

    #[test]
    fn tip_sits_below_the_row_and_stays_inside_the_viewport() {
        let viewport = (800., 600.);
        assert_eq!(
            tip_position([500., 100., 740., 132.], (200., 40.), viewport),
            (500., 136.)
        );
        assert_eq!(
            tip_position([700., 100., 790., 132.], (300., 40.), viewport),
            (492., 136.)
        );
        assert_eq!(
            tip_position([2., 560., 200., 592.], (900., 40.), viewport),
            (8., 516.)
        );
    }
}
