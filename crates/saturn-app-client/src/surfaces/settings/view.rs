use super::split::{effective_selection, ListInspector, ListRow};
use super::*;
use crate::dom::by_id;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{
    ActionButton, DialogFrame, EditorState, Feedback, FeedbackState, StagedTextEditor,
};
use dioxus::prelude::*;
use std::collections::BTreeSet;
use wasm_bindgen::JsCast;

fn reveal_control(id: Option<String>) {
    if let Some(element) = id.and_then(|id| by_id(&format!("settings-{id}"))) {
        element.scroll_into_view_with_bool(true);
    }
}

/// Edge-fade state of a scrolled strip: (scrolled from start, more after).
pub(super) fn fade_edges(left: f64, end: f64) -> (bool, bool) {
    (left > 1.0, left < end - 1.0)
}

fn strip_edges() -> (bool, bool) {
    if let Some(strip) = by_id("settings-category-strip") {
        let end = strip.scroll_width() - strip.client_width();
        return fade_edges(f64::from(strip.scroll_left()), f64::from(end));
    }
    (false, false)
}

/// Keeps the current category visible when the strip opens scrolled.
fn reveal_current_category() {
    let Some(strip) = by_id("settings-category-strip") else {
        return;
    };
    let Some(current) = strip
        .query_selector("[aria-current=page]")
        .ok()
        .flatten()
        .and_then(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
    else {
        return;
    };
    if strip.scroll_width() > strip.client_width() {
        strip.set_scroll_left(current.offset_left() - 12);
    }
}

fn section_class(data: &SettingsData, id: &str) -> String {
    if data.highlight.as_deref() == Some(id) {
        "settings-section settings-highlight".into()
    } else {
        "settings-section".into()
    }
}

#[component]
pub fn SettingsView(
    data: SettingsData,
    /// Categories this page offers, in rail order.
    categories: Vec<Category>,
    /// Controls the settings search can jump to.
    controls: Vec<ControlDestination>,
    on_intent: EventHandler<SettingsIntent>,
    #[props(default)] category_content: Option<Element>,
    /// Category-wide actions shown beside the category title.
    #[props(default)]
    category_actions: Option<Element>,
) -> Element {
    let category = data.category;
    let offered = categories.contains(&category);
    let search_results = search_controls(&controls, &categories, &data.query);
    // (more before, more after) for the narrow horizontal category strip.
    let mut fade = use_signal(|| (false, false));
    // Scroll fires per frame; only an edge change may re-render the dialog.
    let mut set_fade = move |next| {
        if *fade.peek() != next {
            fade.set(next);
        }
    };
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-settings.css") }
        if data.open {
            DialogFrame { id: "settings-lane-dialog", title: "Settings", class: "ui-settings-dialog settings-lane",
                on_close: move |_| on_intent.call(SettingsIntent::Close),
                div { class: "settings-searchbar",
                    label { class: "settings-sr-only", r#for: "settings-control-search", "Search settings controls" }
                    input { id: "settings-control-search", class: "settings-input", r#type: "search",
                        placeholder: "Search settings", value: data.query.clone(),
                        oninput: move |event| on_intent.call(SettingsIntent::Search(event.value())),
                    }
                }
                div { class: "ui-settings-layout",
                    nav { class: "ui-settings-nav settings-navigation", aria_label: "Settings categories",
                        "data-fade-start": fade().0.to_string(), "data-fade-end": fade().1.to_string(),
                        div { id: "settings-category-strip", class: "settings-wide-nav",
                            onmounted: move |_| { reveal_current_category(); set_fade(strip_edges()); },
                            onresize: move |_| set_fade(strip_edges()),
                            onscroll: move |event: Event<ScrollData>| {
                                let end = f64::from(event.scroll_width() - event.client_width());
                                set_fade(fade_edges(event.scroll_left(), end));
                            },
                            for personal in [true, false] {
                                p { class: "ui-nav-group", if personal { "Personal" } else { "Canvas" } }
                                for destination in categories.iter().copied().filter(|item| item.personal() == personal) {
                                    button { class: "ui-nav-button", r#type: "button",
                                        aria_current: if category == destination { Some("page") } else { None },
                                        onclick: move |_| on_intent.call(SettingsIntent::Navigate(destination)),
                                        "{destination.label()}"
                                    }
                                }
                            }
                        }
                    }
                    main { class: "ui-settings-content settings-content",
                        if !data.query.trim().is_empty() {
                            header { class: "settings-page-head", h2 { "Search settings" } }
                            if search_results.is_empty() { p { class: "ui-secondary", "No matching controls" } }
                            for result in search_results {
                                button { class: "settings-search-result", r#type: "button",
                                    onclick: move |_| on_intent.call(SettingsIntent::SearchResult(result.category, result.id.into())),
                                    span { "{result.label}" } span { class: "ui-secondary", "{result.category.label()}" }
                                }
                            }
                        } else {
                            header { class: "settings-page-head", "data-category": if category == Category::ToolApproval { "tool-approval" },
                                h2 { "{category.label()}" }
                                if let Some(actions) = category_actions.clone().filter(|_| offered) {
                                    div { class: "settings-page-actions", {actions} }
                                }
                            }
                            if !offered {
                                p { class: "ui-secondary", "Not available on this backend" }
                            } else { match &data.load {
                                LoadState::Loading => rsx! { p { role: "status", "Loading {category.label()}…" } },
                                LoadState::Failed(error) => rsx! {
                                    p { class: "ui-error", role: "alert", "{error}" }
                                    ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
                                },
                                LoadState::Ready => rsx! {
                                    div { class: "settings-category-page", onmounted: { let highlight = data.highlight.clone(); move |_| reveal_control(highlight.clone()) },
                                    if let Some(content) = category_content.clone() { {content} }
                                    else if category == Category::Instructions { Instructions { data: data.clone(), on_intent } }
                                    else { p { "Not available on this backend" } }
                                    }
                                },
                            } }
                        }
                    }
                }
                div { class: "settings-status", Feedback { state: FeedbackState::Idle } }
            }
        }
    }
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_string())
        .unwrap_or_default()
}

