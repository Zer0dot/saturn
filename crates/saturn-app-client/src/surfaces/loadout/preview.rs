//! In-memory visual fixtures; no runtime, storage or credential adapters.

use super::fields::{choices, SelectField};
use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{ActionButton, EditorState, FeedbackState};
use dioxus::prelude::*;
use std::collections::BTreeMap;

fn model_controls() -> ModelControls {
    ModelControls {
        selection: ModelSelection::CanvasDefault,
        tiers: choices(&[
            ("balanced-fixture", "Balanced · fixture tier"),
            ("deep-fixture", "Deep work · fixture tier"),
        ]),
        configurations: choices(&[("configuration-fixture", "Example model configuration")]),
        effective: "Canvas default · Balanced (fixture)".into(),
        effort: EffortSelection::Inherit,
        efforts: choices(&[("off", "Off · explicit"), ("low", "Low"), ("high", "High")]),
        inherited_effort: "tier effort".into(),
        fallback: FallbackSelection::CanvasDefault,
    }
}

fn catalogue() -> Vec<AttachedItem> {
    [
        (
            "skill-brief",
            "Research brief",
            "Main instructions + reference notes",
            EditorKind::Skill,
            true,
        ),
        (
            "skill-review",
            "Review checklist",
            "Shared review guidance",
            EditorKind::Skill,
            false,
        ),
        (
            "http-fixture",
            "Example HTTP",
            "HTTP · configured, not tested",
            EditorKind::Http,
            false,
        ),
        (
            "mcp-fixture",
            "Example MCP",
            "MCP · pending credentials",
            EditorKind::Mcp,
            false,
        ),
        (
            "schedule-fixture",
            "Morning review",
            "Schedule · local-time repeat",
            EditorKind::Schedule,
            false,
        ),
        (
            "watcher-fixture",
            "Example watcher",
            "Watcher · continuous poll",
            EditorKind::Watcher,
            false,
        ),
    ]
    .into_iter()
    .map(|(id, name, detail, kind, human_pinned)| AttachedItem {
        id: id.into(),
        name: name.into(),
        detail: detail.into(),
        kind,
        human_pinned,
        paused: false,
    })
    .collect()
}

pub fn fixture_loadout(agent: &str) -> LoadoutModel {
    let items = catalogue();
    LoadoutModel {
        instance_id: format!("loadout-{agent}"),
        agent_id: agent.into(),
        name: if agent == "atlas-fixture" {
            "Atlas"
        } else {
            "Lyra"
        }
        .into(),
        role: "Research and synthesis".into(),
        model: model_controls(),
        scout: model_controls(),
        instructions: "Be precise about evidence and uncertainty.".into(),
        saved_instructions: "Be precise about evidence and uncertainty.".into(),
        instruction_state: EditorState::Ready,
        skills: items[..1].to_vec(),
        integrations: items[2..].to_vec(),
        keep_workspace: true,
        workspace_status: "Protected by Keep workspace".into(),
        readonly: false,
        saving: false,
        loading: false,
        feedback: FeedbackState::Idle,
        picker: None,
        changed: ChangedSections::default(),
    }
}

#[derive(Clone)]
pub struct LoadoutFixture {
    pub selected: String,
    pub agents: BTreeMap<String, LoadoutModel>,
    pub editor: Option<EditorRequest>,
    definitions: BTreeMap<String, SharedEditorModel>,
}

impl Default for LoadoutFixture {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadoutFixture {
    pub fn new() -> Self {
        Self {
            selected: "atlas-fixture".into(),
            agents: ["atlas-fixture", "lyra-fixture"]
                .into_iter()
                .map(|id| (id.into(), fixture_loadout(id)))
                .collect(),
            editor: None,
            definitions: BTreeMap::new(),
        }
    }

