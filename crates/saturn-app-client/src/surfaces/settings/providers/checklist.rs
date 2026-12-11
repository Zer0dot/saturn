//! Per-provider model checklist: saved models stay grouped where they were
//! until Save, so toggles and staging never move rows under the cursor.
use super::{CatalogModel, ContextRow, FormStatus, OverrideEditor, ProviderIntent};
use dioxus::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// Other rows rendered at once; search narrows the rest.
pub const OTHER_RENDER_CAP: usize = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecklistSort {
    /// Discovery order with newly listed models first.
    #[default]
    Default,
    Asc,
    Desc,
}

impl ChecklistSort {
    pub const ALL: [Self; 3] = [Self::Default, Self::Asc, Self::Desc];
    pub fn key(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Asc => "A→Z",
            Self::Desc => "Z→A",
        }
    }
    pub fn parse(value: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|sort| sort.key() == value)
            .unwrap_or_default()
    }
}

/// One native-input switch on a model row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModalitySwitch {
    pub enabled: bool,
    /// The user's override; `None` = automatic (discovered or built-in).
    pub forced: Option<bool>,
    /// Automatic value came from the provider's listing, not Saturn's table.
    pub discovered: bool,
    /// The model's wire cannot carry this input.
    pub unsupported: bool,
}

impl ModalitySwitch {
    /// Why the switch shows what it shows.
    pub fn origin(self) -> &'static str {
        match (self.forced, self.discovered) {
            (Some(_), _) => "your override",
            (None, true) => "automatic, reported by the provider",
            (None, false) => "automatic, Saturn's built-in table",
        }
    }
}

/// Input names in switch order, as the API spells them and as shown.
pub const MODALITIES: [(&str, &str); 3] = [("image", "Image"), ("pdf", "PDF"), ("audio", "Audio")];

/// An enabled model's native-input switches.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelInputs {
    /// Resolved genai name the override is keyed by.
    pub model: String,
    pub switches: [ModalitySwitch; 3],
}

impl ModelInputs {
    /// Overrides after clicking switch `index`: automatic forces the opposite
    /// of what it shows; a forced switch returns to automatic.
    pub fn toggled(&self, index: usize) -> [Option<bool>; 3] {
        let mut out = self.switches.map(|s| s.forced);
        if let Some(switch) = self.switches.get(index) {
            out[index] = match switch.forced {
                Some(_) => None,
                None => Some(!switch.enabled),
            };
        }
        out
    }
}

/// One model the provider offers or the user registered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CatalogItem {
    pub id: String,
    pub label: String,
    /// Saved as enabled.
    pub saved: bool,
    /// In the latest discovery result.
    pub listed: bool,
    /// First listed by the latest discovery run that changed the set.
    pub new: bool,
    /// Listed before, missing from the latest discovery.
    pub retired: bool,
    /// Registered by ID; discovery never listed it.
    pub manual: bool,
    /// Native-input switches when the model is enabled and listed.
    pub inputs: Option<ModelInputs>,
}

/// Staged, unsaved edits for one provider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistDraft {
    /// Ids whose checked state differs from the saved state.
    pub toggled: BTreeSet<String>,
    /// Ids staged through "Add", in add order; always checked.
    pub manual: Vec<String>,
}

