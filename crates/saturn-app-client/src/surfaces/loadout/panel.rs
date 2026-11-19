use super::fields::{choices, SelectField, TextField};
use super::*;
use crate::surfaces::EditorRequest;
use crate::ui::{ActionButton, DialogFrame, Feedback, StagedTextEditor, ToggleField};
use dioxus::prelude::*;

#[component]
pub fn LoadoutView(
    model: LoadoutModel,
    on_intent: EventHandler<LoadoutIntent>,
    #[props(default)] on_apply_name: Option<EventHandler<()>>,
    #[props(default)] name_can_apply: bool,
    #[props(default = true)] show_heading: bool,
    #[props(default)] capabilities: LoadoutCapabilities,
    /// Existing apply/discard controls, shown in a footer only while `unapplied`.
    #[props(default)]
    footer: Option<Element>,
    #[props(default)] unapplied: bool,
    /// Work wait map for the selected agent's wait group (`None` hides Work).
    #[props(default)]
    work: Option<Element>,
    /// Wait group size shown while Work is collapsed.
    #[props(default)]
    work_size: usize,
) -> Element {
    let prefix = model.instance_id.clone();
    let blocked = model.readonly || model.saving || model.loading;
    let mut schedule_picker = use_signal(|| false);
    let mut open_picker = move |kind: PickerKind, schedules: bool| {
        schedule_picker.set(schedules);
        on_intent.call(LoadoutIntent::OpenPicker(kind));
    };
    let summary = |id| section_summary(&model, id);
    let changed = |id| section_changed(&model, id);
    let (schedules, integrations): (Vec<_>, Vec<_>) =
        model.integrations.iter().cloned().partition(is_schedule);
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-loadout.css") }
        aside { class: if show_heading { "loadout-panel" } else { "loadout-panel loadout-embedded" }, aria_label: "Loadout", aria_busy: model.loading.to_string(),
            if show_heading || model.readonly {
                header { class: "loadout-heading",
                    if show_heading { h2 { "Loadout" } }
                    if model.readonly { span { class: "loadout-badge", "Read only" } }
                }
            }
            // Work renders outside the loading gate so the map stays mounted
            // (and sharp under the switch glass) while the next draft loads.
            if let Some(work) = work {
                Section { prefix: prefix.clone(), id: SectionId::Work, summary: Some(Summary::count(work_size)), changed: false,
                    {work}
                }
            }
            if model.loading {
                p { role: "status", "Loading Loadout…" }
            } else {
                Section { prefix: prefix.clone(), id: SectionId::Agent, summary: summary(SectionId::Agent), changed: changed(SectionId::Agent),
                    div { class: "loadout-name-field",
                        TextField { id: format!("{prefix}-name"), label: "Name", value: model.name.clone(), disabled: blocked,
                            on_input: move |v| on_intent.call(LoadoutIntent::Name(v)),
                            on_confirm: on_apply_name.filter(|_| name_can_apply && !blocked), }
                        if let Some(apply) = on_apply_name {
                            ActionButton { label: "Save name", disabled: blocked || !name_can_apply,
                                onclick: move |_| apply.call(()), }
                        }
                    }
                    if capabilities.role { TextField { id: format!("{prefix}-role"), label: "Discovery role", value: model.role.clone(), disabled: blocked,
                        on_input: move |v| on_intent.call(LoadoutIntent::Role(v)), } }
                    if capabilities.keep_workspace {
                        ToggleField { id: format!("{prefix}-keep"), label: "Keep workspace", checked: model.keep_workspace,
                            disabled: blocked, onchange: move |v| on_intent.call(LoadoutIntent::KeepWorkspace(v)), }
                        if !model.workspace_status.is_empty() { p { class: "ui-secondary", "{model.workspace_status}" } }
                    }
                }
                Section { prefix: prefix.clone(), id: SectionId::Model, summary: summary(SectionId::Model), changed: changed(SectionId::Model),
                    ModelFields { prefix: format!("{prefix}-model"), model: model.model.clone(), disabled: blocked, allow_fallback: capabilities.fallback,
                        on_model: move |v| on_intent.call(LoadoutIntent::Model(v)),
                        on_effort: move |v| on_intent.call(LoadoutIntent::Effort(v)),
                        on_fallback: move |v| on_intent.call(LoadoutIntent::Fallback(v)), }
                }
                Section { prefix: prefix.clone(), id: SectionId::Instructions, summary: summary(SectionId::Instructions), changed: changed(SectionId::Instructions),
                    StagedTextEditor { id: format!("{prefix}-instructions"), label: "Agent instructions",
                        description: "Adds guidance for this agent only.", value: model.instructions.clone(),
                        dirty: model.instructions != model.saved_instructions,
                        state: model.instruction_state.clone(), readonly: blocked,
                        on_input: move |v| on_intent.call(LoadoutIntent::Instructions(v)),
                        on_apply: move |_| on_intent.call(LoadoutIntent::ApplyInstructions),
                        on_reset: move |_| on_intent.call(LoadoutIntent::ResetInstructions), }
                }
                Section { prefix: prefix.clone(), id: SectionId::Skills, summary: summary(SectionId::Skills), changed: false,
                    AttachmentList { add_label: "Add skills", items: model.skills.clone(),
                        agent_id: model.agent_id.clone(), disabled: blocked, on_intent, allow_attach: capabilities.skill_attach, allow_remove: capabilities.skill_remove, allow_edit: capabilities.skill_edit, edit_kinds: capabilities.edit_kinds.clone(),
                        on_add: move |_| open_picker(PickerKind::Skills, false), }
                }
                Section { prefix: prefix.clone(), id: SectionId::Integrations, summary: summary(SectionId::Integrations), changed: false,
                    AttachmentList { add_label: "Add integrations", items: integrations,
                        agent_id: model.agent_id.clone(), disabled: blocked, on_intent, allow_attach: capabilities.integration_attach, allow_remove: capabilities.integration_remove, allow_edit: capabilities.integration_edit, edit_kinds: capabilities.edit_kinds.clone(),
                        on_add: move |_| open_picker(PickerKind::Integrations, false), }
                }
                Section { prefix: prefix.clone(), id: SectionId::Schedules, summary: summary(SectionId::Schedules), changed: false,
                    AttachmentList { add_label: "Add schedule", items: schedules,
                        agent_id: model.agent_id.clone(), disabled: blocked, on_intent, allow_attach: capabilities.integration_attach, allow_remove: capabilities.integration_remove, allow_edit: capabilities.integration_edit, edit_kinds: capabilities.edit_kinds.clone(),
                        on_add: move |_| open_picker(PickerKind::Integrations, true), }
                }
                Section { prefix: prefix.clone(), id: SectionId::Advanced, summary: None, changed: changed(SectionId::Advanced),
                    h4 { class: "loadout-subheading", "Skill Scout" }
                    ModelFields { prefix: format!("{prefix}-scout"), model: model.scout.clone(), disabled: blocked, allow_fallback: capabilities.fallback,
                        on_model: move |v| on_intent.call(LoadoutIntent::ScoutModel(v)),
                        on_effort: move |v| on_intent.call(LoadoutIntent::ScoutEffort(v)),
                        on_fallback: move |v| on_intent.call(LoadoutIntent::ScoutFallback(v)), }
                }
                Feedback { state: model.feedback.clone() }
            }
            if let Some(footer) = footer {
                div { class: "loadout-apply-footer", "data-open": unapplied.to_string(), hidden: !unapplied,
                    aria_hidden: (!unapplied).to_string(), inert: (!unapplied).then_some("true"),
                    {footer}
                }
            }
        }
        if let Some(picker) = model.picker.clone().filter(|picker| match picker.kind {
            PickerKind::Skills => capabilities.skill_attach,
            PickerKind::Integrations => capabilities.integration_attach,
        }) {
            Picker { prefix, picker, schedules: schedule_picker(), disabled: blocked, on_intent }
        }
    }
}

