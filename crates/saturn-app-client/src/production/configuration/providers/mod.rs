pub(super) mod actions;
mod guard;
mod project;
pub(super) mod state;
pub(super) use guard::Guards;

use super::sections::{SectionGuardCommand, SectionSession, SectionsInput, SectionsOutput};
use crate::helpers::provider_models::{is_builtin, supports_discovery};
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::surfaces::settings::{
    providers::{checklist, ModelsProvidersView, ProviderIntent, RefreshProviders},
    Category,
};
use state::{inputs_target, Snapshot, State};

#[derive(Clone, Copy)]
struct Context {
    state: Signal<State>,
    input: Signal<SectionsInput>,
    claude_status: Signal<Option<crate::models::ClaudeStatus>>,
    claude_revision: Signal<crate::models::ClaudeStatusRequestRevision>,
}
impl Context {
    fn live(&self) -> bool {
        let input = self.input.peek();
        self.state
            .peek()
            .session
            .as_ref()
            .is_some_and(|session| input.accepts(session))
    }
    fn accepts(&self, expected: &SectionSession) -> bool {
        state::same_session(&self.state.peek().session, expected)
            && self.input.peek().accepts(expected)
    }
    fn current(&self, expected: &SectionSession, target: &str, ticket: u64) -> bool {
        self.accepts(expected)
            && self.state.peek().guards.current(target, ticket)
            && (target != "claude:login"
                || self.state.peek().claude_epoch
                    == self.claude_revision.peek().invalidation_epoch())
    }
    fn reload(self) {
        if !self.live() || self.state.peek().loading || self.state.peek().guards.busy() {
            return;
        }
        let mut state = self.state;
        let generation = {
            let mut state = state.write();
            state.loading = true;
            state.load_generation += 1;
            state.load_generation
        };
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        spawn(async move {
            if !self.accepts(&expected) {
                return;
            }
            let result = fetch().await;
            if !self.accepts(&expected)
                || self.state.peek().load_generation != generation
                || self.state.peek().guards.busy()
            {
                return;
            }
            let mut state = self.state;
            let mut state = state.write();
            state.loading = false;
            match result { Ok(fresh) => { state.snapshot = Some(fresh); state.error = None; }
                Err(_) => state.error = Some("Could not load provider/model settings. Existing drafts are retained; refresh to retry.".into()) }
        });
    }
    fn checklist_ui(mut self, row: &str, edit: impl FnOnce(&mut checklist::ChecklistUi)) {
        edit(
            self.state
                .write()
                .checklist_ui
                .entry(row.into())
                .or_default(),
        );
    }
    fn discard(mut self, target: &str) -> bool {
        self.live() && self.state.write().discard(target)
    }
    fn intent(mut self, intent: ProviderIntent) {
        if !self.live() {
            return;
        }
        use ProviderIntent::*;
        match intent {
            Reload => self.reload(),
            Query(value) => self.state.write().query = value,
            Choose(value) => {
                let mut state = self.state;
                let mut state = state.write();
                state.row = match value.as_str() {
                    "custom" => "custom-new".into(),
                    _ => value.clone(),
                };
                state.chosen = value;
            }
            SelectRow(id) => self.state.write().row = id,
            LadderModel(tier, model) => {
                if let Some(tier) = project::tier(&tier) {
                    self.state.write().set_tier_model(tier, &model);
                }
            }
            LadderEffort(tier, level) => {
                let Some(index) = project::tier(&tier)
                    .and_then(|tier| state::TIER_ORDER.iter().position(|t| *t == tier))
                else {
                    return;
                };
                self.state.write().edit_ladder(|draft, snapshot| {
                    if snapshot.levels(&draft.models[index]).contains(&level) {
                        draft.efforts[index] = Some(level);
                    }
                });
            }
            LadderDefault(tier) => {
                if let Some(tier) = project::tier(&tier) {
                    self.state
                        .write()
                        .edit_ladder(|draft, _| draft.default_tier = tier);
                }
            }
            Prefill => {
                let Some(keys) = self.state.peek().snapshot.as_ref().map(|s| s.keys.clone()) else {
                    return;
                };
                let (cheap, normal, powerful) =
                    crate::helpers::provider_models::prefill_tiers(&keys);
                let mut state = self.state.write();
                for (tier, model) in state::TIER_ORDER.into_iter().zip([cheap, normal, powerful]) {
                    if let Some(model) = model {
                        state.set_tier_model(tier, model);
                    }
                }
            }
            Discard(target) => {
                self.discard(&target);
            }
            Key(id, value) | CustomKey(id, value) => {
                let target = if is_builtin(&id) {
                    format!("provider:{id}")
                } else {
                    format!("custom:{id}")
                };
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.edit(&target, !value.is_empty()) {
                    state.keys.insert(target, value);
                }
            }
            CustomField(field, value) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.busy() || state.testing {
                    return;
                }
                match field.as_str() {
                    "name" => state.custom.name = value,
                    "url" => state.custom.url = value,
                    "key" => state.custom.key = value,
                    "protocol" => state.custom.protocol = value,
                    _ => return,
                }
                state.custom.discovered.clear();
                state.selected.clear();
                state.guards.edit("custom:new", true);
            }
            SelectDiscovered(id, selected) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.busy() {
                    return;
                }
                if selected {
                    state.selected.insert(id);
                } else {
                    state.selected.remove(&id);
                }
                state.guards.edit("custom:new", true);
            }
            ModelChecked(row, id, checked) => {
                self.state.write().edit_checklist(&row, |draft, items, _| {
                    draft.set_checked(items, &id, checked)
                });
            }
            UncheckAll(row) => {
                self.state
                    .write()
                    .edit_checklist(&row, |draft, items, _| draft.uncheck_saved(items));
            }
            CheckAllShown(row) => {
                self.state.write().edit_checklist(&row, |draft, items, ui| {
                    for id in checklist::shown_ids(items, ui) {
                        draft.set_checked(items, &id, true);
                    }
                });
            }
            AddManual(row) => {
                self.state.write().edit_checklist(&row, |draft, items, ui| {
                    if draft.add_manual(items, &ui.manual_input) {
                        ui.manual_input.clear();
                    }
                });
            }
            OtherQuery(row, value) => self.checklist_ui(&row, |ui| ui.query = value),
            OtherSort(row, value) => self.checklist_ui(&row, |ui| {
                ui.sort = checklist::ChecklistSort::parse(&value);
            }),
            OtherOpen(row, open) => self.checklist_ui(&row, |ui| ui.open = open),
            ManualModel(row, value) => self.checklist_ui(&row, |ui| ui.manual_input = value),
            ContextField(key, field, value) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.busy() {
                    return;
                }
                let baseline = state
                    .snapshot
                    .as_ref()
                    .and_then(|data| data.context.overrides.get(&key))
                    .cloned()
                    .unwrap_or_default();
                let draft = state
                    .contexts
                    .entry(key.clone())
                    .or_insert_with(|| state::ContextDraft::new(baseline));
                match field {
                    0 => draft.max = value,
                    1 => draft.threshold = value,
                    2 => draft.retain = value,
                    3 => draft.output = value,
                    _ => return,
                }
                let dirty = draft.dirty();
                state.guards.edit(&format!("context:{key}"), dirty);
            }
            ClaudeCode(value) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.edit("claude:login", !value.is_empty()) {
                    state.claude_code = value;
                }
            }
            CodexRedirect(value) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.edit("codex:login", !value.is_empty()) {
                    state.redirect = value;
                }
            }
            action => self.action(action),
        }
    }
}
async fn fetch() -> Result<Snapshot, String> {
    let keys = api::fetch_provider_keys().await?;
    let mut catalogs = std::collections::BTreeMap::new();
    for provider in crate::helpers::provider_models::PROVIDERS {
        if keys.get(provider.id) && supports_discovery(provider.id) {
            if let Some(catalog) = api::fetch_provider_catalog(provider.id).await? {
                catalogs.insert(provider.id.to_string(), catalog);
            }
        }
    }
    let (custom, models, context) = futures_util::future::try_join3(
        api::fetch_custom_providers(),
        api::fetch_models(),
        api::fetch_model_context(),
    )
    .await?;
    let (tiers, default_tier, effort) = futures_util::future::try_join3(
        api::fetch_tier_models(),
        api::fetch_default_tier(),
        api::fetch_default_reasoning_effort(),
    )
    .await?;
    Ok(Snapshot {
        keys,
        custom,
        models,
        tiers,
        default_tier,
        effort,
        context,
        codex: api::fetch_codex_status().await?,
        claude: api::fetch_claude_status().await?,
        catalogs,
    })
}