impl ChecklistDraft {
    pub fn is_empty(&self) -> bool {
        self.toggled.is_empty() && self.manual.is_empty()
    }
    pub fn set_checked(&mut self, items: &[CatalogItem], id: &str, checked: bool) {
        if let Some(index) = self.manual.iter().position(|m| m == id) {
            if !checked {
                self.manual.remove(index);
            }
            return;
        }
        let Some(item) = items.iter().find(|item| item.id == id) else {
            return;
        };
        if checked == item.saved {
            self.toggled.remove(id);
        } else {
            self.toggled.insert(id.to_string());
        }
    }
    pub fn uncheck_saved(&mut self, items: &[CatalogItem]) {
        self.manual.clear();
        for item in items.iter().filter(|item| item.saved) {
            self.toggled.insert(item.id.clone());
        }
    }
    /// Stages a typed id; an already known id is checked instead.
    pub fn add_manual(&mut self, items: &[CatalogItem], id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() || id.contains("::") || self.manual.iter().any(|m| m == id) {
            return false;
        }
        if items.iter().any(|item| item.id == id) {
            self.set_checked(items, id, true);
        } else {
            self.manual.push(id.to_string());
        }
        true
    }
    /// `(add, remove)` in catalog order; staged manual ids are additions.
    pub fn payload(&self, items: &[CatalogItem]) -> (Vec<String>, Vec<String>) {
        let mut add = Vec::new();
        let mut remove = Vec::new();
        for item in items.iter().filter(|item| self.toggled.contains(&item.id)) {
            if item.saved {
                remove.push(item.id.clone());
            } else {
                add.push(item.id.clone());
            }
        }
        add.extend(self.manual.iter().cloned());
        (add, remove)
    }
    /// [`Self::payload`] re-judged against `fresh` rows: each touched id
    /// keeps the state the user chose from `seen`, and no-ops drop out.
    pub fn reconcile(
        &self,
        seen: &[CatalogItem],
        fresh: &[CatalogItem],
    ) -> (Vec<String>, Vec<String>) {
        let saved = |id: &str| fresh.iter().any(|item| item.id == id && item.saved);
        let mut add = Vec::new();
        let mut remove = Vec::new();
        for item in seen.iter().filter(|item| self.toggled.contains(&item.id)) {
            match (!item.saved, saved(&item.id)) {
                (true, false) => add.push(item.id.clone()),
                (false, true) => remove.push(item.id.clone()),
                _ => {}
            }
        }
        add.extend(self.manual.iter().filter(|id| !saved(id)).cloned());
        (add, remove)
    }
}

/// Per-provider view state that is not a pending change.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistUi {
    pub query: String,
    pub sort: ChecklistSort,
    pub open: bool,
    pub manual_input: String,
    /// Shown after a rerun: what the latest discovery changed.
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelTag {
    New,
    Retired,
    Manual,
}

