pub(super) mod actions;
mod guard;
mod project;
pub(super) mod state;
pub(super) use guard::Guards;

use super::sections::{use_latest_input, use_section, Section, SectionSession, SectionsInput};
use crate::components::shell::settings_modal::codex_sign_in::{
    poll_pause, read_status, use_sign_in_poll,
};
use crate::helpers::provider_models::{is_builtin, prefill_tiers, supports_discovery};
use crate::models::{CodexStatus, TierName};
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::surfaces::settings::{
    providers::{checklist, ModelsProvidersView, ProviderIntent, RefreshProviders},
    Category,
};
use state::{inputs_target, Snapshot, State};
use std::future::Future;

#[derive(Clone, Copy)]
struct Context {
    state: Signal<State>,
    input: Signal<SectionsInput>,
}
impl Context {
    fn live(&self) -> bool {
        self.input.peek().live(self.state.peek().session.as_ref())
    }
    fn accepts(&self, expected: &SectionSession) -> bool {
        self.state.peek().session.as_ref() == Some(expected) && self.input.peek().accepts(expected)
    }
    fn current(&self, expected: &SectionSession, target: &str, ticket: u64) -> bool {
        self.accepts(expected) && self.state.peek().guards.current(target, ticket)
    }
    fn reload(mut self) {
        if !self.live() || self.state.peek().loading || self.state.peek().guards.busy() {
            return;
        }
        let generation = {
            let mut state = self.state.write();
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
            let mut state = self.state.write();
            state.loading = false;
            match result { Ok(fresh) => { state.adopt(fresh); state.error = None; }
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
                let mut state = self.state.write();
                state.row = match value.as_str() {
                    "custom" => "custom-new".into(),
                    _ => value.clone(),
                };
                state.chosen = value;
            }
            SelectRow(id) => self.state.write().row = id,
            LadderModel(tier, model) => {
                if let Some(tier) = state::tier(&tier) {
                    self.state.write().set_tier_model(tier, &model);
                }
            }
            LadderEffort(tier, level) => {
                let Some(index) = TierName::ALL.iter().position(|t| t.as_str() == tier) else {
                    return;
                };
                self.state.write().edit_ladder(|draft, snapshot| {
                    if snapshot.levels(&draft.models[index]).contains(&level) {
                        draft.efforts[index] = Some(level);
                    }
                });
            }
            LadderDefault(tier) => {
                if let Some(tier) = state::tier(&tier) {
                    self.state
                        .write()
                        .edit_ladder(|draft, _| draft.default_tier = tier);
                }
            }
            Prefill => {
                let state = self.state.peek();
                let snapshot = state.snapshot.as_ref();
                let Some(models) = snapshot.and_then(|s| prefill_tiers(&s.keys)) else {
                    return;
                };
                drop(state);
                let mut state = self.state.write();
                for (tier, model) in TierName::ALL.into_iter().zip(models) {
                    state.set_tier_model(tier, model);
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
                let mut state = self.state.write();
                if state.guards.edit(&target, !value.is_empty()) {
                    state.keys.insert(target, value);
                }
            }
            CustomField(field, value) => {
                let mut state = self.state.write();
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
                let mut state = self.state.write();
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
                let mut state = self.state.write();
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
            CodexRedirect(value) => {
                let mut state = self.state.write();
                if state.guards.edit("codex:login", !value.is_empty()) {
                    state.redirect = value;
                }
            }
            action => self.action(action),
        }
    }
}
async fn fetch() -> Result<Snapshot, String> {
    use futures_util::future::{try_join3, try_join4};
    let keyed = async {
        let keys = api::fetch_provider_keys().await?;
        let mut catalogs = std::collections::BTreeMap::new();
        for provider in crate::helpers::provider_models::PROVIDERS {
            if keys.get(provider.id) && supports_discovery(provider.id) {
                if let Some(catalog) = api::fetch_provider_catalog(provider.id).await? {
                    catalogs.insert(provider.id.to_string(), catalog);
                }
            }
        }
        Ok((keys, catalogs))
    };
    let ((keys, catalogs), (custom, models, context), (tiers, default_tier, effort), codex) =
        try_join4(
            keyed,
            try_join3(
                api::fetch_custom_providers(),
                api::fetch_models(),
                api::fetch_model_context(),
            ),
            try_join3(
                api::fetch_tier_models(),
                api::fetch_default_tier(),
                api::fetch_default_reasoning_effort(),
            ),
            api::fetch_codex_status(),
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
        codex,
        catalogs,
    })
}

/// Follows a sign-in while its step is on screen. `ended` reloads; while that
/// fails or is refused, the step stays and the next poll tries again.
fn use_pending_sign_in<P, S>(
    state: Signal<State>,
    input: Signal<SectionsInput>,
    pause: impl Fn(u32) -> P + Copy + 'static,
    read: impl Fn() -> S + Copy + 'static,
    ended: impl FnMut(CodexStatus) + Copy + 'static,
) where
    P: Future<Output = ()> + 'static,
    S: Future<Output = Option<CodexStatus>> + 'static,
{
    let is_shown =
        move || input.read().active == Some(Category::Models) && state.read().sign_in_pending();
    use_sign_in_poll(is_shown, pause, read, ended);
}

pub struct ModelsOutput {
    pub content: Element,
    /// Models-wide actions shown beside the category title.
    pub actions: Element,
    pub section: Section,
}

pub fn use_models(input: SectionsInput) -> ModelsOutput {
    let latest = use_latest_input(&input);
    let mut state = use_signal(State::default);
    let context = Context {
        state,
        input: latest,
    };
    use_effect(move || {
        let input = latest.read().clone();
        if state.peek().session != input.session {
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
    use_pending_sign_in(state, latest, poll_pause, read_status, move |_| {
        context.reload()
    });
    let data = if context.live() && input.active == Some(Category::Models) {
        project::project(&state.read())
    } else {
        Default::default()
    };
    ModelsOutput {
        content: rsx! { ModelsProvidersView { data, on_intent: move |intent| context.intent(intent) } },
        actions: rsx! { RefreshProviders { on_intent: move |intent| context.intent(intent) } },
        section: use_section(
            state,
            latest,
            |state| state.session.as_ref(),
            State::targets,
            |state, target| state::is_model_target(target) && state.discard(target),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::shell::settings_modal::codex_sign_in::desk::{self, pending, Desk};
    use std::cell::Cell;

    type Signals = (Signal<State>, Signal<SectionsInput>);
    thread_local! {
        static SIGNALS: Cell<Option<Signals>> = const { Cell::new(None) };
        static RELOADS: Cell<bool> = const { Cell::new(false) };
    }

    fn holding(codex: Option<CodexStatus>) -> Snapshot {
        Snapshot {
            codex,
            ..Default::default()
        }
    }

    #[component]
    fn Models() -> Element {
        let state = use_signal(State::default);
        let is_current = use_callback(|_| true);
        let input = use_signal(|| SectionsInput {
            session: None,
            active: Some(Category::Models),
            is_current,
        });
        SIGNALS.set(Some((state, input)));
        use_pending_sign_in(state, input, desk::pause, desk::read, move |fresh| {
            let mut state = state;
            desk::ended(&fresh);
            if RELOADS.get() {
                state.write().adopt(holding(Some(fresh)));
            }
        });
        rsx! {}
    }

    #[test]
    fn a_started_sign_in_is_polled_until_the_reload_closes_its_step() {
        RELOADS.set(false);
        let mut desk = Desk::new(VirtualDom::new(Models));
        let (mut state, _) = SIGNALS.get().unwrap();
        assert!(desk.pauses().is_empty());
        desk.run(|| state.write().adopt(holding(pending())));
        // An edit elsewhere in the form does not start the wait again.
        desk.run(|| state.write().query = "gpt".into());
        assert_eq!(desk.pauses(), [2_000]);
        desk.tick(pending());
        desk.tick(None);
        assert_eq!((desk.reads(), desk.ends()), (2, 0));

        let done = Some(CodexStatus::default());
        desk.tick(done.clone());
        assert_eq!(desk.pauses(), [2_000, 2_000, 4_000, 8_000], "backs off");
        RELOADS.set(true);
        desk.tick(done.clone());
        assert_eq!((desk.reads(), desk.ends()), (4, 2));
        assert!(!desk.run(|| state.peek().sign_in_pending()));
        desk.tick(done);
        assert_eq!((desk.reads(), desk.pauses().len()), (4, 4), "at rest");
    }

    #[test]
    fn a_sign_in_is_polled_only_while_its_section_is_open() {
        RELOADS.set(true);
        let mut desk = Desk::new(VirtualDom::new(Models));
        let (mut state, mut input) = SIGNALS.get().unwrap();
        desk.run(|| state.write().adopt(holding(pending())));
        for elsewhere in [None, Some(Category::General)] {
            desk.run(|| input.write().active = elsewhere);
            let (reads, pauses) = (desk.reads(), desk.pauses().len());
            desk.tick(Some(CodexStatus::default()));
            assert_eq!((desk.reads(), desk.pauses().len()), (reads, pauses));
            assert!(desk.run(|| state.peek().sign_in_pending()));

            desk.run(|| input.write().active = Some(Category::Models));
            desk.tick(pending());
            assert_eq!(desk.reads(), reads + 1, "it goes on when it is back");
        }
        desk.tick(Some(CodexStatus::default()));
        assert_eq!(desk.ends(), 1);
        assert!(!desk.run(|| state.peek().sign_in_pending()));
    }
}
