//! Shared list + inspector layout for list-style Settings categories.
//! Desktop shows both panes; at ≤820px it becomes drill-in (row → inspector,
//! Back → list). Selection is controlled by the caller; drill state is local.
use dioxus::prelude::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListRow {
    pub id: String,
    pub name: String,
    /// One-line status, e.g. `Connected · 6 models`.
    pub status: String,
    /// Short provider/item mark (1–2 chars); empty hides the icon.
    pub mark: String,
    /// Bulk-selection checkbox state; `None` renders no checkbox.
    pub checked: Option<bool>,
}

/// Uppercased first character of a label, as a row or option mark.
pub(super) fn mark(label: &str) -> String {
    label
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

/// The row the inspector shows: the caller's selection while it is still
/// listed, otherwise the first row (desktop never shows an empty inspector).
pub fn effective_selection(rows: &[ListRow], selected: Option<&str>) -> Option<String> {
    selected
        .filter(|id| rows.iter().any(|row| row.id == *id))
        .map(str::to_string)
        .or_else(|| rows.first().map(|row| row.id.clone()))
}

#[component]
pub fn ListInspector(
    /// Stable DOM id prefix.
    id: String,
    /// Accessible label for the list.
    label: String,
    rows: Vec<ListRow>,
    selected: Option<String>,
    on_select: EventHandler<String>,
    /// Search + primary add action row, spanning both panes.
    #[props(default)]
    toolbar: Option<Element>,
    inspector: Element,
    #[props(default)] empty: Option<String>,
    /// Bulk-selection toggles for rows with `checked: Some(_)`.
    #[props(default)]
    on_check: Option<EventHandler<(String, bool)>>,
    /// Disables bulk checkboxes while an operation is pending.
    #[props(default)]
    check_disabled: bool,
) -> Element {
    let mut drilled = use_signal(|| false);
    let selected = effective_selection(&rows, selected.as_deref());
    let drilled_attr = if drilled() { "true" } else { "false" };
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-settings-split.css") }
        div { class: "settings-split", id: "{id}", "data-drilled": drilled_attr,
            if let Some(toolbar) = toolbar { div { class: "settings-split-toolbar", {toolbar} } }
            div { class: "settings-split-list",
                div { class: "settings-split-rows", role: "listbox", aria_label: label.clone(),
                    if rows.is_empty() {
                        p { class: "settings-split-empty", {empty.clone().unwrap_or_else(|| "Nothing here yet".into())} }
                    }
                    for row in rows {
                        div { key: "{row.id}", class: "settings-split-item", role: "none",
                            if let Some(checked) = row.checked {
                                input { r#type: "checkbox", class: "settings-split-check", checked, disabled: check_disabled,
                                    aria_label: format!("Select {}", row.name),
                                    onchange: { let rid = row.id.clone(); move |event: FormEvent| if let Some(handler) = on_check { handler.call((rid.clone(), event.checked())); } } }
                            }
                            button { r#type: "button", role: "option",
                                class: "settings-split-row", id: format!("{id}-row-{}", row.id),
                                aria_selected: if selected.as_deref() == Some(row.id.as_str()) { "true" } else { "false" },
                                onclick: { let rid = row.id.clone(); move |_| { drilled.set(true); on_select.call(rid.clone()); } },
                                if !row.mark.is_empty() { span { class: "settings-split-mark", aria_hidden: "true", "{row.mark}" } }
                                span { class: "settings-split-text",
                                    span { class: "settings-split-name", "{row.name}" }
                                    span { class: "settings-split-status", "{row.status}" }
                                }
                            }
                        }
                    }
                }
            }
            div { class: "settings-split-inspector",
                button { r#type: "button", class: "settings-split-back", onclick: move |_| drilled.set(false), "‹ Back" }
                {inspector}
            }
        }
    }
}
