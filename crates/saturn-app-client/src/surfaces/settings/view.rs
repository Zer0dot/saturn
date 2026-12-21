use super::split::{effective_selection, ListInspector, ListRow};
use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{
    ActionButton, ButtonTone, DialogFrame, EditorState, Feedback, StagedTextEditor, ToggleField,
};
use dioxus::prelude::*;

fn reveal_control(id: Option<String>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(id) = id {
        if let Some(element) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(&format!("settings-{id}")))
        {
            element.scroll_into_view_with_bool(true);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

/// Edge-fade state of the narrow category strip: (scrolled from start, more after).
fn strip_edges() -> (bool, bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(strip) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("settings-category-strip"))
    {
        let left = strip.scroll_left();
        let end = strip.scroll_width() - strip.client_width();
        return (left > 1, left < end - 1);
    }
    (false, false)
}

/// Keeps the current category visible when the strip opens scrolled.
fn reveal_current_category() {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(strip) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id("settings-category-strip"))
        else {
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
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
    #[props(default)] capabilities: SettingsCapabilities,
    #[props(default)] category_content: Option<Element>,
    /// Category-wide actions shown beside the category title.
    #[props(default)]
    category_actions: Option<Element>,
) -> Element {
    let category = data.category;
    let categories: Vec<_> = Category::ALL
        .into_iter()
        .filter(|c| capabilities.allows(*c))
        .collect();
    let search_results = capabilities.search(&data.query);
    let readonly = data.readonly();
    // (more before, more after) for the narrow horizontal category strip.
    let mut fade = use_signal(|| (false, false));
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
                    if capabilities.role_badge && data.role == Role::Member { span { class: "settings-badge", "Member" } }
                }
                div { class: "ui-settings-layout",
                    nav { class: "ui-settings-nav settings-navigation", aria_label: "Settings categories",
                        "data-fade-start": fade().0.to_string(), "data-fade-end": fade().1.to_string(),
                        div { id: "settings-category-strip", class: "settings-wide-nav",
                            onmounted: move |_| { reveal_current_category(); fade.set(strip_edges()); },
                            onresize: move |_| fade.set(strip_edges()),
                            onscroll: move |event: Event<ScrollData>| {
                                let left = event.scroll_left();
                                let end = f64::from(event.scroll_width() - event.client_width());
                                fade.set((left > 1.0, left < end - 1.0));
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
                                if capabilities.allows(category) {
                                    if let Some(actions) = category_actions.clone() {
                                        div { class: "settings-page-actions", {actions} }
                                    }
                                }
                            }
                            if readonly { p { class: "settings-scope", "Canvas configuration · Read only" } }
                            if !capabilities.allows(category) {
                                p { class: "ui-secondary", "Not available on this backend" }
                            } else { match &data.load {
                                LoadState::Loading => rsx! { p { role: "status", "Loading {category.label()}…" } },
                                LoadState::Failed(error) => rsx! {
                                    p { class: "ui-error", role: "alert", "{error}" }
                                    ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
                                },
                                LoadState::Unavailable => rsx! { p { class: "ui-secondary", "Not available on this backend" } },
                                LoadState::Ready => rsx! {
                                    div { class: "settings-category-page", onmounted: { let highlight = data.highlight.clone(); move |_| reveal_control(highlight.clone()) },
                                    if let Some(content) = category_content.clone() { {content} } else { match category {
                                        Category::Instructions if capabilities.allows_form(FormId::Instructions) => rsx! { Instructions { data: data.clone(), on_intent } },
                                        category if category.inventory() => rsx! { InventoryView { data: data.clone(), show_associations: capabilities.inventory_associations, on_intent, on_editor_request } },
                                        _ => rsx! { p { "Not available on this backend" } },
                                    } }
                                    }
                                },
                            } }
                        }
                    }
                }
                div { class: "settings-status", Feedback { state: data.feedback.clone() }
                    if let Some(notice) = data.notice.clone() { p { role: "status", "{notice}" } }
                }
                if data.close_guard && (data.dirty() || data.saving()) {
                    div { class: "ui-close-guard", role: "alert",
                        span { "Unapplied changes" }
                        if data.saving() { span { role: "status", "Saving…" } }
                        div { class: "ui-actions",
                            ActionButton { label: "Keep editing", onclick: move |_| on_intent.call(SettingsIntent::KeepEditing) }
                            ActionButton { label: "Discard & close", tone: ButtonTone::Danger, disabled: data.saving(),
                                onclick: move |_| on_intent.call(SettingsIntent::DiscardAndClose) }
                        }
                    }
                }
            }
            if let Some(confirmation) = data.confirmation.clone() {
                ConfirmationView { confirmation, on_intent }
            }
            if let Some(request) = data.protected_request.clone() {
                DialogFrame { id: "settings-protected-ask", title: request, class: "settings-lane settings-small-dialog",
                    on_close: move |_| on_intent.call(SettingsIntent::DismissProtectedRequest),
                    div { class: "settings-dialog-body",
                        p { class: "settings-badge", "Protected Ask" }
                        p { "Protected credential or reauthentication handoff. No secret is collected in this preview." }
                        ActionButton { label: "Close", onclick: move |_| on_intent.call(SettingsIntent::DismissProtectedRequest) }
                    }
                }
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
    let draft = data.form(FormId::Instructions);
    rsx! {
        section { id: "settings-guidance", class: section_class(&data, "guidance"),
            StagedTextEditor { id: "settings-canvas-guidance", label: "Canvas addendum",
                description: "Adds shared guidance to Saturn’s base instructions.",
                value: draft.value("text"), dirty: draft.dirty(), state: draft.state.clone(), readonly: data.readonly(),
                on_input: move |value| on_intent.call(SettingsIntent::Edit(FormId::Instructions, "text".into(), value)),
                on_apply: move |_| on_intent.call(SettingsIntent::Apply(FormId::Instructions)),
                on_reset: move |_| on_intent.call(SettingsIntent::Reset(FormId::Instructions)),
            }
            if draft.state == EditorState::Conflict {
                ActionButton { label: "Load saved version", onclick: move |_| on_intent.call(SettingsIntent::Reload(FormId::Instructions)) }
            }
            details { class: "ui-base", summary { "Base instructions · Read only" } pre { "{data.base_instructions}" } }
        }
    }
}

