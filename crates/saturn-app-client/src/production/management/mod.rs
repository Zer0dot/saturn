mod avatar;
pub(super) mod contract;
mod mutate;
#[cfg(test)]
mod tests;
mod view;

#[cfg(not(test))]
use crate::net::api;
use crate::{
    models::{AvatarModalState, GraphState, UiState},
    production::configuration::sections::{
        SectionGuardCommand, SectionSession, SectionTarget, SectionsInput,
    },
};
pub(super) use contract::{ManagementCommitted, ManagementIntent};
use dioxus::prelude::*;
use std::collections::BTreeSet;
#[cfg(test)]
use tests::request_api as api;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Terminate,
    Restore,
    RetryFailed,
    StopAll,
    ClearPending,
}
#[derive(Clone)]
struct Plan {
    action: Action,
    targets: Vec<String>,
    selected: Option<String>,
}
#[derive(Default)]
struct State {
    session: Option<SectionSession>,
    generation: u64,
    loading: bool,
    terminated: Vec<api::TerminatedAgent>,
    selected: BTreeSet<String>,
    pending: Option<u64>,
    error: Option<String>,
    avatar_identity: u64,
    avatar_pending: bool,
}
#[derive(Clone, Copy, PartialEq)]
struct Controller {
    owner: ScopeId,
    input: Signal<SectionsInput>,
    state: Signal<State>,
    graph: Signal<GraphState>,
    ui: Signal<UiState>,
    avatar: Signal<AvatarModalState>,
    on_committed: EventHandler<ManagementCommitted>,
    on_notice: EventHandler<(crate::models::ToastKind, String)>,
    mounted: Signal<crate::helpers::hooks::Mounted>,
    avatar_owner: Signal<std::rc::Rc<std::cell::RefCell<Option<crate::models::AvatarWriteGuard>>>>,
}
impl Controller {
    fn spawn_owned(self, task: impl std::future::Future<Output = ()> + 'static) {
        // Category bodies unmount while the management session remains live.
        dioxus::dioxus_core::Runtime::current().in_scope(self.owner, || {
            spawn(task);
        });
    }