    pub fn editor_model(&self, request: &EditorRequest) -> SharedEditorModel {
        let mut model = self
            .definitions
            .get(&request.item_id)
            .cloned()
            .unwrap_or_else(|| fixture_editor(request.clone()));
        model.request = request.clone();
        model.instance_id = format!(
            "editor-{}-{}",
            request.item_id,
            request.agent_id.as_deref().unwrap_or("shared")
        );
        model.state = EditorState::Ready;
        model
    }

    pub fn save_editor(&mut self, mut model: SharedEditorModel) {
        if model.scope == EditScope::AgentVariant
            && !model.request.item_id.contains("-independent-")
        {
            if let Some(agent_id) = &model.request.agent_id {
                let new_id = format!("{}-independent-{}", model.request.item_id, agent_id);
                if let Some(agent) = self.agents.get_mut(agent_id) {
                    if let Some(item) = agent
                        .integrations
                        .iter_mut()
                        .find(|item| item.id == model.request.item_id)
                    {
                        item.id = new_id.clone();
                        item.detail = "Independent variant · shared definition unchanged".into();
                    }
                }
                model.request.item_id = new_id;
            }
        }
        model.state = EditorState::Ready;
        self.definitions
            .insert(model.request.item_id.clone(), model);
    }

    pub fn intent(&mut self, intent: LoadoutIntent, outcome: &str) {
        if let LoadoutIntent::Edit(request) = intent {
            self.editor = Some(request);
            return;
        }
        let Some(model) = self.agents.get_mut(&self.selected) else {
            return;
        };
        match intent {
            LoadoutIntent::ClosePicker => {
                model.picker = None;
                return;
            }
            LoadoutIntent::SearchPicker(query) => {
                if let Some(picker) = &mut model.picker {
                    picker.query = query;
                }
                return;
            }
            _ => {}
        }
        if model.readonly || model.loading {
            return;
        }
        match intent {
            LoadoutIntent::Name(v) => model.name = v,
            LoadoutIntent::Role(v) => model.role = v,
            LoadoutIntent::Model(v) => {
                model.model.effective = selection_label(&v);
                model.model.selection = v;
            }
            LoadoutIntent::Effort(v) => model.model.effort = v,
            LoadoutIntent::Fallback(v) => model.model.fallback = v,
            LoadoutIntent::ScoutModel(v) => {
                model.scout.effective = selection_label(&v);
                model.scout.selection = v;
            }
            LoadoutIntent::ScoutEffort(v) => model.scout.effort = v,
            LoadoutIntent::ScoutFallback(v) => model.scout.fallback = v,
            LoadoutIntent::Instructions(v) if !model.instruction_state.is_busy() => {
                model.instructions = v;
                if model.instruction_state != EditorState::Conflict {
                    model.instruction_state = EditorState::Ready;
                }
            }
            LoadoutIntent::ApplyInstructions
                if model.instruction_state != EditorState::Conflict
                    && !model.instruction_state.is_busy() =>
            {
                if model.instructions == model.saved_instructions {
                    return;
                }
                model.instruction_state = outcome_state(outcome);
                if model.instruction_state == EditorState::Saved {
                    model.saved_instructions = model.instructions.clone();
                }
            }
            LoadoutIntent::ResetInstructions if !model.instruction_state.is_busy() => {
                model.instructions = model.saved_instructions.clone();
                model.instruction_state = EditorState::Ready;
            }
            LoadoutIntent::KeepWorkspace(v) => {
                model.keep_workspace = v;
                model.workspace_status = if v {
                    "Protected by Keep workspace"
                } else {
                    "Canvas workspace cleanup policy applies"
                }
                .into();
            }
            LoadoutIntent::OpenPicker(kind) => {
                let attached = if kind == PickerKind::Skills {
                    &model.skills
                } else {
                    &model.integrations
                };
                model.picker = Some(AttachmentPicker {
                    kind,
                    query: String::new(),
                    loading: false,
                    error: None,
                    available: catalogue()
                        .into_iter()
                        .filter(|item| {
                            (item.kind == EditorKind::Skill) == (kind == PickerKind::Skills)
                                && !attached.iter().any(|a| a.id == item.id)
                        })
                        .collect(),
                });
            }
            LoadoutIntent::Attach(id) => {
                if let Some(item) = model
                    .picker
                    .as_ref()
                    .and_then(|p| p.available.iter().find(|item| item.id == id))
                    .cloned()
                {
                    let list = if item.kind == EditorKind::Skill {
                        &mut model.skills
                    } else {
                        &mut model.integrations
                    };
                    if !list.iter().any(|a| a.id == item.id) {
                        list.push(item);
                    }
                    model.picker = None;
                }
            }
            LoadoutIntent::Remove { kind, item_id } => {
                let list = if kind == EditorKind::Skill {
                    &mut model.skills
                } else {
                    &mut model.integrations
                };
                list.retain(|item| item.id != item_id);
            }
            _ => return,
        }
        // Instruction drafts do not masquerade as committed ordinary-field changes.
        model.feedback = FeedbackState::Idle;
    }
}

fn selection_label(selection: &ModelSelection) -> String {
    match selection {
        ModelSelection::CanvasDefault => "Canvas default · Balanced (fixture)".into(),
        ModelSelection::Tier(id) => format!("Explicit tier · {id} (fixture)"),
        ModelSelection::Direct(id) => format!("Direct configuration · {id} (fixture)"),
    }
}

fn outcome_state(outcome: &str) -> EditorState {
    match outcome {
        "failure" => EditorState::Failed("Fixture save failed. Draft kept.".into()),
        "conflict" => EditorState::Conflict,
        "saving" => EditorState::Saving,
        _ => EditorState::Saved,
    }
}

#[component]
pub fn LoadoutPreview() -> Element {
    let mut fixture = use_signal(LoadoutFixture::new);
    let mut outcome = use_signal(|| "success".to_string());
    let mut view = use_signal(|| "ready".to_string());
    let snapshot = fixture();
    let mut model = snapshot.agents[&snapshot.selected].clone();
    model.readonly = view() == "readonly";
    model.loading = view() == "loading";
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-loadout.css") }
        section { class: "loadout-fixture", aria_label: "Loadout fixture",
            h2 { "Loadout playground" }
            p { class: "ui-secondary", "Local fixtures only · no runtime, persistence or secret collection" }
            div { class: "loadout-fixture-controls",
                SelectField { id: "loadout-fixture-agent", label: "Fixture agent", value: snapshot.selected.clone(),
                    options: choices(&[("atlas-fixture", "Atlas"), ("lyra-fixture", "Lyra")]), disabled: false,
                    onchange: move |v| fixture.write().selected = v, }
                OutcomePicker { prefix: "loadout-fixture", value: outcome(), onchange: move |v| outcome.set(v) }
                SelectField { id: "loadout-fixture-state", label: "Fixture view", value: view(),
                    options: choices(&[("ready", "Ready"), ("readonly", "Read only"), ("loading", "Loading")]), disabled: false,
                    onchange: move |v| view.set(v), }
            }
            div { class: "loadout-fixture-panel",
                LoadoutView { model,
                    on_intent: move |intent| {
                        let mut data = fixture.write();
                        if view() == "readonly" && !matches!(intent, LoadoutIntent::Edit(_) | LoadoutIntent::ClosePicker) { return; }
                        data.intent(intent, &outcome());
                    }, }
            }
            if let Some(request) = snapshot.editor.clone() {
                EditorSession { key: "{request.item_id}-{request.agent_id:?}",
                    initial_model: snapshot.editor_model(&request), outcome: outcome(), readonly: view() == "readonly",
                    on_applied: move |model| fixture.write().save_editor(model),
                    on_closed: move |_| fixture.write().editor = None, }
            }
        }
    }
}

