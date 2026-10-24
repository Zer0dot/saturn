use super::fields::{choices, SelectField, TextField};
use super::*;
use crate::ui::{
    ActionButton, ButtonTone, DialogFrame, EditorState, Feedback, FeedbackState, ToggleField,
};
use dioxus::prelude::*;

#[component]
pub fn SharedEditor(
    model: SharedEditorModel,
    on_intent: EventHandler<EditorIntent>,
    #[props(default = true)] allow_agent_variant: bool,
    #[props(default = true)] allow_response_settings: bool,
    #[props(default = true)] allow_supporting_file_edit: bool,
    #[props(default)] http_auth_kinds: Option<Vec<String>>,
    #[props(default)] allow_http_test: bool,
    #[props(default = true)] allow_credential_management: bool,
) -> Element {
    let prefix = model.instance_id.clone();
    let blocked = model.blocked();
    let issues = model.draft.validate();
    let feedback = match &model.state {
        EditorState::Ready => FeedbackState::Idle,
        EditorState::Saving => FeedbackState::Saving,
        EditorState::Saved => FeedbackState::Saved,
        EditorState::Failed(error) => FeedbackState::Error(error.clone()),
        EditorState::Conflict => FeedbackState::Error(
            "Changed elsewhere. Draft kept. Reset to load current content.".into(),
        ),
    };
    let is_skill = model.draft.kind() == crate::surfaces::EditorKind::Skill;
    let associations = model.associations.join(", ");
    let title = format!(
        "{} {}",
        if model.mode == CommitMode::Create {
            "Create"
        } else {
            "Edit"
        },
        model.title
    );
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-loadout.css") }
        DialogFrame { id: format!("{prefix}-dialog"), title, class: "loadout-dialog",
            on_close: move |_| on_intent.call(EditorIntent::RequestClose),
            div { class: "loadout-editor-body", aria_busy: model.loading.to_string(),
                div { class: "loadout-editor-context",
                    span { class: "loadout-badge", if is_skill { "Shared skill" } else if model.scope == EditScope::Shared { "Shared integration" } else { "Independent agent variant" } }
                    if model.readonly { span { class: "loadout-badge", "Read only" } }
                    if !model.associations.is_empty() { p { class: "ui-secondary", "Attached to {associations}" } }
                }
                if model.loading { p { role: "status", "Loading editor…" } }
                else {
                    if allow_agent_variant && !is_skill && model.mode == CommitMode::Edit && model.request.agent_id.is_some() && model.baseline_scope != EditScope::AgentVariant {
                        SelectField { id: format!("{prefix}-scope"), label: "Apply changes to",
                            value: if model.scope == EditScope::Shared { "shared" } else { "agent" }, disabled: blocked,
                            options: choices(&[("shared", "Shared definition · all attached agents"), ("agent", "This agent · independent variant")]),
                            onchange: move |v: String| on_intent.call(EditorIntent::Scope(if v == "agent" { EditScope::AgentVariant } else { EditScope::Shared })), }
                        if model.scope == EditScope::AgentVariant {
                            p { class: "ui-secondary", "Replaces this agent’s attachment. Later shared edits won’t affect it." }
                            if model.credentials != CredentialStatus::NotRequired { p { class: "ui-secondary", "Credential access is verified separately; secrets aren’t copied." } }
                        }
                    }
                    if model.request.kind == crate::surfaces::EditorKind::Webhook {
                        p { class: "ui-secondary", "Webhook details are read only. Use the integrations inventory to inspect or remove this definition." }
                    } else if model.request.kind != model.draft.kind() {
                        p { role: "alert", class: "ui-error", "Editor destination does not match this draft." }
                    } else {
                        match model.draft.clone() {
                            EditorDraft::Skill(draft) => rsx! { SkillForm { prefix: prefix.clone(), draft, disabled: blocked, allow_supporting_file_edit, on_intent } },
                            EditorDraft::Http(draft) => rsx! { HttpForm { prefix: prefix.clone(), draft, disabled: blocked, editing: model.mode == CommitMode::Edit, allow_response_settings, http_auth_kinds: http_auth_kinds.clone(), on_intent } },
                            EditorDraft::Mcp(draft) => rsx! { McpForm { prefix: prefix.clone(), draft, disabled: blocked, on_intent } },
                            EditorDraft::Schedule(draft) => rsx! { ScheduleForm { prefix: prefix.clone(), draft, disabled: blocked, on_intent } },
                            EditorDraft::Watcher(draft) => rsx! { WatcherForm { prefix: prefix.clone(), draft, disabled: blocked, on_intent } },
                        }
                    }
                    if !is_skill {
                        section { class: "loadout-credentials", aria_label: "Protected credentials",
                            h3 { "Protected credentials" }
                            p { "{model.credentials.label()}" }
                            if model.credentials != CredentialStatus::NotRequired {
                                ActionButton { label: "Manage protected credentials", disabled: blocked || !allow_credential_management || model.credentials == CredentialStatus::Unavailable,
                                    onclick: move |_| on_intent.call(EditorIntent::RequestProtectedCredentials), }
                            }
                        }
                    }
                    if let Some(status) = &model.connection_status { p { class: "ui-secondary", "{status}" } }
                    if let Some(next) = &model.next_fire { p { class: "ui-secondary", "Next fire: {next}" } }
                    if model.mode == CommitMode::Create && matches!(model.draft, EditorDraft::Schedule(_) | EditorDraft::Watcher(_)) {
                        p { class: "loadout-active-note", "Starts active after creation." }
                    }
                    if !issues.is_empty() {
                        section { class: "loadout-validation", aria_label: "Validation", aria_live: "polite",
                            ul { for issue in issues { li { "{issue.field}: {issue.message}" } } }
                        }
                    }
                }
            }
            footer { class: "loadout-editor-footer",
                if model.confirm_discard {
                    div { class: "loadout-close-guard", role: "alert",
                        strong { "Discard unapplied changes?" }
                        div { class: "ui-actions",
                            ActionButton { label: "Keep editing", onclick: move |_| on_intent.call(EditorIntent::KeepEditing) }
                            ActionButton { label: "Discard changes", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(EditorIntent::DiscardAndClose) }
                        }
                    }
                } else {
                    Feedback { state: feedback }
                    div { class: "ui-actions",
                        if allow_http_test && model.request.kind == crate::surfaces::EditorKind::Http && model.mode == CommitMode::Edit {
                            ActionButton { label: "Test saved HTTP definition", disabled: blocked || model.dirty(), onclick: move |_| on_intent.call(EditorIntent::TestHttp) }
                        }
                        ActionButton { label: "Cancel", disabled: model.state.is_busy(), onclick: move |_| on_intent.call(EditorIntent::RequestClose) }
                        ActionButton { label: "Reset", disabled: (!model.dirty() && model.state != EditorState::Conflict) || blocked, onclick: move |_| on_intent.call(EditorIntent::Reset) }
                        ActionButton { label: if model.state.is_busy() { "Applying…" } else if model.mode == CommitMode::Create { "Create" } else { "Apply" },
                            tone: ButtonTone::Primary, busy: model.state.is_busy(), disabled: !model.can_apply(),
                            onclick: move |_| on_intent.call(EditorIntent::Apply) }
                    }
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
    #[props(default = true)] allow_agent_variant: bool,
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
    allow_supporting_file_edit: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! {
        EditField { prefix: prefix.clone(), field: EditorField::Body, label: "Main instructions", value: draft.body, disabled, multiline: true, on_intent }
        section { class: "loadout-support-files", aria_label: "Supporting files",
            div { class: "loadout-section-heading", h3 { "Supporting files" }
                if allow_supporting_file_edit {
                    ActionButton { label: "Add supporting file", disabled, onclick: move |_| on_intent.call(EditorIntent::AddFile) }
                }
            }
            for (index, file) in draft.files.into_iter().enumerate() {
                div { class: "loadout-file", key: "{index}",
                    if allow_supporting_file_edit {
                    TextField { id: format!("{prefix}-file-{index}-path"), label: format!("File {} path", index + 1), value: file.path, disabled,
                        on_input: move |v| on_intent.call(EditorIntent::FilePath(index, v)), }
                    TextField { id: format!("{prefix}-file-{index}-content"), label: format!("File {} content", index + 1), value: file.content, disabled, multiline: true,
                        on_input: move |v| on_intent.call(EditorIntent::FileContent(index, v)), }
                    ActionButton { label: format!("Remove file {}", index + 1), disabled,
                        onclick: move |_| on_intent.call(EditorIntent::RemoveFile(index)), }
                    } else {
                        h4 { "{file.path}" }
                        pre { "{file.content}" }
                    }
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
    allow_response_settings: bool,
    http_auth_kinds: Option<Vec<String>>,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    let auth_kinds = choices(&[
        ("none", "None"),
        ("bearer", "Bearer"),
        ("bot", "Bot"),
        ("api_key", "API key"),
        ("basic", "Basic"),
        ("url_inline", "URL inline · existing credential"),
    ])
    .into_iter()
    .filter(|kind| {
        http_auth_kinds
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&kind.id))
    })
    .collect();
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
        if allow_response_settings { details { class: "loadout-advanced", summary { "Response policy" }
            EditSelect { prefix: prefix.clone(), field: EditorField::ResponseMode, label: "Response mode", value: draft.response_mode,
                options: choices(&[("inline", "Inline"), ("private_artifact", "Private artifact · owner-bound")]), disabled, on_intent }
            EditField { prefix, field: EditorField::MaxResponseBytes, label: "Response limit (bytes)", value: draft.max_response_bytes, disabled, input_type: "number", on_intent }
        } }
    }
}

#[component]
fn McpForm(
    prefix: String,
    draft: McpDraft,
    disabled: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! {
        p { class: "loadout-badge", "MCP · stdio" }
        EditField { prefix: prefix.clone(), field: EditorField::Name, label: "Name", value: draft.name, disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Command, label: "Executable", value: draft.command, disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Arguments, label: "Arguments (JSON array)", value: draft.arguments, disabled, multiline: true, on_intent }
        EditField { prefix, field: EditorField::CredentialNames, label: "Credential environment names · one per line", value: draft.credential_names, disabled, multiline: true, on_intent }
    }
}

#[component]
fn ScheduleForm(
    prefix: String,
    draft: ScheduleDraft,
    disabled: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    let timing = match draft.timing {
        ScheduleTiming::Once => "once",
        ScheduleTiming::Repeat => "repeat",
        ScheduleTiming::UtcCron => "cron",
    };
    rsx! {
        EditField { prefix: prefix.clone(), field: EditorField::Name, label: "Name", value: draft.name, disabled, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Message, label: "Message on fire", value: draft.message, disabled, multiline: true, on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Target, label: "Target agent ID", value: draft.target, disabled, on_intent }
        ToggleField { id: format!("{prefix}-ephemeral"), label: "Run in a fresh fork", checked: draft.ephemeral, disabled,
            onchange: move |v| on_intent.call(EditorIntent::Ephemeral(v)), }
        SelectField { id: format!("{prefix}-timing"), label: "Timing", value: timing, disabled,
            options: choices(&[("once", "Once · local time"), ("repeat", "Repeat · local time"), ("cron", "Advanced · UTC cron")]),
            onchange: move |v: String| on_intent.call(EditorIntent::Timing(match v.as_str() { "repeat" => ScheduleTiming::Repeat, "cron" => ScheduleTiming::UtcCron, _ => ScheduleTiming::Once })), }
        if draft.timing == ScheduleTiming::UtcCron {
            EditField { prefix: prefix.clone(), field: EditorField::UtcCron, label: "UTC cron · six fields", value: draft.utc_cron, disabled, on_intent }
        } else {
            if draft.timing == ScheduleTiming::Once {
                EditField { prefix: prefix.clone(), field: EditorField::LocalDateTime, label: "Local date and time", value: draft.local_datetime, disabled, input_type: "datetime-local", on_intent }
            } else {
                EditSelect { prefix: prefix.clone(), field: EditorField::Repeat, label: "Repeat", value: draft.repeat,
                    options: choices(&[("daily", "Every day"), ("weekdays", "Weekdays"), ("weekly-monday", "Every Monday"), ("monthly-first", "First day of each month")]), disabled, on_intent }
                EditField { prefix: prefix.clone(), field: EditorField::LocalTime, label: "Local time", value: draft.local_time, disabled, input_type: "time", on_intent }
            }
            EditField { prefix, field: EditorField::Timezone, label: "Timezone (IANA)", value: draft.timezone, disabled, on_intent }
        }
    }
}

#[component]
fn WatcherForm(
    prefix: String,
    draft: WatcherDraft,
    disabled: bool,
    on_intent: EventHandler<EditorIntent>,
) -> Element {
    rsx! {
        EditField { prefix: prefix.clone(), field: EditorField::Name, label: "Name", value: draft.name, disabled, on_intent }
        if draft.http_poll { p { class: "ui-secondary", "Catalog HTTP polling · no shell command" } }
        else { EditField { prefix: prefix.clone(), field: EditorField::Command, label: "Poll command", value: draft.poll_command, disabled, multiline: true, on_intent } }
        EditField { prefix: prefix.clone(), field: EditorField::Interval, label: "Interval seconds · 0 is continuous", value: draft.interval_seconds, disabled, input_type: "number", on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::Timeout, label: "Poll timeout seconds", value: draft.timeout_seconds, disabled, input_type: "number", on_intent }
        EditField { prefix: prefix.clone(), field: EditorField::OnFireMessage, label: "On-fire message", value: draft.on_fire_message, disabled, multiline: true, on_intent }
        ToggleField { id: format!("{prefix}-ephemeral"), label: "Fire in a fresh fork", checked: draft.ephemeral, disabled,
            onchange: move |v| on_intent.call(EditorIntent::Ephemeral(v)), }
        EditField { prefix, field: EditorField::CredentialNames, label: "Credential environment names · one per line", value: draft.credential_names, disabled, multiline: true, on_intent }
    }
}
