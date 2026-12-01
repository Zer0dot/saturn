use super::split::{ListInspector, ListRow};
use crate::ui::{ActionButton, ButtonTone};
use dioxus::prelude::*;
pub mod ladder;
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
}
#[derive(Clone, Default, PartialEq)]
pub struct CustomModelRow {
    pub id: String,
    pub model: String,
    pub label: String,
    pub status: FormStatus,
}
#[derive(Clone, Default, PartialEq)]
pub struct CustomProviderRow {
    pub id: String,
    pub label: String,
    pub url: String,
    pub protocol: String,
    pub configured: bool,
    pub key: String,
    pub model_id: String,
    pub model_label: String,
    pub models: Vec<CustomModelRow>,
    pub status: FormStatus,
    pub model_status: FormStatus,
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
    pub max_tokens: String,
    pub compact_threshold: String,
    pub retain_percent: String,
    pub defaults: String,
    pub has_override: bool,
    pub status: FormStatus,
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
    ModelField(String, bool, String),
    AddModel(String),
    RemoveModel(String),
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
            row.models.len(),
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
    let overrides = data.contexts.iter().filter(|row| row.has_override).count();
    rows.push(ListRow {
        id: "contexts".into(),
        name: "Model context overrides".into(),
        status: match overrides {
            0 => "No overrides".into(),
            1 => "1 override".into(),
            n => format!("{n} overrides"),
        },
        mark: "⋯".into(),
        checked: None,
    });
    rows
}

