//! Tool approval: mode, rules, Jev and LLM second layer, recent decisions.
use super::jev_thresholds::{JevCutoffs, JevThresholds};
use super::providers::{FormFeedback, FormStatus};
use crate::ui::{ActionButton, ButtonTone, Disclosure, ToggleField};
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
    pub judge_instructions: Option<String>,
    pub judge_instructions_unreadable: bool,
    pub judge_instructions_readonly: bool,
    pub layer_model: String,
    pub cheap_label: String,
    /// Label of a pinned model that is no longer dispatchable.
    pub pinned_missing: Option<String>,
    /// Dispatchable models as `(group, [(id, label)])`.
    pub models: Vec<(String, Vec<(String, String)>)>,
    pub cutoffs: JevCutoffs,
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
    JudgeInstructions(String),
    Cutoffs(JevCutoffs),
    RuleAdd(RuleList),
    RuleEdit(RuleList, usize, String),
    RuleRemove(RuleList, usize),
    Save,
    Discard,
    OpenProviders,
    RefreshDecisions,
}

/// Persistence keys shared by every tool-approval surface.
pub mod section {
    pub const MODE: &str = "tool-approval-mode";
    pub const JUDGMENT: &str = "tool-approval-judgment";
    pub const RULES: &str = "tool-approval-rules";
    pub const DECISIONS: &str = "tool-approval-decisions";
}

pub fn mode_summary(mode: &str) -> String {
    match mode {
        "auto" => "Auto".into(),
        "off" => "Off".into(),
        other => other.into(),
    }
}

/// `2 allow · 0 MCP tools · 1 deny`; blank rows are dropped on save.
pub fn rules_summary(allow: &[String], allow_tools: &[String], deny: &[String]) -> String {
    let count = |rows: &[String]| rows.iter().filter(|row| !row.trim().is_empty()).count();
    format!(
        "{} allow · {} MCP tools · {} deny",
        count(allow),
        count(allow_tools),
        count(deny)
    )
}

/// `Jev on · second layer: <model>`; `layer` is `None` when unreadable.
pub fn judgment_summary_line(jev_key: bool, layer: Option<(bool, &str)>) -> String {
    let jev = if jev_key { "Jev on" } else { "No Jev key" };
    match layer {
        None => format!("{jev} · second layer unreadable"),
        Some((false, _)) => format!("{jev} · second layer off"),
        Some((true, model)) => format!("{jev} · second layer: {model}"),
    }
}

pub fn decisions_summary(total: usize, blocked: usize) -> String {
    if total == 0 {
        "None yet".into()
    } else {
        format!("{total} recent · {blocked} blocked")
    }
}

impl ToolApprovalData {
    fn layer_model_label(&self) -> String {
        if self.layer_model == CHEAP_MODEL {
            return format!("cheap tier ({})", self.cheap_label);
        }
        if let Some(label) = &self.pinned_missing {
            return format!("{label} (unavailable)");
        }
        self.models
            .iter()
            .flat_map(|(_, entries)| entries)
            .find(|(id, _)| *id == self.layer_model)
            .map_or_else(|| self.layer_model.clone(), |(_, label)| label.clone())
    }
    fn judgment_header(&self) -> String {
        let label = self.layer_model_label();
        let layer = self
            .layer_note
            .is_none()
            .then_some((self.layer_enabled, label.as_str()));
        let line = judgment_summary_line(self.jev_key, layer);
        if self.unroutable.is_some() {
            format!("{line} · model unavailable")
        } else if self.layer_note.is_none() && self.summary.is_none() {
            format!("{line} · judged calls blocked")
        } else {
            line
        }
    }
    fn rules_header(&self) -> String {
        match &self.rules {
            Some(rows) => rules_summary(&rows.allow, &rows.allow_tools, &rows.deny),
            None => "Unreadable".into(),
        }
    }
    fn mode_header(&self) -> String {
        if self.loaded {
            mode_summary(&self.mode)
        } else if self.error.is_some() {
            "Unavailable".into()
        } else {
            "Loading…".into()
        }
    }
}

