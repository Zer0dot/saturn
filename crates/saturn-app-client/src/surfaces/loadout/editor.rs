use super::fields::{choices, SelectField, TextField};
use super::*;
use crate::surfaces::EditorKind;
use crate::ui::{ActionButton, ButtonTone, DialogFrame, EditorState, Feedback, FeedbackState};
use dioxus::prelude::*;

#[component]
pub fn SharedEditor(model: SharedEditorModel, on_intent: EventHandler<EditorIntent>) -> Element {
    let prefix = model.instance_id.clone();
    let blocked = model.blocked();
    let issues = model.draft.validate();
    let feedback = match &model.state {
        EditorState::Conflict => FeedbackState::Error(
            "Changed elsewhere. Draft kept. Reset to load current content.".into(),
        ),
        state => state.feedback(),
    };
    let is_skill = model.draft.kind() == EditorKind::Skill;
    let associations = model.associations.join(", ");
    let create = model.mode == CommitMode::Create;
    let title = format!("{} {}", if create { "Create" } else { "Edit" }, model.title);
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-loadout.css") }
        DialogFrame { id: format!("{prefix}-dialog"), title, class: "loadout-dialog",
            on_close: move |_| on_intent.call(EditorIntent::RequestClose),
            div { class: "loadout-editor-body", aria_busy: model.loading.to_string(),
                div { class: "loadout-editor-context",
                    span { class: "loadout-badge", if is_skill { "Shared skill" } else { "Shared integration" } }
                    if model.readonly { span { class: "loadout-badge", "Read only" } }
                    if !model.associations.is_empty() { p { class: "ui-secondary", "Attached to {associations}" } }
                }
                if model.loading { p { role: "status", "Loading editor…" } }
                else {
                    match model.draft.clone() {
                        EditorDraft::Skill(draft) => rsx! { SkillForm { prefix: prefix.clone(), draft, disabled: blocked, on_intent } },
                        EditorDraft::Http(draft) => rsx! { HttpForm { prefix: prefix.clone(), draft, disabled: blocked, editing: !create, on_intent } },
                    }
                    if !is_skill {
                        section { class: "loadout-credentials", aria_label: "Protected credentials",
                            h3 { "Protected credentials" }
                            p { "{model.credentials.label()}" }
                            if model.credentials != CredentialStatus::NotRequired {
                                ActionButton { label: "Manage protected credentials", disabled: true, onclick: |_| {} }
                            }
                        }
                    }
                    if let Some(status) = &model.connection_status { p { class: "ui-secondary", "{status}" } }
                    if !issues.is_empty() {
                        section { class: "loadout-validation", aria_label: "Validation", aria_live: "polite",
                            ul { for issue in issues { li { "{issue.field}: {issue.message}" } } }
                        }
                    }
                }
            }
            footer { class: "loadout-editor-footer",
                Feedback { state: feedback }
                div { class: "ui-actions",
                    if !is_skill && !create {
                        ActionButton { label: "Test saved HTTP definition", disabled: blocked || model.dirty(), onclick: move |_| on_intent.call(EditorIntent::TestHttp) }
                    }
                    ActionButton { label: "Cancel", disabled: model.state.is_busy(), onclick: move |_| on_intent.call(EditorIntent::RequestClose) }
                    ActionButton { label: "Reset", disabled: (!model.dirty() && model.state != EditorState::Conflict) || blocked, onclick: move |_| on_intent.call(EditorIntent::Reset) }
                    ActionButton { label: if model.state.is_busy() { "Applying…" } else if create { "Create" } else { "Apply" },
                        tone: ButtonTone::Primary, busy: model.state.is_busy(), disabled: !model.can_apply(),
                        onclick: move |_| on_intent.call(EditorIntent::Apply) }
                }
            }
        }
    }
}

#[component]
fn EditField(
    prefix: String,
    field: EditorField,
    label: String,
    value: String,
    disabled: bool,
    #[props(default)] multiline: bool,
    #[props(default = "text".into())] input_type: String,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! { TextField { id: format!("{prefix}-{field:?}"), label, value, disabled, multiline, input_type,
    on_input: move |v| on_intent.call(EditorIntent::Field(field, v)), } }
}

#[component]
fn EditSelect(
    prefix: String,
    field: EditorField,
    label: String,
    value: String,
    options: Vec<Choice>,
    disabled: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! { SelectField { id: format!("{prefix}-{field:?}"), label, value, options, disabled,
    onchange: move |v| on_intent.call(EditorIntent::Field(field, v)), } }
}

#[component]
fn SkillForm(
    prefix: String,
    draft: SkillDraft,
    disabled: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! {
        EditField { prefix, field: EditorField::Body, label: "Main instructions", value: draft.body, disabled, multiline: true, on_intent }
        section { class: "loadout-support-files", aria_label: "Supporting files",
            div { class: "loadout-section-heading", h3 { "Supporting files" } }
            for (index, file) in draft.files.into_iter().enumerate() {
                div { class: "loadout-file", key: "{index}",
                    h4 { "{file.path}" }
                    pre { "{file.content}" }
                }
            }
        }
    }
}

#[component]
fn HttpForm(
    prefix: String,
    draft: HttpDraft,
    disabled: bool,
    editing: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    let mut auth_kinds = choices(&[
        ("none", "None"),
        ("bearer", "Bearer"),
        ("bot", "Bot"),
        ("api_key", "API key"),
        ("basic", "Basic"),
        ("url_inline", "URL inline · existing credential"),
    ]);
    if !editing {
        auth_kinds.pop();
    }
    rsx! {
        EditField { prefix: prefix.clone(), field: EditorField::Name, label: "Name", value: draft.name, disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Url, label: "URL", value: draft.url, disabled, input_type: "url", on_intent }
        EditSelect { prefix: prefix.clone(), field: EditorField::Method, label: "Method", value: draft.method,
            options: choices(&[("GET", "GET"), ("POST", "POST"), ("PUT", "PUT"), ("PATCH", "PATCH"), ("DELETE", "DELETE")]), disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::ToolName, label: "Tool name", value: draft.tool_name, disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Description, label: "Tool description", value: draft.description, disabled, multiline: true, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Headers, label: "Non-secret headers (JSON)", value: draft.headers, disabled, multiline: true, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::BodySchema, label: "Body schema (JSON)", value: draft.body_schema, disabled, multiline: true, on_intent }
        EditSelect { prefix: prefix.clone(), field: EditorField::AuthKind, label: "Authentication", value: draft.auth_kind,
            options: auth_kinds, disabled: disabled || editing, on_intent }
        if editing { p { class: "ui-secondary", "Authentication kind is fixed for this definition." } }
        details { class: "loadout-advanced", summary { "Response policy" }
            EditSelect { prefix: prefix.clone(), field: EditorField::ResponseMode, label: "Response mode", value: draft.response_mode,
                options: choices(&[("inline", "Inline"), ("private_artifact", "Private artifact · owner-bound")]), disabled, on_intent }
            EditField { prefix, field: EditorField::MaxResponseBytes, label: "Response limit (bytes)", value: draft.max_response_bytes, disabled, input_type: "number", on_intent }
        }
    }
}