impl ModelTag {
    fn class(self) -> &'static str {
        match self {
            Self::New => "provider-tag provider-tag-new",
            Self::Retired => "provider-tag provider-tag-retired",
            Self::Manual => "provider-tag provider-tag-manual",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Retired => "no longer listed",
            Self::Manual => "manual",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistRow {
    pub id: String,
    /// Display label, only when it differs from the id.
    pub label: Option<String>,
    pub checked: bool,
    /// Checked state differs from the saved one.
    pub changed: bool,
    pub tag: Option<ModelTag>,
    /// Byte range of the search match within `id`.
    pub highlight: Option<(usize, usize)>,
    /// Native-input switches; only enabled models with a registry entry.
    pub inputs: Option<ModelInputs>,
    /// This row's input-override save is in flight.
    pub inputs_busy: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistView {
    pub catalog_ids: BTreeSet<String>,
    /// Provider list row id the intents address.
    pub row: String,
    pub can_discover: bool,
    pub can_add: bool,
    pub discovery: String,
    pub note: Option<String>,
    pub rediscovering: bool,
    /// This provider's save is in flight.
    pub saving: bool,
    pub enabled: Vec<ChecklistRow>,
    /// IDs staged through Add; kept separate from saved models until Save.
    pub staged: Vec<ChecklistRow>,
    pub other_total: usize,
    pub other_matches: usize,
    pub other: Vec<ChecklistRow>,
    pub open: bool,
    pub query: String,
    pub sort: ChecklistSort,
    pub manual_input: String,
    pub added: usize,
    pub removed: usize,
    pub status: FormStatus,
    pub discover_error: Option<String>,
    pub inputs_error: Option<String>,
}

/// Coarse "N units ago" for a unix-seconds timestamp.
pub fn relative_time(now: i64, then: i64) -> String {
    let secs = (now - then).max(0);
    let (value, unit) = match secs {
        0..60 => return "just now".into(),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{value} {unit}{} ago", if value == 1 { "" } else { "s" })
}

fn tag(item: &CatalogItem) -> Option<ModelTag> {
    if item.saved && item.retired {
        Some(ModelTag::Retired)
    } else if item.saved && item.manual {
        Some(ModelTag::Manual)
    } else if !item.saved && item.new {
        Some(ModelTag::New)
    } else {
        None
    }
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let lower = haystack.to_ascii_lowercase();
    lower
        .find(needle)
        .map(|start| (start, start + needle.len()))
        .filter(|(start, end)| haystack.is_char_boundary(*start) && haystack.is_char_boundary(*end))
}

fn row(item: &CatalogItem, draft: &ChecklistDraft, query: &str) -> ChecklistRow {
    let changed = draft.toggled.contains(&item.id);
    ChecklistRow {
        id: item.id.clone(),
        label: (!item.label.is_empty() && item.label != item.id).then(|| item.label.clone()),
        checked: item.saved != changed,
        changed,
        tag: tag(item),
        highlight: find_ascii_ci(&item.id, query),
        inputs: item.inputs.clone().filter(|_| item.saved),
        inputs_busy: false,
    }
}

/// Other rows matching the search, in the chosen order.
pub fn other_matches<'a>(items: &'a [CatalogItem], ui: &ChecklistUi) -> Vec<&'a CatalogItem> {
    let query = ui.query.trim().to_ascii_lowercase();
    let mut matches: Vec<&CatalogItem> = items
        .iter()
        .filter(|item| !item.saved)
        .filter(|item| query.is_empty() || item.id.to_ascii_lowercase().contains(&query))
        .collect();
    match ui.sort {
        ChecklistSort::Default => matches.sort_by_key(|item| !item.new),
        ChecklistSort::Asc => matches.sort_by(|a, b| a.id.cmp(&b.id)),
        ChecklistSort::Desc => matches.sort_by(|a, b| b.id.cmp(&a.id)),
    }
    matches
}

/// Ids "Check all shown" checks: every current Other match.
pub fn shown_ids(items: &[CatalogItem], ui: &ChecklistUi) -> Vec<String> {
    other_matches(items, ui)
        .into_iter()
        .map(|item| item.id.clone())
        .collect()
}

/// Inputs for [`project_checklist`] besides the catalog and draft.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistContext {
    pub row: String,
    pub can_discover: bool,
    pub can_add: bool,
    pub discovered_at: Option<i64>,
    pub now: i64,
    pub rediscovering: bool,
    pub status: FormStatus,
    pub discover_error: Option<String>,
}

pub fn project_checklist(
    items: &[CatalogItem],
    draft: &ChecklistDraft,
    ui: &ChecklistUi,
    context: ChecklistContext,
) -> ChecklistView {
    let mut enabled: Vec<ChecklistRow> = items
        .iter()
        .filter(|item| item.saved)
        .map(|item| row(item, draft, ""))
        .collect();
    enabled.sort_by(|a, b| a.id.cmp(&b.id));
    let mut staged = Vec::new();
    for id in &draft.manual {
        staged.push(ChecklistRow {
            id: id.clone(),
            checked: true,
            changed: true,
            tag: Some(ModelTag::Manual),
            ..Default::default()
        });
    }
    let matches = other_matches(items, ui);
    let query = ui.query.trim().to_ascii_lowercase();
    let other = if ui.open {
        matches
            .iter()
            .take(OTHER_RENDER_CAP)
            .map(|item| row(item, draft, &query))
            .collect()
    } else {
        Vec::new()
    };
    let listed = items.iter().filter(|item| item.listed).count();
    let discovery = if context.rediscovering {
        "Discovering models…".to_string()
    } else if let Some(at) = context.discovered_at {
        format!(
            "Discovered {listed} model{} · {}",
            if listed == 1 { "" } else { "s" },
            relative_time(context.now, at)
        )
    } else if context.can_discover {
        "Not discovered yet".into()
    } else {
        "Discovery unavailable; add models by ID".into()
    };
    let (add, remove) = draft.payload(items);
    ChecklistView {
        row: context.row,
        catalog_ids: items.iter().map(|item| item.id.clone()).collect(),
        can_discover: context.can_discover,
        can_add: context.can_add,
        discovery,
        note: ui.note.clone(),
        rediscovering: context.rediscovering,
        saving: false,
        enabled,
        staged,
        other_total: items.iter().filter(|item| !item.saved).count(),
        other_matches: matches.len(),
        other,
        open: ui.open,
        query: ui.query.clone(),
        sort: ui.sort,
        manual_input: ui.manual_input.clone(),
        added: add.len(),
        removed: remove.len(),
        status: context.status,
        discover_error: context.discover_error,
        inputs_error: None,
    }
}

/// "K new, M enabled no longer listed" after a rerun.
pub fn rerun_note(items: &[CatalogItem], changed: bool) -> String {
    let new = if changed {
        items.iter().filter(|item| item.new).count()
    } else {
        0
    };
    let gone = items
        .iter()
        .filter(|item| item.saved && item.retired)
        .count();
    let mut note = format!("{new} new");
    if gone > 0 {
        note.push_str(&format!(", {gone} enabled no longer listed"));
    }
    note
}

fn pending_label(added: usize, removed: usize) -> String {
    match (added, removed) {
        (0, 0) => String::new(),
        (a, 0) => format!("+{a}"),
        (0, r) => format!("−{r}"),
        (a, r) => format!("+{a} −{r}"),
    }
}

#[component]
fn ModelRow(
    row: ChecklistRow,
    provider: String,
    disabled: bool,
    #[props(default)] read_only: bool,
    #[props(default)] context: Option<ContextRow>,
    #[props(default)] expanded: bool,
    #[props(default)] on_toggle: Option<EventHandler<String>>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    let (before, hit, after) = match row.highlight {
        Some((start, end)) => (&row.id[..start], &row.id[start..end], &row.id[end..]),
        None => (row.id.as_str(), "", ""),
    };
    let model_name = rsx! {
        span { class: "provider-model-id",
            "{before}"
            if !hit.is_empty() { mark { "{hit}" } }
            "{after}"
            if let Some(label) = &row.label { small { "{label}" } }
        }
    };
    let id = row.id.clone();
    let provider_row = provider.clone();
    let panel_id = context
        .as_ref()
        .map(|context| format!("model-overrides-{}", context.key));
    rsx! {
        div { class: "provider-model-item", "data-expanded": expanded.to_string(),
            div { class: "provider-model-row", "data-changed": row.changed.to_string(),
                if let (Some(context), Some(on_toggle)) = (&context, on_toggle) {
                    button { r#type: "button", class: "provider-model-chevron", aria_label: "Overrides for {id}",
                        aria_expanded: expanded.to_string(), aria_controls: panel_id.as_deref().filter(|_| expanded),
                        onclick: { let key = context.key.clone(); move |_| on_toggle.call(key.clone()) } }
                } else {
                    span { class: "provider-model-chevron-space", aria_hidden: "true" }
                }
                if read_only {
                    {model_name}
                } else {
                    label { class: "provider-model-pick",
                        input { r#type: "checkbox", class: "provider-model-check", checked: row.checked, disabled,
                            onchange: move |event| on_intent.call(ProviderIntent::ModelChecked(provider.clone(), id.clone(), event.checked())) }
                        {model_name}
                    }
                }
                if row.tag.is_some() || row.inputs.is_some() || context.as_ref().is_some_and(|c| c.status.dirty || c.has_override || c.status.error.is_some()) {
                    div { class: "provider-model-badges",
                        if let Some(tag) = row.tag { span { class: tag.class(), "{tag.label()}" } }
                        if let Some(inputs) = row.inputs {
                            ModelInputSwitches { inputs, provider: provider_row, disabled: disabled || row.inputs_busy, on_intent }
                        }
                        if let Some(context) = &context {
                            if context.status.error.is_some() { span { class: "provider-tag provider-tag-retired", "Override error" } }
                            else if context.status.dirty { span { class: "provider-tag provider-tag-new", "Override draft" } }
                            else if context.has_override { span { class: "provider-tag", "Override set" } }
                        }
                    }
                }
            }
            if let (true, Some(row), Some(id)) = (expanded, context, panel_id) {
                OverrideEditor { row, id, on_intent }
            }
        }
    }
}

