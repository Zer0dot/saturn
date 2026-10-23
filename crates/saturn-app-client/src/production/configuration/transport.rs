use dioxus::prelude::*;
use saturn_app_client::surfaces::{loadout::*, settings::*, EditorKind, EditorRequest};
use saturn_app_client::ui::EditorState;

use super::{
    data::{AgentDraft, AgentValues, ConfigurationState, Destination},
    draft::SavePart,
    lifecycle::{Override, Target, Ticket},
};
use crate::{
    models::{AgentStatus, CurrentUserState, GraphState, UiState},
    net::api,
};

#[derive(Clone, Copy)]
pub struct Context {
    pub state: Signal<ConfigurationState>,
    pub graph: Signal<GraphState>,
    pub user: Signal<CurrentUserState>,
    pub ui: Signal<UiState>,
}

impl Context {
    fn session_ready(self) -> bool {
        let user = self.user_id();
        user.is_some() && self.state.try_peek().is_ok_and(|state| state.user == user)
    }
    pub fn in_session(self, session: u64) -> bool {
        self.session_ready()
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.life.session == session)
    }
    fn user_id(self) -> Option<String> {
        self.user
            .try_peek()
            .ok()?
            .user
            .as_ref()
            .map(|user| user.id.clone())
    }
    fn valid(self, ticket: &Ticket, write: bool) -> bool {
        let Ok(state) = self.state.try_peek() else {
            return false;
        };
        state.user.is_some()
            && state.user == self.user_id()
            && if write {
                state.life.can_dispatch_write(ticket, true, true)
            } else {
                state.life.current_read(ticket)
            }
    }
    // Called inside each spawned operation immediately before its first API and
    // every mutation boundary, not merely when the event was admitted.
    fn before_write(mut self, ticket: &Ticket) -> bool {
        if !self.valid(ticket, true) {
            return false;
        }
        let capable = match &ticket.target {
            Target::Agent(id) => self.graph.try_peek().is_ok_and(|graph| {
                graph.nodes.get(id).is_some_and(|node| {
                    node.status != AgentStatus::Terminated && !node.is_ephemeral()
                })
            }),
            Target::Settings | Target::Skill(_) => true,
        };
        let allowed = self
            .state
            .peek()
            .life
            .can_dispatch_write(ticket, true, capable);
        if !allowed && !capable {
            let mut state = self.state.write();
            state.life.finish_write(ticket, false);
            if let Target::Agent(id) = &ticket.target {
                if let Some(draft) = state.agents.get_mut(id) {
                    draft.state =
                        EditorState::Failed("This agent is no longer writable. Draft kept.".into());
                    draft.notice = Some("This agent is no longer writable. Draft kept.".into());
                }
            }
            state.sync_dirty();
        }
        allowed
    }

    fn selected(self) -> Option<String> {
        self.ui.peek().selected_node.clone()
    }

    pub fn navigate(mut self, destination: Destination) {
        if !self.session_ready() {
            return;
        }
        let targets = self
            .state
            .peek()
            .closing_targets(&destination, self.selected().as_deref());
        {
            let mut state = self.state.write();
            state.sync_dirty();
            for target in targets {
                if !state.life.request_close(target) {
                    state.deferred = Some(destination);
                    return;
                }
            }
        }
        self.perform(destination);
    }

    fn perform(mut self, destination: Destination) {
        match destination {
            Destination::Settings => {
                {
                    let mut state = self.state.write();
                    state.editor = None;
                    state.loadout = false;
                    state.settings.open = true;
                }
                self.load_settings();
                self.load_skills();
            }
            Destination::Loadout(id) => {
                {
                    let mut state = self.state.write();
                    state.editor = None;
                    state.settings.open = false;
                    state.loadout = true;
                }
                self.ui.write().selected_node = Some(id.clone());
                self.load_agent(id, false);
            }
            Destination::CloseLoadout => {
                let mut state = self.state.write();
                if state.loadout {
                    state.editor = None;
                    state.loadout = false;
                }
            }
            Destination::CloseSettings => {
                let mut state = self.state.write();
                state.editor = None;
                state.settings.open = false;
            }
            Destination::Editor(request) => {
                if self
                    .state
                    .peek()
                    .editor
                    .as_ref()
                    .is_none_or(|editor| editor.request != request)
                {
                    self.open_editor(request);
                }
            }
            Destination::CloseEditor => self.state.write().editor = None,
        }
    }

    pub fn keep_editing(mut self) {
        let mut state = self.state.write();
        state.life.cancel_close();
        state.deferred = None;
    }

    pub fn discard(mut self, expected: Target) {
        let next = {
            let mut state = self.state.write();
            if state.life.guard.as_ref() != Some(&expected) {
                return;
            }
            let Some(target) = state.life.discard() else {
                return;
            };
            state.reset_target(&target);
            state.deferred.take()
        };
        if let Some(next) = next {
            self.navigate(next);
        }
    }

    pub fn reset_agent(mut self, id: String) {
        let target = Target::Agent(id);
        if !self.state.peek().life.busy(&target) {
            self.state.write().reset_target(&target);
        }
    }

    pub fn load_agent(mut self, id: String, refresh: bool) {
        if !self.session_ready() {
            return;
        }
        let Some(node) = self.graph.peek().nodes.get(&id).cloned() else {
            return;
        };
        if id.starts_with("local-") {
            return;
        }
        {
            let state = self.state.peek();
            if state.user.is_none() || state.life.busy(&Target::Agent(id.clone())) {
                return;
            }
            if state
                .agents
                .get(&id)
                .is_some_and(|draft| !refresh || draft.loading)
            {
                return;
            }
        }
        let ticket = {
            let mut state = self.state.write();
            let draft = state
                .agents
                .entry(id.clone())
                .or_insert_with(|| AgentDraft::new(&node));
            draft.loading = !draft.hydrated;
            state.life.begin_read(Target::Agent(id.clone()))
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let (config, skills, integrations) = futures_util::future::join3(
                api::fetch_agent(&id),
                api::fetch_agent_skills(&id),
                api::fetch_integrations(&id),
            )
            .await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(draft) = state.agents.get_mut(&id) else {
                return;
            };
            draft.loading = false;
            draft.notice = None;
            match config {
                Ok(response) => {
                    let values = AgentValues::from_response(node.title, response);
                    if draft.dirty() && draft.baseline != values {
                        draft.notice = Some("Agent configuration changed elsewhere. Draft kept; reset before applying.".into());
                        draft.state = EditorState::Conflict;
                        draft.baseline = values;
                    } else if !draft.dirty() {
                        draft.baseline = values.clone();
                        draft.values = values;
                        draft.state = EditorState::Ready;
                    }
                    draft.hydrated = true;
                }
                Err(_) => {
                    draft.notice =
                        Some("Could not load agent configuration. Retry before saving.".into());
                }
            }
            match skills {
                Ok(skills) => {
                    draft.skills = skills
                        .into_iter()
                        .map(|skill| AttachedItem {
                            id: skill.name.clone(),
                            name: skill.name,
                            detail: skill.description,
                            kind: EditorKind::Skill,
                            human_pinned: skill.attached_by == "user",
                        })
                        .collect()
                }
                Err(_) => {
                    draft.notice = Some(
                        "Could not refresh attached skills. Existing rows are retained.".into(),
                    )
                }
            }
            match integrations {
                Ok(items) => {
                    draft.integrations = items
                        .into_iter()
                        .filter_map(|item| {
                            let kind = match item.kind {
                                crate::models::IntegrationKind::Http => EditorKind::Http,
                                crate::models::IntegrationKind::Mcp => EditorKind::Mcp,
                                crate::models::IntegrationKind::Schedule => EditorKind::Schedule,
                                crate::models::IntegrationKind::Watcher => EditorKind::Watcher,
                                crate::models::IntegrationKind::Webhook => return None,
                            };
                            Some(AttachedItem {
                                id: item.id,
                                name: item.name,
                                detail: item.status,
                                kind,
                                human_pinned: false,
                            })
                        })
                        .collect()
                }
                Err(_) => {
                    draft.notice = Some(
                        "Could not refresh attached integrations. Existing rows are retained."
                            .into(),
                    )
                }
            }
            state.sync_dirty();
        });
    }

    pub fn load_settings(mut self) {
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            if state.life.busy(&Target::Settings) {
                return;
            }
            state.settings.load = LoadState::Loading;
            state.life.begin_read(Target::Settings)
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_system_prompt().await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            match result {
                Ok(value) => {
                    let value = value.unwrap_or_default();
                    let draft = state
                        .settings
                        .forms
                        .entry(FormId::Instructions)
                        .or_insert_with(|| FormDraft::new(&[("text", &value)]));
                    if draft.dirty() && draft.saved.get("text") != Some(&value) {
                        draft.state = EditorState::Conflict;
                        draft.saved.insert("text".into(), value);
                    } else if !draft.dirty() {
                        *draft = FormDraft::new(&[("text", &value)]);
                    }
                    state.settings.load = LoadState::Ready;
                }
                Err(_) => {
                    state.settings.load =
                        LoadState::Failed("Could not load Canvas instructions. Try again.".into())
                }
            }
        });
    }

    pub fn settings_intent(mut self, intent: SettingsIntent) {
        match intent {
            SettingsIntent::Open => self.navigate(Destination::Settings),
            SettingsIntent::Close => self.navigate(Destination::CloseSettings),
            SettingsIntent::KeepEditing => self.keep_editing(),
            SettingsIntent::DiscardAndClose => self.discard(Target::Settings),
            SettingsIntent::Navigate(category)
                if matches!(category, Category::Instructions | Category::Skills) =>
            {
                self.state.write().settings.category = category;
            }
            SettingsIntent::Search(query) => self.state.write().settings.query = query,
            SettingsIntent::SearchResult(category, highlight)
                if matches!(category, Category::Instructions | Category::Skills) =>
            {
                let mut state = self.state.write();
                state.settings.category = category;
                state.settings.highlight = Some(highlight);
                state.settings.query.clear();
            }
            SettingsIntent::Edit(FormId::Instructions, key, value) if key == "text" => {
                let mut state = self.state.write();
                if state.life.busy(&Target::Settings) {
                    return;
                }
                if let Some(form) = state.settings.forms.get_mut(&FormId::Instructions) {
                    form.edit(key, value);
                }
                state.sync_dirty();
            }
            SettingsIntent::Apply(FormId::Instructions) => self.save_settings(),
            SettingsIntent::Reset(FormId::Instructions) => {
                if !self.state.peek().life.busy(&Target::Settings) {
                    self.state.write().reset_target(&Target::Settings);
                }
            }
            SettingsIntent::Reload(FormId::Instructions) => {
                if !self.state.peek().life.busy(&Target::Settings) {
                    self.state.write().reset_target(&Target::Settings);
                    self.load_settings();
                }
            }
            SettingsIntent::RetryLoad => {
                self.load_settings();
                self.load_skills();
            }
            SettingsIntent::InventorySearch(query) => {
                if let Some(inventory) = self.state.write().settings.inventories.first_mut() {
                    inventory.query = query;
                }
            }
            SettingsIntent::InventorySelect(selected) => {
                if let Some(inventory) = self.state.write().settings.inventories.first_mut() {
                    inventory.selected = selected;
                }
            }
            SettingsIntent::InventoryFilter(key, value) => {
                if let Some(inventory) = self.state.write().settings.inventories.first_mut() {
                    match key.as_str() {
                        "kind" => inventory.kind = value,
                        "origin" => inventory.origin = value,
                        "status" => inventory.status = value,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn save_settings(mut self) {
        if !self.session_ready() {
            return;
        }
        let (baseline, value, ticket) = {
            let mut state = self.state.write();
            let Some(form) = state.settings.forms.get(&FormId::Instructions) else {
                return;
            };
            if !form.dirty() || form.state == EditorState::Conflict {
                return;
            }
            let value = form.value("text");
            let baseline = form.saved.get("text").cloned().unwrap_or_default();
            let Some(ticket) = state.life.begin_write(Target::Settings) else {
                return;
            };
            state
                .settings
                .forms
                .get_mut(&FormId::Instructions)
                .unwrap()
                .state = EditorState::Saving;
            (baseline, value, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let current = api::fetch_system_prompt().await;
            if !self.valid(&ticket, true) {
                return;
            }
            match current {
                Ok(current)
                    if current.as_deref().unwrap_or_default() != baseline
                        && current.as_deref().unwrap_or_default() != value =>
                {
                    let mut state = self.state.write();
                    if let Some(form) = state.settings.forms.get_mut(&FormId::Instructions) {
                        form.saved
                            .insert("text".into(), current.unwrap_or_default());
                        form.state = EditorState::Conflict;
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
                Err(_) => {
                    let mut state = self.state.write();
                    if let Some(form) = state.settings.forms.get_mut(&FormId::Instructions) {
                        form.state = EditorState::Failed(
                            "Could not verify current Canvas instructions. Draft kept; try again."
                                .into(),
                        );
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
                _ => {}
            }
            if !self.before_write(&ticket) {
                return;
            }
            let write = api::set_system_prompt(&value).await;
            if !self.valid(&ticket, true) {
                return;
            }
            let result = match write {
                Ok(()) => api::fetch_system_prompt().await,
                Err(error) => Err(error),
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            let success = result.is_ok();
            if let Some(form) = state.settings.forms.get_mut(&FormId::Instructions) {
                match result {
                    Ok(value) => {
                        *form = FormDraft::new(&[("text", &value.unwrap_or_default())]);
                        form.state = EditorState::Saved;
                    }
                    Err(_) => {
                        form.state = EditorState::Failed(
                            "Save or canonical refresh failed. Draft kept; retry is safe.".into(),
                        )
                    }
                }
            }
            state.life.finish_write(&ticket, success);
            state.sync_dirty();
        });
    }

    pub fn loadout_intent(mut self, id: String, intent: LoadoutIntent) {
        let target = Target::Agent(id.clone());
        if self.state.peek().life.busy(&target) {
            return;
        }
        match intent {
            LoadoutIntent::ApplyInstructions => self.save_agent(id, true),
            LoadoutIntent::ResetInstructions => {
                let mut state = self.state.write();
                if let Some(draft) = state.agents.get_mut(&id) {
                    draft.values.instructions = draft.baseline.instructions.clone();
                    draft.state = EditorState::Ready;
                }
                state.sync_dirty();
            }
            LoadoutIntent::Edit(request) => self.navigate(Destination::Editor(request)),
            LoadoutIntent::OpenPicker(PickerKind::Skills) => self.open_skill_picker(id),
            LoadoutIntent::SearchPicker(query) => {
                if let Some(picker) = self
                    .state
                    .write()
                    .agents
                    .get_mut(&id)
                    .and_then(|draft| draft.picker.as_mut())
                {
                    picker.query = query;
                }
            }
            LoadoutIntent::ClosePicker => {
                if let Some(draft) = self.state.write().agents.get_mut(&id) {
                    draft.picker = None;
                }
            }
            LoadoutIntent::Attach(name) => self.attach_skill(id, name, false),
            LoadoutIntent::Remove {
                kind: EditorKind::Skill,
                item_id,
            } => self.attach_skill(id, item_id, true),
            _ => {
                let mut state = self.state.write();
                let Some(draft) = state.agents.get_mut(&id) else {
                    return;
                };
                if !draft.hydrated {
                    return;
                }
                match intent {
                    LoadoutIntent::Name(name) => draft.values.name = name,
                    LoadoutIntent::Instructions(instructions) => {
                        draft.values.instructions = instructions
                    }
                    LoadoutIntent::Model(model) => draft.values.model = model_value(model),
                    LoadoutIntent::Effort(effort) => draft.values.effort = effort_value(effort),
                    LoadoutIntent::ScoutModel(model) => {
                        draft.values.scout_model = model_value(model)
                    }
                    LoadoutIntent::ScoutEffort(effort) => {
                        draft.values.scout_effort = effort_value(effort)
                    }
                    _ => return,
                }
                if draft.state != EditorState::Conflict {
                    draft.state = EditorState::Ready;
                }
                state.sync_dirty();
            }
        }
    }

    pub fn save_agent(mut self, id: String, instructions_only: bool) {
        if !self.session_ready() {
            return;
        }
        if self
            .graph
            .peek()
            .nodes
            .get(&id)
            .is_none_or(|node| node.status == AgentStatus::Terminated || node.is_ephemeral())
        {
            return;
        }
        let part = if instructions_only {
            SavePart::Instructions
        } else {
            SavePart::Configuration
        };
        let (baseline, patch, ticket) = {
            let mut state = self.state.write();
            let Some(draft) = state.agents.get(&id) else {
                return;
            };
            if draft.state == EditorState::Conflict {
                return;
            }
            let Some(patch) = draft.values.patch(&draft.baseline, draft.hydrated, part) else {
                return;
            };
            let baseline = draft.baseline.clone();
            let Some(ticket) = state.life.begin_write(Target::Agent(id.clone())) else {
                return;
            };
            state.agents.get_mut(&id).unwrap().state = EditorState::Saving;
            (baseline, patch, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let current = api::fetch_agent(&id).await;
            if !self.valid(&ticket, true) {
                return;
            }
            match current {
                Ok(response) if !patch.canonical_title_available(&response.title) => {
                    let mut state = self.state.write();
                    if let Some(draft) = state.agents.get_mut(&id) {
                        draft.state = EditorState::Failed("Canonical agent title is unavailable. Rename was not sent; draft kept.".into());
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
                Ok(response) => {
                    let current = AgentValues::from_response(baseline.name.clone(), response);
                    if patch.conflicts(&baseline, &current) {
                        let mut state = self.state.write();
                        if let Some(draft) = state.agents.get_mut(&id) {
                            draft.baseline = current;
                            draft.state = EditorState::Conflict;
                            draft.notice = Some("Changed elsewhere. Draft kept; reset to load current configuration.".into());
                        }
                        state.life.finish_write(&ticket, false);
                        state.sync_dirty();
                        return;
                    }
                }
                Err(_) => {
                    let mut state = self.state.write();
                    if let Some(draft) = state.agents.get_mut(&id) {
                        draft.state = EditorState::Failed(
                            "Could not verify current agent configuration. Draft kept; try again."
                                .into(),
                        );
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
            }
            if !self.before_write(&ticket) {
                return;
            }
            let write = api::update_agent(
                &id,
                patch.name.as_deref(),
                patch.instructions.as_deref(),
                override_ref(&patch.model),
                override_ref(&patch.effort),
                override_ref(&patch.scout_model),
                override_ref(&patch.scout_effort),
            )
            .await;
            if !self.valid(&ticket, true) {
                return;
            }
            let result = match write {
                Ok(_) => api::fetch_agent(&id).await,
                Err(error) => Err(error),
            }
            .and_then(|response| {
                if !patch.canonical_title_available(&response.title) {
                    Err("Canonical agent title is unavailable".into())
                } else {
                    Ok(response)
                }
            });
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            let success = result.is_ok();
            if let Some(draft) = state.agents.get_mut(&id) {
                match result {
                    Ok(response) => {
                        let fresh = AgentValues::from_response(baseline.name.clone(), response);
                        draft.values.reconcile(&baseline, &fresh, part);
                        draft.baseline = fresh.clone();
                        draft.state = EditorState::Saved;
                        draft.notice = None;
                        if let Some(node) = self.graph.write().nodes.get_mut(&id) {
                            node.title = fresh.name;
                            node.prompt_addendum = Some(fresh.instructions);
                            node.model = fresh.model;
                            node.reasoning_effort = fresh.effort;
                            node.skill_scout_model = fresh.scout_model;
                            node.skill_scout_reasoning_effort = fresh.scout_effort;
                            node.config_loaded = true;
                        }
                    }
                    Err(_) => {
                        draft.state = EditorState::Failed(
                            "Save or canonical refresh failed. Draft kept; retry is safe.".into(),
                        )
                    }
                }
            }
            state.life.finish_write(&ticket, success);
            state.sync_dirty();
        });
    }
}

fn model_value(value: ModelSelection) -> Option<String> {
    match value {
        ModelSelection::CanvasDefault => None,
        ModelSelection::Tier(value) | ModelSelection::Direct(value) => Some(value),
    }
}
fn effort_value(value: EffortSelection) -> Option<String> {
    match value {
        EffortSelection::Inherit => None,
        EffortSelection::Explicit(value) => Some(value),
    }
}
fn override_ref(value: &Override<String>) -> Option<Option<&str>> {
    match value {
        Override::Omit => None,
        Override::Clear => Some(None),
        Override::Set(value) => Some(Some(value.as_str())),
    }
}

mod skills;
