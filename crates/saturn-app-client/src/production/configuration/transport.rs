use dioxus::prelude::*;
use saturn_app_client::surfaces::{loadout::*, settings::*, EditorKind, EditorRequest};
use saturn_app_client::ui::EditorState;

use super::{
    data::{AgentDraft, AgentValues, ConfigurationState, Destination, SkillFork},
    draft::SavePart,
    lifecycle::{Override, Target, Ticket},
};
use crate::{
    models::{AgentNode, AgentStatus, CurrentUserState, GraphState, ToastState, UiState},
    net::api,
};

#[derive(Clone, Copy, PartialEq)]
pub struct Context {
    pub state: Signal<ConfigurationState>,
    pub agent_reads: Signal<std::collections::HashMap<String, Ticket>>,
    pub graph: Signal<GraphState>,
    pub user: Signal<CurrentUserState>,
    pub ui: Signal<UiState>,
    /// The shared expiring notification stack.
    pub toasts: Signal<ToastState>,
    pub sections: Signal<super::sections::SectionCoordinator>,
    pub on_navigate: EventHandler<saturn_app_client::surfaces::shell::ShellIntent>,
}

struct AgentRead {
    reads: Signal<std::collections::HashMap<String, Ticket>>,
    id: String,
    ticket: Ticket,
}

impl Drop for AgentRead {
    fn drop(&mut self) {
        if let Ok(mut reads) = self.reads.try_write() {
            if reads.get(&self.id) == Some(&self.ticket) {
                reads.remove(&self.id);
            }
        }
    }
}

