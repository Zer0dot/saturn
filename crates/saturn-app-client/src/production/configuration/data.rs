use std::collections::BTreeMap;

use saturn_app_client::surfaces::{loadout::*, settings::*, EditorKind};
use saturn_app_client::ui::{EditorState, FeedbackState};

use crate::models::{AgentNode, ModelsState, TierModelsState};
use crate::net::api::AgentResponse;
use crate::production::conversation::model_pick;

use super::lifecycle::{Lifecycle, Target};

pub use super::draft::AgentValues;

impl AgentValues {
    pub fn from_response(name: String, response: AgentResponse) -> Self {
        Self {
            name: response.title.unwrap_or(name),
            instructions: response.system_prompt.unwrap_or_default(),
            model: response.model,
            model_tier: response.model_tier,
            effort: response.reasoning_effort,
            scouts: Scouts {
                skill: ScoutConfig {
                    model: response.skill_scout_model,
                    effort: response.skill_scout_reasoning_effort,
                },
                tool: ScoutConfig {
                    model: response.tool_scout_model,
                    effort: response.tool_scout_reasoning_effort,
                },
                approval: ScoutConfig {
                    model: response.approval_scout_model,
                    effort: response.approval_scout_reasoning_effort,
                },
            },
        }
    }
}

/// The categories this page offers: "Users & access" only on a non-default
/// canvas, where membership is enforced.
pub(super) fn live_settings_categories() -> Vec<Category> {
    let mut categories = LIVE_SETTINGS_CATEGORIES.to_vec();
    if super::members::shown() {
        categories.insert(3, Category::Users);
    }
    categories
}

const LIVE_SETTINGS_CATEGORIES: [Category; 12] = [
    Category::General,
    Category::Account,
    Category::Keyboard,
    Category::Models,
    Category::Instructions,
    Category::Connections,
    Category::ToolApproval,
    Category::Integrations,
    Category::Skills,
    Category::Files,
    Category::Agents,
    Category::Runtime,
];

#[derive(Clone)]
pub struct AgentDraft {
    pub baseline: AgentValues,
    pub values: AgentValues,
    pub hydrated: bool,
    pub loading: bool,
    pub skills: Vec<AttachedItem>,
    pub skills_ready: bool,
    pub selection_read: Option<(u64, u64)>,
    pub integrations: Vec<AttachedItem>,
    pub state: EditorState,
    pub notice: Option<String>,
    pub picker: Option<AttachmentPicker>,
}

impl AgentDraft {
    pub fn new(node: &AgentNode) -> Self {
        let values = AgentValues {
            name: node.title.clone(),
            ..Default::default()
        };
        Self {
            baseline: values.clone(),
            values,
            hydrated: false,
            loading: true,
            skills: Vec::new(),
            skills_ready: false,
            selection_read: None,
            integrations: Vec::new(),
            state: EditorState::Ready,
            notice: None,
            picker: None,
        }
    }

    pub fn warm_for_selection(&self, stream_session: u64, now_ms: u64) -> bool {
        self.hydrated
            && self.skills_ready
            && self.notice.is_none()
            && !self.dirty()
            && self.selection_read.is_some_and(|(session, started)| {
                session == stream_session
                    && now_ms.checked_sub(started).is_some_and(|age| age < 15_000)
            })
    }

    pub fn slash_skills(&self) -> Vec<saturn_app_client::surfaces::conversation::SlashCommand> {
        if !self.skills_ready {
            return Vec::new();
        }
        self.skills
            .iter()
            .map(
                |skill| saturn_app_client::surfaces::conversation::SlashCommand {
                    name: skill.name.clone(),
                    description: skill.detail.clone(),
                },
            )
            .collect()
    }

    pub fn dirty(&self) -> bool {
        self.baseline != self.values
    }

