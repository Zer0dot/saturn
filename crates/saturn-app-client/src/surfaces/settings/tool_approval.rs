//! Tool approval: mode, rules, Jev and LLM second layer, recent decisions.
use super::providers::{FormFeedback, FormStatus};
use crate::ui::{ActionButton, ButtonTone, ToggleField};
use dioxus::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleList {
    Allow,
    AllowTools,
    Deny,
}

impl RuleList {
    pub const ALL: [Self; 3] = [Self::Allow, Self::AllowTools, Self::Deny];

    fn key(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowTools => "allow-tools",
            Self::Deny => "deny",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Allow => "Allowed command prefixes",
            Self::AllowTools => "Allowed MCP tools (exact name)",
            Self::Deny => "Deny patterns (regex, case-insensitive)",
        }
    }
    fn placeholder(self) -> &'static str {
        match self {
            Self::Allow => "e.g. make test",
            Self::AllowTools => "e.g. mcp_github_list_issues",
            Self::Deny => "e.g. rm\\s+-rf",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleRows {
    pub allow: Vec<String>,
    pub allow_tools: Vec<String>,
    pub deny: Vec<String>,
}

impl RuleRows {
    pub fn list(&self, list: RuleList) -> &Vec<String> {
        match list {
            RuleList::Allow => &self.allow,
            RuleList::AllowTools => &self.allow_tools,
            RuleList::Deny => &self.deny,
        }
    }
    pub fn list_mut(&mut self, list: RuleList) -> &mut Vec<String> {
        match list {
            RuleList::Allow => &mut self.allow,
            RuleList::AllowTools => &mut self.allow_tools,
            RuleList::Deny => &mut self.deny,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecisionView {
    pub id: String,
    pub blocked: bool,
    pub tool: String,
    pub summary: String,
    pub reason: String,
    /// `stage · p=0.42 · 3m ago`.
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum DecisionsView {
    #[default]
    Loading,
    Failed,
    Ready(Vec<DecisionView>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolApprovalData {
    pub loaded: bool,
    pub error: Option<String>,
    pub mode: String,
    /// `None` while the stored rules are unreadable; see `rules_note`.
    pub rules: Option<RuleRows>,
    pub rules_note: Option<String>,
    /// `Some` while the stored second layer is unreadable.
    pub layer_note: Option<String>,
    pub layer_enabled: bool,
    pub layer_model: String,
    pub cheap_label: String,
    /// Label of a pinned model that is no longer dispatchable.
    pub pinned_missing: Option<String>,
    /// Dispatchable models as `(group, [(id, label)])`.
    pub models: Vec<(String, Vec<(String, String)>)>,
    pub cutoff: String,
    pub cutoff_hint: String,
    /// How judgment runs; `None` means every judged call is blocked.
    pub summary: Option<String>,
    pub jev_key: bool,
    pub unroutable: Option<String>,
    pub status: FormStatus,
    pub decisions: DecisionsView,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolApprovalIntent {
    Reload,
    Mode(String),
    LayerEnabled(bool),
    LayerModel(String),
    Cutoff(String),
    RuleAdd(RuleList),
    RuleEdit(RuleList, usize, String),
    RuleRemove(RuleList, usize),
    Save,
    Discard,
    OpenProviders,
    RefreshDecisions,
}

/// Second-layer model value that follows the canvas cheap tier.
pub const CHEAP_MODEL: &str = "cheap";

#[component]
pub fn ToolApprovalView(
    data: ToolApprovalData,
    on_intent: EventHandler<ToolApprovalIntent>,
) -> Element {
    let busy = data.status.pending;
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        div { class: "tool-approval-settings", id: "settings-tool-approval", "data-testid": "settings-tool-approval",
            section { class: "settings-section", id: "settings-tool-approval-mode",
                div { class: "provider-heading", h3 { "Approval mode" }
                    ActionButton { label: "Refresh tool approval", disabled: busy, onclick: move |_| on_intent.call(ToolApprovalIntent::Reload) }
                }
                p { class: "ui-secondary", "Auto applies your rules first, then Jev (with a Jev key) and an LLM second layer. Blocked calls return an error to the agent, which adapts; nothing waits on you." }
                if let Some(error) = data.error.clone() { p { class: "ui-error", role: "alert", "{error}" } }
                if !data.loaded {
                    if data.error.is_none() { p { role: "status", "Loading tool approval…" } }
                } else {
                    label { class: "provider-field", r#for: "tool-approval-mode", span { "Mode" }
                        select { id: "tool-approval-mode", class: "settings-input", value: data.mode.clone(), disabled: busy,
                            onchange: move |event| on_intent.call(ToolApprovalIntent::Mode(event.value())),
                            option { value: "off", selected: data.mode == "off", "Off · every tool call runs unjudged" }
                            option { value: "auto", selected: data.mode == "auto", "Auto · rules, then judgment" }
                        }
                    }
                }
            }
            if data.loaded {
                {judgment(&data, on_intent)}
                {rules(&data, on_intent)}
                section { class: "settings-section", id: "settings-tool-approval-apply",
                    div { class: "ui-actions",
                        ActionButton { label: "Discard changes", disabled: !data.status.dirty || busy,
                            onclick: move |_| on_intent.call(ToolApprovalIntent::Discard) }
                        ActionButton { label: "Apply tool approval", tone: ButtonTone::Primary, disabled: !data.status.dirty, busy,
                            onclick: move |_| on_intent.call(ToolApprovalIntent::Save) }
                    }
                    FormFeedback { status: data.status.clone() }
                }
            }
            {decisions(&data.decisions, on_intent)}
        }
    }
}

fn judgment(data: &ToolApprovalData, on_intent: EventHandler<ToolApprovalIntent>) -> Element {
    let busy = data.status.pending;
    let jev = if data.jev_key {
        "Jev key configured"
    } else {
        "No Jev key"
    };
    rsx! {
        section { class: "settings-section", id: "settings-tool-approval-judgment",
            h3 { "Judgment" }
            div { class: "ui-setting-row", span { "{jev}" }
                ActionButton { label: if data.jev_key { "Manage in Models & providers" } else { "Add a Jev key in Models & providers" },
                    onclick: move |_| on_intent.call(ToolApprovalIntent::OpenProviders) }
            }
            if !data.jev_key {
                p { class: "ui-secondary", "A Jev (TypeSafe) key gives fast first-pass scoring of each judged call." }
            }
            if let Some(note) = data.layer_note.clone() {
                p { class: "ui-error", role: "alert", "{note}" }
            } else {
                ToggleField { id: "tool-approval-second-layer", label: "LLM second layer", checked: data.layer_enabled, disabled: busy,
                    onchange: move |value| on_intent.call(ToolApprovalIntent::LayerEnabled(value)) }
                label { class: "provider-field", r#for: "tool-approval-model", span { "Second-layer model" }
                    select { id: "tool-approval-model", class: "settings-input", value: data.layer_model.clone(), disabled: busy || !data.layer_enabled,
                        onchange: move |event| on_intent.call(ToolApprovalIntent::LayerModel(event.value())),
                        option { value: CHEAP_MODEL, selected: data.layer_model == CHEAP_MODEL, "Cheap tier ({data.cheap_label})" }
                        if let Some(label) = data.pinned_missing.clone() {
                            option { value: data.layer_model.clone(), selected: true, disabled: true, "{label} (unavailable)" }
                        }
                        for (group, entries) in data.models.clone() {
                            optgroup { label: group,
                                for (id, label) in entries {
                                    option { selected: id == data.layer_model, value: id, "{label}" }
                                }
                            }
                        }
                    }
                }
                if data.layer_enabled {
                    label { class: "provider-field", r#for: "tool-approval-cutoff", span { "Jev allows below" }
                        input { id: "tool-approval-cutoff", class: "settings-input", r#type: "number", min: "0", max: "0.5", step: "0.05",
                            value: data.cutoff.clone(), disabled: busy,
                            oninput: move |event| on_intent.call(ToolApprovalIntent::Cutoff(event.value())) }
                    }
                    p { class: "ui-secondary", "{data.cutoff_hint}" }
                }
                match data.summary.clone() {
                    Some(text) => rsx! { p { class: "ui-secondary", "{text}" } },
                    None => rsx! { p { class: "ui-error", "No Jev key and the second layer is off: every call that needs judgment is blocked." } },
                }
            }
            if let Some(warning) = data.unroutable.clone() {
                p { class: "ui-error", role: "alert", "Second-layer model unavailable: {warning}. Judgments that need it are blocked until another model is chosen." }
            }
        }
    }
}

fn rules(data: &ToolApprovalData, on_intent: EventHandler<ToolApprovalIntent>) -> Element {
    let busy = data.status.pending;
    rsx! {
        section { class: "settings-section", id: "settings-tool-approval-rules",
            h3 { "Rules" }
            if let Some(rows) = data.rules.clone() {
                for list in RuleList::ALL {
                    div { class: "settings-field", key: "{list.key()}",
                        div { class: "ui-setting-row", span { "{list.label()}" }
                            ActionButton { label: "Add", aria_label: format!("Add to {}", list.label()), disabled: busy,
                                onclick: move |_| on_intent.call(ToolApprovalIntent::RuleAdd(list)) }
                        }
                        for (index, value) in rows.list(list).iter().cloned().enumerate() {
                            div { class: "ui-setting-row", key: "{index}",
                                input { id: format!("tool-approval-{}-{index}", list.key()), class: "settings-input", r#type: "text",
                                    aria_label: list.label(), placeholder: list.placeholder(), spellcheck: "false", autocomplete: "off",
                                    value, disabled: busy,
                                    oninput: move |event| on_intent.call(ToolApprovalIntent::RuleEdit(list, index, event.value())) }
                                ActionButton { label: "Remove", aria_label: format!("Remove rule {}", index + 1), disabled: busy,
                                    onclick: move |_| on_intent.call(ToolApprovalIntent::RuleRemove(list, index)) }
                            }
                        }
                    }
                }
            } else if let Some(note) = data.rules_note.clone() {
                p { class: "ui-error", role: "alert", "{note}" }
            }
        }
    }
}

fn decisions(state: &DecisionsView, on_intent: EventHandler<ToolApprovalIntent>) -> Element {
    rsx! {
        section { class: "settings-section", id: "settings-tool-approval-decisions",
            div { class: "provider-heading", h3 { "Recent decisions" }
                ActionButton { label: "Refresh decisions", onclick: move |_| on_intent.call(ToolApprovalIntent::RefreshDecisions) }
            }
            match state {
                DecisionsView::Loading => rsx! { p { role: "status", "Loading decisions…" } },
                DecisionsView::Failed => rsx! { p { class: "ui-error", "Could not load decisions." } },
                DecisionsView::Ready(rows) if rows.is_empty() => rsx! { p { class: "ui-secondary", "No decisions yet." } },
                DecisionsView::Ready(rows) => rsx! {
                    ul { class: "provider-model-list",
                        for row in rows.clone() {
                            li { key: "{row.id}", "data-decision": if row.blocked { "block" } else { "allow" },
                                p { strong { if row.blocked { "Blocked " } else { "Allowed " } } code { "{row.tool}" } span { class: "ui-secondary", " · {row.detail}" } }
                                p { code { "{row.summary}" } }
                                p { class: "ui-secondary", "{row.reason}" }
                            }
                        }
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(data: ToolApprovalData) -> String {
        let mut dom = VirtualDom::new_with_props(
            |data: ToolApprovalData| rsx! { ToolApprovalView { data, on_intent: |_| {} } },
            data,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    fn ready() -> ToolApprovalData {
        ToolApprovalData {
            loaded: true,
            mode: "auto".into(),
            rules: Some(RuleRows {
                allow: vec!["git status".into()],
                ..Default::default()
            }),
            layer_enabled: true,
            layer_model: CHEAP_MODEL.into(),
            cheap_label: "Haiku".into(),
            cutoff: "0.2".into(),
            summary: Some("No Jev key: the LLM judges every call.".into()),
            decisions: DecisionsView::Ready(vec![DecisionView {
                id: "d".into(),
                blocked: true,
                tool: "bash".into(),
                summary: "rm -rf /".into(),
                reason: "denied by rule".into(),
                detail: "jev · p=0.83 · just now".into(),
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn cold_load_shows_loading_without_editable_controls() {
        let html = html(ToolApprovalData::default());
        assert!(html.contains("Loading tool approval"));
        assert!(html.contains("Loading decisions"));
        assert!(!html.contains("id=\"tool-approval-mode\""));
    }

    #[test]
    fn ready_state_renders_mode_rules_layer_and_decisions() {
        let html = html(ready());
        assert!(html.contains("value=\"auto\" selected=true"));
        assert!(html.contains("value=\"git status\""));
        assert!(html.contains("Cheap tier (Haiku)"));
        assert!(html.contains("Add a Jev key in Models &#38; providers"));
        assert!(html.contains("tool-approval-cutoff"));
        assert!(html.contains("jev · p=0.83"));
        assert!(html.contains("data-decision=\"block\""));
    }

    #[test]
    fn unreadable_sections_replace_their_editors_with_the_error() {
        let html = html(ToolApprovalData {
            rules: None,
            rules_note: Some("Rules could not be loaded (bad)".into()),
            layer_note: Some("Second-layer settings could not be loaded (worse)".into()),
            unroutable: Some("openai::gone".into()),
            ..ready()
        });
        assert!(html.contains("Rules could not be loaded (bad)"));
        assert!(html.contains("Second-layer settings could not be loaded (worse)"));
        assert!(!html.contains("tool-approval-allow-0"));
        assert!(!html.contains("tool-approval-model"));
        assert!(html.contains("Second-layer model unavailable: openai::gone"));
    }

    #[test]
    fn layer_off_without_jev_warns_that_judged_calls_block() {
        let html = html(ToolApprovalData {
            layer_enabled: false,
            summary: None,
            ..ready()
        });
        assert!(html.contains("every call that needs judgment is blocked"));
        assert!(!html.contains("tool-approval-cutoff"));
    }

    #[test]
    fn pinned_model_that_vanished_stays_selected_but_flagged() {
        let html = html(ToolApprovalData {
            layer_model: "openai::gone".into(),
            pinned_missing: Some("gone".into()),
            jev_key: true,
            ..ready()
        });
        assert!(html.contains("gone (unavailable)"));
        assert!(html.contains("Jev key configured"));
    }
}