pub fn use_sections(input: SectionsInput) -> SectionsOutput {
    let mut latest = use_signal(|| input.clone());
    if *latest.peek() != input {
        latest.set(input.clone());
    }
    let state = use_signal(State::default);
    let context = Context {
        state,
        input: latest,
        claude_status: use_context(),
        claude_revision: use_context(),
    };
    let mut observed_claude_epoch =
        use_signal(|| context.claude_revision.read().invalidation_epoch());
    use_effect(move || {
        let epoch = context.claude_revision.read().invalidation_epoch();
        if epoch != observed_claude_epoch() {
            observed_claude_epoch.set(epoch);
            let mut state = state;
            state.write().invalidate_claude();
        }
    });
    use_effect(move || {
        let input = latest.read().clone();
        if state.peek().session != input.session {
            let mut state = state;
            state.write().reset_session(input.session.clone());
        }
        if input.active == Some(Category::Models)
            && state.peek().snapshot.is_none()
            && !state.peek().loading
            && state.peek().error.is_none()
        {
            context.reload();
        }
    });
    let connections = super::connections::use_connections(input.clone());
    let model_guard = use_callback(move |command: SectionGuardCommand| {
        if !context.live() {
            return false;
        }
        let SectionGuardCommand::Discard(target) = command;
        context.discard(&target)
    });
    let connection_guard = connections.on_guard;
    let on_guard = use_callback(move |command: SectionGuardCommand| {
        let SectionGuardCommand::Discard(target) = &command;
        if target.starts_with("provider:")
            || target.starts_with("custom:")
            || target.starts_with("context:")
            || target.starts_with("tier:")
            || target.starts_with("codex:")
            || target.starts_with("claude:")
            || target.starts_with("models:")
            || target.starts_with("discover:")
        {
            model_guard.call(command)
        } else {
            connection_guard.call(command)
        }
    });
    let connection_targets = connections.read_targets;
    let read_targets = use_callback(move |_| {
        let mut targets = if context.live() {
            context.state.peek().targets()
        } else {
            Vec::new()
        };
        targets.extend(connection_targets.call(()));
        targets
    });
    let mut targets = if state.peek().session == input.session {
        state.read().targets()
    } else {
        Vec::new()
    };
    targets.extend(connections.targets);
    let data = if context.live() {
        let mut snapshot_state = state.read().clone();
        if context
            .claude_status
            .read()
            .as_ref()
            .is_some_and(|s| s.needs_relogin)
        {
            if let Some(snapshot) = &mut snapshot_state.snapshot {
                snapshot.claude =
                    crate::models::status_after_auth_invalidation(snapshot.claude.take());
            }
        }
        project::project(&snapshot_state)
    } else {
        Default::default()
    };
    SectionsOutput {
        models: rsx! { ModelsProvidersView { data, external_refresh: true, on_intent: move |intent| context.intent(intent) } },
        models_actions: rsx! { RefreshProviders { on_intent: move |intent| context.intent(intent) } },
        connections: connections.connections,
        overlays: connections.overlays,
        targets,
        on_guard,
        read_targets,
    }
}