impl DecisionsView {
    fn header(&self) -> String {
        match self {
            Self::Loading => "Loading…".into(),
            Self::Failed => "Unavailable".into(),
            Self::Ready(rows) => {
                decisions_summary(rows.len(), rows.iter().filter(|row| row.blocked).count())
            }
        }
    }
}

/// Second-layer value that follows the canvas cheap tier.
pub const CHEAP_MODEL: &str = "cheap";
pub const JUDGE_INSTRUCTIONS_LABEL: &str = "LLM judge instructions";
pub const JUDGE_INSTRUCTIONS_HELP: &str =
    "Sent to the configured LLM provider, not Jev. Do not include secrets. Clear and save to remove.";
pub const JUDGE_INSTRUCTIONS_UNREADABLE: &str =
    "LLM judge instructions could not be loaded. Editing is unavailable.";

#[component]
pub fn ToolApprovalView(
    data: ToolApprovalData,
    on_intent: EventHandler<ToolApprovalIntent>,
    #[props(default)] readonly: bool,
) -> Element {
    let busy = data.status.pending;
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-providers.css") }
        div { class: "tool-approval-settings", id: "settings-tool-approval", "data-testid": "settings-tool-approval",
            p { class: "ui-secondary", "Auto applies your rules first, then Jev (with a Jev key) and an LLM second layer. Blocked calls return an error to the agent, which adapts; nothing waits on you." }
            Disclosure { id: "settings-tool-approval-mode", storage_key: section::MODE, title: "Approval mode",
                summary: data.mode_header(), default_open: true,
                div { class: "ui-actions",
                    ActionButton { label: "Refresh tool approval", disabled: busy, onclick: move |_| on_intent.call(ToolApprovalIntent::Reload) }
                }
                if let Some(error) = data.error.clone() { p { class: "ui-error", role: "alert", "{error}" } }
                if !data.loaded {
                    if data.error.is_none() { p { role: "status", "Loading tool approval…" } }
                } else {
                    label { class: "provider-field", r#for: "tool-approval-mode", span { "Mode" }
                        select { id: "tool-approval-mode", class: "settings-input", value: data.mode.clone(), disabled: busy || readonly,
                            onchange: move |event| on_intent.call(ToolApprovalIntent::Mode(event.value())),
                            option { value: "off", selected: data.mode == "off", "Off · every tool call runs unjudged" }
                            option { value: "auto", selected: data.mode == "auto", "Auto · rules, then judgment" }
                        }
                    }
                }
            }
            if data.loaded {
                Disclosure { id: "settings-tool-approval-judgment", storage_key: section::JUDGMENT, title: "Judgment",
                    summary: data.judgment_header(),
                    {judgment(&data, on_intent, readonly)}
                }
                Disclosure { id: "settings-tool-approval-rules", storage_key: section::RULES, title: "Rules",
                    summary: data.rules_header(),
                    {rules(&data, on_intent, readonly)}
                }
                if !readonly {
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
            }
            Disclosure { id: "settings-tool-approval-decisions", storage_key: section::DECISIONS, title: "Recent decisions",
                summary: data.decisions.header(), default_open: true,
                {decisions(&data.decisions, on_intent)}
            }
        }
    }
}