#[component]
fn OutcomePicker(prefix: String, value: String, onchange: EventHandler<String>) -> Element {
    rsx! { SelectField { id: format!("{prefix}-outcome"), label: "Fixture save outcome", value, disabled: false,
    options: choices(&[("success", "Success"), ("failure", "Failure · retain draft"), ("conflict", "Conflict · retain draft"), ("saving", "Saving · reload to reset")]), onchange } }
}

pub fn fixture_editor(request: EditorRequest) -> SharedEditorModel {
    let (title, draft, credentials, status) = match request.kind {
        EditorKind::Skill => (
            "Research brief",
            EditorDraft::Skill(SkillDraft {
                body: "Summarize primary sources. Separate findings from assumptions.".into(),
                files: vec![SupportFile {
                    path: "reference/notes.md".into(),
                    content: "Record source dates and unresolved questions.".into(),
                }],
            }),
            CredentialStatus::NotRequired,
            None,
        ),
        EditorKind::Webhook => (
            "Webhook · read only",
            EditorDraft::Http(HttpDraft {
                name: String::new(),
                url: String::new(),
                method: "GET".into(),
                headers: "{}".into(),
                body_schema: "{}".into(),
                tool_name: String::new(),
                description: String::new(),
                auth_kind: "none".into(),
                response_mode: "inline".into(),
                max_response_bytes: "2097152".into(),
            }),
            CredentialStatus::Unavailable,
            Some("Webhook authoring is unavailable in this editor".into()),
        ),
        EditorKind::Http => (
            "Example HTTP",
            EditorDraft::Http(HttpDraft {
                name: "Example HTTP".into(),
                url: "https://example.invalid/data".into(),
                method: "GET".into(),
                headers: "{}".into(),
                body_schema: "{}".into(),
                tool_name: "example_http".into(),
                description: "A local form fixture; never invoked.".into(),
                auth_kind: "bearer".into(),
                response_mode: "inline".into(),
                max_response_bytes: "2097152".into(),
            }),
            CredentialStatus::Configured,
            Some("Configuration fixture · connection not tested".into()),
        ),
        EditorKind::Mcp => (
            "Example MCP",
            EditorDraft::Mcp(McpDraft {
                name: "example-mcp".into(),
                command: "fixture-executable".into(),
                arguments: "[]".into(),
                credential_names: "EXAMPLE_TOKEN".into(),
            }),
            CredentialStatus::Pending,
            Some("Pending credentials · not connected".into()),
        ),
        EditorKind::Schedule => (
            "Morning review",
            EditorDraft::Schedule(ScheduleDraft {
                name: "Morning review".into(),
                message: "Review pending questions and summarize findings. This is a fixture."
                    .into(),
                target: request
                    .agent_id
                    .clone()
                    .unwrap_or_else(|| "atlas-fixture".into()),
                ephemeral: true,
                timing: ScheduleTiming::Repeat,
                local_datetime: "2026-12-01T09:00".into(),
                local_time: "09:00".into(),
                repeat: "weekdays".into(),
                timezone: "Europe/London".into(),
                utc_cron: "0 0 9 * * 1-5".into(),
            }),
            CredentialStatus::NotRequired,
            Some("Saved definition fixture · no live run data".into()),
        ),
        EditorKind::Watcher => (
            "Example watcher",
            EditorDraft::Watcher(WatcherDraft {
                name: "Example watcher".into(),
                poll_command: "printf ''".into(),
                interval_seconds: "0".into(),
                timeout_seconds: "30".into(),
                on_fire_message: "Inspect the fixture polling result.".into(),
                ephemeral: true,
                credential_names: "EXAMPLE_TOKEN".into(),
                http_poll: false,
            }),
            CredentialStatus::Configured,
            Some("Polling fixture · no live poll data".into()),
        ),
    };
    let display_title = catalogue()
        .into_iter()
        .find(|item| item.id == request.item_id)
        .map(|item| item.name)
        .unwrap_or_else(|| format!("{title} · {}", request.item_id));
    SharedEditorModel {
        instance_id: format!(
            "editor-{}-{}",
            request.item_id,
            request.agent_id.as_deref().unwrap_or("shared")
        ),
        request,
        title: display_title,
        associations: vec!["Atlas".into(), "Lyra".into()],
        baseline: draft.clone(),
        draft,
        scope: EditScope::Shared,
        baseline_scope: EditScope::Shared,
        mode: CommitMode::Edit,
        state: EditorState::Ready,
        readonly: false,
        loading: false,
        confirm_discard: false,
        credentials,
        connection_status: status,
        next_fire: None,
    }
}