fn catalog_row(id: String, label: &str) -> ChecklistRow {
    ChecklistRow {
        label: (!label.is_empty() && label != id).then(|| label.to_string()),
        id,
        ..Default::default()
    }
}

fn rows_height(total: usize) -> String {
    format!("--model-row-space:{}px", (total.clamp(1, 8) * 44).max(184))
}

#[component]
pub(super) fn ModelCatalog(
    catalog: Vec<CatalogModel>,
    overrides: Vec<ContextRow>,
    open: Option<String>,
    on_toggle: EventHandler<String>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    let by_id: BTreeMap<_, _> = overrides.iter().map(|c| (c.model_id.as_str(), c)).collect();
    let listed: BTreeSet<_> = catalog.iter().map(|m| m.id.as_str()).collect();
    let extra: Vec<_> = overrides
        .iter()
        .filter(|c| !listed.contains(c.model_id.as_str()))
        .collect();
    let query = use_signal(String::new);
    let search = query.read().trim().to_lowercase();
    let total = catalog.len() + extra.len();
    let models: Vec<_> = catalog
        .iter()
        .filter(|m| model_matches(&search, &m.id, Some(&m.label)))
        .collect();
    let extra: Vec<_> = extra
        .into_iter()
        .filter(|c| model_matches(&search, &c.model_id, Some(&c.label)))
        .collect();
    rsx! {
        ModelFilter { label: "Search catalog models", query }
        for scroll in [&search] {
            div { key: "{scroll}", class: "provider-models-viewport", role: "region", tabindex: "0", aria_label: "Catalog models", style: rows_height(total),
                if models.is_empty() && extra.is_empty() { p { class: "provider-models-empty", "No models match." } }
                for model in &models {
                    ModelRow { key: "listed:{model.id}", row: catalog_row(model.id.clone(), &model.label),
                        provider: String::new(), disabled: false, read_only: true,
                        context: by_id.get(model.id.as_str()).map(|c| (*c).clone()),
                        expanded: by_id.get(model.id.as_str()).is_some_and(|c| open.as_deref() == Some(c.key.as_str())), on_toggle, on_intent }
                }
                for context in &extra {
                    ModelRow { key: "extra:{context.key}", row: catalog_row(context.model_id.clone(), &context.label),
                        provider: String::new(), disabled: false, read_only: true, context: (*context).clone(),
                        expanded: open.as_deref() == Some(context.key.as_str()), on_toggle, on_intent }
                }
            }
        }
    }
}

