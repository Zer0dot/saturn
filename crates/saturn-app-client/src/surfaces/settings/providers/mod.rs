use super::split::{ListInspector, ListRow};
use crate::ui::{ActionButton, ButtonTone};
use dioxus::prelude::*;
pub mod checklist;
pub mod ladder;
#[cfg(feature = "ui-gallery")]
pub mod preview;
pub use checklist::{ChecklistView, ModelChecklist};
pub use ladder::{LadderData, LadderModel, LadderRow, TierLadder};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormStatus {
    pub pending: bool,
    pub dirty: bool,
    pub error: Option<String>,
    pub note: Option<String>,
}

#[component]
pub fn FormFeedback(status: FormStatus) -> Element {
    rsx! {
        div { class: "provider-feedback", role: "status", aria_live: "polite",
            if status.pending { "Working…" }
            else if let Some(error) = status.error { span { class: "ui-error", "{error}" } }
            else if let Some(note) = status.note { "{note}" }
            else if status.dirty { "Unapplied changes" }
        }
    }
}

#[component]
pub fn Field(
    id: String,
    label: String,
    value: String,
    #[props(default)] secret: bool,
    #[props(default)] placeholder: String,
    #[props(default)] disabled: bool,
    oninput: EventHandler<String>,
) -> Element {
    rsx! { label { class: "provider-field", r#for: id.clone(), span { "{label}" }
        input { id, class: "settings-input", r#type: if secret { "password" } else { "text" },
            value, placeholder, disabled, autocomplete: "off", spellcheck: "false",
            oninput: move |event| oninput.call(event.value()),
        }
    } }
}