#[derive(Clone)]
struct EditorFixture {
    model: SharedEditorModel,
    baseline_credentials: CredentialStatus,
    closed: bool,
}

impl EditorFixture {
    #[cfg(test)]
    fn new(request: EditorRequest) -> Self {
        let model = fixture_editor(request);
        Self {
            baseline_credentials: model.credentials.clone(),
            model,
            closed: false,
        }
    }

    fn intent(&mut self, intent: EditorIntent, outcome: &str) {
        match intent {
            EditorIntent::RequestClose => {
                if self.model.state.is_busy() {
                    return;
                }
                if self.model.dirty() {
                    self.model.confirm_discard = true;
                } else {
                    self.closed = true;
                }
                return;
            }
            EditorIntent::KeepEditing => {
                self.model.confirm_discard = false;
                return;
            }
            EditorIntent::DiscardAndClose => {
                if !self.model.state.is_busy() {
                    self.closed = true;
                }
                return;
            }
            _ => {}
        }
        if self.model.blocked() {
            return;
        }
        let resetting = matches!(intent, EditorIntent::Reset);
        match intent {
            EditorIntent::Field(field, value) => self.model.draft.set_field(field, value),
            EditorIntent::Scope(scope)
                if self.model.request.agent_id.is_some()
                    && self.model.draft.kind() != EditorKind::Skill =>
            {
                self.model.scope = scope;
                if self.model.credentials != CredentialStatus::NotRequired {
                    self.model.credentials = if scope == EditScope::AgentVariant {
                        CredentialStatus::Unavailable
                    } else {
                        self.baseline_credentials.clone()
                    };
                }
            }
            EditorIntent::Timing(timing) => {
                if let EditorDraft::Schedule(draft) = &mut self.model.draft {
                    draft.timing = timing;
                }
            }
            EditorIntent::Ephemeral(value) => match &mut self.model.draft {
                EditorDraft::Schedule(draft) => draft.ephemeral = value,
                EditorDraft::Watcher(draft) => draft.ephemeral = value,
                _ => {}
            },
            EditorIntent::FilePath(index, value) => {
                if let EditorDraft::Skill(draft) = &mut self.model.draft {
                    if let Some(file) = draft.files.get_mut(index) {
                        file.path = value;
                    }
                }
            }
            EditorIntent::FileContent(index, value) => {
                if let EditorDraft::Skill(draft) = &mut self.model.draft {
                    if let Some(file) = draft.files.get_mut(index) {
                        file.content = value;
                    }
                }
            }
            EditorIntent::AddFile => {
                if let EditorDraft::Skill(draft) = &mut self.model.draft {
                    draft.files.push(SupportFile {
                        path: String::new(),
                        content: String::new(),
                    });
                }
            }
            EditorIntent::RemoveFile(index) => {
                if let EditorDraft::Skill(draft) = &mut self.model.draft {
                    if index < draft.files.len() {
                        draft.files.remove(index);
                    }
                }
            }
            EditorIntent::Apply if self.model.can_apply() => {
                self.model.state = outcome_state(outcome);
                if self.model.state == EditorState::Saved {
                    self.model.baseline = self.model.draft.clone();
                    self.model.baseline_scope = self.model.scope;
                    self.baseline_credentials = self.model.credentials.clone();
                    if self.model.scope == EditScope::AgentVariant {
                        self.model.associations =
                            self.model.request.agent_id.iter().cloned().collect();
                    }
                    self.model.mode = CommitMode::Edit;
                }
                return;
            }
            EditorIntent::Reset => {
                self.model.draft = self.model.baseline.clone();
                self.model.scope = self.model.baseline_scope;
                self.model.credentials = self.baseline_credentials.clone();
            }
            EditorIntent::RequestProtectedCredentials => {
                self.model.state = EditorState::Failed(
                    "Protected collection is not connected in this fixture. No secrets requested."
                        .into(),
                );
                return;
            }
            _ => return,
        }
        if self.model.state != EditorState::Conflict {
            self.model.state = EditorState::Ready;
        }
        if resetting {
            self.model.state = EditorState::Ready;
        }
        self.model.confirm_discard = false;
    }
}