#[component]
fn Instructions(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    let draft = &data.instructions;
    rsx! {
        section { id: "settings-guidance", class: section_class(&data, "guidance"),
            StagedTextEditor { id: "settings-canvas-guidance", label: "Canvas addendum",
                description: "Adds shared guidance to Saturn’s base instructions.",
                value: draft.text.clone(), dirty: draft.dirty(), state: draft.state.clone(),
                on_input: move |value| on_intent.call(SettingsIntent::EditInstructions(value)),
                on_apply: move |_| on_intent.call(SettingsIntent::ApplyInstructions),
                on_reset: move |_| on_intent.call(SettingsIntent::ResetInstructions),
            }
            if draft.state == EditorState::Conflict {
                ActionButton { label: "Load saved version", onclick: move |_| on_intent.call(SettingsIntent::ReloadInstructions) }
            }
            details { class: "ui-base", summary { "Base instructions · Read only" } pre { "Base instructions are not returned by this settings endpoint." } }
        }
    }
}

#[component]
pub fn InventoryView(
    data: SettingsData,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
    /// Primary add action rendered after search in the toolbar.
    #[props(default)]
    toolbar_extra: Option<Element>,
    /// Extra inspector controls for the shown item id (e.g. delete).
    #[props(default)]
    item_actions: Option<Callback<String, Element>>,
    /// Controls beside a shown skill's Edit action, at the top of the inspector.
    #[props(default)]
    header_actions: Option<Callback<String, Element>>,
) -> Element {
    let Some(inventory) = data.inventory().cloned() else {
        return rsx! { p { "Not available on this backend" } };
    };
    match &inventory.state {
        LoadState::Loading => return rsx! { p { role: "status", "Loading inventory…" } },
        LoadState::Failed(error) => {
            return rsx! {
                p { class: "ui-error", role: "alert", "{error}" }
                ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
            }
        }
        LoadState::Ready => (),
    }
    // Skills are one kind: no kind badge, Edit in the heading, one-line filters.
    let skills = inventory.category == Category::Skills;
    let status_label = |status: &str| {
        if inventory.category == Category::Integrations {
            integration_status_label(status)
        } else {
            status.to_owned()
        }
    };
    let filtered = inventory.filtered();
    let unique = |field: fn(&InventoryItem) -> String| -> Vec<(String, String)> {
        let mut values = inventory.items.iter().map(field).collect::<Vec<_>>();
        values.sort();
        values.dedup();
        values
            .into_iter()
            .map(|value| (value.clone(), value))
            .collect()
    };
    let unattached = ("unattached".to_string(), "Unattached".to_string());
    let mut seen = BTreeSet::from([&unattached]);
    let mut associations = vec![unattached.clone()];
    for association in inventory.items.iter().flat_map(|item| &item.agents) {
        if seen.insert(association) {
            associations.push(association.clone());
        }
    }
    let rows: Vec<ListRow> = filtered
        .iter()
        .map(|item| ListRow {
            id: item.id.clone(),
            name: item.name.clone(),
            status: format!(
                "{} · {} · {}",
                item.kind,
                status_label(&item.status),
                if item.agents.is_empty() {
                    "Unattached".to_string()
                } else {
                    format!("{} agent(s)", item.agents.len())
                }
            ),
            mark: initial(&item.kind),
            ..Default::default()
        })
        .collect();
    let current = effective_selection(&rows, inventory.selected.as_deref());
    let item = current.and_then(|id| filtered.iter().find(|item| item.id == id).cloned());
    let request = item.as_ref().and_then(|item| {
        item.editor.map(|kind| EditorRequest {
            kind,
            item_id: item.id.clone(),
            agent_id: if kind == EditorKind::Skill {
                None
            } else {
                item.agents.first().map(|(id, _)| id.clone())
            },
        })
    });
    let controls = if skills {
        "settings-inventory-controls settings-inventory-oneline"
    } else {
        "settings-inventory-controls"
    };
    let empty = if inventory.items.is_empty() {
        "No saved definitions"
    } else {
        "No matching definitions"
    };
    rsx! {
        ListInspector { id: "settings-inventory", label: "Definitions", rows, selected: inventory.selected.clone(), empty,
            on_select: move |id| on_intent.call(SettingsIntent::InventorySelect(Some(id))),
            toolbar: rsx! {
                label { class: "settings-sr-only", r#for: "settings-inventory-search", "Search this inventory" }
                input { id: "settings-inventory-search", class: "settings-input", r#type: "search", placeholder: "Search", value: inventory.query,
                    oninput: move |event| on_intent.call(SettingsIntent::InventorySearch(event.value())) }
                {toolbar_extra}
                div { class: controls,
                    InventoryFilter { name: "kind", label: "Kind", compact: skills, value: inventory.kind, options: unique(|item| item.kind.clone()), on_intent }
                    InventoryFilter { name: "association", label: "Agent", compact: skills, value: inventory.association, options: associations, on_intent }
                    InventoryFilter { name: "origin", label: "Origin", compact: skills, value: inventory.origin, options: unique(|item| item.origin.clone()), on_intent }
                    InventoryFilter { name: "status", label: "Status", compact: skills, value: inventory.status, options: unique(|item| item.status.clone()).into_iter().map(|(value, _)| { let label = status_label(&value); (value, label) }).collect::<Vec<_>>(), on_intent }
                }
            },
            inspector: rsx! {
                if let Some(item) = item {
                    section { class: "settings-inventory-detail",
                        div { class: "settings-card-heading", h3 { "{item.name}" }
                            if skills {
                                div { class: "settings-card-actions",
                                    if let Some(request) = request.clone() {
                                        ActionButton { label: "Edit", aria_label: "Open shared skill editor",
                                            onclick: move |_| on_editor_request.call(request.clone()) }
                                    }
                                    if let Some(actions) = header_actions { {actions.call(item.id.clone())} }
                                }
                            } else {
                                span { class: "settings-badge", "{item.kind}" }
                            }
                        }
                        p { "{item.description}" }
                        dl { class: "settings-facts",
                            dt { "Status" } dd { {status_label(&item.status)} }
                            dt { "Creator / origin" } dd { "{item.origin}" }
                            dt { "Agents" } dd { if item.agents.is_empty() { "Unattached" } else { {item.agents.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")} } }
                            for (label, value) in item.details { dt { "{label}" } dd { "{value}" } }
                        }
                        if let Some(instructions) = item.instructions {
                            details { class: "ui-base", open: true, summary { "Instructions · Read only" } pre { "{instructions}" } }
                        }
                        for (name, content) in item.files {
                            details { class: "ui-base", summary { "{name}" } pre { "{content}" } }
                        }
                        if !item.modification_route.is_empty() {
                            h3 { "How to modify" }
                            p { class: "ui-secondary", "{item.modification_route}" }
                        }
                        if let Some(request) = request.filter(|_| !skills) {
                            ActionButton { label: "Open shared editor",
                                onclick: move |_| on_editor_request.call(request.clone()) }
                        }
                        if let Some(actions) = item_actions { {actions.call(item.id.clone())} }
                    }
                }
            },
        }
    }
}

#[component]
fn InventoryFilter(
    name: String,
    label: String,
    compact: bool,
    value: String,
    options: Vec<(String, String)>,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let all = if compact { label.clone() } else { "All".into() };
    rsx! {
        label { class: "settings-filter",
            if compact { span { class: "settings-sr-only", "{label}" } } else { "{label}" }
            select { class: "ui-select", value, onchange: move |event| on_intent.call(SettingsIntent::InventoryFilter(name.clone(), event.value())),
                option { value: "", "{all}" }
                for (value, label) in options { option { value, "{label}" } }
            }
        }
    }
}