    pub fn project(
        &self,
        id: &str,
        models: &ModelsState,
        tiers: &TierModelsState,
        busy: bool,
        globals: Option<&Scouts<Option<String>>>,
    ) -> LoadoutModel {
        let feedback = if let Some(notice) = &self.notice {
            FeedbackState::Error(notice.clone())
        } else if busy {
            FeedbackState::Saving
        } else if self.dirty() {
            FeedbackState::Error("Unapplied agent configuration changes".into())
        } else {
            match &self.state {
                EditorState::Saved => FeedbackState::Saved,
                EditorState::Failed(error) => FeedbackState::Error(error.clone()),
                _ => FeedbackState::Idle,
            }
        };
        let model = model_controls(
            &self.values.model,
            self.values.model_tier.as_deref(),
            &self.values.effort,
            models,
            tiers,
            None,
        );
        let scouts = Scouts::from_fn(|kind| {
            let scout = &self.values.scouts[kind];
            let binding = match scout.model.as_deref() {
                Some("@chat") => &None,
                None => globals.map_or(&None, |settings| &settings[kind]),
                Some(_) => &scout.model,
            };
            let mut controls =
                model_controls(binding, None, &scout.effort, models, tiers, Some(&model));
            match scout.model.as_deref() {
                None => {
                    controls.selection = ModelSelection::Inherit;
                    if globals.is_none() {
                        controls.effective = "Global model unavailable".into();
                        controls.inherited_effort = "Global default".into();
                    }
                }
                Some("@chat") => controls.selection = ModelSelection::Chat,
                Some(_) => {}
            }
            controls
        });
        LoadoutModel {
            instance_id: format!("production-loadout-{id}"),
            agent_id: id.into(),
            name: self.values.name.clone(),
            model,
            scouts,
            instructions: self.values.instructions.clone(),
            saved_instructions: self.baseline.instructions.clone(),
            instruction_state: if busy {
                EditorState::Saving
            } else {
                self.state.clone()
            },
            skills: self.skills.clone(),
            integrations: self.integrations.clone(),
            readonly: !self.hydrated,
            saving: busy,
            loading: self.loading,
            feedback,
            picker: self.picker.clone(),
            changed: ChangedSections {
                agent: self.values.name != self.baseline.name,
                model: self.values.model != self.baseline.model
                    || self.values.model_tier != self.baseline.model_tier
                    || self.values.effort != self.baseline.effort,
                advanced: self.values.scouts != self.baseline.scouts,
            },
        }
    }
}

/// Attached-integration row. Schedules show the server-computed next run and
/// `paused` when disabled; older runtimes without those fields keep the
/// generic kind · status detail.
pub fn attached_integration(
    item: crate::models::IntegrationSummary,
    format_time: impl Fn(&str) -> Option<String>,
) -> AttachedItem {
    use crate::models::IntegrationKind;
    let kind = match item.kind {
        IntegrationKind::Http => EditorKind::Http,
        IntegrationKind::Mcp => EditorKind::Mcp,
        IntegrationKind::Schedule => EditorKind::Schedule,
        IntegrationKind::Watcher => EditorKind::Watcher,
        IntegrationKind::Webhook => EditorKind::Webhook,
    };
    let paused = kind == EditorKind::Schedule && item.enabled == Some(false);
    let next = (kind == EditorKind::Schedule)
        .then(|| item.next_run_at.as_deref().and_then(&format_time))
        .flatten();
    let detail = match (next, paused) {
        (Some(next), true) => format!("{next} · paused"),
        (Some(next), false) => next,
        (None, true) => "paused".into(),
        (None, false) => format!("{:?} · {}", item.kind, item.status),
    };
    AttachedItem {
        id: item.id,
        name: item.name,
        detail,
        kind,
        human_pinned: false,
        paused,
    }
}

pub(super) fn skill_item(name: String, detail: String, human_pinned: bool) -> AttachedItem {
    AttachedItem {
        id: name.clone(),
        name,
        detail,
        kind: EditorKind::Skill,
        human_pinned,
        paused: false,
    }
}

