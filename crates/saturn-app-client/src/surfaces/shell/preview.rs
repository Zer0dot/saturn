//! Local fixture state; never a runtime adapter.
use super::*;
use crate::ui::{ActionButton, ButtonTone, ToggleField};
use dioxus::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FirstSendResult {
    #[default]
    Success,
    CreateFailure,
    SendFailure,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartFixture {
    pub draft: String,
    pub submitted: String,
    pub created_agent: Option<String>,
    pub operation: StartOperation,
    pub phase: StartPhase,
    pub creates: usize,
}
impl StartFixture {
    pub fn enter_new_chat(&mut self) {
        if self.created_agent.is_some() {
            let creates = self.creates;
            *self = Self {
                creates,
                ..Self::default()
            };
        } else {
            self.phase = StartPhase::Start;
        }
    }
    pub fn submit(&mut self, result: FirstSendResult) {
        if self.draft.trim().is_empty() {
            return;
        }
        if self.created_agent.is_none() {
            if result == FirstSendResult::CreateFailure {
                self.operation = StartOperation::CreateFailed;
                return;
            }
            self.creates += 1;
            self.created_agent = Some(format!("fixture-created-{}", self.creates));
        }
        self.submitted = self.draft.clone();
        self.phase = StartPhase::Transitioning;
        self.draft.clear();
        self.operation = if result == FirstSendResult::SendFailure {
            StartOperation::SendFailed
        } else {
            StartOperation::Ready
        };
    }
    pub fn dismiss_failed(&mut self) {
        if self.operation == StartOperation::SendFailed {
            self.submitted.clear();
            self.operation = StartOperation::Ready;
        }
    }
}
pub fn fixture_navigation(dense: bool) -> NavigationModel {
    let agent = |id: &str, name: &str, role: &str, depth, shape, status, favorite| AgentRow {
        avatar_src: None,
        id: id.into(),
        name: name.into(),
        role: role.into(),
        initial: name.chars().take(1).collect(),
        depth,
        shape,
        status,
        stale: false,
        favorite,
    };
    NavigationModel {
        can_manage_agents: false,
        user_name: "Alice".into(),
        agents: if dense {
            vec![
                agent(
                    "atlas",
                    "Atlas",
                    "Research",
                    0,
                    AvatarShape::Circle,
                    AgentStatus::Working,
                    true,
                ),
                agent(
                    "sable",
                    "Sable",
                    "Sources",
                    1,
                    AvatarShape::Rounded,
                    AgentStatus::Idle,
                    false,
                ),
                agent(
                    "iris",
                    "Iris",
                    "Evidence",
                    2,
                    AvatarShape::Diamond,
                    AgentStatus::Reconnecting,
                    false,
                ),
                agent(
                    "forge",
                    "Forge",
                    "Build",
                    0,
                    AvatarShape::Rounded,
                    AgentStatus::Error,
                    false,
                ),
            ]
        } else {
            vec![]
        },
        needs_you: if dense {
            vec![
                NeedsYouRow {
                    agent_id: "atlas".into(),
                    agent_name: "Atlas".into(),
                    pending_requests: 2,
                    oldest_request_id: "atlas-oldest".into(),
                    safe_preview: "Choose a source".into(),
                },
                NeedsYouRow {
                    agent_id: "forge".into(),
                    agent_name: "Forge".into(),
                    pending_requests: 1,
                    oldest_request_id: "forge-oldest".into(),
                    safe_preview: "Review a change".into(),
                },
            ]
        } else {
            vec![]
        },
        needs_open: true,
        favorites_open: true,
        swarm_open: true,
        ..Default::default()
    }
}

/// The integrator supplies the same conversation/composer/Loadout as other previews.
#[component]
pub fn ShellPreview(
    #[props(default)] composer: Option<Element>,
    #[props(default)] conversation: Option<Element>,
    #[props(default)] loadout: Option<Element>,
) -> Element {
    let mut navigation = use_signal(|| fixture_navigation(true));
    let mut sidebar = use_signal(SidebarState::default);
    let mut start = use_signal(StartFixture::default);
    let mut result = use_signal(FirstSendResult::default);
    let mut reduced = use_signal(|| false);
    let mut loadout_open = use_signal(|| false);
    let mut hold_close = use_signal(|| false);
    let mut menu_open = use_signal(|| false);
    let mut last_intent = use_signal(String::new);
    let mut transition = use_signal(|| 0_u64);
    let on_intent = EventHandler::new(move |intent: ShellIntent| {
        last_intent.set(format!("{intent:?}"));
        match intent {
            ShellIntent::NewChat => {
                start.write().enter_new_chat();
                navigation.write().selected_agent = None;
            }
            ShellIntent::SelectAgent(id) => {
                navigation.write().selected_agent = Some(id);
                navigation.write().launcher_open = false;
                start.write().phase = StartPhase::Chat;
            }
            ShellIntent::OpenRequest { agent_id, .. } => {
                navigation.write().selected_agent = Some(agent_id);
                start.write().phase = StartPhase::Chat;
            }
            ShellIntent::ToggleSidebar => {
                let was = sidebar().collapsed;
                sidebar.write().collapsed = !was;
            }
            ShellIntent::SidebarChanged(state) => sidebar.set(state),
            ShellIntent::ToggleNeeds => {
                let was = navigation().needs_open;
                navigation.write().needs_open = !was;
            }
            ShellIntent::ToggleFavorites => {
                let was = navigation().favorites_open;
                navigation.write().favorites_open = !was;
            }
            ShellIntent::ToggleSwarm => {
                let was = navigation().swarm_open;
                navigation.write().swarm_open = !was;
            }
            ShellIntent::ToggleLauncher => {
                let was = navigation().launcher_open;
                navigation.write().launcher_open = !was;
            }
            ShellIntent::LauncherQuery(query) => navigation.write().launcher_query = query,
            ShellIntent::OpenAgentMenu { agent_id, x, y } => {
                let agent = navigation
                    .peek()
                    .agents
                    .iter()
                    .find(|agent| agent.id == agent_id)
                    .cloned();
                navigation.write().agent_menu = agent.map(|agent| AgentMenuModel {
                    header: HeaderModel {
                        capabilities: AgentCapabilities {
                            loadout: true,
                            ask: true,
                            stop: agent.status == AgentStatus::Working,
                            duplicate: true,
                            delete: true,
                            retry: true,
                            favorite: true,
                            ..Default::default()
                        },
                        agent,
                        menu_open: false,
                        busy: false,
                        error: None,
                    },
                    x,
                    y,
                });
            }
            ShellIntent::CloseAgentMenu => navigation.write().agent_menu = None,
            ShellIntent::ToggleAgentMenu => {
                let was = menu_open();
                menu_open.set(!was);
            }
            ShellIntent::CloseLoadout => {
                if !hold_close() {
                    loadout_open.set(false);
                }
            }
            ShellIntent::AgentAction {
                action: AgentAction::Loadout,
                ..
            } => loadout_open.set(true),
            ShellIntent::AgentAction {
                agent_id,
                action: AgentAction::ToggleFavorite,
            } => {
                if let Some(agent) = navigation
                    .write()
                    .agents
                    .iter_mut()
                    .find(|a| a.id == agent_id)
                {
                    agent.favorite = !agent.favorite;
                }
            }
            _ => {}
        }
    });
    let selected = navigation
        .read()
        .agents
        .iter()
        .find(|agent| Some(&agent.id) == navigation.read().selected_agent.as_ref())
        .cloned();
    let header = selected.map(|agent| HeaderModel {
        capabilities: AgentCapabilities {
            loadout: true,
            ask: true,
            stop: agent.status == AgentStatus::Working,
            duplicate: true,
            delete: true,
            retry: true,
            favorite: true,
            ..Default::default()
        },
        agent,
        menu_open: menu_open(),
        busy: false,
        error: None,
    });
    let message = start.read().submitted.clone();
    let failed = start.read().operation == StartOperation::SendFailed;
    rsx! {
        div { class: "ui-shell-preview",
            div { class: "ui-shell-preview-controls", aria_label: "Shell fixture controls",
                label { r#for: "shell-fixture-content", "Fixture" }
                select { id: "shell-fixture-content", class: "ui-select", onchange: move |event| {
                    let value = event.value();
                    let mut model = fixture_navigation(value != "empty");
                    if value == "reconnecting" { for agent in &mut model.agents { agent.stale = true; } }
                    if value == "error" { model.selected_agent = Some("forge".into()); start.write().phase = StartPhase::Chat; }
                    navigation.set(model);
                },
                    option { value: "dense", "Dense" } option { value: "empty", "Empty" }
                    option { value: "reconnecting", "Disconnected · stale" } option { value: "error", "Agent error" }
                }
                ToggleField { id: "shell-fixture-reduce", label: "Reduce motion", checked: reduced(), onchange: move |value| reduced.set(value) }
                ActionButton { label: "Loadout", onclick: move |_| loadout_open.set(!loadout_open()) }
                ToggleField { id: "shell-fixture-hold-close", label: "Hold close intent (fixture)", checked: hold_close(), onchange: move |value| hold_close.set(value) }
                label { r#for: "shell-fixture-send-result", "First send" }
                select { id: "shell-fixture-send-result", class: "ui-select", onchange: move |event| result.set(match event.value().as_str() {
                    "create-fail" => FirstSendResult::CreateFailure, "send-fail" => FirstSendResult::SendFailure, _ => FirstSendResult::Success,
                }), option { value: "success", "Success" } option { value: "create-fail", "Create fails" } option { value: "send-fail", "Send fails" } }
                input { id: "shell-fixture-message", class: "ui-input", aria_label: "Fixture submitted message", placeholder: "Fixture message", value: start.read().draft.clone(), oninput: move |event| start.write().draft = event.value() }
                ActionButton { label: "Submit fixture", tone: ButtonTone::Primary, onclick: move |_| {
                    start.write().submit(result());
                    if let Some(id) = start.read().created_agent.clone() {
                        if !navigation.read().agents.iter().any(|agent| agent.id == id) {
                            navigation.write().agents.push(AgentRow {
                                avatar_src: None, id: id.clone(), name: "New agent".into(), role: String::new(), initial: "N".into(),
                                shape: AvatarShape::Circle, depth: 0, status: AgentStatus::Idle, stale: false, favorite: false,
                            });
                        }
                        navigation.write().selected_agent = Some(id);
                    }
                    let generation = transition() + 1; transition.set(generation);
                    if start.read().phase == StartPhase::Transitioning {
                        if reduced() { start.write().phase = StartPhase::Chat; }
                        else { spawn(async move {
                            gloo_timers::future::TimeoutFuture::new(700).await;
                            if transition() == generation && start.read().phase == StartPhase::Transitioning { start.write().phase = StartPhase::Chat; }
                        }); }
                    }
                } }
                span { "Local fixtures · no runtime connection" }
            }
            ShellFrame {
                id: "shell-fixture", navigation: navigation(), sidebar: sidebar(), phase: start.read().phase,
                header, operation: start.read().operation, on_intent, loadout_open: loadout_open(), reduced_motion: reduced(),
                planet_src: APPROVED_PLANET_MOTION.to_string(), planet_still_src: APPROVED_PLANET_STILL.to_string(),
                composer: composer.unwrap_or_else(|| rsx! { div { class: "ui-shell-preview-slot", aria_label: "Composer slot · supplied by conversation lane" } }),
                conversation: conversation.unwrap_or_else(|| rsx! {
                    if !message.is_empty() {
                        article { class: "ui-shell-preview-message ui-shell-preview-human", "{message}" }
                        if failed {
                            p { role: "status", "Message not sent" }
                            ActionButton { label: "Dismiss", onclick: move |_| start.write().dismiss_failed() }
                        }
                    }
                }),
                loadout: loadout.unwrap_or_else(|| rsx! { div { class: "ui-shell-preview-slot", aria_label: "Loadout slot · supplied by Loadout lane" } }),
            }
            output { class: "ui-secondary", aria_live: "polite", "{last_intent}" }
        }
    }
}