fn judgment(
    data: &ToolApprovalData,
    on_intent: EventHandler<ToolApprovalIntent>,
    readonly: bool,
) -> Element {
    let busy = data.status.pending || readonly;
    let instructions_readonly = readonly || data.judge_instructions_readonly;
    let jev = if data.jev_key {
        "Jev key configured"
    } else {
        "No Jev key"
    };
    rsx! {
        div { class: "tool-approval-judgment",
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
                if data.jev_key {
                    JevThresholds { cutoffs: data.cutoffs, llm_on: data.layer_enabled, disabled: busy,
                        on_cutoffs: move |next| on_intent.call(ToolApprovalIntent::Cutoffs(next)),
                        on_toggle: move |on| on_intent.call(ToolApprovalIntent::LayerEnabled(on)) }
                } else {
                    ToggleField { id: "tool-approval-second-layer", label: "LLM second layer", checked: data.layer_enabled, disabled: busy,
                        onchange: move |value| on_intent.call(ToolApprovalIntent::LayerEnabled(value)) }
                }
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
                match data.summary.clone() {
                    Some(text) => rsx! { p { class: "ui-secondary", "{text}" } },
                    None => rsx! { p { class: "ui-error", "No Jev key and the second layer is off: every call that needs judgment is blocked." } },
                }
            }
            if let Some(text) = data.judge_instructions.clone() {
                div { class: "provider-field",
                    label { r#for: "tool-approval-judge-instructions", "{JUDGE_INSTRUCTIONS_LABEL}" }
                    textarea { id: "tool-approval-judge-instructions", class: "settings-input", rows: "4",
                        style: "width:100%;min-width:0;resize:vertical;",
                        aria_describedby: "tool-approval-judge-instructions-help", spellcheck: "false", value: text,
                        readonly: instructions_readonly, disabled: data.status.pending,
                        oninput: move |event| if !busy && !instructions_readonly { on_intent.call(ToolApprovalIntent::JudgeInstructions(event.value())); },
                    }
                    p { id: "tool-approval-judge-instructions-help", class: "ui-secondary", "{JUDGE_INSTRUCTIONS_HELP}" }
                }
            }
            if data.judge_instructions_readonly && data.judge_instructions.is_some() {
                p { class: "ui-error", role: "alert", "Draft kept. Refresh tool approval before saving these instructions." }
            } else if data.judge_instructions_unreadable {
                p { class: "ui-error", role: "alert", "{JUDGE_INSTRUCTIONS_UNREADABLE} Refresh tool approval to retry." }
            }
            if let Some(warning) = data.unroutable.clone() {
                p { class: "ui-error", role: "alert", "Second-layer model unavailable: {warning}. Judgments that need it are blocked until another model is chosen." }
            }
        }
    }
}

