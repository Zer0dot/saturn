mod controller;
mod keyboard;
mod preferences;
mod view;

use std::collections::BTreeSet;

use dioxus::prelude::*;
use saturn_app_client::surfaces::{
    loadout::{Scout, Scouts},
    settings::Category,
};

use super::sections::{SectionGuardCommand, SectionSession, SectionTarget, SectionsInput};
use crate::{
    models::{CurrentUserState, DispatcherState, UsersState},
    net::api,
};

const NAME: &str = "account:display-name";
const CAP: &str = "runtime:cap";
const SKILL: &str = "runtime:skill-scout";
const TOOL: &str = "runtime:tool-scout";
const PAUSE: &str = "runtime:dispatcher";
const IMPORT: &str = "runtime:import";

fn model_id(kind: Scout) -> &'static str {
    match kind {
        Scout::Skill => "skill-scout-model",
        Scout::Tool => "tool-scout-model",
        Scout::Approval => "approval-scout-model",
    }
}

fn scout_setting(id: &str) -> bool {
    matches!(id, SKILL | TOOL) || Scout::ALL.into_iter().any(|kind| model_id(kind) == id)
}

#[derive(Clone, Default)]
struct State {
    session: Option<SectionSession>,
    name: String,
    saved_name: String,
    cap: Option<api::DispatcherCapResponse>,
    cap_input: String,
    scouts: Option<api::ScoutIntervals>,
    scout_models: Scouts<Option<String>>,
    model_inputs: Scouts<Option<String>>,
    scout_generation: u64,
    scout_loading: bool,
    scout_error: Option<String>,
    skill_input: String,
    tool_input: String,
    pending: BTreeSet<String>,
    errors: std::collections::BTreeMap<String, String>,
    unknown: BTreeSet<String>,
    stats: Option<api::CanvasRtkSavings>,
    loading: bool,
    generation: u64,
    notice: Option<String>,
}

impl State {
    fn targets(&self) -> Vec<SectionTarget> {
        [
            (NAME, "Display name"),
            (CAP, "Concurrency cap"),
            (SKILL, "Skill Scout interval"),
            (TOOL, "Tool Scout interval"),
            (PAUSE, "Dispatcher"),
            (IMPORT, "Canvas import"),
        ]
        .into_iter()
        .map(|(id, label)| SectionTarget {
            id: id.into(),
            label: label.into(),
            dirty: match id {
                NAME => self.name != self.saved_name,
                CAP => self
                    .cap
                    .as_ref()
                    .is_some_and(|cap| self.cap_input != cap.value.to_string()),
                SKILL => self
                    .scouts
                    .is_some_and(|x| self.skill_input != x.skill_turns.to_string()),
                TOOL => self
                    .scouts
                    .is_some_and(|x| self.tool_input != x.tool_turns.to_string()),
                _ => false,
            },
            pending: self.pending.contains(id),
            needs_guard: self.unknown.contains(id),
            error: self.errors.get(id).cloned(),
        })
        .chain(Scout::ALL.into_iter().map(|kind| {
            let id = model_id(kind);
            SectionTarget {
                id: id.into(),
                label: format!("{} model", kind.label()),
                dirty: self.model_inputs[kind] != self.scout_models[kind],
                pending: self.pending.contains(id),
                needs_guard: self.unknown.contains(id),
                error: self.errors.get(id).cloned(),
            }
        }))
        .collect()
    }

    fn reset(&mut self, id: &str) -> bool {
        if self.pending.contains(id) {
            return false;
        }
        match id {
            NAME => self.name = self.saved_name.clone(),
            CAP => {
                self.cap_input = self
                    .cap
                    .as_ref()
                    .map(|cap| cap.value.to_string())
                    .unwrap_or_default()
            }
            SKILL => {
                self.skill_input = self
                    .scouts
                    .map(|x| x.skill_turns.to_string())
                    .unwrap_or_default()
            }
            TOOL => {
                self.tool_input = self
                    .scouts
                    .map(|x| x.tool_turns.to_string())
                    .unwrap_or_default()
            }
            PAUSE | IMPORT => {}
            _ => {
                let Some(kind) = Scout::ALL.into_iter().find(|&k| model_id(k) == id) else {
                    return false;
                };
                self.model_inputs[kind] = self.scout_models[kind].clone();
            }
        }
        self.unknown.remove(id);
        self.errors.remove(id);
        true
    }
}

#[derive(Clone)]
struct Controller {
    input: SectionsInput,
    state: Signal<State>,
    user: Signal<CurrentUserState>,
    users: Signal<UsersState>,
    dispatcher: Signal<DispatcherState>,
    on_sign_out: EventHandler<()>,
    signing_out: bool,
}