#[component]
pub fn ModelsProvidersView(
    data: ModelsProvidersData,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    let rows = provider_rows(&data);
    let selected = rows
        .iter()
        .find(|row| row.id == data.selected)
        .or(rows.first())
        .map(|row| row.id.clone())
        .unwrap_or_default();
    let toolbar = rsx! {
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
    let inspector = inspector(&data, &selected, on_intent);
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        div { class: "providers-settings", "data-testid": "settings-providers",
            div { class: "provider-heading", h2 { "Models & providers" }
                ActionButton { label: "Refresh providers", onclick: move |_| on_intent.call(ProviderIntent::Reload) }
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

fn inspector(
    data: &ModelsProvidersData,
    selected: &str,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    if let Some(row) = data.builtins.iter().find(|row| row.id == selected).cloned() {
        return rsx! {
            section { class: "provider-card", key: "{row.id}", "data-provider": row.id.clone(),
                h3 { "{row.label}" }
                p { class: "settings-help", if row.configured { "Key configured · not connection-tested" } else { "No key configured" }
                    if !row.key_only { " · {row.model_count} catalog models" } }
                if row.key_only {
                    p { class: "settings-help", "Scores auto-mode tool calls (Settings → Tool approval); serves no models." }
                }
                p { class: "settings-help", "Keys are write-only. Saved means configured, not verified. Provider changes apply to later model requests." }
                Field { id: format!("provider-key-{}", row.id), label: "New API key", value: row.key.clone(), secret: true,
                    disabled: row.status.pending, oninput: { let id = row.id.clone(); move |value| on_intent.call(ProviderIntent::Key(id.clone(), value)) } }
                div { class: "ui-actions",
                    ActionButton { label: "Apply key", disabled: row.key.trim().is_empty(), busy: row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::SaveKey(id.clone())) } }
                    ActionButton { label: "Discard key draft", disabled: !row.status.dirty || row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::Discard(format!("provider:{id}"))) } }
                    if row.configured {
                        if row.can_discover { ActionButton { label: "Refresh models", disabled: row.status.pending,
                            onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::Discover(id.clone())) } } }
                        ActionButton { label: "Remove stored key…", tone: ButtonTone::Danger, disabled: row.status.pending,
                            onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::RemoveKey(id.clone())) } }
                    }
                }
                if !row.key_only {
                    details { summary { "View catalog models" }
                        ul { class: "provider-model-list", for model in row.models { li { "{model}" } } }
                    }
                }
                FormFeedback { status: row.status.clone() }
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
                h3 { "{row.label}" }
                p { class: "settings-help", "{row.url} · {row.protocol} · " if row.configured { "Key configured" } else { "Keyless" } }
                Field { id: format!("custom-key-{}", row.id), label: "Replacement API key", value: row.key.clone(), secret: true,
                    disabled: row.status.pending, oninput: { let id = row.id.clone(); move |value| on_intent.call(ProviderIntent::CustomKey(id.clone(), value)) } }
                div { class: "ui-actions",
                    ActionButton { label: "Apply replacement key", busy: row.status.pending, disabled: row.key.trim().is_empty(),
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::SaveCustomKey(id.clone())) } }
                    ActionButton { label: "Remove provider…", tone: ButtonTone::Danger, disabled: row.status.pending,
                        onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::RemoveCustom(id.clone())) } }
                }
                FormFeedback { status: row.status.clone() }
                ul { class: "provider-model-list", for model in row.models {
                    li { key: "{model.id}", span { "{model.label} · {model.model}" }
                        ActionButton { label: "Remove model…", tone: ButtonTone::Danger, busy: model.status.pending,
                            onclick: { let id = model.id.clone(); move |_| on_intent.call(ProviderIntent::RemoveModel(id.clone())) } }
                        FormFeedback { status: model.status.clone() }
                    }
                } }
                Field { id: format!("custom-model-{}", row.id), label: "Model ID", value: row.model_id.clone(), disabled: row.model_status.pending,
                    oninput: { let id = row.id.clone(); move |value| on_intent.call(ProviderIntent::ModelField(id.clone(), false, value)) } }
                Field { id: format!("custom-label-{}", row.id), label: "Display label (optional)", value: row.model_label, disabled: row.model_status.pending,
                    oninput: { let id = row.id.clone(); move |value| on_intent.call(ProviderIntent::ModelField(id.clone(), true, value)) } }
                ActionButton { label: "Add model", disabled: row.model_id.trim().is_empty(), busy: row.model_status.pending,
                    onclick: { let id = row.id.clone(); move |_| on_intent.call(ProviderIntent::AddModel(id.clone())) } }
                FormFeedback { status: row.model_status.clone() }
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
                }
            }
        }
        "contexts" => {
            let contexts = data.contexts.clone();
            rsx! {
                section { class: "provider-card", h3 { "Model context overrides" }
                    p { class: "settings-help", "Blank fields inherit discovered/global values. Reset removes only this model's overrides, not history." }
                    if contexts.is_empty() { p { class: "settings-help", "No dispatchable models match." } }
                    for row in contexts {
                        details { class: "provider-context", key: "{row.key}", summary { "{row.label}" }
                            p { class: "settings-help", "{row.key} · {row.defaults}" }
                            for (index, label, value) in [(0usize, "Context token limit", row.max_tokens.clone()), (1, "Compact threshold tokens", row.compact_threshold.clone()), (2, "Retained history %", row.retain_percent.clone())] {
                                Field { id: format!("context-{}-{index}", row.key), label, value, disabled: row.status.pending,
                                    oninput: { let key = row.key.clone(); move |value| on_intent.call(ProviderIntent::ContextField(key.clone(), index, value)) } }
                            }
                            div { class: "ui-actions",
                                ActionButton { label: "Apply context overrides", busy: row.status.pending, disabled: !row.status.dirty,
                                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::SaveContext(key.clone())) } }
                                ActionButton { label: "Discard context draft", disabled: row.status.pending || !row.status.dirty,
                                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::Discard(format!("context:{key}"))) } }
                                ActionButton { label: "Reset overrides", disabled: !row.has_override, busy: row.status.pending,
                                    onclick: { let key = row.key.clone(); move |_| on_intent.call(ProviderIntent::ResetContext(key.clone())) } }
                            }
                            FormFeedback { status: row.status.clone() }
                        }
                    }
                }
            }
        }
        _ => rsx! { p { class: "settings-help", "Choose a provider." } },
    }
}

#[cfg(test)]
mod tests;