/// Collapsible drawer section: a disclosure button header plus a body that
/// stays mounted (so staged editors keep state) and animates via
/// `.ui-shell-branch-body`.
#[component]
fn Section(
    prefix: String,
    id: SectionId,
    summary: Option<Summary>,
    changed: bool,
    children: Element,
) -> Element {
    let open = OPEN_SECTIONS.read().is_open(id);
    let body_id = format!("{prefix}-section-{}", id.slug());
    rsx! {
        section { class: "loadout-disclosure", "data-section": id.slug(), "data-open": open.to_string(),
            h3 { class: "loadout-disclosure-heading",
                button { class: "loadout-disclosure-toggle", r#type: "button",
                    aria_expanded: open.to_string(), aria_controls: body_id.clone(),
                    onclick: move |_| OPEN_SECTIONS.write().toggle(id),
                    span { class: "loadout-disclosure-chevron", aria_hidden: "true", "›" }
                    span { class: "loadout-disclosure-title", "{id.title()}" }
                    if changed { span { class: "loadout-changed", role: "img", aria_label: "Changed" } }
                    if let Some(summary) = summary {
                        span { class: "loadout-disclosure-value", hidden: open,
                            if let Some(text) = summary.text { span { class: "loadout-disclosure-text", "{text}" } }
                            else { span { class: "loadout-dim", "None" } }
                            if let Some(dim) = summary.dim { " " span { class: "loadout-dim", "{dim}" } }
                        }
                    }
                }
            }
            div { id: body_id, class: "ui-shell-branch-body loadout-disclosure-body", "data-open": open.to_string(),
                inert: (!open).then_some("true"),
                div { class: "ui-shell-branch-inner",
                    div { class: "loadout-disclosure-content", {children} }
                }
            }
        }
    }
}