#[derive(Clone, Default, PartialEq)]
pub struct ProviderRow {
    pub id: String,
    pub label: String,
    pub configured: bool,
    pub key: String,
    pub model_count: usize,
    pub models: Vec<String>,
    pub can_discover: bool,
    /// Takes a key but serves no models (Jev scores tool approvals).
    pub key_only: bool,
    pub status: FormStatus,
    /// Present when the provider offers a checklist (keyed, discovery-capable).
    pub checklist: Option<ChecklistView>,
}
#[derive(Clone, Default, PartialEq)]
pub struct CustomProviderRow {
    pub id: String,
    pub label: String,
    pub url: String,
    pub protocol: String,
    pub configured: bool,
    pub key: String,
    pub model_count: usize,
    pub status: FormStatus,
    pub checklist: ChecklistView,
}
#[derive(Clone, Default, PartialEq)]
pub struct CustomProviderDraft {
    pub name: String,
    pub url: String,
    pub protocol: String,
    pub key: String,
    pub discovered: Vec<(String, bool)>,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct ContextRow {
    pub key: String,
    pub label: String,
    /// Provider list row id (see [`provider_rows`]) whose Models box edits it.
    pub provider: String,
    pub max_tokens: String,
    pub compact_threshold: String,
    pub retain_percent: String,
    pub max_output_tokens: String,
    pub defaults: String,
    pub has_override: bool,
    pub status: FormStatus,
}
/// A provider this surface cannot edit (managed elsewhere or unknown to this
/// client) that still serves models: listed only for their overrides.
#[derive(Clone, Default, PartialEq)]
pub struct ModelsOnlyRow {
    /// List row id, as [`ContextRow::provider`] names it.
    pub id: String,
    pub label: String,
    pub model_count: usize,
}
#[derive(Clone, Default, PartialEq)]
pub struct CodexView {
    pub available: bool,
    pub connected: bool,
    pub pending_login: bool,
    pub needs_relogin: bool,
    pub plan: Option<String>,
    pub models: usize,
    pub redirect: String,
    pub authorize_url: Option<String>,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct ClaudeView {
    pub available: bool,
    pub connected: bool,
    pub pending_login: bool,
    pub needs_relogin: bool,
    pub plan: Option<String>,
    pub models: usize,
    pub code: String,
    pub authorize_url: Option<String>,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct ModelsProvidersData {
    pub loaded: bool,
    pub error: Option<String>,
    pub query: String,
    pub chosen: String,
    pub builtins: Vec<ProviderRow>,
    pub catalog: Vec<(String, String)>,
    pub custom: Vec<CustomProviderRow>,
    pub new_custom: CustomProviderDraft,
    pub codex: CodexView,
    pub claude: ClaudeView,
    pub ladder: LadderData,
    pub contexts: Vec<ContextRow>,
    /// Read-only providers whose models keep their overrides reachable.
    pub models_only: Vec<ModelsOnlyRow>,
    /// Selected list row id (see [`provider_rows`]); empty/unknown → first.
    pub selected: String,
}
#[derive(Clone, PartialEq)]
pub enum ProviderIntent {
    Reload,
    Query(String),
    Choose(String),
    Key(String, String),
    SaveKey(String),
    RemoveKey(String),
    Discover(String),
    CustomField(String, String),
    TestCustom,
    SelectDiscovered(String, bool),
    CreateCustom,
    CustomKey(String, String),
    SaveCustomKey(String),
    RemoveCustom(String),
    ModelChecked(String, String, bool),
    /// Provider row, model genai name, the new per-modality overrides.
    ModelInputs(String, String, [Option<bool>; 3]),
    UncheckAll(String),
    CheckAllShown(String),
    OtherQuery(String, String),
    OtherSort(String, String),
    OtherOpen(String, bool),
    ManualModel(String, String),
    AddManual(String),
    SaveModels(String),
    Rediscover(String),
    ClaudeCode(String),
    ClaudeStart,
    ClaudeComplete,
    ClaudeRefresh,
    ClaudeLogout,
    CodexRedirect(String),
    CodexStart,
    CodexComplete,
    CodexRefresh,
    CodexLogout,
    SelectRow(String),
    LadderModel(String, String),
    LadderEffort(String, String),
    LadderDefault(String),
    ApplyLadder,
    Prefill,
    ContextField(String, usize, String),
    SaveContext(String),
    ResetContext(String),
    Discard(String),
}

fn mark(label: &str) -> String {
    label
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

/// One list row per visible provider surface, in display order.
pub fn provider_rows(data: &ModelsProvidersData) -> Vec<ListRow> {
    let mut rows: Vec<ListRow> = data
        .builtins
        .iter()
        .map(|row| ListRow {
            id: row.id.clone(),
            name: row.label.clone(),
            status: if row.configured && row.key_only {
                "Key set · tool approval scoring".into()
            } else if row.configured {
                format!("Key set · {} models", row.model_count)
            } else {
                "Needs key".into()
            },
            mark: mark(&row.label),
            checked: None,
        })
        .collect();
    rows.extend(data.custom.iter().map(|row| ListRow {
        id: format!("custom:{}", row.id),
        name: row.label.clone(),
        status: format!(
            "Custom · {} models{}",
            row.model_count,
            if row.configured { "" } else { " · keyless" }
        ),
        mark: mark(&row.label),
        checked: None,
    }));
    if data.chosen == "custom" {
        rows.push(ListRow {
            id: "custom-new".into(),
            name: "New custom provider".into(),
            status: "Draft · not saved".into(),
            mark: "+".into(),
            checked: None,
        });
    }
    let account = |connected: bool, expired: bool, models: usize| {
        if expired {
            "Sign-in expired".to_string()
        } else if connected {
            format!("Connected · {models} models")
        } else {
            "Not connected".into()
        }
    };
    let codex = &data.codex;
    if codex.available && (codex.connected || codex.pending_login || data.chosen == "codex") {
        rows.push(ListRow {
            id: "codex".into(),
            name: "ChatGPT subscription".into(),
            status: account(codex.connected, codex.needs_relogin, codex.models),
            mark: "C".into(),
            checked: None,
        });
    }
    let claude = &data.claude;
    if claude.available
        && (claude.connected
            || claude.needs_relogin
            || claude.pending_login
            || data.chosen == "claude")
    {
        rows.push(ListRow {
            id: "claude".into(),
            name: "Claude".into(),
            status: account(claude.connected, claude.needs_relogin, claude.models),
            mark: "C".into(),
            checked: None,
        });
    }
    for row in &data.models_only {
        if rows.iter().any(|listed| listed.id == row.id) {
            continue;
        }
        rows.push(ListRow {
            id: row.id.clone(),
            name: row.label.clone(),
            status: format!("Models only · {} models", row.model_count),
            mark: mark(&row.label),
            checked: None,
        });
    }
    rows
}

/// The context rows a provider's Models box offers, in catalog order.
pub fn row_overrides(contexts: &[ContextRow], row: &str) -> Vec<ContextRow> {
    contexts
        .iter()
        .filter(|context| context.provider == row)
        .cloned()
        .collect()
}

/// The user's choice in one provider's overrides menu: `(row, model key)`,
/// with `None` for an explicitly closed editor.
pub type OverridePick = (String, Option<String>);

/// The override editor a provider's Models box shows: the pick made for that
/// row, else the first override holding an unapplied draft or an error.
pub fn open_override(
    pick: Option<&OverridePick>,
    row: &str,
    overrides: &[ContextRow],
) -> Option<String> {
    match pick {
        Some((picked, key)) if picked == row => key
            .clone()
            .filter(|key| overrides.iter().any(|context| context.key == *key)),
        _ => overrides
            .iter()
            .find(|context| context.status.dirty || context.status.error.is_some())
            .map(|context| context.key.clone()),
    }
}

/// Menu label for one model's overrides, with its stored or draft state.
pub fn override_label(context: &ContextRow) -> String {
    let state = if context.status.dirty {
        " · unsaved"
    } else if context.has_override {
        " · override set"
    } else {
        ""
    };
    format!("{} › Overrides{state}", context.label)
}

#[component]
pub fn RefreshProviders(on_intent: EventHandler<ProviderIntent>) -> Element {
    rsx! {
        ActionButton { label: "Refresh providers", onclick: move |_| on_intent.call(ProviderIntent::Reload) }
    }
}

#[component]
pub fn ModelsProvidersView(
    data: ModelsProvidersData,
    on_intent: EventHandler<ProviderIntent>,
    /// The host shows [`RefreshProviders`] beside its category title.
    #[props(default)]
    external_refresh: bool,
) -> Element {
    let overrides_pick = use_signal(|| None::<OverridePick>);
    let rows = provider_rows(&data);
    let selected = rows
        .iter()
        .find(|row| row.id == data.selected)
        .or(rows.first())
        .map(|row| row.id.clone())
        .unwrap_or_default();
    let toolbar = rsx! {
        h3 { "Providers" }
        input { id: "provider-search", class: "settings-input", r#type: "search", value: data.query.clone(),
            placeholder: "Search providers & models…", aria_label: "Search providers and models", autocomplete: "off", spellcheck: "false",
            oninput: move |event| on_intent.call(ProviderIntent::Query(event.value())) }
        select { id: "provider-catalog", class: "settings-input provider-add", aria_label: "Add provider",
            onchange: move |event| on_intent.call(ProviderIntent::Choose(event.value())),
            option { value: "", selected: true, "+ Add provider" }
            for (id, label) in data.catalog.clone() { option { value: id, "{label}" } }
            option { value: "custom", "Custom compatible provider" }
            if data.claude.available { option { value: "claude", "Claude" } }
            if data.codex.available { option { value: "codex", "ChatGPT subscription (Codex)" } }
        }
    };
    let inspector = inspector(&data, &selected, overrides_pick, on_intent);
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        div { class: "providers-settings", "data-testid": "settings-providers",
            // Shown while loading and on error too, so a failed load can retry.
            if !external_refresh {
                div { class: "provider-toolbar", RefreshProviders { on_intent } }
            }
            if let Some(error) = data.error.clone() { p { class: "ui-error", role: "alert", "{error}" } }
            if !data.loaded {
                if data.error.is_none() { p { role: "status", "Loading providers and model settings…" } }
            }
            else {
                TierLadder { data: data.ladder.clone(), on_intent }
                ListInspector { id: "providers-split", label: "Providers", rows, selected: Some(selected.clone()),
                    on_select: move |id| on_intent.call(ProviderIntent::SelectRow(id)),
                    toolbar: Some(toolbar), inspector, empty: "No providers match this search".to_string() }
            }
        }
    }
}

/// The Models head menu that opens one model's overrides beside the list.
#[component]
fn OverridesMenu(
    overrides: Vec<ContextRow>,
    open: Option<String>,
    /// The closed choice reads as the list the box shows.
    closed_label: String,
    on_pick: EventHandler<Option<String>>,
) -> Element {
    rsx! {
        select { class: "settings-input provider-override-select", aria_label: "Models: open per-model overrides",
            value: open.clone().unwrap_or_default(),
            onchange: move |event: FormEvent| {
                let key = event.value();
                on_pick.call((!key.is_empty()).then_some(key));
            },
            option { value: "", selected: open.is_none(), "{closed_label}" }
            for context in overrides {
                option { key: "{context.key}", value: context.key.clone(), selected: open.as_deref() == Some(context.key.as_str()),
                    {override_label(&context)}
                }
            }
        }
    }
}

#[component]
fn OverrideEditor(
    row: ContextRow,
    on_close: EventHandler<()>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    rsx! {
        div { class: "provider-overrides", role: "group", aria_label: "Overrides for {row.label}", "data-context": row.key.clone(),
            div { class: "provider-overrides-head",
                span { class: "provider-crumb", "Models › " b { "{row.label}" } " › Overrides" }
                button { r#type: "button", class: "ui-icon-button", aria_label: "Close overrides, back to models",
                    onclick: move |_| on_close.call(()), "×" }
            }
            p { class: "settings-help", "{row.key} · {row.defaults}" }
            for (index, label, value) in [(0usize, "Context token limit", row.max_tokens.clone()), (1, "Compact threshold tokens", row.compact_threshold.clone()), (2, "Retained history %", row.retain_percent.clone()), (3, "Max output tokens", row.max_output_tokens.clone())] {
                Field { id: format!("context-{}-{index}", row.key), label, value, disabled: row.status.pending,
                    oninput: { let key = row.key.clone(); move |value| on_intent.call(ProviderIntent::ContextField(key.clone(), index, value)) } }
            }
            p { class: "settings-help", "Blank fields inherit discovered/global values. Reset removes only this model's overrides, not history." }
            div { class: "provider-overrides-foot",
                ActionButton { label: "Reset overrides", disabled: !row.has_override, busy: row.status.pending,
                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::ResetContext(key.clone())) } }
                span { class: "provider-spacer" }
                ActionButton { label: "Discard context draft", disabled: row.status.pending || !row.status.dirty,
                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::Discard(format!("context:{key}"))) } }
                ActionButton { label: "Apply context overrides", tone: ButtonTone::Primary, busy: row.status.pending, disabled: !row.status.dirty,
                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::SaveContext(key.clone())) } }
            }
            FormFeedback { status: row.status.clone() }
        }
    }
}

