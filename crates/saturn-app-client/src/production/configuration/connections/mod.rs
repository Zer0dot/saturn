mod actions;
mod project;
mod state;
use super::sections::{SectionGuardCommand, SectionSession, SectionsInput, SectionsOutput};
use crate::net::{api, github_grant::GithubGrantStatus};
use dioxus::prelude::*;
use saturn_app_client::surfaces::settings::{
    connections::{ConnectionIntent, ConnectionsView},
    Category,
};
use state::{Snapshot, State};

#[derive(Clone, Copy)]
struct Context {
    state: Signal<State>,
    input: Signal<SectionsInput>,
    github_grant: GithubGrantStatus,
}
impl Context {
    fn live(&self) -> bool {
        self.state
            .peek()
            .session
            .as_ref()
            .is_some_and(|session| self.input.peek().accepts(session))
    }
    fn accepts(&self, expected: &SectionSession) -> bool {
        super::providers::state::same_session(&self.state.peek().session, expected)
            && self.input.peek().accepts(expected)
    }
    fn current(&self, expected: &SectionSession, target: &str, ticket: u64) -> bool {
        self.accepts(expected) && self.state.peek().guards.current(target, ticket)
    }
    fn reload(self, force: bool) {
        if !self.live() || self.state.peek().loading || self.state.peek().guards.busy() {
            return;
        }
        let mut state = self.state;
        let generation = {
            let mut state = state.write();
            state.loading = true;
            state.generation += 1;
            state.generation
        };
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        spawn(async move {
            if !self.accepts(&expected) {
                return;
            }
            let result = self.fetch(force).await;
            if !self.accepts(&expected)
                || self.state.peek().generation != generation
                || self.state.peek().guards.busy()
            {
                return;
            }
            let connected = {
                let mut state = self.state;
                let mut state = state.write();
                state.loading = false;
                match result {
                    Ok(fresh) => {
                        let connected = connected(&fresh);
                        state.snapshot = Some(fresh);
                        state.error = None;
                        connected
                    }
                    Err(_) => {
                        state.error = Some("Could not refresh connections. Last-known state and drafts retained; this is not proof of disconnection.".into());
                        false
                    }
                }
            };
            // One refresh covers the repositories too.
            if connected {
                self.load_pool();
            }
        });
    }
    fn discard(mut self, target: &str) -> bool {
        self.live() && self.state.write().discard(target)
    }
    fn intent(mut self, intent: ConnectionIntent) {
        if !self.live() {
            return;
        }
        use ConnectionIntent::*;
        match intent {
            Reload => self.reload(true),
            Discard(target) => {
                self.discard(&target);
            }
            SearchKey(id, value) => {
                if !["tavily", "exa"].contains(&id.as_str()) {
                    return;
                }
                let target = format!("search:{id}");
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.edit(&target, !value.is_empty()) {
                    state.keys.insert(target, value);
                }
            }
            Pat(value) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.edit("github:pat", !value.is_empty()) {
                    state.keys.insert("github:pat".into(), value);
                }
            }
            Organization(value) => self.state.write().organization = value,
            LoadRepositories => self.load_pool(),
            ToggleRepository(id, checked) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.busy()
                    || state.pool.loading
                    || state
                        .pool
                        .canonical
                        .as_ref()
                        .is_none_or(|pool| !pool.repositories.iter().any(|repo| repo.id == id))
                {
                    return;
                }
                if state.pool.mode != Some(api::GithubPoolMode::Selected) {
                    return;
                }
                if checked {
                    state.pool.selected.insert(id);
                } else {
                    state.pool.selected.remove(&id);
                }
                let dirty = state.pool_dirty();
                state.guards.edit("github:pool", dirty);
            }
            PoolMode(mode) => {
                let mut state = self.state;
                let mut state = state.write();
                if state.guards.busy() || state.pool.loading || state.pool.canonical.is_none() {
                    return;
                }
                let mode = match mode {
                    saturn_app_client::surfaces::settings::connections::PoolMode::All => {
                        api::GithubPoolMode::All
                    }
                    saturn_app_client::surfaces::settings::connections::PoolMode::Selected => {
                        api::GithubPoolMode::Selected
                    }
                    saturn_app_client::surfaces::settings::connections::PoolMode::None => {
                        api::GithubPoolMode::None
                    }
                };
                // Leaving All for Selected starts from what All showed.
                if mode == api::GithubPoolMode::Selected
                    && state.pool.mode == Some(api::GithubPoolMode::All)
                    && state.pool.selected.is_empty()
                {
                    state.pool.selected = state
                        .pool
                        .canonical
                        .iter()
                        .flat_map(|pool| pool.repositories.iter().map(|repo| repo.id))
                        .collect();
                }
                state.pool.mode = Some(mode);
                let dirty = state.pool_dirty();
                state.guards.edit("github:pool", dirty);
            }
            action => self.action(action),
        }
    }
    fn load_pool(mut self) {
        if !self.live() || self.state.peek().guards.busy() || self.state.peek().pool.loading {
            return;
        }
        self.state.write().pool.loading = true;
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        spawn(async move {
            if !self.accepts(&expected) {
                return;
            }
            let result = api::fetch_github_repositories().await;
            if !self.accepts(&expected) {
                return;
            }
            let mut state = self.state;
            let mut state = state.write();
            state.pool.loading = false;
            if state.guards.busy() {
                return;
            }
            match result {
                Ok(fresh) => state.apply_pool(fresh),
                Err(_) => {
                    state.pool.error = Some(
                        "Could not load installed repositories. Existing selection draft retained."
                            .into(),
                    )
                }
            }
        });
    }
}
/// An installation is connected, so its repository pool can be listed.
fn connected(snapshot: &Snapshot) -> bool {
    matches!(
        snapshot.github.auth,
        crate::models::GithubAuthState::Connected { .. }
    )
}
impl Context {
    async fn fetch(self, force: bool) -> Result<Snapshot, String> {
        Ok(Snapshot {
            search: api::fetch_web_search().await?,
            github: self.github_grant.fetch(force).await?,
            hosts: api::fetch_host_grants().await?,
            mcp_commands: api::fetch_mcp_commands().await?,
        })
    }
}