fn rules(
    data: &ToolApprovalData,
    on_intent: EventHandler<ToolApprovalIntent>,
    readonly: bool,
) -> Element {
    let busy = data.status.pending || readonly;
    rsx! {
        div { class: "tool-approval-rules",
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
        div { class: "tool-approval-decisions",
            div { class: "ui-actions",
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
            cutoffs: JevCutoffs::defaults(true),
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
    fn read_only_judge_instructions_are_selectable_without_save_actions() {
        let mut data = ready();
        data.judge_instructions = Some("Workspace policy".into());
        let mut dom = VirtualDom::new_with_props(
            |data: ToolApprovalData| rsx! { ToolApprovalView { data, readonly: true, on_intent: |_| {} } },
            data,
        );
        dom.rebuild_in_place();
        let output = dioxus_ssr::render(&dom);
        let field = output
            .split_once("<textarea")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0;
        assert!(field.contains("readonly"));
        assert!(!field.contains("disabled"));
        assert!(!output.contains("Apply tool approval"));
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
        assert!(html.contains("tool-approval-second-layer"));
        assert!(!html.contains("jev-block-at"), "cutoffs need a Jev key");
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
        assert!(!html.contains("jev-allow-below"));
    }

    #[test]
    fn jev_key_shows_the_picker_with_both_cutoffs_in_place_of_the_toggle() {
        let cutoffs = JevCutoffs {
            allow_below: 0.3,
            block_at: 0.8,
        };
        let html = html(ToolApprovalData {
            jev_key: true,
            cutoffs,
            ..ready()
        });
        assert!(html.contains("data-testid=\"jev-thresholds\""));
        assert!(!html.contains("tool-approval-second-layer"));
        assert!(html.contains("aria-pressed=\"true\""));
        for id in [
            "jev-allow-range",
            "jev-allow-below",
            "jev-block-range",
            "jev-block-at",
        ] {
            assert!(html.contains(&format!("id=\"{id}\"")), "{id}");
        }
        assert!(html.contains("aria-valuetext=\"Allow below 0.3\""));
        assert!(html.contains("aria-valuetext=\"Block at 0.8 or above\""));
        assert!(html.contains("width: 30.0%"));
        assert!(html.contains("width: 50.0%"));
        assert!(html.contains("width: 20.0%"));

        let html = self::html(ToolApprovalData {
            jev_key: true,
            layer_enabled: false,
            cutoffs,
            ..ready()
        });
        assert!(html.contains("aria-pressed=\"false\""));
        assert!(!html.contains("jev-allow-below"));
        assert!(!html.contains("jev-allow-range"));
        assert!(html.contains("id=\"jev-block-at\""));
        assert!(html.contains("width: 80.0%"));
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

    fn region<'a>(html: &'a str, name: &str) -> &'a str {
        let id = format!("id=\"settings-tool-approval-{name}\"");
        let at = html.find(&id).unwrap_or_else(|| panic!("{name} missing"));
        let start = html[..at].rfind("<details").unwrap();
        let end = html[start..].find("</details>").unwrap();
        &html[start..start + end]
    }

    fn is_open(html: &str, name: &str) -> bool {
        let region = region(html, name);
        let tag = &region[..region.find('>').unwrap()];
        tag.contains("open=true")
    }

    fn header<'a>(html: &'a str, name: &str) -> &'a str {
        let region = region(html, name);
        let start = region.find("class=\"ui-disclosure-meta\">").unwrap() + 27;
        let end = region[start..].find("</span>").unwrap();
        &region[start..start + end]
    }

    #[test]
    fn mode_and_decisions_open_while_long_editors_start_collapsed() {
        let html = html(ready());
        assert!(is_open(&html, "mode"));
        assert!(is_open(&html, "decisions"));
        assert!(!is_open(&html, "judgment"));
        assert!(!is_open(&html, "rules"));
        assert!(region(&html, "rules").contains("value=\"git status\""));
    }

    #[test]
    fn collapsed_headers_summarise_their_section() {
        let mut data = ready();
        data.rules.as_mut().unwrap().deny = vec!["sudo".into(), " ".into()];
        let page = html(data);
        assert_eq!(header(&page, "mode"), "Auto");
        assert_eq!(
            header(&page, "judgment"),
            "No Jev key · second layer: cheap tier (Haiku)"
        );
        assert_eq!(header(&page, "rules"), "1 allow · 0 MCP tools · 1 deny");
        assert_eq!(header(&page, "decisions"), "1 recent · 1 blocked");

        let page = html(ToolApprovalData {
            jev_key: true,
            layer_enabled: false,
            rules: None,
            decisions: DecisionsView::Ready(Vec::new()),
            ..ready()
        });
        assert_eq!(header(&page, "judgment"), "Jev on · second layer off");
        assert_eq!(header(&page, "rules"), "Unreadable");
        assert_eq!(header(&page, "decisions"), "None yet");
    }

    #[test]
    fn judgment_header_flags_unusable_judgment_while_collapsed() {
        let page = html(ToolApprovalData {
            layer_model: "openai::gone".into(),
            pinned_missing: Some("gone".into()),
            unroutable: Some("openai::gone".into()),
            ..ready()
        });
        assert_eq!(
            header(&page, "judgment"),
            "No Jev key · second layer: gone (unavailable) · model unavailable"
        );
        let page = html(ToolApprovalData {
            layer_enabled: false,
            summary: None,
            ..ready()
        });
        assert_eq!(
            header(&page, "judgment"),
            "No Jev key · second layer off · judged calls blocked"
        );
    }

    #[test]
    fn remembered_open_state_overrides_section_defaults() {
        crate::ui::store_open(section::MODE, false);
        crate::ui::store_open(section::RULES, true);
        let html = html(ready());
        assert!(!is_open(&html, "mode"));
        assert!(is_open(&html, "rules"));
        assert!(is_open(&html, "decisions"));
        assert!(!is_open(&html, "judgment"));
    }
}