/// One provider's Models box: its checklist or catalog, with the overrides
/// menu in the head and the open override editor beside it.
#[component]
fn ProviderModels(
    row: String,
    overrides: Vec<ContextRow>,
    pick: Signal<Option<OverridePick>>,
    #[props(default)] checklist: Option<ChecklistView>,
    /// Catalog entries listed when the provider has no checklist.
    #[props(default)]
    catalog: Vec<String>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    if checklist.is_none() && catalog.is_empty() && overrides.is_empty() {
        return rsx! {};
    }
    let mut pick = pick;
    let open = open_override(pick.read().as_ref(), &row, &overrides);
    let editor = open
        .as_ref()
        .and_then(|key| overrides.iter().find(|context| context.key == *key))
        .cloned();
    let menu_row = row.clone();
    let menu = (!overrides.is_empty()).then(|| {
        rsx! {
            OverridesMenu { overrides: overrides.clone(), open: open.clone(),
                closed_label: if checklist.is_some() { "Models: checklist only" } else { "Models: overrides closed" },
                on_pick: move |key| pick.set(Some((menu_row.clone(), key))) }
        }
    });
    let close_row = row.clone();
    let override_open = editor.is_some().to_string();
    rsx! {
        div { class: "provider-mods", "data-override-open": override_open,
            if let Some(view) = checklist {
                ModelChecklist { view, head_actions: menu.clone(), on_intent }
            } else {
                div { class: "provider-models", "data-provider-models": row.clone(),
                    div { class: "provider-models-head",
                        h4 { "Models" }
                        {menu}
                    }
                    if !catalog.is_empty() {
                        details { summary { "View catalog models" }
                            ul { class: "provider-model-list", for model in catalog { li { "{model}" } } }
                        }
                    }
                }
            }
            if let Some(context) = editor {
                OverrideEditor { row: context, on_intent,
                    on_close: move |_| pick.set(Some((close_row.clone(), None))) }
            }
        }
    }
}