fn model_matches(query: &str, id: &str, label: Option<&str>) -> bool {
    query.is_empty()
        || id.to_lowercase().contains(query)
        || label.is_some_and(|label| label.to_lowercase().contains(query))
}

#[component]
fn ModelFilter(label: String, mut query: Signal<String>) -> Element {
    rsx! {
        input { class: "settings-input provider-models-filter", r#type: "search", value: query.read().clone(),
            placeholder: "Search models…", aria_label: label, autocomplete: "off", spellcheck: "false",
            oninput: move |event| query.set(event.value()) }
    }
}

/// Accessible name and tooltip for one switch: state, origin and the click.
pub fn switch_title(name: &str, switch: ModalitySwitch) -> String {
    let state = if switch.enabled { "on" } else { "off" };
    let click = match switch.forced {
        Some(_) => "Click for automatic.".to_string(),
        None => format!(
            "Click to force {}.",
            if switch.enabled { "off" } else { "on" }
        ),
    };
    format!("{name} input {state}, {}. {click}", switch.origin())
}

/// Text cue for a switch's state that does not rely on colour.
pub fn switch_mark(switch: ModalitySwitch) -> &'static str {
    match (switch.enabled, switch.forced.is_some()) {
        (true, false) => "✓",
        (false, false) => "✕",
        (true, true) => "✓*",
        (false, true) => "✕*",
    }
}

#[component]
fn ModelInputSwitches(
    inputs: ModelInputs,
    provider: String,
    disabled: bool,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    rsx! {
        span { class: "provider-model-inputs", role: "group", aria_label: "Native inputs",
            for (index, ((key, name), switch)) in MODALITIES.into_iter().zip(inputs.switches).enumerate() {
                if !switch.unsupported {
                    button { key: "{key}", r#type: "button", class: "provider-model-input",
                        "data-on": switch.enabled.to_string(), "data-forced": switch.forced.is_some().to_string(),
                        aria_pressed: switch.enabled.to_string(), aria_label: switch_title(name, switch),
                        title: switch_title(name, switch), disabled,
                        onclick: {
                            let provider = provider.clone();
                            let model = inputs.model.clone();
                            let next = inputs.toggled(index);
                            move |event: MouseEvent| {
                                // Inside the row's <label>: never toggle its checkbox.
                                event.prevent_default();
                                event.stop_propagation();
                                on_intent.call(ProviderIntent::ModelInputs(provider.clone(), model.clone(), next));
                            }
                        },
                        "{name} {switch_mark(switch)}"
                    }
                }
            }
        }
    }
}

