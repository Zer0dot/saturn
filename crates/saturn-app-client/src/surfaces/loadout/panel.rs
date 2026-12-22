use super::fields::{choices, SelectField, TextField};
use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{ActionButton, DialogFrame, Feedback, StagedTextEditor};
use dioxus::prelude::*;

#[component]
pub fn LoadoutView(
    model: LoadoutModel,
    on_intent: EventHandler<LoadoutIntent>,
    #[props(default)] on_apply_name: Option<EventHandler<()>>,
    #[props(default)] name_can_apply: bool,
    /// Existing apply/discard controls, shown in a footer only while `unapplied`.
    #[props(default)]
    footer: Option<Element>,
    #[props(default)] unapplied: bool,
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
        aside { class: "loadout-panel loadout-embedded", aria_label: "Loadout", aria_busy: model.loading.to_string(),
            if model.readonly {
                header { class: "loadout-heading",
                    span { class: "loadout-badge", "Read only" }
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
                }
                Section { prefix: prefix.clone(), id: SectionId::Model, summary: summary(SectionId::Model), changed: changed(SectionId::Model),
                    ModelFields { prefix: format!("{prefix}-model"), model: model.model.clone(), disabled: blocked,
                        on_model: move |v| on_intent.call(LoadoutIntent::Model(v)),
                        on_effort: move |v| on_intent.call(LoadoutIntent::Effort(v)), }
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
                for (id, add_label, items, kind, only_schedules) in [
                    (SectionId::Skills, "Add skills", model.skills.clone(), PickerKind::Skills, false),
                    (SectionId::Integrations, "Add integrations", integrations, PickerKind::Integrations, false),
                    (SectionId::Schedules, "Add schedule", schedules, PickerKind::Integrations, true),
                ] {
                    Section { key: "{id.slug()}", prefix: prefix.clone(), id, summary: summary(id), changed: false,
                        AttachmentList { add_label, items, agent_id: model.agent_id.clone(), disabled: blocked, on_intent,
                            on_add: move |_| open_picker(kind, only_schedules), }
                    }
                }
                Section { prefix: prefix.clone(), id: SectionId::Advanced, summary: None, changed: changed(SectionId::Advanced),
                    for scout in Scout::ALL {
                        h4 { class: "loadout-subheading", "{scout.label()}" }
                        ModelFields {
                            prefix: format!("{prefix}-{}-scout", scout.slug()),
                            model: model.scouts[scout].clone(), disabled: blocked,
                            scout: true,
                            on_model: move |v| on_intent.call(LoadoutIntent::ScoutModel(scout, v)),
                            on_effort: move |v| on_intent.call(LoadoutIntent::ScoutEffort(scout, v)),
                        }
                    }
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
        if let Some(picker) = model.picker.clone() {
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
    #[props(default)] scout: bool,
) -> Element {
    let (mode, selected) = match &model.selection {
        ModelSelection::Inherit => ("default", String::new()),
        ModelSelection::Chat => ("chat", String::new()),
        ModelSelection::Tier(id) => ("tier", id.clone()),
        ModelSelection::Direct(id) => ("direct", id.clone()),
    };
    let first_tier = model.tiers.first().map(|c| c.id.clone());
    let first_config = model.configurations.first().map(|c| c.id.clone());
    let mut modes = if scout {
        choices(&[
            ("default", "Global – inherited"),
            ("chat", "Identical to chat"),
        ])
    } else {
        choices(&[("default", "Canvas default")])
    };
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
    rsx! {
        SelectField { id: format!("{prefix}-mode"), label: "Model selection", value: mode, options: modes, disabled,
            onchange: move |v: String| match v.as_str() {
                "default" => on_model.call(ModelSelection::Inherit),
                "chat" if scout => on_model.call(ModelSelection::Chat),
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
                    if matches!(item.kind, EditorKind::Skill | EditorKind::Http) { ActionButton { label: format!("Edit {}", item.name),
                        onclick: {
                            let request = EditorRequest { kind: item.kind, item_id: item.id.clone(), agent_id: Some(agent_id.clone()) };
                            move |_| on_intent.call(LoadoutIntent::Edit(request.clone()))
                        }, }
                    }
                    ActionButton { label: format!("Remove {}", item.name), disabled,
                        onclick: move |_| on_intent.call(LoadoutIntent::Remove { kind: item.kind, item_id: item.id.clone() }), }
                }
            }
        }
        div { class: "loadout-add-row",
            ActionButton { label: add_label, disabled, onclick: move |_| on_add.call(()), }
        }
    }
}

#[component]
pub(super) fn Picker(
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
    let needle = picker.query.trim().to_lowercase();
    let shown: Vec<_> = picker
        .available
        .iter()
        .filter(|item| {
            format!("{} {}", item.name, item.detail)
                .to_lowercase()
                .contains(&needle)
                && (picker.kind == PickerKind::Skills || is_schedule(item) == schedules)
        })
        .collect();
    rsx! {
        DialogFrame { id: format!("{prefix}-picker"), title, class: "loadout-dialog",
            on_close: move |_| on_intent.call(LoadoutIntent::ClosePicker),
            div { class: "loadout-editor-body",
                TextField { id: format!("{prefix}-search"), label: "Search available items", value: picker.query.clone(), disabled: false,
                    on_input: move |v| on_intent.call(LoadoutIntent::SearchPicker(v)), }
                if picker.loading { p { role: "status", "Loading available items…" } }
                else if let Some(error) = picker.error.clone() { p { role: "alert", class: "ui-error", "{error}" } }
                else {
                    if shown.is_empty() { p { role: "status", "No matching items" } }
                    for item in shown {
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