#[component]
fn ModelFields(
    prefix: String,
    model: ModelControls,
    disabled: bool,
    on_model: EventHandler<ModelSelection>,
    on_effort: EventHandler<EffortSelection>,
    on_fallback: EventHandler<FallbackSelection>,
    allow_fallback: bool,
) -> Element {
    let (mode, selected) = match &model.selection {
        ModelSelection::CanvasDefault => ("default", String::new()),
        ModelSelection::Tier(id) => ("tier", id.clone()),
        ModelSelection::Direct(id) => ("direct", id.clone()),
    };
    let first_tier = model.tiers.first().map(|c| c.id.clone());
    let first_config = model.configurations.first().map(|c| c.id.clone());
    let mut modes = choices(&[("default", "Canvas default")]);
    if first_tier.is_some() {
        modes.extend(choices(&[("tier", "Choose tier")]));
    }
    if first_config.is_some() {
        modes.extend(choices(&[("direct", "Direct model · advanced")]));
    }
    let effort = match &model.effort {
        EffortSelection::Inherit => "inherit".into(),
        EffortSelection::Explicit(id) => id.clone(),
    };
    let mut efforts = vec![Choice {
        id: "inherit".into(),
        label: format!("Inherit · {}", model.inherited_effort),
    }];
    efforts.extend(model.efforts);
    let fallback = match &model.fallback {
        FallbackSelection::CanvasDefault => "default".into(),
        FallbackSelection::Disabled => "disabled".into(),
        FallbackSelection::Tier(id) => format!("tier:{id}"),
    };
    let mut fallbacks = choices(&[
        ("default", "Inherit Canvas default"),
        ("disabled", "Disable fallback"),
    ]);
    fallbacks.extend(model.tiers.iter().map(|c| Choice {
        id: format!("tier:{}", c.id),
        label: c.label.clone(),
    }));
    rsx! {
        SelectField { id: format!("{prefix}-mode"), label: "Model selection", value: mode, options: modes, disabled,
            onchange: move |v: String| match v.as_str() {
                "default" => on_model.call(ModelSelection::CanvasDefault),
                "tier" => { if let Some(id) = &first_tier { on_model.call(ModelSelection::Tier(id.clone())); } },
                "direct" => { if let Some(id) = &first_config { on_model.call(ModelSelection::Direct(id.clone())); } },
                _ => {},
            }, }
        if mode == "tier" {
            SelectField { id: format!("{prefix}-tier"), label: "Tier", value: selected.clone(), options: model.tiers, disabled,
                onchange: move |v| on_model.call(ModelSelection::Tier(v)), }
        }
        if mode == "direct" {
            SelectField { id: format!("{prefix}-configuration"), label: "Model configuration", value: selected, options: model.configurations, disabled,
                onchange: move |v| on_model.call(ModelSelection::Direct(v)), }
            if allow_fallback { SelectField { id: format!("{prefix}-fallback"), label: "Fallback", value: fallback, options: fallbacks, disabled,
                onchange: move |v: String| on_fallback.call(match v.as_str() {
                    "disabled" => FallbackSelection::Disabled,
                    "default" => FallbackSelection::CanvasDefault,
                    _ => FallbackSelection::Tier(v.trim_start_matches("tier:").into()),
                }), }
        }
        }
        p { class: "loadout-effective", "{model.effective}" }
        SelectField { id: format!("{prefix}-effort"), label: "Reasoning effort", value: effort, options: efforts, disabled,
            onchange: move |v: String| on_effort.call(if v == "inherit" { EffortSelection::Inherit } else { EffortSelection::Explicit(v) }), }
    }
}