/// Identity of the Other scroller: changes exactly when the query or sort does.
pub fn other_scroll_key(query: &str, sort: ChecklistSort) -> String {
    format!("{}|{}", sort.key(), query.trim())
}

#[component]
pub fn ModelChecklist(
    view: ChecklistView,
    #[props(default)] overrides: Vec<ContextRow>,
    #[props(default)] open: Option<String>,
    #[props(default)] on_toggle: Option<EventHandler<String>>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    let query = use_signal(String::new);
    let search = query.read().trim().to_lowercase();
    let by_id: BTreeMap<_, _> = overrides.iter().map(|c| (c.model_id.as_str(), c)).collect();
    let extra: Vec<_> = overrides
        .iter()
        .filter(|c| !view.catalog_ids.contains(&c.model_id))
        .collect();
    let total = view.enabled.len() + view.staged.len() + extra.len();
    let primary: Vec<_> = view
        .enabled
        .iter()
        .chain(&view.staged)
        .filter(|m| model_matches(&search, &m.id, m.label.as_deref()))
        .collect();
    let extra: Vec<_> = extra
        .into_iter()
        .filter(|c| model_matches(&search, &c.model_id, Some(&c.label)))
        .collect();
    let expanded = |model: &str| {
        by_id
            .get(model)
            .is_some_and(|c| open.as_deref() == Some(c.key.as_str()))
    };
    let context = |model: &str| by_id.get(model).map(|c| (*c).clone());
    let row_id = view.row.clone();
    let pending = view.status.pending;
    let dirty = view.added + view.removed > 0;
    let active = dirty || view.saving || view.status.error.is_some();
    let any_checked = view.enabled.iter().any(|row| row.checked);
    let shown = if view.query.trim().is_empty() {
        format!("{} models", view.other_total)
    } else {
        format!("{} of {} match", view.other_matches, view.other_total)
    };
    let capped = view.other_matches > view.other.len() && view.open;
    let other_open = view.open;
    rsx! {
        div { class: "provider-models", "data-provider-models": view.row.clone(),
            div { class: "provider-models-head",
                h4 { "Models" }
                if view.can_discover {
                    DiscoverButton { label: "Rediscover models", busy: view.rediscovering, disabled: pending,
                        onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::Rediscover(row.clone())) } }
                }
            }
            div { class: "provider-models-discovery", role: "status", aria_live: "polite",
                p { "{view.discovery}" }
                if let Some(error) = view.discover_error.clone() { p { class: "ui-error", "{error}" } }
                else if let Some(error) = view.inputs_error.clone() { p { class: "ui-error", "{error}" } }
                else if let Some(note) = view.note.clone() { p { "{note}" } }
                else { p { "Checked models appear in tier pickers and the new-chat menu." } }
            }
            div { class: "provider-models-group",
                div { class: "provider-models-ghead",
                    span { "Enabled · {view.enabled.len()}" }
                    button { r#type: "button", class: "provider-models-link", disabled: pending || !any_checked,
                        onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::UncheckAll(row.clone())) }, "Uncheck all" }
                }
                if view.enabled.is_empty() {
                    p { class: "provider-models-empty", "No models enabled yet. Open Other to pick some." }
                }
                if total > 0 {
                    ModelFilter { label: "Search enabled models", query }
                    for scroll in [&search] {
                        div { key: "{scroll}", class: "provider-models-viewport", role: "region", tabindex: "0", aria_label: "Enabled models", style: rows_height(total),
                            if primary.is_empty() && extra.is_empty() { p { class: "provider-models-empty", "No models match." } }
                            for model in &primary {
                                ModelRow { key: "model:{model.id}", row: (*model).clone(), provider: row_id.clone(), disabled: pending,
                                    context: context(&model.id), expanded: expanded(&model.id), on_toggle, on_intent }
                            }
                            for context in &extra {
                                ModelRow { key: "extra:{context.key}", row: catalog_row(context.model_id.clone(), &context.label),
                                    provider: row_id.clone(), disabled: pending, read_only: true, context: (*context).clone(),
                                    expanded: open.as_deref() == Some(context.key.as_str()), on_toggle, on_intent }
                            }
                        }
                    }
                }
            }
            details { class: "provider-models-other", open: other_open,
                summary { class: "provider-models-ghead", aria_expanded: other_open.to_string(),
                    onclick: { let row = row_id.clone(); move |event: MouseEvent| { event.prevent_default(); on_intent.call(ProviderIntent::OtherOpen(row.clone(), !other_open)) } },
                    span { span { class: "provider-models-chev", "›" } " Other · {view.other_total}" }
                }
                if other_open {
                    div { class: "provider-models-tools",
                        input { class: "settings-input", r#type: "search", value: view.query.clone(),
                            placeholder: "Search other models…", aria_label: "Search other models", autocomplete: "off", spellcheck: "false",
                            oninput: { let row = row_id.clone(); move |event: FormEvent| on_intent.call(ProviderIntent::OtherQuery(row.clone(), event.value())) } }
                        div { class: "provider-models-seg", role: "group", aria_label: "Sort other models",
                            for sort in ChecklistSort::ALL {
                                button { r#type: "button", aria_pressed: (view.sort == sort).to_string(),
                                    onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::OtherSort(row.clone(), sort.key().into())) },
                                    "{sort.label()}" }
                            }
                        }
                    }
                    div { class: "provider-models-meta",
                        span { "{shown}" if capped { " · showing first {view.other.len()}" } }
                        button { r#type: "button", class: "provider-models-link", "data-hidden": (view.other_matches == 0).to_string(),
                            disabled: pending || view.other_matches == 0,
                            onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::CheckAllShown(row.clone())) }, "Check all shown" }
                    }
                    // A new key remounts the scroller, so it starts at the top.
                    for scroll in [other_scroll_key(&view.query, view.sort)] {
                        div { key: "{scroll}", class: "provider-models-rows", role: "region", tabindex: "0", aria_label: "Other models", "data-scroll-key": "{scroll}",
                            if view.other.is_empty() { p { class: "provider-models-empty", "No models match." } }
                            for model in &view.other {
                                ModelRow { key: "{model.id}", row: model.clone(), provider: row_id.clone(), disabled: pending, context: context(&model.id), expanded: expanded(&model.id), on_toggle, on_intent }
                            }
                        }
                    }
                }
            }
            if view.can_add {
                div { class: "provider-models-add",
                    input { class: "settings-input", r#type: "text", value: view.manual_input.clone(), disabled: pending,
                        placeholder: "Add a model ID discovery doesn't list", aria_label: "Add a model ID discovery doesn't list",
                        autocomplete: "off", spellcheck: "false",
                        oninput: { let row = row_id.clone(); move |event: FormEvent| on_intent.call(ProviderIntent::ManualModel(row.clone(), event.value())) },
                        onkeydown: { let row = row_id.clone(); move |event: KeyboardEvent| if event.key() == Key::Enter { on_intent.call(ProviderIntent::AddManual(row.clone())) } } }
                    button { r#type: "button", class: "ui-button", disabled: pending || view.manual_input.trim().is_empty(),
                        onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::AddManual(row.clone())) }, "Add" }
                }
            }
            div { class: "provider-models-bar", "data-active": active.to_string(),
                if let Some(error) = view.status.error.clone() {
                    span { class: "provider-models-bar-text ui-error", role: "alert", title: "{error}", "{error}" }
                } else if view.saving {
                    span { class: "provider-models-bar-text", role: "status", "Saving…" }
                } else {
                    span { class: "provider-models-bar-text", role: "status",
                        if dirty { b { "{pending_label(view.added, view.removed)}" } " unsaved" } }
                }
                button { r#type: "button", class: "ui-button", disabled: pending || !active, tabindex: if active { "0" } else { "-1" },
                    onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::Discard(format!("models:{row}"))) }, "Revert" }
                button { r#type: "button", class: "ui-button ui-button-primary", disabled: pending || !dirty, tabindex: if active { "0" } else { "-1" },
                    onclick: { let row = row_id.clone(); move |_| on_intent.call(ProviderIntent::SaveModels(row.clone())) }, "Save models" }
            }
        }
    }
}

#[component]
fn DiscoverButton(
    label: String,
    #[props(default)] busy: bool,
    #[props(default)] disabled: bool,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! {
        button { r#type: "button", class: "ui-button provider-models-discover", disabled: disabled || busy,
            aria_busy: busy.to_string(), onclick, "{label}" }
    }
}

#[cfg(test)]
mod tests;