impl Context {
    pub(super) fn session_ready(self) -> bool {
        let user = self.user_id();
        user.is_some()
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.user == user && !state.signing_out)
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
    pub(super) fn valid(self, ticket: &Ticket, write: bool) -> bool {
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
    pub(super) fn before_write(mut self, ticket: &Ticket) -> bool {
        if !self.valid(ticket, true) {
            return false;
        }
        let capable = match &ticket.target {
            Target::Agent(id) => self.graph.try_peek().is_ok_and(|graph| {
                graph.nodes.get(id).is_some_and(|node| {
                    node.status != AgentStatus::Terminated && !node.is_ephemeral()
                })
            }),
            Target::Settings | Target::Skill(_) | Target::Integration(_) => true,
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

    pub(super) fn selected(self) -> Option<String> {
        self.ui.peek().selected_node.clone()
    }

    pub fn navigate(self, destination: Destination) {
        if self.admit_navigation(destination.clone()) {
            self.perform(destination);
        }
    }

    pub fn request_navigation(
        self,
        intent: saturn_app_client::surfaces::shell::ShellIntent,
    ) -> bool {
        use saturn_app_client::surfaces::shell::{AgentAction, ShellIntent};
        let changes_agent = matches!(&intent, ShellIntent::AgentAction {agent_id,..} if self.selected().as_ref()!=Some(agent_id));
        if !changes_agent
            && !matches!(
                intent,
                ShellIntent::NewChat
                    | ShellIntent::CreateAgent
                    | ShellIntent::CreateAgentNamed(_)
                    | ShellIntent::SelectAgent(_)
                    | ShellIntent::FilesGoToMessage { .. }
                    | ShellIntent::OpenRequest { .. }
                    | ShellIntent::AgentAction {
                        action: AgentAction::Ask | AgentAction::Duplicate,
                        ..
                    }
            )
        {
            return true;
        }
        let switch_target = switch_target(&intent);
        if !self.admit_navigation(Destination::ExternalNavigation(intent)) {
            return false;
        }
        self.leave_for(switch_target);
        true
    }

    /// Close the editor and Settings for an admitted navigation. A plain agent
    /// switch keeps the Loadout drawer open (the switch preserves the
    /// drawer) and loads the new agent's Loadout; anything else closes it.
    fn leave_for(mut self, switch_target: Option<String>) {
        let keep = {
            let mut state = self.state.write();
            state.editor = None;
            state.settings.open = false;
            state.loadout &= switch_target.is_some();
            state.loadout
        };
        if let Some(id) = switch_target.filter(|_| keep) {
            self.load_agent(id, false);
        }
    }

    fn admit_navigation(mut self, destination: Destination) -> bool {
        if !self.session_ready() {
            return false;
        }
        if self.state.peek().deferred.is_some() {
            return false;
        }
        let targets = self
            .state
            .peek()
            .closing_targets(&destination, self.selected().as_deref());
        if targets.contains(&Target::Settings)
            || matches!(destination, Destination::ExternalNavigation(_))
        {
            if let Some(target) = self
                .sections
                .peek()
                .targets()
                .into_iter()
                .find(|target| target.blocks_close())
            {
                let mut state = self.state.write();
                state.section_guard = Some(target.id);
                state.deferred = Some(destination);
                return false;
            }
        }
        {
            let mut state = self.state.write();
            state.sync_dirty();
            for target in targets {
                if !state.life.request_close(target) {
                    state.deferred = Some(destination);
                    return false;
                }
            }
        }
        true
    }

    fn perform(mut self, destination: Destination) {
        match destination {
            Destination::ExternalNavigation(intent) => {
                self.state.write().deferred = None;
                self.leave_for(switch_target(&intent));
                if self.session_ready() {
                    self.on_navigate.call(intent);
                }
            }
            destination @ (Destination::Settings | Destination::SettingsCategory(_)) => {
                {
                    let mut state = self.state.write();
                    state.editor = None;
                    state.loadout = false;
                    state.settings.open = true;
                    if let Destination::SettingsCategory(category) = destination {
                        state.settings.category = category;
                        state.settings.query.clear();
                        state.settings.highlight = None;
                    }
                }
                self.load_settings();
                self.load_skills();
                self.load_integration_inventory();
            }
            Destination::Loadout(id) => {
                {
                    let mut state = self.state.write();
                    state.editor = None;
                    state.settings.open = false;
                    state.loadout = true;
                }
                if self.selected().as_ref() != Some(&id) {
                    self.on_navigate.call(
                        saturn_app_client::surfaces::shell::ShellIntent::SelectAgent(id.clone()),
                    );
                }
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
            Destination::SignOut => {
                let epoch = self.state.peek().life.session;
                self.state.write().signing_out = true;
                spawn(async move {
                    let valid = || {
                        self.state.try_peek().is_ok_and(|state| {
                            state.life.session == epoch && state.user == self.user_id()
                        })
                    };
                    if !valid() {
                        return;
                    }
                    let _ = api::logout().await;
                    if valid() {
                        let mut user = self.user.write();
                        user.user = None;
                        user.error = None;
                    }
                });
            }
        }
    }

    pub fn keep_editing(mut self) {
        let mut state = self.state.write();
        state.life.cancel_close();
        state.section_guard = None;
        state.deferred = None;
    }

    pub fn discard_section(mut self, id: String) {
        if self.state.peek().section_guard.as_ref() != Some(&id) {
            return;
        }
        let target = self
            .sections
            .peek()
            .targets()
            .into_iter()
            .find(|target| target.id == id);
        if target.is_some_and(|target| !target.can_discard()) {
            return;
        }
        if !self
            .sections
            .peek()
            .command(super::sections::SectionGuardCommand::Discard(id))
        {
            return;
        }
        let next = {
            let mut state = self.state.write();
            state.section_guard = None;
            state.deferred.take()
        };
        if let Some(next) = next {
            self.navigate(next);
        }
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

    pub fn load_agent(self, id: String, refresh: bool) {
        self.try_load_agent(id, refresh);
    }

    fn begin_agent_read(
        mut self,
        id: String,
        refresh: bool,
    ) -> Option<(AgentNode, Ticket, AgentRead)> {
        if !self.session_ready() {
            return None;
        }
        let node = self.graph.peek().nodes.get(&id).cloned()?;
        if id.starts_with("local-") {
            return None;
        }
        if self.agent_reads.peek().contains_key(&id) {
            return None;
        }
        {
            let state = self.state.peek();
            if state.user.is_none() || state.life.busy(&Target::Agent(id.clone())) {
                return None;
            }
            if state
                .agents
                .get(&id)
                .is_some_and(|draft| !refresh || draft.loading)
            {
                return None;
            }
        }
        let ticket = {
            let mut state = self.state.write();
            let draft = state
                .agents
                .entry(id.clone())
                .or_insert_with(|| AgentDraft::new(&node));
            draft.loading = !draft.hydrated;
            draft.skills_ready = false;
            state.life.begin_read(Target::Agent(id.clone()))
        };
        self.agent_reads.write().insert(id.clone(), ticket.clone());
        let read = AgentRead {
            reads: self.agent_reads,
            id: id.clone(),
            ticket: ticket.clone(),
        };
        Some((node, ticket, read))
    }

    pub(super) fn try_load_agent(mut self, id: String, refresh: bool) -> bool {
        let Some((node, ticket, read)) = self.begin_agent_read(id.clone(), refresh) else {
            return false;
        };
        spawn(async move {
            let _read = read;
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
                    if draft.values.observe_remote(&mut draft.baseline, values) {
                        draft.notice = Some("Agent configuration changed elsewhere. Draft kept; reset before applying.".into());
                        draft.state = EditorState::Conflict;
                    } else if !draft.dirty() {
                        draft.state = EditorState::Ready;
                    }
                    draft.hydrated = true;
                }
                Err(_) => {
                    draft.notice =
                        Some("Could not load agent configuration. Retry before saving.".into());
                }
            }
            match integrations {
                Ok(items) => {
                    draft.integrations = items
                        .into_iter()
                        .map(|item| super::data::attached_integration(item, local_time))
                        .collect()
                }
                Err(_) => {
                    draft.notice = Some(
                        "Could not refresh attached integrations. Existing rows are retained."
                            .into(),
                    )
                }
            }
            if self.ui.peek().selected_node.as_ref() == Some(&id) {
                state.complete_skills(&ticket, skills);
            }
            state.sync_dirty();
        });
        true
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
                if super::data::live_settings_categories().contains(&category) =>
            {
                self.state.write().settings.category = category;
            }
            SettingsIntent::Search(query) => self.state.write().settings.query = query,
            SettingsIntent::SearchResult(category, highlight)
                if super::data::live_settings_categories().contains(&category) =>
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
                self.load_integration_inventory();
            }
            SettingsIntent::InventorySearch(query) => {
                if let Some(inventory) = self.state.write().settings.inventory_mut() {
                    inventory.query = query;
                }
            }
            SettingsIntent::InventorySelect(selected) => {
                if let Some(inventory) = self.state.write().settings.inventory_mut() {
                    inventory.selected = selected.clone();
                }
                if let Some(id) = selected {
                    let category = self.state.peek().settings.category;
                    match category {
                        Category::Skills => self.load_skill_detail(id),
                        Category::Integrations => self.load_integration_detail(id),
                        _ => {}
                    }
                }
            }
            SettingsIntent::InventoryFilter(key, value) => {
                if let Some(inventory) = self.state.write().settings.inventory_mut() {
                    match key.as_str() {
                        "kind" => inventory.kind = value,
                        "origin" => inventory.origin = value,
                        "status" => inventory.status = value,
                        "association" => inventory.association = value,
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
            LoadoutIntent::ApplyInstructions => self.save_agent(id, SavePart::Instructions),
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
            LoadoutIntent::OpenPicker(PickerKind::Integrations) => self.open_integration_picker(id),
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
            LoadoutIntent::Attach(name) => {
                let integration = self
                    .state
                    .peek()
                    .agents
                    .get(&id)
                    .and_then(|draft| draft.picker.as_ref())
                    .is_some_and(|picker| picker.kind == PickerKind::Integrations);
                if integration {
                    self.attach_integration(id, name);
                } else {
                    self.attach_skill(id, name, false);
                }
            }
            LoadoutIntent::Remove {
                kind: EditorKind::Skill,
                item_id,
            } => self.attach_skill(id, item_id, true),
            LoadoutIntent::Remove { kind: _, item_id } => {
                self.confirm_integration(super::integrations::Mutation::Detach {
                    agent: id,
                    id: item_id,
                })
            }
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
                    LoadoutIntent::Model(model) => {
                        let (direct, tier) = match model {
                            ModelSelection::Inherit => (None, None),
                            ModelSelection::Chat => return,
                            ModelSelection::Tier(value) => (None, Some(value)),
                            ModelSelection::Direct(value) => (Some(value), None),
                        };
                        draft.values.model = direct;
                        draft.values.model_tier = tier;
                    }
                    LoadoutIntent::Effort(effort) => draft.values.effort = effort_value(effort),
                    LoadoutIntent::ScoutModel(kind, model) => {
                        draft.values.scouts[kind].model = model_value(model)
                    }
                    LoadoutIntent::ScoutEffort(kind, effort) => {
                        draft.values.scouts[kind].effort = effort_value(effort)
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

    pub fn save_agent(mut self, id: String, part: SavePart) {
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
                override_ref(&patch.model_tier),
                override_ref(&patch.effort),
                Scouts::from_fn(|kind| ScoutConfig {
                    model: override_ref(&patch.scouts[kind].model),
                    effort: override_ref(&patch.scouts[kind].effort),
                }),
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
                        let conflict = draft.values.pending_conflict(&baseline, &fresh, part);
                        draft.values.reconcile(&baseline, &fresh, part);
                        draft.baseline = fresh.clone();
                        draft.state = if conflict {
                            EditorState::Conflict
                        } else {
                            EditorState::Saved
                        };
                        draft.notice = conflict.then(|| "Other configuration changed elsewhere. Unapplied draft kept; reset before applying.".into());
                        if let Some(node) = self.graph.write().nodes.get_mut(&id) {
                            node.title = fresh.name;
                            node.prompt_addendum = Some(fresh.instructions);
                            node.model = fresh.model;
                            node.model_tier = fresh.model_tier;
                            node.model_binding_edited = false;
                            node.reasoning_effort = fresh.effort;
                            node.skill_scout_model = fresh.scouts.skill.model;
                            node.skill_scout_reasoning_effort = fresh.scouts.skill.effort;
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
        ModelSelection::Inherit => None,
        ModelSelection::Chat => Some("@chat".into()),
        ModelSelection::Tier(value) | ModelSelection::Direct(value) => Some(value),
    }
}
fn effort_value(value: EffortSelection) -> Option<String> {
    match value {
        EffortSelection::Inherit => None,
        EffortSelection::Explicit(value) => Some(value),
    }
}
pub(super) fn override_ref(value: &Override<String>) -> Option<Option<&str>> {
    match value {
        Override::Omit => None,
        Override::Clear => Some(None),
        Override::Set(value) => Some(Some(value.as_str())),
    }
}

mod skills;

/// Browser-local short date-time for an RFC3339 instant.
fn local_time(rfc3339: &str) -> Option<String> {
    let ms = js_sys::Date::parse(rfc3339);
    ms.is_finite()
        .then(|| crate::helpers::format::format_local_datetime(ms / 1000.))
}

fn switch_target(intent: &saturn_app_client::surfaces::shell::ShellIntent) -> Option<String> {
    match intent {
        saturn_app_client::surfaces::shell::ShellIntent::SelectAgent(id) => Some(id.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::super::sections::{SectionCoordinator, SectionGuardCommand, SectionTarget};
    use super::*;
    use crate::models::User;
    use saturn_app_client::surfaces::shell::ShellIntent;
    #[test]
    fn hydrated_refreshes_coalesce_and_replay_the_last_invalidation() {
        fn root() -> Element {
            let node = AgentNode::new("a".into(), "A".into(), None, None, None);
            let state = use_signal(|| {
                let mut state = ConfigurationState {
                    user: Some("u".into()),
                    ..Default::default()
                };
                let mut draft = AgentDraft::new(&node);
                draft.loading = false;
                draft.hydrated = true;
                state.agents.insert("a".into(), draft);
                state
            });
            let context = Context {
                state,
                agent_reads: use_signal(Default::default),
                sections: use_signal(SectionCoordinator::default),
                graph: use_signal(|| GraphState {
                    nodes: [("a".into(), node)].into(),
                    ..Default::default()
                }),
                user: use_signal(|| CurrentUserState {
                    user: Some(User {
                        id: "u".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ui: use_signal(UiState::default),
                toasts: use_signal(ToastState::default),
                on_navigate: EventHandler::new(|_| {}),
            };
            let (_, _, held) = context.begin_agent_read("a".into(), true).unwrap();
            assert!(!state.peek().agents["a"].loading);
            assert!(context.begin_agent_read("a".into(), true).is_none());
            let seen = (1, 0, 0);
            for revision in [(2, 0, 0), (3, 1, 0)] {
                assert!(!super::super::lifecycle::needs_agent_refresh(
                    revision,
                    Some(&seen),
                    false,
                    context.agent_reads.peek().contains_key("a"),
                ));
            }
            drop(held);
            assert!(super::super::lifecycle::needs_agent_refresh(
                (3, 1, 0),
                Some(&seen),
                false,
                context.agent_reads.peek().contains_key("a"),
            ));
            let (_, _, replay) = context.begin_agent_read("a".into(), true).unwrap();
            assert!(context.begin_agent_read("a".into(), true).is_none());
            drop(replay);
            assert!(context.agent_reads.peek().is_empty());
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }

    #[test]
    fn external_navigation_keeps_one_intent_rechecks_live_guards_and_resumes_once() {
        fn root() -> Element {
            let mut dirty = use_signal(|| true);
            let mut pending = use_signal(|| false);
            let mut resumes = use_signal(Vec::<ShellIntent>::new);
            let mut state = use_signal(|| ConfigurationState {
                user: Some("u".into()),
                ..Default::default()
            });
            let sections = use_signal(|| SectionCoordinator {
                readers: vec![Callback::new(move |_| {
                    vec![SectionTarget {
                        id: "personal".into(),
                        dirty: *dirty.peek(),
                        pending: *pending.peek(),
                        ..Default::default()
                    }]
                })],
                guards: vec![Callback::new(move |command| {
                    if !matches!(command, SectionGuardCommand::Discard(_)) || *pending.peek() {
                        return false;
                    }
                    dirty.set(false);
                    true
                })],
            });
            let mut context = Context {
                state,
                agent_reads: use_signal(Default::default),
                sections,
                graph: use_signal(GraphState::default),
                user: use_signal(|| CurrentUserState {
                    user: Some(User {
                        id: "u".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ui: use_signal(UiState::default),
                toasts: use_signal(ToastState::default),
                on_navigate: EventHandler::new(move |intent| resumes.write().push(intent)),
            };
            assert!(!context.request_navigation(ShellIntent::SelectAgent("a".into())));
            assert!(!context.request_navigation(ShellIntent::SelectAgent("b".into())));
            assert!(
                matches!(state.peek().deferred,Some(Destination::ExternalNavigation(ShellIntent::SelectAgent(ref id))) if id=="a")
            );
            pending.set(true);
            context.discard_section("personal".into());
            assert!(resumes.peek().is_empty());
            pending.set(false);
            context.discard_section("personal".into());
            assert_eq!(&*resumes.peek(), &[ShellIntent::SelectAgent("a".into())]);
            context.discard_section("personal".into());
            assert_eq!(resumes.peek().len(), 1);
            dirty.set(true);
            assert!(!context.request_navigation(ShellIntent::NewChat));
            context.keep_editing();
            assert!(state.peek().deferred.is_none());
            assert!(*dirty.peek());
            dirty.set(false);
            context.ui.write().selected_node = Some("current".into());
            context.navigate(Destination::Loadout("other".into()));
            assert_eq!(context.ui.peek().selected_node.as_deref(), Some("current"));
            assert_eq!(
                resumes.peek().last(),
                Some(&ShellIntent::SelectAgent("other".into()))
            );
            state.write().loadout = true;
            assert!(context.request_navigation(ShellIntent::SelectAgent("third".into())));
            assert!(state.peek().loadout, "agent switch keeps the drawer open");
            assert!(context.request_navigation(ShellIntent::NewChat));
            assert!(!state.peek().loadout, "other navigation closes the drawer");
            dirty.set(true);
            let named = ShellIntent::CreateAgentNamed("Orchid".into());
            let before = resumes.peek().len();
            assert!(!context.request_navigation(named.clone()));
            assert_eq!(resumes.peek().len(), before);
            pending.set(true);
            context.discard_section("personal".into());
            assert_eq!(resumes.peek().len(), before);
            pending.set(false);
            context.discard_section("personal".into());
            assert_eq!(resumes.peek().last(), Some(&named));
            context.discard_section("personal".into());
            assert_eq!(resumes.peek().len(), before + 1);

            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
    #[test]
    fn file_origin_is_deferred_whole_kept_or_resumed_only_after_live_guard_admission() {
        fn root() -> Element {
            let mut pending = use_signal(|| false);
            let mut dirty = use_signal(|| true);
            let mut state = use_signal(|| ConfigurationState {
                user: Some("u".into()),
                ..Default::default()
            });
            state.write().settings.open = true;
            let mut resumes = use_signal(Vec::<ShellIntent>::new);
            let context = Context {
                state,
                agent_reads: use_signal(Default::default),
                sections: use_signal(|| SectionCoordinator {
                    readers: vec![Callback::new(move |_| {
                        vec![SectionTarget {
                            id: "management:operation".into(),
                            pending: *pending.peek(),
                            dirty: *dirty.peek(),
                            ..Default::default()
                        }]
                    })],
                    guards: vec![Callback::new(move |command| {
                        if command != SectionGuardCommand::Discard("management:operation".into())
                            || *pending.peek()
                        {
                            return false;
                        }
                        dirty.set(false);
                        true
                    })],
                }),
                graph: use_signal(GraphState::default),
                user: use_signal(|| CurrentUserState {
                    user: Some(User {
                        id: "u".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ui: use_signal(|| UiState {
                    selected_node: Some("current".into()),
                    ..Default::default()
                }),
                toasts: use_signal(ToastState::default),
                on_navigate: EventHandler::new(move |intent| resumes.write().push(intent)),
            };
            let intent = ShellIntent::FilesGoToMessage {
                agent_id: "source".into(),
                filename: "exact.png".into(),
                mime_type: "image/png".into(),
                created_at: 10.2,
            };
            assert!(!context.request_navigation(intent.clone()));
            assert!(resumes.peek().is_empty());
            assert!(state.peek().settings.open);
            assert_eq!(context.ui.peek().selected_node.as_deref(), Some("current"));
            context.keep_editing();
            assert!(state.peek().deferred.is_none());
            assert!(*dirty.peek());
            assert!(!context.request_navigation(intent.clone()));
            pending.set(true);
            context.discard_section("management:operation".into());
            assert!(resumes.peek().is_empty());
            pending.set(false);
            context.discard_section("management:operation".into());
            assert_eq!(&*resumes.peek(), &[intent]);
            assert!(!state.peek().settings.open);
            context.discard_section("management:operation".into());
            assert_eq!(resumes.peek().len(), 1);
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }

    #[test]
    fn every_exposed_settings_category_supports_direct_and_search_navigation() {
        fn root() -> Element {
            let mut state = use_signal(ConfigurationState::default);
            let context = Context {
                state,
                agent_reads: use_signal(Default::default),
                sections: use_signal(SectionCoordinator::default),
                graph: use_signal(GraphState::default),
                user: use_signal(CurrentUserState::default),
                ui: use_signal(UiState::default),
                toasts: use_signal(ToastState::default),
                on_navigate: EventHandler::new(|_| {}),
            };
            for category in super::super::data::live_settings_categories() {
                context.settings_intent(SettingsIntent::Navigate(category));
                assert_eq!(state.peek().settings.category, category);
                state.write().settings.query = "search".into();
                context.settings_intent(SettingsIntent::SearchResult(category, "control".into()));
                assert_eq!(state.peek().settings.category, category);
                assert_eq!(state.peek().settings.highlight.as_deref(), Some("control"));
                assert!(state.peek().settings.query.is_empty());
            }
            for category in Category::ALL {
                if super::super::data::live_settings_categories().contains(&category) {
                    continue;
                }
                let before = state.peek().settings.category;
                context.settings_intent(SettingsIntent::Navigate(category));
                context
                    .settings_intent(SettingsIntent::SearchResult(category, "unsupported".into()));
                assert_eq!(state.peek().settings.category, before);
            }
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
    #[test]
    fn context_menu_open_is_non_navigational_but_different_agent_action_retains_whole_guarded_intent(
    ) {
        fn root() -> Element {
            let mut state = use_signal(|| ConfigurationState {
                user: Some("u".into()),
                ..Default::default()
            });
            state.write().settings.open = true;
            let mut resumed = use_signal(Vec::<ShellIntent>::new);
            let mut dirty = use_signal(|| true);
            let context = Context {
                state,
                agent_reads: use_signal(Default::default),
                sections: use_signal(|| SectionCoordinator {
                    readers: vec![Callback::new(move |_| {
                        vec![SectionTarget {
                            id: "personal".into(),
                            dirty: *dirty.peek(),
                            ..Default::default()
                        }]
                    })],
                    guards: vec![Callback::new(move |command| {
                        if command == SectionGuardCommand::Discard("personal".into()) {
                            dirty.set(false);
                            true
                        } else {
                            false
                        }
                    })],
                }),
                graph: use_signal(GraphState::default),
                user: use_signal(|| CurrentUserState {
                    user: Some(User {
                        id: "u".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ui: use_signal(|| UiState {
                    selected_node: Some("current".into()),
                    ..Default::default()
                }),
                toasts: use_signal(ToastState::default),
                on_navigate: EventHandler::new(move |intent| resumed.write().push(intent)),
            };
            assert!(context.request_navigation(ShellIntent::OpenAgentMenu {
                agent_id: "other".into(),
                x: 40.,
                y: 80.
            }));
            assert_eq!(context.ui.peek().selected_node.as_deref(), Some("current"));
            assert!(state.peek().settings.open);
            assert!(*dirty.peek());
            assert!(state.peek().deferred.is_none());
            let action = ShellIntent::AgentAction {
                agent_id: "other".into(),
                action: saturn_app_client::surfaces::shell::AgentAction::ToggleFavorite,
            };
            assert!(!context.request_navigation(action.clone()));
            assert_eq!(context.ui.peek().selected_node.as_deref(), Some("current"));
            assert!(resumed.peek().is_empty());
            context.keep_editing();
            assert!(*dirty.peek());
            assert!(state.peek().deferred.is_none());
            assert!(!context.request_navigation(action.clone()));
            context.discard_section("personal".into());
            assert_eq!(&*resumed.peek(), &[action]);
            assert_eq!(context.ui.peek().selected_node.as_deref(), Some("current"));
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
}