fn model_controls(
    model: &Option<String>,
    model_tier: Option<&str>,
    effort: &Option<String>,
    models: &ModelsState,
    tiers: &TierModelsState,
    chat: Option<&ModelControls>,
) -> ModelControls {
    // Scout tier keywords are reserved; chat pins may use those names.
    let scout_tier = |id: &str| chat.is_some() && matches!(id, "cheap" | "normal" | "powerful");
    let tier = model_tier.or_else(|| model.as_deref().filter(|id| scout_tier(id)));
    let selection = if let Some(value) = tier {
        ModelSelection::Tier(value.into())
    } else if let Some(value) = model {
        ModelSelection::Direct(value.clone())
    } else {
        ModelSelection::Inherit
    };
    let mut configurations: Vec<_> = models
        .models
        .iter()
        .filter(|model| {
            model.dispatchable && !scout_tier(&model.id) && (chat.is_none() || model.id != "@chat")
        })
        .map(|model| Choice {
            id: model.id.clone(),
            label: model.picker_label(),
        })
        .collect();
    if let Some(id) = model {
        if tier.is_none() && !configurations.iter().any(|choice| &choice.id == id) {
            configurations.push(Choice {
                id: id.clone(),
                label: format!("{id} · current override"),
            });
        }
    }
    ModelControls {
        selection,
        tiers: ["cheap", "normal", "powerful"]
            .into_iter()
            .map(|id| Choice {
                id: id.into(),
                label: id.into(),
            })
            .collect(),
        configurations,
        effective: match tier.and_then(model_pick::tier_name) {
            Some(tier) => tiers.tiers.model(tier).into(),
            None => tiers.effective_model(
                model
                    .as_deref()
                    .or_else(|| chat.map(|m| m.effective.as_str())),
            ),
        },
        effort: effort
            .clone()
            .map(EffortSelection::Explicit)
            .unwrap_or(EffortSelection::Inherit),
        efforts: super::draft::REASONING_EFFORTS
            .into_iter()
            .map(|id| Choice {
                id: id.into(),
                label: id.into(),
            })
            .collect(),
        inherited_effort: if let Some(chat) = chat {
            match &chat.effort {
                EffortSelection::Explicit(value) => format!("Chat · {value}"),
                EffortSelection::Inherit if model.is_none() => "Chat effort".into(),
                EffortSelection::Inherit if tier.is_some() => "Tier default".into(),
                EffortSelection::Inherit => "Model default".into(),
            }
        } else if let Some(tier) = model_tier {
            if tiers.tiers.efforts.is_none() {
                "Tier default".into()
            } else {
                model_pick::tier_name(tier)
                    .and_then(|tier| tiers.tiers.effort(tier))
                    .unwrap_or("Not adjustable")
                    .into()
            }
        } else {
            tiers.default_reasoning_effort.clone()
        },
    }
}

#[derive(Default)]
pub struct ConfigurationState {
    pub life: Lifecycle,
    pub user: Option<String>,
    pub settings: SettingsData,
    pub agents: BTreeMap<String, AgentDraft>,
    pub loadout: bool,
    pub editor: Option<SharedEditorModel>,
    pub deferred: Option<Destination>,
    pub section_guard: Option<String>,
    pub signing_out: bool,
    pub integration_inventory: Vec<crate::net::api::IntegrationInventoryEntry>,
    pub integration_confirmation: Option<super::integrations::Mutation>,
    pub integration_error: Option<String>,
    pub integration_confirm_loading: bool,
    pub communication_grant: Option<super::integrations::CommunicationGrant>,
    pub skill_fork: Option<SkillFork>,
}

/// The open Fork dialog: copy `source` as `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillFork {
    pub source: String,
    pub name: String,
    /// Why the last fork of `name` failed; cleared when the name changes.
    pub error: Option<crate::net::api::ForkSkillError>,
}

impl SkillFork {
    /// A taken name stays refused until it is edited; other failures retry.
    pub fn submittable(&self) -> bool {
        crate::net::api::valid_skill_name(&self.name)
            && self.error != Some(crate::net::api::ForkSkillError::NameTaken)
    }

    pub fn rename(&mut self, name: String) {
        self.name = name;
        self.error = None;
    }

    /// Record a failed fork of `name`, unless the name changed meanwhile.
    pub fn fail(&mut self, name: &str, error: crate::net::api::ForkSkillError) {
        if self.name == name {
            self.error = Some(error);
        }
    }
}

#[derive(Clone)]
pub enum Destination {
    Settings,
    SettingsCategory(Category),
    Loadout(String),
    CloseLoadout,
    CloseSettings,
    SignOut,
    Editor(saturn_app_client::surfaces::EditorRequest),
    CloseEditor,
    ExternalNavigation(saturn_app_client::surfaces::shell::ShellIntent),
}