    fn live(self, expected: &SectionSession) -> bool {
        self.state
            .try_peek()
            .is_ok_and(|state| state.session.as_ref() == Some(expected))
            && self
                .input
                .try_peek()
                .is_ok_and(|input| input.accepts(expected))
    }
    fn current(self, expected: &SectionSession, ticket: u64) -> bool {
        self.live(expected)
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.pending == Some(ticket))
    }
    fn session(self) -> Option<SectionSession> {
        let session = self.state.peek().session.clone()?;
        self.live(&session).then_some(session)
    }
    fn load(mut self) {
        let Some(session) = self.session() else {
            return;
        };
        if self.state.peek().loading {
            return;
        }
        let generation = {
            let mut state = self.state.write();
            state.generation = state.generation.wrapping_add(1);
            state.loading = true;
            state.generation
        };
        self.spawn_owned(async move {
            if !self.live(&session) {
                return;
            }
            let result = api::fetch_terminated_agents().await;
            if !self.live(&session) || self.state.peek().generation != generation {
                return;
            }
            let mut state = self.state.write();
            state.loading = false;
            match result {
                Ok(mut rows) => {
                    rows.retain(|row| row.ephemeral_parent_id.is_none());
                    rows.sort_by_cached_key(|row| (row.title.to_lowercase(), row.id.clone()));
                    state.terminated = rows;
                    state.error = None;
                }
                Err(error) => {
                    state.error = Some(format!("Could not load terminated agents: {error}"))
                }
            }
        });
    }
    // Destructive UI entry points confirm on their own buttons before this.
    fn request(self, intent: ManagementIntent) {
        let Some(session) = self.session() else {
            return;
        };
        match intent {
            ManagementIntent::Open => self.load(),
            ManagementIntent::EditAvatar(id) => self.edit_avatar(session, id),
            operation => {
                if let Some(plan) = self.plan(operation) {
                    self.execute(session, plan);
                }
            }
        }
    }
    fn plan(self, intent: ManagementIntent) -> Option<Plan> {
        if self.state.peek().pending.is_some() {
            return None;
        }
        let (action, mut targets) = match intent {
            ManagementIntent::Terminate(ids) => (Action::Terminate, ids),
            ManagementIntent::Restore(ids) => (Action::Restore, ids),
            ManagementIntent::RetryFailed => {
                let graph = self.graph.peek();
                let failed = graph
                    .nodes
                    .keys()
                    .filter(|id| self.capable(Action::RetryFailed, id));
                (Action::RetryFailed, failed.cloned().collect())
            }
            ManagementIntent::StopAll => (Action::StopAll, vec![]),
            ManagementIntent::ClearPending => (Action::ClearPending, vec![]),
            ManagementIntent::Open | ManagementIntent::EditAvatar(_) => return None,
        };
        targets.sort();
        targets.dedup();
        targets.retain(|id| self.capable(action, id));
        let per_agent = matches!(
            action,
            Action::Terminate | Action::Restore | Action::RetryFailed
        );
        if per_agent && targets.is_empty() {
            return None;
        }
        Some(Plan {
            action,
            targets,
            selected: self.ui.peek().selected_node.clone(),
        })
    }
    fn capable(self, action: Action, id: &str) -> bool {
        if id.starts_with("local-") {
            return false;
        }
        let graph = self.graph.peek();
        match action {
            Action::Terminate => graph
                .nodes
                .get(id)
                .is_some_and(|node| node.status != crate::models::AgentStatus::Terminated),
            Action::RetryFailed => graph.nodes.get(id).is_some_and(|node| {
                node.status == crate::models::AgentStatus::Errored && !node.is_ephemeral()
            }),
            Action::Restore => {
                graph.nodes.get(id).is_none_or(|node| {
                    node.status == crate::models::AgentStatus::Terminated && !node.is_ephemeral()
                }) && self
                    .state
                    .peek()
                    .terminated
                    .iter()
                    .any(|row| row.id == id && row.ephemeral_parent_id.is_none())
            }
            _ => true,
        }
    }
}
pub(super) struct ManagementOutput {
    pub content: Element,
    pub overlays: Element,
    pub on_intent: EventHandler<ManagementIntent>,
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    pub on_guard: Callback<SectionGuardCommand, bool>,
}
pub(super) fn use_management(
    input: SectionsInput,
    on_committed: EventHandler<ManagementCommitted>,
) -> ManagementOutput {
    let mut active = use_signal(|| input.clone());
    active.set(input.clone());
    let mut state = use_signal(State::default);
    let mounted = crate::helpers::hooks::use_mounted();
    let mounted = use_signal(|| mounted);
    let avatar_owner = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(
            None::<crate::models::AvatarWriteGuard>,
        ))
    });
    let mut avatar = use_context::<Signal<AvatarModalState>>();
    use_drop({
        let owner = avatar_owner.clone();
        move || {
            if let Some(guard) = owner.borrow().as_ref() {
                if let Ok(mut value) = avatar.try_write() {
                    if value.write_guard.as_ref() == Some(guard) {
                        *value = AvatarModalState::default();
                    }
                }
            }
        }
    });
    let avatar_owner = use_signal(|| avatar_owner);
    let mut toasts = use_context::<Signal<crate::models::ToastState>>();
    let on_notice = use_callback(move |(kind, message)| toasts.write().push(kind, message));
    let controller = Controller {
        owner: dioxus::dioxus_core::current_scope_id(),
        input: active,
        state,
        graph: use_context::<Signal<GraphState>>(),
        ui: use_context::<Signal<UiState>>(),
        avatar,
        on_committed,
        on_notice,
        mounted,
        avatar_owner,
    };
    let session = input.session.clone();
    use_effect(use_reactive((&session,), move |(session,)| {
        if state.peek().session != session {
            let generation = state.peek().generation.wrapping_add(1);
            *state.write() = State {
                session,
                generation,
                avatar_identity: generation,
                ..Default::default()
            };
            let mut avatar = controller.avatar;
            if avatar.peek().write_guard.is_some() {
                *avatar.write() = AvatarModalState::default();
            }
        }
    }));
    use_effect(move || {
        let _ = controller.graph.read().nodes.len();
        let current = controller.avatar.read().write_guard.clone();
        if current
            .as_ref()
            .is_some_and(|guard| !guard.mounted.get() || !guard.valid.call(()))
        {
            let mut avatar = controller.avatar;
            if avatar.peek().write_guard == current {
                *avatar.write() = AvatarModalState::default();
                state.write().avatar_pending = false;
            }
        }
    });
    let visible = input.active == Some(saturn_app_client::surfaces::settings::Category::Agents);
    use_effect(use_reactive((&visible,), move |(visible,)| {
        if visible {
            controller.request(ManagementIntent::Open);
        }
    }));
    let on_intent = use_callback(move |intent| controller.request(intent));
    let targets = vec![operation_target(&state.read())];
    let read_targets = use_callback(move |_| vec![operation_target(&state.peek())]);
    let on_guard = use_callback(move |command| {
        let SectionGuardCommand::Discard(id) = command;
        id == "management:operation"
            && controller.session().is_some()
            && !operation_target(&state.peek()).pending
    });
    ManagementOutput {
        content: rsx! {view::ManagementBody{controller}},
        overlays: rsx! {},
        on_intent,
        targets,
        read_targets,
        on_guard,
    }
}

fn operation_target(state: &State) -> SectionTarget {
    SectionTarget {
        id: "management:operation".into(),
        label: "Agent management".into(),
        pending: state.pending.is_some() || state.avatar_pending,
        ..Default::default()
    }
}