#[component]
pub fn EditorSession(
    initial_model: SharedEditorModel,
    outcome: String,
    #[props(default)] readonly: bool,
    #[props(default = "ready".into())] case: String,
    #[props(default)] on_applied: EventHandler<SharedEditorModel>,
    on_closed: EventHandler<()>,
) -> Element {
    let mut fixture = use_signal(move || {
        let mut fixture = EditorFixture {
            baseline_credentials: initial_model.credentials.clone(),
            model: initial_model,
            closed: false,
        };
        fixture.model.readonly = readonly || case == "readonly";
        fixture.model.loading = case == "loading";
        if case == "create" && fixture.model.request.kind != EditorKind::Skill {
            fixture.model.mode = CommitMode::Create;
            fixture.model.credentials = CredentialStatus::Pending;
        }
        if case == "http-poll" {
            if let EditorDraft::Watcher(draft) = &mut fixture.model.draft {
                draft.http_poll = true;
                draft.poll_command.clear();
                fixture.model.baseline = fixture.model.draft.clone();
            }
        }
        fixture.baseline_credentials = fixture.model.credentials.clone();
        fixture
    });
    rsx! { SharedEditor { model: fixture().model,
    on_intent: move |intent| {
        let closed = {
            let mut data = fixture.write();
            let applying = matches!(intent, EditorIntent::Apply) && data.model.can_apply();
            data.intent(intent, &outcome);
            if applying && data.model.state == EditorState::Saved { on_applied.call(data.model.clone()); }
            data.closed
        };
        if closed { on_closed.call(()); }
    }, } }
}