pub fn editor_target(request: &saturn_app_client::surfaces::EditorRequest) -> Target {
    if request.kind == saturn_app_client::surfaces::EditorKind::Skill {
        Target::Skill(request.item_id.clone())
    } else {
        Target::Integration(request.item_id.clone())
    }
}

impl ConfigurationState {
    pub fn complete_skills(
        &mut self,
        ticket: &super::lifecycle::Ticket,
        result: Result<Vec<crate::models::AttachedSkillEntry>, String>,
    ) -> bool {
        if !self.life.current_read(ticket) {
            return false;
        }
        let Target::Agent(id) = &ticket.target else {
            return false;
        };
        let Some(draft) = self.agents.get_mut(id) else {
            return false;
        };
        draft.skills_ready = result.is_ok();
        match result {
            Ok(skills) => {
                draft.skills = skills
                    .into_iter()
                    .map(|skill| {
                        let detail = format!(
                            "{} · attached by {} · uses {} · last {}",
                            skill.description,
                            skill.attached_by,
                            skill.use_count,
                            skill
                                .attachment_last_used_at
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "never".into())
                        );
                        let pinned = skill.attached_by == "user";
                        skill_item(skill.name, detail, pinned)
                    })
                    .collect()
            }
            Err(_) => {
                draft.notice =
                    Some("Could not refresh attached skills. Existing rows are retained.".into())
            }
        }
        true
    }

    pub fn closing_targets(
        &self,
        destination: &Destination,
        selected: Option<&str>,
    ) -> Vec<Target> {
        let mut targets = Vec::new();
        let close_editor = match destination {
            Destination::Editor(request) => self
                .editor
                .as_ref()
                .is_some_and(|editor| &editor.request != request),
            Destination::CloseLoadout => self.loadout,
            _ => true,
        };
        if close_editor {
            if let Some(editor) = &self.editor {
                targets.push(editor_target(&editor.request));
            }
        }
        if self.settings.open
            && matches!(
                destination,
                Destination::Loadout(_)
                    | Destination::CloseSettings
                    | Destination::SignOut
                    | Destination::ExternalNavigation(_)
            )
        {
            targets.push(Target::Settings);
        }
        let close_agent = match destination {
            Destination::Settings
            | Destination::SettingsCategory(_)
            | Destination::CloseLoadout
            | Destination::SignOut
            | Destination::ExternalNavigation(_) => true,
            Destination::Loadout(id) => selected != Some(id.as_str()),
            _ => false,
        };
        if self.loadout && close_agent {
            if let Some(id) = selected {
                targets.push(Target::Agent(id.into()));
            }
        }
        targets
    }

    pub fn sync_dirty(&mut self) {
        self.life
            .set_dirty(Target::Settings, self.settings.instructions.dirty());
        for (id, agent) in &self.agents {
            self.life
                .set_dirty(Target::Agent(id.clone()), agent.dirty());
        }
        if let Some(editor) = &self.editor {
            self.life
                .set_dirty(editor_target(&editor.request), editor.dirty());
        }
        let has_error =
            |state: &EditorState| matches!(state, EditorState::Failed(_) | EditorState::Conflict);
        let guarded_error = self.life.guard.as_ref().is_some_and(|target| match target {
            Target::Settings => has_error(&self.settings.instructions.state),
            Target::Agent(id) => self
                .agents
                .get(id)
                .is_some_and(|draft| has_error(&draft.state) || draft.notice.is_some()),
            Target::Skill(id) | Target::Integration(id) => self
                .editor
                .as_ref()
                .is_some_and(|editor| &editor.request.item_id == id && has_error(&editor.state)),
        });
        if self.life.reconcile_guard(guarded_error) {
            // Settling/reverting is not consent to execute the earlier close.
            self.deferred = None;
        }
    }

    pub fn reset_target(&mut self, target: &Target) {
        match target {
            Target::Settings => self.settings.instructions.reset(),
            Target::Agent(id) => {
                if let Some(agent) = self.agents.get_mut(id) {
                    agent.values = agent.baseline.clone();
                    agent.state = EditorState::Ready;
                    agent.notice = None;
                }
            }
            Target::Skill(id) | Target::Integration(id) => {
                if let Some(editor) = &mut self.editor {
                    if &editor.request.item_id == id {
                        editor.draft = editor.baseline.clone();
                        editor.state = EditorState::Ready;
                    }
                }
            }
        }
        self.sync_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saturn_app_client::surfaces::{EditorKind, EditorRequest};

    #[test]
    fn pending_loadout_save_locks_editing_without_marking_agent_readonly() {
        let node = AgentNode::new("agent".into(), "Atlas".into(), None, None, None);
        let mut draft = AgentDraft::new(&node);
        let models = ModelsState::default();
        let tiers = TierModelsState::default();
        assert!(
            draft
                .project(&node.id, &models, &tiers, false, None)
                .readonly
        );

        draft.hydrated = true;
        draft.loading = false;
        let pending = draft.project(&node.id, &models, &tiers, true, None);
        assert!(pending.saving);
        assert!(!pending.readonly);
        assert!(pending.instruction_state.is_busy());
        assert!(matches!(pending.feedback, FeedbackState::Saving));
        assert!(!draft.project(&node.id, &models, &tiers, false, None).saving);
    }

    fn request(id: &str) -> EditorRequest {
        EditorRequest {
            kind: EditorKind::Skill,
            item_id: id.into(),
            agent_id: None,
        }
    }
    fn editor(id: &str) -> SharedEditorModel {
        let draft = EditorDraft::Skill(SkillDraft {
            body: "saved".into(),
            files: Vec::new(),
        });
        SharedEditorModel {
            instance_id: "test-editor".into(),
            request: request(id),
            title: id.into(),
            associations: Vec::new(),
            baseline: draft.clone(),
            draft,
            mode: CommitMode::Edit,
            state: EditorState::Ready,
            readonly: false,
            loading: false,
            credentials: CredentialStatus::NotRequired,
            connection_status: None,
        }
    }

    fn guarded_settings() -> ConfigurationState {
        let mut state = ConfigurationState::default();
        state.settings.open = true;
        state.settings.instructions = FormDraft::new("saved");
        state.settings.instructions.edit("draft".into());
        state.sync_dirty();
        assert!(!state.life.request_close(Target::Settings));
        state.deferred = Some(Destination::CloseSettings);
        state
    }

    #[test]
    fn saved_guard_consumes_close_intent_without_closing_settings() {
        let mut state = guarded_settings();
        let save = state.life.begin_write(Target::Settings).unwrap();
        state.settings.instructions = FormDraft::new("draft");
        state.settings.instructions.state = EditorState::Saved;
        assert!(state.life.finish_write(&save, true));
        state.sync_dirty();
        assert!(state.settings.open);
        assert!(state.life.guard.is_none());
        assert!(state.deferred.is_none());
    }

    #[test]
    fn manually_reverted_guard_consumes_close_intent_without_closing_settings() {
        let mut state = guarded_settings();
        state.settings.instructions.edit("saved".into());
        state.sync_dirty();
        assert!(state.settings.open);
        assert!(state.life.guard.is_none());
        assert!(state.deferred.is_none());
    }

    #[test]
    fn clean_settings_guard_waits_for_unrelated_write_but_error_guard_stays() {
        let mut state = guarded_settings();
        let other = state
            .life
            .begin_write(Target::Agent("other".into()))
            .unwrap();
        state.settings.instructions.reset();
        state.sync_dirty();
        assert_eq!(state.life.guard, Some(Target::Settings));
        assert!(state.deferred.is_some());
        assert!(state.life.discard().is_none());
        assert!(state.life.finish_write(&other, true));
        state.settings.instructions.state = EditorState::Failed("failed".into());
        state.sync_dirty();
        assert_eq!(state.life.guard, Some(Target::Settings));
        assert!(state.deferred.is_some());
        state.settings.instructions.state = EditorState::Ready;
        state.sync_dirty();
        assert!(state.settings.open);
        assert!(state.life.guard.is_none());
        assert!(state.deferred.is_none());
    }

    fn hydrated(values: AgentValues) -> AgentDraft {
        let node = AgentNode::new("agent-a".into(), String::new(), None, None, None);
        AgentDraft {
            baseline: values.clone(),
            values,
            hydrated: true,
            loading: false,
            ..AgentDraft::new(&node)
        }
    }

    #[test]
    fn failed_membership_notice_retains_clean_agent_guard() {
        let agent = AgentDraft {
            notice: Some("Membership canonical refresh failed".into()),
            ..hydrated(AgentValues::default())
        };
        let mut state = ConfigurationState {
            loadout: true,
            agents: BTreeMap::from([("agent-a".into(), agent)]),
            ..Default::default()
        };
        let target = Target::Agent("agent-a".into());
        let save = state.life.begin_write(target.clone()).unwrap();
        assert!(!state.life.request_close(target.clone()));
        state.deferred = Some(Destination::CloseLoadout);
        assert!(state.life.finish_write(&save, false));
        state.sync_dirty();
        assert_eq!(state.life.guard, Some(target));
        assert!(state.deferred.is_some());
        assert!(state.loadout);
    }

    fn canonical_agent(effort: &str, scout_effort: &str) -> AgentDraft {
        let response: AgentResponse = serde_json::from_value(serde_json::json!({
            "id": "agent-a", "title": "Atlas", "status": "idle", "system_prompt": null,
            "reasoning_effort": effort, "skill_scout_reasoning_effort": scout_effort,
        }))
        .unwrap();
        hydrated(AgentValues::from_response("fallback".into(), response))
    }

    #[test]
    fn rapid_reselection_reuses_only_complete_loadouts_on_the_same_connection() {
        let mut agent = canonical_agent("high", "high");
        agent.selection_read = Some((5, 100));
        assert!(!agent.warm_for_selection(5, 120));
        agent.skills_ready = true;
        assert!(agent.warm_for_selection(5, 120));
        assert!(!agent.warm_for_selection(6, 120));
        assert!(!agent.warm_for_selection(5, 15_100));
        agent.notice = Some("could not load".into());
        assert!(!agent.warm_for_selection(5, 120));
    }

    #[test]
    fn inherited_scout_models_track_chat_tier_and_direct_edits_without_becoming_pins() {
        let mut agent = canonical_agent("high", "low");
        let mut tiers = TierModelsState::default();
        tiers.tiers.powerful = "opus".into();
        agent.values.model_tier = Some("powerful".into());
        let globals = Scouts::default();
        let project = |draft: &AgentDraft| {
            draft.project(
                "atlas",
                &ModelsState::default(),
                &tiers,
                false,
                Some(&globals),
            )
        };
        let view = project(&agent);
        for kind in Scout::ALL {
            assert_eq!(view.scouts[kind].selection, ModelSelection::Inherit);
            assert_eq!(view.scouts[kind].effective, "opus");
        }
        assert!(!view.changed.advanced);
        agent.values.scouts.approval.model = Some("powerful".into());
        agent.values.model_tier = None;
        agent.values.model = Some("astra".into());
        let view = project(&agent);
        assert_eq!(view.scouts.skill.effective, "astra");
        assert_eq!(view.scouts.tool.effective, "astra");
        assert_eq!(view.scouts.approval.effective, "opus");
        assert_eq!(view.scouts.approval.inherited_effort, "Chat · high");
        assert!(view.changed.advanced);
        agent.values.effort = None;
        let view = project(&agent);
        assert_eq!(view.scouts.approval.inherited_effort, "Tier default");
        assert_eq!(view.scouts.tool.inherited_effort, "Chat effort");
    }

    #[test]
    fn inherited_tier_effort_tells_an_old_server_from_a_fixed_effort_model() {
        let mut agent = canonical_agent("high", "low");
        agent.values.model_tier = Some("powerful".into());
        let mut tiers = TierModelsState::default();
        let powerful = |effort: Option<&str>| crate::models::TierEfforts {
            powerful: effort.map(Into::into),
            ..Default::default()
        };
        for (efforts, label) in [
            (None, "Tier default"),
            (Some(powerful(None)), "Not adjustable"),
            (Some(powerful(Some("max"))), "max"),
        ] {
            tiers.tiers.efforts = efforts;
            let view = agent.project("atlas", &ModelsState::default(), &tiers, false, None);
            assert_eq!(view.model.inherited_effort, label);
        }
    }

    #[test]
    fn inherited_global_models_and_explicit_chat_have_distinct_bindings() {
        let mut agent = canonical_agent("high", "low");
        agent.values.model = Some("astra".into());
        agent.values.scouts.tool.model = Some("@chat".into());
        let globals = Scouts {
            skill: Some("opus".into()),
            tool: Some("opus".into()),
            approval: Some("cheap".into()),
        };
        let mut tiers = TierModelsState::default();
        tiers.tiers.cheap = "mini".into();
        let view = agent.project(
            "atlas",
            &ModelsState::default(),
            &tiers,
            false,
            Some(&globals),
        );
        assert_eq!(view.scouts.skill.selection, ModelSelection::Inherit);
        assert_eq!(view.scouts.skill.effective, "opus");
        assert_eq!(view.scouts.tool.selection, ModelSelection::Chat);
        assert_eq!(view.scouts.tool.effective, "astra");
        assert_eq!(view.scouts.approval.effective, "mini");
    }

    #[test]
    fn canonical_extended_efforts_are_selected_and_offered_for_agent_and_scout() {
        let agent = canonical_agent("xhigh", "max");
        let projected = agent.project(
            "agent-a",
            &ModelsState::default(),
            &TierModelsState::default(),
            false,
            None,
        );
        assert_eq!(
            projected.model.effort,
            EffortSelection::Explicit("xhigh".into())
        );
        assert_eq!(
            projected.scouts.skill.effort,
            EffortSelection::Explicit("max".into())
        );
        for control in [projected.model, projected.scouts.skill] {
            assert!(control.efforts.iter().any(|choice| choice.id == "xhigh"));
            assert!(control.efforts.iter().any(|choice| choice.id == "max"));
        }
    }

    #[test]
    fn opening_child_editor_does_not_close_or_discard_parent_draft() {
        let mut state = ConfigurationState::default();
        state.settings.open = true;
        assert!(state
            .closing_targets(&Destination::Editor(request("a")), None)
            .is_empty());
        state.loadout = true;
        state.settings.open = false;
        assert!(state
            .closing_targets(&Destination::Editor(request("a")), Some("agent-a"))
            .is_empty());
    }

    #[test]
    fn closing_parent_checks_editor_then_parent_and_discard_is_rechecked() {
        let mut state = ConfigurationState::default();
        state.settings.open = true;
        state.editor = Some(editor("skill-a"));
        let targets = state.closing_targets(&Destination::CloseSettings, None);
        assert_eq!(
            targets,
            vec![Target::Skill("skill-a".into()), Target::Settings]
        );
        for target in &targets {
            state.life.set_dirty(target.clone(), true);
        }
        assert!(!state.life.request_close(targets[0].clone()));
        assert_eq!(state.life.discard(), Some(targets[0].clone()));
        assert!(state.life.request_close(targets[0].clone()));
        assert!(!state.life.request_close(targets[1].clone()));
        assert_eq!(state.life.guard, Some(Target::Settings));
    }

    #[test]
    fn closing_editor_does_not_discard_parent_and_reopening_same_editor_is_noop() {
        let state = ConfigurationState {
            loadout: true,
            editor: Some(editor("skill-a")),
            ..Default::default()
        };
        assert_eq!(
            state.closing_targets(&Destination::CloseEditor, Some("agent-a")),
            vec![Target::Skill("skill-a".into())]
        );
        assert!(state
            .closing_targets(&Destination::Editor(request("skill-a")), Some("agent-a"))
            .is_empty());
        assert_eq!(
            state.closing_targets(&Destination::CloseLoadout, Some("agent-a")),
            vec![
                Target::Skill("skill-a".into()),
                Target::Agent("agent-a".into())
            ]
        );
    }
    #[test]
    fn sign_out_visits_each_open_configuration_target_before_session_mutation() {
        let mut state = ConfigurationState {
            loadout: true,
            editor: Some(editor("skill-a")),
            ..Default::default()
        };
        state.settings.open = true;
        assert_eq!(
            state.closing_targets(&Destination::SignOut, Some("agent-a")),
            vec![
                Target::Skill("skill-a".into()),
                Target::Settings,
                Target::Agent("agent-a".into()),
            ]
        );
    }
    #[test]
    fn skill_catalog_readiness_is_current_ticket_only_and_never_replaces_editor_drafts() {
        let mut state = ConfigurationState::default();
        let mut agent = canonical_agent("high", "max");
        agent.values.instructions = "Unapplied instruction draft".into();
        state.agents.insert("agent-a".into(), agent);
        state
            .agents
            .insert("agent-b".into(), canonical_agent("high", "max"));
        let target = Target::Agent("agent-a".into());
        let old = state.life.begin_read(target.clone());
        let current = state.life.begin_read(target.clone());
        let skill = || {
            serde_json::from_value(serde_json::json!({"name":"notes", "description":"Summarize notes", "attached_at":10, "attached_by":"user"})).unwrap()
        };
        assert!(!state.complete_skills(&old, Ok(vec![skill()])));
        assert!(state.agents["agent-a"].slash_skills().is_empty());
        assert!(state.complete_skills(&current, Ok(vec![skill()])));
        assert_eq!(state.agents["agent-a"].slash_skills()[0].name, "notes");
        assert!(state.agents["agent-b"].slash_skills().is_empty());
        assert_eq!(
            state.agents["agent-a"].values.instructions,
            "Unapplied instruction draft"
        );
        state.agents.get_mut("agent-a").unwrap().skills_ready = false;
        assert!(state.agents["agent-a"].slash_skills().is_empty());
        let retry = state.life.begin_read(target.clone());
        assert!(state.complete_skills(&retry, Err("offline".into())));
        assert!(state.agents["agent-a"].slash_skills().is_empty());
        assert_eq!(state.agents["agent-a"].skills.len(), 1);
        state.life.change_session();
        assert!(!state.complete_skills(&retry, Ok(vec![skill()])));
        assert_eq!(
            state.agents["agent-a"].values.instructions,
            "Unapplied instruction draft"
        );
    }

    #[test]
    fn schedule_rows_show_next_run_and_paused_and_tolerate_older_runtimes() {
        let summary = |extra: &str| -> crate::models::IntegrationSummary {
            serde_json::from_str(&format!(
                r#"{{"id":"s","agent_id":"a","kind":"schedule","name":"Digest","scope":"shared","created_by":null,"created_by_agent":null,"created_at":0,"status":"active"{extra}}}"#
            ))
            .unwrap()
        };
        let fmt = |t: &str| Some(format!("at {t}"));
        let row = attached_integration(summary(r#","next_run_at":"T","enabled":true"#), fmt);
        assert_eq!((row.detail.as_str(), row.paused), ("at T", false));
        let row = attached_integration(summary(r#","next_run_at":"T","enabled":false"#), fmt);
        assert_eq!((row.detail.as_str(), row.paused), ("at T · paused", true));
        let row = attached_integration(summary(r#","next_run_at":null,"enabled":false"#), fmt);
        assert_eq!((row.detail.as_str(), row.paused), ("paused", true));
        let row = attached_integration(summary(""), fmt);
        assert!(!row.paused);
        assert_eq!(row.kind, EditorKind::Schedule);
        assert!(row.detail.contains("active"));
    }

    #[test]
    fn fork_refuses_only_a_known_taken_name() {
        use crate::net::api::ForkSkillError::{Failed, NameTaken};
        let mut fork = SkillFork {
            source: "review-brief".into(),
            name: "review-brief-fork".into(),
            error: None,
        };
        assert!(fork.submittable());

        fork.fail("review-brief-fork", Failed);
        assert_eq!(fork.error, Some(Failed));
        assert!(fork.submittable(), "other failures stay retryable");

        fork.fail("review-brief-fork", NameTaken);
        assert!(!fork.submittable(), "a known-taken name is not resubmitted");

        fork.rename("review-brief-v2".into());
        assert_eq!(fork.error, None);
        assert!(fork.submittable());

        fork.fail("review-brief-fork", NameTaken);
        assert_eq!(
            fork.error, None,
            "a stale answer for an old name is ignored"
        );
        assert!(fork.submittable());

        fork.rename("Not A Name".into());
        assert!(!fork.submittable());
    }
}