fn inspector(
    data: &ModelsProvidersData,
    selected: &str,
    pick: Signal<Option<OverridePick>>,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    let overrides = row_overrides(&data.contexts, selected);
    if let Some(row) = data.builtins.iter().find(|row| row.id == selected).cloned() {
        return rsx! {
            section { class: "provider-card", key: "{row.id}", "data-provider": row.id.clone(),
                div { class: "provider-card-head",
                    h3 { "{row.label}" }
                    span { class: "settings-badge", "data-state": if row.configured { "ok" } else { "none" },
                        if row.configured { "Key configured · not connection-tested" } else { "No key configured" } }
                    if !row.key_only { span { class: "settings-badge", "{row.model_count} catalog models" } }
                }
                if row.key_only {
                    p { class: "settings-help", "Scores auto-mode tool calls (Settings → Tool approval); serves no models." }
                }
                div { class: "provider-keyrow",
                    Field { id: format!("provider-key-{}", row.id), label: "New API key", value: row.key.clone(), secret: true,
                        disabled: row.status.pending, oninput: { let id = row.id.clone(); move |value| on_intent.call(ProviderIntent::Key(id.clone(), value)) } }
                    ActionButton { label: "Apply key", tone: ButtonTone::Primary, disabled: row.key.trim().is_empty(), busy: row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::SaveKey(id.clone())) } }
                    ActionButton { label: "Discard key draft", disabled: !row.status.dirty || row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::Discard(format!("provider:{id}"))) } }
                    if row.configured {
                        span { class: "provider-spacer" }
                        if row.can_discover && row.checklist.is_none() { ActionButton { label: "Refresh models", disabled: row.status.pending,
                            onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::Discover(id.clone())) } } }
                        ActionButton { label: "Remove stored key…", tone: ButtonTone::Danger, disabled: row.status.pending,
                            onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::RemoveKey(id.clone())) } }
                    }
                }
                p { class: "settings-help", "Keys are write-only. Saved means configured, not verified. Provider changes apply to later model requests." }
                FormFeedback { status: row.status.clone() }
                if !row.key_only {
                    ProviderModels { row: row.id.clone(), overrides, pick, checklist: row.checklist.clone(), catalog: row.models.clone(), on_intent }
                }
            }
        };
    }
    if let Some(row) = selected
        .strip_prefix("custom:")
        .and_then(|id| data.custom.iter().find(|row| row.id == id))
        .cloned()
    {
        return rsx! {
            section { class: "provider-card", key: "{row.id}", "data-custom-provider": row.id.clone(),
                div { class: "provider-card-head",
                    h3 { "{row.label}" }
                    span { class: "settings-badge", "data-state": if row.configured { "ok" } else { "none" },
                        if row.configured { "Key configured" } else { "Keyless" } }
                    span { class: "settings-badge", "Custom" }
                }
                dl { class: "provider-facts",
                    dt { "Endpoint" } dd { code { "{row.url}" } }
                    dt { "Protocol" } dd { "{row.protocol}" }
                }
                div { class: "provider-keyrow",
                    label { class: "provider-field", r#for: format!("custom-key-{}", row.id), span { "Replace API key" }
                        input { id: format!("custom-key-{}", row.id), class: "settings-input", r#type: "password", value: row.key.clone(),
                            autocomplete: "off", spellcheck: "false", disabled: row.status.pending,
                            oninput: { let id = row.id.clone(); move |event: FormEvent| on_intent.call(ProviderIntent::CustomKey(id.clone(), event.value())) } }
                    }
                    ActionButton { label: "Apply", tone: ButtonTone::Primary, aria_label: "Apply replacement key".to_string(), busy: row.status.pending, disabled: row.key.trim().is_empty(),
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::SaveCustomKey(id.clone())) } }
                    span { class: "provider-spacer" }
                    ActionButton { label: "Remove provider…", tone: ButtonTone::Danger, disabled: row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::RemoveCustom(id.clone())) } }
                }
                FormFeedback { status: row.status.clone() }
                ProviderModels { row: format!("custom:{}", row.id), overrides, pick, checklist: row.checklist.clone(), on_intent }
            }
        };
    }
    match selected {
        "custom-new" => {
            let draft = data.new_custom.clone();
            rsx! {
                section { class: "provider-card", h3 { "Add custom provider" }
                    p { class: "settings-help", "Only public HTTPS endpoints are accepted here; private-host grants do not widen provider access. Saving does not test connectivity. Check connection requests the endpoint's model list; no inference is generated." }
                    for (id, label, value, secret) in [
                        ("name", "Display name", draft.name.clone(), false),
                        ("url", "Base URL", draft.url.clone(), false),
                        ("key", "API key (optional for keyless endpoints)", draft.key.clone(), true),
                    ] {
                        Field { id: format!("new-custom-{id}"), label, value, secret, disabled: draft.status.pending,
                            oninput: move |value| on_intent.call(ProviderIntent::CustomField(id.into(), value)) }
                    }
                    label { class: "provider-field", "Protocol"
                        select { class: "settings-input", value: draft.protocol.clone(), disabled: draft.status.pending,
                            onchange: move |event| on_intent.call(ProviderIntent::CustomField("protocol".into(), event.value())),
                            for (value, label) in [("openai", "OpenAI Chat Completions"), ("openai_resp", "OpenAI Responses"), ("anthropic", "Anthropic"), ("gemini", "Gemini")] {
                                option { value, selected: draft.protocol == value, "{label}" }
                            }
                        }
                    }
                    div { class: "ui-actions",
                        ActionButton { label: "Check connection / discover models", busy: draft.status.pending,
                            onclick: move |_| on_intent.call(ProviderIntent::TestCustom) }
                        ActionButton { label: "Save custom provider", busy: draft.status.pending,
                            disabled: draft.name.trim().is_empty() || draft.url.trim().is_empty(),
                            onclick: move |_| on_intent.call(ProviderIntent::CreateCustom) }
                        ActionButton { label: "Discard custom provider draft", disabled: draft.status.pending,
                            onclick: move |_| on_intent.call(ProviderIntent::Discard("custom:new".into())) }
                    }
                    for (model, selected) in draft.discovered.clone() {
                        label { class: "provider-discovered", input { r#type: "checkbox", checked: selected, disabled: draft.status.pending,
                            onchange: { let model = model.clone(); move |event| on_intent.call(ProviderIntent::SelectDiscovered(model.clone(), event.checked())) } }
                            "{model}"
                        }
                    }
                    FormFeedback { status: draft.status.clone() }
                }
            }
        }
        "codex" => {
            let codex = data.codex.clone();
            rsx! {
                section { class: "provider-card", h3 { "ChatGPT subscription / Codex" }
                    p { if codex.needs_relogin { "Sign-in expired; reconnect required." }
                        else if codex.connected { "Connected · {codex.models} models" }
                        else { "Not connected" } }
                    if let Some(plan) = codex.plan { p { "Plan: {plan}" } }
                    div { class: "ui-actions",
                        ActionButton { label: "Start / reconnect sign-in", busy: codex.status.pending,
                            onclick: move |_| on_intent.call(ProviderIntent::CodexStart) }
                        if codex.connected {
                            ActionButton { label: "Refresh Codex models", disabled: codex.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::CodexRefresh) }
                            ActionButton { label: "Disconnect ChatGPT…", tone: ButtonTone::Danger, disabled: codex.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::CodexLogout) }
                        }
                    }
                    if let Some(url) = codex.authorize_url {
                        a { class: "ui-button", href: url, target: "_blank", rel: "noopener noreferrer", "Continue sign-in at provider" }
                        p { class: "settings-help", "Opening consent is not a completed sign-in. Return here and refresh status." }
                    }
                    if codex.pending_login {
                        Field { id: "codex-redirect", label: "Complete redirect address", value: codex.redirect.clone(), secret: true,
                            disabled: codex.status.pending, oninput: move |value| on_intent.call(ProviderIntent::CodexRedirect(value)) }
                        ActionButton { label: "Complete sign-in", busy: codex.status.pending, disabled: codex.redirect.trim().is_empty(),
                            onclick: move |_| on_intent.call(ProviderIntent::CodexComplete) }
                    }
                    FormFeedback { status: codex.status.clone() }
                    ProviderModels { row: "codex", overrides, pick, on_intent }
                }
            }
        }
        "claude" => {
            let claude = data.claude.clone();
            rsx! {
                section { class: "provider-card", h3 { "Claude" }
                    p { if claude.needs_relogin { "Sign-in expired; reconnect required." }
                        else if claude.connected { "Connected · {claude.models} models" }
                        else { "Not connected" } }
                    if let Some(plan) = claude.plan { p { "Plan: {plan}" } }
                    div { class: "ui-actions",
                        ActionButton { label: "Connect / reconnect Claude", busy: claude.status.pending,
                            onclick: move |_| on_intent.call(ProviderIntent::ClaudeStart) }
                        if claude.connected {
                            ActionButton { label: "Refresh Claude models", disabled: claude.status.pending || claude.needs_relogin,
                                onclick: move |_| on_intent.call(ProviderIntent::ClaudeRefresh) }
                            ActionButton { label: "Disconnect Claude…", tone: ButtonTone::Danger, disabled: claude.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::ClaudeLogout) }
                        }
                    }
                    if let Some(url) = claude.authorize_url {
                        a { class: "ui-button", href: url, target: "_blank", rel: "noopener noreferrer", "Open Claude authorization" }
                    }
                    if claude.pending_login {
                        p { class: "settings-help", "Copy the displayed code#state after authorization; do not paste a callback URL." }
                        Field { id: "claude-code", label: "Authorization code#state", value: claude.code.clone(), secret: true,
                            disabled: claude.status.pending, oninput: move |value| on_intent.call(ProviderIntent::ClaudeCode(value)) }
                        ActionButton { label: "Complete Claude login", busy: claude.status.pending, disabled: claude.code.trim().is_empty(),
                            onclick: move |_| on_intent.call(ProviderIntent::ClaudeComplete) }
                    }
                    FormFeedback { status: claude.status.clone() }
                    ProviderModels { row: "claude", overrides, pick, on_intent }
                }
            }
        }
        _ => match data
            .models_only
            .iter()
            .find(|row| row.id == selected)
            .cloned()
        {
            Some(row) => rsx! {
                section { class: "provider-card", key: "{row.id}", "data-models-only": row.id.clone(),
                    div { class: "provider-card-head",
                        h3 { "{row.label}" }
                        span { class: "settings-badge", "Read only" }
                        span { class: "settings-badge", "{row.model_count} models" }
                    }
                    p { class: "settings-help", "This provider's sign-in, key and model list are managed elsewhere. Only per-model overrides are edited here." }
                    ProviderModels { row: row.id.clone(), overrides, pick, on_intent }
                }
            },
            None => rsx! { p { class: "settings-help", "Choose a provider." } },
        },
    }
}

#[cfg(test)]
mod tests;