#[component]
pub fn InventoryView(
    data: SettingsData,
    show_associations: bool,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
    /// Primary add action rendered after search in the toolbar.
    #[props(default)]
    toolbar_extra: Option<Element>,
    /// Extra inspector controls for the shown item id (e.g. delete).
    #[props(default)]
    item_actions: Option<Callback<String, Element>>,
    /// Controls beside the shown item's kind badge, at the top of the inspector.
    #[props(default)]
    header_actions: Option<Callback<String, Element>>,
    /// Show the editor action as "Edit" in the heading instead of at the end.
    #[props(default)]
    editor_in_header: bool,
    /// Omit the kind badge where the category already says it (one kind).
    #[props(default)]
    hide_kind_badge: bool,
    /// Search and filters on one line; each filter names itself in its select.
    #[props(default)]
    compact_toolbar: bool,
) -> Element {
    let Some(mut inventory) = data.inventory().cloned() else {
        return rsx! { p { "Not available on this backend" } };
    };
    // Missing association metadata is unknown, not an empty membership set.
    if !show_associations {
        inventory.association.clear();
    }
    match &inventory.state {
        LoadState::Loading => return rsx! { p { role: "status", "Loading inventory…" } },
        LoadState::Failed(error) => {
            return rsx! {
                p { class: "ui-error", role: "alert", "{error}" }
                ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
            }
        }
        LoadState::Unavailable => {
            return rsx! { p { class: "ui-secondary", "Not available on this backend" } }
        }
        LoadState::Ready => (),
    }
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
    let mut associations = vec![("unattached".into(), "Unattached".into())];
    for item in &inventory.items {
        for association in &item.agents {
            if !associations.contains(association) {
                associations.push(association.clone());
            }
        }
    }
    let rows: Vec<ListRow> = filtered
        .iter()
        .map(|item| ListRow {
            id: item.id.clone(),
            name: item.name.clone(),
            status: if show_associations {
                format!(
                    "{} · {} · {}",
                    item.kind,
                    status_label(&item.status),
                    if item.agents.is_empty() {
                        "Unattached".to_string()
                    } else {
                        format!("{} agent(s)", item.agents.len())
                    }
                )
            } else {
                format!("{} · {}", item.kind, status_label(&item.status))
            },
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
    let editor_label = |request: &EditorRequest| {
        if request.kind == EditorKind::Skill {
            "Open shared skill editor"
        } else {
            "Open shared editor"
        }
    };
    let header_editor = request.clone().filter(|_| editor_in_header);
    let footer_editor = request.filter(|_| !editor_in_header);
    let controls = if compact_toolbar {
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
                    InventoryFilter { name: "kind", label: "Kind", compact: compact_toolbar, value: inventory.kind, options: unique(|item| item.kind.clone()), on_intent }
                    if show_associations {
                        InventoryFilter { name: "association", label: "Agent", compact: compact_toolbar, value: inventory.association, options: associations, on_intent }
                    }
                    InventoryFilter { name: "origin", label: "Origin", compact: compact_toolbar, value: inventory.origin, options: unique(|item| item.origin.clone()), on_intent }
                    InventoryFilter { name: "status", label: "Status", compact: compact_toolbar, value: inventory.status, options: unique(|item| item.status.clone()).into_iter().map(|(value, _)| { let label = status_label(&value); (value, label) }).collect::<Vec<_>>(), on_intent }
                }
            },
            inspector: rsx! {
                if let Some(item) = item {
                    section { class: "settings-inventory-detail",
                        div { class: "settings-card-heading", h3 { "{item.name}" }
                            if header_editor.is_some() || header_actions.is_some() {
                                div { class: "settings-card-actions",
                                    if !hide_kind_badge { span { class: "settings-badge", "{item.kind}" } }
                                    if let Some(request) = header_editor {
                                        ActionButton { label: "Edit", aria_label: editor_label(&request).to_string(),
                                            onclick: move |_| on_editor_request.call(request.clone()) }
                                    }
                                    if let Some(actions) = header_actions { {actions.call(item.id.clone())} }
                                }
                            } else if !hide_kind_badge {
                                span { class: "settings-badge", "{item.kind}" }
                            }
                        }
                        p { "{item.description}" }
                        dl { class: "settings-facts",
                            dt { "Status" } dd { {status_label(&item.status)} }
                            dt { "Creator / origin" } dd { "{item.origin}" }
                            if show_associations {
                                dt { "Agents" } dd { if item.agents.is_empty() { "Unattached" } else { {item.agents.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")} } }
                            }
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
                        if let Some(request) = footer_editor {
                            ActionButton { label: editor_label(&request),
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

#[component]
fn ConfirmationView(
    confirmation: Confirmation,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let kind = confirmation.kind;
    let blocked = !confirmation.acknowledged
        || (kind.needs_replacement()
            && !confirmation
                .replacements
                .iter()
                .any(|(value, _)| value == &confirmation.replacement))
        || (kind == DangerKind::RestoreCanvas && !confirmation.validated);
    rsx! {
        DialogFrame { id: "settings-confirmation", title: kind.title(), class: "settings-lane settings-small-dialog",
            on_close: move |_| on_intent.call(SettingsIntent::CancelDanger),
            div { class: "settings-dialog-body",
                p { "{kind.detail()}" }
                if let Some(error) = confirmation.error { p { class: "ui-error", role: "alert", "{error}" } }
                if let Some(notice) = confirmation.notice { p { role: "status", "{notice}" } }
                if kind == DangerKind::RestoreCanvas {
                    div { class: "ui-setting-row", span { "Archive" } span { class: "ui-value", "{confirmation.archive}" }
                        ActionButton { label: "Choose archive", onclick: move |_| on_intent.call(SettingsIntent::ChooseArchive) }
                    }
                    div { class: "settings-action-row",
                        ActionButton { label: "Validate archive", onclick: move |_| on_intent.call(SettingsIntent::ValidateArchive) }
                        ActionButton { label: "Export current Canvas", onclick: move |_| on_intent.call(SettingsIntent::Export) }
                    }
                    p { role: "status", if confirmation.validated { "Archive validated" } else { "Not validated" } }
                }
                if kind.needs_replacement() && confirmation.replacements.is_empty() { p { class: "ui-error", "No compatible replacement available. Keep the existing connection." } }
                if kind.needs_replacement() {
                    label { class: "settings-field", "Replacement / resulting mode"
                        select { class: "ui-select", value: confirmation.replacement,
                            onchange: move |event| on_intent.call(SettingsIntent::Replacement(event.value())),
                            option { value: "", "Choose explicitly" }
                            for (value, label) in confirmation.replacements {
                                option { value, "{label}" }
                            }
                        }
                    }
                }
                ToggleField { id: "settings-confirm-impact", label: "I confirm this impact", checked: confirmation.acknowledged,
                    onchange: move |value| on_intent.call(SettingsIntent::Acknowledge(value)) }
                div { class: "settings-action-row",
                    ActionButton { label: "Cancel", onclick: move |_| on_intent.call(SettingsIntent::CancelDanger) }
                    ActionButton { label: "Confirm", tone: ButtonTone::Danger, disabled: blocked, onclick: move |_| on_intent.call(SettingsIntent::ConfirmDanger) }
                }
            }
        }
    }
}