#[component]
pub fn EditorPreview(
    request: EditorRequest,
    #[props(default)] on_close: EventHandler<()>,
) -> Element {
    rsx! { EditorFixturePage { key: "{request.kind:?}-{request.item_id}-{request.agent_id:?}", request, on_close } }
}

#[component]
fn EditorFixturePage(request: EditorRequest, on_close: EventHandler<()>) -> Element {
    let mut saved = use_signal(BTreeMap::<String, SharedEditorModel>::new);
    let initial = saved
        .read()
        .get(&request.item_id)
        .cloned()
        .unwrap_or_else(|| fixture_editor(request.clone()));
    let mut case = use_signal(|| "ready".to_string());
    let mut open = use_signal(|| true);
    let mut outcome = use_signal(|| "success".to_string());
    rsx! {
        section { class: "loadout-fixture", aria_label: "Shared editor fixture",
            h2 { "Shared editor playground" }
            p { class: "ui-secondary", "Local fixtures only · no runtime, persistence or secret collection" }
            div { class: "loadout-fixture-controls",
                OutcomePicker { prefix: "editor-fixture", value: outcome(), onchange: move |v| outcome.set(v) }
                SelectField { id: "editor-fixture-case", label: "Fixture editor case", value: case(), disabled: false,
                    options: choices(&[("ready", "Edit"), ("create", "Create integration"), ("readonly", "Read only"), ("loading", "Loading"), ("http-poll", "Catalog HTTP poll watcher")]),
                    onchange: move |v| case.set(v), }
                ActionButton { label: "Open shared editor", onclick: move |_| open.set(true) }
            }
            if open() {
                EditorSession { key: "{request.item_id}-{request.agent_id:?}-{request.kind:?}", initial_model: initial, outcome: outcome(), case: case(),
                    on_applied: move |model: SharedEditorModel| { saved.write().insert(model.request.item_id.clone(), model); },
                    on_closed: move |_| { open.set(false); on_close.call(()); } }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_drafts_stay_with_their_agent_and_noop_does_not_save() {
        let mut fixture = LoadoutFixture::new();
        fixture.intent(LoadoutIntent::ApplyInstructions, "success");
        assert!(fixture.agents["atlas-fixture"].instruction_state == EditorState::Ready);
        fixture.intent(LoadoutIntent::Instructions("Atlas draft".into()), "success");
        fixture.selected = "lyra-fixture".into();
        assert_ne!(
            fixture.agents[&fixture.selected].instructions,
            "Atlas draft"
        );
        fixture.selected = "atlas-fixture".into();
        assert_eq!(
            fixture.agents[&fixture.selected].instructions,
            "Atlas draft"
        );
        fixture.intent(LoadoutIntent::ApplyInstructions, "failure");
        assert_eq!(
            fixture.agents[&fixture.selected].instructions,
            "Atlas draft"
        );
        assert_ne!(
            fixture.agents[&fixture.selected].saved_instructions,
            "Atlas draft"
        );
    }

    #[test]
    fn remove_detaches_only_selected_agent_and_picker_can_reattach() {
        let mut fixture = LoadoutFixture::new();
        fixture.intent(
            LoadoutIntent::Remove {
                kind: EditorKind::Skill,
                item_id: "skill-brief".into(),
            },
            "success",
        );
        assert!(fixture.agents["atlas-fixture"].skills.is_empty());
        assert_eq!(fixture.agents["lyra-fixture"].skills.len(), 1);
        fixture.intent(LoadoutIntent::OpenPicker(PickerKind::Skills), "success");
        fixture.intent(LoadoutIntent::Attach("skill-brief".into()), "success");
        assert_eq!(fixture.agents["atlas-fixture"].skills.len(), 1);
    }

    #[test]
    fn close_and_escape_intent_use_dirty_guard_while_reset_makes_close_clean() {
        let request = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "skill-brief".into(),
            agent_id: None,
        };
        let mut fixture = EditorFixture::new(request);
        fixture.intent(
            EditorIntent::Field(EditorField::Body, "Draft".into()),
            "success",
        );
        fixture.intent(EditorIntent::RequestClose, "success");
        assert!(fixture.model.confirm_discard && !fixture.closed);
        fixture.intent(EditorIntent::KeepEditing, "success");
        fixture.intent(EditorIntent::Reset, "success");
        fixture.intent(EditorIntent::RequestClose, "success");
        assert!(fixture.closed);
    }

    #[test]
    fn failure_conflict_and_save_preserve_coherent_skill_files() {
        let request = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "skill-brief".into(),
            agent_id: None,
        };
        let mut fixture = EditorFixture::new(request);
        fixture.intent(
            EditorIntent::FileContent(0, "Changed reference".into()),
            "success",
        );
        let saved = fixture.model.baseline.clone();
        fixture.intent(EditorIntent::Apply, "failure");
        assert_eq!(fixture.model.baseline, saved);
        assert_ne!(fixture.model.draft, saved);
        fixture.intent(EditorIntent::Apply, "conflict");
        assert!(fixture.model.state == EditorState::Conflict);
        fixture.intent(EditorIntent::Apply, "success");
        assert_eq!(fixture.model.baseline, saved);
        fixture.intent(EditorIntent::Reset, "success");
        assert_eq!(fixture.model.draft, saved);
    }

    #[test]
    fn variant_replaces_one_attachment_and_saved_drafts_reopen_independently() {
        let mut loadout = LoadoutFixture::new();
        let request = EditorRequest {
            kind: EditorKind::Http,
            item_id: "http-fixture".into(),
            agent_id: Some("atlas-fixture".into()),
        };
        let mut editor = EditorFixture::new(request.clone());
        editor.intent(EditorIntent::Scope(EditScope::AgentVariant), "success");
        editor.intent(
            EditorIntent::Field(
                EditorField::Url,
                "https://example.invalid/independent".into(),
            ),
            "success",
        );
        editor.intent(EditorIntent::Apply, "success");
        assert!(!editor.model.dirty());
        assert!(editor.model.credentials == CredentialStatus::Unavailable);
        loadout.save_editor(editor.model);
        assert_eq!(loadout.agents["atlas-fixture"].integrations.len(), 4);
        assert_eq!(
            loadout.agents["lyra-fixture"].integrations[0].id,
            "http-fixture"
        );
        let independent_id = loadout.agents["atlas-fixture"].integrations[0].id.clone();
        assert_ne!(independent_id, request.item_id);
        let reopened = loadout.editor_model(&EditorRequest {
            item_id: independent_id,
            ..request.clone()
        });
        assert!(reopened.scope == EditScope::AgentVariant);
        assert!(matches!(reopened.draft, EditorDraft::Http(d) if d.url.ends_with("/independent")));
        let original = loadout.editor_model(&EditorRequest {
            agent_id: Some("lyra-fixture".into()),
            ..request
        });
        assert!(matches!(original.draft, EditorDraft::Http(d) if !d.url.ends_with("/independent")));
    }

    #[test]
    fn editing_a_conflicted_instruction_does_not_remove_the_conflict() {
        let mut fixture = LoadoutFixture::new();
        fixture.intent(LoadoutIntent::Instructions("A draft".into()), "success");
        fixture.intent(LoadoutIntent::ApplyInstructions, "conflict");
        fixture.intent(
            LoadoutIntent::Instructions("A revised draft".into()),
            "success",
        );
        fixture.intent(LoadoutIntent::ApplyInstructions, "success");
        assert!(fixture.agents["atlas-fixture"].instruction_state == EditorState::Conflict);
        assert_ne!(
            fixture.agents["atlas-fixture"].saved_instructions,
            "A revised draft"
        );
    }

    #[test]
    fn distinct_skill_items_have_distinct_identity_and_saved_content() {
        let mut loadout = LoadoutFixture::new();
        let first = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "skill-brief".into(),
            agent_id: None,
        };
        let second = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "skill-review".into(),
            agent_id: None,
        };
        let mut editor = EditorFixture::new(first.clone());
        editor.intent(
            EditorIntent::Field(EditorField::Body, "Only the first skill changes".into()),
            "success",
        );
        editor.intent(EditorIntent::Apply, "success");
        loadout.save_editor(editor.model);
        assert_eq!(loadout.editor_model(&second).title, "Review checklist");
        assert_eq!(loadout.editor_model(&first).title, "Research brief");
        assert!(
            matches!(loadout.editor_model(&first).draft, EditorDraft::Skill(d) if d.body == "Only the first skill changes")
        );
        assert!(
            matches!(loadout.editor_model(&second).draft, EditorDraft::Skill(d) if d.body != "Only the first skill changes")
        );
    }

    #[test]
    fn scope_reset_restores_shared_credential_status_without_copying_secrets() {
        let request = EditorRequest {
            kind: EditorKind::Http,
            item_id: "http-fixture".into(),
            agent_id: Some("atlas-fixture".into()),
        };
        let mut editor = EditorFixture::new(request);
        assert!(editor.model.credentials == CredentialStatus::Configured);
        editor.intent(EditorIntent::Scope(EditScope::AgentVariant), "success");
        assert!(editor.model.credentials == CredentialStatus::Unavailable);
        editor.intent(EditorIntent::Reset, "success");
        assert!(editor.model.credentials == CredentialStatus::Configured);
        assert!(editor.model.scope == EditScope::Shared);
        assert!(!editor.model.dirty());
    }
}