fn rename_error(error: api::AuthError) -> String {
    match error {
        api::AuthError::Unauthorized => "Session expired. Refresh and sign in again.".into(),
        api::AuthError::InvalidDisplayName(message) => message,
        api::AuthError::NameExists(_) => "That name is taken.".into(),
        api::AuthError::Network(_) => "Could not save. Try again.".into(),
    }
}

pub(super) struct PersonalOutput {
    pub scout_models: Option<Scouts<Option<String>>>,
    pub refresh_scouts: Callback<()>,
    pub content: Option<Element>,
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    pub on_guard: Callback<SectionGuardCommand, bool>,
}

pub(super) fn use_personal(
    input: SectionsInput,
    on_sign_out: EventHandler<()>,
    signing_out: bool,
    loadout_agent: Option<String>,
) -> PersonalOutput {
    let mut state = use_signal(State::default);
    let user = use_context::<Signal<CurrentUserState>>();
    let controller = Controller {
        input: input.clone(),
        on_sign_out,
        signing_out,
        state,
        user,
        users: use_context::<Signal<UsersState>>(),
        dispatcher: use_context::<Signal<DispatcherState>>(),
    };
    let mut active_controller = use_signal(|| controller.clone());
    active_controller.set(controller.clone());
    use_future(move || async move {
        loop {
            gloo_timers::future::TimeoutFuture::new(5_000).await;
            let current = active_controller.peek().clone();
            if current.input.active == Some(Category::Runtime) {
                current.load();
            }
        }
    });
    let live_name = user
        .read()
        .user
        .as_ref()
        .map(|user| user.display_name.clone())
        .unwrap_or_default();
    use_effect({
        let controller = controller.clone();
        use_reactive(
            (&input.session, &input.active, &live_name),
            move |(session, active, live_name)| {
                if state.peek().session != session {
                    state.set(State {
                        session: session.clone(),
                        name: live_name.clone(),
                        saved_name: live_name.clone(),
                        ..Default::default()
                    });
                } else if live_name != state.peek().saved_name {
                    let mut state = state.write();
                    if state.name == state.saved_name {
                        state.name = live_name.clone();
                    }
                    state.saved_name = live_name.clone();
                }
                if active == Some(Category::Runtime) {
                    controller.clone().load();
                }
            },
        )
    });
    let refresh_scouts = use_callback({
        let controller = controller.clone();
        move |_| controller.clone().load_scouts()
    });
    use_effect(use_reactive(
        (&input.session, &loadout_agent),
        move |(_, agent)| {
            if agent.is_some() {
                refresh_scouts.call(());
            }
        },
    ));
    let content = match input.active {
        Some(Category::General) => Some(rsx! { preferences::Preferences {} }),
        Some(Category::Keyboard) => Some(rsx! { keyboard::Keyboard {} }),
        Some(Category::Account) => Some(view::account(controller.clone())),
        Some(Category::Runtime) => Some(view::runtime(controller.clone())),
        _ => None,
    };
    let targets = state.read().targets();
    let current = state.read();
    PersonalOutput {
        scout_models: current
            .scouts
            .filter(|_| current.session == input.session && current.scout_error.is_none())
            .map(|_| current.scout_models.clone()),
        refresh_scouts,
        content,
        targets,
        read_targets: use_callback(move |_| {
            state
                .try_peek()
                .map(|state| state.targets())
                .unwrap_or_default()
        }),
        on_guard: use_callback(move |command| {
            let controller = controller.clone();
            if !controller.live() {
                return false;
            }
            let SectionGuardCommand::Discard(id) = command;
            state.write().reset(&id)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_runtime_actions_guard_close_without_dirty_fields() {
        let mut state = State::default();
        state.pending.insert(PAUSE.into());
        let target = state
            .targets()
            .into_iter()
            .find(|target| target.id == PAUSE)
            .unwrap();
        assert!(target.blocks_close());
        assert!(!state.reset(PAUSE));
    }

    #[test]
    fn discard_resets_only_addressed_target_and_never_pending_write() {
        let mut state = State {
            name: "Draft".into(),
            saved_name: "Saved".into(),
            cap_input: "7".into(),
            cap: Some(api::DispatcherCapResponse {
                value: 3,
                config_default: 1,
            }),
            ..Default::default()
        };
        assert!(state.reset(NAME));
        assert_eq!(state.name, "Saved");
        assert_eq!(state.cap_input, "7");
        state.pending.insert(CAP.into());
        assert!(!state.reset(CAP));
        assert_eq!(state.cap_input, "7");
    }
}
