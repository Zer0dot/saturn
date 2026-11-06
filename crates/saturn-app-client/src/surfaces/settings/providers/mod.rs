use crate::ui::{ActionButton, ButtonTone};
use dioxus::prelude::*;

#[derive(Clone, Default, PartialEq)]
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
pub struct ModelChoice {
    pub id: String,
    pub label: String,
    pub available: bool,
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
pub struct TierRow {
    pub name: String,
    pub model: String,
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
    pub models: Vec<ModelChoice>,
    pub tiers: Vec<TierRow>,
    pub default_tier: String,
    pub default_effort: String,
    pub default_status: FormStatus,
    pub effort_status: FormStatus,
    pub prefill_status: FormStatus,
    pub contexts: Vec<ContextRow>,
    pub can_prefill: bool,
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
    Tier(String, String),
    ResetTier(String),
    Prefill,
    DefaultTier(String),
    Effort(String),
    ContextField(String, usize, String),
    SaveContext(String),
    ResetContext(String),
    Discard(String),
}

#[component]
pub fn ModelsProvidersView(
    data: ModelsProvidersData,
    on_intent: EventHandler<ProviderIntent>,
) -> Element {
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        div { class: "providers-settings", "data-testid": "settings-providers",
            div { class: "provider-heading", h2 { "Models & providers" }
                ActionButton { label: "Refresh providers", onclick: move |_| on_intent.call(ProviderIntent::Reload) }
            }
            p { class: "settings-help", "Keys are write-only. Saved means configured, not verified. Provider changes apply to later model requests." }
            if let Some(error) = data.error.clone() { p { class: "ui-error", role: "alert", "{error}" } }
            if !data.loaded {
                if data.error.is_none() { p { role: "status", "Loading providers and model settings…" } }
            }
            else {
                Field { id: "provider-search", label: "Search providers and models", value: data.query,
                    oninput: move |value| on_intent.call(ProviderIntent::Query(value)) }
                div { class: "provider-catalog",
                    label { r#for: "provider-catalog", "Add provider" }
                    select { id: "provider-catalog", class: "settings-input", value: data.chosen,
                        onchange: move |event| on_intent.call(ProviderIntent::Choose(event.value())),
                        option { value: "", "Choose a provider…" }
                        for (id, label) in data.catalog { option { value: id, "{label}" } }
                        option { value: "custom", "Custom compatible provider" }
                        if data.claude.available { option { value: "claude", "Claude" } }
                        if data.codex.available { option { value: "codex", "ChatGPT subscription (Codex)" } }
                    }
                }
                h3 { "Provider connections" }
                for row in data.builtins {
                    section { class: "provider-card", key: "{row.id}", "data-provider": row.id.clone(),
                        h4 { "{row.label}" }
                        p { class: "settings-help", if row.configured { "Key configured · not connection-tested" } else { "No key configured" }
                            " · {row.model_count} catalog models" }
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
                        details { summary { "View catalog models" }
                            ul { class: "provider-model-list", for model in row.models { li { "{model}" } } }
                        }
                        FormFeedback { status: row.status.clone() }
                    }
                }
                for row in data.custom {
                    section { class: "provider-card", key: "{row.id}", "data-custom-provider": row.id.clone(),
                        h4 { "{row.label}" }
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
                }
                if data.chosen == "custom" {
                    section { class: "provider-card", h3 { "Add custom provider" }
                        p { class: "settings-help", "Only public HTTPS endpoints are accepted here; private-host grants do not widen provider access. Saving does not test connectivity. Check connection requests the endpoint's model list; no inference is generated." }
                        for (id, label, value, secret) in [
                            ("name", "Display name", data.new_custom.name.clone(), false),
                            ("url", "Base URL", data.new_custom.url.clone(), false),
                            ("key", "API key (optional for keyless endpoints)", data.new_custom.key.clone(), true),
                        ] {
                            Field { id: format!("new-custom-{id}"), label, value, secret, disabled: data.new_custom.status.pending,
                                oninput: move |value| on_intent.call(ProviderIntent::CustomField(id.into(), value)) }
                        }
                        label { class: "provider-field", "Protocol"
                            select { class: "settings-input", value: data.new_custom.protocol, disabled: data.new_custom.status.pending,
                                onchange: move |event| on_intent.call(ProviderIntent::CustomField("protocol".into(), event.value())),
                                option { value: "openai", "OpenAI Chat Completions" }
                                option { value: "openai_resp", "OpenAI Responses" }
                                option { value: "anthropic", "Anthropic" }
                                option { value: "gemini", "Gemini" }
                            }
                        }
                        div { class: "ui-actions",
                            ActionButton { label: "Check connection / discover models", busy: data.new_custom.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::TestCustom) }
                            ActionButton { label: "Save custom provider", busy: data.new_custom.status.pending,
                                disabled: data.new_custom.name.trim().is_empty() || data.new_custom.url.trim().is_empty(),
                                onclick: move |_| on_intent.call(ProviderIntent::CreateCustom) }
                            ActionButton { label: "Discard custom provider draft", disabled: data.new_custom.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::Discard("custom:new".into())) }
                        }
                        for (model, selected) in data.new_custom.discovered {
                            label { class: "provider-discovered", input { r#type: "checkbox", checked: selected, disabled: data.new_custom.status.pending,
                                onchange: { let model = model.clone(); move |event| on_intent.call(ProviderIntent::SelectDiscovered(model.clone(), event.checked())) } }
                                "{model}"
                            }
                        }
                        FormFeedback { status: data.new_custom.status.clone() }
                    }
                }
                if data.codex.available && (data.codex.connected || data.codex.pending_login || data.chosen == "codex") {
                    section { class: "provider-card", h3 { "ChatGPT subscription / Codex" }
                        p { if data.codex.needs_relogin { "Sign-in expired; reconnect required." }
                            else if data.codex.connected { "Connected · {data.codex.models} models" }
                            else { "Not connected" } }
                        if let Some(plan) = data.codex.plan { p { "Plan: {plan}" } }
                        div { class: "ui-actions",
                            ActionButton { label: "Start / reconnect sign-in", busy: data.codex.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::CodexStart) }
                            if data.codex.connected {
                                ActionButton { label: "Refresh Codex models", disabled: data.codex.status.pending,
                                    onclick: move |_| on_intent.call(ProviderIntent::CodexRefresh) }
                                ActionButton { label: "Disconnect ChatGPT…", tone: ButtonTone::Danger, disabled: data.codex.status.pending,
                                    onclick: move |_| on_intent.call(ProviderIntent::CodexLogout) }
                            }
                        }
                        if let Some(url) = data.codex.authorize_url {
                            a { class: "ui-button", href: url, target: "_blank", rel: "noopener noreferrer", "Continue sign-in at provider" }
                            p { class: "settings-help", "Opening consent is not a completed sign-in. Return here and refresh status." }
                        }
                        if data.codex.pending_login {
                            Field { id: "codex-redirect", label: "Complete redirect address", value: data.codex.redirect.clone(), secret: true,
                                disabled: data.codex.status.pending, oninput: move |value| on_intent.call(ProviderIntent::CodexRedirect(value)) }
                            ActionButton { label: "Complete sign-in", busy: data.codex.status.pending, disabled: data.codex.redirect.trim().is_empty(),
                                onclick: move |_| on_intent.call(ProviderIntent::CodexComplete) }
                        }
                        FormFeedback { status: data.codex.status.clone() }
                    }
                }
                if data.claude.available && (data.claude.connected || data.claude.needs_relogin || data.claude.pending_login || data.chosen == "claude") {
                    section { class: "provider-card", h3 { "Claude" }
                        p { if data.claude.needs_relogin { "Sign-in expired; reconnect required." }
                            else if data.claude.connected { "Connected · {data.claude.models} models" }
                            else { "Not connected" } }
                        if let Some(plan) = data.claude.plan { p { "Plan: {plan}" } }
                        div { class: "ui-actions",
                            ActionButton { label: "Connect / reconnect Claude", busy: data.claude.status.pending,
                                onclick: move |_| on_intent.call(ProviderIntent::ClaudeStart) }
                            if data.claude.connected {
                                ActionButton { label: "Refresh Claude models", disabled: data.claude.status.pending || data.claude.needs_relogin,
                                    onclick: move |_| on_intent.call(ProviderIntent::ClaudeRefresh) }
                                ActionButton { label: "Disconnect Claude…", tone: ButtonTone::Danger, disabled: data.claude.status.pending,
                                    onclick: move |_| on_intent.call(ProviderIntent::ClaudeLogout) }
                            }
                        }
                        if let Some(url) = data.claude.authorize_url {
                            a { class: "ui-button", href: url, target: "_blank", rel: "noopener noreferrer", "Open Claude authorization" }
                        }
                        if data.claude.pending_login {
                            p { class: "settings-help", "Copy the displayed code#state after authorization; do not paste a callback URL." }
                            Field { id: "claude-code", label: "Authorization code#state", value: data.claude.code.clone(), secret: true,
                                disabled: data.claude.status.pending, oninput: move |value| on_intent.call(ProviderIntent::ClaudeCode(value)) }
                            ActionButton { label: "Complete Claude login", busy: data.claude.status.pending, disabled: data.claude.code.trim().is_empty(),
                                onclick: move |_| on_intent.call(ProviderIntent::ClaudeComplete) }
                        }
                        FormFeedback { status: data.claude.status.clone() }
                    }
                }
                section { class: "provider-card", h3 { "Model tiers" }
                    p { class: "settings-help", "Cheap, normal and powerful are the existing fixed tiers. Unavailable catalog entries cannot dispatch." }
                    for tier in data.tiers {
                        div { class: "provider-tier", key: "{tier.name}", label { "{tier.name}"
                            select { class: "settings-input", value: tier.model.clone(), disabled: tier.status.pending,
                                onchange: { let name = tier.name.clone(); move |event| on_intent.call(ProviderIntent::Tier(name.clone(), event.value())) },
                                // `select.value` is applied before options mount on first render; `selected`
                                // keeps a freshly loaded value from showing the first option instead.
                                if !data.models.iter().any(|model| model.available && model.id == tier.model) { option { value: tier.model.clone(), selected: true, "{tier.model} (current / unavailable)" } }
                                for model in data.models.iter().filter(|model| model.available) { option { value: model.id.clone(), selected: model.id == tier.model, "{model.label}" } }
                            }
                        }
                        ActionButton { label: "Reset to compiled default", busy: tier.status.pending,
                            onclick: { let name = tier.name.clone(); move |_| on_intent.call(ProviderIntent::ResetTier(name.clone())) } }
                        FormFeedback { status: tier.status.clone() }
                        }
                    }
                    ActionButton { label: "Auto-prefill from keys", disabled: !data.can_prefill, busy: data.prefill_status.pending,
                        onclick: move |_| on_intent.call(ProviderIntent::Prefill) }
                    FormFeedback { status: data.prefill_status.clone() }
                    label { class: "provider-field", "Canvas default tier"
                        select { id: "provider-default-tier", class: "settings-input", value: data.default_tier.clone(), disabled: data.default_status.pending,
                            onchange: move |event| on_intent.call(ProviderIntent::DefaultTier(event.value())),
                            for tier in ["cheap", "normal", "powerful"] { option { value: tier, selected: data.default_tier == tier, "{tier}" } }
                        }
                    }
                    FormFeedback { status: data.default_status.clone() }
                    label { class: "provider-field", "Canvas default reasoning effort"
                        select { id: "provider-default-effort", class: "settings-input", value: data.default_effort.clone(), disabled: data.effort_status.pending,
                            onchange: move |event| on_intent.call(ProviderIntent::Effort(event.value())),
                            for effort in ["off", "low", "medium", "high", "xhigh", "max"] { option { value: effort, selected: data.default_effort == effort, "{effort}" } }
                        }
                    }
                    FormFeedback { status: data.effort_status.clone() }
                }
                section { class: "provider-card", h3 { "Model context overrides" }
                    p { class: "settings-help", "Blank fields inherit discovered/global values. Reset removes only this model's overrides, not history." }
                    for row in data.contexts {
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
    }
}

#[cfg(test)]
mod tests;