#[component]
fn AttachmentList(
    add_label: String,
    items: Vec<AttachedItem>,
    agent_id: String,
    disabled: bool,
    on_intent: EventHandler<LoadoutIntent>,
    on_add: EventHandler<()>,
    allow_attach: bool,
    allow_remove: bool,
    allow_edit: bool,
    edit_kinds: Option<Vec<crate::surfaces::EditorKind>>,
) -> Element {
    rsx! {
        if items.is_empty() { p { class: "ui-secondary", "None attached" } }
        for item in items {
            div { class: "loadout-item", key: "{item.id}",
                div { class: "loadout-item-name", strong { "{item.name}" }
                    if item.human_pinned { span { class: "loadout-badge", "Pinned" } }
                    p { class: "ui-secondary", "{item.detail}" }
                }
                div { class: "loadout-item-actions",
                    if allow_edit && edit_kinds.as_ref().is_none_or(|kinds| kinds.contains(&item.kind)) { ActionButton { label: format!("Edit {}", item.name),
                        onclick: {
                            let request = EditorRequest { kind: item.kind, item_id: item.id.clone(), agent_id: Some(agent_id.clone()) };
                            move |_| on_intent.call(LoadoutIntent::Edit(request.clone()))
                        }, }
                    }
                    if allow_remove { ActionButton { label: format!("Remove {}", item.name), disabled,
                        onclick: move |_| on_intent.call(LoadoutIntent::Remove { kind: item.kind, item_id: item.id.clone() }), } }
                }
            }
        }
        if allow_attach {
            div { class: "loadout-add-row",
                ActionButton { label: add_label, disabled, onclick: move |_| on_add.call(()), }
            }
        }
    }
}

#[component]
fn Picker(
    prefix: String,
    picker: AttachmentPicker,
    /// Integration picker opened from Schedules lists only schedules; from
    /// Integrations, everything else.
    schedules: bool,
    disabled: bool,
    on_intent: EventHandler<LoadoutIntent>,
) -> Element {
    let title = match (picker.kind, schedules) {
        (PickerKind::Skills, _) => "Add skills",
        (PickerKind::Integrations, true) => "Add schedule",
        (PickerKind::Integrations, false) => "Add integrations",
    };
    let shown = |item: &AttachedItem| {
        picker.matches(item)
            && (picker.kind == PickerKind::Skills || is_schedule(item) == schedules)
    };
    let count = picker.available.iter().filter(|item| shown(item)).count();
    rsx! {
        DialogFrame { id: format!("{prefix}-picker"), title, class: "loadout-dialog",
            on_close: move |_| on_intent.call(LoadoutIntent::ClosePicker),
            div { class: "loadout-editor-body",
                TextField { id: format!("{prefix}-search"), label: "Search available items", value: picker.query.clone(), disabled: false,
                    on_input: move |v| on_intent.call(LoadoutIntent::SearchPicker(v)), }
                if picker.loading { p { role: "status", "Loading available items…" } }
                else if let Some(error) = picker.error.clone() { p { role: "alert", class: "ui-error", "{error}" } }
                else {
                    if count == 0 { p { role: "status", "No matching items" } }
                    for item in picker.available.iter().filter(|item| shown(item)) {
                        div { class: "loadout-item", key: "{item.id}",
                            div { class: "loadout-item-name", strong { "{item.name}" } p { class: "ui-secondary", "{item.detail}" } }
                            ActionButton { label: format!("Attach {}", item.name), disabled,
                                onclick: { let id = item.id.clone(); move |_| on_intent.call(LoadoutIntent::Attach(id.clone())) }, }
                        }
                    }
                }
            }
        }
    }
}