pub fn use_connections(input: SectionsInput) -> SectionsOutput {
    let mut latest = use_signal(|| input.clone());
    if *latest.peek() != input {
        latest.set(input.clone());
    }
    let state = use_signal(State::default);
    let context = Context {
        state,
        input: latest,
        github_grant: use_context::<GithubGrantStatus>(),
    };
    use_effect(move || {
        let input = latest.read().clone();
        if state.peek().session != input.session {
            let mut state = state;
            state.write().reset_session(input.session.clone());
        }
        if input.active == Some(Category::Connections)
            && state.peek().snapshot.is_none()
            && !state.peek().loading
            && state.peek().error.is_none()
        {
            context.reload(false);
        }
    });
    let on_guard = use_callback(move |command: SectionGuardCommand| {
        if !context.live() {
            return false;
        }
        match command {
            SectionGuardCommand::Discard(target) => context.discard(&target),
            SectionGuardCommand::Reload(target) => {
                if !context.discard(&target) {
                    return false;
                }
                if target == "github:pool" {
                    context.load_pool();
                } else {
                    context.reload(false);
                }
                true
            }
        }
    });
    let read_targets = use_callback(move |_| {
        if context.live() {
            context.state.peek().targets()
        } else {
            Vec::new()
        }
    });
    let targets = if state.peek().session == input.session {
        state.read().targets()
    } else {
        Vec::new()
    };
    let data = if context.live() {
        project::project(&state.read())
    } else {
        Default::default()
    };
    SectionsOutput {
        connections: rsx! { ConnectionsView { data, on_intent: move |intent| context.intent(intent),
        initial: super::deep_link::initial_row(super::deep_link::requested()) } },
        targets,
        on_guard,
        read_targets,
        models: rsx! {},
        overlays: rsx! {},
    }
}
